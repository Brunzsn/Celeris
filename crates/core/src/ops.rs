use levitas_syntax::ast::{BinaryOp, UnaryOp};
use crate::error::{err_kind, IResult};
use crate::value::{map_get, numbers_cmp, validate_map_key, Number, Value};
use std::cmp::Ordering;


pub fn arity(what: &str, args: &[Value], allowed: &[usize], line: usize) -> IResult<()> {
    if allowed.contains(&args.len()) { return Ok(()); }
    let expected = allowed.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" or ");
    Err(err_kind(line, "arity", format!("{} expects {} argument(s), got {}", what, expected, args.len())))
}

/// Python-style slicing for lists and strings: [start:stop:step], all parts optional.
pub fn index_slice(base: &Value, start: Option<&Value>, stop: Option<&Value>, step: Option<&Value>, line: usize) -> IResult<Value> {
    let step: i64 = match step { Some(v) => to_i64(v, line, "slice step")?, None => 1 };
    if step == 0 { return Err(err_kind(line, "value", "slice step cannot be zero")); }

    // Collect the elements (or characters) to be sliced.
    enum Elems<'a> { List(&'a Vec<Value>), Chars(Vec<char>), Bytes(&'a Vec<u8>) }
    let elems = match base {
        Value::List(items) => Elems::List(items),
        Value::Str(s) => Elems::Chars(s.chars().collect()),
        Value::Bytes(data) => Elems::Bytes(data),
        other => return Err(err_kind(line, "type", format!("cannot slice {} (type {})", other.repr(), other.type_name()))),
    };
    let len = match &elems { Elems::List(items) => items.len(), Elems::Chars(chars) => chars.len(), Elems::Bytes(data) => data.len() } as i64;

    let bound = |value: Option<&Value>, default: i64, line: usize| -> IResult<i64> {
        match value {
            None => Ok(default),
            Some(v) => {
                let i = to_i64(v, line, "slice index")?;
                Ok(if i < 0 { i + len } else { i })
            }
        }
    };
    let (lo, hi) = if step > 0 {
        (bound(start, 0, line)?.clamp(0, len), bound(stop, len, line)?.clamp(0, len))
    } else {
        // Negative step walks backwards; an omitted stop means "before index 0" (-1).
        let lo = bound(start, len - 1, line)?.clamp(-1, len - 1);
        let hi = match stop {
            None => -1,
            Some(_) => bound(stop, 0, line)?.clamp(-1, len - 1),
        };
        (lo, hi)
    };

    let pick = |i: usize, elems: &Elems| -> Value {
        match elems {
            Elems::List(items) => items[i].clone(),
            Elems::Chars(chars) => Value::str(chars[i].to_string()),
            Elems::Bytes(data) => Value::int(i64::from(data[i])),
        }
    };
    if let Elems::Bytes(data) = &elems {
        let mut out: Vec<u8> = Vec::new();
        if step > 0 {
            let mut i = lo;
            while i < hi {
                out.push(data[i as usize]);
                match i.checked_add(step) {
                    Some(next) => i = next,
                    None => break,
                }
            }
        } else {
            let mut i = lo;
            while i > hi {
                out.push(data[i as usize]);
                match i.checked_add(step) {
                    Some(next) => i = next,
                    None => break,
                }
            }
        }
        return Ok(Value::bytes(out));
    }
    if matches!(base, Value::List(_)) {
        let mut out = Vec::new();
        let mut i = lo;
        loop {
            let cont = if step > 0 { i < hi } else { i > hi };
            if !cont { break; }
            out.push(pick(i as usize, &elems));
            match i.checked_add(step) { Some(next) => i = next, None => break }
        }
        Ok(Value::list(out))
    } else {
        let mut out = String::new();
        let mut i = lo;
        loop {
            let cont = if step > 0 { i < hi } else { i > hi };
            if !cont { break; }
            if let Elems::Chars(chars) = &elems { out.push(chars[i as usize]); }
            match i.checked_add(step) { Some(next) => i = next, None => break }
        }
        Ok(Value::str(out))
    }
}

