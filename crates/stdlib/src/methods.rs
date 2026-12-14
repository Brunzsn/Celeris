use celeris_core::error::{err_kind, IResult};
use celeris_core::ops::{arity, resolve_index, to_i64};
use celeris_core::value::{map_get, map_insert, map_position, Value};

/// Method names that mutate a copy-on-write container for some value type
/// (list/map mutating methods, SPEC sections 7.1, 7.3, 7.4). No name is both
/// read-only and mutating across types, so the interpreter can classify a
/// method call by name before resolving the receiver: mutating names go
/// through place resolution, every other name (read-only or unknown) is
/// dispatched on the receiver evaluated by value.
pub fn is_mutating_method_name(method: &str) -> bool {
    matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear" | "sort" | "set")
}

fn contains_nan(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_nan(),
        Value::List(items) => items.iter().any(contains_nan),
        Value::Map(pairs) => pairs.iter().any(|(k, val)| contains_nan(k) || contains_nan(val)),
        _ => false,
    }
}

/// Map methods that take a key reject keys that are or contain NaN (SPEC 4.8/7.4).
fn check_map_key(key: &Value, line: usize) -> IResult<()> {
    if contains_nan(key) {
        Err(err_kind(line, "value", "cannot use NaN as a map key"))
    } else {
        Ok(())
    }
}

pub fn call_method_on_value(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    if method == "copy" {
        arity("copy()", args, &[0], line)?;
        return Ok(receiver.clone());
    }
    match receiver {
        Value::List(_) => list_method(receiver, method, args, line),
        Value::Map(_) => map_method(receiver, method, args, line),
        Value::Str(_) => string_method(receiver, method, args, line),
        other => Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
    }
}

fn list_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(receiver.list_items().unwrap().len() as f64)) }
        "append" | "push" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?.push(args[0].clone());
            Ok(Value::None)
        }
        "extend" => {
            arity("extend()", args, &[1], line)?;
            let extra = match &args[0] { Value::List(items) => (**items).clone(), other => return Err(err_kind(line, "type", format!("extend() expects a list, got {}", other.type_name()))) };
            receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?.extend(extra);
            Ok(Value::None)
        }
        "pop" => {
            arity("pop()", args, &[0, 1], line)?;
            let items = receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
            // With no index, an empty list reports "pop from empty list"
            // before any index validation (SPEC 7.3); with an index, the
            // index is validated normally (bounds error on an empty list).
            let pos = if args.is_empty() {
                if items.is_empty() { return Err(err_kind(line, "value", "pop from empty list")); }
                items.len() - 1
            } else {
                resolve_index(&args[0], items.len(), line)?
            };
            Ok(items.remove(pos))
        }
        "insert" => {
            arity("insert()", args, &[2], line)?;
            let raw = to_i64(&args[0], line, "insert index")?;
            let items = receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
            let pos = if raw < 0 { (items.len() as i64 + raw).max(0) } else { raw.min(items.len() as i64) } as usize;
            items.insert(pos, args[1].clone());
            Ok(Value::None)
        }
        "remove" => {
            arity("remove()", args, &[1], line)?;
            let items = receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => { items.remove(pos); Ok(Value::None) }
                None => Err(err_kind(line, "value", format!("remove: value not in list: {}", args[0].repr()))),
            }
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        "index" => {
            arity("index()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => Ok(Value::Number(pos as f64)),
                None => Err(err_kind(line, "value", format!("index: value not in list: {}", args[0].repr()))),
            }
        }
        "count" => {
            arity("count()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            Ok(Value::Number(items.iter().filter(|v| *v == &args[0]).count() as f64))
        }
        "get" => {
            arity("get()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            let pos = resolve_index(&args[0], items.len(), line)?;
            Ok(items[pos].clone())
        }
        _ => Err(err_kind(line, "type", format!("list has no method '{}'", method))),
    }
}

