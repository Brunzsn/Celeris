use crate::ast::{BinaryOp, UnaryOp};
use crate::error::{err_kind, IResult};
use crate::value::{map_get, validate_map_key, Value};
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
            Elems::Bytes(data) => Value::Number(f64::from(data[i])),
        }
    };
    if let Elems::Bytes(data) = &elems {
        let mut out: Vec<u8> = Vec::new();
        if step > 0 {
            let mut i = lo;
            while i < hi { out.push(data[i as usize]); i += step; }
        } else {
            let mut i = lo;
            while i > hi { out.push(data[i as usize]); i += step; }
        }
        return Ok(Value::bytes(out));
    }
    if matches!(base, Value::List(_)) {
        let mut out = Vec::new();
        if step > 0 {
            let mut i = lo;
            while i < hi { out.push(pick(i as usize, &elems)); i += step; }
        } else {
            let mut i = lo;
            while i > hi { out.push(pick(i as usize, &elems)); i += step; }
        }
        Ok(Value::list(out))
    } else {
        let mut out = String::new();
        if step > 0 {
            let mut i = lo;
            while i < hi {
                if let Elems::Chars(chars) = &elems { out.push(chars[i as usize]); }
                i += step;
            }
        } else {
            let mut i = lo;
            while i > hi {
                if let Elems::Chars(chars) = &elems { out.push(chars[i as usize]); }
                i += step;
            }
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
            Ok(Value::Number(f64::from(data[pos])))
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
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 => Ok(*n as i64),
        Value::Number(_) => Err(err_kind(line, "value", format!("{} must be an integer", what))),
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

pub fn expect_number(value: &Value, line: usize, what: &str) -> IResult<f64> {
    match value { Value::Number(n) => Ok(*n), other => Err(err_kind(line, "type", format!("{} must be a number, got {}", what, other.type_name()))) }
}

pub fn compare_values(a: &Value, b: &Value, line: usize) -> IResult<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.partial_cmp(y).ok_or_else(|| err_kind(line, "value", "cannot compare NaN")),
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        (Value::Bytes(x), Value::Bytes(y)) => Ok(x.cmp(y)),
        _ => Err(err_kind(line, "type", format!("cannot compare {} and {}", a.type_name(), b.type_name()))),
    }
}

pub fn apply_unary(op: UnaryOp, v: &Value, line: usize) -> IResult<Value> {
    match op {
        UnaryOp::Neg => Ok(Value::Number(-expect_number(v, line, "operand of '-'")?)),
        UnaryOp::Not => Ok(Value::Bool(!v.truthy())),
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
            (Value::Number(_), Value::Number(_)) => Ok(Value::Number(expect_number(l, line, "operand")? + expect_number(r, line, "operand")?)),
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
            if matches!(l, Value::Number(_)) && matches!(r, Value::Number(_)) {
                return Ok(Value::Number(expect_number(l, line, "operand")? * expect_number(r, line, "operand")?));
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
            Ok(Value::Number(match op {
                BinaryOp::Sub => x - y,
                BinaryOp::Div => if y == 0.0 { return Err(err_kind(line, "zero_division", "division by zero")); } else { x / y },
                BinaryOp::Rem => if y == 0.0 { return Err(err_kind(line, "zero_division", "division by zero (in '%')")); } else { x % y },
                _ => x.powf(y),
            }))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuiting in eval"),
    }
}
