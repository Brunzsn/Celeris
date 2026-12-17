use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{arity, arity_method, bytes_find_arg, resolve_index, to_byte, to_i64, MethodId};
use levitas_core::value::{validate_map_key, CellVal, Value};

pub fn call_method_on_value(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    call_method_on_value_id(receiver, MethodId::from_name(method), method, args, line)
}

/// Method dispatch on an already-interned [`MethodId`] (#144): the
/// VM resolves the id once at compile time, so this entry point
/// matches tags instead of re-matching the name string per receiver
/// kind. `method` is the name exactly as written and is used only
/// to build diagnostics (alias arity messages, "has no method").
pub fn call_method_on_value_id(receiver: &mut Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    if id == MethodId::Copy {
        arity("copy()", args, &[0], line)?;
        return Ok(receiver.clone());
    }
    match receiver {
        Value::List(_) => list_method(receiver, id, method, args, line),
        Value::Map(_) => map_method(receiver, id, method, args, line),
        Value::Str(_) => string_method(receiver, id, method, args, line),
        Value::Bytes(_) => bytes_method(receiver, id, method, args, line),
        Value::Cell(cell) => cell_method(cell, id, method, args, line),
        // No task methods beyond the any-value `copy()` above
        // (SPEC 6.7/7.1): std.task operations are bundled functions.
        Value::Task(_) => Err(err_kind(line, "type", format!("task has no method '{}'", method))),
        Value::Channel(ch) => channel_method(ch, id, method, args, line),
        other => Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
    }
}

/// Borrowing read-only dispatch (#144): the receiver is borrowed, so
/// the caller needs no `Value` clone (no Rc bump) for read-only
/// methods. Semantics are identical to [`call_method_on_value_id`]
/// on a clone: read-only arms never mutate the receiver, cell and
/// channel shared handles still act through the handle, and a
/// container-mutating method (which place dispatch never routes
/// here) falls back to a throwaway clone whose mutation is
/// discarded, exactly as a value-receiver call on a temporary does.
pub fn call_method_on_value_readonly(receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    if id == MethodId::Copy {
        arity("copy()", args, &[0], line)?;
        return Ok(receiver.clone());
    }
    if id.is_receiver_mutating(receiver) {
        let mut owned = receiver.clone();
        return call_method_on_value_id(&mut owned, id, method, args, line);
    }
    match receiver {
        Value::List(_) => list_readonly_method(receiver, id, method, args, line),
        Value::Map(_) => map_readonly_method(receiver, id, method, args, line),
        Value::Str(_) => string_method(receiver, id, method, args, line),
        Value::Bytes(_) => bytes_readonly_method(receiver, id, method, args, line),
        Value::Cell(cell) => cell_method(cell, id, method, args, line),
        Value::Task(_) => Err(err_kind(line, "type", format!("task has no method '{}'", method))),
        Value::Channel(ch) => channel_method(ch, id, method, args, line),
        other => Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
    }
}

fn channel_method(ch: &levitas_core::value::ChannelVal, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        // Synchronous mutating shared-handle method (SPEC 7.1/10.7):
        // closes through the shared core, idempotent, never requires a
        // mutable place. The executor intercepts channel methods for
        // its graph sweep hook; this arm covers direct stdlib callers
        // with identical thread-safe semantics.
        MethodId::Close => {
            arity("close()", args, &[0], line)?;
            ch.shared().close();
            Ok(Value::None)
        }
        // Async methods (SPEC 10.7): the executor's method dispatch
        // intercepts send/receive before reaching this pure stdlib
        // function to build the lazy operation task; a direct caller
        // without the task runtime cannot start them.
        MethodId::Send => {
            arity("send()", args, &[1], line)?;
            Err(err_kind(line, "host", "send() requires the executor task runtime"))
        }
        MethodId::Receive => {
            arity("receive()", args, &[0], line)?;
            Err(err_kind(line, "host", "receive() requires the executor task runtime"))
        }
        _ => Err(err_kind(line, "type", format!("channel has no method '{}'", method))),
    }
}

fn cell_method(cell: &CellVal, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        // Read-only: returns the current interior value (SPEC 10.5).
        MethodId::Get => {
            arity("get()", args, &[0], line)?;
            Ok(cell.get())
        }
        // Shared-handle mutating exception (SPEC 7.1): mutates the cell
        // interior through the handle, never a binding/place.
        MethodId::Set => {
            arity("set()", args, &[1], line)?;
            cell.set(args[0].clone());
            Ok(Value::None)
        }
        _ => Err(err_kind(line, "type", format!("cell has no method '{}'", method))),
    }
}

fn list_readonly_method(receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.list_items().unwrap().len() as i64)) }
        MethodId::Index => {
            arity("index()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => Ok(Value::int(pos as i64)),
                None => Err(err_kind(line, "value", format!("index: value not in list: {}", args[0].repr()))),
            }
        }
        MethodId::Count => {
            arity("count()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            Ok(Value::int(items.iter().filter(|v| *v == &args[0]).count() as i64))
        }
        MethodId::Get => {
            arity("get()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            let pos = resolve_index(&args[0], items.len(), line)?;
            Ok(items[pos].clone())
        }
        _ => Err(err_kind(line, "type", format!("list has no method '{}'", method))),
    }
}