pub fn index_value(base: &Value, key: &Value, line: usize) -> IResult<Value> {
    match base {
        Value::List(items) => {
            let pos = resolve_index(key, items.len(), line)?;
            Ok(items[pos].clone())
        }
        Value::Str(s) => {
            let chars: Vec<char> = s.chars().collect();
            let pos = resolve_index(key, chars.len(), line)?;
            Ok(Value::str(chars[pos].to_string()))
        }
        Value::Bytes(data) => {
            let pos = resolve_index(key, data.len(), line)?;
            Ok(Value::int(i64::from(data[pos])))
        }
        Value::Map(pairs) => {
            validate_map_key(key, line)?;
            match map_get(pairs, key) {
                Some(v) => Ok(v.clone()),
                None => Err(err_kind(line, "key", format!("key not found: {}", key.repr()))),
            }
        }
        other => Err(err_kind(line, "type", format!("cannot index {} (type {})", other.repr(), other.type_name()))),
    }
}

pub fn resolve_index(key: &Value, len: usize, line: usize) -> IResult<usize> {
    let i = to_i64(key, line, "index")?;
    let idx = if i < 0 { i + len as i64 } else { i };
    if idx < 0 || idx as usize >= len {
        return Err(err_kind(line, "index", format!("index out of bounds: {} (length {})", i, len)));
    }
    Ok(idx as usize)
}

pub fn to_i64(value: &Value, line: usize, what: &str) -> IResult<i64> {
    match value {
        Value::Number(n) => n.to_i64().ok_or_else(|| err_kind(line, "value", format!("{} must be an integer", what))),
        other => Err(err_kind(line, "type", format!("{} must be a number, got {}", what, other.type_name()))),
    }
}

/// Byte rule (SPEC 4.12): a number satisfying the integer rule (label `byte`)
/// and lying in 0..=255. Never truncates or wraps.
pub fn to_byte(value: &Value, line: usize) -> IResult<u8> {
    let n = to_i64(value, line, "byte")?;
    if !(0..=255).contains(&n) {
        return Err(err_kind(line, "value", "byte value must be in 0..255"));
    }
    Ok(n as u8)
}

/// 0-based index of the first occurrence of `needle` in `haystack`.
pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() { return Some(0); }
    if needle.len() > haystack.len() { return None; }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Shared `in`/`contains`/`find` operand handling for bytes targets:
/// a number must satisfy the byte rule, bytes is a subsequence search, and
/// any other type yields `wrong_type_msg`.
pub fn bytes_find_arg(haystack: &[u8], arg: &Value, line: usize, wrong_type_msg: String) -> IResult<Option<usize>> {
    match arg {
        Value::Bytes(needle) => Ok(find_bytes(haystack, needle)),
        Value::Number(_) => {
            let byte = to_byte(arg, line)?;
            Ok(haystack.iter().position(|&b| b == byte))
        }
        _ => Err(err_kind(line, "type", wrong_type_msg)),
    }
}

pub fn expect_number(value: &Value, line: usize, what: &str) -> IResult<Number> {
    match value { Value::Number(n) => Ok(*n), other => Err(err_kind(line, "type", format!("{} must be a number, got {}", what, other.type_name()))) }
}

pub fn compare_values(a: &Value, b: &Value, line: usize) -> IResult<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => numbers_cmp(*x, *y).ok_or_else(|| err_kind(line, "value", "cannot compare NaN")),
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        (Value::Bytes(x), Value::Bytes(y)) => Ok(x.cmp(y)),
        _ => Err(err_kind(line, "type", format!("cannot compare {} and {}", a.type_name(), b.type_name()))),
    }
}

fn integer_overflow(line: usize) -> crate::error::RuntimeError {
    err_kind(line, "value", "integer overflow")
}

