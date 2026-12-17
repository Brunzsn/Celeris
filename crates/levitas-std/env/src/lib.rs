#![deny(unsafe_code)]

//! Bundled native module `std.env` (SPEC 10.5): synchronous access to the
//! process environment.
//!
//! Environment variables are process-global state: mutations made through
//! `set` and `remove` are visible to later calls and to isolates in the same
//! process. All access made through this module is serialized by one
//! process-wide lock. The only `unsafe` boundary is the `sys` submodule
//! (Rust 2024 makes `std::env::set_var`/`remove_var` unsafe); see its
//! safety comment. No host values are created or exposed.

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::value::Value;

/// The single audited unsafe boundary for process-environment mutation.
///
/// All reads and writes through this module take `ENV_LOCK`, so script-level
/// concurrent access (including across isolates) is serialized. Keys and
/// values are validated by the caller before reaching `set`/`remove`, so
/// the documented panic conditions of `std::env::set_var`/`remove_var`
/// (empty key, `=`, NUL) cannot occur.
#[allow(unsafe_code)]
mod sys {
    use std::any::Any;
    use std::ffi::{OsStr, OsString};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn panic_text(payload: Box<dyn Any + Send>) -> String {
        if let Some(text) = payload.downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = payload.downcast_ref::<String>() {
            text.clone()
        } else {
            "unknown OS error".to_string()
        }
    }

    pub fn get(name: &str) -> Option<OsString> {
        let _guard = lock();
        std::env::var_os(name)
    }

    pub fn has(name: &str) -> bool {
        let _guard = lock();
        std::env::var_os(name).is_some()
    }

    pub fn vars() -> Result<Vec<(OsString, OsString)>, String> {
        let _guard = lock();
        catch_unwind(|| std::env::vars_os().collect::<Vec<_>>())
            .map_err(|payload| format!("failed to read environment: {}", panic_text(payload)))
    }

    pub fn set(name: &str, value: &str) -> Result<(), String> {
        let _guard = lock();
        // SAFETY: see the module-level safety note. Rust 2024 marks
        // `std::env::set_var` unsafe because on non-Windows platforms it races
        // with concurrent C `getenv` calls. This crate routes every
        // environment access through `ENV_LOCK`, and callers validate the
        // name/value first (non-empty name, no '=' or NUL, no NUL in value),
        // eliminating the documented panic inputs. On Windows the operation
        // is sound in multithreaded programs. Embedders that concurrently
        // touch the process environment from other threads must synchronize
        // with the script (the same caveat as C `setenv` on non-Windows).
        let result = catch_unwind(AssertUnwindSafe(|| unsafe {
            std::env::set_var(OsStr::new(name), OsStr::new(value));
        }));
        result.map_err(|payload| {
            format!(
                "failed to set environment variable '{}': {}",
                name,
                panic_text(payload)
            )
        })
    }

    pub fn remove(name: &str) -> Result<bool, String> {
        let _guard = lock();
        if std::env::var_os(name).is_none() {
            return Ok(false);
        }
        // SAFETY: see the module-level safety note; the key is validated and
        // all module accesses are serialized by `ENV_LOCK`. The existence
        // check above makes the return value report whether a variable was
        // actually removed.
        let result = catch_unwind(AssertUnwindSafe(|| unsafe {
            std::env::remove_var(OsStr::new(name));
        }));
        result.map_err(|payload| {
            format!(
                "failed to remove environment variable '{}': {}",
                name,
                panic_text(payload)
            )
        })?;
        Ok(true)
    }
}

fn string_arg<'a>(value: &'a Value, func: &str, what: &str) -> Result<&'a str, HostError> {
    match value {
        Value::Str(s) => Ok(&**s),
        other => Err(HostError::type_error(format!(
            "{}() {} must be a string, got {}",
            func,
            what,
            other.type_name()
        ))),
    }
}

/// Environment variable names must be usable on every supported platform:
/// non-empty and free of `=` and NUL. (Windows also allows special names
/// beginning with `=`, but rejecting them keeps the contract portable and
/// matches `std::env::set_var`.)
fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('=') && !name.contains('\0')
}

fn validate_name(name: &str, func: &str) -> Result<(), HostError> {
    if name.is_empty() {
        return Err(HostError::value(format!(
            "{}() name must not be empty",
            func
        )));
    }
    if name.contains('=') {
        return Err(HostError::value(format!(
            "{}() name must not contain '='",
            func
        )));
    }
    if name.contains('\0') {
        return Err(HostError::value(format!(
            "{}() name must not contain a NUL character",
            func
        )));
    }
    Ok(())
}

fn validate_value(value: &str, func: &str) -> Result<(), HostError> {
    if value.contains('\0') {
        return Err(HostError::value(format!(
            "{}() value must not contain a NUL character",
            func
        )));
    }
    Ok(())
}

fn invalid_value_error(name: &str) -> HostError {
    HostError::io(format!(
        "environment variable '{}' is not valid UTF-8",
        name
    ))
}

fn get_lookup(name: &str, default: Option<&Value>) -> NativeResult {
    match sys::get(name) {
        Some(value) => match value.into_string() {
            Ok(text) => Ok(Value::str_owned(text)),
            Err(_) => Err(invalid_value_error(name)),
        },
        None => Ok(default.cloned().unwrap_or(Value::None)),
    }
}

fn has_value(name: &str) -> bool {
    sys::has(name)
}

fn set_value(name: &str, value: &str) -> Result<(), HostError> {
    sys::set(name, value).map_err(HostError::host)
}

fn remove_value(name: &str) -> Result<bool, HostError> {
    sys::remove(name).map_err(HostError::host)
}

