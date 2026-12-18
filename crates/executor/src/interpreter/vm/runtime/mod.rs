//! VM execution loop, instruction semantics, host bridge, and cycle-collector
//! integration.

use super::bytecode::*;
use super::compiler::{self, ModuleContext, RootOptions};
use super::{channel_task_waker, ChannelWait, Completion, Frame, HostOpStart, InitStep, LoopIterKind, LoopState, ModuleInitProgress, PendingHostOp, Proto, TaskKind, TaskRuntime, TaskState};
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
    validate_map_key, Captures, ChannelShared, EnumTypeVal, EnumVal, RecordTypeVal, RecordVal, Value,
    VmFunctionVal,
};
use levitas_stdlib::{builtin_static, call_method_on_value_id, call_method_on_value_readonly, range_spec};
use levitas_syntax::ast::{BinaryOp, Stmt, UnaryOp};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

mod fast_path;
use fast_path::*;
pub(super) mod frames;
use frames::*;
mod values;
mod places;
use places::*;
pub(super) mod construct;
mod calls;
mod exec;
pub(super) use exec::*;
pub(super) mod channels;
use channels::*;
pub(super) mod waits;
pub(super) mod host_bridge;
pub(super) mod modules;
pub(super) mod scheduler;
use scheduler::*;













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


impl Interpreter {
    // ---- compilation / entry points ---------------------------------------
















    // ---- main loop ---------------------------------------------------------










    // ---- task scheduler (SPEC 6.7, single-isolate FIFO executor) -----------













    // The former `vm_current_unmasked_pending` key-based helper is
    // gone (#157): its only caller (await resumption in
    // `vm_run_slice`) now reads the running task's pending state
    // from the slice's already-fetched runtime handle.










































    // Slow/complex instruction path (#141): the tight dispatch loop
    // handles common pure instructions inline (see try_fast_step),
    // so this giant match is no longer #[inline(always)]-duplicated
    // into every caller loop; it computes the source line once and
    // implements full semantics (errors, safepoints, suspension).

    // ---- shared VM helpers -------------------------------------------------
































    // ---- construction / methods -------------------------------------------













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
