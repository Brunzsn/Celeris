#![forbid(unsafe_code)]

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::Value;

/// Whether `value` is a function value a scope/shield task may invoke
/// (SPEC 6.7): a user function/closure, a builtin, or a native function.
fn is_callable(value: &Value) -> bool {
    matches!(
        value,
        Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_)
    )
}

/// `std.task.spawn(task)` (SPEC 6.7): start an unstarted task as an owned
/// child of the currently executing task, appended to the isolate FIFO
/// ready queue; returns the same handle. The engine performs the state
/// checks and attachment through `HostContext::task_spawn`.
fn spawn_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    match &args[0] {
        Value::Task(_) => ctx.task_spawn(&args[0]),
        other => Err(HostError::type_error(format!(
            "std.task.spawn() argument must be a task, got {}",
            other.type_name()
        ))),
    }
}

/// `std.task.yield_now()` (SPEC 6.7): produce the unstarted lazy task
/// that, when awaited, moves the current task to the ready-queue tail
/// and completes with `none`. A caller with a pending unmasked
/// cancellation request raises the cancellation error at the await
/// instead of yielding; a shielded caller yields normally. The engine
/// enforces that rule when the yield task is awaited.
fn yield_now_fn(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    ctx.task_yield_now()
}

/// `std.task.cancel(task)` (SPEC 6.7): record a sticky persistent
/// cooperative cancellation request on the task and all its owned
/// descendants; an unstarted task completes cancelled without running.
/// Returns `none`; repeated requests (including on a completed task)
/// are idempotent no-ops. The engine performs the recording through
/// `HostContext::task_cancel`.
fn cancel_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    match &args[0] {
        Value::Task(_) => ctx.task_cancel(&args[0]),
        other => Err(HostError::type_error(format!(
            "std.task.cancel() argument must be a task, got {}",
            other.type_name()
        ))),
    }
}

/// `std.task.scope(callable, args...)` (SPEC 6.7): a new unstarted task
/// that invokes `callable(args...)` positionally as its body in a fresh
/// structured scope when started, adopting a returned task value.
fn scope_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    if !is_callable(&args[0]) {
        return Err(HostError::type_error(format!(
            "std.task.scope() first argument must be callable, got {}",
            args[0].type_name()
        )));
    }
    ctx.task_scope(&args[0], &args[1..], false)
}

/// `std.task.shield(callable, args...)` (SPEC 6.7): like `scope`, but the
/// new task is shielded from cancellation delivery for its lifetime
/// and its owned descendants inherit that shielded state.
fn shield_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    if !is_callable(&args[0]) {
        return Err(HostError::type_error(format!(
            "std.task.shield() first argument must be callable, got {}",
            args[0].type_name()
        )));
    }
    ctx.task_scope(&args[0], &args[1..], true)
}

/// The bundled `std.task` native module (SPEC 10.5/10.7): cooperative
/// async task control within the current isolate.
pub fn std_task_module() -> NativeModule {
    NativeModule::new("std.task")
        .function("spawn", Arity::Exact(1), spawn_fn)
        .function("cancel", Arity::Exact(1), cancel_fn)
        .function("scope", Arity::Range(1, None), scope_fn)
        .function("shield", Arity::Range(1, None), shield_fn)
        .function("yield_now", Arity::Exact(0), yield_now_fn)
}