fn vars_snapshot() -> NativeResult {
    let raw = sys::vars().map_err(HostError::host)?;
    let mut pairs = Vec::with_capacity(raw.len());
    for (key, value) in raw {
        let key = key
            .into_string()
            .map_err(|_| HostError::io("environment variable name is not valid UTF-8"))?;
        // Skip platform pseudo-variables whose names are not addressable
        // through the name rule (Windows can expose hidden `=C:` drive
        // entries in the raw environment block).
        if !is_valid_name(&key) {
            continue;
        }
        let value = value
            .into_string()
            .map_err(|_| invalid_value_error(&key))?;
        pairs.push((key, value));
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let map_pairs = pairs
        .into_iter()
        .map(|(key, value)| (Value::str_owned(key), Value::str_owned(value)))
        .collect();
    Value::map(map_pairs)
}

fn get_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let name = string_arg(&args[0], "get", "name")?;
    validate_name(name, "get")?;
    get_lookup(name, args.get(1))
}

fn set_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let name = string_arg(&args[0], "set", "name")?;
    let value = string_arg(&args[1], "set", "value")?;
    validate_name(name, "set")?;
    validate_value(value, "set")?;
    set_value(name, value)?;
    Ok(Value::None)
}

fn remove_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let name = string_arg(&args[0], "remove", "name")?;
    validate_name(name, "remove")?;
    Ok(Value::Bool(remove_value(name)?))
}

fn has_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let name = string_arg(&args[0], "has", "name")?;
    validate_name(name, "has")?;
    Ok(Value::Bool(has_value(name)))
}

fn vars_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    vars_snapshot()
}

/// Build the `std.env` native module descriptor (SPEC 10.5). Building it
/// runs no module code and performs no environment access; materialization
/// is lazy on first import in the engine.
pub fn std_env_module() -> NativeModule {
    NativeModule::new("std.env")
        .function("get", Arity::Range(1, Some(2)), get_fn)
        .function("set", Arity::Exact(2), set_fn)
        .function("remove", Arity::Exact(1), remove_fn)
        .function("has", Arity::Exact(1), has_fn)
        .function("vars", Arity::Exact(0), vars_fn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_key(tag: &str) -> String {
        format!("LEVITAS_STD_ENV_TEST_{}_{}", std::process::id(), tag)
    }

    #[test]
    fn descriptor_shape() {
        let m = std_env_module();
        assert_eq!(m.name(), "std.env");
        assert!(m.init_hook().is_none());
        m.validate().unwrap();
        let names: Vec<&str> = m.exports().iter().map(|e| e.name()).collect();
        assert_eq!(names, ["get", "set", "remove", "has", "vars"]);
        let arities: Vec<Option<Arity>> = m.exports().iter().map(|e| e.arity()).collect();
        assert_eq!(
            arities,
            [
                Some(Arity::Range(1, Some(2))),
                Some(Arity::Exact(2)),
                Some(Arity::Exact(1)),
                Some(Arity::Exact(1)),
                Some(Arity::Exact(0)),
            ]
        );
    }

    #[test]
    fn validation_rules_and_messages() {
        let e = validate_name("", "get").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "get() name must not be empty");
        let e = validate_name("A=B", "set").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "set() name must not contain '='");
        let e = validate_name("A\0B", "remove").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "remove() name must not contain a NUL character");
        let e = validate_value("a\0b", "set").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "set() value must not contain a NUL character");
        assert!(validate_name("PATH", "get").is_ok());
        assert!(validate_value("", "set").is_ok());

        let e = string_arg(&Value::int(1), "get", "name").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "get() name must be a string, got number");
        let e = string_arg(&Value::None, "set", "value").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "set() value must be a string, got none");
    }

    #[test]
    fn set_get_has_remove_roundtrip_and_vars_snapshot() {
        let key = unique_key("ROUNDTRIP");
        let _ = sys::remove(&key);
        assert_eq!(get_lookup(&key, None).unwrap(), Value::None);
        let fallback = Value::list(vec![Value::int(1), Value::str("fallback")]);
        assert_eq!(get_lookup(&key, Some(&fallback)).unwrap(), fallback);
        assert!(!has_value(&key));

        set_value(&key, "first").unwrap();
        assert!(has_value(&key));
        assert_eq!(get_lookup(&key, None).unwrap(), Value::str("first"));
        assert_eq!(
            get_lookup(&key, Some(&fallback)).unwrap(),
            Value::str("first")
        );

        // Empty strings are real values, not absence.
        set_value(&key, "").unwrap();
        assert_eq!(
            get_lookup(&key, Some(&fallback)).unwrap(),
            Value::str("")
        );
        let snapshot = vars_snapshot().unwrap();
        assert_eq!(snapshot.map_get_str(&key), Some(&Value::str("")));

        // Unicode values round-trip, and vars() is a sorted snapshot.
        let unicode = "héllo \u{1f30d}";
        set_value(&key, unicode).unwrap();
        assert_eq!(get_lookup(&key, None).unwrap(), Value::str(unicode));
        assert_eq!(
            snapshot.map_get_str(&key),
            Some(&Value::str("")),
            "snapshot must not observe later mutations"
        );
        let names: Vec<String> = snapshot
            .map_pairs()
            .unwrap()
            .iter()
            .map(|(k, _)| match k {
                Value::Str(s) => (**s).to_owned(),
                other => panic!("non-string env key: {}", other.repr()),
            })
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);

        assert!(remove_value(&key).unwrap());
        assert!(!remove_value(&key).unwrap());
        assert!(!has_value(&key));
        assert_eq!(get_lookup(&key, None).unwrap(), Value::None);
    }
}
