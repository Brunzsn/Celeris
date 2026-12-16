use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{arity, compare_values, expect_number, to_byte, to_i64};
use levitas_core::value::{Number, Value};
use levitas_core::host::{ProcessStdio, ScriptStdio};
use std::cmp::Ordering;
use std::fmt::Write as _;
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
            // One output buffer, each argument written through Display
            // directly into it (#90): no per-argument temporary Strings
            // and no join buffer. The single write+flush below (and its
            // error mapping) is exactly the former behaviour, as are the
            // single-space separators and trailing newline. The capacity
            // is only an estimate; it never affects the bytes written.
            let capacity = args
                .iter()
                .fold(1usize, |acc, a| acc.saturating_add(display_capacity_estimate(a)))
                .saturating_add(args.len().saturating_sub(1));
            let mut text = String::with_capacity(capacity);
            for (i, a) in args.iter().enumerate() {
                if i > 0 { text.push(' '); }
                let _ = write!(&mut text, "{}", a);
            }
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
        "string" => {
            arity("string()", args, &[1], line)?;
            // A string argument's Display form is its raw content, so the
            // clone below is the identity result with no allocation at
            // all (#90). Every other kind builds exactly one String by
            // writing Display straight into it -- numbers never pass
            // through a format_number temporary, and containers reuse the
            // single-pass repr writer (#64) into this same buffer. The
            // Rc<String> box inside Value::str is the only other
            // allocation; the capacity estimate only avoids growth.
            if matches!(args[0], Value::Str(_)) {
                Ok(args[0].clone())
            } else {
                let mut out = String::with_capacity(display_capacity_estimate(&args[0]));
                let _ = write!(&mut out, "{}", args[0]);
                Ok(Value::str(out))
            }
        }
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
                // One buffer written through Display directly (#90), then
                // the same single write+flush as before (no newline added).
                let mut text = String::with_capacity(display_capacity_estimate(prompt));
                let _ = write!(&mut text, "{}", prompt);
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

/// Capacity estimate for one `Display` rendering of `value`, used only to
/// pre-size the single output buffers in `string()`/`print()`/`input()` (#90). It
/// never affects output bytes: under-estimates (for example very long
/// float spellings or escape-heavy nested strings) simply grow the buffer
/// amortized. Container estimates walk the value once counting lengths;
/// they deliberately do not render anything (in particular they never call
/// `Host` display, which could allocate).
fn display_capacity_estimate(value: &Value) -> usize {
    display_capacity_estimate_at(value, 0)
}

