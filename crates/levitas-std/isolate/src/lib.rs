#![forbid(unsafe_code)]

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::Value;

/// Whether `value` is a function value `std.isolate.spawn` may invoke
/// (SPEC 10.7): a user function/closure, a builtin, or a native
/// function.
fn is_callable(value: &Value) -> bool {
    matches!(
        value,
        Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_)
    )
}

/// `std.isolate.spawn(callable, args...)` (SPEC 10.7): create a new
/// isolate on its own OS thread, transfer the callable and arguments
/// (plus reachable module environments) by value before creating it,
/// start `callable(args...)` as the child root task, and return the
/// already-running parent task handle. Extra arguments are passed
/// positionally; keyword parameters are not accepted by this native
/// entry point (wrap the call in a closure to fix keywords). The
/// engine performs the atomic transfer and thread creation through
/// `HostContext::isolate_spawn`.
fn spawn_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    if !is_callable(&args[0]) {
        return Err(HostError::type_error(format!(
            "std.isolate.spawn() first argument must be callable, got {}",
            args[0].type_name()
        )));
    }
    ctx.isolate_spawn(&args[0], &args[1..])
}

/// The bundled `std.isolate` native module (SPEC 10.7): parallel
/// isolate spawning.
pub fn std_isolate_module() -> NativeModule {
    NativeModule::new("std.isolate").function("spawn", Arity::Range(1, None), spawn_fn)
}