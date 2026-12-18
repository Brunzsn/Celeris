//! Fused fast-path execution engine for the register VM: direct
//! numeric/comparison/index/argument operations and `try_fast_step`, which
//! attempts one fused superinstruction before falling back to `vm_step`.
//!
//! This is a distinct execution strategy over bytecode + core values; it
//! owns no interpreter state and must preserve the slow path's exact error
//! behavior by falling back on any unsupported/erroring case.

use crate::interpreter::vm::*;
use crate::interpreter::vm::bytecode::*;
use levitas_core::value::{Captures, Number, Value};
use levitas_syntax::ast::BinaryOp;
use std::rc::Rc;

use super::{sign_extend16, sign_extend24};

/// Direct numeric fast path for the grouped arithmetic/comparison
/// opcodes, keyed on the opcode byte itself (register and *_CONST
/// forms share the normalized operation). Mirrors the success cases
/// of apply_binary in crates/core/src/ops.rs exactly; returns None
/// for everything else so the caller delegates with the original line.
#[inline(always)]
pub(in crate::interpreter) fn fast_binary_value(op: u8, l: &Value, r: &Value) -> Option<Value> {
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
pub(in crate::interpreter) fn binary_opcode_of(op: BinaryOp) -> Option<u8> {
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
pub(in crate::interpreter) fn fast_unary_value(op: u8, v: &Value) -> Option<Value> {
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
pub(in crate::interpreter) fn fast_clear_temps(regs: &mut [Option<Value>], base: usize, end: usize) {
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
pub(in crate::interpreter) fn fast_index_const_value(base: &Value, i: i64) -> Option<Value> {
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

/// Borrowed fast resolver for direct (non-computed) metadata sources.
/// This is the hot path for ordinary register/constant/capture/global
/// operands; computed sources (`Index`/`Length`) fall through to the
/// cold helper below.
#[inline(always)]
pub(in crate::interpreter) fn fast_source_ref<'a>(
    regs: &'a [Option<Value>],
    captures: &'a Captures,
    global_slots: &'a [Option<Value>],
    proto: &'a Proto,
    src: &ValueSource,
) -> Option<&'a Value> {
    match src {
        ValueSource::Reg(r) => regs.get(*r as usize).and_then(|s| s.as_ref()),
        ValueSource::Const(k) => proto.constants.get(*k as usize),
        ValueSource::Capture { idx, .. } => {
            captures.get(*idx as usize).and_then(|s| s.as_ref())
        }
        ValueSource::Global { slot, .. } => {
            global_slots.get(*slot as usize).and_then(|s| s.as_ref())
        }
        _ => None,
    }
}

/// Borrowed-or-owned result of resolving a metadata value source on the
/// cold computed-source path.
pub(in crate::interpreter) enum FastValue<'a> {
    Borrowed(&'a Value),
    Owned(Value),
}

impl FastValue<'_> {
    #[inline(always)]
    fn as_value(&self) -> &Value {
        match self {
            FastValue::Borrowed(v) => v,
            FastValue::Owned(v) => v,
        }
    }
}

/// Borrowed resolver for a simple ArgSource. Returns None for unset
/// registers/captures so callers delegate to the slow path for exact
/// diagnostics.
#[inline(always)]
pub(in crate::interpreter) fn fast_arg_ref<'a>(
    regs: &'a [Option<Value>],
    captures: &'a Captures,
    proto: &'a Proto,
    src: &ArgSource,
) -> Option<&'a Value> {
    match src {
        ArgSource::Reg(r) => regs.get(*r as usize).and_then(|s| s.as_ref()),
        ArgSource::Const(k) => proto.constants.get(*k as usize),
        ArgSource::Local { slot, .. } => {
            regs.get(*slot as usize).and_then(|s| s.as_ref())
        }
        ArgSource::Capture { idx, .. } => {
            captures.get(*idx as usize).and_then(|s| s.as_ref())
        }
    }
}