pub fn apply_unary(op: UnaryOp, v: &Value, line: usize) -> IResult<Value> {
    match op {
        UnaryOp::Neg => match expect_number(v, line, "operand of '-'")? {
            Number::Int(i) => i.checked_neg().map(Value::int).ok_or_else(|| integer_overflow(line)),
            Number::Float(f) => Ok(Value::float(-f)),
        },
        UnaryOp::BitNot => Ok(Value::int(!to_i64(v, line, "bitwise operand")?)),
        UnaryOp::Not => Ok(Value::Bool(!v.truthy())),
        // 'await' is a VM suspension (SPEC 6.7), never a plain unary
        // operation: the compiler emits OP_AWAIT, handled by the task
        // scheduler. Reaching this arm is an internal error.
        UnaryOp::Await => Err(err_kind(line, "value", "internal error: 'await' outside the async VM")), 
    }
}

pub fn repeat(value: &Value, count: i64, line: usize) -> IResult<Value> {
    if count <= 0 {
        return Ok(match value { Value::Str(_) => Value::str(""), Value::Bytes(_) => Value::bytes(vec![]), _ => Value::list(vec![]) });
    }
    if count > 1_000_000 { return Err(err_kind(line, "value", "repeat count is too large")); }
    Ok(match value {
        Value::Str(s) => Value::str(s.repeat(count as usize)),
        Value::Bytes(data) => {
            let data = (**data).clone();
            let mut out = Vec::with_capacity(data.len() * count as usize);
            for _ in 0..count { out.extend(data.iter().copied()); }
            Value::bytes(out)
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len() * count as usize);
            for _ in 0..count { out.extend(items.iter().cloned()); }
            Value::list(out)
        }
        other => return Err(err_kind(line, "type", format!("cannot repeat {} (type {})", other.repr(), other.type_name()))),
    })
}

pub fn apply_binary(op: BinaryOp, l: &Value, r: &Value, line: usize) -> IResult<Value> {
    match op {
        BinaryOp::Eq => Ok(Value::Bool(l == r)),
        BinaryOp::In => match r {
            Value::List(items) => Ok(Value::Bool(items.iter().any(|v| v == l))),
            Value::Map(pairs) => {
                validate_map_key(l, line)?;
                Ok(Value::Bool(map_get(pairs, l).is_some()))
            }
            Value::Str(haystack) => match l {
                Value::Str(needle) => Ok(Value::Bool(haystack.contains(needle.as_str()))),
                other => Err(err_kind(line, "type", format!("left side of 'in' for a string must be a string, got {}", other.type_name()))),
            },
            Value::Bytes(haystack) => {
                let found = bytes_find_arg(haystack, l, line, format!("left side of 'in' for bytes must be a byte integer or bytes, got {}", l.type_name()))?;
                Ok(Value::Bool(found.is_some()))
            }
            other => Err(err_kind(line, "type", format!("right side of 'in' must be a list, map, string or bytes, got {}", other.type_name()))),
        },
        BinaryOp::NotEq => Ok(Value::Bool(l != r)),
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            let ord = compare_values(l, r, line)?;
            Ok(Value::Bool(match op {
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::LtEq => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            }))
        }
        BinaryOp::Add => match (l, r) {
            (Value::Number(a), Value::Number(b)) => add_numbers(*a, *b, line),
            (Value::Str(a), Value::Str(b)) => Ok(Value::str(format!("{}{}", a, b))),
            (Value::List(a), Value::List(b)) => {
                let mut out: Vec<Value> = (**a).clone();
                out.extend(b.iter().cloned());
                Ok(Value::list(out))
            }
            (Value::Bytes(a), Value::Bytes(b)) => {
                let mut out: Vec<u8> = (**a).clone();
                out.extend(b.iter().copied());
                Ok(Value::bytes(out))
            }
            _ => Err(err_kind(line, "type", format!("cannot add {} and {}", l.type_name(), r.type_name()))),
        },
        BinaryOp::Mul => {
            if let (Value::Number(a), Value::Number(b)) = (l, r) {
                return mul_numbers(*a, *b, line);
            }
            match (l, r) {
                (Value::Str(_), Value::Number(_)) | (Value::List(_), Value::Number(_)) | (Value::Bytes(_), Value::Number(_)) => repeat(l, to_i64(r, line, "repeat count")?, line),
                (Value::Number(_), Value::Str(_)) | (Value::Number(_), Value::List(_)) | (Value::Number(_), Value::Bytes(_)) => repeat(r, to_i64(l, line, "repeat count")?, line),
                _ => Err(err_kind(line, "type", format!("cannot multiply {} and {}", l.type_name(), r.type_name()))),
            }
        }
        BinaryOp::Sub | BinaryOp::Div | BinaryOp::Rem | BinaryOp::Pow => {
            let x = expect_number(l, line, "left operand")?;
            let y = expect_number(r, line, "right operand")?;
            numeric_binary(op, x, y, line)
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
            let x = to_i64(l, line, "bitwise operand")?;
            let y = to_i64(r, line, "bitwise operand")?;
            Ok(Value::int(match op {
                BinaryOp::BitAnd => x & y,
                BinaryOp::BitOr => x | y,
                _ => x ^ y,
            }))
        }
        BinaryOp::Shl | BinaryOp::Shr => {
            let x = to_i64(l, line, "bitwise operand")?;
            let n = to_i64(r, line, "bitwise operand")?;
            if !(0..64).contains(&n) { return Err(err_kind(line, "value", "shift count out of range")); }
            let n = n as u32;
            Ok(Value::int(if op == BinaryOp::Shl { x.wrapping_shl(n) } else { x.wrapping_shr(n) }))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuiting in eval"),
    }
}

