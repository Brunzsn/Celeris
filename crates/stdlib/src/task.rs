use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::Value;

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
/// and completes with `none`.
fn yield_now_fn(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    ctx.task_yield_now()
}

/// The bundled `std.task` native module (SPEC 10.5/10.7). Only the
/// non-cancellation surface lands in this slice: `spawn` and
/// `yield_now`. `scope`/`shield`/`cancel` arrive with the persistent
/// cancellation slice and are deliberately not registered here.
pub fn std_task_module() -> NativeModule {
    NativeModule::new("std.task")
        .function("spawn", Arity::Exact(1), spawn_fn)
        .function("yield_now", Arity::Exact(0), yield_now_fn)
}