/// Resolve a metadata value source, preferring direct borrowed reads.
/// Returns None for unsupported/unset sources so callers delegate to the
/// slow path for exact diagnostics and evaluation order.
#[inline]
pub(in crate::interpreter) fn fast_resolve_value<'a>(
    regs: &'a [Option<Value>],
    captures: &'a Captures,
    global_slots: &'a [Option<Value>],
    proto: &'a Proto,
    src: &ValueSource,
) -> Option<FastValue<'a>> {
    if let Some(v) = fast_source_ref(regs, captures, global_slots, proto, src) {
        return Some(FastValue::Borrowed(v));
    }
    match src {
        ValueSource::Index(idx) => {
            let path = proto.index_paths.get(*idx as usize)?;
            fast_index_path(regs, captures, global_slots, proto, path).map(FastValue::Owned)
        }
        ValueSource::Length { arg, .. } => {
            let value = fast_arg_ref(regs, captures, proto, arg)?;
            let n = match value {
                Value::List(items) => items.len(),
                Value::Str(s) => s.char_len(),
                Value::Bytes(data) => data.len(),
                Value::Map(pairs) => pairs.len(),
                _ => return None,
            };
            Some(FastValue::Owned(Value::int(n as i64)))
        }
        _ => None,
    }
}

/// Direct integer/float comparison fast path used by fused chains.
#[inline(always)]
pub(in crate::interpreter) fn fast_compare_truthy(op: BinaryOp, l: &Value, r: &Value) -> Option<bool> {
    if let (Value::Number(Number::Int(a)), Value::Number(Number::Int(b))) = (l, r) {
        return Some(match op {
            BinaryOp::Eq => *a == *b,
            BinaryOp::NotEq => *a != *b,
            BinaryOp::Lt => *a < *b,
            BinaryOp::LtEq => *a <= *b,
            BinaryOp::Gt => *a > *b,
            BinaryOp::GtEq => *a >= *b,
            _ => return None,
        });
    }
    let opc = binary_opcode_of(op)?;
    fast_binary_value(opc, l, r).map(|v| v.truthy())
}

/// One intermediate indexing step requiring a borrowed container so
/// nested rows are never cloned (copy-on-write list Rc bump avoided).
#[inline(always)]
pub(in crate::interpreter) fn fast_index_step_int_ref<'a>(base: &'a Value, i: i64) -> Option<&'a Value> {
    let Value::List(items) = base else {
        return None;
    };
    let len = items.len() as i64;
    let idx = if i < 0 { i + len } else { i };
    if idx < 0 || idx as usize >= items.len() {
        return None;
    }
    items.get(idx as usize)
}

/// Borrowed-only index path walk for direct sources, specialized for the
/// common one/two-step cases and generalized to arbitrary depth without
/// intermediate row clones.
#[inline(always)]
pub(in crate::interpreter) fn fast_index_path_borrowed(
    base: &Value,
    steps: &[IndexStep],
    regs: &[Option<Value>],
    captures: &Captures,
    global_slots: &[Option<Value>],
    proto: &Proto,
) -> Option<Value> {
    let len = steps.len();
    if len == 0 {
        return None;
    }
    if len == 1 {
        let key = fast_source_ref(regs, captures, global_slots, proto, &steps[0].key)?;
        let Value::Number(Number::Int(i)) = key else {
            return None;
        };
        return fast_index_const_value(base, *i);
    }
    if len == 2 {
        let k1 = fast_source_ref(regs, captures, global_slots, proto, &steps[0].key)?;
        let Value::Number(Number::Int(i1)) = k1 else {
            return None;
        };
        let row = fast_index_step_int_ref(base, *i1)?;
        let k2 = fast_source_ref(regs, captures, global_slots, proto, &steps[1].key)?;
        let Value::Number(Number::Int(i2)) = k2 else {
            return None;
        };
        return fast_index_const_value(row, *i2);
    }
    let (last, rest) = steps.split_last()?;
    let mut current = base;
    for step in rest {
        let key = fast_source_ref(regs, captures, global_slots, proto, &step.key)?;
        let Value::Number(Number::Int(i)) = key else {
            return None;
        };
        current = fast_index_step_int_ref(current, *i)?;
    }
    let key = fast_source_ref(regs, captures, global_slots, proto, &last.key)?;
    let Value::Number(Number::Int(i)) = key else {
        return None;
    };
    fast_index_const_value(current, *i)
}

