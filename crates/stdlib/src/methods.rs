use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{arity, bytes_find_arg, resolve_index, to_byte, to_i64};
use levitas_core::value::{map_get, map_insert, map_position, validate_map_key, CellVal, Value};

pub fn call_method_on_value(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    if method == "copy" {
        arity("copy()", args, &[0], line)?;
        return Ok(receiver.clone());
    }
    match receiver {
        Value::List(_) => list_method(receiver, method, args, line),
        Value::Map(_) => map_method(receiver, method, args, line),
        Value::Str(_) => string_method(receiver, method, args, line),
        Value::Bytes(_) => bytes_method(receiver, method, args, line),
        Value::Cell(cell) => cell_method(cell, method, args, line),
        // No task methods beyond the any-value `copy()` above
        // (SPEC 6.7/7.1): std.task operations are bundled functions.
        Value::Task(_) => Err(err_kind(line, "type", format!("task has no method '{}'", method))),
        Value::Channel(ch) => channel_method(ch, method, args, line),
        other => Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
    }
}

fn channel_method(ch: &levitas_core::value::ChannelVal, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        // Synchronous mutating shared-handle method (SPEC 7.1/10.7):
        // closes through the shared core, idempotent, never requires a
        // mutable place. The executor intercepts channel methods for
        // its graph sweep hook; this arm covers direct stdlib callers
        // with identical thread-safe semantics.
        "close" => {
            arity("close()", args, &[0], line)?;
            ch.shared().close();
            Ok(Value::None)
        }
        // Async methods (SPEC 10.7): the executor's method dispatch
        // intercepts send/receive before reaching this pure stdlib
        // function to build the lazy operation task; a direct caller
        // without the task runtime cannot start them.
        "send" => {
            arity("send()", args, &[1], line)?;
            Err(err_kind(line, "host", "send() requires the executor task runtime"))
        }
        "receive" => {
            arity("receive()", args, &[0], line)?;
            Err(err_kind(line, "host", "receive() requires the executor task runtime"))
        }
        _ => Err(err_kind(line, "type", format!("channel has no method '{}'", method))),
    }
}

fn cell_method(cell: &CellVal, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        // Read-only: returns the current interior value (SPEC 10.5).
        "get" => {
            arity("get()", args, &[0], line)?;
            Ok(cell.get())
        }
        // Shared-handle mutating exception (SPEC 7.1): mutates the cell
        // interior through the handle, never a binding/place.
        "set" => {
            arity("set()", args, &[1], line)?;
            cell.set(args[0].clone());
            Ok(Value::None)
        }
        _ => Err(err_kind(line, "type", format!("cell has no method '{}'", method))),
    }
}

fn list_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.list_items().unwrap().len() as i64)) }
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
                Some(pos) => Ok(Value::int(pos as i64)),
                None => Err(err_kind(line, "value", format!("index: value not in list: {}", args[0].repr()))),
            }
        }
        "count" => {
            arity("count()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            Ok(Value::int(items.iter().filter(|v| *v == &args[0]).count() as i64))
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
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.map_pairs().unwrap().len() as i64)) }
        "keys" => { arity("keys()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, _)| k.clone()).collect())) }
        "values" => { arity("values()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(_, v)| v.clone()).collect())) }
        "items" => {
            arity("items()", args, &[0], line)?;
            Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, v)| Value::list(vec![k.clone(), v.clone()])).collect()))
        }
        "get" => {
            arity("get()", args, &[1, 2], line)?;
            validate_map_key(&args[0], line)?;
            match map_get(receiver.map_pairs().unwrap(), &args[0]) {
                Some(v) => Ok(v.clone()),
                None => Ok(if args.len() == 2 { args[1].clone() } else { Value::None }),
            }
        }
        "pop" | "remove" => {
            arity(&format!("{}()", method), args, &[1, 2], line)?;
            validate_map_key(&args[0], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
            match map_position(pairs, &args[0]) {
                Some(pos) => Ok(pairs.remove(pos).1),
                None if args.len() == 2 => Ok(args[1].clone()),
                None => Err(err_kind(line, "key", format!("key not found: {}", args[0].repr()))),
            }
        }
        "set" => {
            arity("set()", args, &[2], line)?;
            validate_map_key(&args[0], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
            map_insert(pairs, args[0].clone(), args[1].clone());
            Ok(Value::None)
        }
        "contains" | "has" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            validate_map_key(&args[0], line)?;
            Ok(Value::Bool(map_get(receiver.map_pairs().unwrap(), &args[0]).is_some()))
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_map_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("map has no method '{}'", method))),
    }
}