fn list_method(receiver: &mut Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length | MethodId::Index | MethodId::Count | MethodId::Get => list_readonly_method(receiver, id, method, args, line),
        MethodId::Append | MethodId::Push => {
            arity_method(method, args, &[1], line)?;
            receiver.make_list_mut_reserve(1).map_err(|e| err_kind(line, "type", e))?.push(args[0].clone());
            Ok(Value::None)
        }
        MethodId::Extend => {
            arity("extend()", args, &[1], line)?;
            let extra: &[Value] = match &args[0] { Value::List(items) => items.as_slice(), other => return Err(err_kind(line, "type", format!("extend() expects a list, got {}", other.type_name()))) };
            let extra_len = extra.len();
            receiver.make_list_mut_reserve(extra_len).map_err(|e| err_kind(line, "type", e))?.extend_from_slice(extra);
            Ok(Value::None)
        }
        MethodId::Pop => {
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
        MethodId::Insert => {
            arity("insert()", args, &[2], line)?;
            let raw = to_i64(&args[0], line, "insert index")?;
            let items = receiver.make_list_mut_reserve(1).map_err(|e| err_kind(line, "type", e))?;
            let pos = if raw < 0 { (items.len() as i64 + raw).max(0) } else { raw.min(items.len() as i64) } as usize;
            items.insert(pos, args[1].clone());
            Ok(Value::None)
        }
        MethodId::Remove => {
            arity("remove()", args, &[1], line)?;
            let items = receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => { items.remove(pos); Ok(Value::None) }
                None => Err(err_kind(line, "value", format!("remove: value not in list: {}", args[0].repr()))),
            }
        }
        MethodId::Clear => { arity("clear()", args, &[0], line)?; receiver.make_list_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("list has no method '{}'", method))),
    }
}

fn map_readonly_method(receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.map_pairs().unwrap().len() as i64)) }
        MethodId::Keys => { arity("keys()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, _)| k.clone()).collect())) }
        MethodId::Values => { arity("values()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(_, v)| v.clone()).collect())) }
        MethodId::Items => {
            arity("items()", args, &[0], line)?;
            // #94: presize the outer list to the exact entry count (no
            // growth reallocs) and each pair list to its exact capacity
            // of 2. The remaining allocations are intrinsic to the
            // current representation: each fresh pair list is an owned
            // Value::List(Rc<Vec<Value>>), i.e. one Vec buffer plus
            // one Rc box per pair, plus the outer Vec buffer and Rc box
            // (2 + 2*N allocations for N entries; counted exactly in
            // tests/map_items_allocations.rs). Sharing or caching pair
            // lists would alias mutable returned lists across calls, so
            // every call materializes fresh pairs. A compact inline
            // pair variant was rejected: an inline [Value; 2] payload
            // would at least double size_of::<Value>() for every
            // value workspace-wide (see the counting test).
            let pairs = receiver.map_pairs().unwrap();
            let mut outer = Vec::with_capacity(pairs.len());
            for (key, value) in pairs.iter() {
                let mut pair = Vec::with_capacity(2);
                pair.push(key.clone());
                pair.push(value.clone());
                outer.push(Value::list(pair));
            }
            Ok(Value::list(outer))
        }
        MethodId::Get => {
            arity("get()", args, &[1, 2], line)?;
            validate_map_key(&args[0], line)?;
            match receiver.map_get(&args[0]) {
                Some(v) => Ok(v.clone()),
                None => Ok(if args.len() == 2 { args[1].clone() } else { Value::None }),
            }
        }
        MethodId::Contains | MethodId::Has => {
            arity_method(method, args, &[1], line)?;
            validate_map_key(&args[0], line)?;
            Ok(Value::Bool(receiver.map_get(&args[0]).is_some()))
        }
        _ => Err(err_kind(line, "type", format!("map has no method '{}'", method))),
    }
}

fn map_method(receiver: &mut Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length | MethodId::Keys | MethodId::Values | MethodId::Items | MethodId::Get | MethodId::Contains | MethodId::Has => map_readonly_method(receiver, id, method, args, line),
        MethodId::Pop | MethodId::Remove => {
            arity_method(method, args, &[1, 2], line)?;
            validate_map_key(&args[0], line)?;
            match receiver.map_remove(&args[0]).map_err(|e| err_kind(line, "type", e))? {
                Some(value) => Ok(value),
                None if args.len() == 2 => Ok(args[1].clone()),
                None => Err(err_kind(line, "key", format!("key not found: {}", args[0].repr()))),
            }
        }
        MethodId::Set => {
            arity("set()", args, &[2], line)?;
            validate_map_key(&args[0], line)?;
            receiver.map_insert(args[0].clone(), args[1].clone()).map_err(|e| err_kind(line, "type", e))?;
            Ok(Value::None)
        }
        MethodId::Clear => { arity("clear()", args, &[0], line)?; receiver.map_clear().map_err(|e| err_kind(line, "type", e))?; Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("map has no method '{}'", method))),
    }
}