/// Cold fallback for index paths whose base/key is itself computed.
#[inline(never)]
pub(in crate::interpreter) fn fast_index_path_computed(
    regs: &[Option<Value>],
    captures: &Captures,
    global_slots: &[Option<Value>],
    proto: &Proto,
    path: &IndexPathMeta,
) -> Option<Value> {
    let (last, rest) = path.steps.split_last()?;
    let base_val = fast_resolve_value(regs, captures, global_slots, proto, &path.base)?;
    let mut current: &Value = base_val.as_value();
    for step in rest {
        let key = fast_resolve_value(regs, captures, global_slots, proto, &step.key)?;
        let Value::Number(Number::Int(i)) = key.as_value() else {
            return None;
        };
        current = fast_index_step_int_ref(current, *i)?;
    }
    let key = fast_resolve_value(regs, captures, global_slots, proto, &last.key)?;
    let Value::Number(Number::Int(i)) = key.as_value() else {
        return None;
    };
    fast_index_const_value(current, *i)
}

/// Fast generalized chained index read `base[k0][k1]...`: direct
/// sources use the tight borrowed walk; computed sources fall back to
/// the cold recursive resolver.
#[inline]
pub(in crate::interpreter) fn fast_index_path(
    regs: &[Option<Value>],
    captures: &Captures,
    global_slots: &[Option<Value>],
    proto: &Proto,
    path: &IndexPathMeta,
) -> Option<Value> {
    if let Some(base) = fast_source_ref(regs, captures, global_slots, proto, &path.base) {
        if let Some(out) =
            fast_index_path_borrowed(base, &path.steps, regs, captures, global_slots, proto)
        {
            return Some(out);
        }
    }
    fast_index_path_computed(regs, captures, global_slots, proto, path)
}

/// Evaluate a fused short-circuit comparison chain without mutating state.
/// Returns None if any term needs a slow-path fallback.
#[inline]
pub(in crate::interpreter) fn fast_cmp_chain_eval(
    regs: &[Option<Value>],
    captures: &Captures,
    global_slots: &[Option<Value>],
    proto: &Proto,
    meta: &CmpChainMeta,
) -> Option<bool> {
    let mut out = meta.all;
    for term in &meta.terms {
        let truthy = if let (Some(l), Some(r)) = (
            fast_source_ref(regs, captures, global_slots, proto, &term.lhs),
            fast_source_ref(regs, captures, global_slots, proto, &term.rhs),
        ) {
            fast_compare_truthy(term.op, l, r)?
        } else {
            let l = fast_resolve_value(regs, captures, global_slots, proto, &term.lhs)?;
            let r = fast_resolve_value(regs, captures, global_slots, proto, &term.rhs)?;
            fast_compare_truthy(term.op, l.as_value(), r.as_value())?
        };
        if meta.all {
            if !truthy {
                out = false;
                break;
            }
        } else if truthy {
            out = true;
            break;
        }
    }
    Some(out)
}

/// Resolve a binary-source operand pair in the metadata's evaluation
/// order, using borrowed direct operands on the common path.
#[inline]
pub(in crate::interpreter) fn fast_binary_src_eval(
    regs: &[Option<Value>],
    captures: &Captures,
    global_slots: &[Option<Value>],
    proto: &Proto,
    meta: &BinarySrcMeta,
) -> Option<Value> {
    let opc = binary_opcode_of(meta.op)?;
    if !meta.rhs_first {
        if let (Some(l), Some(r)) = (
            fast_source_ref(regs, captures, global_slots, proto, &meta.lhs),
            fast_source_ref(regs, captures, global_slots, proto, &meta.rhs),
        ) {
            return fast_binary_value(opc, l, r);
        }
        let lhs = fast_resolve_value(regs, captures, global_slots, proto, &meta.lhs)?;
        let rhs = fast_resolve_value(regs, captures, global_slots, proto, &meta.rhs)?;
        fast_binary_value(opc, lhs.as_value(), rhs.as_value())
    } else {
        if let (Some(l), Some(r)) = (
            fast_source_ref(regs, captures, global_slots, proto, &meta.lhs),
            fast_source_ref(regs, captures, global_slots, proto, &meta.rhs),
        ) {
            return fast_binary_value(opc, l, r);
        }
        let rhs = fast_resolve_value(regs, captures, global_slots, proto, &meta.rhs)?;
        let lhs = fast_resolve_value(regs, captures, global_slots, proto, &meta.lhs)?;
        fast_binary_value(opc, lhs.as_value(), rhs.as_value())
    }
}

