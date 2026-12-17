//! VM execution loop, instruction semantics, host bridge, and cycle-collector
//! integration.

use super::bytecode::*;
use super::compiler::{self, ModuleContext, RootOptions};
use super::{channel_task_waker, ChannelWait, Completion, Frame, HostOpStart, InitStep, LoopIterKind, LoopState, ModuleInitProgress, OwnedChildren, PendingAwait, PendingHostOp, Proto, TaskKind, TaskRuntime, TaskState, TaskWaiters, TryState};
use super::super::{
    call_builtin_on_stdio, captured_mutation_error, descend_mut, err_kind, get_attribute, host_err, set_final,
    uninitialized_error, EvaluatedArgs, Interpreter, RootKind, SegRef,
};
use levitas_analysis::bindings::collect_bindings;
use levitas_core::error::{IResult, RuntimeError};
use levitas_core::ops::{apply_binary, apply_unary, arity, index_slice, index_value};
use levitas_core::host::{
    AsyncNativeStart, HostError, HostOpContext, HostValue, HostWaker, NativeFnVal, NativeResult, Poll,
};
use levitas_core::channel::{ChannelOpError, TryReceive, TrySend, UnregisterOutcome, WaitOutcome, WaitToken, SEND_ON_CLOSED_CHANNEL_MESSAGE};
use levitas_core::transfer::TransferSnapshot;
use levitas_core::value::{
    validate_map_key, Captures, ChannelShared, EnumTypeVal, EnumVal, Number, RecordTypeVal, RecordVal, Value,
    VmFunctionVal,
};
use levitas_stdlib::{builtin_static, call_method_on_value_id, call_method_on_value_readonly, range_spec};
use levitas_syntax::ast::{BinaryOp, Stmt, UnaryOp};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

enum Step {
    Continue,
    Finished(Value),
    /// The running task suspended at `await`; its frame segment stays
    /// on the VM stack for the scheduler slice to save into the task.
    Suspended,
}

/// Terminal outcome of one [`Interpreter::vm_dispatch_loop`] run (#141):
/// the single tight dispatch loop shared by the synchronous runner and
/// the task-slice runner, which only map this outcome onto their own
/// return types.
enum DispatchEnd {
    Finished(Value),
    Suspended,
    Failed(RuntimeError),
}

/// Spill collector for OP_MAKE_CLOSURE cell host-compat appends (#154).
///
/// Common closure creation no longer builds this collector: the
/// lean builders below branch on the proto capture-source count
/// first (0 sources -> Captures::Empty with no scan, 1 -> One,
/// 2..=8 -> an exact-size stack array initializing only the slots
/// actually captured, >8 -> a pre-sized Vec), so the 8-slot stack
/// array (192 bytes of None initialization) is never zeroed for an
/// ordinary closure. This collector is seeded lazily -- only when
/// a Cell capture actually requires appending a host local (see
/// captures_from_sources) -- and then behaves exactly as the #99
/// collector did: zero/one finish inline, 2..=8 finish as one
/// Rc<[Option<Value>]> box built from the stack array, and past 8
/// total it spills once into a Vec pre-sized from the source count
/// (capacity_hint) and finishes through the Vec -> Rc::from
/// conversion. Seeding and the spill move handles with mem::take
/// (no Value clones), and the fixed array needs no unsafe: both
/// crates forbid unsafe_code, and drops stay correct on every path
/// because capture evaluation is infallible register/capture reads.
struct CaptureCollector {
    small: [Option<Value>; 8],
    len: usize,
    capacity_hint: usize,
    large: Option<Vec<Option<Value>>>,
}

impl CaptureCollector {
    fn with_capacity_hint(hint: usize) -> Self {
        CaptureCollector {
            small: [None, None, None, None, None, None, None, None],
            len: 0,
            capacity_hint: hint,
            large: None,
        }
    }

    fn push(&mut self, value: Option<Value>) {
        if let Some(captures) = &mut self.large {
            captures.push(value);
            return;
        }
        if self.len < self.small.len() {
            self.small[self.len] = value;
            self.len += 1;
            return;
        }
        // Spill: move the stack slots into a Vec sized for the known
        // capture count (host-compat appends past the hint may still
        // grow it -- the documented rare fallback).
        let mut captures = Vec::with_capacity(self.capacity_hint.max(16));
        for slot in self.small.iter_mut() {
            captures.push(std::mem::take(slot));
        }
        captures.push(value);
        self.large = Some(captures);
    }

    fn as_slice(&self) -> &[Option<Value>] {
        match &self.large {
            Some(captures) => captures,
            None => &self.small[..self.len],
        }
    }

    fn into_captures(mut self) -> Captures {
        match self.large.take() {
            // Spilled Vecs hold at least 9 entries, never empty;
            // Many keeps the former Vec -> Rc::from conversion.
            Some(captures) => Captures::Many(Rc::from(captures)),
            None => match self.len {
                0 => Captures::Empty,
                // mem::take moves the single slot out (no Value
                // clone); the emptied stack slot drops as None.
                1 => Captures::One(std::mem::take(&mut self.small[0])),
                _ => Captures::Many(Rc::from(&self.small[..self.len])),
            },
        }
    }
}

/// Positional argument storage for the OP_CALL and method-call fast
/// paths (#153). Each small arity owns exactly-sized slots, so a
/// zero-, one-, two-, three-, or four-argument call initialises (and
/// drops) only the Values actually supplied instead of a fixed
/// four-slot array whose unused slots were written with Value::None
/// and dropped on every call. Arguments are evaluated in source
/// order into this storage before the slice reaches the callee;
/// past four arguments the pre-sized Vec fallback applies, exactly
/// as before. The variants mirror the sized-enum shape of SegViews.
enum SmallArgs {
    Empty,
    One(Value),
    Two([Value; 2]),
    Three([Value; 3]),
    Four([Value; 4]),
    Many(Vec<Value>),
}

impl SmallArgs {
    fn as_slice(&self) -> &[Value] {
        match self {
            SmallArgs::Empty => &[],
            SmallArgs::One(value) => std::slice::from_ref(value),
            SmallArgs::Two(values) => values,
            SmallArgs::Three(values) => values,
            SmallArgs::Four(values) => values,
            SmallArgs::Many(values) => values,
        }
    }
}

/// Evaluate one capture source against the defining frame, in proto
/// order (#154). The slot value -- including the None
/// uninitialized-capture marker -- is exactly the former inline
/// read: ParentLocal reads a defining-frame register, ParentCapture
/// reads the defining frame's own capture. get(...).cloned() on
/// the register/capture slot snapshots the Value handle (refcount
/// bump or scalar copy) and flatten() collapses a missing slot
/// and an uninitialized marker identically, so later mutation of
/// the source cannot affect the captured snapshot while Cell/List/
/// Map handles keep their shared/COW semantics unchanged.
fn eval_capture_source(frame: &Frame, source: &CaptureSource) -> Option<Value> {
    match source {
        CaptureSource::ParentLocal(slot) => frame.registers.get(*slot as usize).cloned().flatten(),
        CaptureSource::ParentCapture(idx) => frame.captures.get(*idx as usize).cloned().flatten(),
    }
}

/// Whether slots already holds this exact host allocation (the
/// unchanged host-compat dedup: Rc identity, None markers skipped).
fn slice_contains_host(slots: &[Option<Value>], host: &Rc<HostValue>) -> bool {
    slots.iter().flatten().any(|v| matches!(v, Value::Host(x) if Rc::ptr_eq(x, host)))
}

/// Host values held in defining-frame locals 0..local_count, in
/// ascending slot order -- the former host-compat scan candidates.
/// Each candidate is the register's Rc clone, exactly as the inline
/// scan produced it (the clone drops unused when already captured).
fn host_local_candidates(frame: &Frame, local_count: usize) -> impl Iterator<Item = Rc<HostValue>> + '_ {
    (0..local_count).filter_map(move |slot| match frame.registers.get(slot).and_then(|v| v.as_ref()) {
        Some(Value::Host(h)) => Some(h.clone()),
        _ => None,
    })
}

/// Lean capture construction for OP_MAKE_CLOSURE (#154): branch on
/// the proto capture-source count before evaluating anything, so
/// the common 0/1/2-capture closures never touch a [Option<Value>; 8]
/// array, and 2..=8 captures initialize only the exact slots used.
///
/// Cell host-compat (unchanged semantics): when a captured value is
/// a Cell, keep host locals of the defining frame alive inside the
/// closure's capture snapshot until the cycle is collected
/// (by-value capture of the defining frame has this effect).
/// Appended after the proto captures, in ascending slot order,
/// skipping hosts already captured. Empty captures skip the scan
/// entirely (no captured Cell can be present); the collector is
/// seeded lazily only on the first real append, preserving the
/// exact #99 allocation counts on every path (inline One/Empty,
/// one Rc captures box for 2..=8 total, Vec+Rc-copy spill past 8).
fn captures_from_sources(frame: &Frame, sources: &[CaptureSource], local_count: usize) -> Captures {
    match sources.len() {
        0 => Captures::Empty,
        1 => captures_one_source(frame, &sources[0], local_count),
        2 => captures_small::<2>(frame, sources, local_count),
        3 => captures_small::<3>(frame, sources, local_count),
        4 => captures_small::<4>(frame, sources, local_count),
        5 => captures_small::<5>(frame, sources, local_count),
        6 => captures_small::<6>(frame, sources, local_count),
        7 => captures_small::<7>(frame, sources, local_count),
        8 => captures_small::<8>(frame, sources, local_count),
        _ => captures_heap(frame, sources, local_count),
    }
}

fn captures_one_source(frame: &Frame, source: &CaptureSource, local_count: usize) -> Captures {
    let mut slot = eval_capture_source(frame, source);
    if !matches!(&slot, Some(Value::Cell(_))) {
        return Captures::One(slot);
    }
    // Cell capture: append distinct host locals, seeding the spill
    // collector only if one is actually appended (#154).
    let mut collector: Option<CaptureCollector> = None;
    for host in host_local_candidates(frame, local_count) {
        let already = match &collector {
            Some(c) => slice_contains_host(c.as_slice(), &host),
            None => matches!(&slot, Some(Value::Host(x)) if Rc::ptr_eq(x, &host)),
        };
        if already {
            continue;
        }
        collector
            .get_or_insert_with(|| {
                let mut c = CaptureCollector::with_capacity_hint(1);
                c.push(std::mem::take(&mut slot));
                c
            })
            .push(Some(Value::Host(host)));
    }
    match collector {
        Some(c) => c.into_captures(),
        None => Captures::One(slot),
    }
}

fn captures_small<const N: usize>(frame: &Frame, sources: &[CaptureSource], local_count: usize) -> Captures {
    debug_assert_eq!(sources.len(), N);
    // Exact-size array: from_fn evaluates the sources in order and
    // initializes only the N used slots (#154, no unsafe).
    let mut slots: [Option<Value>; N] = std::array::from_fn(|i| eval_capture_source(frame, &sources[i]));
    if !slots.iter().flatten().any(|v| matches!(v, Value::Cell(_))) {
        return Captures::Many(Rc::from(&slots[..]));
    }
    // Cell capture: append distinct host locals, seeding the spill
    // collector only if one is actually appended (#154).
    let mut collector: Option<CaptureCollector> = None;
    for host in host_local_candidates(frame, local_count) {
        let already = match &collector {
            Some(c) => slice_contains_host(c.as_slice(), &host),
            None => slice_contains_host(&slots, &host),
        };
        if already {
            continue;
        }
        collector
            .get_or_insert_with(|| {
                let mut c = CaptureCollector::with_capacity_hint(sources.len());
                for slot in slots.iter_mut() {
                    c.push(std::mem::take(slot));
                }
                c
            })
            .push(Some(Value::Host(host)));
    }
    match collector {
        Some(c) => c.into_captures(),
        None => Captures::Many(Rc::from(&slots[..])),
    }
}

fn captures_heap(frame: &Frame, sources: &[CaptureSource], local_count: usize) -> Captures {
    // >8 sources went straight to the former collector spill Vec;
    // keep its exact capacity (max(source count, 16)) and finish.
    let mut captures: Vec<Option<Value>> = Vec::with_capacity(sources.len().max(16));
    let mut has_cell = false;
    for source in sources {
        let value = eval_capture_source(frame, source);
        if matches!(value, Some(Value::Cell(_))) {
            has_cell = true;
        }
        captures.push(value);
    }
    if has_cell {
        for host in host_local_candidates(frame, local_count) {
            if !slice_contains_host(&captures, &host) {
                captures.push(Some(Value::Host(host)));
            }
        }
    }
    Captures::from(captures)
}

/// Dispatch loop state carried across instructions while the active
/// frame stays put: the current proto `Rc` is cached (refreshed only on
/// frame/proto changes) and the instruction pointer lives in a local
/// instead of being reloaded/stored in the frame every step.
struct VmDispatch {
    depth: usize,
    proto_id: usize,
    proto: Rc<Proto>,
    /// Previous frame transition's proto (#142): call/return and
    /// mutual-recursion ping-pong revisit the last two protos, so
    /// swapping this cache back in avoids an `Rc<Proto>` clone and
    /// drop on every transition. Protos are immutable and ids are
    /// append-only, so a cached pair stays valid for the dispatch.
    prev_proto_id: usize,
    prev_proto: Option<Rc<Proto>>,
    ip: usize,
}

impl VmDispatch {
    fn new(interp: &Interpreter) -> Option<Self> {
        let depth = interp.vm_frames.len();
        if depth == 0 {
            return None;
        }
        let fi = depth - 1;
        let proto_id = interp.vm_frames[fi].proto_id;
        let proto = interp.vm_protos.get(proto_id)?.clone();
        let ip = interp.vm_frames[fi].ip;
        Some(Self { depth, proto_id, proto, prev_proto_id: usize::MAX, prev_proto: None, ip })
    }

    /// Refresh after a frame push/pop/error-handler transition: the
    /// current frame's proto and saved ip become the dispatch state.
    fn refresh(&mut self, interp: &Interpreter) {
        let depth = interp.vm_frames.len();
        self.depth = depth;
        if depth == 0 {
            return;
        }
        let fi = depth - 1;
        let proto_id = interp.vm_frames[fi].proto_id;
        if proto_id != self.proto_id {
            if self.prev_proto_id == proto_id && self.prev_proto.is_some() {
                std::mem::swap(&mut self.proto, self.prev_proto.as_mut().expect("checked above"));
                std::mem::swap(&mut self.proto_id, &mut self.prev_proto_id);
            } else {
                let old_proto = std::mem::replace(&mut self.proto, interp.vm_protos[proto_id].clone());
                self.prev_proto = Some(old_proto);
                self.prev_proto_id = self.proto_id;
                self.proto_id = proto_id;
            }
        }
        self.ip = interp.vm_frames[fi].ip;
    }
}

/// Result of executing a freshly started channel operation
/// (SPEC 10.7): an immediate task outcome, or a core wait token
/// the task suspends on.
enum ChannelStart {
    Immediate(Result<Value, RuntimeError>),
    Waiting(WaitToken),
}

/// Outcome of one scheduler slice of a task (SPEC 6.7).
enum SliceResult {
    Suspended,
    Finished(Value),
    Failed(RuntimeError),
}

#[derive(Clone, Copy)]
enum RootStorage {
    Local(usize),
    Global(usize),
    None,
}

/// Root resolution for one Place access (#98). The name is borrowed
/// from the proto metadata (`local_names`/`capture_names`) or from the
/// `RootRef::Name` itself, so resolving a root allocates no name
/// String on the success path; the name is only formatted into an
/// owned String when constructing an error. Resolved once per Place
/// call and threaded through the read/mutate helpers below instead of
/// re-deriving it (the former `vm_root_name` + repeated `vm_root_info`
/// calls cloned the name up to three times per method call).
struct RootInfo<'a> {
    name: &'a str,
    kind: RootKind,
    value: Option<Value>,
    storage: RootStorage,
}

impl<'a> RootInfo<'a> {
    /// The borrowable identity of this root (name/kind/storage),
    /// extracted before the cloned `value` is dropped so no alias
    /// survives into a mutating `make_*_mut` call. The returned meta
    /// borrows the proto/`RootRef` name (`'a`), not this `info`, so
    /// `info` can be dropped while the meta lives on.
    fn meta(&self) -> RootMeta<'a> {
        RootMeta { name: self.name, kind: self.kind, storage: self.storage }
    }
}

/// Copyable root identity carried across a mutation (and across any
/// user code such as a sort comparator) without holding the root
/// value itself.
#[derive(Clone, Copy)]
struct RootMeta<'a> {
    name: &'a str,
    kind: RootKind,
    storage: RootStorage,
}

struct MutableRoot<'a> {
    name: &'a str,
    kind: RootKind,
    value: Value,
    storage: RootStorage,
}

/// One resolved place segment (#98): key segments borrow the compiled
/// name from proto `SegmentDesc` metadata; index segments hold the
/// already-read register value (a `Value` clone is an Rc bump or a
/// scalar copy, never a fresh heap buffer). Unlike the former owned
/// `Segment` list, building these clones no key String.
enum SegView<'a> {
    Key(&'a str),
    Index(Value),
}

impl SegView<'_> {
    fn seg_ref(&self) -> SegRef<'_> {
        match self {
            SegView::Key(k) => SegRef::Key(k),
            SegView::Index(v) => SegRef::Index(v),
        }
    }
}

/// Resolved place segments for one Place access (#98, #145): the
/// dominant empty/one/two-segment shapes (a bare receiver such as
/// `xs.append`, a single index/key step such as `s[0] = …` or
/// `m.k = …`) carry only the views they use, so no 8-slot stack
/// array is initialized for them. Three to eight segments live in a
/// stack array; longer paths fall back to a heap Vec (still with
/// borrowed keys). Index registers are read in `SegmentDesc` order
/// while building, exactly as the former `vm_place_segments`
/// materialization did, before any root read or segment traversal
/// runs user/host code.
enum SegViews<'a> {
    Empty,
    One(SegView<'a>),
    Two(SegView<'a>, SegView<'a>),
    Stack { buf: [Option<SegView<'a>>; 8], len: usize },
    Heap(Vec<SegView<'a>>),
}

impl<'a> SegViews<'a> {
    fn len(&self) -> usize {
        match self {
            SegViews::Empty => 0,
            SegViews::One(_) => 1,
            SegViews::Two(..) => 2,
            SegViews::Stack { len, .. } => *len,
            SegViews::Heap(v) => v.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, i: usize) -> &SegView<'a> {
        match self {
            SegViews::Empty => panic!("segview slot"),
            SegViews::One(seg) => {
                assert_eq!(i, 0, "segview slot");
                seg
            }
            SegViews::Two(first, second) => match i {
                0 => first,
                1 => second,
                _ => panic!("segview slot"),
            },
            SegViews::Stack { buf, .. } => buf[i].as_ref().expect("segview slot"),
            SegViews::Heap(v) => &v[i],
        }
    }

    fn first(&self) -> Option<&SegView<'a>> {
        if self.is_empty() {
            None
        } else {
            Some(self.get(0))
        }
    }
}

enum VmFlow {
    Break,
    Continue,
    Return,
}

#[inline(always)]
pub(super) fn decode_instruction(code: &[u32], start: usize) -> IResult<(u8, u32, u32, u32, usize, u32)> {
    let Some(&word) = code.get(start) else {
        return Err(err_kind(0, "value", "internal error: bytecode overrun"));
    };
    let op = (word & 0xFF) as u8;
    if op != OP_WIDE {
        return Ok((
            op,
            (word >> 8) & 0xFF,
            (word >> 16) & 0xFF,
            (word >> 24) & 0xFF,
            start + 1,
            word,
        ));
    }
    decode_instruction_wide(code, start)
}

#[cold]
fn decode_instruction_wide(code: &[u32], start: usize) -> IResult<(u8, u32, u32, u32, usize, u32)> {
    let mut ip = start;
    let mut overrides: [Option<u32>; 3] = [None, None, None];
    loop {
        if ip >= code.len() {
            return Err(err_kind(0, "value", "internal error: bytecode overrun"));
        }
        let word = code[ip];
        let op = (word & 0xFF) as u8;
        if op == OP_WIDE {
            let slot = ((word >> 8) & 0xFF) as usize;
            if ip + 1 >= code.len() {
                return Err(err_kind(0, "value", "internal error: truncated wide operand"));
            }
            if slot < 3 {
                overrides[slot] = Some(code[ip + 1]);
            }
            ip += 2;
            continue;
        }
        let mut a = (word >> 8) & 0xFF;
        let mut b = (word >> 16) & 0xFF;
        let mut c = (word >> 24) & 0xFF;
        if let Some(v) = overrides[0] {
            a = v;
        }
        if let Some(v) = overrides[1] {
            b = v;
        }
        if let Some(v) = overrides[2] {
            c = v;
        }
        return Ok((op, a, b, c, ip + 1, word));
    }
}

pub(super) fn sign_extend24(raw: u32) -> i32 {
    let v = raw & 0x00FF_FFFF;
    if v & 0x0080_0000 != 0 {
        (v | 0xFF00_0000) as i32
    } else {
        v as i32
    }
}

pub(super) fn sign_extend16(raw: u32) -> i32 {
    let v = raw & 0xFFFF;
    if v & 0x8000 != 0 {
        (v | 0xFFFF_0000) as i32
    } else {
        v as i32
    }
}

// ---- per-instruction fast path (#141) --------------------------------------
//
// The dispatch loop first tries these helpers for the common pure
// register instructions. A helper returns Some only for a case whose
// result is byte-identical to the slow apply_binary / apply_unary
// arm in vm_step (no error, no frame transition, no safepoint, no
// wide decode); every other case (unset or out-of-bounds registers,
// non-integer operands it does not cover, overflow, division by
// zero, shift-count errors, NaN comparisons, 'in') returns None
// and the caller falls back to vm_step with the instruction pointer
// reset to the instruction start, which recomputes the source line
// and raises exactly the original error. Fast success therefore
// never needs Proto::line_for, a BinaryOp remap, or an
// IResult<Step> round-trip: the line lookup stays lazy (slow path
// and error path only).

/// Direct numeric fast path for the grouped arithmetic/comparison
/// opcodes, keyed on the opcode byte itself (register and *_CONST
/// forms share the normalized operation). Mirrors the success cases
/// of apply_binary in crates/core/src/ops.rs exactly; returns None
/// for everything else so the caller delegates with the original line.
#[inline(always)]
fn fast_binary_value(op: u8, l: &Value, r: &Value) -> Option<Value> {
    let op = if (OP_ADD_CONST..=OP_IN_CONST).contains(&op) { op - 63 } else { op };
    match op {
        OP_EQ => Some(Value::Bool(l == r)),
        OP_NOT_EQ => Some(Value::Bool(l != r)),
        OP_ADD | OP_SUB | OP_MUL | OP_DIV | OP_REM | OP_POW | OP_BITAND | OP_BITOR | OP_BITXOR | OP_SHL | OP_SHR
        | OP_LT | OP_LT_EQ | OP_GT | OP_GT_EQ => {
            let (Value::Number(x), Value::Number(y)) = (l, r) else {
                return None;
            };
            match (*x, *y) {
                (Number::Int(a), Number::Int(b)) => match op {
                    OP_ADD => a.checked_add(b).map(Value::int),
                    OP_SUB => a.checked_sub(b).map(Value::int),
                    OP_MUL => a.checked_mul(b).map(Value::int),
                    OP_DIV => {
                        if b == 0 { None } else { Some(Value::float(a as f64 / b as f64)) }
                    }
                    OP_REM => {
                        if b == 0 { None }
                        else if a == i64::MIN && b == -1 { Some(Value::int(0)) }
                        else { Some(Value::int(a % b)) }
                    }
                    OP_POW => {
                        if b >= 0 && b <= u32::MAX as i64 { a.checked_pow(b as u32).map(Value::int) } else { None }
                    }
                    OP_BITAND => Some(Value::int(a & b)),
                    OP_BITOR => Some(Value::int(a | b)),
                    OP_BITXOR => Some(Value::int(a ^ b)),
                    OP_SHL => {
                        if (0..64).contains(&b) { Some(Value::int(a.wrapping_shl(b as u32))) } else { None }
                    }
                    OP_SHR => {
                        if (0..64).contains(&b) { Some(Value::int(a.wrapping_shr(b as u32))) } else { None }
                    }
                    OP_LT => Some(Value::Bool(a < b)),
                    OP_LT_EQ => Some(Value::Bool(a <= b)),
                    OP_GT => Some(Value::Bool(a > b)),
                    _ => Some(Value::Bool(a >= b)),
                },
                _ => match op {
                    OP_ADD => Some(Value::float(x.as_f64() + y.as_f64())),
                    OP_SUB => Some(Value::float(x.as_f64() - y.as_f64())),
                    OP_MUL => Some(Value::float(x.as_f64() * y.as_f64())),
                    OP_DIV => {
                        let d = y.as_f64();
                        if d == 0.0 { None } else { Some(Value::float(x.as_f64() / d)) }
                    }
                    OP_REM => {
                        let d = y.as_f64();
                        if d == 0.0 { None } else { Some(Value::float(x.as_f64() % d)) }
                    }
                    _ => None,
                },
            }
        }
        _ => None,
    }
}

/// Opcode byte for a meta-carried BinaryOp (compound-global and
/// binary-source metas), for the opcode-keyed fast_binary_value.
/// And/Or are short-circuit forms and never reach these metas.
fn binary_opcode_of(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Add => OP_ADD,
        BinaryOp::Sub => OP_SUB,
        BinaryOp::Mul => OP_MUL,
        BinaryOp::Div => OP_DIV,
        BinaryOp::Rem => OP_REM,
        BinaryOp::Pow => OP_POW,
        BinaryOp::BitAnd => OP_BITAND,
        BinaryOp::BitOr => OP_BITOR,
        BinaryOp::BitXor => OP_BITXOR,
        BinaryOp::Shl => OP_SHL,
        BinaryOp::Shr => OP_SHR,
        BinaryOp::Eq => OP_EQ,
        BinaryOp::NotEq => OP_NOT_EQ,
        BinaryOp::Lt => OP_LT,
        BinaryOp::LtEq => OP_LT_EQ,
        BinaryOp::Gt => OP_GT,
        BinaryOp::GtEq => OP_GT_EQ,
        BinaryOp::In => OP_IN,
        BinaryOp::And | BinaryOp::Or => return None,
    })
}

/// Direct numeric fast path for the grouped unary opcodes; None
/// delegates to apply_unary with the original line.
#[inline(always)]
fn fast_unary_value(op: u8, v: &Value) -> Option<Value> {
    match op {
        OP_UNARY_NEG => match v {
            Value::Number(Number::Int(i)) => i.checked_neg().map(Value::int),
            Value::Number(Number::Float(f)) => Some(Value::float(-f)),
            _ => None,
        },
        OP_UNARY_NOT => Some(Value::Bool(!v.truthy())),
        OP_UNARY_BITNOT => match v {
            Value::Number(n) => n.to_i64().map(|i| Value::int(!i)),
            _ => None,
        },
        _ => None,
    }
}

/// Try to execute one non-wide instruction directly on the current
/// frame's register slice (#141). Returns true only when the instruction
/// completed exactly as the corresponding vm_step arm would, with
/// ip advanced; on false nothing was mutated (registers and ip
/// are unchanged) and the caller runs the slow vm_step arm.
/// Only pure operations qualify: calls, returns, awaits, throws,
/// dynamic name loads, safepoint-bearing loop jumps (unless
/// safepoint_inactive, where the safepoint is a proven no-op),
/// statement-boundary temp clears (cycle-collector safepoint),
/// and meta-driven ops without a fast arm delegate to vm_step.
/// Module-global slots (#155) ride along as a disjoint slice so
/// global loads/stores, fused global arithmetic, binary sources,
/// and global loop targets stay on this path without touching the
/// frame registers of another module.
#[inline(always)]
fn fast_clear_temps(regs: &mut [Option<Value>], base: usize, end: usize) {
    let end = if end == 0 { regs.len() } else { end.min(regs.len()) };
    if base < end {
        for slot in &mut regs[base..end] {
            if slot.is_some() {
                *slot = None;
            }
        }
    }
}

/// Fast integer indexing for the dominant list/ASCII-string/bytes
    /// shapes. Returns None for any error/fallback shape so callers
    /// delegate to index_value for exact diagnostics.
#[inline(always)]
fn fast_index_const_value(base: &Value, i: i64) -> Option<Value> {
    match base {
        Value::List(items) => {
            let len = items.len() as i64;
            let idx = if i < 0 { i + len } else { i };
            if idx < 0 || idx as usize >= items.len() {
                return None;
            }
            Some(items[idx as usize].clone())
        }
        Value::Str(s) if s.is_ascii() => {
            let len = s.byte_len() as i64;
            let idx = if i < 0 { i + len } else { i };
            if idx < 0 || idx as usize >= len as usize {
                return None;
            }
            Some(Value::char_str(s.as_bytes()[idx as usize] as char))
        }
        Value::Bytes(data) => {
            let len = data.len() as i64;
            let idx = if i < 0 { i + len } else { i };
            if idx < 0 || idx as usize >= data.len() {
                return None;
            }
            Some(Value::int(i64::from(data[idx as usize])))
        }
        _ => None,
    }
}

/// Fast nested `obj[outer][inner]` with integer keys, indexing the
/// inner container directly to avoid cloning/dropping the intermediate
/// row Value (Rc bump for list/string rows).
#[inline(always)]
fn fast_nested_index(regs: &[Option<Value>], meta: &Index2Meta) -> Option<Value> {
    let obj = regs.get(meta.obj as usize).and_then(|s| s.as_ref())?;
    let Value::List(items) = obj else { return None };
    let Value::Number(Number::Int(k1)) =
        regs.get(meta.outer as usize).and_then(|s| s.as_ref())?
    else {
        return None;
    };
    let len1 = items.len() as i64;
    let idx1 = if *k1 < 0 { *k1 + len1 } else { *k1 };
    if idx1 < 0 || idx1 as usize >= items.len() {
        return None;
    }
    let row = items.get(idx1 as usize)?;
    let Value::Number(Number::Int(k2)) =
        regs.get(meta.inner as usize).and_then(|s| s.as_ref())?
    else {
        return None;
    };
    let k2 = *k2;
    match row {
        Value::List(inner) => {
            let len2 = inner.len() as i64;
            let idx2 = if k2 < 0 { k2 + len2 } else { k2 };
            if idx2 < 0 || idx2 as usize >= inner.len() {
                return None;
            }
            Some(inner[idx2 as usize].clone())
        }
        Value::Str(s) if s.is_ascii() => {
            let len2 = s.byte_len() as i64;
            let idx2 = if k2 < 0 { k2 + len2 } else { k2 };
            if idx2 < 0 || idx2 as usize >= len2 as usize {
                return None;
            }
            Some(Value::char_str(s.as_bytes()[idx2 as usize] as char))
        }
        Value::Bytes(data) => {
            let len2 = data.len() as i64;
            let idx2 = if k2 < 0 { k2 + len2 } else { k2 };
            if idx2 < 0 || idx2 as usize >= data.len() {
                return None;
            }
            Some(Value::int(i64::from(data[idx2 as usize])))
        }
        _ => None,
    }
}

/// Fast `lhs op obj[const]` computation used by INDEX_BINARY_CONST
/// and INDEX_PAIR_RANGE. Returns None for any fallback/error shape.
#[inline(always)]
fn fast_index_binary_value(
    regs: &[Option<Value>],
    proto: &Proto,
    meta: &IndexBinaryConstMeta,
) -> Option<Value> {
    let base = regs.get(meta.obj as usize).and_then(|s| s.as_ref())?;
    let Value::Number(Number::Int(i)) = proto.constants.get(meta.k as usize)? else {
        return None;
    };
    let indexed = fast_index_const_value(base, *i)?;
    let lhs = regs.get(meta.lhs as usize).and_then(|s| s.as_ref())?;
    if let (Value::Number(Number::Int(a)), Value::Number(Number::Int(b))) = (lhs, &indexed) {
        match meta.op {
            BinaryOp::Add => return a.checked_add(*b).map(Value::int),
            BinaryOp::Sub => return a.checked_sub(*b).map(Value::int),
            BinaryOp::Mul => return a.checked_mul(*b).map(Value::int),
            _ => {}
        }
    }
    let opc = binary_opcode_of(meta.op)?;
    fast_binary_value(opc, lhs, &indexed)
}

/// Resolve a simple ArgSource without error construction. Returns
    /// None for unset registers/captures so the caller delegates to
    /// vm_step/vm_arg_value for exact diagnostics.
#[inline(always)]
fn fast_arg_source(
    regs: &[Option<Value>],
    captures: &Captures,
    proto: &Proto,
    src: &ArgSource,
) -> Option<Value> {
    match src {
        ArgSource::Reg(r) => regs.get(*r as usize).and_then(|s| s.as_ref()).cloned(),
        ArgSource::Const(k) => proto.constants.get(*k as usize).cloned(),
        ArgSource::Local { slot, .. } => {
            regs.get(*slot as usize).and_then(|s| s.as_ref()).cloned()
        }
        ArgSource::Capture { idx, .. } => {
            captures.get(*idx as usize).and_then(|s| s.as_ref()).cloned()
        }
    }
}