fn bytes_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.bytes_items().unwrap().len() as i64)) }
        "get" => {
            arity("get()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap().clone();
            let pos = resolve_index(&args[0], data.len(), line)?;
            Ok(Value::int(i64::from(data[pos])))
        }
        "contains" => {
            arity("contains()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap().clone();
            let found = bytes_find_arg(&data, &args[0], line, format!("contains() argument must be a byte integer or bytes, got {}", args[0].type_name()))?;
            Ok(Value::Bool(found.is_some()))
        }
        "find" => {
            arity("find()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap().clone();
            let found = bytes_find_arg(&data, &args[0], line, format!("find() argument must be a byte integer or bytes, got {}", args[0].type_name()))?;
            Ok(Value::int(found.map(|i| i as i64).unwrap_or(-1)))
        }
        "hex" => {
            arity("hex()", args, &[0], line)?;
            let mut out = String::with_capacity(receiver.bytes_items().unwrap().len() * 2);
            for b in receiver.bytes_items().unwrap().iter() { out.push_str(&format!("{:02x}", b)); }
            Ok(Value::str(out))
        }
        "decode" => {
            arity("decode()", args, &[0], line)?;
            let data = receiver.bytes_items().unwrap().clone();
            match std::str::from_utf8(&data) {
                Ok(s) => Ok(Value::str(s.to_string())),
                Err(e) => Err(err_kind(line, "value", format!("invalid UTF-8 at byte {}", e.valid_up_to()))),
            }
        }
        "to_list" => {
            arity("to_list()", args, &[0], line)?;
            Ok(Value::list(receiver.bytes_items().unwrap().iter().map(|b| Value::int(i64::from(*b))).collect()))
        }
        "append" | "push" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            let byte = to_byte(&args[0], line)?;
            receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.push(byte);
            Ok(Value::None)
        }
        "extend" => {
            arity("extend()", args, &[1], line)?;
            let extra = match &args[0] { Value::Bytes(data) => (**data).clone(), other => return Err(err_kind(line, "type", format!("extend() expects bytes, got {}", other.type_name()))) };
            receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.extend(extra);
            Ok(Value::None)
        }
        "pop" => {
            arity("pop()", args, &[0, 1], line)?;
            if args.is_empty() {
                let data = receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?;
                if data.is_empty() { return Err(err_kind(line, "value", "pop from empty bytes")); }
                Ok(Value::int(i64::from(data.pop().unwrap())))
            } else {
                // With an explicit index, index validation applies (an empty
                // buffer therefore reports the bounds error).
                let len = receiver.bytes_items().unwrap().len();
                let pos = resolve_index(&args[0], len, line)?;
                let data = receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(Value::int(i64::from(data.remove(pos))))
            }
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        "reverse" => { arity("reverse()", args, &[0], line)?; receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.reverse(); Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("bytes has no method '{}'", method))),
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
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::int(text.chars().count() as i64)) }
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
                Some(byte) => Ok(Value::int(text[..byte].chars().count() as i64)),
                None => Ok(Value::int(-1)),
            }
        }
        _ => Err(err_kind(line, "type", format!("string has no method '{}'", method))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn task_and_channel_copy_returns_same_handle() {
        for (value, is_task) in [(Value::task(5), true), (Value::channel(5), false)] {
            let mut receiver = value.clone();
            let copied = call_method_on_value(&mut receiver, "copy", &[], 1).unwrap();
            assert_eq!(copied, value);
            match (&value, &copied) {
                (Value::Task(a), Value::Task(b)) if is_task => assert!(Rc::ptr_eq(a, b)),
                (Value::Channel(a), Value::Channel(b)) if !is_task => assert!(Rc::ptr_eq(a, b)),
                _ => panic!("copy must stay the same handle kind"),
            }
            let e = call_method_on_value(&mut receiver, "copy", &[Value::int(1)], 1).unwrap_err();
            assert_eq!(e.kind, "arity");
            assert_eq!(e.msg, "copy() expects 0 argument(s), got 1");
        }
    }

    #[test]
    fn task_and_channel_have_no_other_methods_yet() {
        let mut t = Value::task(1);
        let e = call_method_on_value(&mut t, "foo", &[], 3).unwrap_err();
        assert_eq!(e.kind, "type");
        assert_eq!(e.msg, "task has no method 'foo'");
        assert_eq!(e.line, 3);
        let mut ch = Value::channel(1);
        let e = call_method_on_value(&mut ch, "foo", &[], 4).unwrap_err();
        assert_eq!(e.kind, "type");
        assert_eq!(e.msg, "channel has no method 'foo'");
        let e = call_method_on_value(&mut ch, "length", &[], 4).unwrap_err();
        assert_eq!(e.msg, "channel has no method 'length'");
        let e = call_method_on_value(&mut t, "length", &[], 4).unwrap_err();
        assert_eq!(e.msg, "task has no method 'length'");
    }
    #[test]
    fn direct_channel_close_drains_buffered_and_wakes_waiters() {
        // Direct stdlib callers (SPEC 10.7): close() through
        // call_method_on_value runs the same thread-safe core close
        // the executor intercepts to add its graph-sweep hook --
        // waiters wake with their closed outcomes, buffered messages
        // still drain FIFO, and repeated close is idempotent. The
        // executor's sweep/wake-drain hooks remain the interpreter's
        // (it intercepts channel methods first on script paths).
        use levitas_core::TransferSnapshot;
        use levitas_core::channel::{TryReceive, WaitOutcome};

        let mut buffered = Value::channel_with_capacity(7701, 1);
        let shared = buffered.as_channel_shared().expect("channel receiver");
        let snap = TransferSnapshot::from_value(&Value::int(41)).expect("snapshot");
        assert!(matches!(
            shared.try_send(snap, false).expect("send commits"),
            levitas_core::channel::TrySend::Committed
        ));
        assert_eq!(
            call_method_on_value(&mut buffered, "close", &[], 1).expect("close"),
            Value::None
        );
        assert_eq!(
            call_method_on_value(&mut buffered, "close", &[], 1).expect("repeated close"),
            Value::None
        );
        assert!(shared.is_closed());
        match shared.try_receive(false).expect("drain first") {
            TryReceive::Received(snapshot) => {
                let value = snapshot.materialize_default().expect("materialize");
                assert_eq!(value, Value::int(41));
            }
            other => panic!("expected buffered message to drain, got {other:?}"),
        }
        match shared.try_receive(false).expect("drained receive") {
            TryReceive::ClosedEmpty => {}
            other => panic!("expected ClosedEmpty after drain, got {other:?}"),
        }

        let mut rendezvous = Value::channel_with_capacity(7702, 0);
        let shared2 = rendezvous.as_channel_shared().expect("channel receiver");
        let token = match shared2.try_receive(false).expect("registers waiter") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected waiting receiver, got {other:?}"),
        };
        call_method_on_value(&mut rendezvous, "close", &[], 1).expect("close wakes waiter");
        match token.take_completion() {
            Some(WaitOutcome::ClosedEmpty { .. }) => {}
            other => panic!("expected ClosedEmpty wake, got {other:?}"),
        }
        // Executor-only async methods still refuse direct callers.
        let err = call_method_on_value(&mut rendezvous, "send", &[Value::int(1)], 1).unwrap_err();
        assert_eq!(err.kind, "host");
    }
}
