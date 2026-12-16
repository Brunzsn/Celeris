use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{arity, compare_values, expect_number, to_byte, to_i64};
use levitas_core::value::{Number, Value};
use levitas_core::host::{ProcessStdio, ScriptStdio};
use std::cmp::Ordering;
use std::sync::OnceLock;
use std::time::Instant;

pub fn is_builtin(name: &str) -> bool {
    builtin_static(name).is_some()
}

/// Validated arithmetic-sequence shape produced by `range()` and used by
/// the VM's counted range-loop fast path. Validation and error text match
/// the `range` builtin exactly (SPEC §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeSpec {
    pub start: i64,
    pub step: i64,
    pub count: usize,
}

pub fn range_spec(args: &[Value], line: usize) -> IResult<RangeSpec> {
    arity("range()", args, &[1, 2, 3], line)?;
    let first = to_i64(&args[0], line, "range() argument")?;
    let (start, stop, step) = match args.len() {
        1 => (0, first, 1),
        2 => {
            let second = to_i64(&args[1], line, "range() argument")?;
            (first, second, 1)
        }
        _ => {
            let second = to_i64(&args[1], line, "range() argument")?;
            let third = to_i64(&args[2], line, "range() argument")?;
            (first, second, third)
        }
    };
    if step == 0 {
        return Err(err_kind(line, "value", "range() step must not be zero"));
    }
    if (step > 0 && start >= stop) || (step < 0 && start <= stop) {
        return Ok(RangeSpec { start, step, count: 0 });
    }
    // Overflow-safe count in i128: ceil(|stop - start| / |step|).
    let diff = (stop as i128 - start as i128).unsigned_abs();
    let step_abs = (step as i128).unsigned_abs();
    let count = (diff + step_abs - 1) / step_abs;
    if count > 10_000_000 {
        return Err(err_kind(line, "value", "range() is too large"));
    }
    Ok(RangeSpec { start, step, count: count as usize })
}

/// Static builtin name lookup (interned builtin values used by bytecode).
pub fn builtin_static(name: &str) -> Option<&'static str> {
    Some(match name {
        "print" => "print",
        "length" => "length",
        "type" => "type",
        "string" => "string",
        "bytes" => "bytes",
        "integer" => "integer",
        "float" => "float",
        "boolean" => "boolean",
        "enumerate" => "enumerate",
        "range" => "range",
        "input" => "input",
        "args" => "args",
        "now" => "now",
        "abs" => "abs",
        "min" => "min",
        "max" => "max",
        "exit" => "exit",
        _ => return None,
    })
}

pub fn call_builtin(name: &str, args: &[Value], line: usize, script_args: &[String]) -> IResult<Value> {
    let mut stdio = ProcessStdio::new();
    call_builtin_with_stdio(name, args, line, script_args, &mut stdio)
}