fn bytes_find(data: &[u8], arg: &Value, line: usize, method: &str) -> IResult<Option<usize>> {
    // bytes_find_arg only invokes the message closure on the wrong-type
    // arm, so valid Bytes/Number calls build neither the message nor
    // type_name(); byte-range errors still come from to_byte inside
    // bytes_find_arg with identical messages.
    bytes_find_arg(data, arg, line, || format!("{}() argument must be a byte integer or bytes, got {}", method, arg.type_name()))
}

fn bytes_readonly_method(receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length => { arity("length()", args, &[0], line)?; Ok(Value::int(receiver.bytes_items().unwrap().len() as i64)) }
        MethodId::Get => {
            arity("get()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap();
            let pos = resolve_index(&args[0], data.len(), line)?;
            Ok(Value::int(i64::from(data[pos])))
        }
        MethodId::Contains => {
            arity("contains()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap();
            let found = bytes_find(data, &args[0], line, "contains")?;
            Ok(Value::Bool(found.is_some()))
        }
        MethodId::Find => {
            arity("find()", args, &[1], line)?;
            let data = receiver.bytes_items().unwrap();
            let found = bytes_find(data, &args[0], line, "find")?;
            Ok(Value::int(found.map(|i| i as i64).unwrap_or(-1)))
        }
        MethodId::Hex => {
            arity("hex()", args, &[0], line)?;
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let data = receiver.bytes_items().unwrap();
            let mut out = String::with_capacity(data.len() * 2);
            for &b in data.iter() {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
            Ok(Value::str_owned(out))
        }
        MethodId::Decode => {
            arity("decode()", args, &[0], line)?;
            let data = receiver.bytes_items().unwrap();
            match std::str::from_utf8(data) {
                Ok(s) => Ok(Value::str(s)),
                Err(e) => Err(err_kind(line, "value", format!("invalid UTF-8 at byte {}", e.valid_up_to()))),
            }
        }
        MethodId::ToList => {
            arity("to_list()", args, &[0], line)?;
            Ok(Value::list(receiver.bytes_items().unwrap().iter().map(|b| Value::int(i64::from(*b))).collect()))
        }
        _ => Err(err_kind(line, "type", format!("bytes has no method '{}'", method))),
    }
}

fn bytes_method(receiver: &mut Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match id {
        MethodId::Length | MethodId::Get | MethodId::Contains | MethodId::Find | MethodId::Hex | MethodId::Decode | MethodId::ToList => bytes_readonly_method(receiver, id, method, args, line),
        MethodId::Append | MethodId::Push => {
            arity_method(method, args, &[1], line)?;
            let byte = to_byte(&args[0], line)?;
            receiver.make_bytes_mut_reserve(1).map_err(|e| err_kind(line, "type", e))?.push(byte);
            Ok(Value::None)
        }
        MethodId::Extend => {
            arity("extend()", args, &[1], line)?;
            let extra: &[u8] = match &args[0] { Value::Bytes(data) => data.as_slice(), other => return Err(err_kind(line, "type", format!("extend() expects bytes, got {}", other.type_name()))) };
            let extra_len = extra.len();
            receiver.make_bytes_mut_reserve(extra_len).map_err(|e| err_kind(line, "type", e))?.extend_from_slice(extra);
            Ok(Value::None)
        }
        MethodId::Pop => {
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
        MethodId::Clear => { arity("clear()", args, &[0], line)?; receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.clear(); Ok(Value::None) }
        MethodId::Reverse => { arity("reverse()", args, &[0], line)?; receiver.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?.reverse(); Ok(Value::None) }
        _ => Err(err_kind(line, "type", format!("bytes has no method '{}'", method))),
    }
}

fn need_str<'a>(v: &'a Value, what: &str, line: usize) -> IResult<&'a str> {
    match v { Value::Str(s) => Ok(&**s), other => Err(err_kind(line, "type", format!("{} must be a string, got {}", what, other.type_name()))) }
}

fn string_method(receiver: &Value, id: MethodId, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    // Borrow the receiver and string arguments: read-only methods
    // (length/contains/find/starts_with/ends_with) must not copy the
    // payload per call. Allocation happens only for the new value a
    // transforming method returns (upper/lower/strip/split/replace/join).
    let payload = match receiver { Value::Str(s) => s, _ => unreachable!() };
    let text: &str = payload.as_str();
    match id {
        MethodId::Upper => { arity("upper()", args, &[0], line)?; Ok(Value::str_owned(text.to_uppercase())) }
        MethodId::Lower => { arity("lower()", args, &[0], line)?; Ok(Value::str_owned(text.to_lowercase())) }
        MethodId::Strip | MethodId::Trim => { arity_method(method, args, &[0], line)?; Ok(Value::str(text.trim())) }
        MethodId::Lstrip => { arity("lstrip()", args, &[0], line)?; Ok(Value::str(text.trim_start())) }
        MethodId::Rstrip => { arity("rstrip()", args, &[0], line)?; Ok(Value::str(text.trim_end())) }
        MethodId::Length => { arity("length()", args, &[0], line)?; Ok(Value::int(payload.char_len() as i64)) }
        MethodId::Split => {
            arity("split()", args, &[0, 1], line)?;
            if args.is_empty() {
                let count = text.split_whitespace().count();
                let mut out = Vec::with_capacity(count);
                out.extend(text.split_whitespace().map(Value::str));
                Ok(Value::list(out))
            } else {
                let sep = need_str(&args[0], "split() separator", line)?;
                if sep.is_empty() { return Err(err_kind(line, "value", "split() separator must not be empty")); }
                let count = text.split(sep).count();
                let mut out = Vec::with_capacity(count);
                out.extend(text.split(sep).map(Value::str));
                Ok(Value::list(out))
            }
        }
        MethodId::Join => {
            arity("join()", args, &[1], line)?;
            match &args[0] {
                Value::List(items) => {
                    // Build the result in one allocation-sized String:
                    // borrow string elements instead of cloning each into
                    // a temporary Vec<String>; only non-string elements
                    // are formatted (their Display text is inherent).
                    let mut cap = text.len().saturating_mul(items.len().saturating_sub(1));
                    for v in items.iter() {
                        if let Value::Str(s) = v { cap = cap.saturating_add(s.len()); }
                    }
                    let mut out = String::with_capacity(cap);
                    for (i, v) in items.iter().enumerate() {
                        if i > 0 { out.push_str(text); }
                        match v {
                            Value::Str(s) => out.push_str(&**s),
                            other => out.push_str(&format!("{}", other)),
                        }
                    }
                    Ok(Value::str_owned(out))
                }
                other => Err(err_kind(line, "type", format!("join() expects a list, got {}", other.type_name()))),
            }
        }
        MethodId::Replace => {
            arity("replace()", args, &[2], line)?;
            let from = need_str(&args[0], "replace() first argument", line)?;
            let to = need_str(&args[1], "replace() second argument", line)?;
            Ok(Value::str_owned(text.replace(from, to)))
        }
        MethodId::Contains => { arity("contains()", args, &[1], line)?; Ok(Value::Bool(text.contains(need_str(&args[0], "contains() argument", line)?))) }
        MethodId::StartsWith => { arity("starts_with()", args, &[1], line)?; Ok(Value::Bool(text.starts_with(need_str(&args[0], "starts_with() argument", line)?))) }
        MethodId::EndsWith => { arity("ends_with()", args, &[1], line)?; Ok(Value::Bool(text.ends_with(need_str(&args[0], "ends_with() argument", line)?))) }
        MethodId::Find => {
            arity("find()", args, &[1], line)?;
            let needle = need_str(&args[0], "find() argument", line)?;
            match text.find(needle) {
                // ASCII receiver (#147): byte and scalar offsets
                // coincide, so the found byte index is the answer
                // with no prefix scan. Non-ASCII receivers count the
                // scalars before the match once per successful find.
                Some(byte) => Ok(Value::int(if payload.is_ascii() { byte as i64 } else { text[..byte].chars().count() as i64 })),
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
            assert_eq!(e.kind(), "arity");
            assert_eq!(e.msg(), "copy() expects 0 argument(s), got 1");
        }
    }

    #[test]
    fn task_and_channel_have_no_other_methods_yet() {
        let mut t = Value::task(1);
        let e = call_method_on_value(&mut t, "foo", &[], 3).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.msg(), "task has no method 'foo'");
        assert_eq!(e.line(), 3);
        let mut ch = Value::channel(1);
        let e = call_method_on_value(&mut ch, "foo", &[], 4).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.msg(), "channel has no method 'foo'");
        let e = call_method_on_value(&mut ch, "length", &[], 4).unwrap_err();
        assert_eq!(e.msg(), "channel has no method 'length'");
        let e = call_method_on_value(&mut t, "length", &[], 4).unwrap_err();
        assert_eq!(e.msg(), "task has no method 'length'");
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
        assert_eq!(err.kind(), "host");
    }

    #[test]
    fn string_readonly_methods_preserve_unicode_errors_and_receiver() {
        // #44: read-only methods borrow the receiver/argument instead of
        // cloning them per call; Unicode char semantics and exact error
        // messages are unchanged, and transforming methods still return
        // correctly owned new values.
        let mut receiver = Value::str("héllo \u{1f30d} héllo");
        let saved = match &receiver { Value::Str(s) => s.clone(), _ => panic!("string receiver") };
        assert_eq!(call_method_on_value(&mut receiver, "length", &[], 1).unwrap(), Value::int(13));
        assert_eq!(call_method_on_value(&mut receiver, "find", &[Value::str("\u{1f30d}")], 1).unwrap(), Value::int(6));
        assert_eq!(call_method_on_value(&mut receiver, "find", &[Value::str("z")], 1).unwrap(), Value::int(-1));
        assert_eq!(call_method_on_value(&mut receiver, "contains", &[Value::str("llo \u{1f30d}")], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "starts_with", &[Value::str("hé")], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "ends_with", &[Value::str("héllo")], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "ends_with", &[Value::str("bye")], 1).unwrap(), Value::Bool(false));
        match &receiver { Value::Str(s) => assert!(Rc::ptr_eq(&saved, s)), _ => panic!("string receiver") }
        // Transforming methods allocate only their result values.
        assert_eq!(call_method_on_value(&mut receiver, "replace", &[Value::str("é"), Value::str("e")], 1).unwrap(), Value::str("hello \u{1f30d} hello"));
        assert_eq!(call_method_on_value(&mut receiver, "upper", &[], 1).unwrap(), Value::str("HÉLLO \u{1f30d} HÉLLO"));
        let mut spaced = Value::str("  hi  ");
        assert_eq!(call_method_on_value(&mut spaced, "strip", &[], 1).unwrap(), Value::str("hi"));
        let mut csv = Value::str("a,,b");
        assert_eq!(call_method_on_value(&mut csv, "split", &[Value::str(",")], 1).unwrap(), Value::list(vec![Value::str("a"), Value::str(""), Value::str("b")]));
        let mut comma = Value::str(",");
        let joined = call_method_on_value(&mut comma, "join", &[Value::list(vec![Value::str("a"), Value::int(1), Value::Bool(true), Value::None, Value::str("b")])], 1).unwrap();
        assert_eq!(joined, Value::str("a,1,true,none,b"));
        for (method, args, msg) in [
            ("contains", vec![Value::int(1)], "contains() argument must be a string, got number"),
            ("starts_with", vec![Value::int(1)], "starts_with() argument must be a string, got number"),
            ("ends_with", vec![Value::int(1)], "ends_with() argument must be a string, got number"),
            ("find", vec![Value::int(1)], "find() argument must be a string, got number"),
            ("split", vec![Value::int(1)], "split() separator must be a string, got number"),
        ] {
            let e = call_method_on_value(&mut receiver, method, &args, 7).unwrap_err();
            assert_eq!(e.kind(), "type", "{method}");
            assert_eq!(e.msg(), msg, "{method}");
            assert_eq!(e.line(), 7, "{method}");
        }
        let e = call_method_on_value(&mut receiver, "split", &[Value::str("")], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("value", "split() separator must not be empty"));
        let e = call_method_on_value(&mut receiver, "replace", &[Value::int(1), Value::str("y")], 1).unwrap_err();
        assert_eq!(e.msg(), "replace() first argument must be a string, got number");
        let e = call_method_on_value(&mut receiver, "replace", &[Value::str("y"), Value::int(1)], 1).unwrap_err();
        assert_eq!(e.msg(), "replace() second argument must be a string, got number");
        let e = call_method_on_value(&mut receiver, "join", &[Value::str("ab")], 1).unwrap_err();
        assert_eq!(e.msg(), "join() expects a list, got string");
        let e = call_method_on_value(&mut receiver, "foo", &[], 1).unwrap_err();
        assert_eq!(e.msg(), "string has no method 'foo'");
    }

    #[test]
    fn string_length_and_find_use_cached_scalars() {
        // #147: length() is the cached scalar count and ASCII find
        // returns the byte index directly; non-ASCII find still
        // counts scalars before the match. Both stay exact.
        let mut ascii = Value::str_owned(format!("{}needle", "a".repeat(100)));
        assert_eq!(call_method_on_value(&mut ascii, "length", &[], 1).unwrap(), Value::int(106));
        assert_eq!(call_method_on_value(&mut ascii, "find", &[Value::str("needle")], 1).unwrap(), Value::int(100));
        assert_eq!(call_method_on_value(&mut ascii, "find", &[Value::str("")], 1).unwrap(), Value::int(0));
        assert_eq!(call_method_on_value(&mut ascii, "find", &[Value::str("absent")], 1).unwrap(), Value::int(-1));
        let mut uni = Value::str_owned(format!("{}héllo", "é".repeat(10)));
        assert_eq!(call_method_on_value(&mut uni, "length", &[], 1).unwrap(), Value::int(15));
        assert_eq!(call_method_on_value(&mut uni, "length", &[], 1).unwrap(), Value::int(15), "cached length must be stable");
        assert_eq!(call_method_on_value(&mut uni, "find", &[Value::str("héllo")], 1).unwrap(), Value::int(10));
        assert_eq!(call_method_on_value(&mut uni, "find", &[Value::str("é")], 1).unwrap(), Value::int(0));
        let mut empty = Value::str("");
        assert_eq!(call_method_on_value(&mut empty, "length", &[], 1).unwrap(), Value::int(0));
        assert_eq!(call_method_on_value(&mut empty, "find", &[Value::str("")], 1).unwrap(), Value::int(0));
    }

    #[test]
    fn bytes_readonly_methods_borrow_and_preserve_errors() {
        let mut receiver = Value::bytes("héllo".as_bytes().to_vec());
        let saved = match &receiver { Value::Bytes(b) => b.clone(), _ => panic!("bytes receiver") };
        assert_eq!(call_method_on_value(&mut receiver, "length", &[], 1).unwrap(), Value::int(6));
        assert_eq!(call_method_on_value(&mut receiver, "get", &[Value::int(1)], 1).unwrap(), Value::int(0xc3));
        assert_eq!(call_method_on_value(&mut receiver, "get", &[Value::int(-1)], 1).unwrap(), Value::int(111));
        assert_eq!(call_method_on_value(&mut receiver, "contains", &[Value::int(0xc3)], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "contains", &[Value::bytes("é".as_bytes().to_vec())], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "find", &[Value::bytes(b"llo".to_vec())], 1).unwrap(), Value::int(3));
        assert_eq!(call_method_on_value(&mut receiver, "find", &[Value::int(255)], 1).unwrap(), Value::int(-1));
        assert_eq!(call_method_on_value(&mut receiver, "hex", &[], 1).unwrap(), Value::str("68c3a96c6c6f"));
        assert_eq!(call_method_on_value(&mut receiver, "decode", &[], 1).unwrap(), Value::str("héllo"));
        match &receiver { Value::Bytes(b) => assert!(Rc::ptr_eq(&saved, b)), _ => panic!("bytes receiver") }
        let mut edge = Value::bytes(vec![0, 15, 16, 255, 171]);
        assert_eq!(call_method_on_value(&mut edge, "hex", &[], 1).unwrap(), Value::str("000f10ffab"));
        let e = call_method_on_value(&mut receiver, "get", &[Value::int(99)], 3).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("index", "index out of bounds: 99 (length 6)", 3));
        let e = call_method_on_value(&mut receiver, "contains", &[Value::str("x")], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("type", "contains() argument must be a byte integer or bytes, got string"));
        let e = call_method_on_value(&mut receiver, "find", &[Value::None], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("type", "find() argument must be a byte integer or bytes, got none"));
        let e = call_method_on_value(&mut receiver, "contains", &[Value::int(256)], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("value", "byte value must be in 0..255"));
        let e = call_method_on_value(&mut receiver, "find", &[Value::float(1.5)], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("value", "byte must be an integer"));
        let mut invalid = Value::bytes(vec![b'a', 0xff]);
        let e = call_method_on_value(&mut invalid, "decode", &[], 1).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("value", "invalid UTF-8 at byte 1"));
    }

    #[test]
    fn bytes_and_list_extend_borrowed_arg_keeps_cow_and_self_alias() {
        // extend() borrows the argument slice; the COW clone in the
        // mutating path still copies a shared receiver first, so an
        // aliased source stays intact and self-extension doubles.
        let original = Value::bytes(b"hi".to_vec());
        let mut copy = original.clone();
        call_method_on_value(&mut copy, "extend", &[Value::bytes(b"!".to_vec())], 1).unwrap();
        assert_eq!(copy.bytes_items().unwrap().as_slice(), b"hi!");
        assert_eq!(original.bytes_items().unwrap().as_slice(), b"hi");
        let mut own = Value::bytes(b"ab".to_vec());
        let arg = own.clone();
        call_method_on_value(&mut own, "extend", &[arg], 1).unwrap();
        assert_eq!(own.bytes_items().unwrap().as_slice(), b"abab");
        let e = call_method_on_value(&mut own, "extend", &[Value::str("x")], 1).unwrap_err();
        assert_eq!(e.msg(), "extend() expects bytes, got string");

        let original = Value::list(vec![Value::int(1), Value::int(2)]);
        let mut copy = original.clone();
        call_method_on_value(&mut copy, "extend", &[Value::list(vec![Value::int(3)])], 1).unwrap();
        assert_eq!(copy, Value::list(vec![Value::int(1), Value::int(2), Value::int(3)]));
        assert_eq!(original, Value::list(vec![Value::int(1), Value::int(2)]));
        let mut own = Value::list(vec![Value::int(1), Value::int(2)]);
        let arg = own.clone();
        call_method_on_value(&mut own, "extend", &[arg], 1).unwrap();
        assert_eq!(own, Value::list(vec![Value::int(1), Value::int(2), Value::int(1), Value::int(2)]));
        let e = call_method_on_value(&mut own, "extend", &[Value::int(5)], 1).unwrap_err();
        assert_eq!(e.msg(), "extend() expects a list, got number");
    }

    #[test]
    fn readonly_id_dispatch_borrows_and_keeps_alias_messages() {
        // #144: the borrowing entry point dispatches on the interned
        // id; alias arity messages still name the written alias, and
        // container-mutating ids routed here mutate only a throwaway
        // clone (the borrowed receiver is unchanged).
        let list = Value::list(vec![Value::int(10), Value::int(20)]);
        assert_eq!(call_method_on_value_readonly(&list, MethodId::Length, "length", &[], 3).unwrap(), Value::int(2));
        assert_eq!(call_method_on_value_readonly(&list, MethodId::Get, "get", &[Value::int(1)], 3).unwrap(), Value::int(20));
        assert_eq!(call_method_on_value_readonly(&list, MethodId::Index, "index", &[Value::int(20)], 3).unwrap(), Value::int(1));
        let e = call_method_on_value_readonly(&list, MethodId::Push, "push", &[], 4).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("arity", "push() expects 1 argument(s), got 0", 4));
        let e = call_method_on_value_readonly(&list, MethodId::Append, "append", &[], 5).unwrap_err();
        assert_eq!(e.msg(), "append() expects 1 argument(s), got 0");
        assert_eq!(call_method_on_value_readonly(&list, MethodId::Push, "push", &[Value::int(30)], 3).unwrap(), Value::None);
        assert_eq!(list, Value::list(vec![Value::int(10), Value::int(20)]), "readonly-routed mutation is discarded");
        let e = call_method_on_value_readonly(&list, MethodId::Unknown, "foo", &[], 6).unwrap_err();
        assert_eq!(e.msg(), "list has no method 'foo'");
        // String alias arity via id + original name.
        let text = Value::str("  hi  ");
        assert_eq!(call_method_on_value_readonly(&text, MethodId::Trim, "trim", &[], 1).unwrap(), Value::str("hi"));
        let e = call_method_on_value_readonly(&text, MethodId::Trim, "trim", &[Value::int(1)], 31).unwrap_err();
        assert_eq!(e.msg(), "trim() expects 0 argument(s), got 1");
        let e = call_method_on_value_readonly(&text, MethodId::Strip, "strip", &[Value::int(1)], 31).unwrap_err();
        assert_eq!(e.msg(), "strip() expects 0 argument(s), got 1");
        assert_eq!(text, Value::str("  hi  "));
        // The &mut id entry point agrees on a shared receiver shape.
        let mut owned = list.clone();
        assert_eq!(call_method_on_value_id(&mut owned, MethodId::Push, "push", &[Value::int(30)], 1).unwrap(), Value::None);
        assert_eq!(owned, Value::list(vec![Value::int(10), Value::int(20), Value::int(30)]));
    }

    #[test]
    fn converted_method_arity_errors_keep_exact_messages() {
        // #87: every method that used to build `format!("{}()", method)`
        // eagerly now goes through arity_method; the arity errors stay
        // byte-identical (kind, message, line) for both aliases, and a
        // failed arity check mutates nothing.
        fn arity_err(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> (String, String, usize) {
            let e = call_method_on_value(receiver, method, args, line).unwrap_err();
            e.into_parts()
        }
        // List append/push ([1]): 0 args and too many.
        for (method, expected0, expected2) in [
            ("append", "append() expects 1 argument(s), got 0", "append() expects 1 argument(s), got 2"),
            ("push", "push() expects 1 argument(s), got 0", "push() expects 1 argument(s), got 2"),
        ] {
            let mut receiver = Value::list(vec![]);
            assert_eq!(arity_err(&mut receiver, method, &[], 23), ("arity".to_string(), expected0.to_string(), 23), "{method} 0 args");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(1), Value::int(2)], 24), ("arity".to_string(), expected2.to_string(), 24), "{method} 2 args");
            assert_eq!(receiver, Value::list(vec![]), "{method} failed arity must not mutate");
        }
        // Map pop/remove ([1, 2]): 0 args and too many.
        let pairs = || Value::map(vec![(Value::int(1), Value::str("one"))]).unwrap();
        for (method, expected0, expected3) in [
            ("pop", "pop() expects 1 or 2 argument(s), got 0", "pop() expects 1 or 2 argument(s), got 3"),
            ("remove", "remove() expects 1 or 2 argument(s), got 0", "remove() expects 1 or 2 argument(s), got 3"),
        ] {
            let mut receiver = pairs();
            assert_eq!(arity_err(&mut receiver, method, &[], 25), ("arity".to_string(), expected0.to_string(), 25), "{method} 0 args");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(1), Value::int(9), Value::int(9)], 26), ("arity".to_string(), expected3.to_string(), 26), "{method} 3 args");
            assert_eq!(receiver, pairs(), "{method} failed arity must not mutate");
        }
        // Map contains/has ([1]): 0 args and too many.
        for (method, expected0, expected2) in [
            ("contains", "contains() expects 1 argument(s), got 0", "contains() expects 1 argument(s), got 2"),
            ("has", "has() expects 1 argument(s), got 0", "has() expects 1 argument(s), got 2"),
        ] {
            let mut receiver = pairs();
            assert_eq!(arity_err(&mut receiver, method, &[], 27), ("arity".to_string(), expected0.to_string(), 27), "{method} 0 args");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(1), Value::int(2)], 28), ("arity".to_string(), expected2.to_string(), 28), "{method} 2 args");
            assert_eq!(receiver, pairs(), "{method} failed arity must not mutate");
        }
        // Bytes append/push ([1]): 0 args and too many.
        for (method, expected0, expected2) in [
            ("append", "append() expects 1 argument(s), got 0", "append() expects 1 argument(s), got 2"),
            ("push", "push() expects 1 argument(s), got 0", "push() expects 1 argument(s), got 2"),
        ] {
            let mut receiver = Value::bytes(vec![1]);
            assert_eq!(arity_err(&mut receiver, method, &[], 29), ("arity".to_string(), expected0.to_string(), 29), "{method} 0 args");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(2), Value::int(3)], 30), ("arity".to_string(), expected2.to_string(), 30), "{method} 2 args");
            assert_eq!(receiver, Value::bytes(vec![1]), "{method} failed arity must not mutate");
        }
        // String strip/trim ([0]): 0 is valid, so 1 and 2 args are wrong.
        for (method, expected1, expected2) in [
            ("strip", "strip() expects 0 argument(s), got 1", "strip() expects 0 argument(s), got 2"),
            ("trim", "trim() expects 0 argument(s), got 1", "trim() expects 0 argument(s), got 2"),
        ] {
            let mut receiver = Value::str("  hi  ");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(1)], 31), ("arity".to_string(), expected1.to_string(), 31), "{method} 1 arg");
            assert_eq!(arity_err(&mut receiver, method, &[Value::int(1), Value::int(2)], 32), ("arity".to_string(), expected2.to_string(), 32), "{method} 2 args");
            assert_eq!(receiver, Value::str("  hi  "), "{method} failed arity must not mutate");
        }
        // Valid calls through every converted site still work.
        let mut receiver = Value::list(vec![]);
        call_method_on_value(&mut receiver, "append", &[Value::int(1)], 1).unwrap();
        call_method_on_value(&mut receiver, "push", &[Value::int(2)], 1).unwrap();
        assert_eq!(receiver, Value::list(vec![Value::int(1), Value::int(2)]));
        let mut receiver = pairs();
        assert_eq!(call_method_on_value(&mut receiver, "pop", &[Value::int(1)], 1).unwrap(), Value::str("one"));
        let mut receiver = pairs();
        assert_eq!(call_method_on_value(&mut receiver, "remove", &[Value::int(1), Value::str("x")], 1).unwrap(), Value::str("one"));
        let mut receiver = pairs();
        assert_eq!(call_method_on_value(&mut receiver, "contains", &[Value::int(1)], 1).unwrap(), Value::Bool(true));
        assert_eq!(call_method_on_value(&mut receiver, "has", &[Value::int(1)], 1).unwrap(), Value::Bool(true));
        let mut receiver = Value::bytes(vec![1]);
        call_method_on_value(&mut receiver, "append", &[Value::int(2)], 1).unwrap();
        call_method_on_value(&mut receiver, "push", &[Value::int(3)], 1).unwrap();
        assert_eq!(receiver, Value::bytes(vec![1, 2, 3]));
        let mut receiver = Value::str("  hi  ");
        assert_eq!(call_method_on_value(&mut receiver, "strip", &[], 1).unwrap(), Value::str("hi"));
        assert_eq!(call_method_on_value(&mut receiver, "trim", &[], 1).unwrap(), Value::str("hi"));
    }

    #[test]
    fn map_items_preserves_order_and_returns_independent_pairs() {
        // #94: items() returns a fresh outer list of fresh pair lists in
        // insertion order, for mixed key types; mutating a returned
        // pair (or the outer list) must not change the map, the other
        // pairs, or a later items() call. Arity error is unchanged.
        let original = Value::map(vec![
            (Value::str("b"), Value::int(2)),
            (Value::int(1), Value::str("one")),
            (Value::Bool(true), Value::float(1.5)),
            (Value::str("a"), Value::list(vec![Value::int(9)])),
        ]).unwrap();
        let expected = Value::list(vec![
            Value::list(vec![Value::str("b"), Value::int(2)]),
            Value::list(vec![Value::int(1), Value::str("one")]),
            Value::list(vec![Value::Bool(true), Value::float(1.5)]),
            Value::list(vec![Value::str("a"), Value::list(vec![Value::int(9)])]),
        ]);

        let mut receiver = original.clone();
        let mut items = call_method_on_value(&mut receiver, "items", &[], 5).unwrap();
        assert_eq!(items, expected);
        assert_eq!(receiver, original, "items() must not mutate the map");

        // Fresh outer and pair identities on every call.
        let second = call_method_on_value(&mut receiver, "items", &[], 5).unwrap();
        assert_eq!(second, expected);
        match (&items, &second) {
            (Value::List(a), Value::List(b)) => {
                assert!(!Rc::ptr_eq(a, b), "outer lists must be fresh per call");
                let (Value::List(pa), Value::List(pb)) = (&a[0], &b[0]) else { panic!("pair must be a list") };
                assert!(!Rc::ptr_eq(pa, pb), "pair lists must be fresh per call");
            }
            _ => panic!("items() must return a list"),
        }

        // Mutating a returned pair in place (append through the pair
        // held by the outer list) changes only that returned list.
        {
            let outer = items.make_list_mut().unwrap();
            let pair = &mut outer[0];
            call_method_on_value(pair, "append", &[Value::str("extra")], 5).unwrap();
        }
        let mut mutated_expected = expected.clone();
        mutated_expected.make_list_mut().unwrap()[0]
            .make_list_mut().unwrap().push(Value::str("extra"));
        assert_eq!(items, mutated_expected, "returned pair stays independently mutable");
        assert_eq!(receiver, original, "mutating a returned pair must not mutate the map");
        assert_eq!(
            call_method_on_value(&mut receiver, "items", &[], 5).unwrap(),
            expected,
            "mutating a returned pair must not affect a later items() call"
        );

        // Mutating an extracted pair clone (COW) also leaves the map,
        // the sibling pairs, and later calls untouched.
        let mut pair_clone = items.list_items().unwrap()[1].clone();
        pair_clone.make_list_mut().unwrap()[0] = Value::str("changed");
        assert_eq!(pair_clone, Value::list(vec![Value::str("changed"), Value::str("one")]));
        assert_eq!(receiver, original);
        assert_eq!(call_method_on_value(&mut receiver, "items", &[], 5).unwrap(), expected);

        // Empty map returns an empty list.
        let mut empty = Value::map(vec![]).unwrap();
        assert_eq!(call_method_on_value(&mut empty, "items", &[], 5).unwrap(), Value::list(vec![]));

        // Arity error stays exact.
        let e = call_method_on_value(&mut receiver, "items", &[Value::int(1)], 7).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("arity", "items() expects 0 argument(s), got 1", 7));
        assert_eq!(receiver, original, "failed items() must not mutate the map");
    }
}