fn display_capacity_estimate_at(value: &Value, depth: usize) -> usize {
    // Beyond a modest nesting depth the estimate stops descending and
    // returns a flat allowance: the repr writer itself is iterative, so
    // estimating must not become the one recursive walk on pathological
    // values. Under-estimating here only means amortized buffer growth.
    if depth >= 64 { return 32; }
    match value {
        Value::None => 4,
        Value::Bool(b) => if *b { 4 } else { 5 },
        Value::Number(Number::Int(_)) => 20,
        Value::Number(Number::Float(_)) => 32,
        Value::Str(s) => s.len(),
        Value::Bytes(data) => data.len().saturating_mul(4).saturating_add(3),
        Value::List(items) => items.iter().fold(2usize, |acc, item| {
            acc.saturating_add(display_capacity_estimate_at(item, depth + 1)).saturating_add(2)
        }),
        Value::Map(pairs) => pairs.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(display_capacity_estimate_at(k, depth + 1))
                .saturating_add(display_capacity_estimate_at(v, depth + 1))
                .saturating_add(4)
        }),
        Value::Record(rec) => {
            let zipped = rec.typ.fields().len().min(rec.fields.len());
            (0..zipped).fold(rec.typ.name().len().saturating_add(5), |acc, i| {
                acc.saturating_add(rec.typ.fields()[i].len())
                    .saturating_add(display_capacity_estimate_at(&rec.fields[i], depth + 1))
                    .saturating_add(4)
            })
        }
        Value::EnumValue(v) => v.fields().iter().fold(
            v.enum_type().name().len().saturating_add(v.variant().len()).saturating_add(5),
            |acc, (name, field)| {
                acc.saturating_add(name.len())
                    .saturating_add(display_capacity_estimate_at(field, depth + 1))
                    .saturating_add(4)
            },
        ),
        Value::RecordType(typ) => typ.name().len().saturating_add(10),
        Value::EnumType(typ) => typ.name().len().saturating_add(8),
        Value::VmFunction(func) => match &func.name {
            Some(name) => name.len().saturating_add(6),
            None => 11,
        },
        Value::NativeFunction(_) | Value::Host(_) => 32,
        Value::Builtin(name) => name.len().saturating_add(12),
        Value::BuiltinRef(name) => name.len().saturating_add(12),
        Value::Module(m) => m.display.len().saturating_add(10),
        Value::Error(payload) => payload.message.len(),
        Value::Cell(_) => 6,
        Value::Task(_) => 6,
        Value::Channel(_) => 9,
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
    use levitas_core::host::ScriptStdio;
    use levitas_core::value::{EnumTypeVal, EnumVal, EnumVariantVal, RecordTypeVal, RecordVal};
    use std::rc::Rc;

    fn task() -> Value { Value::task(1) }
    fn channel() -> Value { Value::channel(1) }

    struct CapturingStdio {
        writes: Vec<String>,
        flushes: usize,
        fail_write: bool,
    }

    impl ScriptStdio for CapturingStdio {
        fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> { Ok(0) }
        fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
            if self.fail_write {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom"));
            }
            self.writes.push(text.to_string());
            Ok(())
        }
        fn flush(&mut self) -> Result<(), std::io::Error> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn type_builtin_every_variant_exact_strings() {
        use levitas_core::host::{Arity, HostContext, HostType, NativeFnVal, NativeResult};
        use levitas_core::value::{
            Captures, EnumTypeVal, EnumVal, EnumVariantVal, ModuleVal, RecordTypeVal, RecordVal,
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
                    captures: Captures::Empty,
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

    #[test]
    fn string_builtin_all_kinds_exact() {
        let s = |v: &Value| call_builtin("string", &[v.clone()], 1, &[]).unwrap();
        // Strings: raw content identity (no quoting); the result shares
        // the very same Rc<String> allocation (#90 shortcut).
        let shared = Value::str("h\u{e9}llo");
        let result = s(&shared);
        assert_eq!(result, Value::str("h\u{e9}llo"));
        match (&result, &shared) {
            (Value::Str(a), Value::Str(b)) => assert!(Rc::ptr_eq(a, b)),
            _ => panic!("string(str) must return the str value"),
        }
        assert_eq!(s(&Value::str("")), Value::str(""));
        assert_eq!(s(&Value::str("a\"b")), Value::str("a\"b"));
        // Numbers: the direct writer's bytes (no trailing .0, -0.0 -> 0,
        // full decimal digits at large/small magnitudes, Rust inf/NaN).
        assert_eq!(s(&Value::int(1234567)), Value::str("1234567"));
        assert_eq!(s(&Value::int(i64::MAX)), Value::str("9223372036854775807"));
        assert_eq!(s(&Value::int(i64::MIN)), Value::str("-9223372036854775808"));
        assert_eq!(s(&Value::float(1.0)), Value::str("1"));
        assert_eq!(s(&Value::float(-0.0)), Value::str("0"));
        assert_eq!(s(&Value::float(0.1)), Value::str("0.1"));
        assert_eq!(s(&Value::float(1e20)), Value::str("100000000000000000000"));
        assert_eq!(s(&Value::float(1e-7)), Value::str("0.0000001"));
        assert_eq!(s(&Value::float(f64::INFINITY)), Value::str("inf"));
        assert_eq!(s(&Value::float(f64::NEG_INFINITY)), Value::str("-inf"));
        assert_eq!(s(&Value::float(f64::NAN)), Value::str("NaN"));
        // Bool/none/bytes Display forms.
        assert_eq!(s(&Value::Bool(true)), Value::str("true"));
        assert_eq!(s(&Value::Bool(false)), Value::str("false"));
        assert_eq!(s(&Value::None), Value::str("none"));
        assert_eq!(s(&Value::bytes(b"ab".to_vec())), Value::str("b\"ab\""));
        // Containers: string() uses Display, which for list/map/record
        // is the single-pass repr form (strings inside are quoted).
        let list = Value::list(vec![Value::int(1), Value::str("a"), Value::None, Value::Bool(true), Value::float(1.5)]);
        assert_eq!(s(&list), Value::str("[1, \"a\", none, true, 1.5]"));
        let map = Value::map(vec![(Value::str("k"), Value::list(vec![Value::int(1), Value::int(2)]))]).unwrap();
        assert_eq!(s(&map), Value::str("{\"k\": [1, 2]}"));
        let record = Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal::new("Point", vec!["x".to_string(), "y".to_string()])),
            fields: vec![Value::int(1), Value::int(2)],
        }));
        assert_eq!(s(&record), Value::str("Point { x: 1, y: 2 }"));
        let enum_type = Rc::new(EnumTypeVal::new("Expr", vec![EnumVariantVal::new("Num", vec!["value".to_string()]), EnumVariantVal::new("Unit", vec![])]));
        let enum_with_fields = Value::EnumValue(Rc::new(EnumVal::new(enum_type.clone(), "Num", vec![("value".to_string(), Value::int(5))])));
        assert_eq!(s(&enum_with_fields), Value::str("Expr.Num { value: 5 }"));
        let enum_unit = Value::EnumValue(Rc::new(EnumVal::new(enum_type, "Unit", vec![])));
        assert_eq!(s(&enum_unit), Value::str("Expr.Unit"));
    }

    #[test]
    fn print_writes_one_exact_line_and_flushes_once() {
        let mut stdio = CapturingStdio { writes: Vec::new(), flushes: 0, fail_write: false };
        let args = [
            Value::int(1),
            Value::str("a"),
            Value::Bool(true),
            Value::float(1.0),
            Value::list(vec![Value::int(1), Value::int(2)]),
        ];
        let result = call_builtin_with_stdio("print", &args, 7, &[], &mut stdio).unwrap();
        assert_eq!(result, Value::None);
        assert_eq!(stdio.writes, vec!["1 a true 1 [1, 2]\n".to_string()]);
        assert_eq!(stdio.flushes, 1);
        // Zero arguments: exactly the newline, still one write + flush.
        let result = call_builtin_with_stdio("print", &[], 7, &[], &mut stdio).unwrap();
        assert_eq!(result, Value::None);
        assert_eq!(stdio.writes, vec!["1 a true 1 [1, 2]\n".to_string(), "\n".to_string()]);
        assert_eq!(stdio.flushes, 2);
        // A failing write keeps the former io error mapping and never
        // reaches the flush.
        stdio.fail_write = true;
        let e = call_builtin_with_stdio("print", &[Value::int(1)], 7, &[], &mut stdio).unwrap_err();
        assert_eq!((e.kind.as_str(), e.msg.as_str()), ("io", "print() failed: boom"));
        assert_eq!(stdio.flushes, 2);
    }

    #[test]
    fn input_prompt_writes_exact_display_once() {
        let mut stdio = CapturingStdio { writes: Vec::new(), flushes: 0, fail_write: false };
        let result = call_builtin_with_stdio("input", &[Value::list(vec![Value::int(1), Value::str("a")])], 3, &[], &mut stdio).unwrap();
        assert_eq!(result, Value::str(""));
        assert_eq!(stdio.writes, vec!["[1, \"a\"]".to_string()]);
        assert_eq!(stdio.flushes, 1);
    }
}