#[inline]
fn try_fast_step(
    regs: &mut [Option<Value>],
    captures: &Captures,
    loop_states: &mut Vec<Option<LoopState>>,
    proto: &Proto,
    word: u32,
    start_ip: usize,
    ip: &mut usize,
    safepoint_inactive: bool,
    sweep_armed: bool,
    global_slots: &mut [Option<Value>],
) -> bool {
    let op = (word & 0xFF) as u8;
    let a = ((word >> 8) & 0xFF) as usize;
    let b = ((word >> 16) & 0xFF) as usize;
    let c = ((word >> 24) & 0xFF) as usize;
    let next = start_ip + 1;
    match op {
        OP_LOAD_CONST => {
            let Some(value) = proto.constants.get(b).cloned() else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_LOAD_NONE | OP_LOAD_TRUE | OP_LOAD_FALSE => {
            let value = match op {
                OP_LOAD_NONE => Value::None,
                OP_LOAD_TRUE => Value::Bool(true),
                _ => Value::Bool(false),
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_LOAD_LOCAL => {
            let Some(value) = regs.get(b).and_then(|s| s.clone()) else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_STORE_LOCAL => {
            let Some(value) = regs.get(b).and_then(|s| s.clone()) else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_LOAD_CAPTURE => {
            let Some(value) = captures.get(b).and_then(|s| s.clone()) else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_LOAD_GLOBAL => {
            // Undefined/out-of-range slots delegate: vm_step raises
            // the undefined-variable error with the stored name/line.
            let Some(value) = global_slots.get(b).and_then(|s| s.clone()) else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(value);
            *ip = next;
            true
        }
        OP_STORE_GLOBAL => {
            // Bounds are prechecked before the take so an out-of-range
            // slot delegates with the source register intact (vm_step
            // takes the value, then raises the internal slot error).
            if a >= global_slots.len() {
                return false;
            }
            let Some(src) = regs.get_mut(b) else { return false };
            let value = src.take();
            global_slots[a] = value;
            *ip = next;
            true
        }
        OP_UNARY_NEG | OP_UNARY_NOT | OP_UNARY_BITNOT => {
            let out = {
                let Some(v) = regs.get(b).and_then(|s| s.as_ref()) else { return false };
                match fast_unary_value(op, v) {
                    Some(out) => out,
                    None => return false,
                }
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_ADD | OP_SUB | OP_MUL | OP_DIV | OP_REM | OP_POW | OP_BITAND | OP_BITOR | OP_BITXOR | OP_SHL | OP_SHR
        | OP_EQ | OP_NOT_EQ | OP_LT | OP_LT_EQ | OP_GT | OP_GT_EQ => {
            let out = {
                let (Some(l), Some(r)) = (
                    regs.get(b).and_then(|s| s.as_ref()),
                    regs.get(c).and_then(|s| s.as_ref()),
                ) else {
                    return false;
                };
                match fast_binary_value(op, l, r) {
                    Some(out) => out,
                    None => return false,
                }
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_ADD_CONST | OP_SUB_CONST | OP_MUL_CONST | OP_DIV_CONST | OP_REM_CONST | OP_POW_CONST | OP_BITAND_CONST
        | OP_BITOR_CONST | OP_BITXOR_CONST | OP_SHL_CONST | OP_SHR_CONST | OP_EQ_CONST | OP_NOT_EQ_CONST
        | OP_LT_CONST | OP_LT_EQ_CONST | OP_GT_CONST | OP_GT_EQ_CONST => {
            let out = {
                let (Some(l), Some(r)) = (
                    regs.get(b).and_then(|s| s.as_ref()),
                    proto.constants.get(c),
                ) else {
                    return false;
                };
                match fast_binary_value(op, l, r) {
                    Some(out) => out,
                    None => return false,
                }
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_TRUTHY => {
            let out = match regs.get(b).and_then(|s| s.as_ref()) {
                Some(v) => v.truthy(),
                None => return false,
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(Value::Bool(out));
            *ip = next;
            true
        }
        OP_JUMP | OP_LOOP_JUMP => {
            if op == OP_LOOP_JUMP && !safepoint_inactive {
                return false;
            }
            let delta = sign_extend24(word >> 8) as isize;
            let target = start_ip as isize + delta;
            if target < 0 || target as usize > proto.code.len() {
                return false;
            }
            *ip = target as usize;
            true
        }
        OP_JUMP_IF_FALSE => {
            let truthy = match regs.get(a).and_then(|s| s.as_ref()) {
                Some(v) => v.truthy(),
                None => return false,
            };
            if truthy {
                *ip = next;
            } else {
                let delta = sign_extend16(word >> 16) as isize;
                *ip = (start_ip as isize + delta) as usize;
            }
            true
        }
        OP_JUMP_IF_FALSE_ABS => {
            let truthy = match regs.get(a).and_then(|s| s.as_ref()) {
                Some(v) => v.truthy(),
                None => return false,
            };
            if truthy {
                *ip = start_ip + 2;
            } else {
                let Some(&target) = proto.code.get(start_ip + 1) else { return false };
                *ip = target as usize;
            }
            true
        }
        OP_COMPOUND_GLOBAL => {
            // Fused module-global self-arithmetic (#155): succeeds
            // only when both operands resolve and the numeric fast
            // path covers the op; any missing operand or uncovered
            // op delegates untouched so vm_step raises the first
            // error in the meta's encoded order (rhs_first for
            // compound assignments, lhs-first for plain ones).
            let Some(meta) = proto.compound_globals.get(a) else { return false };
            let slot = meta.slot as usize;
            let out = {
                let Some(old) = global_slots.get(slot).and_then(|s| s.as_ref()) else {
                    return false;
                };
                let rhs = match meta.rhs {
                    GlobalRhs::Const(idx) => match proto.constants.get(idx as usize) {
                        Some(v) => v,
                        None => return false,
                    },
                    GlobalRhs::Reg(r) | GlobalRhs::DirectReg { reg: r, .. } => {
                        match regs.get(r as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    GlobalRhs::Global { slot: g, .. } => {
                        match global_slots.get(g as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    GlobalRhs::Import { .. } => return false,
                    GlobalRhs::Capture { idx, .. } => {
                        match captures.get(idx as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                };
                let Some(opc) = binary_opcode_of(meta.op) else { return false };
                match fast_binary_value(opc, old, rhs) {
                    Some(out) => out,
                    None => return false,
                }
            };
            let Some(dst) = global_slots.get_mut(slot) else { return false };
            *dst = Some(out);
            *ip = next;
            true
        }
        OP_BINARY_SRC => {
            // Borrowed-operand numeric fast path (#155/#141): both
            // sources must resolve by reference and the fast path
            // must cover the op, otherwise delegate untouched so
            // vm_step resolves sources in rhs_first order and
            // raises the original first error.
            let Some(meta) = proto.binary_srcs.get(b) else { return false };
            let out = {
                let lhs = match meta.lhs {
                    ValueSource::Reg(r) => match regs.get(r as usize).and_then(|s| s.as_ref()) {
                        Some(v) => v,
                        None => return false,
                    },
                    ValueSource::Const(k) => match proto.constants.get(k as usize) {
                        Some(v) => v,
                        None => return false,
                    },
                    ValueSource::Capture { idx, .. } => {
                        match captures.get(idx as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    ValueSource::Global { slot, .. } => {
                        match global_slots.get(slot as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    ValueSource::Import { .. } => return false,
                };
                let rhs = match meta.rhs {
                    ValueSource::Reg(r) => match regs.get(r as usize).and_then(|s| s.as_ref()) {
                        Some(v) => v,
                        None => return false,
                    },
                    ValueSource::Const(k) => match proto.constants.get(k as usize) {
                        Some(v) => v,
                        None => return false,
                    },
                    ValueSource::Capture { idx, .. } => {
                        match captures.get(idx as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    ValueSource::Global { slot, .. } => {
                        match global_slots.get(slot as usize).and_then(|s| s.as_ref()) {
                            Some(v) => v,
                            None => return false,
                        }
                    }
                    ValueSource::Import { .. } => return false,
                };
                let Some(opc) = binary_opcode_of(meta.op) else { return false };
                match fast_binary_value(opc, lhs, rhs) {
                    Some(out) => out,
                    None => return false,
                }
            };
            let Some(dst) = regs.get_mut(a) else { return false };
            *dst = Some(out);
            *ip = next;
            true
        }
        OP_JUMP_IF_CMP => {
            let Some(meta) = proto.cmp_branches.get(a) else { return false };
            let out = {
                let l = match &meta.lhs {
                    CmpLhs::Reg(r) => match regs.get(*r as usize).and_then(|s| s.as_ref()) {
                        Some(v) => v,
                        None => return false,
                    },
                    CmpLhs::BinaryConst { .. } => return false,
                };
                let r = match &meta.rhs {
                    CmpRhs::Reg(r) => match regs.get(*r as usize).and_then(|s| s.as_ref()) {
                        Some(v) => v,
                        None => return false,
                    },
                    CmpRhs::Const(k) => match proto.constants.get(*k as usize) {
                        Some(v) => v,
                        None => return false,
                    },
                };
                let Some(opc) = binary_opcode_of(meta.op) else { return false };
                match fast_binary_value(opc, l, r) {
                    Some(out) => out,
                    None => return false,
                }
            };
            if out.truthy() == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_JUMP_IF_RANGE_CHAIN => {
            let Some(meta) = proto.range_branches.get(a) else { return false };
            let mut out = false;
            for check in &meta.checks {
                let Some(Value::Number(Number::Int(v))) =
                    regs.get(check.reg as usize).and_then(|s| s.as_ref())
                else {
                    return false;
                };
                if *v < 0 {
                    out = true;
                    break;
                }
                let Some(Value::Number(Number::Int(b))) =
                    regs.get(check.bound as usize).and_then(|s| s.as_ref())
                else {
                    return false;
                };
                if *v >= *b {
                    out = true;
                    break;
                }
            }
            if out == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_FOR_RANGE_NEXT => {
            // Mirrors the vm_step arm on the #143 raw loop state:
            // counters live in loop_states[base] (prepare always
            // precedes next; a missing/non-Range/exhausted state is
            // loop exhaustion), the produced value goes through the
            // same local target write, and the advance uses
            // wrapping_add exactly as the slow arm.
            let Some(meta) = proto.for_metas.get(b) else { return false };
            // A back-edge safepoint delegates while cancellation could
            // deliver: when safepoint_inactive holds, vm_check_safepoint
            // is a proven no-op, so the bottom-of-loop step runs inline
            // like the entry step. A fused clear runs inline only when
            // the cycle-collector safepoint is not armed; an armed sweep
            // delegates so the collector runs at the exact boundary.
            if meta.backedge_safepoint && !safepoint_inactive {
                return false;
            }
            if let Some(clear_base) = meta.clear_base {
                if sweep_armed {
                    return false;
                }
                fast_clear_temps(regs, clear_base as usize, meta.clear_end as usize);
            }
            let base = a;
            let (cur, step, remaining) =
                match loop_states.get(base).copied().flatten() {
                    Some(LoopState::Range { cur, step, remaining }) => (cur, step, remaining),
                    _ => {
                        *ip = meta.done_ip as usize;
                        return true;
                    }
                };
            if remaining == 0 {
                *ip = meta.done_ip as usize;
                return true;
            }
            if let Some(gslot) = meta.target_global {
                if gslot as usize >= global_slots.len() {
                    return false;
                }
            } else {
                let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
                if target >= regs.len() {
                    return false;
                }
            }
            let Some(state_slot) = loop_states.get_mut(base) else { return false };
            if let Some(gslot) = meta.target_global {
                global_slots[gslot as usize] = Some(Value::int(cur));
            } else {
                let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
                regs[target] = Some(Value::int(cur));
            }
            let next_remaining = remaining - 1;
            *state_slot = Some(LoopState::Range {
                cur: if next_remaining > 0 { cur.wrapping_add(step) } else { cur },
                step,
                remaining: next_remaining,
            });
            *ip = match meta.loop_ip {
                Some(loop_ip) => loop_ip as usize,
                None => next,
            };
            true
        }
        OP_CLEAR_TEMPS => {
            // Statement-boundary temp clear. When the cycle-collector
            // safepoint is not armed, vm_clear_temps_range only clears
            // the register range; do that inline and skip vm_step's
            // decode/line/dispatch work. Armed sweeps delegate so the
            // collector safepoint still runs at the exact boundary.
            if sweep_armed {
                return false;
            }
            fast_clear_temps(regs, a, b);
            *ip = next;
            true
        }
        OP_GET_INDEX | OP_GET_INDEX_CONST => {
            // Fast path for the dominant container+integer index shapes.
            // Only succeed when the result is byte-identical to
            // index_value and no error can occur; any other base/key,
            // negative/out-of-range index, or unset register delegates
            // to vm_step so the exact error kind/message/line is kept.
            let base = match regs.get(b).and_then(|s| s.as_ref()) {
                Some(v) => v,
                None => return false,
            };
            let key = if op == OP_GET_INDEX {
                match regs.get(c).and_then(|s| s.as_ref()) {
                    Some(v) => v,
                    None => return false,
                }
            } else {
                match proto.constants.get(c) {
                    Some(v) => v,
                    None => return false,
                }
            };
            let Value::Number(Number::Int(i)) = key else { return false };
            let Some(out) = fast_index_const_value(base, *i) else {
                return false;
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_GET_INDEX2 => {
            let Some(meta) = proto.index2s.get(b) else { return false };
            let Some(out) = fast_nested_index(regs, meta) else { return false };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_JUMP_IF_INDEX2 => {
            let Some(meta) = proto.index2_branches.get(a) else { return false };
            let Some(value) = fast_nested_index(regs, &meta.index) else {
                return false;
            };
            if value.truthy() == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_JUMP_IF_CMP_INDEX2 => {
            let Some(meta) = proto.index2_cmps.get(a) else { return false };
            let Some(value) = fast_nested_index(regs, &meta.index) else {
                return false;
            };
            let Some(rhs) = proto.constants.get(meta.rhs_const as usize) else {
                return false;
            };
            let result = match meta.op {
                BinaryOp::Eq => value == *rhs,
                BinaryOp::NotEq => value != *rhs,
                _ => {
                    let Some(opc) = binary_opcode_of(meta.op) else { return false };
                    let Some(out) = fast_binary_value(opc, &value, rhs) else {
                        return false;
                    };
                    out.truthy()
                }
            };
            if result == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_INDEX_BINARY_CONST => {
            let Some(meta) = proto.index_binary_const.get(b) else { return false };
            let Some(out) = fast_index_binary_value(regs, proto, meta) else {
                return false;
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_JUMP_IF_LENGTH_GT_ZERO => {
            let Some(meta) = proto.length_branches.get(a) else { return false };
            let Some(value) = fast_arg_source(regs, captures, proto, &meta.arg) else {
                return false;
            };
            let nonempty = match &value {
                Value::List(items) => !items.is_empty(),
                Value::Str(s) => s.char_len() != 0,
                Value::Bytes(data) => !data.is_empty(),
                Value::Map(pairs) => !pairs.is_empty(),
                _ => return false,
            };
            if nonempty == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_INDEX_PAIR_RANGE => {
            let Some(meta) = proto.index_pair_ranges.get(a) else { return false };
            let Some(v1) = fast_index_binary_value(regs, proto, &meta.first) else {
                return false;
            };
            let Some(slot1) = regs.get_mut(meta.first_dest as usize) else {
                return false;
            };
            *slot1 = Some(v1);
            let Some(v2) = fast_index_binary_value(regs, proto, &meta.second) else {
                return false;
            };
            let Some(slot2) = regs.get_mut(meta.second_dest as usize) else {
                return false;
            };
            *slot2 = Some(v2);
            let mut out = false;
            for check in &meta.checks {
                let Some(Value::Number(Number::Int(v))) =
                    regs.get(check.reg as usize).and_then(|s| s.as_ref())
                else {
                    return false;
                };
                if *v < 0 {
                    out = true;
                    break;
                }
                let Some(Value::Number(Number::Int(b))) =
                    regs.get(check.bound as usize).and_then(|s| s.as_ref())
                else {
                    return false;
                };
                if *v >= *b {
                    out = true;
                    break;
                }
            }
            if out == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_MAKE_LIST => {
            let base = b;
            let count = c;
            let Some(end) = base.checked_add(count) else { return false };
            if end > regs.len() {
                return false;
            }
            let mut items = Vec::with_capacity(count);
            for i in 0..count {
                let Some(value) = regs.get(base + i).and_then(|s| s.as_ref()) else {
                    return false;
                };
                items.push(value.clone());
            }
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(Value::list(items));
            *ip = next;
            true
        }
        OP_FOR_PREPARE => {
            let base = a;
            if base + 4 > regs.len() {
                return false;
            }
            let Some(iter_val) = regs.get(base).and_then(|s| s.clone()) else {
                return false;
            };
            let kind = match &iter_val {
                Value::List(_) => LoopIterKind::List,
                Value::Map(_) => LoopIterKind::Map,
                Value::Bytes(_) => LoopIterKind::Bytes,
                Value::Str(_) => LoopIterKind::Str,
                _ => return false,
            };
            regs[base] = Some(Value::None);
            regs[base + 1] = Some(iter_val);
            regs[base + 2] = Some(Value::None);
            regs[base + 3] = Some(Value::None);
            if base >= loop_states.len() {
                loop_states.resize(base + 1, None);
            }
            loop_states[base] = Some(LoopState::Iter { kind, idx: 0 });
            *ip = next;
            true
        }
        OP_CALL_STATIC => {
            let Some(meta) = proto.calls.get(b) else { return false };
            if !meta.keywords.is_empty() || meta.args.len() != 1 {
                return false;
            }
            let Some(StaticCallee::BuiltinRef("length")) = meta.callee.as_ref() else {
                return false;
            };
            let arg = match &meta.args[0] {
                ArgSource::Reg(r) => regs.get(*r as usize).and_then(|s| s.as_ref()),
                ArgSource::Const(k) => proto.constants.get(*k as usize),
                ArgSource::Local { slot, .. } => {
                    regs.get(*slot as usize).and_then(|s| s.as_ref())
                }
                ArgSource::Capture { idx, .. } => {
                    captures.get(*idx as usize).and_then(|s| s.as_ref())
                }
            };
            let Some(arg) = arg else { return false };
            let len = match arg {
                Value::List(items) => items.len(),
                Value::Str(s) => s.char_len(),
                Value::Bytes(data) => data.len(),
                _ => return false,
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(Value::int(len as i64));
            *ip = next;
            true
        }
        OP_METHOD_CALL => {
            let Some(meta) = proto.methods.get(b) else { return false };
            if !meta.keywords.is_empty() || meta.args.len() > 1 {
                return false;
            }
            let id = meta.id;
            if !matches!(id, MethodId::Append | MethodId::Push | MethodId::Pop) {
                return false;
            }
            let MethodReceiver::Place(place) = &meta.receiver else {
                return false;
            };
            if !place.segments.is_empty() {
                return false;
            }
            let RootRef::Local(slot) = place.root else {
                return false;
            };
            let arg = if meta.args.len() == 1 {
                let value = match &meta.args[0] {
                    ArgSource::Reg(r) => {
                        regs.get(*r as usize).and_then(|s| s.as_ref()).cloned()
                    }
                    ArgSource::Const(k) => proto.constants.get(*k as usize).cloned(),
                    ArgSource::Local { slot, .. } => {
                        regs.get(*slot as usize).and_then(|s| s.as_ref()).cloned()
                    }
                    ArgSource::Capture { idx, .. } => {
                        captures.get(*idx as usize).and_then(|s| s.as_ref()).cloned()
                    }
                };
                let Some(value) = value else { return false };
                Some(value)
            } else {
                None
            };
            let result = {
                let Some(receiver) = regs.get_mut(slot as usize).and_then(|s| s.as_mut()) else {
                    return false;
                };
                let Value::List(rc) = receiver else {
                    return false;
                };
                // Shared receivers delegate to the slow path so COW
                // cloning keeps its exact spare-capacity policy; unique
                // receivers mutate in place without the helper call.
                if Rc::strong_count(rc) != 1 || Rc::weak_count(rc) != 0 {
                    return false;
                }
                match id {
                    MethodId::Append | MethodId::Push => {
                        if arg.is_none() {
                            return false;
                        }
                        let items = Rc::get_mut(rc).expect("checked unique receiver");
                        items.push(arg.expect("checked above"));
                        Value::None
                    }
                    MethodId::Pop => {
                        // Validate before mutation so a delegated error
                        // path never COW-clones a shared receiver.
                        let idx = if arg.is_none() {
                            if meta.args.len() != 0 || rc.is_empty() {
                                return false;
                            }
                            None
                        } else {
                            let Some(Value::Number(Number::Int(i))) = arg.as_ref() else {
                                return false;
                            };
                            let len = rc.len() as i64;
                            let idx = if *i < 0 { *i + len } else { *i };
                            if idx < 0 || idx as usize >= len as usize {
                                return false;
                            }
                            Some(idx as usize)
                        };
                        let items = Rc::get_mut(rc).expect("checked unique receiver");
                        match idx {
                            Some(idx) => items.remove(idx),
                            None => items.pop().expect("checked non-empty"),
                        }
                    }
                    _ => return false,
                }
            };
            let Some(dest_slot) = regs.get_mut(a) else { return false };
            *dest_slot = Some(result);
            *ip = next;
            true
        }
        OP_ASSIGN_PLACE => {
            let Some(meta) = proto.assigns.get(a) else { return false };
            if meta.op.is_some() {
                return false;
            }
            let RootRef::Local(slot) = meta.place.root else {
                return false;
            };
            let segs = &meta.place.segments;
            if segs.is_empty() || segs.len() > 2 {
                return false;
            }
            let Some(rhs) = fast_arg_source(regs, captures, proto, &meta.rhs) else {
                return false;
            };
            let mut raw_keys = [0i64; 2];
            let mut seg_count = 0usize;
            for seg in segs {
                match seg {
                    SegmentDesc::Index(reg) => {
                        let Some(Value::Number(Number::Int(i))) =
                            regs.get(*reg as usize).and_then(|s| s.as_ref())
                        else {
                            return false;
                        };
                        raw_keys[seg_count] = *i;
                    }
                    SegmentDesc::IndexArg(src) => {
                        let Some(Value::Number(Number::Int(i))) =
                            fast_arg_source(regs, captures, proto, src)
                        else {
                            return false;
                        };
                        raw_keys[seg_count] = i;
                    }
                    SegmentDesc::Key(_) => return false,
                }
                seg_count += 1;
            }
            let slot_idx = slot as usize;
            // Validate the whole path before taking/mutating the root so
            // any error case delegates cleanly with no side effects.
            let (idx1, idx2) = {
                let Some(root) = regs.get(slot_idx).and_then(|s| s.as_ref()) else {
                    return false;
                };
                let Value::List(items) = root else { return false };
                let len = items.len() as i64;
                let i1 = if raw_keys[0] < 0 { raw_keys[0] + len } else { raw_keys[0] };
                if i1 < 0 || i1 as usize >= items.len() {
                    return false;
                }
                if seg_count == 1 {
                    (i1 as usize, 0usize)
                } else {
                    let Some(Value::List(row)) = items.get(i1 as usize) else {
                        return false;
                    };
                    let rlen = row.len() as i64;
                    let i2 = if raw_keys[1] < 0 { raw_keys[1] + rlen } else { raw_keys[1] };
                    if i2 < 0 || i2 as usize >= row.len() {
                        return false;
                    }
                    (i1 as usize, i2 as usize)
                }
            };
            let Some(root_slot) = regs.get_mut(slot_idx) else { return false };
            let Some(root) = root_slot.as_mut() else { return false };
            let Value::List(rc) = root else { return false };
            // Shared containers delegate to the slow COW path before any
            // mutation; unique local lists write in place.
            if Rc::strong_count(rc) != 1 || Rc::weak_count(rc) != 0 {
                return false;
            }
            let items = Rc::get_mut(rc).expect("checked unique root");
            if seg_count == 1 {
                items[idx1] = rhs;
            } else {
                let Some(row) = items.get_mut(idx1) else { return false };
                let Value::List(row_rc) = row else { return false };
                if Rc::strong_count(row_rc) != 1 || Rc::weak_count(row_rc) != 0 {
                    return false;
                }
                let row_items = Rc::get_mut(row_rc).expect("checked unique row");
                row_items[idx2] = rhs;
            }
            *ip = next;
            true
        }
        OP_FOR_NEXT => {
            // Snapshot-iteration step (#155/#143): mirrors the
            // vm_step arm for the prepare-cached non-host kinds.
            // Host iterators, snapshot mismatches, and exhaustion
            // delegate untouched; a fused clear runs inline only when
            // the cycle-collector safepoint is not armed, and a
            // back-edge safepoint delegates only while cancellation
            // could deliver.
            let Some(meta) = proto.for_metas.get(b) else { return false };
            if meta.backedge_safepoint && !safepoint_inactive {
                return false;
            }
            if let Some(clear_base) = meta.clear_base {
                if sweep_armed {
                    return false;
                }
                fast_clear_temps(regs, clear_base as usize, meta.clear_end as usize);
            }
            let base = a;
            let (kind, idx) = match loop_states.get(base).copied().flatten() {
                Some(LoopState::Iter { kind, idx }) => (kind, idx),
                _ => {
                    *ip = meta.done_ip as usize;
                    return true;
                }
            };
            if matches!(kind, LoopIterKind::Host) {
                return false;
            }
            let next_item: Option<(Value, usize)> = {
                let snapshot = regs.get(base + 1).and_then(|s| s.as_ref());
                match (kind, snapshot) {
                    (LoopIterKind::List, Some(Value::List(items))) => {
                        items.get(idx).cloned().map(|v| (v, idx + 1))
                    }
                    (LoopIterKind::Map, Some(Value::Map(pairs))) => {
                        pairs.get(idx).map(|(k, _)| (k.clone(), idx + 1))
                    }
                    (LoopIterKind::Bytes, Some(Value::Bytes(data))) => {
                        data.get(idx).map(|byte| (Value::int(i64::from(*byte)), idx + 1))
                    }
                    (LoopIterKind::Str, Some(Value::Str(s))) => s
                        .get(idx..)
                        .and_then(|rest| rest.chars().next())
                        .map(|ch| (Value::char_str(ch), idx + ch.len_utf8())),
                    _ => None,
                }
            };
            let Some((item, next_idx)) = next_item else { return false };
            if let Some(gslot) = meta.target_global {
                if gslot as usize >= global_slots.len() {
                    return false;
                }
            } else {
                let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
                if target >= regs.len() {
                    return false;
                }
            }
            let Some(state_slot) = loop_states.get_mut(base) else { return false };
            if let Some(gslot) = meta.target_global {
                global_slots[gslot as usize] = Some(item);
            } else {
                let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
                regs[target] = Some(item);
            }
            *state_slot = Some(LoopState::Iter { kind, idx: next_idx });
            *ip = match meta.loop_ip {
                Some(loop_ip) => loop_ip as usize,
                None => next,
            };
            true
        }
        _ => false,
    }
}

/// Error for reading an unset register. Local slots are directly addressable
/// operands in optimized bytecode, so an uninitialized local used as an
/// operand must still report the standard undefined-local error instead of
/// an internal register error.
#[cold]
fn unset_reg_error(proto: &Proto, reg: u32, line: usize) -> RuntimeError {
    let idx = reg as usize;
    if idx < proto.local_count as usize {
        uninitialized_error(
            line,
            proto.local_names.get(idx).map(|s| s.as_str()).unwrap_or("<local>"),
        )
    } else {
        err_kind(line, "value", "internal error: unset VM register")
    }
}

/// Parameter name -> index lookup for keyword binding at frame build.
///
/// Returns `None` (linear scan) when the worst-case scan work
/// `params * keywords` is at most 64 comparisons -- the common
/// zero/few-keyword case stays allocation-free. Above that, a
/// first-wins `HashMap` built once per frame build makes each keyword
/// lookup O(1), so binding is O(params + keywords) overall instead of
/// O(params * keywords). First-wins installation (`or_insert`) preserves
/// the old `position()` semantics if a parameter name were ever
/// repeated. Building the map performs no evaluation and cannot fail,
/// so building it before the keyword loop never changes which error
/// is reported first.
fn vm_kw_param_index<'a>(
    params: &'a [ParamMeta],
    keyword_count: usize,
) -> Option<HashMap<&'a str, usize>> {
    if keyword_count == 0 || params.len().saturating_mul(keyword_count) <= 64 {
        return None;
    }
    let mut index = HashMap::with_capacity(params.len());
    for (i, p) in params.iter().enumerate() {
        index.entry(p.name.as_str()).or_insert(i);
    }
    Some(index)
}

fn vm_param_position(
    params: &[ParamMeta],
    index: Option<&HashMap<&str, usize>>,
    keyword: &str,
) -> Option<usize> {
    match index {
        Some(index) => index.get(keyword).copied(),
        None => params.iter().position(|p| p.name == keyword),
    }
}

/// Retained frame-pool budget (#97): a recycled frame is kept for
/// reuse only while the pool stays within *all three* bounds below,
/// replacing the previous flat 16-frame cap that forced every deeper
/// recursive frame to allocate fresh register/bound-param Vecs on the
/// next call chain.
///
/// - `VM_FRAME_POOL_MAX_FRAMES` bounds the number of pooled `Frame`
///   structs themselves (and the pool Vec's capacity).
/// - `VM_FRAME_POOL_MAX_REGISTER_SLOTS` bounds the summed
///   `registers.capacity()` of pooled frames, so deep-but-narrow
///   recursion (e.g. 200 frames x ~10 registers) is fully retained
///   while a frame with a huge register window is never retained.
/// - `VM_FRAME_POOL_MAX_RETAINED_BYTES` bounds the summed capacities
///   of *all three* retained Vec buffers (registers, bound_params,
///   try_states) in bytes, so capacities kept alive by pooling cannot
///   grow retained memory without limit regardless of which Vec a
///   large frame used.
///
/// Worst-case retained memory per interpreter is therefore the byte
/// budget plus O(max frames) frame structs / pool Vec capacity --
/// bounded and stable across repeated runs, never growing with the
/// number of runs.
const VM_FRAME_POOL_MAX_FRAMES: usize = 512;
const VM_FRAME_POOL_MAX_REGISTER_SLOTS: usize = 8_192;
const VM_FRAME_POOL_MAX_RETAINED_BYTES: usize = 256 * 1024;

/// Retained Vec-buffer bytes of one pooled frame: the capacities that
/// stay allocated while the frame sits in the pool.
fn vm_frame_pool_retained_bytes(frame: &Frame) -> usize {
    frame
        .registers
        .capacity()
        .saturating_mul(std::mem::size_of::<Option<Value>>())
        .saturating_add(
            frame
                .loop_states
                .capacity()
                .saturating_mul(std::mem::size_of::<Option<LoopState>>()),
        )
        .saturating_add(frame.bound_params.capacity())
        .saturating_add(
            frame
                .try_states
                .capacity()
                .saturating_mul(std::mem::size_of::<TryState>()),
        )
}

impl Interpreter {
    // ---- compilation / entry points ---------------------------------------

    pub(in crate::interpreter) fn vm_compile_unit(
        &mut self,
        stmts: &[Stmt],
        module_id: usize,
        repl_result: bool,
        dynamic: bool,
        flow_line_zero: bool,
    ) -> IResult<usize> {
        let bindings = collect_bindings(stmts);
        {
            let env = &mut self.modules[module_id];
            let mut names: Vec<String> = bindings.into_iter().collect();
            names.sort();
            for name in names {
                if !env.imports.contains_key(&name) {
                    env.ensure_global_slot(&name);
                }
            }
        }
        let ctx = {
            let env = &self.modules[module_id];
            ModuleContext {
                globals: env
                    .global_index
                    .iter()
                    .map(|(k, v)| (k.clone(), *v as u16))
                    .collect(),
                imports: env.imports.keys().cloned().collect(),
                dynamic,
            }
        };
        let base = self.vm_protos.len();
        let protos = compiler::compile_program(
            stmts,
            &ctx,
            RootOptions { flow_line_zero, repl_result },
            base,
        )?;
        self.vm_protos.extend(protos);
        Ok(base)
    }

    fn vm_recycle_frame(&mut self, mut frame: Frame) {
        // Admission first (#142): Vec capacities (hence both pooled
        // budgets) are identical before and after clearing, so a
        // frame that will be dropped pays no register-clear writes.
        if self.vm_frame_pool.len() >= VM_FRAME_POOL_MAX_FRAMES {
            return;
        }
        let register_slots = frame.registers.capacity();
        let retained_bytes = vm_frame_pool_retained_bytes(&frame);
        if self.vm_frame_pool_register_slots + register_slots > VM_FRAME_POOL_MAX_REGISTER_SLOTS
            || self.vm_frame_pool_retained_bytes + retained_bytes > VM_FRAME_POOL_MAX_RETAINED_BYTES
        {
            return;
        }
        self.vm_frame_pool_register_slots += register_slots;
        self.vm_frame_pool_retained_bytes += retained_bytes;
        // Clear only slots holding a value; already-empty slots
        // need no 24-byte `None` rewrite (#142).
        for slot in &mut frame.registers {
            if slot.is_some() {
                *slot = None;
            }
        }
        // Raw loop state (#143) holds no Values, so clearing is just
        // dropping the stale counters/kinds: a pooled frame must never
        // resurrect a previous activation's loop state.
        for state in &mut frame.loop_states {
            *state = None;
        }
        frame.captures = self.empty_captures.clone();
        frame.bound_params.clear();
        frame.try_states.clear();
        frame.caught_error = None;
        frame.return_reg = None;
        frame.is_external_root = false;
        frame.exit_line = 0;
        frame.call_line = 0;
        frame.ip = 0;
        frame.last_ip = 0;
        // Retain the cleared frame for reuse only within the pooled
        // budgets (#97) checked above: register slots and retained
        // bytes account for the Vec capacities that stay allocated
        // in the pool, and the frame-count ceiling bounds the pooled
        // Frame structs. A frame that alone exceeds a budget (e.g. a
        // huge register window) was dropped by the early returns; its
        // buffers are freed, exactly as frames beyond the old
        // 16-frame cap were.
        self.vm_frame_pool.push(frame);
    }

    /// Take a frame out of the pool (or build a fresh one), settling
    /// the pool budget counters for the popped buffers so retained
    /// accounting only ever covers frames actually in the pool
    /// (#97/#142).
    fn vm_take_pooled_frame(&mut self) -> Frame {
        match self.vm_frame_pool.pop() {
            Some(f) => {
                // The frame leaves the pool; its retained buffers are
                // now the active frame's working storage, so they no
                // longer count against the retention budgets (#97).
                self.vm_frame_pool_register_slots -= f.registers.capacity();
                self.vm_frame_pool_retained_bytes -= vm_frame_pool_retained_bytes(&f);
                f
            }
            None => Frame {
                proto_id: 0,
                module_id: 0,
                ip: 0,
                last_ip: 0,
                registers: Vec::new(),
                loop_states: Vec::new(),
                captures: self.empty_captures.clone(),
                bound_params: Vec::new(),
                try_states: Vec::new(),
                caught_error: None,
                return_reg: None,
                call_line: 0,
                is_external_root: false,
                exit_line: 0,
            },
        }
    }

    /// Initialize a taken frame in place for its next activation
    /// (#142): shared by the by-value and already-pushed allocation
    /// paths so both establish identical clean windows.
    fn vm_prepare_frame(
        frame: &mut Frame,
        proto_id: usize,
        module_id: usize,
        reg_size: usize,
        bound_len: usize,
        bound_fill: bool,
        try_count: usize,
        captures: Captures,
        return_reg: Option<u16>,
        call_line: usize,
        external: bool,
        exit_line: usize,
    ) {
        frame.proto_id = proto_id;
        frame.module_id = module_id;
        frame.ip = 0;
        frame.last_ip = 0;
        // Pooled frames arrive from vm_recycle_frame with every slot
        // already cleared; fresh frames start with an empty register
        // vector, so one resize establishes the clean register window.
        frame.registers.resize(reg_size, None);
        frame.registers.truncate(reg_size);
        // Pooled frames arrive cleared by vm_recycle_frame; clear again
        // so no loop state can outlive the activation that created it
        // even if a frame reaches the pool by another path (#143). In
        // the shared prepare path this covers both the by-value and
        // already-pushed (#142) allocations.
        for state in &mut frame.loop_states {
            *state = None;
        }
        frame.captures = captures;
        frame.bound_params.clear();
        frame.bound_params.resize(bound_len, bound_fill);
        frame.try_states.clear();
        frame.try_states.resize_with(try_count, TryState::default);
        frame.caught_error = None;
        frame.return_reg = return_reg;
        frame.call_line = call_line;
        frame.is_external_root = external;
        frame.exit_line = exit_line;
    }

    fn vm_alloc_frame(
        &mut self,
        proto_id: usize,
        module_id: usize,
        reg_size: usize,
        bound_len: usize,
        try_count: usize,
        captures: Captures,
        return_reg: Option<u16>,
        call_line: usize,
        external: bool,
        exit_line: usize,
    ) -> Frame {
        let mut frame = self.vm_take_pooled_frame();
        Self::vm_prepare_frame(
            &mut frame, proto_id, module_id, reg_size, bound_len, false, try_count, captures,
            return_reg, call_line, external, exit_line,
        );
        frame
    }

    /// Allocate a frame directly in its `vm_frames` slot (#142):
    /// initialization and caller fill then write the pushed slot in
    /// place instead of filling a local that is pushed afterwards.
    fn vm_alloc_frame_pushed(
        &mut self,
        proto_id: usize,
        module_id: usize,
        reg_size: usize,
        bound_len: usize,
        bound_fill: bool,
        try_count: usize,
        captures: Captures,
        return_reg: Option<u16>,
        call_line: usize,
        external: bool,
        exit_line: usize,
    ) {
        let mut frame = self.vm_take_pooled_frame();
        Self::vm_prepare_frame(
            &mut frame, proto_id, module_id, reg_size, bound_len, bound_fill, try_count, captures,
            return_reg, call_line, external, exit_line,
        );
        self.vm_frames.push(frame);
    }

    fn vm_root_frame(&mut self, proto_id: usize, module_id: usize) -> Frame {
        let (size, try_count) = {
            let proto = &self.vm_protos[proto_id];
            (
                (proto.max_registers.max(proto.local_count).max(1)) as usize,
                proto.try_count as usize,
            )
        };
        self.vm_alloc_frame(
            proto_id,
            module_id,
            size,
            0,
            try_count,
            self.empty_captures.clone(),
            None,
            0,
            false,
            0,
        )
    }

    pub(in crate::interpreter) fn vm_run_repl(&mut self, stmts: &[Stmt]) -> IResult<Option<Value>> {
        let decls = super::super::extract_import_decls(stmts);
        let has_trailing_expr = stmts
            .last()
            .map(|s| matches!(s.kind, levitas_syntax::ast::StmtKind::Expr(_)))
            .unwrap_or(false);
        let mut loaded: Vec<super::super::LoadedModule> = Vec::new();
        let mut steps: Vec<InitStep> = Vec::new();
        if !decls.is_empty() {
            let (prepared_loaded, resolved) = self.prepare_repl_imports(stmts, &decls)?;
            loaded = prepared_loaded;
            // One shared planned set across decls: a dependency shared by
            // two imports initializes once, at its first step position.
            let mut planned: HashSet<usize> = HashSet::new();
            let by_id = super::super::loaded_module_index(&loaded);
            for decl in resolved {
                let dep_id = decl.dep_id.expect("resolved repl import");
                self.expand_module_init_steps(&mut loaded, &by_id, dep_id, &mut steps, &mut planned);
                steps.push(InitStep::Bind { importer: 0, decl });
            }
        }
        // The REPL input itself runs as the final module-init step of
        // the same root task, so top-level await in imports and in the
        // input suspends one task (SPEC 6.7/9.7).
        loaded.push(super::super::LoadedModule { id: 0, stmts: stmts.to_vec(), decls: Vec::new() });
        steps.push(InitStep::Run { module_id: 0, dynamic: true, flow_line_zero: false, repl_result: true });
        let loaded_ids: Vec<usize> = loaded.iter().map(|m| m.id).collect();
        match self.vm_drive_module_init(loaded, steps) {
            Ok(value) => Ok(if has_trailing_expr { Some(value) } else { None }),
            Err(err) => {
                // As with load-time failures: modules this input loaded
                // but never finished initializing leave the session cache
                // so a retry reloads them; initialized modules stay.
                self.evict_uninitialized_from_module_cache(&loaded_ids);
                Err(err)
            }
        }
    }

    pub(in crate::interpreter) fn vm_run_stmts(&mut self, stmts: &[Stmt]) -> IResult<()> {
        // Like the REPL path (vm_run_repl) minus the trailing-result
        // reporting: top-level import declarations must be resolved,
        // their dependencies initialized, and their bindings bound
        // into module 0 before the statements run, or imported names
        // are undefined at their first use (the lv test runner drives
        // scripts through this entry point).
        let decls = super::super::extract_import_decls(stmts);
        let mut loaded: Vec<super::super::LoadedModule> = Vec::new();
        let mut steps: Vec<InitStep> = Vec::new();
        if !decls.is_empty() {
            let (prepared_loaded, resolved) = self.prepare_repl_imports(stmts, &decls)?;
            loaded = prepared_loaded;
            let mut planned: HashSet<usize> = HashSet::new();
            let by_id = super::super::loaded_module_index(&loaded);
            for decl in resolved {
                let dep_id = decl.dep_id.expect("resolved import");
                self.expand_module_init_steps(&mut loaded, &by_id, dep_id, &mut steps, &mut planned);
                steps.push(InitStep::Bind { importer: 0, decl });
            }
        }
        loaded.push(super::super::LoadedModule { id: 0, stmts: stmts.to_vec(), decls: Vec::new() });
        steps.push(InitStep::Run { module_id: 0, dynamic: true, flow_line_zero: true, repl_result: false });
        let loaded_ids: Vec<usize> = loaded.iter().map(|m| m.id).collect();
        match self.vm_drive_module_init(loaded, steps) {
            Ok(_) => Ok(()),
            Err(err) => {
                // As in vm_run_repl: modules loaded but never finished
                // initializing leave the cache so a retry reloads them.
                self.evict_uninitialized_from_module_cache(&loaded_ids);
                Err(err)
            }
        }
    }

    pub(in crate::interpreter) fn call_vm_function_with_args(
        &mut self,
        f: Rc<VmFunctionVal>,
        positional: &[Value],
        keywords: &[(String, Value)],
        line: usize,
    ) -> IResult<Value> {
        if f.interpreter_id != 0 && f.interpreter_id != self.id {
            return Err(err_kind(line, "host", "cannot call function from a different interpreter"));
        }
        let is_async = self.vm_protos.get(f.proto_id).map(|p| p.is_async).unwrap_or(false);
        if is_async {
            // Lazy call (SPEC 6.7): binding checks 1-3 ran while building
            // the frame; defaults and body run only when the task starts.
            let frame = self.vm_build_callee_frame(&f, positional, keywords, line, None, true)?;
            return Ok(self.vm_make_task(TaskKind::VmFrame(frame), false));
        }
        // Synchronous VM-function call boundary safepoint (SPEC 6.7):
        // a pending unmasked request is delivered here, before the
        // callee frame executes. Async calls above are lazy creation,
        // not a boundary. (`OP_CALL` checks the same boundary inline
        // for its fast path.)
        if self.safepoint_checks_active {
            self.vm_check_safepoint(line)?;
        }
        let frame = self.vm_build_callee_frame(&f, positional, keywords, line, None, true)?;
        if self.current_task.is_none() && !self.driving {
            // External synchronous entry (embedding call_function or a
            // host callback invoked outside any task): run the function
            // as its own task scope so spawns attach to it and its owned
            // children drain before the call returns (SPEC 6.7).
            let handle = self.vm_make_task(TaskKind::VmFrame(frame), true);
            let key = Self::vm_task_key_of(&handle);
            self.vm_enqueue_task(key);
            return self.vm_drive_scheduler(key);
        }
        let base = self.vm_frames.len();
        self.vm_frames.push(frame);
        self.vm_run_until(base)
    }

    fn vm_build_callee_frame(
        &mut self,
        f: &Rc<VmFunctionVal>,
        positional: &[Value],
        keywords: &[(String, Value)],
        line: usize,
        return_reg: Option<u16>,
        external: bool,
    ) -> IResult<Frame> {
        // Phase A (#142): copy the small call scalars under a short
        // proto borrow so neither the arity precheck nor allocation
        // needs an `Rc<Proto>` clone; the fill re-borrows below.
        let (reg_size, param_count, try_count, self_slot, reads_self, needs_bound, required_until) = {
            let proto = self
                .vm_protos
                .get(f.proto_id)
                .ok_or_else(|| err_kind(line, "host", "function bytecode is no longer available"))?;
            if positional.len() > proto.params.len() {
                return Err(err_kind(
                    line,
                    "arity",
                    format!(
                        "function '{}' expects at most {} argument(s), got {}",
                        f.name.as_deref().unwrap_or("<function>"),
                        proto.params.len(),
                        positional.len()
                    ),
                ));
            }
            (
                (proto.max_registers.max(proto.local_count).max(1)) as usize,
                proto.params.len(),
                proto.try_count as usize,
                proto.self_slot,
                proto.reads_self,
                proto.needs_bound_params,
                proto.required_until,
            )
        };
        // Bound storage exists only when the default prologue can
        // read it or keywords need duplicate tracking (#142).
        let bound_sized = needs_bound || !keywords.is_empty();
        let bound_len = if bound_sized { param_count } else { 0 };
        let mut frame = self.vm_alloc_frame(
            f.proto_id,
            f.module_id,
            reg_size,
            bound_len,
            try_count,
            f.captures.clone(),
            return_reg,
            line,
            external,
            line,
        );
        match self.vm_fill_external_frame(
            &mut frame, f, positional, keywords, line, self_slot, reads_self, bound_sized, required_until,
        ) {
            Ok(()) => Ok(frame),
            // Recycle instead of dropping so a rejected call keeps
            // its buffers pooled for the next activation (#142).
            Err(e) => {
                self.vm_recycle_frame(frame);
                Err(e)
            }
        }
    }

    /// Fill a freshly allocated external-entry frame (#142). Error
    /// kinds/messages/lines and check order match the former
    /// inline body exactly; the all-supplied fast path skips the
    /// bound-parameter writes and the missing-parameter scan using
    /// precomputed proto metadata.
    fn vm_fill_external_frame(
        &self,
        frame: &mut Frame,
        f: &Rc<VmFunctionVal>,
        positional: &[Value],
        keywords: &[(String, Value)],
        line: usize,
        self_slot: Option<u16>,
        reads_self: bool,
        bound_sized: bool,
        required_until: u16,
    ) -> IResult<()> {
        let proto = self
            .vm_protos
            .get(f.proto_id)
            .ok_or_else(|| err_kind(line, "host", "function bytecode is no longer available"))?;
        let display_name = || f.name.as_deref().unwrap_or("<function>");
        if reads_self {
            if let Some(slot) = self_slot {
                frame.registers[slot as usize] = Some(Value::VmFunction(f.clone()));
            }
        }
        for (i, arg) in positional.iter().enumerate() {
            let pm = &proto.params[i];
            frame.registers[pm.slot as usize] = Some(arg.clone());
            if bound_sized {
                frame.bound_params[i] = true;
            }
        }
        let param_index = vm_kw_param_index(&proto.params, keywords.len());
        for (keyword, value) in keywords {
            let Some(idx) = vm_param_position(&proto.params, param_index.as_ref(), &keyword) else {
                return Err(err_kind(
                    line,
                    "arity",
                    format!("function '{}' got an unexpected keyword argument '{}'", display_name(), keyword),
                ));
            };
            if frame.bound_params[idx] {
                return Err(err_kind(
                    line,
                    "arity",
                    format!("function '{}' got multiple values for argument '{}'", display_name(), keyword),
                ));
            }
            frame.registers[proto.params[idx].slot as usize] = Some(value.clone());
            frame.bound_params[idx] = true;
        }
        let supplied = positional.len() + keywords.len();
        let covered = supplied == proto.params.len()
            || (keywords.is_empty() && positional.len() >= required_until as usize);
        if !covered {
            let mut missing: Vec<String> = Vec::new();
            for (i, p) in proto.params.iter().enumerate() {
                let bound = if bound_sized { frame.bound_params[i] } else { i < positional.len() };
                if !p.has_default && !bound {
                    missing.push(format!("'{}'", p.name));
                }
            }
            if !missing.is_empty() {
                return Err(err_kind(
                    line,
                    "arity",
                    format!(
                        "function '{}' missing required argument(s): {}",
                        display_name(),
                        missing.join(", ")
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Build a callee frame from call-site metadata and return it
    /// by value (async lazy calls and other task-bound entries).
    /// The synchronous `OP_CALL` path uses the pushed variant
    /// directly so the frame is filled in its `vm_frames` slot.
    fn vm_build_callee_frame_from_meta(
        &mut self,
        f: &Rc<VmFunctionVal>,
        caller_fi: usize,
        caller_proto: &Proto,
        meta: &CallMeta,
        line: usize,
        return_reg: Option<u16>,
        external: bool,
    ) -> IResult<Frame> {
        self.vm_push_callee_frame_from_meta(f, caller_fi, caller_proto, meta, line, return_reg, external)?;
        Ok(self.vm_frames.pop().expect("just-pushed callee frame"))
    }

    /// Push and fill a callee frame in place (#142). On any fill
    /// error the partially built frame is popped and recycled, so
    /// the caller's stack is exactly as before the call and the
    /// error (kind/message/line and check order) is unchanged.
    fn vm_push_callee_frame_from_meta(
        &mut self,
        f: &Rc<VmFunctionVal>,
        caller_fi: usize,
        caller_proto: &Proto,
        meta: &CallMeta,
        line: usize,
        return_reg: Option<u16>,
        external: bool,
    ) -> IResult<()> {
        let positional_count = meta.positional_count as usize;
        // Phase A (#142): arity precheck and small-scalar copy under
        // a short proto borrow -- no `Rc<Proto>` clone per call.
        let (reg_size, param_count, try_count, self_slot, reads_self, needs_bound, required_until) = {
            let proto = self
                .vm_protos
                .get(f.proto_id)
                .ok_or_else(|| err_kind(line, "host", "function bytecode is no longer available"))?;
            if positional_count > proto.params.len() {
                return Err(err_kind(
                    line,
                    "arity",
                    format!(
                        "function '{}' expects at most {} argument(s), got {}",
                        f.name.as_deref().unwrap_or("<function>"),
                        proto.params.len(),
                        positional_count
                    ),
                ));
            }
            (
                (proto.max_registers.max(proto.local_count).max(1)) as usize,
                proto.params.len(),
                proto.try_count as usize,
                proto.self_slot,
                proto.reads_self,
                proto.needs_bound_params,
                proto.required_until,
            )
        };
        // Bound storage exists only when the default prologue can
        // read it or keywords need duplicate tracking (#142). When
        // every parameter is supplied positionally the default
        // prologue still needs all-true entries, established with
        // one fill at allocation instead of per-argument writes.
        let bound_sized = needs_bound || !meta.keywords.is_empty();
        let bound_len = if bound_sized { param_count } else { 0 };
        let bound_fill = needs_bound && meta.keywords.is_empty() && positional_count == param_count;
        let frame_i = self.vm_frames.len();
        self.vm_alloc_frame_pushed(
            f.proto_id,
            f.module_id,
            reg_size,
            bound_len,
            bound_fill,
            try_count,
            f.captures.clone(),
            return_reg,
            line,
            external,
            line,
        );
        match self.vm_fill_pushed_frame_from_meta(
            f, frame_i, caller_fi, caller_proto, meta, line, self_slot, reads_self, bound_sized,
            bound_fill, required_until,
        ) {
            Ok(()) => Ok(()),
            Err(e) => {
                let frame = self.vm_frames.pop().expect("just-pushed callee frame");
                debug_assert_eq!(self.vm_frames.len(), frame_i);
                self.vm_recycle_frame(frame);
                Err(e)
            }
        }
    }

    /// Fill the just-pushed frame at `frame_i` from caller argument
    /// sources (#142). The callee proto is borrowed from the
    /// disjoint `vm_protos` field while caller registers are read
    /// and the pushed frame is written through `vm_frames`
    /// indexing; check order and errors match the former inline
    /// body exactly (per keyword: argument read, unexpected-name,
    /// then multiple-values).
    #[allow(clippy::too_many_arguments)]
    fn vm_fill_pushed_frame_from_meta(
        &mut self,
        f: &Rc<VmFunctionVal>,
        frame_i: usize,
        caller_fi: usize,
        caller_proto: &Proto,
        meta: &CallMeta,
        line: usize,
        self_slot: Option<u16>,
        reads_self: bool,
        bound_sized: bool,
        bound_fill: bool,
        required_until: u16,
    ) -> IResult<()> {
        let proto = self
            .vm_protos
            .get(f.proto_id)
            .ok_or_else(|| err_kind(line, "host", "function bytecode is no longer available"))?;
        let display_name = || f.name.as_deref().unwrap_or("<function>");
        let positional_count = meta.positional_count as usize;
        if reads_self {
            if let Some(slot) = self_slot {
                self.vm_frames[frame_i].registers[slot as usize] = Some(Value::VmFunction(f.clone()));
            }
        }
        for i in 0..positional_count {
            let arg = self.vm_arg_value(caller_fi, caller_proto, &meta.args[i], line)?;
            let slot = proto.params[i].slot as usize;
            self.vm_frames[frame_i].registers[slot] = Some(arg);
            if bound_sized && !bound_fill {
                self.vm_frames[frame_i].bound_params[i] = true;
            }
        }
        let param_index = vm_kw_param_index(&proto.params, meta.keywords.len());
        for (pos, keyword) in &meta.keywords {
            let value = self.vm_arg_value(caller_fi, caller_proto, &meta.args[*pos as usize], line)?;
            let Some(idx) = vm_param_position(&proto.params, param_index.as_ref(), keyword) else {
                return Err(err_kind(
                    line,
                    "arity",
                    format!("function '{}' got an unexpected keyword argument '{}'", display_name(), keyword),
                ));
            };
            if self.vm_frames[frame_i].bound_params[idx] {
                return Err(err_kind(
                    line,
                    "arity",
                    format!("function '{}' got multiple values for argument '{}'", display_name(), keyword),
                ));
            }
            let slot = proto.params[idx].slot as usize;
            self.vm_frames[frame_i].registers[slot] = Some(value);
            self.vm_frames[frame_i].bound_params[idx] = true;
        }
        let supplied = positional_count + meta.keywords.len();
        let covered = supplied == proto.params.len()
            || (meta.keywords.is_empty() && positional_count >= required_until as usize);
        if !covered {
            let mut missing: Vec<String> = Vec::new();
            for (i, p) in proto.params.iter().enumerate() {
                let bound = if bound_sized {
                    self.vm_frames[frame_i].bound_params[i]
                } else {
                    i < positional_count
                };
                if !p.has_default && !bound {
                    missing.push(format!("'{}'", p.name));
                }
            }
            if !missing.is_empty() {
                return Err(err_kind(
                    line,
                    "arity",
                    format!("function '{}' missing required argument(s): {}", display_name(), missing.join(", ")),
                ));
            }
        }
        Ok(())
    }

    // ---- main loop ---------------------------------------------------------

    /// The single tight dispatch loop (#141): one envelope serving
    /// both the synchronous runner and the task-slice runner. Common
    /// pure instructions complete inline on the current frame's
    /// register slice (no IResult<Step> round-trip, no line_for
    /// lookup; the frame is still re-indexed once per instruction to
    /// borrow that slice); everything else delegates to vm_step, whose
    /// result drives the frame-transition / error-handler refresh
    /// exactly as the former duplicated loops did. The frame ip and
    /// last_ip are synchronized on suspension and error so handler
    /// lookup and task resumption observe identical state.
    fn vm_dispatch_loop(&mut self, base_depth: usize) -> DispatchEnd {
        let mut dispatch = VmDispatch::new(self);
        loop {
            let Some(d) = dispatch.as_mut() else {
                return DispatchEnd::Failed(err_kind(0, "value", "internal error: empty VM stack"));
            };
            let mut start_ip = d.ip;
            if d.depth > 0 && self.vm_frames.len() == d.depth {
                let fi = d.depth - 1;
                // Single gate bool (#152): inactive iff no parent signal
                // is installed and no sticky request was recorded.
                let safepoint_inactive = !self.safepoint_checks_active;
                let sweep_armed = self.scoped_sweep_armed;
                let module_id = self.vm_frames[fi].module_id;
                let frame = &mut self.vm_frames[fi];
                // The frame's module-global slots for the #155
                // global fast arms; a missing module (invalid
                // frame state the slow arms would reject) gets
                // an empty slice so every global arm delegates.
                let mut empty_slots: [Option<Value>; 0] = [];
                let global_slots: &mut [Option<Value>] =
                    match self.modules.get_mut(module_id) {
                        Some(env) => &mut env.global_slots,
                        None => &mut empty_slots,
                    };
                let proto = &d.proto;
                let mut ip = d.ip;
                // Run consecutive fast instructions without re-entering
                // the outer dispatch bookkeeping (frame/proto/module
                // lookups, depth checks, VmDispatch access). Stop at the
                // first slow/wide instruction and let vm_step handle it.
                loop {
                    let Some(&word) = proto.code.get(ip) else { break };
                    if (word & 0xFF) as u8 == OP_WIDE {
                        break;
                    }
                    if !try_fast_step(
                        &mut frame.registers,
                        &frame.captures,
                        &mut frame.loop_states,
                        proto,
                        word,
                        ip,
                        &mut ip,
                        safepoint_inactive,
                        sweep_armed,
                        global_slots,
                    ) {
                        break;
                    }
                    #[cfg(feature = "vm-counters")]
                    self.exec_counters.record_step((word & 0xFF) as u8);
                }
                d.ip = ip;
                start_ip = ip;
            }
            let result = self.vm_step(&d.proto, &mut d.ip);
            match result {
                Ok(Step::Continue) => {
                    if self.vm_frames.len() != d.depth {
                        d.refresh(self);
                    }
                }
                Ok(Step::Finished(value)) => return DispatchEnd::Finished(value),
                Ok(Step::Suspended) => {
                    if self.vm_frames.len() == d.depth {
                        if let Some(frame) = self.vm_frames.last_mut() {
                            frame.last_ip = start_ip;
                            frame.ip = d.ip;
                        }
                    }
                    return DispatchEnd::Suspended;
                }
                Err(err) => {
                    if self.vm_frames.len() == d.depth {
                        if let Some(frame) = self.vm_frames.last_mut() {
                            frame.last_ip = start_ip;
                            frame.ip = d.ip;
                        }
                    }
                    if self.vm_frames.len() <= base_depth {
                        return DispatchEnd::Failed(err);
                    }
                    match self.vm_handle_error(err, base_depth) {
                        Ok(()) => match dispatch.as_mut() {
                            Some(d) => d.refresh(self),
                            None => dispatch = VmDispatch::new(self),
                        },
                        Err(err) => return DispatchEnd::Failed(err),
                    }
                }
            }
        }
    }

    fn vm_run_until(&mut self, base_depth: usize) -> IResult<Value> {
        match self.vm_dispatch_loop(base_depth) {
            DispatchEnd::Finished(value) => Ok(value),
            DispatchEnd::Suspended => {
                Err(err_kind(0, "task", "internal error: await suspended outside a task slice"))
            }
            DispatchEnd::Failed(err) => Err(err),
        }
    }

    fn vm_handle_error(&mut self, err: RuntimeError, base_depth: usize) -> IResult<()> {
        loop {
            if self.vm_frames.len() <= base_depth {
                return Err(err);
            }
            let fi = self.vm_frames.len() - 1;
            let proto_id = self.vm_frames[fi].proto_id;
            let proto = self.vm_protos[proto_id].clone();
            let ip = self.vm_frames[fi].last_ip as u32;
            let mut found: Option<ExceptionHandler> = None;
            for h in &proto.exception_table {
                if ip >= h.start && ip < h.end {
                    let replace = match &found {
                        None => true,
                        Some(prev) => h.start > prev.start || (h.start == prev.start && h.end < prev.end),
                    };
                    if replace {
                        found = Some(h.clone());
                    }
                }
            }
            if let Some(h) = found {
                let waterline = h.waterline as usize;
                if waterline < self.vm_frames[fi].registers.len() {
                    for slot in &mut self.vm_frames[fi].registers[waterline..] {
                        *slot = None;
                    }
                }
                match h.action {
                    HandlerAction::Catch => {
                        self.vm_frames[fi].caught_error = Some(err.to_value());
                        self.vm_frames[fi].ip = h.target as usize;
                    }
                    HandlerAction::Finally(tid) => {
                        let state = &mut self.vm_frames[fi].try_states[tid as usize];
                        state.completion = Completion::Error;
                        state.value = None;
                        state.line = err.line();
                        state.error = Some(err);
                        state.from_finally = false;
                        self.vm_frames[fi].ip = h.target as usize;
                    }
                }
                return Ok(());
            }
            if let Some(frame) = self.vm_frames.pop() {
                self.vm_recycle_frame(frame);
            }
        }
    }

    #[inline(always)]
    fn reg_get(&self, fi: usize, idx: u32) -> IResult<Value> {
        self.vm_frames[fi]
            .registers
            .get(idx as usize)
            .and_then(|v| v.clone())
            .ok_or_else(|| err_kind(0, "value", "internal error: read of unset VM register"))
    }

    /// Checked register read for operands that may be direct local slots.
    #[inline]
    fn reg_get_named(&self, fi: usize, proto: &Proto, idx: u32, line: usize) -> IResult<Value> {
        self.vm_frames[fi]
            .registers
            .get(idx as usize)
            .and_then(|v| v.clone())
            .ok_or_else(|| unset_reg_error(proto, idx, line))
    }

    /// Checked register borrow for operands consumed by reference
    /// (#156): identical unset-register error to [`Self::reg_get_named`]
    /// but hands out `&Value` so callers (OP_SLICE, OP_FORMAT) never
    /// clone the register value.
    #[inline]
    fn reg_ref_named<'a>(
        &'a self,
        fi: usize,
        proto: &Proto,
        idx: u32,
        line: usize,
    ) -> IResult<&'a Value> {
        self.vm_frames[fi]
            .registers
            .get(idx as usize)
            .and_then(|v| v.as_ref())
            .ok_or_else(|| unset_reg_error(proto, idx, line))
    }

    #[inline(always)]
    fn reg_set(&mut self, fi: usize, idx: u32, value: Value) {
        let slot = idx as usize;
        if slot >= self.vm_frames[fi].registers.len() {
            self.vm_frames[fi].registers.resize(slot + 1, None);
        }
        self.vm_frames[fi].registers[slot] = Some(value);
    }

    fn vm_return_frame(&mut self, value: Value) -> IResult<Step> {
        let frame = self.vm_frames.pop().expect("active frame");
        let return_reg = frame.return_reg;
        self.vm_recycle_frame(frame);
        if let Some(dest) = return_reg {
            if let Some(parent) = self.vm_frames.last_mut() {
                let slot = dest as usize;
                if slot >= parent.registers.len() {
                    parent.registers.resize(slot + 1, None);
                }
                parent.registers[slot] = Some(value);
            }
            Ok(Step::Continue)
        } else {
            Ok(Step::Finished(value))
        }
    }

    fn vm_flow_error(&mut self, flow: VmFlow, exit_line: usize, proto: &Proto) -> RuntimeError {
        let frame = self.vm_frames.pop().expect("active frame");
        let msg = match flow {
            VmFlow::Break => "'break' outside a loop",
            VmFlow::Continue => "'continue' outside a loop",
            VmFlow::Return => "'return' outside a function",
        };
        let line = if frame.return_reg.is_some() || frame.is_external_root {
            frame.call_line
        } else if proto.flow_line_zero {
            0
        } else {
            exit_line
        };
        self.vm_recycle_frame(frame);
        err_kind(line, "value", msg)
    }

    // ---- task scheduler (SPEC 6.7, single-isolate FIFO executor) -----------

    pub(in crate::interpreter) fn vm_task_key_of(handle: &Value) -> usize {
        match handle {
            Value::Task(rc) => Rc::as_ptr(rc) as usize,
            _ => 0,
        }
    }

    pub(in crate::interpreter) fn vm_task_runtime(&self, key: usize) -> Rc<RefCell<TaskRuntime>> {
        self.vm_task_runtime_opt(key).expect("registered task runtime")
    }

    /// Fetch a task's runtime handle by key: one hash lookup plus
    /// one `Rc` clone. Hot scheduler paths fetch once per key per
    /// operation and reuse the handle (#157) instead of repeating
    /// `vm_task_runtime` lookups for every field they touch; the
    /// `RefCell` borrow itself is still taken per phase (never held
    /// across slice execution or reentrant calls).
    pub(in crate::interpreter) fn vm_task_runtime_opt(&self, key: usize) -> Option<Rc<RefCell<TaskRuntime>>> {
        self.tasks.get(&key).cloned()
    }

    pub(in crate::interpreter) fn vm_register_task(&mut self, handle: Value, kind: TaskKind, internal: bool) -> usize {
        let key = Self::vm_task_key_of(&handle);
        let runtime = TaskRuntime {
            key,
            handle,
            state: TaskState::Unstarted,
            kind,
            queued: false,
            frames: Vec::new(),
            owner: None,
            children: OwnedChildren::new(),
            waiters: TaskWaiters::new(),
            outcome: None,
            pending_await: None,
            channel_wait: None,
            channel_delivery: None,
            host_op: None,
            body_outcome: None,
            pending_cancelled: false,
            shielded: false,
            cancel_at_start: false,
            close_started: false,
            cancelled_during_close: false,
            close_final: None,
            init: None,
            internal,
            external: None,
        };
        self.tasks.insert(key, Rc::new(RefCell::new(runtime)));
        if !internal {
            self.task_creations_since_sweep += 1;
            if self.task_creations_since_sweep >= 16 {
                self.scoped_sweep_armed = true;
            }
            self.creations_since_full_sweep += 1;
            self.nursery_tasks.insert(key);
            // #85: the sole user-task registration chokepoint (every
            // spawn/adopt/root path funnels through here via
            // `vm_make_task`/`vm_ensure_task`); internal tasks never
            // bump this, keeping the deep-scan gate closed for
            // handle-free scripts.
            self.user_task_registrations += 1;
        }
        key
    }

    pub(in crate::interpreter) fn vm_make_task(&mut self, kind: TaskKind, internal: bool) -> Value {
        let id = self.next_task_id;
        self.next_task_id += 1;
        let handle = Value::task(id);
        self.vm_register_task(handle.clone(), kind, internal);
        handle
    }

    /// Look up a task handle, registering a bare orphan shell on first
    /// sight (host-made `Value::task` handles carry no callable).
    fn vm_ensure_task(&mut self, handle: &Value) -> usize {
        let key = Self::vm_task_key_of(handle);
        if key != 0 && !self.tasks.contains_key(&key) {
            self.vm_register_task(handle.clone(), TaskKind::Orphan, false);
        }
        key
    }

    /// Register a task handle seen at a host/native boundary if it has
    /// no runtime yet (used by the deep boundary scan; await/spawn go
    /// through ``vm_ensure_task`` directly).
    pub(crate) fn ensure_task_registered(&mut self, handle: &Value) {
        self.vm_ensure_task(handle);
    }

    pub(in crate::interpreter) fn vm_enqueue_task(&mut self, key: usize) {
        if key == 0 {
            return;
        }
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_enqueue_runtime(key, &runtime);
    }

    /// Enqueue `key` at the ready tail using an already-fetched
    /// runtime handle (#157): ready-queue membership is the
    /// runtime's `queued` flag, so dedup, the completed check, and
    /// the flag set happen under one borrow with no registry lookup
    /// and no parallel `HashSet`. Semantics are exactly the former
    /// set-based gate: a task is pushed at most once while queued,
    /// and missing/completed tasks are never queued. Callers must
    /// not hold a borrow of this runtime across the call.
    pub(in crate::interpreter) fn vm_enqueue_runtime(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) {
        if key == 0 {
            return;
        }
        {
            let mut t = runtime.borrow_mut();
            if t.queued || matches!(t.state, TaskState::Completed) {
                return;
            }
            t.queued = true;
        }
        self.ready_queue.push_back(key);
    }

    /// The cooperative-cancellation error value (SPEC 6.7): kind
    /// `"cancelled"`, message `task cancelled`.
    fn vm_cancelled_error(line: usize) -> RuntimeError {
        err_kind(line, "cancelled", "task cancelled")
    }

    /// Whether `key` has a pending cancellation request that is not
    /// masked by shielding (SPEC 6.7 delivery rule).
    fn vm_task_unmasked_pending(&self, key: usize) -> bool {
        match self.vm_task_runtime_opt(key) {
            Some(runtime) => Self::vm_runtime_unmasked_pending(&runtime),
            None => false,
        }
    }

    /// Unmasked-pending test on an already-fetched runtime handle
    /// (#157): same predicate as `vm_task_unmasked_pending` without
    /// a registry lookup, for slice/await/channel paths that
    /// already hold the task's `Rc`.
    fn vm_runtime_unmasked_pending(runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        let t = runtime.borrow();
        t.pending_cancelled && !t.shielded
    }

    // The former `vm_current_unmasked_pending` key-based helper is
    // gone (#157): its only caller (await resumption in
    // `vm_run_slice`) now reads the running task's pending state
    // from the slice's already-fetched runtime handle.

    /// Cancellation-point check for a task (SPEC 6.7): raises the
    /// cancellation error when `key` has a pending request that is not
    /// shielded. This is the clean engine hook the future async
    /// channel operations (before committing a send or registering a
    /// receive waiter) and async host operations (before starting or
    /// while pending) call; the current slice uses it at await points,
    /// `yield_now`, scope/shield adoption, and VM safepoints.
    pub(in crate::interpreter) fn vm_check_task_cancelled(&self, key: usize, line: usize) -> IResult<()> {
        if self.vm_task_unmasked_pending(key) {
            Err(Self::vm_cancelled_error(line))
        } else {
            Ok(())
        }
    }

    /// VM cancellation safepoint for the current task (SPEC 6.7):
    /// delivery only — it never schedules, yields, or reorders the
    /// ready queue. Called at loop back-edges (plain `OP_LOOP_JUMP`,
    /// direct `continue`, and the final finally-dispatch `continue`
    /// resume) and synchronous VM-function call boundaries.
    #[inline]
    fn vm_check_safepoint(&mut self, line: usize) -> IResult<()> {
        // Fast path (#152): the single `safepoint_checks_active` bool is
        // true iff a parent signal is installed or any sticky request
        // was recorded, so while it is false no safepoint can deliver
        // and the task map is never touched. Once active, keep the
        // exact existing delivery check below.
        if !self.safepoint_checks_active {
            return Ok(());
        }
        self.apply_external_cancel();
        match self.current_task {
            Some(key) => self.vm_check_task_cancelled(key, line),
            None => Ok(()),
        }
    }

    /// If `key` is suspended at an await (or adoption) on an incomplete,
    /// non-shielded target and now has an unmasked pending request,
    /// cancel that pending operation: remove the waiter from the
    /// target (its cached outcome is not consumed or corrupted),
    /// preset a cancellation delivery, and requeue `key` at the ready
    /// tail so it resumes to raise the cancellation error at that
    /// await. This is the hook a cancelled channel waiter or host
    /// operation uses to detach without consuming a message. Returns
    /// whether the task was woken.
    /// Wake a cancelled waiter using the cancel-tree walk's
    /// already-fetched handle (#157): the walk fetched this task's
    /// runtime to stamp the request and reuses it here. The host-op
    /// screen, the await screen, the delivery preset, and the
    /// requeue all share this handle (borrows still scoped per
    /// phase). (The former key-based entry point had this walk as
    /// its only caller.)
    fn vm_wake_cancelled_waiter_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        // Async host operation (SPEC 10.6): a task suspended on a pending
        // operation with an unmasked request is requeued so its next
        // slice cancels/drops the operation and resumes cancelled.
        // Shielded tasks keep their in-flight operation untouched.
        let host_suspended = {
            let t = runtime.borrow();
            !matches!(t.state, TaskState::Completed) && t.pending_cancelled && !t.shielded && t.host_op.is_some()
        };
        if host_suspended {
            self.vm_enqueue_runtime(key, runtime);
            return true;
        }
        let (target_key, line) = {
            let t = runtime.borrow();
            if matches!(t.state, TaskState::Completed) || !t.pending_cancelled || t.shielded {
                return false;
            }
            match &t.pending_await {
                Some(p) if p.delivery.is_none() => (p.target, p.line),
                _ => return false,
            }
        };
        // One registry fetch for the target too; a missing target
        // blocks the wake exactly as before.
        let Some(target_runtime) = self.vm_task_runtime_opt(target_key) else { return false };
        let target_blocked = {
            let t = target_runtime.borrow();
            t.shielded || t.outcome.is_some() || matches!(t.state, TaskState::Completed)
        };
        if target_blocked {
            return false;
        }
        target_runtime.borrow_mut().waiters.remove(key);
        {
            let mut t = runtime.borrow_mut();
            if let Some(p) = &mut t.pending_await {
                if p.target == target_key && p.delivery.is_none() {
                    p.delivery = Some(Err(Self::vm_cancelled_error(line)));
                }
            }
        }
        self.vm_enqueue_runtime(key, runtime);
        true
    }

    /// If `key` is suspended on a std.channel operation and now has
    /// an unmasked pending request, cancel the core wait: the waiter
    /// entry is removed (a waiting send's snapshot is dropped, no
    /// message is consumed or reordered) and the task is requeued at
    /// the ready tail to complete with the cancellation error at its
    /// operation. An already-committed outcome handed back by
    /// `WaitToken::cancel` is stored as the delivery so committed
    /// success is never retroactively cancelled. Shielded tasks wait
    /// normally (delivery masked) and return false. This is also the
    /// path cross-isolate cancellation takes: apply_external_cancel
    /// runs vm_cancel_task_tree, which reaches channel-waiting
    /// descendants here.
    /// Cancel a channel waiter using the cancel-tree walk's
    /// already-fetched handle (#157): one fetch shared by the
    /// walk, the delivery store, and the requeue. (The former
    /// key-based entry point had this walk as its only caller.)
    fn vm_cancel_channel_waiter_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        let token = {
            let t = runtime.borrow();
            if matches!(t.state, TaskState::Completed) || !t.pending_cancelled || t.shielded {
                return false;
            }
            match &t.channel_wait {
                Some(wait) => wait.token.clone(),
                None => return false,
            }
        };
        match token.cancel() {
            UnregisterOutcome::Removed => {
                self.vm_enqueue_runtime(key, runtime);
                true
            }
            UnregisterOutcome::AlreadyCompleted(outcome) => {
                {
                    let mut t = runtime.borrow_mut();
                    if t.channel_delivery.is_none() {
                        t.channel_delivery = Some(outcome);
                    }
                }
                self.vm_enqueue_runtime(key, runtime);
                true
            }
        }
    }

    /// Drain thread-safe channel wake keys into the FIFO ready queue
    /// (SPEC 10.7): stale/completed/duplicate keys are filtered by
    /// vm_enqueue_task. Called at channel-operation points and by
    /// the scheduler loop, always on the isolate thread. Never
    /// initializes the wake sink for channel-free scripts.
    fn vm_drain_channel_wakes(&mut self) {
        let Some(queue) = self.channel_wakes_if_initialized() else { return };
        if queue.is_empty() {
            return;
        }
        let mut keys: VecDeque<usize> = VecDeque::new();
        queue.drain_into(&mut keys);
        for key in keys {
            self.vm_enqueue_task(key);
        }
    }

    /// Whether any task is suspended on a channel operation that an
    /// external holder could still complete: a pending condition
    /// for the scheduler's blocked wait (like a pending host
    /// operation), so a parent isolate blocked receiving from a
    /// child wakes on the channel waker instead of deadlocking.
    /// External interest is counted from the shared core itself:
    /// the global external-ref count exceeds this isolate's
    /// accounted references (its tracked wrappers plus one core
    /// waiter hold per waiting task here) only when another
    /// isolate or embedder holds a wrapper that may send, receive,
    /// or close. A purely local wait with no external holder can
    /// never progress (no local task is ready to run) and keeps
    /// the ordinary deadlock outcome instead of hanging.
    fn vm_has_pending_channel_waits(&self) -> bool {
        use std::collections::HashMap as StdHashMap;
        use std::collections::hash_map::Entry;
        // Distinct channels keyed by allocation pointer: one hash
        // insert per waiting task instead of a linear scan of a
        // deduped Vec, so the check stays linear in the number of
        // waiting tasks however many distinct channels they wait on.
        let mut waits: StdHashMap<usize, (Arc<ChannelShared>, u64)> = StdHashMap::new();
        for runtime in self.tasks.values() {
            let Ok(t) = runtime.try_borrow() else { continue };
            if let Some(wait) = &t.channel_wait {
                let key = Arc::as_ptr(&wait.channel) as usize;
                match waits.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert((wait.channel.clone(), 1));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().1 += 1;
                    }
                }
            }
        }
        for (key, (channel, waiters)) in waits {
            let tracked_wrappers = self
                .live_channels
                .get(&key)
                .map(|tracked| tracked.wrappers.len() as u64)
                .unwrap_or(0);
            let local_accounted = tracked_wrappers + waiters;
            if channel.external_ref_count() > local_accounted {
                return true;
            }
        }
        false
    }

    /// Record a sticky cancellation request on `root_key` and every
    /// live owned descendant, recursively (SPEC 6.7 `std.task.cancel`
    /// and scope-closing teardown). Idempotent: a task that already
    /// has the request keeps it. Shielded tasks record the request
    /// (masked) and propagation continues to their descendants.
    /// A task suspended at an await on a non-shielded incomplete
    /// target is woken to raise at that await; an unstarted task
    /// completes cancelled immediately without running. A request
    /// landing on a task already waiting in scope closing is flagged
    /// (`cancelled_during_close`) so closing switches to the abnormal
    /// cancellation path.
    pub(in crate::interpreter) fn vm_cancel_task_tree(&mut self, root_key: usize) {
        let mut stack = vec![root_key];
        let mut seen: HashSet<usize> = HashSet::new();
        while let Some(key) = stack.pop() {
            if !seen.insert(key) {
                continue;
            }
            // Fetch this node's runtime once (#157): the stamp
            // below, the unstarted completion, and the waiter/
            // channel wake helpers all reuse this handle.
            let Some(runtime) = self.vm_task_runtime_opt(key) else { continue };
            let (child_keys, unstarted, shielded, external_signal) = {
                let mut t = runtime.borrow_mut();
                if matches!(t.state, TaskState::Completed) {
                    continue;
                }
                let unstarted = matches!(t.state, TaskState::Unstarted);
                t.pending_cancelled = true;
                self.safepoint_checks_active = true;
                if t.body_outcome.is_some()
                    && t.close_started
                    && !t.shielded
                    && t.children.has_incomplete()
                {
                    t.cancelled_during_close = true;
                }
                // Inherent traversal work: every live child is about
                // to be visited by this cancel walk.
                let child_keys: Vec<usize> = t.children.incomplete_keys();
                let shielded = t.shielded;
                let external_signal = t.external.as_ref().map(|e| e.signal.clone());
                (child_keys, unstarted, shielded, external_signal)
            };
            // Cross-isolate cancellation (SPEC 10.7): forward the
            // sticky request to the child isolate thread (and, in the
            // child, recursively to its descendants / nested isolates).
            if let Some(signal) = &external_signal {
                signal.request_cancel();
            }
            if unstarted && !shielded {
                // Directly cancelled before ever starting (or a
                // defensive unstarted descendant): complete cancelled
                // without running defaults or body. Completion also
                // drives the owner's scope closing re-entrantly.
                self.vm_complete_task_rc(key, &runtime, Err(Self::vm_cancelled_error(0)));
                continue;
            }
            if unstarted && shielded {
                // Shielded tasks record the sticky request but delivery
                // is masked for their lifetime: an unstarted shield task
                // still runs and reports its normal result or ordinary
                // error (SPEC 6.7 Shielding). Propagate to any children
                // defensively, though an unstarted task normally has none.
                for child in child_keys.iter().rev() {
                    stack.push(*child);
                }
                continue;
            }
            self.vm_wake_cancelled_waiter_rc(key, &runtime);
            self.vm_cancel_channel_waiter_rc(key, &runtime);
            for child in child_keys.iter().rev() {
                stack.push(*child);
            }
        }
    }

    /// Engine side of `HostContext::check_cancelled` (SPEC 10.6).
    pub(in crate::interpreter) fn engine_check_cancelled(&mut self) -> Result<(), HostError> {
        self.apply_external_cancel();
        match self.current_task {
            Some(key) if self.vm_task_unmasked_pending(key) => Err(HostError::task_cancelled()),
            _ => Ok(()),
        }
    }
    pub(in crate::interpreter) fn vm_attach_child(&mut self, owner_key: usize, target_key: usize) {
        if owner_key == target_key {
            return;
        }
        // Fetch each runtime once (#157); both keys are registered
        // by every caller (current/owner task plus an ensured or
        // freshly made target), as the former repeated
        // `vm_task_runtime` calls required.
        let owner = self.vm_task_runtime(owner_key);
        let target = self.vm_task_runtime(target_key);
        self.vm_attach_child_rc(owner_key, &owner, target_key, &target);
    }

    /// `vm_attach_child` on already-fetched runtime handles (#157):
    /// await/adopt/spawn paths that hold both tasks' `Rc`s attach
    /// without repeating the registry lookups. Borrows of owner and
    /// target are scoped per phase exactly as in the key-based
    /// entry point.
    fn vm_attach_child_rc(&mut self, owner_key: usize, owner: &Rc<RefCell<TaskRuntime>>, target_key: usize, target: &Rc<RefCell<TaskRuntime>>) {
        if owner_key == target_key {
            return;
        }
        // Attachment inheritance (SPEC 6.7): a child attached to a
        // shielded owner inherits the shielded state; a child attached
        // to an owner with a pending request records that request and,
        // unless shielded, completes cancelled at its first start
        // without running defaults or body (`cancel_at_start`).
        let (owner_pending, owner_shielded) = {
            let o = owner.borrow();
            (o.pending_cancelled, o.shielded)
        };
        {
            let mut t = target.borrow_mut();
            if t.owner.is_some() {
                return;
            }
            t.owner = Some(owner_key);
            if owner_shielded {
                t.shielded = true;
            }
            if owner_pending {
                t.pending_cancelled = true;
                self.safepoint_checks_active = true;
                if !t.shielded {
                    t.cancel_at_start = true;
                }
            }
        }
        // Maintain the per-owner incomplete-child set (#51 F1) in
        // step with the owned-children attach below; the nursery
        // evictable check consults it instead of scanning the
        // owner's children. The indexed attach itself suppresses
        // a duplicate entry for an already-present child in O(1)
        // (#38; the `t.owner.is_some()` guard above already refuses
        // re-attaching an owned target to any owner).
        self.incomplete_owned_children
            .entry(owner_key)
            .or_default()
            .insert(target_key);
        let mut o = owner.borrow_mut();
        o.children.attach(target_key);
    }

    /// Mark an owned child's error observed for its owner (SPEC 6.7):
    /// called when the owner's own await actually delivers the child's
    /// outcome (inline for a completed target, at resumption for a
    /// suspended one). The bookkeeping entry is then released; the
    /// child's cached outcome stays available through its handle.
    /// A non-owner waiter has no entry here, so its await never clears
    /// the owner's obligation.
    fn vm_mark_observed(&mut self, owner_key: usize, target_key: usize) {
        match self.vm_task_runtime_opt(owner_key) {
            Some(runtime) => self.vm_mark_observed_rc(owner_key, &runtime, target_key),
            None => {}
        }
    }

    /// `vm_mark_observed` on the owner's already-fetched runtime
    /// handle (#157): await/adopt/resumption paths hold the
    /// awaiting task's `Rc` and observe through it directly.
    fn vm_mark_observed_rc(&mut self, owner_key: usize, owner_runtime: &Rc<RefCell<TaskRuntime>>, target_key: usize) {
        // Indexed observe (#38): clearing the error and releasing a
        // completed entry is O(1). No whole-list retain is needed:
        // completed entries are only ever created with an error
        // attached (vm_complete_task) and are released here when
        // observed, while successful/cancelled completions were
        // released at completion, so a completed entry with no
        // unobserved error never persists. The full-sweep prune
        // (prune_task_bookkeeping) remains the defensive guard.
        let removed_completed = owner_runtime.borrow_mut().children.mark_observed(target_key);
        if removed_completed {
            // Keep the per-owner incomplete-child set (#51 F1) in step
            // with the entry removal above (completed entries were
            // already removed at completion; this is defensive).
            if let Some(set) = self.incomplete_owned_children.get_mut(&owner_key) {
                set.remove(&target_key);
            }
        }
    }

    /// Finalize a task whose scope has closed: cache the outcome, drop
    /// its frames/kind, wake waiters FIFO at the ready tail, record the
    /// outcome in the owner's bookkeeping, and let the owner close.
    pub(in crate::interpreter) fn vm_complete_task(&mut self, key: usize, outcome: Result<Value, RuntimeError>) {
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_complete_task_rc(key, &runtime, outcome);
    }

    /// `vm_complete_task` on an already-fetched runtime handle
    /// (#157): the yield-now adoption paths in await/adopt already
    /// hold the target's `Rc` and complete it without a second
    /// registry lookup. The completing task's `queued` flag is
    /// deliberately left as-is: a stale ready-queue entry for a
    /// completed task is skipped at pop time (its flag is cleared
    /// there), exactly as the former queued-set entry behaved.
    fn vm_complete_task_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>, outcome: Result<Value, RuntimeError>) {
        let (owner, waiters, frames, pending_host_op) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            t.state = TaskState::Completed;
            t.outcome = Some(outcome.clone());
            t.kind = TaskKind::Orphan;
            t.init = None;
            t.pending_await = None;
            let pending_host_op = t.host_op.take();
            // Completed operations keep no waiter: dropping a still-
            // pending token here cancels its core entry (defensive;
            // normal completion already consumed the outcome).
            t.channel_wait = None;
            t.channel_delivery = None;
            t.body_outcome = None;
            // Release this task's own scope bookkeeping; its cached
            // outcome stays in `t.outcome` for reachable handles.
            // (The outcome already incorporates any unobserved child
            // error via vm_progress_close.)
            t.children.clear();
            t.external = None;
            t.close_final = None;
            t.cancel_at_start = false;
            t.pending_cancelled = false;
            let frames = std::mem::take(&mut t.frames);
            (t.owner, std::mem::take(&mut t.waiters), frames, pending_host_op)
        };
        // This task no longer tracks any children as an owner (#51 F1):
        // its owned-children bookkeeping was cleared above.
        self.incomplete_owned_children.remove(&key);
        for frame in frames {
            self.vm_recycle_frame(frame);
        }
        if let Some(mut pending) = pending_host_op {
            // Deterministic release (SPEC 10.6): a task completing with
            // an operation still attached cancels and drops it after
            // detaching its driver registration; stale wakes are then
            // ignored by generation.
            pending.op.cancel();
            self.vm_unregister_host_waker(&pending.waker);
            drop(pending);
        }
        // Retained for the progress-close below (#157): the
        // owner's handle is fetched once for the completion record
        // and reused for its scope-close progression.
        let mut owner_runtime: Option<Rc<RefCell<TaskRuntime>>> = None;
        if let Some(owner_key) = owner {
            // The completed child is no longer incomplete for its
            // owner (#51 F1), whether the entry below is removed or
            // retained as a completed unobserved-error entry.
            if let Some(set) = self.incomplete_owned_children.get_mut(&owner_key) {
                set.remove(&key);
            }
            owner_runtime = self.vm_task_runtime_opt(owner_key);
            if let Some(runtime) = &owner_runtime {
                let mut o = runtime.borrow_mut();
                // Indexed completion (#38): O(1) by child key, no
                // position scan or Vec removal shift. The owner
                // tracks only live children plus unobserved
                // non-cancellation errors (SPEC 6.7): a successful
                // or cancelled child is released now, while a
                // non-cancellation error is retained (in attachment
                // order) until the owner's own await observes it
                // or the owner's scope closes.
                match &outcome {
                    Err(err) if err.kind() != "cancelled" => {
                        o.children.complete_child(key, Some(err.clone()));
                    }
                    _ => {
                        o.children.complete_child(key, None);
                    }
                }
            }
        }
        let waiters = waiters.into_ordered_vec();
        for waiter in &waiters {
            let mut wake = false;
            let waiter_runtime = self.vm_task_runtime_opt(*waiter);
            if let Some(runtime) = &waiter_runtime {
                let mut t = runtime.borrow_mut();
                if let Some(p) = &mut t.pending_await {
                    if p.target == key && p.delivery.is_none() {
                        p.delivery = Some(outcome.clone());
                        wake = true;
                    }
                }
            }
            if wake {
                // Reuse the waiter's already-fetched handle for the
                // requeue (#157): no second lookup per woken waiter.
                if let Some(runtime) = &waiter_runtime {
                    self.vm_enqueue_runtime(*waiter, runtime);
                }
            }
        }
        if let Some(owner_key) = owner {
            // Observation is recorded when the owner's await actually
            // delivers this outcome at resumption (vm_run_slice), not
            // here at completion time, so a delivery trumped by a
            // pending cancellation does not falsely observe it.
            match &owner_runtime {
                Some(runtime) => self.vm_progress_close_rc(owner_key, runtime),
                None => self.vm_progress_close(owner_key),
            }
        }
        // Safepoint (SPEC 10.7): task completion may have made cycles
        // unreachable (frames/outcomes released above).
        self.scoped_cycle_safepoint();
    }

    /// Structured scope closing (SPEC 6.7): runs once the body outcome
    /// exists, before the task reports completion.
    ///
    /// - Normal completion waits for live children; an unobserved
    ///   non-cancellation child error (already present, or arriving
    ///   while closing) freezes the final outcome as the earliest such
    ///   error in child-ownership order, cancels all live children and
    ///   descendants, waits for them, and completes with it — teardown
    ///   errors/cancellations never replace the frozen outcome.
    /// - Abnormal completion (uncaught error or cancellation) freezes
    ///   the original error the same way.
    /// - Cancellation requested while a normally-completing task is
    ///   already waiting (`cancelled_during_close`) switches to the
    ///   abnormal cancellation path. A request that was already
    ///   pending before waiting began does not retroactively fail a
    ///   body that reached normal completion without another point.
    /// - Unawaited child cancellations and successful results never
    ///   fail the owner (their bookkeeping was released at completion).
    fn vm_progress_close(&mut self, key: usize) {
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_progress_close_rc(key, &runtime);
    }

    /// `vm_progress_close` on an already-fetched runtime handle
    /// (#157): the drive loop (popped task) and task completion
    /// (owner) already hold the closing task's `Rc`.
    fn vm_progress_close_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) {
        // Snapshot the closing state, and record that closing has begun.
        // This runs on every child completion, so it must not scan or
        // collect the children list (#38): "any live children?" is
        // the maintained incomplete count, and the live-key list is
        // collected only on the teardown path below, the one place
        // that needs to visit every live child. No task runs between
        // this snapshot and that collection (only the close_final
        // freeze write), so the deferred list is the same list the
        // former upfront snapshot produced.
        // The whole close progression reuses the one handle above
        // (#157): snapshot, freeze write, teardown list, and the
        // post-teardown recheck (still borrowing per phase, never
        // across a cancel walk).
        let (body, has_live, frozen, cancelled_during_close) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            let Some(body) = t.body_outcome.clone() else { return };
            t.close_started = true;
            let has_live = t.children.has_incomplete();
            let frozen = t.close_final.clone();
            let cancelled_during_close = t.cancelled_during_close;
            (body, has_live, frozen, cancelled_during_close)
        };
        // Decide the frozen teardown outcome on first entry to a
        // teardown path; an already-frozen outcome always stands.
        // The first unobserved error is the indexed attachment-order
        // selection (#38), consulted only where it can decide the
        // outcome (a normally-completing body that was not cancelled
        // during close); a body error or a during-close cancellation
        // freezes its own error regardless, as before.
        let final_err: Option<RuntimeError> = match frozen {
            Some(err) => Some(err),
            None => {
                let decided = match &body {
                    Err(err) => Some(err.clone()),
                    Ok(_) if cancelled_during_close => Some(Self::vm_cancelled_error(0)),
                    Ok(_) => runtime.borrow().children.first_unobserved_error()
                };
                if let Some(err) = &decided {
                    let mut t = runtime.borrow_mut();
                    if matches!(t.state, TaskState::Completed) {
                        return;
                    }
                    if t.close_final.is_none() {
                        t.close_final = Some(err.clone());
                    }
                }
                decided
            }
        };
        if let Some(err) = final_err {
            // Teardown: cancel every live child and its descendants
            // (idempotent), then wait for all of them to finish.
            // Collecting the live list is this path's inherent work:
            // each listed child is visited by the cancel walk.
            let live = runtime.borrow().children.incomplete_keys();
            for child in &live {
                self.vm_cancel_task_tree(*child);
            }
            // A synchronous unstarted-child completion above may have
            // re-entered and already completed this task.
            let (completed, still_live) = {
                let t = runtime.borrow();
                (
                    matches!(t.state, TaskState::Completed),
                    t.children.has_incomplete(),
                )
            };
            if completed || still_live {
                return;
            }
            self.vm_complete_task_rc(key, runtime, Err(err));
            return;
        }
        // Normal waiting: live children keep the scope open.
        if has_live {
            return;
        }
        match body {
            Ok(value) => self.vm_complete_task_rc(key, runtime, Ok(value)),
            Err(err) => self.vm_complete_task_rc(key, runtime, Err(err)),
        }
    }

    /// Run the restored frame segment until it finishes, fails, or
    /// suspends at an await. Errors already delivered by the scheduler
    /// (an awaited task's cached error) go through the same handler
    /// machinery as ordinary runtime errors.
    fn vm_run_segment(&mut self, base: usize) -> SliceResult {
        match self.vm_dispatch_loop(base) {
            DispatchEnd::Finished(value) => SliceResult::Finished(value),
            DispatchEnd::Suspended => SliceResult::Suspended,
            DispatchEnd::Failed(err) => SliceResult::Failed(err),
        }
    }

    fn vm_run_slice(&mut self, key: usize, task_runtime: &Rc<RefCell<TaskRuntime>>) {
        enum Start {
            Frames,
            Init(ModuleInitProgress),
            Instant(Result<Value, RuntimeError>),
            Invoke { callable: Value, args: Vec<Value> },
            AwaitTask(Value),
            HostOp(HostOpStart),
            HostOpResume,
            Adopt,
            External,
            ChannelSend { channel: Arc<ChannelShared>, value: Value, line: usize },
            ChannelReceive { channel: Arc<ChannelShared>, line: usize },
            ChannelWait,
        }
        // The drive loop fetched this handle once for the popped
        // key (#157); clone the Rc (no registry lookup) and reuse
        // it for every phase of this slice.
        let runtime = task_runtime.clone();
        let (start, mut saved_frames, pending, cancel_at_start) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            t.state = TaskState::Running;
            let pending = t.pending_await.take();
            let adopt_pending = pending.as_ref().map(|p| p.adopt).unwrap_or(false);
            if t.init.is_some() {
                let progress = t.init.take().expect("module init progress");
                let frames = std::mem::take(&mut t.frames);
                (Start::Init(progress), frames, pending, false)
            } else if t.host_op.is_some() {
                // Resuming a task suspended on a pending host operation:
                // the slice polls the operation (or cancels it when an
                // unmasked cancellation request is pending).
                (Start::HostOpResume, Vec::new(), pending, false)
            } else if t.channel_wait.is_some() {
                (Start::ChannelWait, Vec::new(), pending, false)
            } else if adopt_pending {
                // A scope/shield task resuming from adopting its
                // callable's returned task: no frames run; the delivery
                // becomes the body outcome below.
                (Start::Adopt, Vec::new(), pending, false)
            } else if !t.frames.is_empty() {
                (Start::Frames, std::mem::take(&mut t.frames), pending, false)
            } else {
                // First start from the bound kind. `cancel_at_start` is
                // only the inherited-at-attachment request (SPEC 6.7);
                // it is consumed here so later slices never re-trigger.
                let cancel_at_start = t.cancel_at_start && !t.shielded && pending.is_none();
                t.cancel_at_start = false;
                match std::mem::replace(&mut t.kind, TaskKind::Orphan) {
                    TaskKind::VmFrame(frame) => {
                        // `t.frames` is known empty in this branch, so
                        // the bound frame moves straight into the
                        // saved-frames buffer (formerly stored into
                        // `t.frames` and immediately taken back out).
                        (Start::Frames, vec![frame], pending, cancel_at_start)
                    }
                    TaskKind::HostOp(start) => (Start::HostOp(start), Vec::new(), pending, cancel_at_start),
                    TaskKind::Invoke { callable, args } => {
                        (Start::Invoke { callable, args }, Vec::new(), pending, cancel_at_start)
                    }
                    TaskKind::AwaitTask(target) => {
                        (Start::AwaitTask(target), Vec::new(), pending, cancel_at_start)
                    }
                    TaskKind::ModuleInit => (Start::Instant(Err(err_kind(0, "task", "internal error: module init task without progress"))), Vec::new(), pending, cancel_at_start),
                    TaskKind::YieldNow | TaskKind::Orphan => (Start::Instant(Ok(Value::None)), Vec::new(), pending, cancel_at_start),
                    TaskKind::ChannelSend { channel, value, line } => (Start::ChannelSend { channel, value, line }, Vec::new(), pending, false),
                    TaskKind::ChannelReceive { channel, line } => (Start::ChannelReceive { channel, line }, Vec::new(), pending, false),
                    TaskKind::External => (Start::External, Vec::new(), pending, cancel_at_start),
                }
            }
        };
        if matches!(start, Start::External) {
            // Parent handle for a child isolate: no local slice runs;
            // completion arrives through the insertion queue and
            // `vm_complete_task` finalizes this runtime there (after
            // joining the child thread). Checked before
            // `cancel_at_start` so an external task can never
            // complete locally without that join.
            runtime.borrow_mut().kind = TaskKind::External;
            return;
        }
        if matches!(start, Start::ChannelWait) {
            // Resumption of a suspended channel operation (SPEC
            // 10.7): consume the delivered outcome (a detached
            // committed delivery wins; otherwise the token's) and
            // settle it as this task's body outcome. Cancellation
            // reaches here as a Cancelled outcome (its waiter was
            // already removed by the cancellation path). A failed
            // materialization front-requeues the snapshot (see
            // vm_channel_outcome_result) so no message is lost.
            let (wait, delivery) = {
                let mut t = runtime.borrow_mut();
                (t.channel_wait.take(), t.channel_delivery.take())
            };
            let line = wait.as_ref().map(|w| w.line).unwrap_or(0);
            let send = wait.as_ref().map(|w| w.send).unwrap_or(false);
            let channel = wait.as_ref().map(|w| w.channel.clone());
            let outcome = delivery.or_else(|| wait.as_ref().and_then(|w| w.token.take_completion()));
            let result = self.vm_channel_outcome_result(send, channel.as_ref(), outcome, line);
            runtime.borrow_mut().body_outcome = Some(result);
            drop(wait);
            self.vm_drain_channel_wakes();
            return;
        }
        if let Start::ChannelSend { channel, value, line } = start {
            match self.vm_execute_channel_send(&runtime, &channel, value, line) {
                ChannelStart::Immediate(result) => {
                    runtime.borrow_mut().body_outcome = Some(result);
                }
                ChannelStart::Waiting(token) => {
                    token.set_waker(&channel_task_waker(&self.channel_wakes_handle(), key));
                    let completed = token.is_completed();
                    runtime.borrow_mut().channel_wait = Some(ChannelWait { token, line, send: true, channel });
                    if completed {
                        self.vm_enqueue_runtime(key, &runtime);
                    }
                }
            }
            self.vm_drain_channel_wakes();
            return;
        }
        if let Start::ChannelReceive { channel, line } = start {
            match self.vm_execute_channel_receive(&runtime, &channel, line) {
                ChannelStart::Immediate(result) => {
                    runtime.borrow_mut().body_outcome = Some(result);
                }
                ChannelStart::Waiting(token) => {
                    token.set_waker(&channel_task_waker(&self.channel_wakes_handle(), key));
                    let completed = token.is_completed();
                    runtime.borrow_mut().channel_wait = Some(ChannelWait { token, line, send: false, channel });
                    if completed {
                        self.vm_enqueue_runtime(key, &runtime);
                    }
                }
            }
            self.vm_drain_channel_wakes();
            return;
        }
        if cancel_at_start {
            // Inherited pending request at attachment: complete with
            // the cancellation error without running defaults or body
            // (the bound frame/callable is simply dropped).
            let line = saved_frames.first().map(|f| f.call_line).unwrap_or(0);
            for frame in saved_frames {
                self.vm_recycle_frame(frame);
            }
            drop(start);
            let mut t = runtime.borrow_mut();
            t.body_outcome = Some(Err(Self::vm_cancelled_error(line)));
            return;
        }
        if matches!(start, Start::External) {
            // Parent handle for a child isolate: no local slice runs;
            // completion arrives through the insertion queue and
            // `vm_complete_task` finalizes this runtime there.
            runtime.borrow_mut().kind = TaskKind::External;
            return;
        }
        if let Start::Instant(outcome) = start {
            let mut t = runtime.borrow_mut();
            t.body_outcome = Some(outcome);
            return;
        }
        let prev_current = self.current_task.replace(key);
        let base = self.vm_frames.len();
        let prev_base = self.active_slice_base.replace(base);
        // Drain (not consume) so the saved-frames buffer survives
        // empty below and can be reused for the move back (#157).
        for frame in saved_frames.drain(..) {
            self.vm_frames.push(frame);
        }
        let mut delivery_error: Option<RuntimeError> = None;
        let mut adopt_result: Option<SliceResult> = None;
        if let Some(p) = &pending {
            // A cross-isolate cancellation request may have arrived after
            // the scheduler's loop-top application; apply it before
            // deciding whether this await resumption is a cancellation
            // point (SPEC 6.7).
            self.apply_external_cancel();
            let target_shielded = p.target_shielded;
            // A suspended await is a cancellation point on resumption
            // when the waiter has an unmasked pending request and the
            // target is not shielded (SPEC 6.7): the pending operation
            // is cancelled instead of consuming the target's outcome
            // (which stays cached on the target handle). Awaiting a
            // shielded target is not interrupting; the waiter's pending
            // request applies at its next point after that await.
            // The running task is this slice's task, whose handle
            // is already in hand (#157); read its pending state
            // directly instead of a registry lookup by current key.
            let trumped = Self::vm_runtime_unmasked_pending(&runtime) && !target_shielded;
            if p.adopt {
                adopt_result = Some(match &p.delivery {
                    _ if trumped => SliceResult::Failed(Self::vm_cancelled_error(p.line)),
                    Some(Ok(value)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        SliceResult::Finished(value.clone())
                    }
                    Some(Err(err)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        SliceResult::Failed(err.clone())
                    }
                    None => SliceResult::Failed(err_kind(0, "task", "internal error: adoption resumed without delivery")),
                });
            } else if trumped {
                delivery_error = Some(Self::vm_cancelled_error(p.line));
            } else {
                match &p.delivery {
                    Some(Ok(value)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        let fi = base + p.frame_pos;
                        self.reg_set(fi, p.dest as u32, value.clone());
                    }
                    Some(Err(err)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        delivery_error = Some(err.clone());
                    }
                    None => {}
                }
            }
        }
        // Safepoint (SPEC 10.7): await resumption. Frames are back on
        // the VM stack, so their registers count as external roots.
        self.scoped_cycle_safepoint();
        let result = if let Some(adopted) = adopt_result {
            adopted
        } else {
            match start {
            Start::Frames => match delivery_error {
                Some(err) => match self.vm_handle_error(err, base) {
                    Ok(()) => self.vm_run_segment(base),
                    Err(err) => SliceResult::Failed(err),
                },
                None => self.vm_run_segment(base),
            },
            Start::Init(mut progress) => {
                let init_result = match delivery_error {
                    Some(err) => match self.vm_handle_error(err, base) {
                        Ok(()) => self.vm_run_init_progress(&mut progress, base),
                        Err(err) => SliceResult::Failed(err),
                    },
                    None => self.vm_run_init_progress(&mut progress, base),
                };
                {
                    let mut t = runtime.borrow_mut();
                    t.init = Some(progress);
                }
                init_result
            }
            Start::Invoke { callable, args } => {
                // Scope/shield body: invoke `callable(args...)` inside
                // this task (its fresh structured scope). A returned
                // task value is adopted; any other value is the result.
                let invoked = self.call_value_with_args(
                    &callable,
                    EvaluatedArgs { positional: args, keywords: Vec::new() },
                    0,
                );
                match invoked {
                    Err(err) => SliceResult::Failed(err),
                    Ok(value) => {
                        if matches!(value, Value::Task(_)) {
                            self.vm_adopt_invocation_result(key, &value)
                        } else {
                            SliceResult::Finished(value)
                        }
                    }
                }
            }
            Start::AwaitTask(target) => self.vm_adopt_invocation_result(key, &target),
            Start::HostOp(start) => self.vm_run_host_op_start(key, &runtime, start),
            Start::HostOpResume => self.vm_poll_host_op(&runtime),
            Start::Adopt => unreachable!("adoption resumption handled above"),
            Start::Instant(_) => unreachable!("instant starts returned above"),
            Start::External => unreachable!("external starts returned above"),
            Start::ChannelSend { .. } | Start::ChannelReceive { .. } | Start::ChannelWait => unreachable!("channel starts handled above"),
            }
        };
        // Move the slice segment back out of the VM stack (#157):
        // extend the drained saved-frames buffer (whose capacity
        // came from the task's own frames Vec) instead of collecting
        // the segment into a fresh Vec each slice. When suspended,
        // that buffer becomes the task's frames again; otherwise the
        // body outcome is stored first and the frames are recycled
        // after, in exactly the former order.
        saved_frames.extend(self.vm_frames.drain(base..));
        self.current_task = prev_current;
        self.active_slice_base = prev_base;
        let body_outcome = match &result {
            SliceResult::Suspended => None,
            SliceResult::Finished(value) => Some(Ok(value.clone())),
            SliceResult::Failed(err) => Some(Err(err.clone())),
        };
        {
            let mut t = runtime.borrow_mut();
            if matches!(result, SliceResult::Suspended) {
                t.frames = std::mem::take(&mut saved_frames);
            } else if let Some(outcome) = body_outcome {
                t.body_outcome = Some(outcome);
            }
        }
        for frame in saved_frames {
            self.vm_recycle_frame(frame);
        }
        if matches!(&result, SliceResult::Suspended) {
            // Safepoint (SPEC 10.7): await suspension. The suspended
            // task's frames are saved in its runtime and it stays a
            // forced root; abandoned cycles elsewhere are reclaimed.
            self.scoped_cycle_safepoint();
        }
    }

    /// Detach a waker from the configured driver, if any (SPEC 10.6).
    fn vm_unregister_host_waker(&self, waker: &HostWaker) {
        if let Some(driver) = &self.host_async_driver {
            driver.unregister_waker(waker);
        }
    }

    /// Poll the pending host operation of `key` once (SPEC 10.6): the
    /// operation is taken out of its runtime first, so no engine locks
    /// or borrows are held across `poll`, and `poll` receives only the
    /// engine-neutral `HostOpContext` (no way back into the engine).
    /// An unmasked pending cancellation is delivered here: cancel,
    /// unregister, drop, resume cancelled. Shielded tasks poll normally.
    fn vm_poll_host_op(&mut self, runtime: &Rc<RefCell<TaskRuntime>>) -> SliceResult {
        // The caller fetched this task's handle once (#157); the
        // operation is still taken out before any poll so no borrow
        // is held across it.
        let pending = runtime.borrow_mut().host_op.take();
        let Some(mut pending) = pending else {
            return SliceResult::Failed(err_kind(0, "task", "internal error: host-operation task resumed without a pending operation"));
        };
        let line = pending.line;
        self.apply_external_cancel();
        if Self::vm_runtime_unmasked_pending(runtime) {
            pending.op.cancel();
            self.vm_unregister_host_waker(&pending.waker);
            drop(pending);
            return SliceResult::Failed(Self::vm_cancelled_error(line));
        }
        let context = HostOpContext::with_driver(pending.waker.clone(), self.host_async_driver.clone());
        match pending.op.poll(&context) {
            Poll::Ready(Ok(value)) => {
                self.vm_unregister_host_waker(&pending.waker);
                drop(pending);
                self.register_cells_deep(&value);
                self.host_return_safepoint();
                SliceResult::Finished(value)
            }
            Poll::Ready(Err(e)) => {
                self.vm_unregister_host_waker(&pending.waker);
                drop(pending);
                SliceResult::Failed(host_err(line, &e))
            }
            Poll::Pending => {
                runtime.borrow_mut().host_op = Some(pending);
                SliceResult::Suspended
            }
        }
    }

    /// Start a lazy async host-operation task (SPEC 10.6): check for an
    /// unmasked pending cancellation before invoking the producer, run
    /// the producer once with a normal `HostContext` (it may call back
    /// into script while no runtime borrow is held), then complete on a
    /// ready result or attach the pending operation and poll it once.
    fn vm_run_host_op_start(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>, start: HostOpStart) -> SliceResult {
        let line = match &start {
            HostOpStart::Native { line, .. } => *line,
            HostOpStart::HostMethod { line, .. } => *line,
        };
        self.apply_external_cancel();
        if Self::vm_runtime_unmasked_pending(runtime) {
            return SliceResult::Failed(Self::vm_cancelled_error(line));
        }
        let started = match &start {
            HostOpStart::Native { func, args, .. } => {
                let mut ctx = self.host_context(line);
                func.start_async(&mut ctx, args)
            }
            HostOpStart::HostMethod { receiver, method, args, .. } => {
                let host = match receiver {
                    Value::Host(h) => h.clone(),
                    _ => return SliceResult::Failed(err_kind(line, "host", "async host method receiver is not a host value")),
                };
                let mut ctx = self.host_context(line);
                host.start_async_method(&mut ctx, method, args)
            }
        };
        drop(start);
        match started {
            Err(e) => SliceResult::Failed(host_err(line, &e)),
            Ok(AsyncNativeStart::Ready(Ok(value))) => {
                self.register_cells_deep(&value);
                self.host_return_safepoint();
                SliceResult::Finished(value)
            }
            Ok(AsyncNativeStart::Ready(Err(e))) => SliceResult::Failed(host_err(line, &e)),
            Ok(AsyncNativeStart::Pending(op)) => {
                self.apply_external_cancel();
                if Self::vm_runtime_unmasked_pending(runtime) {
                    let mut op = op;
                    op.cancel();
                    drop(op);
                    return SliceResult::Failed(Self::vm_cancelled_error(line));
                }
                let generation = self.next_host_op_generation;
                self.next_host_op_generation += 1;
                let queue = self.host_wakes.clone();
                let external_queue = self.external_queue.clone();
                // Unified cross-thread wake discipline (SPEC 10.6/10.7):
                // besides recording the host wake, bump the external
                // queue generation so a scheduler blocked in
                // `wait_for_change_since` wakes for host completions
                // exactly as it does for isolate completions/cancels.
                let waker = HostWaker::from_fn(move || {
                    queue.push(key, generation);
                    external_queue.notify_all();
                });
                let pending = PendingHostOp { op, waker, generation, line };
                runtime.borrow_mut().host_op = Some(pending);
                self.vm_poll_host_op(runtime)
            }
        }
    }

    /// Move wakes fired from any thread into the FIFO ready queue
    /// (SPEC 10.6/6.7): stale generations and completed tasks are
    /// ignored, and each task is enqueued at most once.
    fn vm_drain_host_wakes(&mut self) {
        for (key, generation) in self.host_wakes.take_all() {
            // One fetch per wake (#157): the generation/state check
            // and the requeue share the woken task's handle.
            let Some(runtime) = self.vm_task_runtime_opt(key) else { continue };
            let valid = {
                let t = runtime.borrow();
                !matches!(t.state, TaskState::Completed)
                    && t.host_op.as_ref().map(|p| p.generation == generation).unwrap_or(false)
            };
            if valid {
                self.vm_enqueue_runtime(key, &runtime);
            }
        }
    }

    /// Whether any task is suspended on a pending host operation (and
    /// can therefore still make progress when a wake arrives).
    fn vm_has_pending_host_ops(&self) -> bool {
        self.tasks.values().any(|r| matches!(r.try_borrow().map(|t| t.host_op.is_some()), Ok(true)))
    }

    /// Adoption for scope/shield tasks (SPEC 6.7): the callable
    /// invocation returned `target`, so the invoking task awaits and
    /// adopts it as its result. A completed target delivers inline
    /// (never a cancellation point). An incomplete shielded target is
    /// awaited normally even when the invoking task is pending. Any
    /// other incomplete target raises the cancellation error before
    /// attaching/starting/waiting when the invoking task has an
    /// unmasked pending request. An unstarted target starts as an
    /// owned child when it has no owner yet. The `yield_now` lazy task
    /// takes the usual yield path, as an adoption suspension.
    fn vm_adopt_invocation_result(&mut self, key: usize, target: &Value) -> SliceResult {
        let target_key = Self::vm_task_key_of(target);
        if target_key == key {
            return SliceResult::Failed(err_kind(0, "task", "task cannot await itself"));
        }
        self.vm_ensure_task(target);
        self.apply_external_cancel();
        // Fetch each runtime once, after the external-cancel
        // application (#157), and snapshot every target field this
        // operation needs under a single borrow. No task runs
        // between this snapshot and the actions below (the pending
        // check is read-only), so the snapshot substitutes exactly
        // for the former repeated lookups.
        let target_runtime = self.vm_task_runtime(target_key);
        let invoker_runtime = self.vm_task_runtime(key);
        let (outcome, target_shielded, target_unstarted, is_yield, has_owner) = {
            let t = target_runtime.borrow();
            let unstarted = matches!(t.state, TaskState::Unstarted);
            (
                t.outcome.clone(),
                t.shielded,
                unstarted,
                unstarted && matches!(t.kind, TaskKind::YieldNow) && t.owner.is_none(),
                t.owner.is_some(),
            )
        };
        if let Some(outcome) = outcome {
            self.vm_mark_observed_rc(key, &invoker_runtime, target_key);
            return match outcome {
                Ok(value) => SliceResult::Finished(value),
                Err(err) => SliceResult::Failed(err),
            };
        }
        if !target_shielded && Self::vm_runtime_unmasked_pending(&invoker_runtime) {
            return SliceResult::Failed(Self::vm_cancelled_error(0));
        }
        if is_yield {
            self.vm_attach_child_rc(key, &invoker_runtime, target_key, &target_runtime);
            self.vm_complete_task_rc(target_key, &target_runtime, Ok(Value::None));
            {
                let mut t = invoker_runtime.borrow_mut();
                t.pending_await = Some(PendingAwait {
                    target: target_key,
                    target_shielded,
                    frame_pos: 0,
                    dest: 0,
                    delivery: Some(Ok(Value::None)),
                    adopt: true,
                    line: 0,
                });
            }
            self.vm_enqueue_runtime(key, &invoker_runtime);
            return SliceResult::Suspended;
        }
        if !has_owner {
            self.vm_attach_child_rc(key, &invoker_runtime, target_key, &target_runtime);
        }
        if target_unstarted {
            target_runtime.borrow_mut().state = TaskState::Running;
            self.vm_enqueue_runtime(target_key, &target_runtime);
        }
        target_runtime.borrow_mut().waiters.register(key);
        {
            let mut t = invoker_runtime.borrow_mut();
            t.pending_await = Some(PendingAwait {
                target: target_key,
                target_shielded,
                frame_pos: 0,
                dest: 0,
                delivery: None,
                adopt: true,
                line: 0,
            });
        }
        SliceResult::Suspended
    }

    /// Drive resumable module initialization for the root task: bind,
    /// run (suspending at top-level awaits), and freeze steps in order.
    fn vm_run_init_progress(&mut self, progress: &mut ModuleInitProgress, base: usize) -> SliceResult {
        loop {
            let step = match progress.steps.get(progress.pos) {
                None => return SliceResult::Finished(progress.result.clone()),
                Some(step) => step.clone(),
            };
            match step {
                InitStep::Bind { importer, decl } => match self.bind_import_decl(importer, &decl) {
                    Ok(()) => progress.pos += 1,
                    Err(err) => return SliceResult::Failed(err),
                },
                InitStep::Freeze { module_id } => {
                    self.freeze_exports(module_id);
                    progress.pos += 1;
                }
                InitStep::Run { module_id, dynamic, flow_line_zero, repl_result } => {
                    if !progress.frame_started {
                        let Some(&loaded_pos) = progress.loaded_by_id.get(&module_id) else {
                            return SliceResult::Failed(err_kind(0, "value", "internal error: module not loaded"));
                        };
                        let loaded = &progress.loaded[loaded_pos];
                        let proto_id = match self.vm_compile_unit(&loaded.stmts, module_id, repl_result, dynamic, flow_line_zero) {
                            Ok(id) => id,
                            Err(err) => return SliceResult::Failed(err),
                        };
                        let frame = self.vm_root_frame(proto_id, module_id);
                        self.vm_frames.push(frame);
                        progress.frame_started = true;
                    }
                    match self.vm_run_segment(base) {
                        SliceResult::Finished(value) => {
                            progress.frame_started = false;
                            progress.result = value;
                            progress.pos += 1;
                        }
                        SliceResult::Suspended => return SliceResult::Suspended,
                        SliceResult::Failed(err) => return SliceResult::Failed(err),
                    }
                }
            }
        }
    }

    /// FIFO drive loop: run ready tasks at the tail discipline (SPEC
    /// 6.7 scheduling) until the root task completes, scope drained.
    pub(in crate::interpreter) fn vm_drive_scheduler(&mut self, root_key: usize) -> IResult<Value> {
        if self.driving {
            return Err(err_kind(0, "task", "internal error: nested scheduler drive"));
        }
        self.driving = true;
        // Fetch the root runtime once for the whole drive (#157):
        // the per-iteration completion check borrows this handle
        // instead of re-looking the root key up in the registry on
        // every loop turn. The root cannot be evicted from the
        // registry while driving (every caller holds its handle and
        // the collector forces running/queued/current tasks live),
        // so a missing fetch here stays missing exactly as the
        // former per-iteration lookup behaved. The outcome itself
        // is still cloned only once, at completion.
        let root_runtime = self.vm_task_runtime_opt(root_key);
        let mut final_outcome: Option<Result<Value, RuntimeError>> = None;
        while final_outcome.is_none() {
            // Snapshot the insertion-queue generation *before*
            // checking the external cancellation flag: a request (or
            // event push) landing after this check would otherwise
            // bump the generation before a later wait captures it
            // and the scheduler would sleep through the wake.
            // Waiting since this snapshot makes that ordering safe.
            let external_generation = self.external_queue.generation();
            // Cross-thread cancellation of this isolate's root (when
            // running as a spawned child) applies before each slice.
            self.apply_external_cancel();
            let root_done = root_runtime.as_ref().map(|r| {
                let t = r.borrow();
                match (&t.state, &t.outcome) {
                    (TaskState::Completed, Some(outcome)) => Some(outcome.clone()),
                    (TaskState::Completed, None) => Some(Err(err_kind(0, "task", "internal error: completed task without outcome"))),
                    _ => None,
                }
            });
            if let Some(Some(outcome)) = root_done {
                final_outcome = Some(outcome);
                break;
            }
            // Cross-thread completions (SPEC 10.7) and host-operation
            // wakes (SPEC 10.6) share one blocked-wait discipline:
            // drain both insertion queues whenever they hold entries,
            // and block on the external queue's condvar when no local
            // task is ready but external isolate work is pending or a
            // host operation is pending. Host wakers also bump the
            // external generation (see vm_run_host_op_start), so a
            // host wake, isolate completion, or cancellation signal
            // landing in the wait window flips the generation snapshot
            // taken at the top of this iteration and the wait returns
            // immediately -- no missed wake, no busy spin.
            self.vm_drain_host_wakes();
            self.vm_drain_channel_wakes();
            if self.external_queue.has_events() {
                self.process_external_events();
                continue;
            }
            if self.ready_queue.is_empty() {
                if self.external_queue.pending_count() > 0 || self.vm_has_pending_host_ops() || self.vm_has_pending_channel_waits() {
                    self.external_queue.wait_for_change_since(external_generation);
                    continue;
                }
                final_outcome = Some(Err(err_kind(0, "task", "deadlock: no ready tasks")));
                break;
            }
            let key = self.ready_queue.pop_front().expect("ready queue checked non-empty");
            // One fetch for the popped key (#157): clear its queued
            // flag before running (the former queued-set removal, so
            // the slice may requeue itself), skip completed/missing
            // tasks, and hand the same handle to the slice and the
            // body-outcome check below.
            let Some(runtime) = self.vm_task_runtime_opt(key) else { continue };
            runtime.borrow_mut().queued = false;
            if matches!(runtime.borrow().state, TaskState::Completed) {
                continue;
            }
            self.vm_run_slice(key, &runtime);
            let has_body = runtime.borrow().body_outcome.is_some();
            if has_body {
                self.vm_progress_close_rc(key, &runtime);
            }
        }
        self.driving = false;
        match final_outcome {
            Some(Ok(value)) => Ok(value),
            Some(Err(err)) => Err(err),
            None => Err(err_kind(0, "task", "internal error: scheduler drive ended without an outcome")),
        }
    }

    /// Create the root task for a module-initialization step sequence
    /// and drive the isolate to its completion (SPEC 6.7/10.7).
    pub(in crate::interpreter) fn vm_drive_module_init(&mut self, loaded: Vec<super::super::LoadedModule>, steps: Vec<InitStep>) -> IResult<Value> {
        let loaded_by_id = super::super::loaded_module_index(&loaded);
        let handle = self.vm_make_task(TaskKind::ModuleInit, true);
        let key = Self::vm_task_key_of(&handle);
        {
            let runtime = self.vm_task_runtime(key);
            runtime.borrow_mut().init = Some(ModuleInitProgress { loaded, loaded_by_id, steps, pos: 0, frame_started: false, result: Value::None });
            // Reuse the just-fetched handle for the enqueue (#157).
            self.vm_enqueue_runtime(key, &runtime);
        }
        self.vm_drive_scheduler(key)
    }

    /// Linearize dependency-first initialization (SPEC 9.5) into steps:
    /// each dependency expands (run + freeze), then binds into its
    /// importer, before the importer's own run step.
    pub(in crate::interpreter) fn expand_module_init_steps(
        &self,
        loaded: &mut [super::super::LoadedModule],
        by_id: &HashMap<usize, usize>,
        target_id: usize,
        steps: &mut Vec<InitStep>,
        planned: &mut HashSet<usize>,
    ) {
        if self.modules[target_id].initialized || planned.contains(&target_id) {
            return;
        }
        let Some(&pos) = by_id.get(&target_id) else { return };
        planned.insert(target_id);
        // Move this module's decls into their Bind steps instead of
        // cloning the decl list to recurse. Callers validate before
        // planning and the drive reads only `stmts` from `loaded`,
        // so visited modules' decl lists are left empty here.
        let decls = std::mem::take(&mut loaded[pos].decls);
        for decl in decls {
            let dep_id = decl.dep_id.expect("resolved import dependency");
            self.expand_module_init_steps(loaded, by_id, dep_id, steps, planned);
            steps.push(InitStep::Bind { importer: target_id, decl });
        }
        steps.push(InitStep::Run { module_id: target_id, dynamic: false, flow_line_zero: target_id == 0, repl_result: false });
        steps.push(InitStep::Freeze { module_id: target_id });
    }

    pub(in crate::interpreter) fn module_init_steps(&self, loaded: &mut [super::super::LoadedModule], target_id: usize) -> Vec<InitStep> {
        let mut steps = Vec::new();
        let mut planned = HashSet::new();
        let by_id = super::super::loaded_module_index(loaded);
        self.expand_module_init_steps(loaded, &by_id, target_id, &mut steps, &mut planned);
        steps
    }

    /// `await` semantics (SPEC 6.7): completed targets deliver inline
    /// and are never a cancellation point; unstarted targets attach as
    /// owned children and start at the ready tail; running targets
    /// suspend the current task as a FIFO waiter. The `yield_now` task
    /// completes inline and requeues the current task at the tail with
    /// a preset `none` delivery. With an unmasked pending request the
    /// cancellation error is delivered before attaching, starting, or
    /// waiting on an incomplete non-shielded target (including
    /// `yield_now`); awaiting a shielded target is not an interrupting
    /// cancellation point and resumes normally.
    fn vm_op_await(&mut self, fi: usize, dest: u16, target: &Value, line: usize) -> IResult<Step> {
        let Value::Task(rc) = target else {
            return Err(err_kind(line, "type", format!("await expects a task, got {}", target.type_name())));
        };
        let target_key = Rc::as_ptr(rc) as usize;
        let frame_pos = fi.saturating_sub(self.active_slice_base.unwrap_or(0));
        let Some(current_key) = self.current_task else {
            self.vm_ensure_task(target);
            let outcome = self.vm_task_runtime(target_key).borrow().outcome.clone();
            return match outcome {
                Some(Ok(value)) => {
                    self.reg_set(fi, dest as u32, value);
                    Ok(Step::Continue)
                }
                Some(Err(err)) => Err(err),
                None => Err(err_kind(line, "task", "await outside a running task")),
            };
        };
        if target_key == current_key {
            return Err(err_kind(line, "task", "task cannot await itself"));
        }
        self.vm_ensure_task(target);
        self.apply_external_cancel();
        // Fetch target and current runtimes once, after ensure +
        // external-cancel application (#157), and snapshot every
        // target field under one borrow. No task runs between this
        // snapshot and the registration actions below (the current
        // task's pending check is read-only), so the snapshot
        // substitutes exactly for the former repeated lookups of
        // outcome/shielded/owner on the target and pending/shielded
        // on the current task.
        let target_runtime = self.vm_task_runtime(target_key);
        let current_runtime = self.vm_task_runtime_opt(current_key);
        enum Screen {
            Completed(Result<Value, RuntimeError>),
            YieldDirect,
            Incomplete { unstarted: bool },
        }
        let (screen, target_shielded, target_has_owner) = {
            let t = target_runtime.borrow();
            let unstarted = matches!(t.state, TaskState::Unstarted);
            let screen = if let Some(outcome) = &t.outcome {
                Screen::Completed(outcome.clone())
            } else if unstarted && matches!(t.kind, TaskKind::YieldNow) && t.owner.is_none() {
                Screen::YieldDirect
            } else {
                Screen::Incomplete { unstarted }
            };
            (screen, t.shielded, t.owner.is_some())
        };
        if !matches!(screen, Screen::Completed(_)) && !target_shielded {
            // The vm_check_task_cancelled test on the current task,
            // read from its already-fetched handle (a missing current
            // runtime -- unreachable for a running task -- reads as
            // not pending, as the key-based check did).
            if let Some(current) = &current_runtime {
                if Self::vm_runtime_unmasked_pending(current) {
                    return Err(Self::vm_cancelled_error(line));
                }
            }
        }
        match screen {
            Screen::Completed(outcome) => {
                match &current_runtime {
                    Some(current) => self.vm_mark_observed_rc(current_key, current, target_key),
                    None => self.vm_mark_observed(current_key, target_key),
                }
                match outcome {
                    Ok(value) => {
                        self.reg_set(fi, dest as u32, value);
                        Ok(Step::Continue)
                    }
                    Err(err) => Err(err),
                }
            }
            Screen::YieldDirect => {
                // Suspend paths require the current runtime (the
                // former code fetched it with vm_task_runtime here).
                let current_runtime = current_runtime.expect("registered task runtime");
                self.vm_attach_child_rc(current_key, &current_runtime, target_key, &target_runtime);
                self.vm_complete_task_rc(target_key, &target_runtime, Ok(Value::None));
                {
                    let mut t = current_runtime.borrow_mut();
                    t.pending_await = Some(PendingAwait { target: target_key, target_shielded, frame_pos, dest, delivery: Some(Ok(Value::None)), adopt: false, line });
                }
                self.vm_enqueue_runtime(current_key, &current_runtime);
                Ok(Step::Suspended)
            }
            Screen::Incomplete { unstarted } => {
                let current_runtime = current_runtime.expect("registered task runtime");
                if !target_has_owner {
                    self.vm_attach_child_rc(current_key, &current_runtime, target_key, &target_runtime);
                }
                if unstarted {
                    target_runtime.borrow_mut().state = TaskState::Running;
                    self.vm_enqueue_runtime(target_key, &target_runtime);
                }
                target_runtime.borrow_mut().waiters.register(current_key);
                {
                    let mut t = current_runtime.borrow_mut();
                    t.pending_await = Some(PendingAwait { target: target_key, target_shielded, frame_pos, dest, delivery: None, adopt: false, line });
                }
                Ok(Step::Suspended)
            }
        }
    }

    /// Execute a started std.channel send (SPEC 10.7): unmasked
    /// pending cancellation fails before anything is built,
    /// committed, or enqueued; the value is transferred into a core
    /// snapshot (every send, even within one isolate); then the
    /// atomic registration commits, closes, or suspends FIFO.
    fn vm_execute_channel_send(&mut self, runtime: &Rc<RefCell<TaskRuntime>>, channel: &Arc<ChannelShared>, value: Value, line: usize) -> ChannelStart {
        // Cancellation checks read the caller's already-fetched
        // handle (#157), re-read after each external-cancel
        // application exactly as the key-based checks did.
        self.apply_external_cancel();
        if Self::vm_runtime_unmasked_pending(runtime) {
            return ChannelStart::Immediate(Err(Self::vm_cancelled_error(line)));
        }
        let resolver = super::super::ChannelTransferResolver::for_build(self.id);
        let snapshot = match TransferSnapshot::from_value_with(&value, &resolver) {
            Ok(snapshot) => snapshot,
            Err(e) => return ChannelStart::Immediate(Err(host_err(line, &e))),
        };
        // Register snapshot channel targets with the graph (weak
        // entries only; core registration manages edge counts).
        for target in snapshot.channel_handles() {
            self.channel_graph().register(&target);
        }
        self.apply_external_cancel();
        let cancelled = Self::vm_runtime_unmasked_pending(runtime);
        match channel.try_send(snapshot, cancelled) {
            Ok(TrySend::Committed) => ChannelStart::Immediate(Ok(Value::None)),
            Ok(TrySend::Waiting(token)) => ChannelStart::Waiting(token),
            Err(ChannelOpError::Cancelled) => ChannelStart::Immediate(Err(Self::vm_cancelled_error(line))),
            Err(ChannelOpError::SendOnClosed) => {
                ChannelStart::Immediate(Err(err_kind(line, "channel", SEND_ON_CLOSED_CHANNEL_MESSAGE)))
            }
            Err(e) => ChannelStart::Immediate(Err(host_err(line, &e.to_host_error()))),
        }
    }

    /// Execute a started std.channel receive (SPEC 10.7) with
    /// materialize-before-commit: the head message is peeked and
    /// materialized WITHOUT consuming it, so a materialization
    /// failure (e.g. a host Transfer restore error) errors this
    /// task while the message stays queued -- never lost, never
    /// reordered, edges unconverted. On success the real pop
    /// recognizes the same snapshot by id and delivers the
    /// already-materialized graph; a cross-isolate race that pops
    /// a different snapshot falls back to materializing the popped
    /// one, front-requeueing it on failure.
    fn vm_execute_channel_receive(&mut self, runtime: &Rc<RefCell<TaskRuntime>>, channel: &Arc<ChannelShared>, line: usize) -> ChannelStart {
        self.apply_external_cancel();
        if Self::vm_runtime_unmasked_pending(runtime) {
            return ChannelStart::Immediate(Err(Self::vm_cancelled_error(line)));
        }
        let mut peek_materialized: Option<(u64, Value)> = None;
        if let Some(peeked) = channel.peek_receive_snapshot() {
            match self.vm_materialize_snapshot_value(&peeked, line) {
                Ok(value) => peek_materialized = Some((peeked.id(), value)),
                Err(e) => return ChannelStart::Immediate(Err(e)),
            }
        }
        self.apply_external_cancel();
        let cancelled = Self::vm_runtime_unmasked_pending(runtime);
        match channel.try_receive(cancelled) {
            Ok(TryReceive::Received(snapshot)) => {
                if let Some((_peek_id, value)) = peek_materialized.filter(|(id, _)| *id == snapshot.id()) {
                    self.note_values_deep(&value);
                    ChannelStart::Immediate(Ok(Value::list(vec![Value::Bool(true), value])))
                } else {
                    match self.vm_materialize_snapshot_value(&snapshot, line) {
                        Ok(value) => {
                            self.note_values_deep(&value);
                            ChannelStart::Immediate(Ok(Value::list(vec![Value::Bool(true), value])))
                        }
                        Err(e) => {
                            channel.requeue_received_snapshot(snapshot);
                            ChannelStart::Immediate(Err(e))
                        }
                    }
                }
            }
            Ok(TryReceive::ClosedEmpty) => ChannelStart::Immediate(Ok(Self::channel_closed_empty())),
            Ok(TryReceive::Waiting(token)) => ChannelStart::Waiting(token),
            Err(ChannelOpError::Cancelled) => ChannelStart::Immediate(Err(Self::vm_cancelled_error(line))),
            Err(e) => ChannelStart::Immediate(Err(host_err(line, &e.to_host_error()))),
        }
    }

    fn channel_closed_empty() -> Value {
        Value::list(vec![Value::Bool(false), Value::None])
    }

    /// Materialize one received snapshot into a detached
    /// destination value through this isolate's channel resolver
    /// (fresh cells/types/functions; host policies). No registry
    /// noting happens here: callers note the delivered value only
    /// after commit is certain, so a discarded peek materialization
    /// never tracks wrappers whose external reference was never
    /// charged by a delivery conversion.
    fn vm_materialize_snapshot_value(&mut self, snapshot: &TransferSnapshot, line: usize) -> IResult<Value> {
        let resolver = self
            .channel_materialize_resolver(snapshot)
            .map_err(|e| host_err(line, &e))?;
        snapshot.materialize(&resolver).map_err(|e| host_err(line, &e))
    }

    /// Translate a completed channel wait outcome into the task's
    /// result (SPEC 10.7): committed sends complete none, received
    /// snapshots materialize (failures front-requeue the snapshot
    /// with exact edge rollback, then error), closed-empty yields
    /// [false, none], closed sends and cancellations raise their
    /// exact catchable errors.
    fn vm_channel_outcome_result(&mut self, send: bool, channel: Option<&Arc<ChannelShared>>, outcome: Option<WaitOutcome>, line: usize) -> Result<Value, RuntimeError> {
        match outcome {
            Some(WaitOutcome::Sent { .. }) if send => Ok(Value::None),
            Some(WaitOutcome::Sent { .. }) => Err(Self::vm_cancelled_error(line)),
            Some(WaitOutcome::Received { snapshot, .. }) => {
                match self.vm_materialize_snapshot_value(&snapshot, line) {
                    Ok(value) => {
                        self.note_values_deep(&value);
                        Ok(Value::list(vec![Value::Bool(true), value]))
                    }
                    Err(e) => {
                        if let Some(channel) = channel {
                            channel.requeue_received_snapshot(snapshot);
                        }
                        Err(e)
                    }
                }
            }
            Some(WaitOutcome::ClosedEmpty { .. }) => Ok(Self::channel_closed_empty()),
            Some(WaitOutcome::SendClosed { .. }) => Err(err_kind(line, "channel", SEND_ON_CLOSED_CHANNEL_MESSAGE)),
            Some(WaitOutcome::Cancelled) | None => Err(Self::vm_cancelled_error(line)),
        }
    }

    /// vm_method_call interception for std.channel methods (SPEC
    /// 7.1/10.7): send/receive build lazy unstarted operation tasks
    /// holding the shared handle (and the argument, whose transfer
    /// snapshot is built when the task starts); close() is the
    /// synchronous shared-handle exception -- no mutable place, any
    /// binding kind, idempotent -- followed by the guarded graph
    /// sweep. Arity/keyword rules are the uniform method rules
    /// (keywords were rejected by the caller paths); copy() never
    /// reaches here.
    fn vm_channel_method(&mut self, receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
        let shared = receiver.as_channel_shared().expect("channel receiver");
        self.note_channel_value(receiver);
        match id {
            MethodId::Send => {
                arity("send()", args, &[1], line)?;
                Ok(self.vm_make_task(TaskKind::ChannelSend { channel: shared, value: args[0].clone(), line }, false))
            }
            MethodId::Receive => {
                arity("receive()", args, &[0], line)?;
                Ok(self.vm_make_task(TaskKind::ChannelReceive { channel: shared, line }, false))
            }
            MethodId::Close => {
                arity("close()", args, &[0], line)?;
                shared.close();
                self.vm_drain_channel_wakes();
                self.collect_channel_graph();
                Ok(Value::None)
            }
            _ => Err(err_kind(line, "type", format!("channel has no method '{}'", method))),
        }
    }

    /// Engine side of `std.task.spawn` (SPEC 6.7): state checks, attach
    /// as an owned child of the current task, append to the ready tail.
    pub(in crate::interpreter) fn engine_task_spawn(&mut self, task: &Value) -> NativeResult {
        let Value::Task(_) = task else {
            return Err(HostError::type_error(format!("std.task.spawn() argument must be a task, got {}", task.type_name())));
        };
        self.apply_external_cancel();
        let key = self.vm_ensure_task(task);
        // One fetch for the spawned task (#157): state screen,
        // attach, Running stamp, and requeue share this handle.
        // The current task's handle is fetched once for the attach.
        let runtime = self.vm_task_runtime(key);
        let state = runtime.borrow().state;
        match state {
            TaskState::Completed => return Err(HostError::task("task has already completed")),
            TaskState::Running => return Err(HostError::task("task has already started")),
            TaskState::Unstarted => {}
        }
        let Some(current_key) = self.current_task else {
            return Err(HostError::task("std.task.spawn() called outside a running task"));
        };
        let current_runtime = self.vm_task_runtime(current_key);
        self.vm_attach_child_rc(current_key, &current_runtime, key, &runtime);
        runtime.borrow_mut().state = TaskState::Running;
        self.vm_enqueue_runtime(key, &runtime);
        Ok(task.clone())
    }

    /// Create the unstarted lazy task for an async native function call
    /// (SPEC 10.6): arity/keyword checks already ran at the call site;
    /// the producer runs only when this task starts.
    pub(in crate::interpreter) fn engine_make_async_native_task(
        &mut self,
        func: Rc<NativeFnVal>,
        args: Vec<Value>,
        line: usize,
    ) -> Value {
        self.vm_make_task(TaskKind::HostOp(HostOpStart::Native { func, args, line }), false)
    }

    /// Create the unstarted lazy task for an async host-method call
    /// (SPEC 10.6): arity/closed checks already ran at the call site;
    /// the producer runs only when this task starts.
    pub(in crate::interpreter) fn engine_make_async_host_method_task(
        &mut self,
        receiver: Value,
        method: String,
        args: Vec<Value>,
        line: usize,
    ) -> Value {
        self.vm_make_task(TaskKind::HostOp(HostOpStart::HostMethod { receiver, method, args, line }), false)
    }

    /// Engine side of `std.task.yield_now` (SPEC 6.7): a fresh unstarted
    /// lazy task; awaiting it requeues the waiter at the ready tail.
    pub(in crate::interpreter) fn engine_task_yield_now(&mut self) -> Value {
        self.vm_make_task(TaskKind::YieldNow, false)
    }

    /// Engine side of `std.task.cancel` (SPEC 6.7): record a sticky
    /// pending request on the task and all owned descendants. An
    /// unstarted non-shielded task completes cancelled without running;
    /// an unstarted shielded task records the masked request and runs
    /// normally when started; a completed task is an idempotent no-op.
    /// Returns `none`.
    pub(in crate::interpreter) fn engine_task_cancel(&mut self, task: &Value) -> NativeResult {
        let Value::Task(_) = task else {
            return Err(HostError::type_error(format!(
                "std.task.cancel() argument must be a task, got {}",
                task.type_name()
            )));
        };
        let key = self.vm_ensure_task(task);
        if matches!(self.vm_task_runtime(key).borrow().state, TaskState::Completed) {
            return Ok(Value::None);
        }
        self.vm_cancel_task_tree(key);
        Ok(Value::None)
    }

    /// Engine side of `std.task.scope`/`std.task.shield` (SPEC 6.7):
    /// a new unstarted task bound to the callable and positional args;
    /// `shielded` stamps the shield for the task's lifetime (owned
    /// descendants inherit it at attachment).
    pub(in crate::interpreter) fn engine_task_scope(
        &mut self,
        callable: &Value,
        args: &[Value],
        shielded: bool,
    ) -> NativeResult {
        let is_callable = matches!(
            callable,
            Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_)
        );
        if !is_callable {
            let name = if shielded { "shield" } else { "scope" };
            return Err(HostError::type_error(format!(
                "std.task.{}() first argument must be callable, got {}",
                name,
                callable.type_name()
            )));
        }
        let handle = self.vm_make_task(TaskKind::Invoke {
            callable: callable.clone(),
            args: args.to_vec(),
        }, false);
        if shielded {
            let key = Self::vm_task_key_of(&handle);
            self.vm_task_runtime(key).borrow_mut().shielded = true;
        }
        Ok(handle)
    }

    // Slow/complex instruction path (#141): the tight dispatch loop
    // handles common pure instructions inline (see try_fast_step),
    // so this giant match is no longer #[inline(always)]-duplicated
    // into every caller loop; it computes the source line once and
    // implements full semantics (errors, safepoints, suspension).
    fn vm_step(&mut self, proto: &Proto, ip: &mut usize) -> IResult<Step> {
        let depth = self.vm_frames.len();
        if depth == 0 {
            return Err(err_kind(0, "value", "internal error: empty VM stack"));
        }
        let fi = depth - 1;
        let start_ip = *ip;
        let (op, a, b, c, next_ip, word) = decode_instruction(&proto.code, start_ip)?;
        #[cfg(feature = "vm-counters")]
        self.exec_counters.record_step(op);
        *ip = next_ip;
        let line = proto.line_for(start_ip);
        let actual_ip = next_ip - 1;
        // Frame `ip`/`last_ip` stay in the dispatch loop's local cursor
        // during straight-line execution; they are synchronized when a
        // frame is pushed/popped, suspended, or reports an error.
        // VM cancellation safepoints (SPEC 6.7) are checked inside
        // `OP_LOOP_JUMP` and synchronous `OP_CALL` only.

        match op {
            OP_LOAD_CONST => {
                let value = proto.constants[b as usize].clone();
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_LOAD_NONE => self.vm_frames[fi].registers[a as usize] = Some(Value::None),
            OP_LOAD_TRUE => self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(true)),
            OP_LOAD_FALSE => self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(false)),
            OP_LOAD_LOCAL => {
                let slot = b as usize;
                let value = self.vm_frames[fi].registers[slot].clone().ok_or_else(|| {
                    uninitialized_error(line, proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>"))
                })?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_STORE_LOCAL => {
                let value = self.vm_frames[fi].registers[b as usize].clone();
                self.vm_frames[fi].registers[a as usize] = value;
            }
            OP_LOAD_CAPTURE => {
                let idx = b as usize;
                let value = self.vm_frames[fi].captures.get(idx).and_then(|v| v.clone()).ok_or_else(|| {
                    uninitialized_error(line, proto.capture_names.get(idx).map(|s| s.as_str()).unwrap_or("<capture>"))
                })?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_LOAD_GLOBAL => {
                let slot = b as usize;
                let module_id = self.vm_frames[fi].module_id;
                let value = match self.modules[module_id].global_slots.get(slot).and_then(|v| v.clone()) {
                    Some(v) => v,
                    None => {
                        let name = self.modules[module_id]
                            .global_names
                            .get(slot)
                            .cloned()
                            .unwrap_or_else(|| "<global>".to_string());
                        return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)));
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_STORE_GLOBAL => {
                let value = self.vm_frames[fi].registers[b as usize].take();
                let module_id = self.vm_frames[fi].module_id;
                let slot = a as usize;
                if slot >= self.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.modules[module_id].global_slots[slot] = value;
            }
            OP_LOAD_IMPORT => {
                let name = &proto.names[b as usize];
                let module_id = self.vm_frames[fi].module_id;
                let value = self.modules[module_id]
                    .imports
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", name)))?;
                self.reg_set(fi, a, value);
            }
            OP_LOAD_NAME => {
                let name = proto.names[b as usize].clone();
                let module_id = self.vm_frames[fi].module_id;
                let value = {
                    let env = &self.modules[module_id];
                    if let Some(v) = env.global_get(&name) {
                        Some(v.clone())
                    } else if let Some(v) = env.imports.get(&name) {
                        Some(v.clone())
                    } else if let Some(s) = builtin_static(&name) {
                        Some(Value::BuiltinRef(s))
                    } else {
                        None
                    }
                };
                match value {
                    Some(v) => self.reg_set(fi, a, v),
                    None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name))),
                }
            }
            OP_LOAD_UNDEFINED => {
                let name = &proto.names[a as usize];
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)));
            }
            OP_CLEAR_TEMPS => {
                // a=base, b=exclusive end (0 = frame end, legacy).
                self.vm_clear_temps_range(fi, a as usize, b as usize);
            }
            OP_UNARY_NEG | OP_UNARY_NOT | OP_UNARY_BITNOT => {
                let uop = match op {
                    OP_UNARY_NEG => UnaryOp::Neg,
                    OP_UNARY_NOT => UnaryOp::Not,
                    _ => UnaryOp::BitNot,
                };
                let out = {
                    let v = self.vm_frames[fi].registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    match fast_unary_value(op, v) {
                        Some(out) => out,
                        None => apply_unary(uop, v, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_ADD | OP_SUB | OP_MUL | OP_DIV | OP_REM | OP_POW | OP_BITAND | OP_BITOR
            | OP_BITXOR | OP_SHL | OP_SHR | OP_EQ | OP_NOT_EQ | OP_LT | OP_LT_EQ | OP_GT
            | OP_GT_EQ | OP_IN => {
                let bop = match op {
                    OP_ADD => BinaryOp::Add,
                    OP_SUB => BinaryOp::Sub,
                    OP_MUL => BinaryOp::Mul,
                    OP_DIV => BinaryOp::Div,
                    OP_REM => BinaryOp::Rem,
                    OP_POW => BinaryOp::Pow,
                    OP_BITAND => BinaryOp::BitAnd,
                    OP_BITOR => BinaryOp::BitOr,
                    OP_BITXOR => BinaryOp::BitXor,
                    OP_SHL => BinaryOp::Shl,
                    OP_SHR => BinaryOp::Shr,
                    OP_EQ => BinaryOp::Eq,
                    OP_NOT_EQ => BinaryOp::NotEq,
                    OP_LT => BinaryOp::Lt,
                    OP_LT_EQ => BinaryOp::LtEq,
                    OP_GT => BinaryOp::Gt,
                    OP_GT_EQ => BinaryOp::GtEq,
                    _ => BinaryOp::In,
                };
                let out = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let r = frame.registers[c as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, c, line))?;
                    match fast_binary_value(op, l, r) {
                        Some(out) => out,
                        None => apply_binary(bop, l, r, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_ADD_CONST | OP_SUB_CONST | OP_MUL_CONST | OP_DIV_CONST | OP_REM_CONST
            | OP_POW_CONST | OP_BITAND_CONST | OP_BITOR_CONST | OP_BITXOR_CONST
            | OP_SHL_CONST | OP_SHR_CONST | OP_EQ_CONST | OP_NOT_EQ_CONST | OP_LT_CONST
            | OP_LT_EQ_CONST | OP_GT_CONST | OP_GT_EQ_CONST | OP_IN_CONST => {
                let bop = match op {
                    OP_ADD_CONST => BinaryOp::Add,
                    OP_SUB_CONST => BinaryOp::Sub,
                    OP_MUL_CONST => BinaryOp::Mul,
                    OP_DIV_CONST => BinaryOp::Div,
                    OP_REM_CONST => BinaryOp::Rem,
                    OP_POW_CONST => BinaryOp::Pow,
                    OP_BITAND_CONST => BinaryOp::BitAnd,
                    OP_BITOR_CONST => BinaryOp::BitOr,
                    OP_BITXOR_CONST => BinaryOp::BitXor,
                    OP_SHL_CONST => BinaryOp::Shl,
                    OP_SHR_CONST => BinaryOp::Shr,
                    OP_EQ_CONST => BinaryOp::Eq,
                    OP_NOT_EQ_CONST => BinaryOp::NotEq,
                    OP_LT_CONST => BinaryOp::Lt,
                    OP_LT_EQ_CONST => BinaryOp::LtEq,
                    OP_GT_CONST => BinaryOp::Gt,
                    OP_GT_EQ_CONST => BinaryOp::GtEq,
                    _ => BinaryOp::In,
                };
                let out = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let r = &proto.constants[c as usize];
                    match fast_binary_value(op, l, r) {
                        Some(out) => out,
                        None => apply_binary(bop, l, r, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_BINARY_SRC => {
                let meta = &proto.binary_srcs[b as usize];
                let (lhs, rhs) = if meta.rhs_first {
                    let rhs = self.vm_value_source(fi, proto, &meta.rhs, line)?;
                    let lhs = self.vm_value_source(fi, proto, &meta.lhs, line)?;
                    (lhs, rhs)
                } else {
                    let lhs = self.vm_value_source(fi, proto, &meta.lhs, line)?;
                    let rhs = self.vm_value_source(fi, proto, &meta.rhs, line)?;
                    (lhs, rhs)
                };
                let out = match binary_opcode_of(meta.op)
                    .and_then(|opc| fast_binary_value(opc, &lhs, &rhs))
                {
                    Some(out) => out,
                    None => apply_binary(meta.op, &lhs, &rhs, line)?,
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_TRUTHY => {
                let out = match &self.vm_frames[fi].registers[b as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, b, line)),
                };
                self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(out));
            }
            OP_JUMP_IF_CMP => {
                let meta = &proto.cmp_branches[a as usize];
                let result = {
                    let frame = &self.vm_frames[fi];
                    let lhs_computed: Value;
                    let l = match &meta.lhs {
                        CmpLhs::Reg(reg) => frame.registers[*reg as usize]
                            .as_ref()
                            .ok_or_else(|| unset_reg_error(proto, *reg as u32, line))?,
                        CmpLhs::BinaryConst { op, reg, k, line: inner_line } => {
                            let left = frame.registers[*reg as usize].as_ref().ok_or_else(|| {
                                unset_reg_error(proto, *reg as u32, *inner_line as usize)
                            })?;
                            lhs_computed = apply_binary(
                                *op,
                                left,
                                &proto.constants[*k as usize],
                                *inner_line as usize,
                            )?;
                            &lhs_computed
                        }
                    };
                    let r = match &meta.rhs {
                        CmpRhs::Reg(reg) => frame.registers[*reg as usize]
                            .as_ref()
                            .ok_or_else(|| unset_reg_error(proto, *reg as u32, line))?,
                        CmpRhs::Const(idx) => &proto.constants[*idx as usize],
                    };
                    apply_binary(meta.op, l, r, line)?
                };
                if result.truthy() == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_JUMP_IF_RANGE_CHAIN => {
                let meta = &proto.range_branches[a as usize];
                let mut out = false;
                for check in &meta.checks {
                    let v = self.reg_get_named(fi, proto, check.reg as u32, check.low_line as usize)?;
                    let zero = Value::int(0);
                    if apply_binary(BinaryOp::Lt, &v, &zero, check.low_line as usize)?.truthy() {
                        out = true;
                        break;
                    }
                    let b = self.reg_get_named(fi, proto, check.bound as u32, check.high_line as usize)?;
                    if apply_binary(BinaryOp::GtEq, &v, &b, check.high_line as usize)?.truthy() {
                        out = true;
                        break;
                    }
                }
                if out == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_JUMP | OP_LOOP_JUMP => {
                if op == OP_LOOP_JUMP && self.safepoint_checks_active {
                    // Loop back-edge cancellation safepoint (SPEC 6.7):
                    // delivery only, before the jump is applied. Skipped
                    // entirely while the single gate bool is false (#152).
                    self.vm_check_safepoint(line)?;
                }
                let delta = sign_extend24(word >> 8);
                let target = actual_ip as isize + delta as isize;
                if target < 0 || target as usize > proto.code.len() {
                    return Err(err_kind(line, "value", "internal error: invalid jump target"));
                }
                *ip = target as usize;
            }
            OP_JUMP_IF_FALSE => {
                let truthy = match &self.vm_frames[fi].registers[a as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, a, line)),
                };
                if !truthy {
                    let delta = sign_extend16(word >> 16);
                    let target = actual_ip as isize + delta as isize;
                    *ip = target as usize;
                }
            }
            OP_JUMP_IF_BOUND => {
                if self.vm_frames[fi].bound_params.get(a as usize).copied().unwrap_or(false) {
                    let delta = sign_extend16(word >> 16);
                    let target = actual_ip as isize + delta as isize;
                    *ip = target as usize;
                }
            }
            OP_JUMP_IF_FALSE_ABS => {
                let truthy = match &self.vm_frames[fi].registers[a as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, a, line)),
                };
                if !truthy {
                    *ip = proto.code[actual_ip + 1] as usize;
                } else {
                    *ip = actual_ip + 2;
                }
            }
            OP_JUMP_IF_BOUND_ABS => {
                if self.vm_frames[fi].bound_params.get(a as usize).copied().unwrap_or(false) {
                    *ip = proto.code[actual_ip + 1] as usize;
                } else {
                    *ip = actual_ip + 2;
                }
            }
            OP_DEFAULT_CONST => {
                let param_idx = a as usize;
                if !self.vm_frames[fi].bound_params.get(param_idx).copied().unwrap_or(false) {
                    let slot = proto.params[param_idx].slot as usize;
                    let value = proto.constants[b as usize].clone();
                    self.vm_frames[fi].registers[slot] = Some(value);
                }
            }
            OP_MAKE_LIST => {
                let base = b as usize;
                let count = c as usize;
                let mut items = Vec::with_capacity(count);
                for i in 0..count {
                    items.push(self.reg_get(fi, (base + i) as u32)?);
                }
                self.reg_set(fi, a, Value::list(items));
            }
            OP_MAKE_MAP => {
                let base = b as usize;
                let count = c as usize;
                let mut pairs = Vec::with_capacity(count);
                for i in 0..count {
                    let key = self.reg_get(fi, (base + i * 2) as u32)?;
                    let value = self.reg_get(fi, (base + i * 2 + 1) as u32)?;
                    pairs.push((key, value));
                }
                let map = Value::map(pairs).map_err(|e| host_err(line, &e))?;
                self.reg_set(fi, a, map);
            }
            OP_VALIDATE_MAP_KEY => {
                let key = self.reg_get(fi, a)?;
                validate_map_key(&key, line)?;
            }
            OP_MAKE_CLOSURE => {
                let child_id = b as usize;
                // Borrow (never clone/drop) the child proto Rc (#154):
                // capture evaluation below is infallible reads of the
                // disjoint vm_frames field, no user code runs and
                // vm_protos is append-only during dispatch, so holding
                // &Proto across it cannot observe a change. The name
                // Rc<str> clone and module_identity Rc<str> clone are
                // the shareable interned handles from #99 (refcount
                // bumps, no allocation) -- VmFunctionVal must own them
                // for transfer snapshots, and embedding Rc<Proto> in
                // every closure would retain whole protos per closure
                // and grow the value, so proto_id stays the reference.
                let child = self
                    .vm_protos
                    .get(child_id)
                    .ok_or_else(|| err_kind(line, "value", "internal error: missing child proto"))?;
                let module_id = self.vm_frames[fi].module_id;
                // Lean capture construction (#154): 0 captures finish
                // as Empty with no collector or scan, 1 as One, 2..=8
                // from an exact-size array, >8 from a pre-sized Vec;
                // slot values (including None uninitialized markers),
                // order, and cell host-compat appends are unchanged.
                let captures = captures_from_sources(
                    &self.vm_frames[fi],
                    &child.capture_sources,
                    proto.local_count as usize,
                );
                let module_identity = self.modules.get(module_id).map(|env| env.identity.clone());
                let func = VmFunctionVal {
                    name: child.name.clone(),
                    proto_id: child_id,
                    captures,
                    module_id,
                    module_identity,
                    interpreter_id: self.id,
                };
                self.reg_set(fi, a, Value::VmFunction(Rc::new(func)));
            }
            OP_GET_ATTR_PATH => {
                let meta = &proto.attr_paths[c as usize];
                let first_line = meta.steps.first().map(|s| s.line as usize).unwrap_or(line);
                let mut value = self.reg_get_named(fi, proto, b, first_line)?;
                for step in &meta.steps {
                    value = self.vm_attr_lookup(value, &step.name, step.line as usize)?;
                }
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_ATTR => {
                let name = &proto.names[c as usize];
                let value = match &self.vm_frames[fi].registers[b as usize] {
                    Some(Value::Module(mv)) => {
                        let mv = mv.clone();
                        self.module_export_value(&mv, name, line)?
                    }
                    Some(Value::Host(_)) => {
                        let base = self.vm_frames[fi].registers[b as usize].clone().expect("checked");
                        self.host_property(&base, name, line)?
                    }
                    Some(base) => get_attribute(base, name, line)?,
                    None => return Err(unset_reg_error(proto, b, line)),
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX_COMPUTED => {
                let meta = &proto.index_computed[c as usize];
                let key = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[meta.lhs as usize].as_ref().ok_or_else(|| {
                        unset_reg_error(proto, meta.lhs as u32, meta.inner_line as usize)
                    })?;
                    apply_binary(
                        meta.op,
                        l,
                        &proto.constants[meta.k as usize],
                        meta.inner_line as usize,
                    )?
                };
                let base = self.reg_get_named(fi, proto, b, line)?;
                let value = index_value(&base, &key, line)?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX | OP_GET_INDEX_CONST => {
                let value = {
                    let frame = &self.vm_frames[fi];
                    let base = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let key = if op == OP_GET_INDEX {
                        frame.registers[c as usize]
                            .as_ref()
                            .ok_or_else(|| unset_reg_error(proto, c, line))?
                    } else {
                        &proto.constants[c as usize]
                    };
                    index_value(base, key, line)?
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX2 => {
                let meta = &proto.index2s[b as usize];
                let out = self.vm_nested_index(fi, proto, meta, line)?;
                self.reg_set(fi, a, out);
            }
            OP_JUMP_IF_INDEX2 => {
                let meta = &proto.index2_branches[a as usize];
                let value = self.vm_nested_index(fi, proto, &meta.index, line)?;
                if value.truthy() == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_JUMP_IF_CMP_INDEX2 => {
                let meta = &proto.index2_cmps[a as usize];
                let value = self.vm_nested_index(fi, proto, &meta.index, line)?;
                let rhs = &proto.constants[meta.rhs_const as usize];
                let result = apply_binary(meta.op, &value, rhs, line)?;
                if result.truthy() == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_INDEX_BINARY_CONST => {
                let meta = &proto.index_binary_const[b as usize];
                let out = self.vm_index_binary_const(fi, proto, meta, line)?;
                self.reg_set(fi, a, out);
            }
            OP_JUMP_IF_LENGTH_GT_ZERO => {
                let meta = &proto.length_branches[a as usize];
                let call_line = meta.call_line as usize;
                let value = self.vm_arg_value(fi, proto, &meta.arg, call_line)?;
                let n = match &value {
                    Value::Str(s) => s.char_len(),
                    Value::Bytes(data) => data.len(),
                    Value::List(items) => items.len(),
                    Value::Map(pairs) => pairs.len(),
                    other => {
                        return Err(err_kind(
                            call_line,
                            "type",
                            format!("length() of {} (type {})", other.repr(), other.type_name()),
                        ))
                    }
                };
                if (n > 0) == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_INDEX_PAIR_RANGE => {
                let meta = &proto.index_pair_ranges[a as usize];
                let v1 = self.vm_index_binary_const(fi, proto, &meta.first, line)?;
                self.reg_set(fi, meta.first_dest as u32, v1);
                let v2 = self.vm_index_binary_const(fi, proto, &meta.second, line)?;
                self.reg_set(fi, meta.second_dest as u32, v2);
                let mut out = false;
                for check in &meta.checks {
                    let v = self.reg_get_named(fi, proto, check.reg as u32, check.low_line as usize)?;
                    let zero = Value::int(0);
                    if apply_binary(BinaryOp::Lt, &v, &zero, check.low_line as usize)?.truthy() {
                        out = true;
                        break;
                    }
                    let b = self.reg_get_named(fi, proto, check.bound as u32, check.high_line as usize)?;
                    if apply_binary(BinaryOp::GtEq, &v, &b, check.high_line as usize)?.truthy() {
                        out = true;
                        break;
                    }
                }
                if out == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_SLICE => {
                let meta = &proto.slices[c as usize];
                let bounds = (meta.start, meta.stop, meta.step);
                // Borrow base/start/stop/step directly from the frame
                // (constants from the proto pool) instead of cloning
                // up to four register Values (#156); index_slice takes
                // Option<&Value>. Reads happen in the same
                // base -> start -> stop -> step order as before, with
                // the same unset-register errors. The result is an
                // owned snapshot (list elements cloned, string/bytes
                // copied by index_slice), so the destination write
                // after this block is safe even if dest aliases an
                // operand register.
                let value = {
                    let base = self.reg_ref_named(fi, proto, b, line)?;
                    let start = match bounds.0 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    let stop = match bounds.1 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    let step = match bounds.2 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    index_slice(base, start, stop, step, line)?
                };
                self.reg_set(fi, a, value);
            }
            OP_FORMAT => {
                let meta = &proto.formats[b as usize];
                // Capacity was precomputed in FormatMeta at compile
                // time (#156): literal text lengths plus a 16-byte
                // per-register estimate, exactly the fold that used
                // to run on every execution. Capacity never affects
                // output, and longer spellings grow amortized. Writing
                // each register through Display into `out` allocates
                // no temporary String per interpolation (#90).
                let mut out = String::with_capacity(meta.capacity);
                for part in &meta.parts {
                    match part {
                        FormatPartMeta::Text(t) => out.push_str(t),
                        FormatPartMeta::Reg(r) => {
                            // Borrow the register instead of cloning
                            // it (#156): Display takes &Value and the
                            // parts are read in order, so the first
                            // unset register still reports the same
                            // unset_reg_error. `out` is fully built
                            // before the destination write below.
                            let v = self.reg_ref_named(fi, proto, *r as u32, line)?;
                            let _ = write!(&mut out, "{}", v);
                        }
                    }
                }
                self.reg_set(fi, a, Value::str_owned(out));
            }
            OP_CALL | OP_CALL_STATIC => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.calls += 1;
                }
                let (callee, dest, meta) = if op == OP_CALL {
                    let callee = self.reg_get(fi, a)?;
                    let dest = b as u16;
                    let meta = &proto.calls[c as usize];
                    (callee, dest, meta)
                } else {
                    let dest = a as u16;
                    let meta = &proto.calls[b as usize];
                    let callee = match meta.callee.as_ref().expect("static call metadata") {
                        StaticCallee::BuiltinRef(name) => Value::BuiltinRef(name),
                        StaticCallee::Local(slot) => self.vm_frames[fi]
                            .registers
                            .get(*slot as usize)
                            .and_then(|v| v.clone())
                            .ok_or_else(|| {
                                unset_reg_error(proto, *slot as u32, meta.callee_line as usize)
                            })?,
                        StaticCallee::Global(slot) => {
                            let module_id = self.vm_frames[fi].module_id;
                            let value = self
                                .modules
                                .get(module_id)
                                .and_then(|env| env.global_slots.get(*slot as usize))
                                .and_then(|v| v.clone());
                            match value {
                                Some(value) => value,
                                None => {
                                    let name = self
                                        .modules
                                        .get(module_id)
                                        .and_then(|env| env.global_names.get(*slot as usize))
                                        .cloned()
                                        .unwrap_or_else(|| "<global>".to_string());
                                    return Err(err_kind(
                                        meta.callee_line as usize,
                                        "undefined",
                                        format!("undefined variable '{}'", name),
                                    ));
                                }
                            }
                        }
                        StaticCallee::Import(name) => {
                            let module_id = self.vm_frames[fi].module_id;
                            match self.modules.get(module_id).and_then(|env| env.imports.get(name).cloned()) {
                                Some(value) => value,
                                None => {
                                    return Err(err_kind(
                                        meta.callee_line as usize,
                                        "undefined",
                                        format!("undefined variable '{}'", name),
                                    ));
                                }
                            }
                        }
                    };
                    (callee, dest, meta)
                };
                if meta.has_deferred_args {
                    self.vm_validate_deferred_args(fi, proto, &meta.args)?;
                }
                match &callee {
                    Value::VmFunction(f) => {
                        // Borrow the callee instead of cloning its
                        // `Rc<VmFunctionVal>` again (#142): `callee`
                        // is a detached local, so builders may take
                        // `&mut self` while `f` lives.
                        let is_async = self.vm_protos.get(f.proto_id).map(|p| p.is_async).unwrap_or(false);
                        if !is_async && self.safepoint_checks_active {
                            // Synchronous VM-function call boundary is a
                            // cancellation safepoint (SPEC 6.7): check
                            // before interpreter/arity validation, as the
                            // old prologue did.
                            self.vm_check_safepoint(line)?;
                        }
                        if f.interpreter_id != 0 && f.interpreter_id != self.id {
                            return Err(err_kind(line, "host", "cannot call function from a different interpreter"));
                        }
                        if is_async {
                            // Lazy call (SPEC 6.7): build_callee validates
                            // binding steps 1-3 against the caller's
                            // registers now; the frame itself (defaults
                            // prologue included) runs only at task start.
                            let frame = self.vm_build_callee_frame_from_meta(f, fi, proto, meta, line, None, false)?;
                            let task = self.vm_make_task(TaskKind::VmFrame(frame), false);
                            self.reg_set(fi, dest as u32, task);
                        } else {
                            // Fill the callee directly in its
                            // `vm_frames` slot (#142); fill errors
                            // pop and recycle it, leaving the caller
                            // frame untouched.
                            self.vm_push_callee_frame_from_meta(f, fi, proto, meta, line, Some(dest), false)?;
                            // Returning into the caller resumes at the
                            // instruction after the call; if the callee
                            // fails unhandled, handler lookup in the
                            // caller uses the call instruction's ip.
                            self.vm_frames[fi].last_ip = start_ip;
                            self.vm_frames[fi].ip = next_ip;
                        }
                    }
                    Value::BuiltinRef(_) | Value::Builtin(_) if meta.keywords.is_empty() => {
                        let name: &str = match &callee {
                            Value::BuiltinRef(n) => n,
                            Value::Builtin(n) => n.as_str(),
                            _ => unreachable!(),
                        };
                        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
                        let result = call_builtin_on_stdio(&mut self.stdio, name, small_args.as_slice(), line, &self.script_args)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                    Value::NativeFunction(nf) if meta.keywords.is_empty() => {
                        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
                        let result = self.call_native_function_slice(nf, small_args.as_slice(), line)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                    _ => {
                        let args = self.vm_build_args(fi, proto, meta, line)?;
                        let result = self.call_value_with_args(&callee, args, line)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                }
            }
            OP_METHOD_CALL => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.method_calls += 1;
                }
                let dest = a as u16;
                let meta = &proto.methods[b as usize];
                self.vm_method_call(fi, proto, meta, dest, line)?;
            }
            OP_COMPOUND_GLOBAL => {
                let meta = &proto.compound_globals[a as usize];
                let module_id = self.vm_frames[fi].module_id;
                let slot = meta.slot as usize;
                // Resolve in the meta's encoded order (#155): compound
                // assignments evaluated the rhs first (former temp
                // load), plain self-assignments read the lhs first
                // (former BINARY_SRC). Undefined-old errors use the
                // meta lhs line; apply errors use the instruction
                // line (statement line for compound, binary line for
                // plain), matching the former paths.
                let (old, rhs) = if meta.rhs_first {
                    let rhs = self.vm_global_rhs_value(fi, proto, &meta.rhs, line)?;
                    let old =
                        self.vm_global_old_value(module_id, slot, meta.lhs_line as usize)?;
                    (old, rhs)
                } else {
                    let old =
                        self.vm_global_old_value(module_id, slot, meta.lhs_line as usize)?;
                    let rhs = self.vm_global_rhs_value(fi, proto, &meta.rhs, line)?;
                    (old, rhs)
                };
                let out = match binary_opcode_of(meta.op)
                    .and_then(|opc| fast_binary_value(opc, &old, &rhs))
                {
                    Some(out) => out,
                    None => apply_binary(meta.op, &old, &rhs, line)?,
                };
                let slots = &mut self.modules[module_id].global_slots;
                if slot >= slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                slots[slot] = Some(out);
            }
            OP_BIND_LOCALS => {
                let meta = &proto.bind_locals[a as usize];
                for (slot, source) in &meta.targets {
                    let value = self.vm_arg_value(fi, proto, source, line)?;
                    self.vm_frames[fi].registers[*slot as usize] = Some(value);
                }
            }
            OP_ASSIGN_PLACE => {
                let meta = &proto.assigns[a as usize];
                self.vm_assign_place(fi, proto, meta, line)?;
            }
            OP_BIND_PATTERN => {
                let value = self.reg_get(fi, b)?;
                let desc = &proto.patterns[a as usize];
                self.vm_bind_destructure(fi, proto, desc, &value, line)?;
            }
            OP_CONSTRUCT => {
                let meta = &proto.constructs[b as usize];
                let value = self.vm_construct(fi, proto, meta, line)?;
                self.reg_set(fi, a, value);
            }
            OP_CONSTRUCT_PREPARE => {
                let prefix = self.reg_get(fi, a)?;
                // #100: prepares hold interned Rc<str> names, so this
                // clone is a refcount bump — no String allocation.
                let variant = proto.prepares[b as usize].clone();
                match prefix {
                    Value::EnumType(decl) => {
                        // #43: variant existence for dotted construction
                        // heads via the cached per-type index, not a
                        // linear scan of the variants per construction.
                        let index = self.construct_index_cache.enum_index(&decl);
                        if index.variant_index(&variant).is_none() {
                            return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), variant)));
                        }
                        self.reg_set(fi, c, Value::Bool(true));
                    }
                    Value::RecordType(rt) => {
                        return Err(err_kind(line, "type", format!("record type {} has no variants", rt.name())));
                    }
                    other => {
                        let head_value = match &other {
                            Value::Module(mv) => {
                                let mv = mv.clone();
                                self.module_export_value(&mv, &variant, line)?
                            }
                            Value::Host(_) => self.host_property(&other, &variant, line)?,
                            _ => get_attribute(&other, &variant, line)?,
                        };
                        match head_value {
                            Value::RecordType(_) => {
                                self.reg_set(fi, a, head_value);
                                self.reg_set(fi, c, Value::Bool(false));
                            }
                            Value::EnumType(decl) => {
                                let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                                return Err(err_kind(
                                    line,
                                    "type",
                                    format!(
                                        "enum type {} requires a variant name (write {}.{} {{ ... }})",
                                        decl.name(), decl.name(), first
                                    ),
                                ));
                            }
                            other => {
                                return Err(err_kind(
                                    line,
                                    "type",
                                    format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
                                ));
                            }
                        }
                    }
                }
            }
            OP_CONSTRUCT_CHECK => {
                let head = self.reg_get(fi, a)?;
                match head {
                    Value::RecordType(_) => {}
                    Value::EnumType(decl) => {
                        let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                        return Err(err_kind(
                            line,
                            "type",
                            format!(
                                "enum type {} requires a variant name (write {}.{} {{ ... }})",
                                decl.name(), decl.name(), first
                            ),
                        ));
                    }
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
                        ));
                    }
                }
            }
            OP_RESOLVE_VARIANT_HEAD => {
                let meta = &proto.variant_heads[b as usize];
                let value = self.reg_get(fi, a)?;
                let Value::EnumType(decl) = value else {
                    return Err(err_kind(
                        line,
                        "type",
                        format!(
                            "variant pattern requires an enum type value, got {} (type {})",
                            value.repr(),
                            value.type_name()
                        ),
                    ));
                };
                for check in &meta.checks {
                    let Some(vdecl) = decl.variant(&check.variant) else {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("enum {} has no variant '{}'", decl.name(), check.variant),
                        ));
                    };
                    for fname in &check.fields {
                        if vdecl.field_position(fname).is_none() {
                            return Err(err_kind(
                                line,
                                "type",
                                format!("variant {}.{} has no field '{}'", decl.name(), check.variant, fname),
                            ));
                        }
                    }
                }
            }
            OP_TEST_PATTERN => {
                let value = self.reg_get(fi, b)?;
                let desc = &proto.patterns[a as usize];
                let matched = self.vm_test_pattern(fi, proto, desc, &value, line)?;
                self.reg_set(fi, c, Value::Bool(matched));
            }
            OP_TEST_PATTERN_JUMP => {
                let meta = &proto.pattern_branches[c as usize];
                let value = self.reg_get_named(fi, proto, b, meta.read_line as usize)?;
                let desc = &proto.patterns[a as usize];
                let matched = self.vm_test_pattern(fi, proto, desc, &value, line)?;
                if !matched {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_NO_MATCH => {
                let value = self.reg_get(fi, a)?;
                return Err(err_kind(line, "value", format!("no match for value {}", value.repr())));
            }
            OP_SET_TRY_NORMAL => {
                let tid = a as usize;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = Completion::Normal;
                state.value = None;
                state.error = None;
                state.line = 0;
                state.from_finally = false;
            }
            OP_SET_TRY_RETURN => {
                let tid = a as usize;
                let value = self.reg_get_named(fi, proto, b, line)?;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = Completion::Return;
                state.value = Some(value);
                state.error = None;
                state.line = line;
                state.from_finally = false;
            }
            OP_SET_TRY_JUMP => {
                let tid = a as usize;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = if b == 1 { Completion::Break } else { Completion::Continue };
                // Kind 3 is a continue lexically inside a finally body
                // crossing an outer finally: it overrides pending
                // cancellation at the final dispatch (SPEC 6.7).
                state.from_finally = b == 3;
                state.value = None;
                state.error = None;
                state.line = line;
            }
            OP_DISPATCH_FINALLY => {
                let meta = &proto.finally_metas[a as usize];
                let tid = meta.try_id as usize;
                let (completion, value, err, state_line, from_finally) = {
                    let state = &mut self.vm_frames[fi].try_states[tid];
                    let from_finally = state.from_finally;
                    state.from_finally = false;
                    (
                        state.completion.clone(),
                        state.value.take(),
                        state.error.take(),
                        state.line,
                        from_finally,
                    )
                };
                match completion {
                    Completion::Normal => {
                        *ip = meta.after_ip as usize;
                    }
                    Completion::Return => {
                        if let Some(outer) = &meta.outer {
                            let value = value.unwrap_or(Value::None);
                            let state = &mut self.vm_frames[fi].try_states[outer.try_id as usize];
                            state.completion = Completion::Return;
                            state.value = Some(value);
                            state.error = None;
                            state.line = state_line;
                            *ip = outer.finally_ip as usize;
                        } else if proto.is_function {
                            return self.vm_return_frame(value.unwrap_or(Value::None));
                        } else {
                            let err = self.vm_flow_error(VmFlow::Return, state_line, proto);
                            return Err(err);
                        }
                    }
                    Completion::Break | Completion::Continue => {
                        let is_break = completion == Completion::Break;
                        let outer_jump = meta.outer_jump.clone();
                        let target = if is_break { meta.break_target } else { meta.continue_target };
                        if let Some(outer) = outer_jump {
                            // Intermediate finally in a chain: hand the
                            // completion (and its provenance) to the
                            // outer finally; the safepoint, if any, is
                            // at the final dispatch that resumes the loop.
                            let state = &mut self.vm_frames[fi].try_states[outer.try_id as usize];
                            state.completion = completion;
                            state.value = None;
                            state.error = None;
                            state.line = state_line;
                            state.from_finally = from_finally;
                            *ip = outer.finally_ip as usize;
                        } else if let Some(t) = target {
                            // Final dispatch resume. A continue resume
                            // is a loop back-edge: deliver pending
                            // unmasked cancellation here (SPEC 6.7), so
                            // `try { continue } finally {}` loops cannot
                            // spin forever. Continues lexically inside
                            // a finally body (`from_finally`) override
                            // pending cancellation and skip the check;
                            // break resumes exit the loop and are not
                            // back-edges, so they never safepoint here.
                            if !is_break && !from_finally && self.safepoint_checks_active {
                                self.vm_check_safepoint(state_line)?;
                            }
                            *ip = t as usize;
                        } else {
                            let flow = if is_break { VmFlow::Break } else { VmFlow::Continue };
                            let err = self.vm_flow_error(flow, state_line, proto);
                            return Err(err);
                        }
                    }
                    Completion::Error => {
                        if let Some(err) = err {
                            return Err(err);
                        }
                        return Err(err_kind(state_line, "value", "internal error: missing pending error"));
                    }
                }
            }
            OP_CLEAR_CAUGHT => {
                self.vm_frames[fi].caught_error = None;
            }
            OP_BIND_CAUGHT_LOCAL => {
                let value = self.vm_frames[fi].caught_error.take().unwrap_or(Value::None);
                let slot = a as usize;
                if slot >= self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers.resize(slot + 1, None);
                }
                self.vm_frames[fi].registers[slot] = Some(value);
            }
            OP_BIND_CAUGHT_GLOBAL => {
                let value = self.vm_frames[fi].caught_error.take().unwrap_or(Value::None);
                let module_id = self.vm_frames[fi].module_id;
                let slot = a as usize;
                if slot >= self.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.modules[module_id].global_slots[slot] = Some(value);
            }
            OP_BIND_CAUGHT_IMPORTED => {
                let name = proto.names[a as usize].clone();
                self.vm_frames[fi].caught_error = None;
                return Err(err_kind(line, "immutable", format!("cannot assign to imported binding '{}'", name)));
            }
            OP_THROW => {
                let value = self.reg_get_named(fi, proto, a, line)?;
                return Err(match &value {
                    Value::Error(_) => RuntimeError::from_value(&value, line).expect("error checked"),
                    Value::Str(s) => err_kind(line, "user", (**s).to_owned()),
                    _ => err_kind(line, "type", "can only throw an error or string"),
                });
            }
            OP_RETURN => {
                let value = self.reg_get_named(fi, proto, a, line)?;
                return self.vm_return_frame(value);
            }
            OP_RETURN_CONST => {
                let value = proto.constants[a as usize].clone();
                return self.vm_return_frame(value);
            }
            OP_RETURN_NONE => {
                return self.vm_return_frame(Value::None);
            }
            OP_FLOW_BREAK => {
                let err = self.vm_flow_error(VmFlow::Break, line, proto);
                return Err(err);
            }
            OP_FLOW_CONTINUE => {
                let err = self.vm_flow_error(VmFlow::Continue, line, proto);
                return Err(err);
            }
            OP_FLOW_RETURN => {
                let err = self.vm_flow_error(VmFlow::Return, line, proto);
                return Err(err);
            }
            OP_RAISE => {
                let meta = &proto.raises[a as usize];
                return Err(err_kind(line, &meta.kind, &meta.message));
            }
            OP_AWAIT => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.awaits += 1;
                }
                let target = self.reg_get_named(fi, proto, b, line)?;
                return self.vm_op_await(fi, a as u16, &target, line);
            }
            OP_FOR_PREPARE => {
                let base = a as usize;
                let iter_val = self.reg_get(fi, base as u32)?;
                // Cache the iterator kind once at prepare (#143): the
                // step op must not re-check the host descriptor or
                // re-match the container variant every iteration.
                let kind = match &iter_val {
                    Value::Host(h) if h.descriptor().is_iterator() => LoopIterKind::Host,
                    Value::List(_) => LoopIterKind::List,
                    Value::Map(_) => LoopIterKind::Map,
                    Value::Bytes(_) => LoopIterKind::Bytes,
                    Value::Str(_) => LoopIterKind::Str,
                    _ => {
                        return Err(err_kind(line, "type", format!("cannot iterate over {}", iter_val.type_name())));
                    }
                };
                let frame = &mut self.vm_frames[fi];
                if kind == LoopIterKind::Host {
                    // The host iterator stays in registers[base] (its
                    // collector root); the result register clears and
                    // no Value counter is written (#143).
                    frame.registers[base + 1] = Some(Value::None);
                    frame.registers[base + 2] = Some(Value::None);
                    frame.registers[base + 3] = Some(Value::None);
                } else {
                    // Snapshot containers by cloning their COW handle:
                    // every mutation goes through the COW make_*_mut
                    // helpers, so the
                    // snapshot observes exactly the values present when
                    // the loop began without materializing a copy (and
                    // without pre-expanding strings/bytes/map keys).
                    frame.registers[base] = Some(Value::None);
                    frame.registers[base + 1] = Some(iter_val);
                    frame.registers[base + 2] = Some(Value::None);
                    frame.registers[base + 3] = Some(Value::None);
                }
                if base >= frame.loop_states.len() {
                    frame.loop_states.resize(base + 1, None);
                }
                frame.loop_states[base] = Some(LoopState::Iter { kind, idx: 0 });
            }
            OP_FOR_RANGE_PREPARE => {
                let base = a as usize;
                let arg_base = b as usize;
                let argc = c as usize;
                // Only the registers actually supplied are read into
                // sized storage (#153, same pattern as the call sites):
                // argc above 3 keeps the former first-three behaviour.
                let vals = match argc.min(3) {
                    0 => SmallArgs::Empty,
                    1 => SmallArgs::One(self.reg_get(fi, arg_base as u32)?),
                    2 => {
                        let first = self.reg_get(fi, arg_base as u32)?;
                        let second = self.reg_get(fi, (arg_base + 1) as u32)?;
                        SmallArgs::Two([first, second])
                    }
                    _ => {
                        let first = self.reg_get(fi, arg_base as u32)?;
                        let second = self.reg_get(fi, (arg_base + 1) as u32)?;
                        let third = self.reg_get(fi, (arg_base + 2) as u32)?;
                        SmallArgs::Three([first, second, third])
                    }
                };
                let spec = range_spec(vals.as_slice(), line)?;
                let frame = &mut self.vm_frames[fi];
                // Working counters live only in the raw loop state
                // (#143); no Value counters are written to the block.
                frame.registers[base] = Some(Value::None);
                frame.registers[base + 1] = Some(Value::None);
                frame.registers[base + 2] = Some(Value::None);
                frame.registers[base + 3] = Some(Value::None);
                if base >= frame.loop_states.len() {
                    frame.loop_states.resize(base + 1, None);
                }
                frame.loop_states[base] = Some(LoopState::Range {
                    cur: spec.start,
                    step: spec.step,
                    remaining: spec.count,
                });
            }
            OP_FOR_RANGE_NEXT => {
                let base = a as usize;
                let meta = &proto.for_metas[b as usize];
                if let Some(clear_base) = meta.clear_base {
                    self.vm_clear_temps_range(fi, clear_base as usize, meta.clear_end as usize);
                }
                if meta.backedge_safepoint && self.safepoint_checks_active {
                    // Bottom-of-loop next is the back-edge safepoint
                    // (equivalent to the old body-end LOOP_JUMP).
                    self.vm_check_safepoint(line)?;
                }
                // Raw counters (#143): no Value decode and no i128.
                // Prepare always precedes every next of its loop
                // (compiler invariant), so a missing state means the
                // loop is exhausted, matching the old register-default
                // remaining of zero. The advance happens only when a
                // next value remains; that value lies strictly between
                // the validated i64 start/stop bounds (count is capped
                // at prepare), so it cannot overflow, and wrapping_add
                // matches the old i128 truncation bit-for-bit anyway.
                let state = match self.vm_frames[fi].loop_states.get(base).copied().flatten() {
                    Some(LoopState::Range { cur, step, remaining }) => Some((cur, step, remaining)),
                    _ => None,
                };
                match state {
                    Some((cur, step, remaining)) if remaining > 0 => {
                        self.vm_write_loop_target(fi, meta, base, Value::int(cur), line)?;
                        let next_remaining = remaining - 1;
                        let frame = &mut self.vm_frames[fi];
                        if let Some(slot) = frame.loop_states.get_mut(base) {
                            *slot = Some(LoopState::Range {
                                cur: if next_remaining > 0 {
                                    cur.wrapping_add(step)
                                } else {
                                    cur
                                },
                                step,
                                remaining: next_remaining,
                            });
                        }
                        if let Some(loop_ip) = meta.loop_ip {
                            *ip = loop_ip as usize;
                        }
                    }
                    _ => {
                        *ip = meta.done_ip as usize;
                    }
                }
            }
            OP_FOR_NEXT => {
                let base = a as usize;
                let meta = &proto.for_metas[b as usize];
                if let Some(clear_base) = meta.clear_base {
                    self.vm_clear_temps_range(fi, clear_base as usize, meta.clear_end as usize);
                }
                if meta.backedge_safepoint && self.safepoint_checks_active {
                    self.vm_check_safepoint(line)?;
                }
                // Cached kind + plain usize index (#143): no host
                // descriptor re-check and no Value counter decode per
                // iteration. Prepare always precedes every next of
                // its loop, so a missing state is exhaustion. The
                // snapshot/host Value stays in its register (the
                // collector root), exactly as before.
                let iter_state = match self.vm_frames[fi].loop_states.get(base).copied().flatten() {
                    Some(LoopState::Iter { kind, idx }) => Some((kind, idx)),
                    _ => None,
                };
                match iter_state {
                    Some((LoopIterKind::Host, _)) => {
                        let host_val = self.vm_frames[fi].registers.get(base).and_then(|v| v.clone());
                        match host_val {
                            Some(iter_val @ Value::Host(_)) => {
                                match self.host_iterator_step(&iter_val, line)? {
                                    Some(item) => {
                                        self.vm_write_loop_target(fi, meta, base, item, line)?;
                                        if let Some(loop_ip) = meta.loop_ip {
                                            *ip = loop_ip as usize;
                                        }
                                    }
                                    None => *ip = meta.done_ip as usize,
                                }
                            }
                            _ => *ip = meta.done_ip as usize,
                        }
                    }
                    Some((kind, idx)) => {
                        let mut next: Option<(Value, usize)> = None;
                        {
                            let frame = &self.vm_frames[fi];
                            match (kind, frame.registers.get(base + 1).and_then(|v| v.as_ref())) {
                                (LoopIterKind::List, Some(Value::List(items))) => {
                                    if let Some(item) = items.get(idx).cloned() {
                                        next = Some((item, idx + 1));
                                    }
                                }
                                (LoopIterKind::Map, Some(Value::Map(pairs))) => {
                                    if let Some((key, _)) = pairs.get(idx) {
                                        next = Some((key.clone(), idx + 1));
                                    }
                                }
                                (LoopIterKind::Bytes, Some(Value::Bytes(data))) => {
                                    if let Some(byte) = data.get(idx) {
                                        next = Some((Value::int(i64::from(*byte)), idx + 1));
                                    }
                                }
                                (LoopIterKind::Str, Some(Value::Str(s))) => {
                                    // idx is a byte offset on a char
                                    // boundary by construction (starts
                                    // at 0, advances by len_utf8).
                                    // #146: warmed ASCII chars clone the
                                    // bounded cached Rc<StrVal> payload;
                                    // non-ASCII scalars allocate their
                                    // one inline box via the fallback.
                                    if let Some(ch) = s.get(idx..).and_then(|rest| rest.chars().next()) {
                                        next = Some((Value::char_str(ch), idx + ch.len_utf8()));
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some((item, next_idx)) = next {
                            self.vm_write_loop_target(fi, meta, base, item, line)?;
                            let frame = &mut self.vm_frames[fi];
                            if let Some(slot) = frame.loop_states.get_mut(base) {
                                *slot = Some(LoopState::Iter { kind, idx: next_idx });
                            }
                            if let Some(loop_ip) = meta.loop_ip {
                                *ip = loop_ip as usize;
                            }
                        } else {
                            *ip = meta.done_ip as usize;
                        }
                    }
                    None => {
                        *ip = meta.done_ip as usize;
                    }
                }
            }
            _ => {
                return Err(err_kind(line, "value", format!("internal error: unknown opcode {}", op)));
            }
        }
        Ok(Step::Continue)
    }

    // ---- shared VM helpers -------------------------------------------------

    fn vm_write_loop_target(
        &mut self,
        fi: usize,
        meta: &ForMeta,
        base: usize,
        value: Value,
        line: usize,
    ) -> IResult<()> {
        if let Some(slot) = meta.target_global {
            let module_id = self.vm_frames[fi].module_id;
            let slots = &mut self.modules[module_id].global_slots;
            let slot_idx = slot as usize;
            if slot_idx >= slots.len() {
                return Err(err_kind(line, "value", "internal error: global slot out of range"));
            }
            slots[slot_idx] = Some(value);
        } else {
            let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
            self.vm_frames[fi].registers[target] = Some(value);
        }
        Ok(())
    }

    /// Clear temporaries in `base..end` and run the statement-boundary
    /// cycle collector safepoint when due (shared by CLEAR_TEMPS and
    /// fused loop bottoms, #152). `end == 0` is the legacy unbounded
    /// range (frame end); compiler-emitted clears always carry the
    /// precise exclusive end: the highest temp slot the emitting
    /// statement/loop body could have written plus one, so slots above
    /// it (which this statement cannot have dirtied — earlier
    /// boundaries and the exception-handler waterline clear own
    /// those) are never touched. Empty slots are not rewritten
    /// (matching frame recycling, #142). The collector safepoint is
    /// attempted at every boundary exactly as before, but the call is
    /// skipped unless `scoped_sweep_armed` proves a sweep is due:
    /// below the per-kind threshold of 16 the old three-counter check
    /// returned without work, and the armed bool is set at precisely
    /// the creations that would have crossed it.
    fn vm_clear_temps_range(&mut self, fi: usize, base: usize, end: usize) {
        let registers = &mut self.vm_frames[fi].registers;
        let end = if end == 0 {
            registers.len()
        } else {
            end.min(registers.len())
        };
        if base < end {
            for slot in &mut registers[base..end] {
                if slot.is_some() {
                    *slot = None;
                }
            }
        }
        if self.scoped_sweep_armed {
            self.scoped_cycle_safepoint();
        }
    }

    /// Resolve a fused global-arithmetic rhs (#155) by reusing the
    /// value-source reader: a deferred source reads exactly as its
    /// former temp-load or BINARY_SRC form did (same kind, message,
    /// and line), with DirectReg carrying its binary-expression
    /// line and an evaluated Reg temp using the instruction line.
    fn vm_global_rhs_value(
        &self,
        fi: usize,
        proto: &Proto,
        rhs: &GlobalRhs,
        instr_line: usize,
    ) -> IResult<Value> {
        let (source, op_line) = match rhs {
            GlobalRhs::Const(k) => (ValueSource::Const(*k), instr_line),
            GlobalRhs::Reg(r) => (ValueSource::Reg(*r), instr_line),
            GlobalRhs::DirectReg { reg, line } => {
                (ValueSource::Reg(*reg), *line as usize)
            }
            GlobalRhs::Global { slot, line } => {
                (ValueSource::Global { slot: *slot, line: *line }, instr_line)
            }
            GlobalRhs::Import { name, line } => {
                (ValueSource::Import { name: *name, line: *line }, instr_line)
            }
            GlobalRhs::Capture { idx, line } => {
                (ValueSource::Capture { idx: *idx, line: *line }, instr_line)
            }
        };
        self.vm_value_source(fi, proto, &source, op_line)
    }

    /// Undefined-old reader for fused global arithmetic (#155): the
    /// former inline slot read, with the error at the meta lhs line.
    fn vm_global_old_value(
        &self,
        module_id: usize,
        slot: usize,
        lhs_line: usize,
    ) -> IResult<Value> {
        match self.modules[module_id].global_slots.get(slot).and_then(|v| v.clone()) {
            Some(v) => Ok(v),
            None => {
                let name = self.modules[module_id]
                    .global_names
                    .get(slot)
                    .cloned()
                    .unwrap_or_else(|| "<global>".to_string());
                Err(err_kind(
                    lhs_line,
                    "undefined",
                    format!("undefined variable '{}'", name),
                ))
            }
        }
    }

    fn vm_value_source(
        &self,
        fi: usize,
        proto: &Proto,
        source: &ValueSource,
        op_line: usize,
    ) -> IResult<Value> {
        match source {
            ValueSource::Reg(reg) => self.reg_get_named(fi, proto, *reg as u32, op_line),
            ValueSource::Const(idx) => Ok(proto.constants[*idx as usize].clone()),
            ValueSource::Capture { idx, line } => self.vm_frames[fi]
                .captures
                .get(*idx as usize)
                .and_then(|v| v.clone())
                .ok_or_else(|| {
                    uninitialized_error(
                        *line as usize,
                        proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                    )
                }),
            ValueSource::Global { slot, line } => {
                let module_id = self.vm_frames[fi].module_id;
                match self.modules[module_id].global_slots.get(*slot as usize).and_then(|v| v.clone()) {
                    Some(v) => Ok(v),
                    None => {
                        let name = self.modules[module_id]
                            .global_names
                            .get(*slot as usize)
                            .cloned()
                            .unwrap_or_else(|| "<global>".to_string());
                        Err(err_kind(*line as usize, "undefined", format!("undefined variable '{}'", name)))
                    }
                }
            }
            ValueSource::Import { name, line } => {
                let name = &proto.names[*name as usize];
                let module_id = self.vm_frames[fi].module_id;
                self.modules[module_id]
                    .imports
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err_kind(*line as usize, "undefined", format!("undefined variable '{}'", name)))
            }
        }
    }

    fn vm_arg_value(
        &self,
        fi: usize,
        proto: &Proto,
        arg: &ArgSource,
        line: usize,
    ) -> IResult<Value> {
        match arg {
            ArgSource::Reg(reg) => self.reg_get_named(fi, proto, *reg as u32, line),
            ArgSource::Const(idx) => Ok(proto.constants[*idx as usize].clone()),
            ArgSource::Local { slot, line: arg_line } => {
                self.reg_get_named(fi, proto, *slot as u32, *arg_line as usize)
            }
            ArgSource::Capture { idx, line: arg_line } => self.vm_frames[fi]
                .captures
                .get(*idx as usize)
                .and_then(|v| v.clone())
                .ok_or_else(|| {
                    uninitialized_error(
                        *arg_line as usize,
                        proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                    )
                }),
        }
    }

    /// Evaluate positional argument sources in source order into
    /// sized stack storage (#153): zero to four arguments initialise
    /// exactly the supplied slots (no unused Value::None slots, no
    /// heap allocation); more fall back to a Vec pre-sized to the
    /// argument count. Evaluation order and error precedence are
    /// unchanged: each source is read strictly left to right, and
    /// on error the already-evaluated arguments drop as this helper
    /// returns, exactly as the former stack array dropped then.
    fn vm_small_args(
        &self,
        fi: usize,
        proto: &Proto,
        arg_sources: &[ArgSource],
        line: usize,
    ) -> IResult<SmallArgs> {
        match arg_sources.len() {
            0 => Ok(SmallArgs::Empty),
            1 => Ok(SmallArgs::One(
                self.vm_arg_value(fi, proto, &arg_sources[0], line)?,
            )),
            2 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                Ok(SmallArgs::Two([first, second]))
            }
            3 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                let third = self.vm_arg_value(fi, proto, &arg_sources[2], line)?;
                Ok(SmallArgs::Three([first, second, third]))
            }
            4 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                let third = self.vm_arg_value(fi, proto, &arg_sources[2], line)?;
                let fourth = self.vm_arg_value(fi, proto, &arg_sources[3], line)?;
                Ok(SmallArgs::Four([first, second, third, fourth]))
            }
            _ => {
                let mut values = Vec::with_capacity(arg_sources.len());
                for arg in arg_sources {
                    values.push(self.vm_arg_value(fi, proto, arg, line)?);
                }
                Ok(SmallArgs::Many(values))
            }
        }
    }

    fn vm_attr_lookup(&mut self, value: Value, name: &str, line: usize) -> IResult<Value> {
        if let Value::Module(mv) = &value {
            return self.module_export_value(mv, name, line);
        }
        if matches!(&value, Value::Host(_)) {
            return self.host_property(&value, name, line);
        }
        get_attribute(&value, name, line)
    }

    fn vm_validate_deferred_args(
        &self,
        fi: usize,
        proto: &Proto,
        args: &[ArgSource],
    ) -> IResult<()> {
        for arg in args {
            match arg {
                ArgSource::Local { slot, line } => {
                    if self.vm_frames[fi]
                        .registers
                        .get(*slot as usize)
                        .and_then(|v| v.as_ref())
                        .is_none()
                    {
                        return Err(unset_reg_error(proto, *slot as u32, *line as usize));
                    }
                }
                ArgSource::Capture { idx, line } => {
                    if self.vm_frames[fi]
                        .captures
                        .get(*idx as usize)
                        .and_then(|v| v.as_ref())
                        .is_none()
                    {
                        return Err(uninitialized_error(
                            *line as usize,
                            proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                        ));
                    }
                }
                ArgSource::Reg(_) | ArgSource::Const(_) => {}
            }
        }
        Ok(())
    }

    fn vm_collect_args(
        &self,
        fi: usize,
        proto: &Proto,
        arg_sources: &[ArgSource],
        kw_specs: &[(u16, String)],
        line: usize,
    ) -> IResult<EvaluatedArgs> {
        // Dense arg-position -> keyword-name table built once, so each
        // argument resolves in O(1): O(args + keywords) overall instead
        // of the previous per-argument linear scan O(args * keywords).
        // First entry wins for a repeated position and out-of-range
        // positions are ignored, matching the previous `find` exactly.
        // The empty-keyword common case allocates no table. Evaluation
        // still happens once per argument in source order.
        let kw_at: Vec<Option<&str>> = if kw_specs.is_empty() {
            Vec::new()
        } else {
            let mut table = vec![None; arg_sources.len()];
            for (pos, name) in kw_specs {
                if let Some(slot) = table.get_mut(*pos as usize) {
                    if slot.is_none() {
                        *slot = Some(name.as_str());
                    }
                }
            }
            table
        };
        let mut positional = Vec::with_capacity(arg_sources.len());
        let mut keywords = Vec::with_capacity(kw_specs.len());
        for (i, arg) in arg_sources.iter().enumerate() {
            let value = self.vm_arg_value(fi, proto, arg, line)?;
            match kw_at.get(i).copied().flatten() {
                Some(name) => keywords.push((name.to_string(), value)),
                None => positional.push(value),
            }
        }
        Ok(EvaluatedArgs { positional, keywords })
    }

    fn vm_build_args(&self, fi: usize, proto: &Proto, meta: &CallMeta, line: usize) -> IResult<EvaluatedArgs> {
        self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)
    }

    fn vm_root_info<'a>(&self, fi: usize, proto: &'a Proto, root: &'a RootRef) -> RootInfo<'a> {
        match root {
            RootRef::Local(slot) => {
                let idx = *slot as usize;
                let name = proto.local_names.get(idx).map(|s| s.as_str()).unwrap_or("<local>");
                match self.vm_frames[fi].registers.get(idx).and_then(|v| v.clone()) {
                    Some(v) => RootInfo {
                        name,
                        kind: RootKind::Local,
                        value: Some(v),
                        storage: RootStorage::Local(idx),
                    },
                    None => RootInfo {
                        name,
                        kind: RootKind::LocalUninitialized,
                        value: None,
                        storage: RootStorage::Local(idx),
                    },
                }
            }
            RootRef::Capture(idx) => {
                let i = *idx as usize;
                let name = proto.capture_names.get(i).map(|s| s.as_str()).unwrap_or("<capture>");
                match self.vm_frames[fi].captures.get(i).and_then(|v| v.clone()) {
                    Some(v) => RootInfo {
                        name,
                        kind: RootKind::Captured,
                        value: Some(v),
                        storage: RootStorage::None,
                    },
                    None => RootInfo {
                        name,
                        kind: RootKind::CapturedUninitialized,
                        value: None,
                        storage: RootStorage::None,
                    },
                }
            }
            RootRef::Name(name) => {
                let name: &'a str = name.as_str();
                let module_id = self.vm_frames[fi].module_id;
                let env = &self.modules[module_id];
                // One `global_index` lookup for the global case (#145):
                // the former code looked the name up again to recover
                // the slot of the value `global_get` had just found.
                // A declared slot that is still `None` falls through
                // to imports/builtin/undefined exactly as before.
                let global_slot = env.global_index.get(name).copied().filter(|&slot| {
                    env.global_slots.get(slot).and_then(|v| v.as_ref()).is_some()
                });
                if let Some(slot) = global_slot {
                    let v = env
                        .global_slots
                        .get(slot)
                        .and_then(|v| v.as_ref())
                        .expect("assigned global slot");
                    RootInfo {
                        name,
                        kind: RootKind::Global,
                        value: Some(v.clone()),
                        storage: RootStorage::Global(slot),
                    }
                } else if let Some(v) = env.imports.get(name) {
                    RootInfo {
                        name,
                        kind: RootKind::Imported,
                        value: Some(v.clone()),
                        storage: RootStorage::None,
                    }
                } else if let Some(s) = builtin_static(name) {
                    RootInfo {
                        name,
                        kind: RootKind::BuiltinOnly,
                        value: Some(Value::BuiltinRef(s)),
                        storage: RootStorage::None,
                    }
                } else {
                    RootInfo {
                        name,
                        kind: RootKind::Undefined,
                        value: None,
                        storage: RootStorage::None,
                    }
                }
            }
        }
    }

    /// Assigned module-global slot for `name` in this frame's module
    /// (#145): one `global_index` lookup, `Some` only when the slot
    /// currently holds a value — exactly the condition under which
    /// `vm_root_info` resolves a name as `RootKind::Global` (a
    /// declared but unassigned slot still falls through to
    /// imported/builtin/undefined resolution in the generic paths).
    fn vm_global_assigned_slot(&self, fi: usize, name: &str) -> Option<usize> {
        let module_id = self.vm_frames[fi].module_id;
        let env = &self.modules[module_id];
        env.global_index.get(name).copied().filter(|&slot| {
            env.global_slots.get(slot).and_then(|v| v.as_ref()).is_some()
        })
    }

    /// One step of a place read from an already-resolved base value:
    /// index segments use `index_value`, key segments use
    /// module-export lookup on modules and `get_attribute_ctx`
    /// elsewhere — exactly the per-segment behavior of the former
    /// `vm_read_place` loop.
    fn vm_step_segment(&mut self, base: &Value, seg: &SegView<'_>, line: usize) -> IResult<Value> {
        match seg {
            SegView::Index(v) => index_value(base, v, line),
            SegView::Key(k) => match base {
                Value::Module(mv) => {
                    let mv = mv.clone();
                    self.module_export_value(&mv, k, line)
                }
                _ => self.get_attribute_ctx(base, k, line),
            },
        }
    }

    /// Walk resolved segments starting from a borrowed base (#145):
    /// the base itself is cloned only for an empty segment list;
    /// otherwise each step produces the owned next value directly, so
    /// a segmented read no longer clones the whole root first.
    fn vm_walk_segments_ref(
        &mut self,
        root: &Value,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        if segments.is_empty() {
            return Ok(root.clone());
        }
        let mut cur = self.vm_step_segment(root, segments.get(0), line)?;
        for i in 1..segments.len() {
            cur = self.vm_step_segment(&cur, segments.get(i), line)?;
        }
        Ok(cur)
    }

    /// Walk resolved segments starting from an already-cloned base
    /// (#145, module-global compound assignment): the owned base is
    /// returned as-is for an empty segment list instead of cloned again.
    fn vm_walk_segments_owned(
        &mut self,
        mut cur: Value,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        for i in 0..segments.len() {
            cur = self.vm_step_segment(&cur, segments.get(i), line)?;
        }
        Ok(cur)
    }

    fn vm_index_binary_const(
        &self,
        fi: usize,
        proto: &Proto,
        meta: &IndexBinaryConstMeta,
        line: usize,
    ) -> IResult<Value> {
        let inner_line = meta.inner_line as usize;
        let base = self.reg_get_named(fi, proto, meta.obj as u32, inner_line)?;
        let indexed = index_value(&base, &proto.constants[meta.k as usize], inner_line)?;
        let lhs = self.reg_get_named(fi, proto, meta.lhs as u32, line)?;
        apply_binary(meta.op, &lhs, &indexed, line)
    }

    fn vm_nested_index(
        &self,
        fi: usize,
        proto: &Proto,
        meta: &Index2Meta,
        line: usize,
    ) -> IResult<Value> {
        let inner_line = meta.inner_line as usize;
        let obj = self.reg_get_named(fi, proto, meta.obj as u32, inner_line)?;
        let k1 = self.reg_get_named(fi, proto, meta.outer as u32, inner_line)?;
        let mid = index_value(&obj, &k1, inner_line)?;
        let k2 = self.reg_get_named(fi, proto, meta.inner as u32, line)?;
        index_value(&mid, &k2, line)
    }

    fn vm_place_seg_view<'a>(
        &self,
        fi: usize,
        proto: &Proto,
        seg: &'a SegmentDesc,
        line: usize,
    ) -> IResult<SegView<'a>> {
        Ok(match seg {
            SegmentDesc::Key(k) => SegView::Key(k.as_str()),
            SegmentDesc::Index(r) => SegView::Index(self.reg_get(fi, *r as u32)?),
            SegmentDesc::IndexArg(src) => {
                SegView::Index(self.vm_arg_value(fi, proto, src, line)?)
            }
        })
    }

    fn vm_place_seg_views<'a>(
        &self,
        fi: usize,
        proto: &Proto,
        desc: &'a PlaceDesc,
        line: usize,
    ) -> IResult<SegViews<'a>> {
        // Empty/one/two-segment places (#145) carry only the views
        // they use — no 8-slot stack array is initialized for the
        // dominant `xs.method()`, `s[0] = …`, and `m.k = …` shapes.
        // Three to eight segments keep the reused stack buffer;
        // longer paths heap-allocate. Index registers are read in
        // `SegmentDesc` order in every arm, before any root read or
        // mutation.
        match desc.segments.len() {
            0 => Ok(SegViews::Empty),
            1 => Ok(SegViews::One(self.vm_place_seg_view(fi, proto, &desc.segments[0], line)?)),
            2 => {
                let first = self.vm_place_seg_view(fi, proto, &desc.segments[0], line)?;
                let second = self.vm_place_seg_view(fi, proto, &desc.segments[1], line)?;
                Ok(SegViews::Two(first, second))
            }
            len if len <= 8 => {
                let mut buf: [Option<SegView<'_>>; 8] = std::array::from_fn(|_| None);
                for (i, seg) in desc.segments.iter().enumerate() {
                    buf[i] = Some(self.vm_place_seg_view(fi, proto, seg, line)?);
                }
                Ok(SegViews::Stack { buf, len: desc.segments.len() })
            }
            _ => {
                let mut segments = Vec::with_capacity(desc.segments.len());
                for seg in &desc.segments {
                    segments.push(self.vm_place_seg_view(fi, proto, seg, line)?);
                }
                Ok(SegViews::Heap(segments))
            }
        }
    }

    fn vm_read_place(
        &mut self,
        info: &RootInfo<'_>,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        // Root-kind errors are the former `vm_read_root` ones, but a
        // valid root is borrowed for the walk (#145) instead of
        // cloned first: segmented reads clone only the values the
        // steps produce.
        let root = match info.kind {
            RootKind::Local
            | RootKind::Captured
            | RootKind::Global
            | RootKind::Imported
            | RootKind::BuiltinOnly => info.value.as_ref().ok_or_else(|| {
                err_kind(line, "undefined", format!("undefined variable '{}'", info.name))
            })?,
            RootKind::LocalUninitialized | RootKind::CapturedUninitialized => {
                return Err(uninitialized_error(line, info.name))
            }
            RootKind::Undefined => {
                return Err(err_kind(
                    line,
                    "undefined",
                    format!("undefined variable '{}'", info.name),
                ))
            }
        };
        self.vm_walk_segments_ref(root, segments, line)
    }

    /// Take the mutable root value for a place mutation (#98). The
    /// name/kind/storage identity comes from the caller-resolved
    /// `RootMeta` (borrowed name, no re-derivation or clone); only the
    /// storage extraction itself re-reads the current slot value, so a
    /// value reassigned by intervening user code (e.g. a sort
    /// comparator) is the one mutated, exactly as the former fresh
    /// resolution observed. Local/Global values are still `take()`n
    /// out of their slot so no alias survives into the mutation.
    fn vm_take_mutable_root<'a>(
        &mut self,
        fi: usize,
        root: &RootRef,
        meta: RootMeta<'a>,
        line: usize,
    ) -> IResult<MutableRoot<'a>> {
        match root {
            RootRef::Local(slot) => {
                let slot = *slot as usize;
                let value = self.vm_frames[fi].registers.get_mut(slot)
                    .and_then(|v| v.take())
                    .ok_or_else(|| uninitialized_error(line, meta.name))?;
                Ok(MutableRoot { name: meta.name, kind: RootKind::Local, value, storage: RootStorage::Local(slot) })
            }
            RootRef::Capture(idx) => {
                let idx = *idx as usize;
                let value = self.vm_frames[fi].captures.get(idx).and_then(|v| v.clone())
                    .ok_or_else(|| uninitialized_error(line, meta.name))?;
                if matches!(value, Value::Module(_)) {
                    Ok(MutableRoot { name: meta.name, kind: RootKind::Captured, value, storage: RootStorage::None })
                } else {
                    Err(captured_mutation_error(line, meta.name))
                }
            }
            RootRef::Name(name) => {
                let module_id = self.vm_frames[fi].module_id;
                if let RootStorage::Global(slot) = meta.storage {
                    let value = self.modules[module_id].global_slots[slot].take()
                        .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", meta.name)))?;
                    return Ok(MutableRoot { name: meta.name, kind: RootKind::Global, value, storage: RootStorage::Global(slot) });
                }
                if meta.kind == RootKind::Imported {
                    if let Some(value) = self.modules[module_id].imports.get(name).cloned() {
                        if matches!(value, Value::Module(_)) {
                            return Ok(MutableRoot { name: meta.name, kind: RootKind::Imported, value, storage: RootStorage::None });
                        }
                        return Err(err_kind(line, "immutable", format!("cannot mutate imported binding '{}' (read-only)", meta.name)));
                    }
                }
                Err(err_kind(line, "undefined", format!("undefined variable '{}'", meta.name)))
            }
        }
    }

    fn vm_put_root(&mut self, fi: usize, storage: &RootStorage, value: Value) {
        match storage {
            RootStorage::Local(slot) => {
                if *slot < self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers[*slot] = Some(value);
                }
            }
            RootStorage::Global(slot) => {
                let module_id = self.vm_frames[fi].module_id;
                if *slot < self.modules[module_id].global_slots.len() {
                    self.modules[module_id].global_slots[*slot] = Some(value);
                }
            }
            RootStorage::None => {}
        }
    }

    fn vm_mutate_root<R>(
        &mut self,
        fi: usize,
        root: &RootRef,
        meta: RootMeta<'_>,
        line: usize,
        op: impl FnOnce(&mut Interpreter, &mut Value) -> IResult<R>,
    ) -> IResult<R> {
        let mut mutable = self.vm_take_mutable_root(fi, root, meta, line)?;
        let result = op(self, &mut mutable.value);
        let value = std::mem::replace(&mut mutable.value, Value::None);
        self.vm_put_root(fi, &mutable.storage, value);
        let _ = (mutable.name, mutable.kind);
        result
    }

    fn vm_assign_place(&mut self, fi: usize, proto: &Proto, meta: &AssignMeta, line: usize) -> IResult<()> {
        // Resolve RHS and index operands in source order (#179), before
        // any root resolution/take so lowered simple-source errors keep
        // the original evaluation order and lines.
        let rhs = self.vm_arg_value(fi, proto, &meta.rhs, line)?;
        let segments = self.vm_place_seg_views(fi, proto, &meta.place, line)?;
        // Fast path for local-rooted place updates: take the unique local
        // value, read/write its path without heap-allocated segment lists,
        // and put it back. This preserves copy-on-write and avoids holding
        // extra aliases during mutation.
        if let RootRef::Local(slot) = meta.place.root {
            let slot = slot as usize;
            let mut root = match self.vm_frames[fi].registers.get_mut(slot).and_then(|v| v.take()) {
                Some(v) => v,
                None => {
                    let name = proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>");
                    return Err(uninitialized_error(line, name));
                }
            };
            let result = (|| -> IResult<()> {
                // Compound updates (#145): resolve the segment views
                // once — index registers in order, after the
                // uninitialized-local check above — walk the old value
                // from the borrowed root, apply, then descend/set
                // reusing the same views instead of re-reading the
                // index registers a second time. `old` is scoped to
                // the computed block so no alias survives into the
                // mutation. Plain updates keep the former flow below
                // (index registers read during descend, once).
                if let Some(bop) = meta.op {
                    let computed = {
                        let old = self.vm_walk_segments_ref(&root, &segments, line)?;
                        apply_binary(bop, &old, &rhs, line)?
                    };
                    if segments.is_empty() {
                        return Err(err_kind(line, "value", "invalid assignment target"));
                    }
                    let last = segments.len() - 1;
                    let mut parent: &mut Value = &mut root;
                    for i in 0..last {
                        parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                    }
                    return set_final(parent, segments.get(last).seg_ref(), computed, line);
                }
                if segments.is_empty() {
                    return Err(err_kind(line, "value", "invalid assignment target"));
                }
                let last = segments.len() - 1;
                let mut parent: &mut Value = &mut root;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), rhs, line)
            })();
            self.vm_frames[fi].registers[slot] = Some(root);
            return result;
        }
        // Fast path for module-global-rooted place updates (#145):
        // `name` resolves to an assigned global slot (one lookup via
        // `vm_global_assigned_slot`; an unassigned/missing/imported/
        // builtin name falls through to the generic path below with
        // its exact errors). Segment views are built first (index
        // registers in order), mirroring the generic path. Compound
        // updates read the old value from a single clone of the
        // current slot, apply, then take the current slot value and
        // mutate it — the same take-after-read flow as
        // `vm_mutate_root`, so a value reassigned by a host getter
        // during the read is the one mutated. Plain updates take the
        // slot directly. Empty segments keep the generic
        // invalid-target errors (after the compound read/apply,
        // before any mutation).
        if let RootRef::Name(global_name) = &meta.place.root {
            if let Some(slot) = self.vm_global_assigned_slot(fi, global_name) {
                let module_id = self.vm_frames[fi].module_id;
                if let Some(bop) = meta.op {
                    let computed = {
                        let base = self.modules[module_id]
                            .global_slots
                            .get(slot)
                            .and_then(|v| v.clone())
                            .ok_or_else(|| {
                                err_kind(
                                    line,
                                    "undefined",
                                    format!("undefined variable '{}'", global_name),
                                )
                            })?;
                        let old = self.vm_walk_segments_owned(base, &segments, line)?;
                        apply_binary(bop, &old, &rhs, line)?
                    };
                    if segments.is_empty() {
                        return Err(err_kind(line, "value", "invalid assignment target"));
                    }
                    let mut root = match self.modules[module_id]
                        .global_slots
                        .get_mut(slot)
                        .and_then(|v| v.take())
                    {
                        Some(v) => v,
                        None => {
                            return Err(err_kind(
                                line,
                                "undefined",
                                format!("undefined variable '{}'", global_name),
                            ))
                        }
                    };
                    let result = (|| -> IResult<()> {
                        let last = segments.len() - 1;
                        let mut parent: &mut Value = &mut root;
                        for i in 0..last {
                            parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                        }
                        set_final(parent, segments.get(last).seg_ref(), computed, line)
                    })();
                    if slot < self.modules[module_id].global_slots.len() {
                        self.modules[module_id].global_slots[slot] = Some(root);
                    }
                    return result;
                }
                if segments.is_empty() {
                    return Err(err_kind(line, "value", "invalid assignment target"));
                }
                let mut root = match self.modules[module_id]
                    .global_slots
                    .get_mut(slot)
                    .and_then(|v| v.take())
                {
                    Some(v) => v,
                    None => {
                        return Err(err_kind(
                            line,
                            "undefined",
                            format!("undefined variable '{}'", global_name),
                        ))
                    }
                };
                let result = (|| -> IResult<()> {
                    let last = segments.len() - 1;
                    let mut parent: &mut Value = &mut root;
                    for i in 0..last {
                        parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                    }
                    set_final(parent, segments.get(last).seg_ref(), rhs, line)
                })();
                if slot < self.modules[module_id].global_slots.len() {
                    self.modules[module_id].global_slots[slot] = Some(root);
                }
                return result;
            }
        }
        // Resolve the root once (#98): `info` serves the compound read,
        // its borrowed name/kind/storage (`meta_root`) serve the
        // mutation, and the cloned root value is dropped before mutating
        // so no alias survives into a `make_*_mut` call. Segment index
        // registers are still read (in order) before the read/mutation,
        // exactly as the former owned-segment materialization did.
        let info = self.vm_root_info(fi, proto, &meta.place.root);
        if let Some(bop) = meta.op {
            // `info.kind` already encodes the builtin-only case from
            // the single root resolution above (`is_builtin` is
            // exactly `builtin_static(name).is_some()`), so the
            // former second global/imports lookup is unnecessary (#145).
            if info.kind == RootKind::BuiltinOnly {
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", info.name)));
            }
            let old = self.vm_read_place(&info, &segments, line)?;
            let computed = apply_binary(bop, &old, &rhs, line)?;
            if segments.is_empty() {
                return Err(err_kind(line, "value", "invalid assignment target"));
            }
            let meta_root = info.meta();
            drop(info);
            let last = segments.len() - 1;
            self.vm_mutate_root(fi, &meta.place.root, meta_root, line, |_interp, root_value| {
                let mut parent: &mut Value = root_value;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), computed, line)
            })?;
        } else {
            if segments.is_empty() {
                return Err(err_kind(line, "value", "invalid assignment target"));
            }
            let meta_root = info.meta();
            drop(info);
            let last = segments.len() - 1;
            self.vm_mutate_root(fi, &meta.place.root, meta_root, line, |_interp, root_value| {
                let mut parent: &mut Value = root_value;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), rhs, line)
            })?;
        }
        Ok(())
    }

    fn vm_assign_binding(&mut self, fi: usize, target: &BindingTarget, value: Value, line: usize) -> IResult<()> {
        match target {
            BindingTarget::Local(slot) => {
                let slot = *slot as usize;
                if slot >= self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers.resize(slot + 1, None);
                }
                self.vm_frames[fi].registers[slot] = Some(value);
                Ok(())
            }
            BindingTarget::Global(slot) => {
                let module_id = self.vm_frames[fi].module_id;
                let slot = *slot as usize;
                if slot >= self.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.modules[module_id].global_slots[slot] = Some(value);
                Ok(())
            }
            BindingTarget::Imported(name) => {
                Err(err_kind(line, "immutable", format!("cannot assign to imported binding '{}'", name)))
            }
        }
    }

    fn vm_bind_destructure(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<()> {
        match desc {
            PatternDesc::Binding { target } => self.vm_assign_binding(fi, target, value.clone(), line),
            PatternDesc::List(elems) => {
                let Value::List(items) = value else {
                    return Err(err_kind(
                        line,
                        "type",
                        format!("cannot destructure {} (type {}) as a list", value.repr(), value.type_name()),
                    ));
                };
                if items.len() != elems.len() {
                    return Err(err_kind(
                        line,
                        "value",
                        format!(
                            "cannot destructure list of length {} into {} names",
                            items.len(),
                            elems.len()
                        ),
                    ));
                }
                for (sub, item) in elems.iter().zip(items.iter()) {
                    self.vm_bind_destructure(fi, proto, sub, item, line)?;
                }
                Ok(())
            }
            PatternDesc::Invalid => Err(err_kind(line, "value", "invalid destructuring pattern")),
            _ => Err(err_kind(line, "value", "invalid destructuring pattern")),
        }
    }

    /// Test desc against value and, only on a full match, perform
    /// its bindings (#86).
    ///
    /// Two passes keep this allocation-free on both paths: the shape
    /// pass (vm_pattern_matches) performs no binding writes and no
    /// heap allocation, so a failed arm -- including one whose deep
    /// subpattern fails after earlier fields would have bound -- leaves
    /// every destination untouched (failure atomicity). Only when the
    /// whole pattern matched does the binding pass (vm_bind_pattern)
    /// walk the tree again writing each binding directly, in the same
    /// depth-first field order the previous collected-bindings
    /// assignment used. Nothing runs user code between the passes (the
    /// shape pass only reads registers, enum fields, and compares
    /// literals), so the binding pass cannot newly fail on shape; its
    /// only errors are the assignment errors themselves (e.g. an
    /// imported target), raised in the same order and after the same
    /// preceding assignments as before. Assignments still happen
    /// before any guard is evaluated by the caller, exactly as before.
    fn vm_test_pattern(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<bool> {
        if !self.vm_pattern_matches(fi, proto, desc, value, line)? {
            return Ok(false);
        }
        self.vm_bind_pattern(fi, proto, desc, value, line)?;
        Ok(true)
    }

    /// Shape-only pattern test: no binding writes, no allocation.
    fn vm_pattern_matches(
        &self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<bool> {
        match desc {
            PatternDesc::Wildcard => Ok(true),
            PatternDesc::Literal(lit) => Ok(lit == value),
            PatternDesc::Invalid | PatternDesc::List(_) => Ok(false),
            PatternDesc::Binding { .. } => Ok(true),
            PatternDesc::Variant { head_reg, variant, fields } => {
                let Value::EnumValue(ev) = value else {
                    return Ok(false);
                };
                let head = self.reg_get(fi, *head_reg as u32)?;
                let Value::EnumType(decl) = head else {
                    return Err(err_kind(line, "type", "internal error: unresolved enum head"));
                };
                if !Rc::ptr_eq(ev.enum_type(), &decl) || ev.variant() != *variant {
                    return Ok(false);
                }
                for (fname, sub) in fields {
                    let Some(fv) = ev.field_value(fname) else {
                        return Ok(false);
                    };
                    if !self.vm_pattern_matches(fi, proto, sub, fv, line)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    /// Write a pattern's bindings directly to their destinations.
    /// Callers must have established vm_pattern_matches for the same
    /// pattern and value first; the shape re-checks here therefore
    /// cannot fail (no user code runs between the passes), and any
    /// mismatch is an internal error rather than a silent partial
    /// bind. Traversal order matches the old collected-bindings order.
    fn vm_bind_pattern(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<()> {
        match desc {
            PatternDesc::Wildcard | PatternDesc::Literal(_) | PatternDesc::Invalid | PatternDesc::List(_) => {
                Ok(())
            }
            PatternDesc::Binding { target } => self.vm_assign_binding(fi, target, value.clone(), line),
            PatternDesc::Variant { head_reg, variant, fields } => {
                let Value::EnumValue(ev) = value else {
                    return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                };
                let head = self.reg_get(fi, *head_reg as u32)?;
                let Value::EnumType(decl) = head else {
                    return Err(err_kind(line, "type", "internal error: unresolved enum head"));
                };
                if !Rc::ptr_eq(ev.enum_type(), &decl) || ev.variant() != *variant {
                    return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                }
                for (fname, sub) in fields {
                    let Some(fv) = ev.field_value(fname) else {
                        return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                    };
                    self.vm_bind_pattern(fi, proto, sub, fv, line)?;
                }
                Ok(())
            }
        }
    }

    // ---- construction / methods -------------------------------------------

    fn vm_construct(&mut self, fi: usize, proto: &Proto, meta: &ConstructMeta, line: usize) -> IResult<Value> {
        let _ = proto;
        match &meta.head {
            ConstructHead::Prepared { reg, variant, is_variant_reg } => {
                let is_variant = self.reg_get(fi, *is_variant_reg as u32)?.truthy();
                if is_variant {
                    let prefix = self.reg_get(fi, *reg as u32)?;
                    let Value::EnumType(decl) = prefix else {
                        return Err(err_kind(line, "type", "internal error: prepared enum head"));
                    };
                    self.vm_construct_enum_meta(&decl, variant, fi, &meta.fields, line)
                } else {
                    let head = self.reg_get(fi, *reg as u32)?;
                    let Value::RecordType(rt) = head else {
                        return Err(err_kind(line, "type", "internal error: prepared record head"));
                    };
                    self.vm_construct_record_meta(rt, fi, &meta.fields, line)
                }
            }
            ConstructHead::Prefix { reg, last } => {
                let prefix = self.reg_get(fi, *reg as u32)?;
                match prefix {
                    Value::EnumType(decl) => self.vm_construct_enum_meta(&decl, last, fi, &meta.fields, line),
                    Value::RecordType(rt) => {
                        Err(err_kind(line, "type", format!("record type {} has no variants", rt.name())))
                    }
                    other => {
                        let head_value = match &other {
                            Value::Module(mv) => {
                                let mv = mv.clone();
                                self.module_export_value(&mv, last, line)?
                            }
                            Value::Host(_) => self.host_property(&other, last, line)?,
                            _ => get_attribute(&other, last, line)?,
                        };
                        self.vm_construct_from_value_meta(head_value, fi, &meta.fields, line)
                    }
                }
            }
            ConstructHead::Value(reg) => {
                let head_value = self.reg_get(fi, *reg as u32)?;
                self.vm_construct_from_value_meta(head_value, fi, &meta.fields, line)
            }
        }
    }

    fn vm_construct_from_value_meta(
        &mut self,
        head_value: Value,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        match head_value {
            Value::EnumType(decl) => {
                let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                Err(err_kind(
                    line,
                    "type",
                    format!(
                        "enum type {} requires a variant name (write {}.{} {{ ... }})",
                        decl.name(), decl.name(), first
                    ),
                ))
            }
            Value::RecordType(rt) => self.vm_construct_record_meta(rt, fi, fields, line),
            other => Err(err_kind(
                line,
                "type",
                format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
            )),
        }
    }

    fn vm_construct_record_meta(
        &mut self,
        record_type: Rc<RecordTypeVal>,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        // #150: no per-literal slot_regs heap Vec at any field
        // count, and no construct-index cache work for the common
        // declaration-order literal form.
        let declared = record_type.fields();
        // Fast path: supplied fields already appear in declaration
        // order and the declared names are unique, so supplied
        // order is declaration order and no field can be duplicate,
        // unknown, or missing; fill the values buffer directly in
        // supplied order. Uniqueness matters: a degenerate
        // declaration repeating a name (only host-built types can;
        // parser-built ones cannot) makes the second supplied
        // occurrence of that name a duplicate in the general path,
        // so such types must not take this path.
        if fields.len() == declared.len()
            && fields.iter().zip(declared.iter()).all(|((name, _), decl)| name == decl)
            && declared.iter().enumerate().all(|(idx, decl)| !declared[..idx].contains(decl))
        {
            let mut values: Vec<Value> = Vec::with_capacity(declared.len());
            for (_name, reg) in fields {
                values.push(self.vm_frames[fi].registers[*reg as usize].clone().unwrap_or(Value::None));
            }
            return Ok(Value::Record(Rc::new(RecordVal { typ: record_type, fields: values })));
        }
        // General path: validation/reordering re-scans the
        // compile-time supplied list instead of tracking filled
        // slots in a heap Vec (as the enum path does since #100).
        // Precedence is unchanged: looping in supplied order,
        // duplicate before unknown for each name, then missing in
        // declaration order. A supplied name is a duplicate
        // exactly when an earlier supplied entry declared the same
        // slots (the former filled-slot test over declared_slots);
        // distinct declared names own disjoint slot sets because
        // each declared slot carries exactly one name, so slot
        // intersection is non-empty iff the earlier name is the
        // same name. Multi-slot declared names are covered: a
        // repeated name intersects its own slots.
        let index = self.construct_index_cache.record_index(&record_type);
        for (supplied_idx, (name, _reg)) in fields.iter().enumerate() {
            match index.declared_slots(name) {
                Some(_slots) => {
                    if fields[..supplied_idx].iter().any(|(prev_name, _)| prev_name == name) {
                        return Err(err_kind(line, "value", format!("duplicate field '{}' in record {}", name, record_type.name())));
                    }
                }
                None => {
                    return Err(err_kind(line, "key", format!("record {} has no field '{}'", record_type.name(), name)));
                }
            }
        }
        // Build in declaration order in a single pass; the first
        // declared field no supplied entry fills is the missing
        // error (a declared slot is filled iff its declared name
        // was supplied, multi-slot names included).
        let mut values: Vec<Value> = Vec::with_capacity(declared.len());
        for decl in declared {
            let reg = fields
                .iter()
                .find(|(name, _)| name == decl)
                .map(|(_, reg)| *reg)
                .ok_or_else(|| err_kind(line, "value", format!("missing field '{}' for record {}", decl, record_type.name())))?;
            values.push(self.vm_frames[fi].registers[reg as usize].clone().unwrap_or(Value::None));
        }
        Ok(Value::Record(Rc::new(RecordVal { typ: record_type, fields: values })))
    }

    fn vm_construct_enum_meta(
        &mut self,
        decl: &Rc<EnumTypeVal>,
        variant_name: &str,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        // #43: variant and field lookup through the cached per-type
        // index (no per-execution linear scan of variants or fields).
        // Precedence is unchanged: unknown variant first, then, looping
        // in supplied order, duplicate before unknown for each name,
        // then missing in declaration order.
        let index = self.construct_index_cache.enum_index(decl);
        let Some(variant_idx) = index.variant_index(variant_name) else {
            return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), variant_name)));
        };
        let vdecl = &decl.variants()[variant_idx];
        // #100: no slot_regs Vec and no (name, value) buffer on this
        // path — the only allocations are the declaration-order
        // values Vec and the Rc<EnumVal> box (2 total; 1 for a
        // zero-field variant, whose empty Vec allocates nothing).
        // Duplicate/missing checks re-scan the compile-time supplied
        // list instead of tracking filled slots in a heap Vec: a
        // supplied name is a duplicate when its declared slots
        // intersect any earlier supplied entry's slots (exactly the
        // former filled-slot union, multi-slot declared names
        // included), and a declared slot is missing when no supplied
        // entry fills it. Error precedence is unchanged.
        let fills_slot = |name: &str, slot: usize| {
            index
                .declared_slots(variant_idx, name)
                .is_some_and(|slots| slots.contains(&slot))
        };
        for (supplied_idx, (name, _reg)) in fields.iter().enumerate() {
            let Some(slots) = index.declared_slots(variant_idx, name) else {
                return Err(err_kind(
                    line,
                    "type",
                    format!("variant {}.{} has no field '{}'", decl.name(), variant_name, name),
                ));
            };
            let duplicate = fields[..supplied_idx].iter().any(|(prev_name, _)| {
                index
                    .declared_slots(variant_idx, prev_name)
                    .is_some_and(|prev_slots| prev_slots.iter().any(|slot| slots.contains(slot)))
            });
            if duplicate {
                return Err(err_kind(
                    line,
                    "value",
                    format!("duplicate field '{}' in variant {}.{}", name, decl.name(), variant_name),
                ));
            }
        }
        for (slot, f) in vdecl.fields().iter().enumerate() {
            if !fields.iter().any(|(name, _)| fills_slot(name, slot)) {
                return Err(err_kind(
                    line,
                    "value",
                    format!("missing field '{}' for variant {}.{}", f, decl.name(), variant_name),
                ));
            }
        }
        let mut values: Vec<Value> = Vec::with_capacity(vdecl.fields().len());
        for slot in 0..vdecl.fields().len() {
            let reg = fields
                .iter()
                .find(|(name, _)| fills_slot(name, slot))
                .map(|(_, reg)| *reg)
                .expect("missing checked");
            let value = self.vm_frames[fi].registers[reg as usize].clone().unwrap_or(Value::None);
            values.push(value);
        }
        Ok(Value::EnumValue(Rc::new(EnumVal::new_declared(decl.clone(), variant_idx, values))))
    }

    fn vm_method_call(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let flags = meta.flags;
        // Fast paths (#144): bare local and module-global bindings
        // with no place segments and only positional arguments,
        // dispatched on the compile-time interned id/flags. Receiver
        // values are borrowed for read-only methods; module/host/
        // channel headers are cloned only for their own dispatch.
        if meta.keywords.is_empty() && !flags.contains(MethodFlags::SORT) {
            if let MethodReceiver::Place(place) = &meta.receiver {
                if place.segments.is_empty() {
                    if let RootRef::Local(slot) = place.root {
                        return self.vm_method_call_local(fi, proto, meta, slot, dest, line);
                    }
                    if let RootRef::Name(name) = &place.root {
                        if let Some(global_slot) = self.vm_global_assigned_slot(fi, name) {
                            return self.vm_method_call_global(fi, proto, meta, global_slot, dest, line);
                        }
                    }
                }
            }
        }
        if flags.contains(MethodFlags::SORT) {
            let args = self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)?;
            return self.vm_sort_call(fi, proto, &meta.receiver, args, dest, line);
        }
        // Stack-args slow path (#98, #153): keywords-free calls with at most
        // four arguments (the captured/imported/segmented and
        // value-receiver shapes the fast paths above cannot take) evaluate into
        // sized stack storage — the same pattern as that fast path and the
        // OP_CALL small-arg paths — and dispatch on the slice, so no
        // `EvaluatedArgs` Vec materializes. Arguments are still
        // evaluated, in source order, before the receiver is resolved.
        // Keyword or larger calls keep the pre-sized `vm_collect_args`
        // fallback in `vm_method_call_inner`.
        if meta.keywords.is_empty() && meta.args.len() <= 4 {
            let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
            return self.vm_method_call_inner(fi, proto, meta, dest, line, small_args.as_slice(), &[]);
        }
        let args = self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)?;
        self.vm_method_call_inner(fi, proto, meta, dest, line, &args.positional, &args.keywords)
    }

    /// Bare-local empty-segment fast path (#144): arguments are
    /// evaluated first (as before), then the receiver register is
    /// classified by borrowing it -- no receiver clone on the
    /// read-only path. Module/host/channel headers are cloned only
    /// for their own dispatch (which can re-enter the interpreter).
    fn vm_method_call_local(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        slot: u16,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let slot = slot as usize;
        let method = &meta.method;
        let id = meta.id;
        let is_copy = meta.flags.contains(MethodFlags::COPY);
        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
        let args_slice = small_args.as_slice();
        let (is_module, is_host, is_channel, is_cell, mutating) = {
            let Some(receiver) = self.vm_frames[fi].registers.get(slot).and_then(|v| v.as_ref()) else {
                let name = proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>");
                return Err(uninitialized_error(line, name));
            };
            (
                matches!(receiver, Value::Module(_)),
                matches!(receiver, Value::Host(_)),
                matches!(receiver, Value::Channel(_)),
                matches!(receiver, Value::Cell(_)),
                id.is_receiver_mutating(receiver),
            )
        };
        if !is_copy && is_module {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.vm_call_module_export_slice(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_host {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.dispatch_host_method(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_channel {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.vm_channel_method(&probe, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if mutating {
            let target = self.vm_frames[fi].registers[slot].as_mut().expect("checked local");
            let out = call_method_on_value_id(target, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if is_cell {
            let cell_handle = match self.vm_frames[fi].registers.get(slot).and_then(|v| v.as_ref()) {
                Some(Value::Cell(cell)) => cell.clone(),
                _ => unreachable!("checked cell local"),
            };
            self.register_cell_value(&Value::Cell(cell_handle));
        }
        let receiver = self.vm_frames[fi].registers[slot].as_ref().expect("checked local");
        let out = call_method_on_value_readonly(receiver, id, method, args_slice, line)?;
        self.vm_store_dest(fi, dest, out);
        Ok(())
    }

    /// Bare module-global empty-segment fast path (#144): takes or
    /// borrows the global slot directly, without root-info clones,
    /// segment-view construction, or a place re-read. Arguments are
    /// evaluated in source order before the receiver is re-read,
    /// exactly as the slow place path observes them; mutating calls
    /// take the slot and put it back on error too (mirroring
    /// vm_mutate_root), so copy-on-write alias isolation is kept.
    fn vm_method_call_global(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        slot: usize,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let method = &meta.method;
        let id = meta.id;
        let is_copy = meta.flags.contains(MethodFlags::COPY);
        let name = match &meta.receiver {
            MethodReceiver::Place(place) => match &place.root {
                RootRef::Name(name) => name.as_str(),
                _ => unreachable!("global fast path requires a name root"),
            },
            _ => unreachable!("global fast path requires a place receiver"),
        };
        let module_id = self.vm_frames[fi].module_id;
        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
        let args_slice = small_args.as_slice();
        let (is_module, is_host, is_channel, is_cell, mutating) = {
            // Post-argument recheck (#145 nuance, kept): the slot
            // mapping is stable, but if the name no longer maps to
            // this assigned slot (module reset during a nested
            // call), hand the already-evaluated arguments to the
            // generic place path instead of re-evaluating them.
            let still_global = self.modules[module_id].global_index.get(name).copied() == Some(slot)
                && self.modules[module_id].global_slots.get(slot).and_then(|v| v.as_ref()).is_some();
            if !still_global {
                return self.vm_method_call_inner(fi, proto, meta, dest, line, args_slice, &[]);
            }
            let receiver = self.modules[module_id].global_slots[slot].as_ref().expect("checked global");
            (
                matches!(receiver, Value::Module(_)),
                matches!(receiver, Value::Host(_)),
                matches!(receiver, Value::Channel(_)),
                matches!(receiver, Value::Cell(_)),
                id.is_receiver_mutating(receiver),
            )
        };
        if !is_copy && is_module {
            let probe = self.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.vm_call_module_export_slice(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_host {
            let probe = self.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.dispatch_host_method(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_channel {
            let probe = self.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.vm_channel_method(&probe, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if mutating {
            let mut value = self.modules[module_id].global_slots[slot].take()
                .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", name)))?;
            let out = call_method_on_value_id(&mut value, id, method, args_slice, line);
            self.modules[module_id].global_slots[slot] = Some(value);
            let out = out?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if is_cell {
            let cell_handle = match self.modules[module_id].global_slots.get(slot).and_then(|v| v.as_ref()) {
                Some(Value::Cell(cell)) => cell.clone(),
                _ => unreachable!("checked cell global"),
            };
            self.register_cell_value(&Value::Cell(cell_handle));
        }
        let receiver = self.modules[module_id].global_slots[slot].as_ref().expect("checked global");
        let out = call_method_on_value_readonly(receiver, id, method, args_slice, line)?;
        self.vm_store_dest(fi, dest, out);
        Ok(())
    }

    fn vm_method_call_inner(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        dest: u16,
        line: usize,
        positional: &[Value],
        keywords: &[(String, Value)],
    ) -> IResult<()> {
        let method = &meta.method;
        let id = meta.id;
        let flags = meta.flags;
        match &meta.receiver {
            MethodReceiver::Value(reg) => {
                let reg = *reg;
                let is_copy = flags.contains(MethodFlags::COPY);
                // Classify by borrowing the register (#144): only
                // module/host/channel/mutating dispatches clone the
                // receiver header (or a throwaway owned copy).
                let (is_module, is_host, is_channel, is_cell, mutating) = {
                    let receiver = self.vm_frames[fi].registers.get(reg as usize).and_then(|v| v.as_ref())
                        .ok_or_else(|| err_kind(0, "value", "internal error: read of unset VM register"))?;
                    (
                        matches!(receiver, Value::Module(_)),
                        matches!(receiver, Value::Host(_)),
                        matches!(receiver, Value::Channel(_)),
                        matches!(receiver, Value::Cell(_)),
                        id.is_receiver_mutating(receiver),
                    )
                };
                if !is_copy && is_module {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.vm_call_module_export_args(&owned, method, positional, keywords, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if is_cell {
                    let cell_handle = match self.vm_frames[fi].registers.get(reg as usize).and_then(|v| v.as_ref()) {
                        Some(Value::Cell(cell)) => cell.clone(),
                        _ => unreachable!("checked cell value receiver"),
                    };
                    self.register_cell_value(&Value::Cell(cell_handle));
                }
                if !keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                }
                if !is_copy && is_host {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.dispatch_host_method(&owned, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !is_copy && is_channel {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.vm_channel_method(&owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if mutating {
                    let mut owned = self.reg_get(fi, reg as u32)?;
                    let out = call_method_on_value_id(&mut owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                let receiver = self.vm_frames[fi].registers[reg as usize].as_ref().expect("checked value receiver");
                let out = call_method_on_value_readonly(receiver, id, method, positional, line)?;
                self.vm_store_dest(fi, dest, out);
                Ok(())
            }
            MethodReceiver::Place(place) => {
                let root = &place.root;
                // Resolve the root once (#98): the borrowed name and the
                // cloned value in `info` serve every check and the place
                // read below; no name String is cloned on the success path.
                let info = self.vm_root_info(fi, proto, root);
                let root_name = info.name;
                let is_enum = matches!(info.value, Some(Value::EnumType(_)) | Some(Value::EnumValue(_)));
                let by_value = flags.contains(MethodFlags::COPY) || is_enum;
                let segments = self.vm_place_seg_views(fi, proto, place, line)?;
                if by_value {
                    let mut owned = self.vm_read_place(&info, &segments, line)?;
                    if matches!(owned, Value::Cell(_)) {
                        self.register_cell_value(&owned);
                    }
                    if !keywords.is_empty() {
                        return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                    }
                    let out = call_method_on_value_id(&mut owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                let kind = info.kind;
                if kind == RootKind::BuiltinOnly && flags.contains(MethodFlags::MUTATING_NAME) {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                }
                let receiver_value = self.vm_read_place(&info, &segments, line)?;
                if matches!(receiver_value, Value::Cell(_)) {
                    self.register_cell_value(&receiver_value);
                }
                if matches!(receiver_value, Value::Module(_)) {
                    let out = self.vm_call_module_export_args(&receiver_value, method, positional, keywords, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                }
                if matches!(receiver_value, Value::Host(_)) {
                    let out = self.dispatch_host_method(&receiver_value, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                // Channel methods act through the shared handle and
                // never require a mutable place (SPEC 7.1): send/
                // receive are read-only lazy tasks and close() is the
                // shared-handle mutating exception, including on
                // captured/imported bindings and temporaries.
                if !flags.contains(MethodFlags::COPY) && matches!(receiver_value, Value::Channel(_)) {
                    let out = self.vm_channel_method(&receiver_value, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !id.is_receiver_mutating(&receiver_value) {
                    let out = call_method_on_value_readonly(&receiver_value, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                // Mutating COW methods on a place.
                // `info.value` is the root itself (the receiver read
                // above already succeeded, so it is present): borrow it
                // for the module check instead of cloning the root a
                // third time (#145).
                if let Some(Value::Module(mv)) = &info.value {
                    if let Some(SegView::Key(k)) = segments.first() {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k),
                        ));
                    }
                }
                // Drop both root-value clones before mutating so no alias
                // survives into the `make_*_mut` call (COW); only the
                // borrowed identity crosses into `vm_mutate_root`.
                let meta_root = info.meta();
                drop(info);
                drop(receiver_value);
                match kind {
                    RootKind::Captured => return Err(captured_mutation_error(line, root_name)),
                    RootKind::Imported => {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("cannot mutate imported binding '{}' (read-only)", root_name),
                        ));
                    }
                    RootKind::Local | RootKind::Global => {
                        let out = self.vm_mutate_root(fi, root, meta_root, line, |interp, root_value| {
                            let mut target: &mut Value = root_value;
                            for i in 0..segments.len() {
                                target = descend_mut(target, segments.get(i).seg_ref(), line)?;
                            }
                            let _ = interp;
                            call_method_on_value_id(target, id, method, positional, line)
                        })?;
                        self.vm_store_dest(fi, dest, out);
                        return Ok(());
                    }
                    RootKind::LocalUninitialized | RootKind::CapturedUninitialized => {
                        return Err(uninitialized_error(line, root_name));
                    }
                    RootKind::BuiltinOnly | RootKind::Undefined => {
                        return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                    }
                }
            }
        }
    }

    fn vm_store_dest(&mut self, fi: usize, dest: u16, value: Value) {
        self.reg_set(fi, dest as u32, value);
    }

    fn vm_call_module_export(&mut self, receiver: &Value, name: &str, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        self.call_module_export_value(receiver, name, args, line)
    }

    fn vm_call_module_export_slice(&mut self, receiver: &Value, name: &str, args: &[Value], line: usize) -> IResult<Value> {
        self.call_module_export_value_slice(receiver, name, args, line)
    }

    /// Module-export call from evaluated slices (#98): keywords-free
    /// calls (the overwhelmingly common shape, including every stack-args
    /// dispatch) borrow the positional slice end to end; only a call
    /// carrying keywords materializes an owned `EvaluatedArgs` for the
    /// positional/keyword entry point, because the slice entry points
    /// are positional-only and keyword binding (VM functions) and
    /// keyword rejection (native/builtin functions) are defined there.
    fn vm_call_module_export_args(&mut self, receiver: &Value, name: &str, positional: &[Value], keywords: &[(String, Value)], line: usize) -> IResult<Value> {
        if keywords.is_empty() {
            self.vm_call_module_export_slice(receiver, name, positional, line)
        } else {
            self.vm_call_module_export(
                receiver,
                name,
                EvaluatedArgs { positional: positional.to_vec(), keywords: keywords.to_vec() },
                line,
            )
        }
    }

    fn vm_sort_call(
        &mut self,
        fi: usize,
        proto: &Proto,
        receiver: &MethodReceiver,
        args: EvaluatedArgs,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        match receiver {
            MethodReceiver::Place(place) => {
                let root = &place.root;
                let info = self.vm_root_info(fi, proto, root);
                let root_name = info.name;
                if info.kind == RootKind::BuiltinOnly {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                }
                let segments = self.vm_place_seg_views(fi, proto, place, line)?;
                let base = self.vm_read_place(&info, &segments, line)?;
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
                }
                if matches!(base, Value::Module(_)) {
                    let out = self.vm_call_module_export(
                        &base,
                        "sort",
                        EvaluatedArgs { positional: args.positional, keywords: Vec::new() },
                        line,
                    )?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if matches!(base, Value::Host(_)) {
                    let out = self.dispatch_host_method(&base, "sort", &args.positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                arity("sort()", &args.positional, &[0, 1], line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("sort() must be called on a list, got {}", other.type_name()),
                        ));
                    }
                };
                // `info.value` is the root itself (the receiver read
                // above already succeeded, so it is present): borrow it
                // for the module check instead of cloning the root a
                // third time (#145).
                if let Some(Value::Module(mv)) = &info.value {
                    if let Some(SegView::Key(k)) = segments.first() {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k),
                        ));
                    }
                }
                if info.kind == RootKind::Imported {
                    return Err(err_kind(
                        line,
                        "immutable",
                        format!("cannot mutate imported binding '{}' (read-only)", root_name),
                    ));
                }
                if info.kind == RootKind::Captured {
                    return Err(captured_mutation_error(line, root_name));
                }
                // The borrowed identity crosses the comparator call below
                // (its name/kind/storage cannot change: slots are fixed
                // and captured/imported kinds already returned above);
                // the cloned root values are dropped first so no alias
                // survives into the mutation. `vm_mutate_root` re-reads
                // the current slot value, so a list the comparator
                // reassigned into this place is the one sorted in place.
                let meta_root = info.meta();
                drop(base);
                drop(info);
                let sorted = self.sorted_items(&items, &args.positional, line)?;
                self.vm_mutate_root(fi, root, meta_root, line, |_interp, root_value| {
                    let mut target: &mut Value = root_value;
                    for i in 0..segments.len() {
                        target = descend_mut(target, segments.get(i).seg_ref(), line)?;
                    }
                    // #96: replace the whole list value instead of
                    // `make_list_mut`-then-overwrite, which cloned a
                    // shared buffer only to discard it immediately.
                    // Aliases keep the old `Rc` either way, so the
                    // COW isolation is identical.
                    if matches!(target, Value::List(_)) {
                        *target = Value::List(Rc::new(sorted));
                        Ok(())
                    } else {
                        Err(err_kind(line, "type", format!("expected list, got {}", target.type_name())))
                    }
                })?;
                self.vm_store_dest(fi, dest, Value::None);
                Ok(())
            }
            MethodReceiver::Value(reg) => {
                let base = self.reg_get(fi, *reg as u32)?;
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
                }
                if matches!(base, Value::Module(_)) {
                    let out = self.vm_call_module_export(
                        &base,
                        "sort",
                        EvaluatedArgs { positional: args.positional, keywords: Vec::new() },
                        line,
                    )?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if matches!(base, Value::Host(_)) {
                    let out = self.dispatch_host_method(&base, "sort", &args.positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                arity("sort()", &args.positional, &[0, 1], line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("sort() must be called on a list, got {}", other.type_name()),
                        ));
                    }
                };
                let sorted = self.sorted_items(&items, &args.positional, line)?;
                // `base` was matched as a list above. This
                // value-receiver path sorts a clone and discards it
                // (the register slot keeps its own `Rc`; only the
                // root path persists a mutation), so there is nothing
                // to store `sorted` into -- and no COW clone of
                // `base` to discard either (#96). `sorted` and
                // `base` drop at the end of this arm, exactly as
                // the overwritten clone did before.
                drop(sorted);
                self.vm_store_dest(fi, dest, Value::None);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pooled_frame(reg_capacity: usize, bound_capacity: usize, try_capacity: usize) -> Frame {
        let mut registers = Vec::with_capacity(reg_capacity);
        registers.resize(reg_capacity, None);
        let mut bound_params = Vec::with_capacity(bound_capacity);
        bound_params.resize(bound_capacity, false);
        let mut try_states = Vec::with_capacity(try_capacity);
        try_states.resize_with(try_capacity, TryState::default);
        Frame {
            proto_id: 0,
            module_id: 0,
            ip: 0,
            last_ip: 0,
            registers,
            loop_states: Vec::new(),
            captures: Captures::Empty,
            bound_params,
            try_states,
            caught_error: None,
            return_reg: None,
            call_line: 0,
            is_external_root: false,
            exit_line: 0,
        }
    }

    /// (register slots, retained bytes) recomputed from the pool
    /// contents, for comparison with the maintained counters.
    fn pool_totals(interp: &Interpreter) -> (usize, usize) {
        interp.vm_frame_pool.iter().fold((0, 0), |(slots, bytes), f| {
            (
                slots + f.registers.capacity(),
                bytes + vm_frame_pool_retained_bytes(f),
            )
        })
    }

    #[test]
    fn frame_pool_retention_is_bounded_by_budgets() {
        println!(
            "size_of: Frame={} Option<Value>={} TryState={}",
            std::mem::size_of::<Frame>(),
            std::mem::size_of::<Option<Value>>(),
            std::mem::size_of::<TryState>()
        );
        let mut interp = Interpreter::new();

        // A frame whose register window alone exceeds the budgets is
        // dropped, never retained (#97).
        interp.vm_recycle_frame(pooled_frame(100_000, 1, 0));
        assert!(interp.vm_frame_pool.is_empty());
        assert_eq!(interp.vm_frame_pool_register_slots, 0);
        assert_eq!(interp.vm_frame_pool_retained_bytes, 0);

        // Many medium frames: retention stops at a budget (still well
        // beyond the old 16-frame cap), and the maintained counters
        // always match the pooled capacities.
        for _ in 0..600 {
            interp.vm_recycle_frame(pooled_frame(100, 4, 2));
        }
        assert!(
            interp.vm_frame_pool.len() > 16,
            "pool len {}",
            interp.vm_frame_pool.len()
        );
        assert!(interp.vm_frame_pool.len() <= VM_FRAME_POOL_MAX_FRAMES);
        assert!(interp.vm_frame_pool_register_slots <= VM_FRAME_POOL_MAX_REGISTER_SLOTS);
        assert!(interp.vm_frame_pool_retained_bytes <= VM_FRAME_POOL_MAX_RETAINED_BYTES);
        assert_eq!(
            pool_totals(&interp),
            (
                interp.vm_frame_pool_register_slots,
                interp.vm_frame_pool_retained_bytes
            )
        );

        // Tiny frames: the frame-count ceiling is the binding bound.
        let mut interp = Interpreter::new();
        for _ in 0..600 {
            interp.vm_recycle_frame(pooled_frame(2, 1, 0));
        }
        assert_eq!(interp.vm_frame_pool.len(), VM_FRAME_POOL_MAX_FRAMES);
        assert_eq!(
            pool_totals(&interp),
            (
                interp.vm_frame_pool_register_slots,
                interp.vm_frame_pool_retained_bytes
            )
        );
    }

    #[test]
    fn frame_pool_pop_restores_budget_accounting() {
        let mut interp = Interpreter::new();
        for _ in 0..3 {
            interp.vm_recycle_frame(pooled_frame(10, 2, 1));
        }
        assert_eq!(interp.vm_frame_pool.len(), 3);

        let frame = interp.vm_alloc_frame(
            0,
            0,
            5,
            1,
            0,
            interp.empty_captures.clone(),
            None,
            0,
            false,
            0,
        );
        assert_eq!(frame.registers.len(), 5);
        assert_eq!(frame.bound_params.len(), 1);
        assert_eq!(interp.vm_frame_pool.len(), 2);
        assert_eq!(
            pool_totals(&interp),
            (
                interp.vm_frame_pool_register_slots,
                interp.vm_frame_pool_retained_bytes
            )
        );
    }

    #[test]
    fn recycled_frame_is_fully_cleared_before_pooling() {
        let mut interp = Interpreter::new();
        let mut frame = pooled_frame(4, 2, 1);
        frame.registers[0] = Some(Value::Bool(true));
        frame.loop_states = vec![
            None,
            Some(LoopState::Range {
                cur: 3,
                step: -1,
                remaining: 2,
            }),
            Some(LoopState::Iter {
                kind: LoopIterKind::List,
                idx: 1,
            }),
        ];
        frame.bound_params[0] = true;
        frame.caught_error = Some(Value::Bool(true));
        frame.captures = Captures::One(Some(Value::Bool(true)));
        interp.vm_recycle_frame(frame);

        let pooled = interp.vm_frame_pool.last().expect("frame pooled");
        assert!(pooled.registers.iter().all(Option::is_none));
        assert!(
            pooled.loop_states.iter().all(Option::is_none),
            "raw loop state must not survive into the pool (#143)"
        );
        assert!(pooled.bound_params.is_empty());
        assert!(pooled.try_states.is_empty());
        assert!(pooled.captures.is_empty());
        assert!(pooled.caught_error.is_none());

        // Allocating the pooled frame re-establishes clean windows of
        // exactly the requested sizes.
        let frame = interp.vm_alloc_frame(
            0,
            0,
            2,
            2,
            1,
            interp.empty_captures.clone(),
            None,
            0,
            false,
            0,
        );
        assert_eq!(frame.registers.len(), 2);
        assert!(frame.registers.iter().all(Option::is_none));
        assert!(frame.loop_states.iter().all(Option::is_none));
        assert_eq!(frame.bound_params, vec![false, false]);
        assert_eq!(frame.try_states.len(), 1);
    }

    /// #157: ready-queue membership is the runtime `queued` flag.
    /// Enqueue (by key or by already-fetched handle) dedups through
    /// the flag with no parallel set, the scheduler pop clears the
    /// flag before the slice runs (so a slice may requeue itself),
    /// and a completed task is never (re)queued. A stale queue entry
    /// for a task completed while queued keeps its flag until the
    /// pop that skips it, exactly as the former set entry behaved.
    #[test]
    fn queued_flag_dedups_ready_queue_and_pop_clears_it_157() {
        let mut interp = Interpreter::new();
        let handles: Vec<Value> = (0..3)
            .map(|_| interp.vm_make_task(TaskKind::YieldNow, false))
            .collect();
        let keys: Vec<usize> = handles
            .iter()
            .map(|h| Interpreter::vm_task_key_of(h))
            .collect();
        assert!(keys.iter().all(|k| *k != 0));

        interp.vm_enqueue_task(keys[0]);
        interp.vm_enqueue_task(keys[0]);
        interp.vm_enqueue_task(keys[1]);
        interp.vm_enqueue_task(0);
        interp.vm_enqueue_task(usize::MAX);
        let rc2 = interp.vm_task_runtime(keys[2]);
        interp.vm_enqueue_runtime(keys[2], &rc2);
        interp.vm_enqueue_runtime(keys[2], &rc2);
        assert_eq!(
            interp.ready_queue.iter().copied().collect::<Vec<_>>(),
            keys,
            "each live task queued exactly once, FIFO"
        );
        for &k in &keys {
            assert!(
                interp.vm_task_runtime(k).borrow().queued,
                "queued flag set for queued task {k}"
            );
        }

        // Completing a queued task leaves its stale entry in place
        // (flag still set, no duplicate pushed); the pop skips it.
        interp.vm_complete_task(keys[1], Ok(Value::None));
        interp.vm_enqueue_task(keys[1]);
        assert_eq!(interp.ready_queue.len(), keys.len());

        // Drive the first task to completion: its pop must have
        // cleared the flag, while the still-queued third task
        // keeps membership and its queue entry.
        let driven = interp.vm_drive_scheduler(keys[0]);
        assert!(matches!(driven, Ok(Value::None)), "yield-now root drives to none: {driven:?}");
        assert!(
            !interp.vm_task_runtime(keys[0]).borrow().queued,
            "scheduler pop clears the queued flag before the slice"
        );
        assert!(interp.vm_task_runtime(keys[2]).borrow().queued);
        assert_eq!(
            interp.ready_queue.iter().copied().collect::<Vec<_>>(),
            vec![keys[1], keys[2]]
        );

        // A completed task that was never queued stays unqueued.
        let mut interp2 = Interpreter::new();
        let handle = interp2.vm_make_task(TaskKind::YieldNow, false);
        let key = Interpreter::vm_task_key_of(&handle);
        interp2.vm_complete_task(key, Ok(Value::None));
        interp2.vm_enqueue_task(key);
        let rc = interp2.vm_task_runtime(key);
        interp2.vm_enqueue_runtime(key, &rc);
        assert!(interp2.ready_queue.is_empty(), "completed tasks are never queued");
        assert!(!rc.borrow().queued);
    }
}
