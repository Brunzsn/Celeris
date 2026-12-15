//! Bundled native module `std.time` (SPEC 10.5): wall-clock access and
//! the asynchronous `sleep(ms)` timer operation. `sleep` is an async
//! native function: calling it returns an unstarted lazy task, and when
//! that task starts the producer validates the argument and returns a
//! pending timer `HostOp` that schedules its wakeup with the configured
//! `HostAsyncDriver` (the CLI/REPL supply `LazyTimerDriver`, whose thread
//! starts only on the first scheduled sleep). Awaiting the task is a
//! cancellation point: cancellation cancels the timer operation, the
//! runtime unregisters its waker from the driver, and the task resumes
//! with the cancelled error.

use levitas_core::host::{
    Arity, AsyncNativeStart, HostContext, HostError, HostOp, HostOpContext, NativeModule,
    NativeResult, Poll,
};
use levitas_core::value::{Number, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use levitas_core::host::LazyTimerDriver;

/// Build the `std.time` native module descriptor. Building it runs no
/// module code and starts no thread; materialization is lazy (first
/// import) in the engine, and the timer thread is created by the lazy
/// timer driver only when a sleep is actually scheduled.
pub fn std_time_module() -> NativeModule {
    NativeModule::new("std.time")
        .function("unix", Arity::Exact(0), unix_fn)
        .function("unix_ms", Arity::Exact(0), unix_ms_fn)
        .async_function("sleep", Arity::Exact(1), sleep_fn)
}

fn unix_duration() -> Result<Duration, HostError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| HostError::host("system time is before the unix epoch"))
}

fn unix_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let secs = unix_duration()?.as_secs();
    i64::try_from(secs)
        .map(Value::int)
        .map_err(|_| HostError::value("unix time is out of range"))
}

fn unix_ms_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let millis = unix_duration()?.as_millis();
    i64::try_from(millis)
        .map(Value::int)
        .map_err(|_| HostError::value("unix time is out of range"))
}

/// Validate the `sleep` argument and convert it to an owned duration.
/// Runs in the producer at task start, so these errors surface at the
/// `await` (like an async function body's first error), not at the call.
fn sleep_duration(value: &Value) -> Result<Duration, HostError> {
    let number = match value {
        Value::Number(n) => *n,
        other => {
            return Err(HostError::type_error(format!(
                "sleep() argument must be a number, got {}",
                other.type_name()
            )));
        }
    };
    match number {
        Number::Int(i) => {
            if i < 0 {
                Err(HostError::value("sleep() argument must not be negative"))
            } else {
                Ok(Duration::from_millis(i as u64))
            }
        }
        Number::Float(f) => {
            if !f.is_finite() {
                Err(HostError::value("sleep() argument must be finite"))
            } else if f < 0.0 {
                Err(HostError::value("sleep() argument must not be negative"))
            } else {
                Duration::try_from_secs_f64(f / 1000.0)
                    .map_err(|_| HostError::value("sleep() argument is too large"))
            }
        }
    }
}

/// Owned timer operation behind `sleep(ms)`: retains only the delay and
/// its deadline (no `Value` handles), schedules one wakeup with the
/// configured driver on its first poll, and completes when polled at or
/// after the deadline. Early/spurious wakes reschedule the remainder.
struct SleepOp {
    delay: Duration,
    deadline: Option<Instant>,
    scheduled: bool,
}

impl HostOp for SleepOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if self.delay.is_zero() && !self.scheduled {
            return Poll::Ready(Ok(Value::None));
        }
        if !self.scheduled {
            self.scheduled = true;
            self.deadline = Some(Instant::now() + self.delay);
            return match context.schedule_wake_after(self.delay) {
                Ok(()) => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            };
        }
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => Poll::Ready(Ok(Value::None)),
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match context.schedule_wake_after(remaining) {
                    Ok(()) => Poll::Pending,
                    Err(e) => Poll::Ready(Err(e)),
                }
            }
            None => Poll::Pending,
        }
    }

    fn cancel(&mut self) {
        self.scheduled = false;
        self.deadline = None;
    }
}

fn sleep_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    let delay = sleep_duration(&args[0])?;
    Ok(AsyncNativeStart::pending_op(SleepOp { delay, deadline: None, scheduled: false }))
}