/// Resolve a simple ArgSource (owned) without error construction.
/// Returns None for unset registers/captures so callers delegate to the
/// slow path for exact diagnostics.
#[inline(always)]
pub(in crate::interpreter) fn fast_arg_source(
    regs: &[Option<Value>],
    captures: &Captures,
    proto: &Proto,
    src: &ArgSource,
) -> Option<Value> {
    fast_arg_ref(regs, captures, proto, src).cloned()
}

#[inline]
pub(in crate::interpreter) fn try_fast_step(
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
            // Borrowed-operand fast path: direct sources stay borrowed,
            // computed index/length sources resolve without mutating.
            let Some(meta) = proto.binary_srcs.get(b) else { return false };
            let Some(out) = fast_binary_src_eval(&*regs, captures, &*global_slots, proto, meta) else {
                return false;
            };
            let Some(dst) = regs.get_mut(a) else { return false };
            *dst = Some(out);
            *ip = next;
            true
        }
        OP_JUMP_IF_CMP => {
            let Some(meta) = proto.cmp_branches.get(a) else { return false };
            let out = if let (Some(l), Some(r)) = (
                fast_source_ref(&*regs, captures, &*global_slots, proto, &meta.lhs),
                fast_source_ref(&*regs, captures, &*global_slots, proto, &meta.rhs),
            ) {
                let Some(opc) = binary_opcode_of(meta.op) else { return false };
                match fast_binary_value(opc, l, r) {
                    Some(out) => out,
                    None => return false,
                }
            } else {
                let Some(l) = fast_resolve_value(&*regs, captures, &*global_slots, proto, &meta.lhs) else {
                    return false;
                };
                let Some(r) = fast_resolve_value(&*regs, captures, &*global_slots, proto, &meta.rhs) else {
                    return false;
                };
                let Some(opc) = binary_opcode_of(meta.op) else { return false };
                match fast_binary_value(opc, l.as_value(), r.as_value()) {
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
        OP_JUMP_IF_CMP_CHAIN => {
            let Some(meta) = proto.cmp_chains.get(a) else { return false };
            let Some(out) = fast_cmp_chain_eval(&*regs, captures, &*global_slots, proto, meta) else {
                return false;
            };
            if out == meta.jump_if_true {
                *ip = meta.target_ip as usize;
            } else {
                *ip = next;
            }
            true
        }
        OP_BINARY_PAIR_BRANCH => {
            let Some(meta) = proto.pair_branches.get(a) else { return false };
            let Some(first) = proto.binary_srcs.get(meta.first_src as usize) else { return false };
            let Some(second) = proto.binary_srcs.get(meta.second_src as usize) else { return false };
            let Some(chain) = proto.cmp_chains.get(meta.chain as usize) else { return false };
            let d1 = meta.first_dest as usize;
            let d2 = meta.second_dest as usize;
            if d1 >= regs.len() || d2 >= regs.len() || d1 == d2 {
                return false;
            }
            let Some(v1) = fast_binary_src_eval(&*regs, captures, &*global_slots, proto, first) else {
                return false;
            };
            let old1 = std::mem::replace(&mut regs[d1], Some(v1));
            let v2 = match fast_binary_src_eval(&*regs, captures, &*global_slots, proto, second) {
                Some(v) => v,
                None => {
                    regs[d1] = old1;
                    return false;
                }
            };
            let old2 = std::mem::replace(&mut regs[d2], Some(v2));
            let Some(out) = fast_cmp_chain_eval(&*regs, captures, &*global_slots, proto, chain) else {
                regs[d1] = old1;
                regs[d2] = old2;
                return false;
            };
            if out == chain.jump_if_true {
                *ip = chain.target_ip as usize;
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
        OP_GET_INDEX_PATH => {
            let Some(meta) = proto.index_paths.get(b) else { return false };
            let Some(out) = fast_index_path(&*regs, captures, &*global_slots, proto, meta) else {
                return false;
            };
            let Some(slot) = regs.get_mut(a) else { return false };
            *slot = Some(out);
            *ip = next;
            true
        }
        OP_JUMP_IF_VALUE => {
            let Some(meta) = proto.value_branches.get(a) else { return false };
            let Some(value) = fast_resolve_value(&*regs, captures, &*global_slots, proto, &meta.value) else {
                return false;
            };
            if value.as_value().truthy() == meta.jump_if_true {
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
