use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{arity, compare_values, expect_number, to_byte, to_i64};
use levitas_core::value::{Number, Value};
use levitas_core::host::{ProcessStdio, ScriptStdio};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::rc::Rc;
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

/// Bounds for the shared `range()` template cache (#105).
///
/// At most 32 distinct sequences are retained, covering the handful
/// of shapes a script typically re-requests in a loop (the measured
/// bench shapes are a single 512-element and a single 256-element
/// sequence). Total retained elements are capped at 1,000,000
/// `Value`s (24 bytes each, so at most ~24 MiB per thread, and that
/// ceiling is reached only if a script actually requested that many
/// elements across <=32 distinct cached sequences). A single
/// sequence larger than 65,536 elements (1.5 MiB) is never cached:
/// templates exist for the common small sizes, and capping the
/// entry size also caps the one-off COW clone a mutate-after-
/// `range()` pays (see `range_list`). Larger sequences fall back
/// to a fresh unique list on every call, exactly as before this
/// cache existed, so they never regress.
const RANGE_CACHE_MAX_ENTRIES: usize = 32;
const RANGE_CACHE_MAX_TOTAL_ELEMENTS: usize = 1_000_000;
const RANGE_CACHE_MAX_ENTRY_ELEMENTS: usize = 65_536;

/// FIFO-bounded cache of immutable `range()` templates, keyed by the
/// validated `RangeSpec`. Two specs with the same `(start, step,
/// count)` produce the identical sequence, so the key is complete;
/// all empty sequences share one normalized key (see `range_list`).
struct RangeCache {
    entries: Vec<(RangeSpec, Rc<Vec<Value>>)>, // front is oldest
    total_elements: usize,
}

thread_local! {
    // Shared immutable `range()` templates (#105). Thread-local
    // because the builtin entry point receives only `(args, line)`
    // -- there is no interpreter handle to own the cache -- and
    // because the cached `Rc<Vec<Value>>` payloads are not `Send`
    // (`Value` is `Rc`-based, not `Send`/`Sync`): a cached clone is
    // only ever produced and consumed on the thread that built it,
    // each thread lazily builds (and at thread exit drops) its own
    // copies, and `thread_local!` gives that lazy per-thread
    // initialization with no unsafe and no `Sync` bound. This is
    // the same justification as the static type-name intern cache
    // in `levitas_core::value` (#89). The entry `Vec` is created
    // with its full bounded capacity up front so cache hits and
    // the first insert of each bounded entry never grow it.
    static RANGE_TEMPLATE_CACHE: RefCell<RangeCache> = RefCell::new(RangeCache {
        entries: Vec::with_capacity(RANGE_CACHE_MAX_ENTRIES),
        total_elements: 0,
    });
}