fn map_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(receiver.map_pairs().unwrap().len() as f64)) }
        "keys" => { arity("keys()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, _)| k.clone()).collect())) }
        "values" => { arity("values()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(_, v)| v.clone()).collect())) }
        "items" => {
            arity("items()", args, &[0], line)?;
            Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, v)| Value::list(vec![k.clone(), v.clone()])).collect()))
        }
        "get" => {
            arity("get()", args, &[1, 2], line)?;
            check_map_key(&args[0], line)?;
            match map_get(receiver.map_pairs().unwrap(), &args[0]) {
                Some(v) => Ok(v.clone()),
                None => Ok(if args.len() == 2 { args[1].clone() } else { Value::None }),
            }
        }
        "pop" | "remove" => {
            arity(&format!("{}()", method), args, &[1, 2], line)?;
            check_map_key(&args[0], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
            match map_position(pairs, &args[0]) {
                Some(pos) => Ok(pairs.remove(pos).1),
                None if args.len() == 2 => Ok(args[1].clone()),
                None => Err(err_kind(line, "key", format!("key not found: {}", args[0].repr()))),
            }
        }
        "set" => {
            arity("set()", args, &[2], line)?;
            check_map_key(&args[0], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
            map_insert(pairs, args[0].clone(), args[1].clone());
            Ok(Value::None)
        }
        "contains" | "has" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            check_map_key(&args[0], line)?;
            Ok(Value::Bool(map_get(receiver.map_pairs().unwrap(), &args[0]).is_some()))
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("map has no method '{}'", method))),
    }
}

fn string_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    let text = match receiver { Value::Str(s) => (**s).clone(), _ => unreachable!() };
    let need_str = |v: &Value, what: &str| -> IResult<String> {
        match v { Value::Str(s) => Ok((**s).clone()), other => Err(err_kind(line, "type", format!("{} must be a string, got {}", what, other.type_name()))) }
    };
    match method {
        "upper" => { arity("upper()", args, &[0], line)?; Ok(Value::str(text.to_uppercase())) }
        "lower" => { arity("lower()", args, &[0], line)?; Ok(Value::str(text.to_lowercase())) }
        "strip" | "trim" => { arity(&format!("{}()", method), args, &[0], line)?; Ok(Value::str(text.trim().to_string())) }
        "lstrip" => { arity("lstrip()", args, &[0], line)?; Ok(Value::str(text.trim_start().to_string())) }
        "rstrip" => { arity("rstrip()", args, &[0], line)?; Ok(Value::str(text.trim_end().to_string())) }
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(text.chars().count() as f64)) }
        "split" => {
            arity("split()", args, &[0, 1], line)?;
            if args.is_empty() {
                Ok(Value::list(text.split_whitespace().map(|p| Value::str(p.to_string())).collect()))
            } else {
                let sep = need_str(&args[0], "split() separator")?;
                if sep.is_empty() { return Err(err_kind(line, "value", "split() separator must not be empty")); }
                Ok(Value::list(text.split(&sep).map(|p| Value::str(p.to_string())).collect()))
            }
        }
        "join" => {
            arity("join()", args, &[1], line)?;
            match &args[0] {
                Value::List(items) => {
                    let parts: Vec<String> = items.iter().map(|v| match v { Value::Str(s) => (**s).clone(), other => format!("{}", other) }).collect();
                    Ok(Value::str(parts.join(&text)))
                }
                other => Err(err_kind(line, "type", format!("join() expects a list, got {}", other.type_name()))),
            }
        }
        "replace" => {
            arity("replace()", args, &[2], line)?;
            let from = need_str(&args[0], "replace() first argument")?;
            let to = need_str(&args[1], "replace() second argument")?;
            Ok(Value::str(text.replace(&from, &to)))
        }
        "contains" => { arity("contains()", args, &[1], line)?; Ok(Value::Bool(text.contains(&need_str(&args[0], "contains() argument")?))) }
        "starts_with" => { arity("starts_with()", args, &[1], line)?; Ok(Value::Bool(text.starts_with(&need_str(&args[0], "starts_with() argument")?))) }
        "ends_with" => { arity("ends_with()", args, &[1], line)?; Ok(Value::Bool(text.ends_with(&need_str(&args[0], "ends_with() argument")?))) }
        "find" => {
            arity("find()", args, &[1], line)?;
            let needle = need_str(&args[0], "find() argument")?;
            match text.find(&needle) {
                Some(byte) => Ok(Value::Number(text[..byte].chars().count() as f64)),
                None => Ok(Value::Number(-1.0)),
            }
        }
        _ => Err(err_kind(line, "type", format!("string has no method '{}'", method))),
    }
}