fn add_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x.checked_add(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
        _ => Ok(Value::float(a.as_f64() + b.as_f64())),
    }
}

fn mul_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x.checked_mul(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
        _ => Ok(Value::float(a.as_f64() * b.as_f64())),
    }
}

fn pow_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    if let (Number::Int(base), Number::Int(exp)) = (a, b) {
        if exp >= 0 {
            if exp <= u32::MAX as i64 {
                return base.checked_pow(exp as u32).map(Value::int).ok_or_else(|| integer_overflow(line));
            }
            // Exponent does not fit u32: only bases -1, 0, 1 avoid overflow.
            return match base {
                0 => Ok(Value::int(0)),
                1 => Ok(Value::int(1)),
                -1 => Ok(Value::int(if exp % 2 == 0 { 1 } else { -1 })),
                _ => Err(integer_overflow(line)),
            };
        }
    }
    Ok(Value::float(a.as_f64().powf(b.as_f64())))
}

fn numeric_binary(op: BinaryOp, a: Number, b: Number, line: usize) -> IResult<Value> {
    match op {
        BinaryOp::Sub => match (a, b) {
            (Number::Int(x), Number::Int(y)) => x.checked_sub(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
            _ => Ok(Value::float(a.as_f64() - b.as_f64())),
        },
        BinaryOp::Div => {
            if b.as_f64() == 0.0 { return Err(err_kind(line, "zero_division", "division by zero")); }
            Ok(Value::float(a.as_f64() / b.as_f64()))
        }
        BinaryOp::Rem => match (a, b) {
            (Number::Int(x), Number::Int(y)) => {
                if y == 0 { return Err(err_kind(line, "zero_division", "division by zero (in '%')")); }
                if x == i64::MIN && y == -1 { Ok(Value::int(0)) } else { Ok(Value::int(x % y)) }
            }
            _ => {
                if b.as_f64() == 0.0 { return Err(err_kind(line, "zero_division", "division by zero (in '%')")); }
                Ok(Value::float(a.as_f64() % b.as_f64()))
            }
        },
        BinaryOp::Pow => pow_numbers(a, b, line),
        _ => unreachable!("numeric_binary called only for Sub/Div/Rem/Pow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use levitas_syntax::ast::{BinaryOp, UnaryOp};

    fn err<T: std::fmt::Debug>(result: IResult<T>) -> (String, String) {
        let e = result.expect_err("expected error");
        (e.kind, e.msg)
    }

    #[test]
    fn task_and_channel_operation_errors() {
        let t = Value::task(1);
        let ch = Value::channel(1);
        assert_eq!(apply_binary(BinaryOp::Eq, &t, &t.clone(), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::Eq, &t, &Value::task(1), 1).unwrap(), Value::Bool(false));
        assert_eq!(apply_binary(BinaryOp::NotEq, &ch, &t, 1).unwrap(), Value::Bool(true));
        assert_eq!(err(compare_values(&t, &t, 1)), ("type".into(), "cannot compare task and task".into()));
        assert_eq!(err(apply_binary(BinaryOp::Add, &t, &Value::int(1), 1)), ("type".into(), "cannot add task and number".into()));
        assert_eq!(err(apply_binary(BinaryOp::Add, &Value::int(1), &ch, 1)), ("type".into(), "cannot add number and channel".into()));
        assert_eq!(err(apply_binary(BinaryOp::Mul, &t, &Value::int(2), 1)), ("type".into(), "cannot multiply task and number".into()));
        assert_eq!(err(apply_binary(BinaryOp::Sub, &t, &Value::int(1), 1)), ("type".into(), "left operand must be a number, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::BitAnd, &ch, &Value::int(1), 1)), ("type".into(), "bitwise operand must be a number, got channel".into()));
        assert_eq!(err(apply_binary(BinaryOp::Shl, &Value::int(1), &t, 1)), ("type".into(), "bitwise operand must be a number, got task".into()));
        assert_eq!(err(apply_unary(UnaryOp::Neg, &t, 1)), ("type".into(), "operand of '-' must be a number, got task".into()));
        assert_eq!(err(apply_unary(UnaryOp::BitNot, &ch, 1)), ("type".into(), "bitwise operand must be a number, got channel".into()));
        assert_eq!(apply_unary(UnaryOp::Not, &t, 1).unwrap(), Value::Bool(false));
        assert_eq!(apply_unary(UnaryOp::Not, &ch, 1).unwrap(), Value::Bool(false));
        assert_eq!(err(index_value(&t, &Value::int(0), 1)), ("type".into(), "cannot index <task> (type task)".into()));
        assert_eq!(err(index_value(&ch, &Value::str("x"), 1)), ("type".into(), "cannot index <channel> (type channel)".into()));
        assert_eq!(err(index_slice(&t, None, None, None, 1)), ("type".into(), "cannot slice <task> (type task)".into()));
        assert_eq!(err(index_slice(&ch, None, None, None, 1)), ("type".into(), "cannot slice <channel> (type channel)".into()));
        assert_eq!(apply_binary(BinaryOp::In, &t, &Value::list(vec![t.clone()]), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::In, &t, &Value::list(vec![Value::task(1)]), 1).unwrap(), Value::Bool(false));
        let m = Value::map(vec![(t.clone(), Value::int(9))]).unwrap();
        assert_eq!(apply_binary(BinaryOp::In, &t, &m, 1).unwrap(), Value::Bool(true));
        assert_eq!(err(apply_binary(BinaryOp::In, &Value::int(1), &t, 1)), ("type".into(), "right side of 'in' must be a list, map, string or bytes, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::In, &t, &Value::str("x"), 1)), ("type".into(), "left side of 'in' for a string must be a string, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::In, &ch, &Value::bytes(vec![1]), 1)), ("type".into(), "left side of 'in' for bytes must be a byte integer or bytes, got channel".into()));
    }
}