/// Like 'call_builtin', but 'print'/'input' use the supplied standard I/O
/// handles instead of the process stdin/stdout (SPEC 10.6 embedding).
pub fn call_builtin_with_stdio(name: &str, args: &[Value], line: usize, script_args: &[String], stdio: &mut dyn ScriptStdio) -> IResult<Value> {
    match name {
        "print" => {
            let parts: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
            let mut text = parts.join(" ");
            text.push('\n');
            stdio.write(&text).map_err(|e| err_kind(line, "io", format!("print() failed: {}", e)))?;
            stdio.flush().map_err(|e| err_kind(line, "io", format!("print() failed: {}", e)))?;
            Ok(Value::None)
        }
        "length" => {
            arity("length()", args, &[1], line)?;
            let n = match &args[0] {
                Value::Str(s) => s.chars().count(),
                Value::Bytes(data) => data.len(),
                Value::List(items) => items.len(),
                Value::Map(pairs) => pairs.len(),
                other => return Err(err_kind(line, "type", format!("length() of {} (type {})", other.repr(), other.type_name()))),
            };
            Ok(Value::int(n as i64))
        }
        "type" => { arity("type()", args, &[1], line)?; Ok(args[0].type_name_value()) }
        "string" => { arity("string()", args, &[1], line)?; Ok(Value::str(format!("{}", args[0]))) }
        "bytes" => {
            arity("bytes()", args, &[1], line)?;
            match &args[0] {
                Value::Str(s) => Ok(Value::bytes(s.as_bytes().to_vec())),
                Value::List(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items.iter() { out.push(to_byte(item, line)?); }
                    Ok(Value::bytes(out))
                }
                Value::Bytes(_) => Ok(args[0].clone()),
                other => Err(err_kind(line, "type", format!("cannot convert {} to bytes", other.type_name()))),
            }
        }
        "boolean" => { arity("boolean()", args, &[1], line)?; Ok(Value::Bool(args[0].truthy())) }
        "integer" => { arity("integer()", args, &[1], line)?; Ok(Value::int(to_int(&args[0], line)?)) }
        "float" => { arity("float()", args, &[1], line)?; Ok(Value::float(to_float(&args[0], line)?)) }
        "abs" => {
            arity("abs()", args, &[1], line)?;
            match expect_number(&args[0], line, "abs() argument")? {
                Number::Int(i) => i.checked_abs().map(Value::int).ok_or_else(|| err_kind(line, "value", "integer overflow")),
                Number::Float(f) => Ok(Value::float(f.abs())),
            }
        }
        "min" | "max" => {
            if args.is_empty() { return Err(err_kind(line, "arity", format!("{}() expects at least 1 argument, got 0", name))); }
            let mut best = args[0].clone();
            for cand in &args[1..] {
                let ord = compare_values(cand, &best, line)?;
                if (name == "min" && ord == Ordering::Less) || (name == "max" && ord == Ordering::Greater) { best = cand.clone(); }
            }
            Ok(best)
        }
        "enumerate" => {
            arity("enumerate()", args, &[1], line)?;
            // Iterate the source directly into a pre-sized outer Vec: no
            // intermediate items Vec and no clone of a list source. The
            // per-pair lists (Vec buffer + Rc box) -- and, for strings,
            // each one-char Value::str (String buffer + Rc box) -- are
            // inherent to the returned representation.
            let out: Vec<Value> = match &args[0] {
                Value::List(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (i, v) in items.iter().enumerate() {
                        out.push(Value::list(vec![Value::int(i as i64), v.clone()]));
                    }
                    out
                }
                Value::Str(s) => {
                    let mut out = Vec::with_capacity(s.chars().count());
                    for (i, (start, c)) in s.char_indices().enumerate() {
                        let end = start + c.len_utf8();
                        out.push(Value::list(vec![Value::int(i as i64), Value::str(&s[start..end])]));
                    }
                    out
                }
                Value::Bytes(data) => {
                    let mut out = Vec::with_capacity(data.len());
                    for (i, b) in data.iter().enumerate() {
                        out.push(Value::list(vec![Value::int(i as i64), Value::int(i64::from(*b))]));
                    }
                    out
                }
                Value::Map(pairs) => {
                    let mut out = Vec::with_capacity(pairs.len());
                    for (i, (k, _)) in pairs.iter().enumerate() {
                        out.push(Value::list(vec![Value::int(i as i64), k.clone()]));
                    }
                    out
                }
                other => return Err(err_kind(line, "type", format!("enumerate() expects a list, string, map or bytes, got {}", other.type_name()))),
            };
            Ok(Value::list(out))
        }
        "range" => {
            let spec = range_spec(args, line)?;
            if spec.count == 0 {
                return Ok(Value::list(vec![]));
            }
            let mut out = Vec::with_capacity(spec.count);
            let mut cur = spec.start as i128;
            for _ in 0..spec.count {
                out.push(Value::int(cur as i64));
                cur += spec.step as i128;
            }
            Ok(Value::list(out))
        }
        "input" => {
            arity("input()", args, &[0, 1], line)?;
            if let Some(prompt) = args.first() {
                let text = format!("{}", prompt);
                stdio.write(&text).map_err(|e| err_kind(line, "io", format!("input() failed: {}", e)))?;
                stdio.flush().map_err(|e| err_kind(line, "io", format!("input() failed: {}", e)))?;
            }
            let mut buf = String::new();
            match stdio.read_line(&mut buf) {
                Ok(_) => Ok(Value::str(buf.trim_end_matches(['\n', '\r']).to_string())),
                Err(e) => Err(err_kind(line, "io", format!("input() failed: {}", e))),
            }
        }
        "now" => { arity("now()", args, &[0], line)?; Ok(Value::float(now_ms())) }
        "args" => { arity("args()", args, &[0], line)?; Ok(Value::list(script_args.iter().cloned().map(Value::str).collect())) }
        "exit" => {
            arity("exit()", args, &[0, 1], line)?;
            let code = if args.is_empty() { 0 } else { to_i64(&args[0], line, "exit() argument")? as i32 };
            std::process::exit(code);
        }
        _ => Err(err_kind(line, "value", format!("unknown builtin '{}'", name))),
    }
}