/// Build the list value for a validated `RangeSpec` (#105).
///
/// A cache hit returns a clone of the cached template's `Rc` -- a
/// refcount bump, zero allocations. A miss builds the exact
/// sequence the former per-call materialization built, caches it
/// (subject to the bounds above), and returns that same `Rc`.
///
/// Sharing is unobservable because every list mutation in the
/// language goes through the COW `make_list_mut` /
/// `make_list_mut_reserve` helpers (`core::value::cow_make_mut`):
/// those helpers mutate in place only when the `Rc` is uniquely
/// owned (`strong == 1 && weak == 0`, exactly `Rc::get_mut`'s
/// condition) and otherwise clone the buffer before mutating.
/// While a template is cached the cache itself holds a strong
/// `Rc`, so a returned template list is never uniquely owned and
/// any mutation clones first -- the cached template, and every
/// other list returned for the same spec, keep the original
/// contents, exactly as if `range()` had materialized a fresh
/// list per call. After a template is evicted, a caller still
/// holding the previous `Rc` may become its sole owner; mutating
/// it in place then is correct too, because no other alias --
/// cache or caller -- observes that buffer any more (the same
/// situation as an ordinary aliased list whose other aliases were
/// dropped). Template elements are plain integers by
/// construction, so dropping an evicted template runs no user
/// code and cannot reenter this cache.
///
/// The tradeoff is the mutate-after-`range()` pattern: instead
/// of mutating a unique list in place, the first mutation pays
/// one COW clone of the template (buffer + `Rc` box, with the
/// #96 spare capacity so the following growth does not
/// reallocate). Read-only reuse -- the measured
/// `length(range(...))` loop shapes -- pays nothing after the
/// first call for a spec.
fn range_list(spec: RangeSpec) -> Value {
    // Every empty sequence is the same list; normalize its key so
    // all count-0 shapes share one cached empty template (one `Rc`
    // box on the first ever call, a refcount bump thereafter).
    let key = if spec.count == 0 {
        RangeSpec { start: 0, step: 1, count: 0 }
    } else {
        spec
    };
    let hit = RANGE_TEMPLATE_CACHE.with(|cache| {
        cache
            .borrow()
            .entries
            .iter()
            .find(|(cached_key, _)| *cached_key == key)
            .map(|(_, template)| template.clone())
    });
    if let Some(template) = hit {
        return Value::List(template);
    }
    // Miss: materialize exactly as the former unbounded per-call
    // code did (exact capacity, i128 stepping, `i64` elements).
    let mut out = Vec::with_capacity(key.count);
    let mut cur = key.start as i128;
    for _ in 0..key.count {
        out.push(Value::int(cur as i64));
        cur += key.step as i128;
    }
    if key.count > RANGE_CACHE_MAX_ENTRY_ELEMENTS {
        // Too large to retain: return the fresh unique list
        // uncached, exactly as before the cache existed.
        return Value::list(out);
    }
    let template = Rc::new(out);
    let _ = RANGE_TEMPLATE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        // No user code can run during the build above, so no other
        // insert can have raced this key in; recheck defensively
        // anyway so the cache can never hold a duplicate key.
        if let Some((_, cached)) = cache.entries.iter().find(|(k, _)| *k == key) {
            return cached.clone();
        }
        // Evict oldest-first (FIFO) until both bounds hold with
        // the new entry included. `key.count` is at most
        // RANGE_CACHE_MAX_ENTRY_ELEMENTS, itself at most
        // RANGE_CACHE_MAX_TOTAL_ELEMENTS, so an empty cache
        // always has room and
        // this loop terminates. At the 32-entry bound,
        // `Vec::remove(0)` shifts at most 31 entries -- trivial.
        while cache.entries.len() >= RANGE_CACHE_MAX_ENTRIES
            || cache.total_elements + key.count > RANGE_CACHE_MAX_TOTAL_ELEMENTS
        {
            let (evicted_key, _) = cache.entries.remove(0);
            cache.total_elements -= evicted_key.count;
        }
        cache.total_elements += key.count;
        cache.entries.push((key, template.clone()));
        template.clone()
    });
    Value::List(template)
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
                Value::Str(s) => s.char_len(),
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
            // Rc<str> box inside Value::str_owned is the only other
            // allocation; the capacity estimate only avoids growth.
            if matches!(args[0], Value::Str(_)) {
                Ok(args[0].clone())
            } else {
                let mut out = String::with_capacity(display_capacity_estimate(&args[0]));
                let _ = write!(&mut out, "{}", args[0]);
                Ok(Value::str_owned(out))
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
            // per-pair lists (Vec buffer + Rc box) are inherent to the
            // returned representation. For strings, each one-char value
            // comes from Value::char_str (#146): ASCII chars clone the
            // bounded cached payload (no per-char allocation), while
            // non-ASCII chars allocate their one inline Rc<StrVal> box as before.
            let out: Vec<Value> = match &args[0] {
                Value::List(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (i, v) in items.iter().enumerate() {
                        out.push(Value::list(vec![Value::int(i as i64), v.clone()]));
                    }
                    out
                }
                Value::Str(s) => {
                    // Cached scalar count (#147): O(1) here, no rescan.
                    let mut out = Vec::with_capacity(s.char_len());
                    for (i, c) in s.chars().enumerate() {
                        out.push(Value::list(vec![Value::int(i as i64), Value::char_str(c)]));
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
            // Shared immutable templates with COW on mutation
            // (#105); see `range_list` for the bounds and the
            // mutation-safety argument. Validation and errors are
            // unchanged (`range_spec`).
            Ok(range_list(range_spec(args, line)?))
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
                Ok(_) => Ok(Value::str(buf.trim_end_matches(['\n', '\r']))),
                Err(e) => Err(err_kind(line, "io", format!("input() failed: {}", e))),
            }
        }
        "now" => { arity("now()", args, &[0], line)?; Ok(Value::float(now_ms())) }
        "args" => { arity("args()", args, &[0], line)?; Ok(Value::list(script_args.iter().map(|s| Value::str(s)).collect())) }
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
        Value::EnumValue(v) => v.iter_fields().fold(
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
        assert_eq!(err.kind(), "arity");
        assert_eq!(err.line(), 7);
    }

    #[test]
    fn length_builtin_uses_cached_scalar_counts() {
        // #147: builtin length() reads the payload's cached scalar
        // count (byte length for ASCII), exact for Unicode scalars.
        assert_eq!(call_builtin("length", &[Value::str("")], 1, &[]).unwrap(), Value::int(0));
        assert_eq!(call_builtin("length", &[Value::str("héllo")], 1, &[]).unwrap(), Value::int(5));
        assert_eq!(call_builtin("length", &[Value::str_owned("a".repeat(100))], 1, &[]).unwrap(), Value::int(100));
        assert_eq!(call_builtin("length", &[Value::str_owned("é".repeat(100))], 1, &[]).unwrap(), Value::int(100));
        assert_eq!(call_builtin("length", &[Value::str("e\u{301}x")], 1, &[]).unwrap(), Value::int(3));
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
        assert_eq!((e.kind(), e.msg()), ("type", "length() of <task> (type task)"));
        let e = call_builtin("length", &[channel()], 1, &[]).unwrap_err();
        assert_eq!((e.kind(), e.msg()), ("type", "length() of <channel> (type channel)"));
        let e = call_builtin("integer", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "cannot convert task to integer");
        let e = call_builtin("float", &[channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "cannot convert channel to float");
        let e = call_builtin("bytes", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "cannot convert task to bytes");
        let e = call_builtin("abs", &[channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "abs() argument must be a number, got channel");
        let e = call_builtin("enumerate", &[task()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "enumerate() expects a list, string, map or bytes, got task");
        let e = call_builtin("min", &[task(), Value::int(1)], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "cannot compare number and task");
        let e = call_builtin("max", &[Value::int(1), channel()], 1, &[]).unwrap_err();
        assert_eq!(e.msg(), "cannot compare channel and number");
    }

    #[test]
    fn string_builtin_all_kinds_exact() {
        let s = |v: &Value| call_builtin("string", &[v.clone()], 1, &[]).unwrap();
        // Strings: raw content identity (no quoting); the result shares
        // the very same Rc<str> allocation (#90 shortcut).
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
        assert_eq!((e.kind(), e.msg()), ("io", "print() failed: boom"));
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

    // #105: shared `range()` templates. Two results for the same
    // spec deliberately share one `Rc` while cached; every
    // mutation below must leave the other result and every later
    // `range()` result for that spec untouched (COW isolation).
    fn range_of(args: &[Value]) -> Value {
        call_builtin("range", args, 7, &[]).unwrap()
    }

    fn ints_of(value: &Value) -> Vec<i64> {
        value
            .list_items()
            .unwrap()
            .iter()
            .map(|item| match item {
                Value::Number(Number::Int(i)) => *i,
                other => panic!("range element must be an exact integer, got {}", other.repr()),
            })
            .collect()
    }

    fn list_rc_ptr(value: &Value) -> *const Vec<Value> {
        match value {
            Value::List(rc) => Rc::as_ptr(rc),
            other => panic!("expected list, got {}", other.type_name()),
        }
    }

    #[test]
    fn range_semantics_exact() {
        // One-, two- and three-argument forms, negative steps,
        // empty sequences and the exact i64 stepping.
        assert_eq!(ints_of(&range_of(&[Value::int(5)])), vec![0, 1, 2, 3, 4]);
        assert_eq!(ints_of(&range_of(&[Value::int(1)])), vec![0]);
        assert_eq!(ints_of(&range_of(&[Value::int(0)])), Vec::<i64>::new());
        assert_eq!(ints_of(&range_of(&[Value::int(-3)])), Vec::<i64>::new());
        assert_eq!(ints_of(&range_of(&[Value::int(2), Value::int(5)])), vec![2, 3, 4]);
        assert_eq!(ints_of(&range_of(&[Value::int(5), Value::int(5)])), Vec::<i64>::new());
        assert_eq!(ints_of(&range_of(&[Value::int(0), Value::int(10), Value::int(3)])), vec![0, 3, 6, 9]);
        assert_eq!(ints_of(&range_of(&[Value::int(5), Value::int(0), Value::int(-2)])), vec![5, 3, 1]);
        assert_eq!(ints_of(&range_of(&[Value::int(5), Value::int(5), Value::int(-1)])), Vec::<i64>::new());
        assert_eq!(ints_of(&range_of(&[Value::int(5), Value::int(0), Value::int(1)])), Vec::<i64>::new());
        // Whole-number float arguments are exact integers (SPEC
        // 5.7) and take the same path.
        assert_eq!(ints_of(&range_of(&[Value::float(3.0)])), vec![0, 1, 2]);
        // `type(range(...))` is still "list", equality is by
        // content, and repr is the ordinary list repr.
        let xs = range_of(&[Value::int(4)]);
        assert_eq!(xs.type_name(), "list");
        assert_eq!(xs.repr(), "[0, 1, 2, 3]");
        assert_eq!(xs, Value::list(vec![Value::int(0), Value::int(1), Value::int(2), Value::int(3)]));
        assert_eq!(range_of(&[Value::int(0)]).repr(), "[]");
        // Different argument forms computing the same validated
        // spec share the template (the cache key is the spec).
        assert_eq!(list_rc_ptr(&range_of(&[Value::int(5)])), list_rc_ptr(&range_of(&[Value::int(0), Value::int(5)])));
        assert_eq!(list_rc_ptr(&range_of(&[Value::int(5)])), list_rc_ptr(&range_of(&[Value::int(0), Value::int(5), Value::int(1)])));
        // Every empty shape shares the one normalized empty
        // template.
        let empty = list_rc_ptr(&range_of(&[Value::int(0)]));
        assert_eq!(empty, list_rc_ptr(&range_of(&[Value::int(9), Value::int(9)])));
        assert_eq!(empty, list_rc_ptr(&range_of(&[Value::int(0), Value::int(5), Value::int(-1)])));
        assert_eq!(empty, list_rc_ptr(&range_of(&[Value::int(5), Value::int(9), Value::int(-1)])));
        // A descending range that does produce elements:
        assert_eq!(ints_of(&range_of(&[Value::int(9), Value::int(0), Value::int(-1)])), vec![9, 8, 7, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn range_errors_exact() {
        let err = |args: &[Value]| {
            let e = call_builtin("range", args, 7, &[]).unwrap_err();
            e.into_parts()
        };
        assert_eq!(
            err(&[]),
            ("arity".to_string(), "range() expects 1 or 2 or 3 argument(s), got 0".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(1), Value::int(2), Value::int(3), Value::int(4)]),
            ("arity".to_string(), "range() expects 1 or 2 or 3 argument(s), got 4".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(0), Value::int(5), Value::int(0)]),
            ("value".to_string(), "range() step must not be zero".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(0), Value::int(10_000_001)]),
            ("value".to_string(), "range() is too large".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(0), Value::int(20_000_002), Value::int(2)]),
            ("value".to_string(), "range() is too large".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::None]),
            ("type".to_string(), "range() argument must be a number, got none".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::str("x")]),
            ("type".to_string(), "range() argument must be a number, got string".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(0), Value::list(vec![])]),
            ("type".to_string(), "range() argument must be a number, got list".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::float(1.5)]),
            ("value".to_string(), "range() argument must be an integer".to_string(), 7)
        );
        assert_eq!(
            err(&[Value::int(0), Value::int(5), Value::float(0.5)]),
            ("value".to_string(), "range() argument must be an integer".to_string(), 7)
        );
        // The 10,000,000 boundary itself is accepted by
        // `range_spec` (checked there so the test does not have
        // to materialize ten million integers).
        let spec = range_spec(&[Value::int(0), Value::int(10_000_000)], 7).unwrap();
        assert_eq!(spec, RangeSpec { start: 0, step: 1, count: 10_000_000 });
    }

    #[test]
    fn range_results_independent_under_mutation() {
        use crate::methods::call_method_on_value;

        // append/push on one shared-template result must not
        // touch another result (still sharing the template) or
        // a later `range()` for the same spec.
        let mut xs = range_of(&[Value::int(5)]);
        let ys = range_of(&[Value::int(5)]);
        assert_eq!(list_rc_ptr(&xs), list_rc_ptr(&ys), "same spec must share the cached template");
        call_method_on_value(&mut xs, "append", &[Value::int(9)], 1).unwrap();
        assert_eq!(ints_of(&xs), vec![0, 1, 2, 3, 4, 9]);
        assert_eq!(ints_of(&ys), vec![0, 1, 2, 3, 4]);
        assert_eq!(ints_of(&range_of(&[Value::int(5)])), vec![0, 1, 2, 3, 4]);
        assert_ne!(list_rc_ptr(&xs), list_rc_ptr(&ys), "mutation must COW-clone");

        let mut xs = range_of(&[Value::int(1), Value::int(4)]);
        let ys = range_of(&[Value::int(1), Value::int(4)]);
        call_method_on_value(&mut xs, "push", &[Value::int(9)], 1).unwrap();
        call_method_on_value(&mut xs, "extend", &[Value::list(vec![Value::int(10)])], 1).unwrap();
        call_method_on_value(&mut xs, "insert", &[Value::int(0), Value::int(-1)], 1).unwrap();
        assert_eq!(ints_of(&xs), vec![-1, 1, 2, 3, 9, 10]);
        assert_eq!(ints_of(&ys), vec![1, 2, 3]);
        assert_eq!(ints_of(&range_of(&[Value::int(1), Value::int(4)])), vec![1, 2, 3]);

        // pop/remove/clear each COW-clone before removing.
        let mut xs = range_of(&[Value::int(4)]);
        let ys = range_of(&[Value::int(4)]);
        assert_eq!(call_method_on_value(&mut xs, "pop", &[], 1).unwrap(), Value::int(3));
        assert_eq!(ints_of(&xs), vec![0, 1, 2]);
        assert_eq!(ints_of(&ys), vec![0, 1, 2, 3]);

        let mut xs = range_of(&[Value::int(4)]);
        let ys = range_of(&[Value::int(4)]);
        call_method_on_value(&mut xs, "remove", &[Value::int(1)], 1).unwrap();
        assert_eq!(ints_of(&xs), vec![0, 2, 3]);
        assert_eq!(ints_of(&ys), vec![0, 1, 2, 3]);

        let mut xs = range_of(&[Value::int(4)]);
        let ys = range_of(&[Value::int(4)]);
        call_method_on_value(&mut xs, "clear", &[], 1).unwrap();
        assert!(xs.list_items().unwrap().is_empty());
        assert_eq!(ints_of(&ys), vec![0, 1, 2, 3]);
        assert_eq!(ints_of(&range_of(&[Value::int(4)])), vec![0, 1, 2, 3]);

        // Direct element assignment through the COW helper (the
        // `set_final` path used by `xs[0] = 99`).
        let mut xs = range_of(&[Value::int(3)]);
        let ys = range_of(&[Value::int(3)]);
        xs.make_list_mut().unwrap()[0] = Value::int(99);
        assert_eq!(ints_of(&xs), vec![99, 1, 2]);
        assert_eq!(ints_of(&ys), vec![0, 1, 2]);

        // `copy()` shares the `Rc` (existing semantics); mutating
        // the copy COW-clones and leaves the original and the
        // template untouched.
        let xs = range_of(&[Value::int(3)]);
        let mut copied = call_method_on_value(&mut xs.clone(), "copy", &[], 1).unwrap();
        assert_eq!(list_rc_ptr(&copied), list_rc_ptr(&xs));
        call_method_on_value(&mut copied, "append", &[Value::int(9)], 1).unwrap();
        assert_eq!(ints_of(&copied), vec![0, 1, 2, 9]);
        assert_eq!(ints_of(&xs), vec![0, 1, 2]);
        assert_eq!(ints_of(&range_of(&[Value::int(3)])), vec![0, 1, 2]);

        // Passing a result into a cell and mutating the value
        // read back out leaves the cell contents (another alias
        // of the same `Rc`) and the template untouched.
        let cell_value = Value::cell(range_of(&[Value::int(4)]));
        let cell = match &cell_value {
            Value::Cell(cell) => cell.clone(),
            other => panic!("expected cell, got {}", other.type_name()),
        };
        let mut got = cell.get();
        call_method_on_value(&mut got, "append", &[Value::int(9)], 1).unwrap();
        assert_eq!(ints_of(&got), vec![0, 1, 2, 3, 9]);
        assert_eq!(ints_of(&cell.get()), vec![0, 1, 2, 3]);
        assert_eq!(ints_of(&range_of(&[Value::int(4)])), vec![0, 1, 2, 3]);

        // Nested: a list literal holding a range result; mutating
        // the nested element through the COW helper leaves a
        // sibling result and the template untouched.
        let mut outer = Value::list(vec![range_of(&[Value::int(3)])]);
        let sibling = range_of(&[Value::int(3)]);
        outer.make_list_mut().unwrap()[0].make_list_mut().unwrap().push(Value::int(9));
        assert_eq!(ints_of(&outer.list_items().unwrap()[0]), vec![0, 1, 2, 9]);
        assert_eq!(ints_of(&sibling), vec![0, 1, 2]);
        assert_eq!(ints_of(&range_of(&[Value::int(3)])), vec![0, 1, 2]);

        // Empty template: appending to one empty result leaves
        // every other empty result empty.
        let mut xs = range_of(&[Value::int(0)]);
        let ys = range_of(&[Value::int(0)]);
        call_method_on_value(&mut xs, "append", &[Value::int(7)], 1).unwrap();
        assert_eq!(ints_of(&xs), vec![7]);
        assert!(ys.list_items().unwrap().is_empty());
        assert!(range_of(&[Value::int(0)]).list_items().unwrap().is_empty());

        // JSON rendering reads the template contents; mutating
        // one result does not change what a fresh result
        // serializes to.
        let mut xs = range_of(&[Value::int(4)]);
        assert_eq!(crate::stringify_json(&xs).unwrap(), "[0,1,2,3]");
        call_method_on_value(&mut xs, "append", &[Value::int(9)], 1).unwrap();
        assert_eq!(crate::stringify_json(&range_of(&[Value::int(4)])).unwrap(), "[0,1,2,3]");

        // Transfer snapshots read the template and materialize a
        // fresh, independent list on the other side.
        let snap = levitas_core::transfer::TransferSnapshot::from_value(&range_of(&[Value::int(3)])).unwrap();
        let mut moved = snap.materialize_default().unwrap();
        assert_eq!(ints_of(&moved), vec![0, 1, 2]);
        call_method_on_value(&mut moved, "append", &[Value::int(9)], 1).unwrap();
        assert_eq!(ints_of(&range_of(&[Value::int(3)])), vec![0, 1, 2]);
    }

    #[test]
    fn range_cache_bounds_and_eviction() {
        fn cache_keys() -> Vec<RangeSpec> {
            RANGE_TEMPLATE_CACHE.with(|cache| {
                cache.borrow().entries.iter().map(|(key, _)| *key).collect()
            })
        }
        fn cache_total() -> usize {
            RANGE_TEMPLATE_CACHE.with(|cache| {
                let cache = cache.borrow();
                assert_eq!(
                    cache.total_elements,
                    cache.entries.iter().map(|(key, _)| key.count).sum::<usize>(),
                    "total_elements must always equal the sum of entry counts"
                );
                assert!(cache.entries.len() <= RANGE_CACHE_MAX_ENTRIES);
                assert!(cache.total_elements <= RANGE_CACHE_MAX_TOTAL_ELEMENTS);
                cache.total_elements
            })
        }

        // Entry bound: 40 distinct small specs (unique to this
        // test) through a 32-entry FIFO cache evict the oldest;
        // re-requesting an evicted spec regenerates it exactly
        // and re-caches it without breaching either bound.
        let first = RangeSpec { start: 500_000, step: 1, count: 3 };
        for i in 0..40i64 {
            let start = 500_000 + i;
            let got = range_of(&[Value::int(start), Value::int(start + 3)]);
            assert_eq!(ints_of(&got), vec![start, start + 1, start + 2]);
        }
        let keys = cache_keys();
        assert!(keys.len() <= RANGE_CACHE_MAX_ENTRIES);
        assert!(!keys.contains(&first), "oldest spec must have been evicted FIFO");
        assert!(keys.contains(&RangeSpec { start: 500_039, step: 1, count: 3 }));
        let _ = cache_total();
        let regenerated = range_of(&[Value::int(500_000), Value::int(500_003)]);
        assert_eq!(ints_of(&regenerated), vec![500_000, 500_001, 500_002]);
        assert!(cache_keys().contains(&first), "regenerated spec must be re-cached");
        let _ = cache_total();

        // Total-elements bound: 18 sequences of the maximum
        // cacheable entry size (65,536) would retain
        // 1,179,648 elements unbounded; the 1,000,000-element
        // budget must evict oldest-first and hold.
        for i in 0..18i64 {
            let start = 600_000 + i * 100_000;
            let got = range_of(&[Value::int(start), Value::int(start + 65_536)]);
            assert_eq!(got.list_items().unwrap().len(), 65_536);
        }
        let _ = cache_total();
        // The newest max-size spec survives and still hits.
        assert!(cache_keys().contains(&RangeSpec { start: 600_000 + 17 * 100_000, step: 1, count: 65_536 }));

        // Per-entry cap: 65,537 elements is computed fresh and
        // never cached, on either call.
        let big_key = RangeSpec { start: 700_000, step: 1, count: RANGE_CACHE_MAX_ENTRY_ELEMENTS + 1 };
        for _ in 0..2 {
            let got = range_of(&[Value::int(700_000), Value::int(700_000 + 65_537)]);
            assert_eq!(got.list_items().unwrap().len(), 65_537);
            assert_eq!(ints_of(&got)[0], 700_000);
            assert!(!cache_keys().contains(&big_key), "oversized spec must not be cached");
        }
        let _ = cache_total();
    }
}

