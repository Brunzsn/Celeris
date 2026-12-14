use celeris_core::error::{err_kind, IResult};
use celeris_core::ops::{arity, compare_values, expect_number, to_byte, to_i64};
use celeris_core::value::Value;
use std::cmp::Ordering;
use std::sync::OnceLock;
use std::time::Instant;

pub fn is_builtin(name: &str) -> bool {
    matches!(name, "print" | "length" | "type" | "string" | "bytes" | "integer" | "float" | "boolean" | "enumerate" | "range" | "input" | "args" | "now" | "abs" | "min" | "max" | "exit")
}

pub fn call_builtin(name: &str, args: &[Value], line: usize, script_args: &[String]) -> IResult<Value> {
    match name {
        "print" => {
            let parts: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
            println!("{}", parts.join(" "));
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
            Ok(Value::Number(n as f64))
        }
        "type" => { arity("type()", args, &[1], line)?; Ok(Value::str(args[0].type_name())) }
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
        "integer" => { arity("integer()", args, &[1], line)?; Ok(Value::Number(to_int(&args[0], line)? as f64)) }
        "float" => { arity("float()", args, &[1], line)?; Ok(Value::Number(to_float(&args[0], line)?)) }
        "abs" => { arity("abs()", args, &[1], line)?; Ok(Value::Number(expect_number(&args[0], line, "abs() argument")?.abs())) }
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
            let items: Vec<Value> = match &args[0] {
                Value::List(items) => (**items).clone(),
                Value::Str(s) => s.chars().map(|c| Value::str(c.to_string())).collect(),
                Value::Bytes(data) => data.iter().map(|b| Value::Number(f64::from(*b))).collect(),
                Value::Map(pairs) => pairs.iter().map(|(k, _)| k.clone()).collect(),
                other => return Err(err_kind(line, "type", format!("enumerate() expects a list, string, map or bytes, got {}", other.type_name()))),
            };
            Ok(Value::list(items.into_iter().enumerate().map(|(i, v)| Value::list(vec![Value::Number(i as f64), v])).collect()))
        }
        "range" => {
            arity("range()", args, &[1, 2, 3], line)?;
            let nums: Vec<i64> = args.iter().map(|a| to_i64(a, line, "range() argument")).collect::<Result<_, _>>()?;
            let (start, stop, step) = match nums.len() { 1 => (0, nums[0], 1), 2 => (nums[0], nums[1], 1), _ => (nums[0], nums[1], nums[2]) };
            if step == 0 { return Err(err_kind(line, "value", "range() step must not be zero")); }
            if (stop - start).saturating_mul(step) < 0 { return Ok(Value::list(vec![])); }
            let estimate = ((stop - start) / step).abs();
            if estimate > 10_000_000 { return Err(err_kind(line, "value", "range() is too large")); }
            let mut out = Vec::new();
            let mut i = start;
            while (step > 0 && i < stop) || (step < 0 && i > stop) { out.push(Value::Number(i as f64)); i += step; }
            Ok(Value::list(out))
        }
        "input" => {
            arity("input()", args, &[0, 1], line)?;
            if let Some(prompt) = args.first() {
                print!("{}", prompt);
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
            let mut buf = String::new();
            match std::io::stdin().read_line(&mut buf) {
                Ok(_) => Ok(Value::str(buf.trim_end_matches(['\n', '\r']).to_string())),
                Err(e) => Err(err_kind(line, "io", format!("input() failed: {}", e))),
            }
        }
        "now" => { arity("now()", args, &[0], line)?; Ok(Value::Number(now_ms())) }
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

fn to_int(value: &Value, line: usize) -> IResult<i64> {
    match value {
        Value::Number(n) if n.is_finite() => Ok(n.trunc() as i64),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Str(s) => {
            let trimmed = s.trim();
            match trimmed.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(n.trunc() as i64),
                _ => Err(err_kind(line, "value", format!("invalid integer: {:?}", &**s))),
            }
        }
        other => Err(err_kind(line, "type", format!("cannot convert {} to integer", other.type_name()))),
    }
}

fn to_float(value: &Value, line: usize) -> IResult<f64> {
    match value {
        Value::Number(n) => Ok(*n),
        Value::Bool(b) => Ok(f64::from(*b as u8)),
        Value::Str(s) => match s.trim().parse::<f64>() {
            Ok(n) => Ok(n),
            Err(_) => Err(err_kind(line, "value", format!("invalid float: {:?}", &**s))),
        },
        other => Err(err_kind(line, "type", format!("cannot convert {} to float", other.type_name()))),
    }
}