fn now_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

fn trunc_to_i64(f: f64) -> Option<i64> {
    if !f.is_finite() { return None; }
    let t = f.trunc();
    if t >= -9223372036854775808.0 && t < 9223372036854775808.0 { Some(t as i64) } else { None }
}

fn to_int(value: &Value, line: usize) -> IResult<i64> {
    match value {
        Value::Number(Number::Int(i)) => Ok(*i),
        Value::Number(Number::Float(f)) => trunc_to_i64(*f).ok_or_else(|| err_kind(line, "value", "cannot convert number to integer")),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Str(s) => {
            let trimmed = s.trim();
            if let Ok(i) = trimmed.parse::<i64>() { return Ok(i); }
            match trimmed.parse::<f64>() {
                Ok(n) => trunc_to_i64(n).ok_or_else(|| err_kind(line, "value", format!("invalid integer: {:?}", &**s))),
                Err(_) => Err(err_kind(line, "value", format!("invalid integer: {:?}", &**s))),
            }
        }
        other => Err(err_kind(line, "type", format!("cannot convert {} to integer", other.type_name()))),
    }
}

fn to_float(value: &Value, line: usize) -> IResult<f64> {
    match value {
        Value::Number(n) => Ok(n.as_f64()),
        Value::Bool(b) => Ok(f64::from(*b as u8)),
        Value::Str(s) => match s.trim().parse::<f64>() {
            Ok(n) => Ok(n),
            Err(_) => Err(err_kind(line, "value", format!("invalid float: {:?}", &**s))),
        },
        other => Err(err_kind(line, "type", format!("cannot convert {} to float", other.type_name()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Value { Value::task(1) }
    fn channel() -> Value { Value::channel(1) }

    #[test]
    fn type_builtin_every_variant_exact_strings() {
        use levitas_core::host::{Arity, HostContext, HostType, NativeFnVal, NativeResult};
        use levitas_core::value::{
            EnumTypeVal, EnumVal, EnumVariantVal, ModuleVal, RecordTypeVal, RecordVal,
            VmFunctionVal,
        };
        use std::rc::Rc;

        fn dummy_native(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
            Ok(Value::None)
        }

        let record_type = Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()]));
        let enum_type = Rc::new(EnumTypeVal::new(
            "Color",
            vec![EnumVariantVal::new("Red", vec![])],
        ));
        let cases: Vec<(Value, &str)> = vec![
            (Value::None, "none"),
            (Value::Bool(false), "bool"),
            (Value::int(3), "number"),
            (Value::float(3.5), "number"),
            (Value::str("s"), "string"),
            (Value::bytes(vec![9]), "bytes"),
            (Value::list(vec![Value::int(1)]), "list"),
            (Value::map(vec![(Value::int(1), Value::int(2))]).unwrap(), "map"),
            (
                Value::VmFunction(Rc::new(VmFunctionVal {
                    name: None,
                    proto_id: 0,
                    captures: Rc::from(vec![]),
                    module_id: 0,
                    module_identity: None,
                    interpreter_id: 0,
                })),
                "function",
            ),
            (
                Value::NativeFunction(Rc::new(NativeFnVal::new_sync(
                    "m",
                    "f",
                    Arity::exact(0),
                    dummy_native,
                    0,
                ))),
                "function",
            ),
            (Value::Builtin("print".to_string()), "function"),
            (Value::BuiltinRef("print"), "function"),
            (HostType::<i64>::new("thing").wrap(7).unwrap(), "host"),
            (Value::cell(Value::int(1)), "cell"),
            (task(), "task"),
            (channel(), "channel"),
            (
                Value::Module(Rc::new(ModuleVal {
                    id: 0,
                    display: "m".to_string(),
                    identity: "file:m".to_string(),
                    interpreter_id: 0,
                })),
                "module",
            ),
            (Value::error("kind", "msg"), "error"),
            (Value::EnumType(enum_type.clone()), "type"),
            (Value::RecordType(record_type.clone()), "type"),
            (
                Value::Record(Rc::new(RecordVal {
                    typ: record_type,
                    fields: vec![Value::int(1)],
                })),
                "Point",
            ),
            (
                Value::EnumValue(Rc::new(EnumVal::new(enum_type, "Red", vec![]))),
                "Color",
            ),
        ];
        for (value, expected) in &cases {
            assert_eq!(
                call_builtin("type", std::slice::from_ref(value), 1, &[]).unwrap(),
                Value::str(*expected),
                "type() for {value:?}"
            );
        }
        // Arity error path is unchanged.
        let err = call_builtin("type", &[], 7, &[]).unwrap_err();
        assert_eq!(err.kind, "arity");
        assert_eq!(err.line, 7);
    }

    #[test]
    fn task_and_channel_builtins() {
        assert_eq!(call_builtin("type", &[task()], 1, &[]).unwrap(), Value::str("task"));
        assert_eq!(call_builtin("type", &[channel()], 1, &[]).unwrap(), Value::str("channel"));
        assert_eq!(call_builtin("string", &[task()], 1, &[]).unwrap(), Value::str("<task>"));
        assert_eq!(call_builtin("string", &[channel()], 1, &[]).unwrap(), Value::str("<channel>"));
        assert_eq!(call_builtin("boolean", &[task()], 1, &[]).unwrap(), Value::Bool(true));
        assert_eq!(call_builtin("boolean", &[channel()], 1, &[]).unwrap(), Value::Bool(true));
        let e = call_builtin("length", &[task()], 1, &[]).unwrap_err();
        assert_eq!((e.kind.as_str(), e.msg.as_str()), ("type", "length() of <task> (type task)"));
        let e = call_builtin("length", &[channel()], 1, &[]).unwrap_err();
        assert_eq!((e.kind.as_str(), e.msg.as_str()), ("type", "length() of <channel> (type channel)"));
        let e = call_builtin("integer", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "cannot convert task to integer");
        let e = call_builtin("float", &[channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "cannot convert channel to float");
        let e = call_builtin("bytes", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "cannot convert task to bytes");
        let e = call_builtin("abs", &[channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "abs() argument must be a number, got channel");
        let e = call_builtin("enumerate", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "enumerate() expects a list, string, map or bytes, got task");
        let e = call_builtin("min", &[task(), Value::int(1)], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "cannot compare number and task");
        let e = call_builtin("max", &[Value::int(1), channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg, "cannot compare channel and number");
    }
}

