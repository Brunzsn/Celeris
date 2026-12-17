//! Rust host API: host values, native functions/modules, checked
//! conversions, and the HostContext bridge into the engine (SPEC 10.6).
//!
//! Native code depends only on this module and on Value. Reentrancy
//! rule: never hold a RefCell borrow guard of host state across a call
//! into the engine (call/invoke); copy out what is needed, release
//! the borrow, call, then re-borrow.
//!
//! Async host operations (SPEC 10.6 "Call contract", 6.7, 10.7): an
//! async native callable's producer runs on the calling isolate's
//! thread when its lazy task starts. It validates/converts its
//! arguments to owned host data, then either returns an immediately
//! ready result or a pending owned `HostOp`. The runtime polls the
//! operation on the isolate thread; the operation's waker
//! (`HostWaker`) is `Send + Sync` and may be triggered from any
//! thread to append the owning task to the ready queue. A `HostOp`
//! must not call back into the engine from `poll`/`cancel` (its
//! context is engine-neutral and carries no `HostContext`), must
//! not hold `RefCell`/`Mutex` guards across a `Pending` return,
//! and must not retain strong `Value` handles after the producer
//! returns `Pending`. Cancellation is delivered (when unmasked and
//! unshielded) by the runtime calling `cancel`, dropping the
//! operation, and resuming the task with the `"cancelled"` error.
//! The executor suspension bridge polls operations on the isolate thread
//! and `std.time.sleep` is backed by `LazyTimerDriver` below.

use crate::value::{Number, Value};
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Stable Levitas error kinds used by the host API (SPEC 6.2).
pub const KIND_HOST: &str = "host";
pub const KIND_IO: &str = "io";
pub const KIND_TYPE: &str = "type";
pub const KIND_VALUE: &str = "value";
pub const KIND_ARITY: &str = "arity";
pub const KIND_PARSE: &str = "parse";
pub const KIND_TASK: &str = "task";
pub const KIND_CHANNEL: &str = "channel";
pub const KIND_CANCELLED: &str = "cancelled";

/// An error crossing the native boundary. Returning it from a native
/// callable raises a catchable script error value with the same kind
/// and message, so an error produced by a script callee (via
/// HostContext::call) re-raises as an equal error value when returned
/// unchanged (SPEC 10.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    kind: String,
    message: String,
}

impl HostError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        HostError { kind: kind.into(), message: message.into() }
    }
    pub fn host(message: impl Into<String>) -> Self { Self::new(KIND_HOST, message) }
    pub fn io(message: impl Into<String>) -> Self { Self::new(KIND_IO, message) }
    pub fn type_error(message: impl Into<String>) -> Self { Self::new(KIND_TYPE, message) }
    pub fn value(message: impl Into<String>) -> Self { Self::new(KIND_VALUE, message) }
    pub fn arity(message: impl Into<String>) -> Self { Self::new(KIND_ARITY, message) }
    pub fn parse(message: impl Into<String>) -> Self { Self::new(KIND_PARSE, message) }
    pub fn task(message: impl Into<String>) -> Self { Self::new(KIND_TASK, message) }
    pub fn channel(message: impl Into<String>) -> Self { Self::new(KIND_CHANNEL, message) }
    pub fn cancelled(message: impl Into<String>) -> Self { Self::new(KIND_CANCELLED, message) }
    /// The cooperative-cancellation error (SPEC 6.7/10.6): kind
    /// `"cancelled"`, message `task cancelled`.
    pub fn task_cancelled() -> Self { Self::cancelled("task cancelled") }

    pub fn kind(&self) -> &str { &self.kind }
    pub fn message(&self) -> &str { &self.message }
    pub fn to_value(&self) -> Value { Value::error(self.kind.clone(), self.message.clone()) }

    pub fn from_error_value(value: &Value) -> Option<HostError> {
        match value {
            Value::Error(payload) => Some(HostError::new(payload.kind.clone(), payload.message.clone())),
            _ => None,
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}
impl std::error::Error for HostError {}

impl From<crate::error::RuntimeError> for HostError {
    fn from(e: crate::error::RuntimeError) -> Self {
        let (kind, msg, _line) = e.into_parts();
        HostError::new(kind, msg)
    }
}

pub type NativeResult = Result<Value, HostError>;

/// Declared argument count of a native callable (SPEC 7.1/8/10.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arity {
    Exact(usize),
    Range(usize, Option<usize>),
    Any,
}

impl Arity {
    pub fn exact(n: usize) -> Arity { Arity::Exact(n) }
    pub fn allows(&self, n: usize) -> bool {
        match *self {
            Arity::Exact(k) => n == k,
            Arity::Range(min, Some(max)) => n >= min && n <= max,
            Arity::Range(min, None) => n >= min,
            Arity::Any => true,
        }
    }
    pub fn describe(&self) -> String {
        match *self {
            Arity::Exact(n) => n.to_string(),
            Arity::Range(min, Some(max)) => (min..=max).map(|n| n.to_string()).collect::<Vec<_>>().join(" or "),
            Arity::Range(min, None) => format!("at least {}", min),
            Arity::Any => "any number of".to_string(),
        }
    }
    pub fn validate(&self) -> Result<(), HostError> {
        if let Arity::Range(min, Some(max)) = *self {
            if max < min {
                return Err(HostError::host(format!("invalid arity range: minimum {} is greater than maximum {}", min, max)));
            }
        }
        Ok(())
    }
    pub fn check(&self, name: &str, got: usize) -> Result<(), HostError> {
        if self.allows(got) {
            Ok(())
        } else {
            Err(HostError::arity(format!("{}() expects {} argument(s), got {}", name, self.describe(), got)))
        }
    }
}

pub type NativeFn = fn(&mut dyn HostContext, &[Value]) -> NativeResult;
pub type NativeInitFn = fn(&mut dyn HostContext) -> Result<Vec<NativeExport>, HostError>;
/// Result of polling a host operation (SPEC 10.6): the operation is
/// either complete or must be polled again after its waker fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll<T> {
    Ready(T),
    Pending,
}

impl<T> Poll<T> {
    pub fn is_ready(&self) -> bool {
        matches!(self, Poll::Ready(_))
    }
    pub fn is_pending(&self) -> bool {
        matches!(self, Poll::Pending)
    }
    pub fn ready(self) -> Option<T> {
        match self {
            Poll::Ready(v) => Some(v),
            Poll::Pending => None,
        }
    }
}

impl<T> From<T> for Poll<T> {
    fn from(v: T) -> Self {
        Poll::Ready(v)
    }
}

/// Engine-agnostic wake callback behind a `HostWaker`. Implementations
/// must be safe to call from any thread; the runtime implementation
/// appends the owning task to its isolate ready queue (SPEC 10.6).
pub trait WakeHandler: Send + Sync {
    fn wake(&self);
}

struct FnWake<F>(F);

impl<F: Fn() + Send + Sync> WakeHandler for FnWake<F> {
    fn wake(&self) {
        (self.0)();
    }
}

struct NoopWake;

impl WakeHandler for NoopWake {
    fn wake(&self) {}
}

/// A clonable, `Send + Sync` handle that may be triggered from any
/// thread to notify the runtime that the owning task may be ready to
/// poll again. Clones share one underlying handler (and identity).
/// Operations store a clone in their external completion source
/// (timer, socket, reactor registration) and call `wake` when ready;
/// they must not poll the operation themselves from that thread.
#[derive(Clone)]
pub struct HostWaker {
    inner: Arc<dyn WakeHandler>,
}

impl std::fmt::Debug for HostWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostWaker").field("identity", &self.identity()).finish()
    }
}

impl HostWaker {
    pub fn new<H: WakeHandler + 'static>(handler: H) -> Self {
        HostWaker { inner: Arc::new(handler) }
    }
    pub fn from_arc(inner: Arc<dyn WakeHandler>) -> Self {
        HostWaker { inner }
    }
    pub fn from_fn<F: Fn() + Send + Sync + 'static>(f: F) -> Self {
        Self::new(FnWake(f))
    }
    /// A waker that does nothing; useful for operations that are
    /// driven purely by polling (tests, immediate-ready ops).
    pub fn noop() -> Self {
        Self::new(NoopWake)
    }
    pub fn wake(&self) {
        self.inner.wake();
    }
    /// Stable identity of the shared handler, for driver registries
    /// keyed by waker. Clones share an identity; distinct wakers differ.
    pub fn identity(&self) -> usize {
        // Data pointer of the shared handler allocation: clones and
        // wakers built from the same `Arc<dyn WakeHandler>` share one
        // handler and therefore one identity; distinct handlers that
        // are both alive have distinct allocations.
        Arc::as_ptr(&self.inner) as *const () as usize
    }
    /// True when both wakers share one underlying handler.
    pub fn same_handler(&self, other: &HostWaker) -> bool {
        self.identity() == other.identity()
    }
}

impl WakeHandler for HostWaker {
    fn wake(&self) {
        self.inner.wake();
    }
}

/// Optional embedder-supplied reactor for pending host operations
/// (SPEC 10.6 "Embedding API"). The executor's suspension bridge
/// constructs `HostOpContext`s carrying the configured driver, so an operation can
/// register its waker, or ask to be woken after a delay, without ever
/// calling into the engine. Implementations must be `Send + Sync`,
/// non-blocking, and must not call the engine (they may be invoked
/// from `poll` on the isolate thread); `wake` may be called from
/// any thread the driver owns — and the driver must start such
/// threads lazily, only when an operation actually needs it
/// (SPEC 13.3: no startup threads for sync scripts).
pub trait HostAsyncDriver: Send + Sync {
    /// Human-readable driver name for diagnostics/config surfacing.
    fn name(&self) -> &str {
        "unnamed host async driver"
    }
    /// Register `waker` for notification when the pending operation's
    /// external prerequisite completes. Default: unsupported.
    fn register_waker(&self, _waker: &HostWaker) -> Result<(), HostError> {
        Err(HostError::host("host async driver does not register wakers"))
    }
    /// Arrange for `waker` to be woken after `delay` (timer drivers).
    /// Default: unsupported.
    fn schedule_wake(&self, _delay: Duration, _waker: HostWaker) -> Result<(), HostError> {
        Err(HostError::host("host async driver does not schedule wakeups"))
    }
    /// Best-effort detach of a previously registered waker (on
    /// completion, cancellation, or drop). Default: no-op.
    fn unregister_waker(&self, _waker: &HostWaker) {}
}

fn no_driver_error() -> HostError {
    HostError::host("no host async driver configured for this interpreter")
}

/// Engine-neutral context handed to `HostOp::poll`. It carries no
/// `HostContext`, so a pending operation cannot call back into the
/// engine; it exposes only the task waker and the optional configured
/// `HostAsyncDriver`.
pub struct HostOpContext {
    waker: HostWaker,
    driver: Option<Arc<dyn HostAsyncDriver>>,
}

impl HostOpContext {
    pub fn new(waker: HostWaker) -> Self {
        HostOpContext { waker, driver: None }
    }
    pub fn with_driver(waker: HostWaker, driver: Option<Arc<dyn HostAsyncDriver>>) -> Self {
        HostOpContext { waker, driver }
    }
    pub fn waker(&self) -> &HostWaker {
        &self.waker
    }
    pub fn wake(&self) {
        self.waker.wake();
    }
    pub fn driver(&self) -> Option<&Arc<dyn HostAsyncDriver>> {
        self.driver.as_ref()
    }
    pub fn has_driver(&self) -> bool {
        self.driver.is_some()
    }
    /// Hand this task's waker to the configured driver. Called by an
    /// operation during `poll` when it has arranged its external
    /// prerequisite with that driver.
    pub fn register_pending(&self) -> Result<(), HostError> {
        match &self.driver {
            Some(d) => d.register_waker(&self.waker),
            None => Err(no_driver_error()),
        }
    }
    /// Ask the configured driver to wake this task after `delay`.
    pub fn schedule_wake_after(&self, delay: Duration) -> Result<(), HostError> {
        match &self.driver {
            Some(d) => d.schedule_wake(delay, self.waker.clone()),
            None => Err(no_driver_error()),
        }
    }
    /// Detach this task's waker from the configured driver, if any.
    pub fn unregister_pending(&self) {
        if let Some(d) = &self.driver {
            d.unregister_waker(&self.waker);
        }
    }
}

/// Std-only lazy timer driver (SPEC 10.5 std.time.sleep, 13.3): a
/// HostAsyncDriver whose single background thread is created only on
/// the first schedule_wake call -- constructing the driver, or running
/// synchronous scripts, never starts a thread. The thread sleeps on a
/// condvar until the nearest deadline (or a new earlier entry /
/// shutdown), then wakes every due waker. Dropping the driver signals
/// shutdown, wakes the thread, and joins it.
pub struct LazyTimerDriver {
    state: Arc<LazyTimerState>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>
}

struct LazyTimerState {
    inner: std::sync::Mutex<LazyTimerInner>,
    cvar: std::sync::Condvar,
}

struct LazyTimerInner {
    entries: Vec<(std::time::Instant, u64, HostWaker)>,
    next_seq: u64,
    shutdown: bool,
    thread_started: bool,
}

impl LazyTimerDriver {
    pub fn new() -> Self {
        LazyTimerDriver {
            state: Arc::new(LazyTimerState {
                inner: std::sync::Mutex::new(LazyTimerInner {
                    entries: Vec::new(),
                    next_seq: 0,
                    shutdown: false,
                    thread_started: false,
                }),
                cvar: std::sync::Condvar::new(),
            }),
            thread: std::sync::Mutex::new(None),
        }
    }

    pub fn thread_started(&self) -> bool {
        self.state.inner.lock().unwrap().thread_started
    }

    pub fn pending_wakes(&self) -> usize {
        self.state.inner.lock().unwrap().entries.len()
    }

    fn ensure_thread(&self) {
        let needs_spawn = {
            let mut inner = self.state.inner.lock().unwrap();
            if inner.thread_started || inner.shutdown { false } else { inner.thread_started = true; true }
        };
        if needs_spawn {
            let state = self.state.clone();
            let handle = std::thread::spawn(move || lazy_timer_loop(state));
            *self.thread.lock().unwrap() = Some(handle);
        }
    }
}

impl Default for LazyTimerDriver {
    fn default() -> Self { Self::new() }
}

impl HostAsyncDriver for LazyTimerDriver {
    fn name(&self) -> &str { "lazy std timer driver" }

    fn schedule_wake(&self, delay: Duration, waker: HostWaker) -> Result<(), HostError> {
        {
            let mut inner = self.state.inner.lock().unwrap();
            if inner.shutdown {
                return Err(HostError::host("timer driver has been shut down"));
            }
            let deadline = match std::time::Instant::now().checked_add(delay) {
                Some(deadline) => deadline,
                None => return Err(HostError::value("wakeup delay is too large")),
            };
            let seq = inner.next_seq;
            inner.next_seq += 1;
            inner.entries.push((deadline, seq, waker));
        }
        self.ensure_thread();
        self.state.cvar.notify_all();
        Ok(())
    }

    fn unregister_waker(&self, waker: &HostWaker) {
        let mut inner = self.state.inner.lock().unwrap();
        inner.entries.retain(|(_, _, w)| !w.same_handler(waker));
    }
}

impl Drop for LazyTimerDriver {
    fn drop(&mut self) {
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.shutdown = true;
            inner.entries.clear();
        }
        self.state.cvar.notify_all();
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn lazy_timer_loop(state: Arc<LazyTimerState>) {
    loop {
        let due: Vec<HostWaker> = {
            let mut inner = state.inner.lock().unwrap();
            loop {
                if inner.shutdown { return; }
                let now = std::time::Instant::now();
                let mut due_entries = Vec::new();
                let mut keep = Vec::with_capacity(inner.entries.len());
                for entry in inner.entries.drain(..) {
                    if entry.0 <= now { due_entries.push(entry); } else { keep.push(entry); }
                }
                inner.entries = keep;
                if !due_entries.is_empty() {
                    due_entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
                    break due_entries.into_iter().map(|(_, _, w)| w).collect();
                }
                match inner.entries.iter().map(|(d, _, _)| *d).min() {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(now);
                        let (guard, _) = state.cvar.wait_timeout(inner, wait).unwrap();
                        inner = guard;
                    }
                    None => { inner = state.cvar.wait(inner).unwrap(); }
                }
            }
        };
        for waker in due { waker.wake(); }
    }
}
/// An owned asynchronous host operation (SPEC 10.6). Created by an
/// async native producer at task start, polled by the runtime on the
/// owning isolate's thread, and dropped deterministically on
/// completion, cancellation, or task teardown. The operation itself
/// is isolate-thread-owned and deliberately not `Send`: `Value`s are
/// isolate-local `Rc` handles, and only the `HostWaker` (plus any
/// `Send` state the operation shares with its external completion
/// source behind its own synchronization) crosses threads.
///
/// Contract:
/// - `poll` must not call into the engine, hold host-state borrows
///   across returning `Pending`, or retain strong `Value` handles
///   (convert arguments to owned data in the producer, before
///   returning `Pending`).
/// - `cancel` is the cancellation hook: the runtime calls it when
///   an unmasked cancellation is delivered to a task suspended on
///   this operation, then drops the operation. (While shielded, the
///   request is recorded but `cancel` is not called — SPEC 6.7.)
///   `cancel` and `Drop` must release host resources and leave no
///   callbacks or background work referencing isolate state; a cloned
///   `HostWaker` held by an external source is the only permitted
///   back-reference, and waking a dropped operation must be harmless
///   (the runtime ignores stale wakes).
pub trait HostOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult>;
    /// Cancellation hook (SPEC 6.7/10.6). Default: no-op.
    fn cancel(&mut self) {}
}

pub type BoxedHostOp = Box<dyn HostOp>;

/// A `HostOp` that is ready on its first poll. Polling again (a
/// runtime bug) yields a catchable host error rather than panicking.
pub struct ReadyHostOp {
    result: Option<NativeResult>,
}

impl ReadyHostOp {
    pub fn new(result: NativeResult) -> Self {
        ReadyHostOp { result: Some(result) }
    }
    pub fn ready(value: Value) -> Self {
        Self::new(Ok(value))
    }
}

impl HostOp for ReadyHostOp {
    fn poll(&mut self, _context: &HostOpContext) -> Poll<NativeResult> {
        match self.result.take() {
            Some(r) => Poll::Ready(r),
            None => Poll::Ready(Err(HostError::host("host operation polled after completion"))),
        }
    }
    fn cancel(&mut self) {
        self.result = None;
    }
}

/// Convenience constructor for an immediately-ready boxed operation.
pub fn ready_host_op(result: NativeResult) -> BoxedHostOp {
    Box::new(ReadyHostOp::new(result))
}

/// What an async native producer returns at task start: either an
/// immediately ready result, or a pending owned operation the runtime
/// will poll. A producer `Err` is a start failure surfaced at the
/// awaiting call site exactly like a synchronous native `Err`.
pub enum AsyncNativeStart {
    Ready(NativeResult),
    Pending(BoxedHostOp),
}

impl std::fmt::Debug for AsyncNativeStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AsyncNativeStart::Ready(r) => f.debug_tuple("Ready").field(r).finish(),
            AsyncNativeStart::Pending(_) => f.write_str("Pending(<host op>)"),
        }
    }
}

impl AsyncNativeStart {
    pub fn ready(value: Value) -> Self {
        AsyncNativeStart::Ready(Ok(value))
    }
    pub fn ready_result(result: NativeResult) -> Self {
        AsyncNativeStart::Ready(result)
    }
    pub fn pending(op: BoxedHostOp) -> Self {
        AsyncNativeStart::Pending(op)
    }
    pub fn pending_op(op: impl HostOp + 'static) -> Self {
        AsyncNativeStart::Pending(Box::new(op))
    }
    pub fn is_ready(&self) -> bool {
        matches!(self, AsyncNativeStart::Ready(_))
    }
    pub fn is_pending(&self) -> bool {
        matches!(self, AsyncNativeStart::Pending(_))
    }
}

impl From<NativeResult> for AsyncNativeStart {
    fn from(r: NativeResult) -> Self {
        AsyncNativeStart::Ready(r)
    }
}

impl From<BoxedHostOp> for AsyncNativeStart {
    fn from(op: BoxedHostOp) -> Self {
        AsyncNativeStart::Pending(op)
    }
}

/// Producer shape of an async native module function (SPEC 10.6):
/// invoked by the bridge only when the lazy task starts, after arity
/// validation. The producer extracts owned arguments and returns an
/// immediate result or a pending `HostOp`; it must not retain strong
/// `Value` handles in a returned pending operation.
pub type AsyncNativeFn =
    fn(&mut dyn HostContext, &[Value]) -> Result<AsyncNativeStart, HostError>;

/// Producer shape of an async host-value method: like
/// `AsyncNativeFn` plus the receiver. Same producer/ownership rules.
pub type AsyncHostMethodFn<T> =
    fn(&mut dyn HostContext, &T, &[Value]) -> Result<AsyncNativeStart, HostError>;


/// The only window from native code back into the engine (SPEC 10.6).
pub trait HostContext {
    fn call(&mut self, callee: &Value, args: &[Value]) -> NativeResult;
    fn callback(&mut self, callee: &Value) -> Callback;
    fn invoke(&mut self, callback: &Callback, args: &[Value]) -> NativeResult;
    /// Let the engine track a newly created std.cell handle in its live-cell
    /// registry so the scoped Cell-rooted cycle collector (SPEC 10.5) can
    /// reclaim unreachable cycles through it. The engine overrides this;
    /// the default is a no-op for contexts without a collector.
    fn register_cell(&mut self, _cell: &Value) {}
    /// Start an unstarted task as an owned child of the currently
    /// executing task (SPEC 6.7 `std.task.spawn`): the engine attaches
    /// it and appends it to the isolate FIFO ready queue, returning the
    /// same handle. The default errors so minimal HostContext
    /// implementations keep working; the engine overrides this.
    fn task_spawn(&mut self, _task: &Value) -> NativeResult {
        Err(HostError::host("std.task.spawn is not available in this host context"))
    }
    /// Create the unstarted lazy task behind `std.task.yield_now()`
    /// (SPEC 6.7): awaiting it requeues the awaiting task at the ready
    /// tail. The default errors; the engine overrides this.
    fn task_yield_now(&mut self) -> NativeResult {
        Err(HostError::host("std.task.yield_now is not available in this host context"))
    }
    /// Report whether cooperative cancellation is currently deliverable
    /// to the executing task (SPEC 6.7/10.6 `check_cancelled`): `Ok(())`
    /// when no request is pending or the task is shielded, and
    /// `Err(HostError)` (kind `"cancelled"`, message `task cancelled`)
    /// when an unmasked request is pending. Long-running synchronous
    /// native functions call this at safe points and return the error.
    /// The default is `Ok(())` for contexts without cancellation; the
    /// engine overrides this with the current task's sticky state.
    fn check_cancelled(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    /// Record a sticky cooperative cancellation request on a task and
    /// all its owned descendants (SPEC 6.7 `std.task.cancel`): the
    /// engine records the request through `vm_cancel_task_tree`,
    /// returning `none`; a direct request on an unstarted task
    /// completes it cancelled without running it. The default errors
    /// so minimal HostContext implementations keep working; the
    /// engine overrides this.
    fn task_cancel(&mut self, _task: &Value) -> NativeResult {
        Err(HostError::host("std.task.cancel is not available in this host context"))
    }
    /// Create an unstarted structured-scope task bound to `callable`
    /// and positional `args` (SPEC 6.7 `std.task.scope`/`std.task.shield`):
    /// `shielded` is true for `shield`, false for `scope`. The engine
    /// overrides this; the default errors.
    fn task_scope(&mut self, _callable: &Value, _args: &[Value], _shielded: bool) -> NativeResult {
        Err(HostError::host("std.task.scope is not available in this host context"))
    }
    /// Create a fresh `std.channel` channel with the exact capacity
    /// (SPEC 10.7): the engine allocates the shared handle (its first
    /// external reference) and registers it with its channel graph.
    /// The default errors so minimal HostContext implementations keep
    /// working; the engine overrides this.
    fn channel_new(&mut self, _capacity: usize) -> NativeResult {
        Err(HostError::host("std.channel.channel is not available in this host context"))
    }
    /// Create a parallel isolate running `callable(args...)` on its own
    /// thread and return the already-running parent task handle
    /// (SPEC 10.7 `std.isolate.spawn`): the engine transfers the whole
    /// graph atomically before creating the isolate, attaches the task
    /// as an owned child of the current task, and delivers the child's
    /// result/error through the parent's thread-safe insertion queue.
    /// The default errors so minimal HostContext implementations keep
    /// working; the engine overrides this.
    fn isolate_spawn(&mut self, _callable: &Value, _args: &[Value]) -> NativeResult {
        Err(HostError::host("std.isolate.spawn is not available in this host context"))
    }
    fn interpreter_id(&self) -> u64;
    /// Write text to the interpreter's configured standard output
    /// (SPEC 10.6 embedding standard I/O). The default discards output so
    /// minimal HostContext implementations keep working; the engine
    /// overrides this with the configured handles.
    fn write_stdout(&mut self, _text: &str) -> Result<(), HostError> { Ok(()) }
    /// Flush the interpreter's configured standard output. Default: no-op.
    fn flush_stdout(&mut self) -> Result<(), HostError> { Ok(()) }
    /// Write text to the interpreter's configured standard error
    /// (SPEC 10.6 embedding standard I/O, 10.5 std.fs). The default
    /// discards output so minimal HostContext implementations keep
    /// working; the engine overrides this with the configured handles.
    fn write_stderr(&mut self, _text: &str) -> Result<(), HostError> { Ok(()) }
    /// Flush the interpreter's configured standard error. Default: no-op.
    fn flush_stderr(&mut self) -> Result<(), HostError> { Ok(()) }
    /// Read one line (including any trailing newline) from the
    /// interpreter's configured standard input into 'buf', returning the
    /// number of bytes read (0 at EOF). Default: immediate EOF.
    fn read_line(&mut self, _buf: &mut String) -> Result<usize, HostError> { Ok(0) }
}

/// Configurable standard I/O for a script run (SPEC 10.6): the handles
/// behind the 'print'/'input' builtins, 'std.fs.stderr', and other
/// standard-library I/O. The CLI uses the process handles; embedders may
/// supply in-memory buffers or callbacks instead. The stderr methods have
/// defaults that write to the process standard error so existing custom
/// implementations keep compiling without change.
pub trait ScriptStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error>;
    fn write(&mut self, text: &str) -> Result<(), std::io::Error>;
    fn flush(&mut self) -> Result<(), std::io::Error>;
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        std::io::stderr().write_all(text.as_bytes())
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        std::io::stderr().flush()
    }
}

/// 'ScriptStdio' backed by the process stdin/stdout/stderr (the CLI default).
pub struct ProcessStdio {
    stdin: std::io::Stdin,
    stdout: std::io::Stdout,
    stderr: std::io::Stderr,
}

impl ProcessStdio {
    pub fn new() -> Self {
        ProcessStdio {
            stdin: std::io::stdin(),
            stdout: std::io::stdout(),
            stderr: std::io::stderr(),
        }
    }
}

impl Default for ProcessStdio {
    fn default() -> Self { Self::new() }
}

impl ScriptStdio for ProcessStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error> {
        self.stdin.read_line(buf)
    }
    fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stdout.write_all(text.as_bytes())
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stdout.flush()
    }
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stderr.write_all(text.as_bytes())
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stderr.flush()
    }
}

/// 'ScriptStdio' over caller-supplied reader/writer handles. The reader
/// is buffered once for the lifetime of this object, so successive
/// 'read_line' calls never lose buffered input. Standard error is
/// optionally backed by a supplied writer, otherwise the process stderr
/// is used.
pub struct BoxedStdio {
    input: std::io::BufReader<Box<dyn std::io::Read>>,
    output: Box<dyn std::io::Write>,
    error: Option<Box<dyn std::io::Write>>,
}

impl BoxedStdio {
    pub fn new(input: Box<dyn std::io::Read>, output: Box<dyn std::io::Write>) -> Self {
        BoxedStdio { input: std::io::BufReader::new(input), output, error: None }
    }

    /// Supply the standard-error writer for this handle (SPEC 10.6).
    pub fn with_error(mut self, error: Box<dyn std::io::Write>) -> Self {
        self.error = Some(error);
        self
    }

    /// 'ScriptStdio' over the process stdin/stdout.
    pub fn process() -> Self {
        BoxedStdio::new(Box::new(std::io::stdin()), Box::new(std::io::stdout()))
    }
}

impl ScriptStdio for BoxedStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error> {
        use std::io::BufRead;
        self.input.read_line(buf)
    }
    fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.output.write_all(text.as_bytes())
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.output.flush()
    }
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        match &mut self.error {
            Some(error) => error.write_all(text.as_bytes()),
            None => std::io::stderr().write_all(text.as_bytes()),
        }
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        match &mut self.error {
            Some(error) => error.flush(),
            None => std::io::stderr().flush(),
        }
    }
}

pub type CallbackScope = RefCell<HashMap<u64, Value>>;

thread_local! {
    /// Thread-local registry of callback scopes created on this thread.
    /// A Callback is a Send + Sync token so it may be stored inside a
    /// Shared host value (SPEC 10.6/10.7), while the actual script
    /// callees stay isolate-thread-local values: resolve() looks the
    /// token up only on the originating thread, and callbacks invoked
    /// from another thread/isolate fail with a catchable host error.
    static CALLBACK_SCOPES: RefCell<HashMap<u64, Weak<CallbackScope>>> =
        RefCell::new(HashMap::new());
}

static NEXT_CALLBACK_SCOPE_TOKEN: AtomicU64 = AtomicU64::new(1);

fn register_callback_scope(scope: Weak<CallbackScope>) -> u64 {
    let token = NEXT_CALLBACK_SCOPE_TOKEN.fetch_add(1, Ordering::SeqCst);
    CALLBACK_SCOPES.with(|cell| {
        let mut map = cell.borrow_mut();
        map.retain(|_, weak| weak.upgrade().is_some());
        map.insert(token, scope);
    });
    token
}

fn callback_scope_dead() -> HostError {
    HostError::host("callback scope is no longer alive")
}

#[derive(Debug, Clone)]
pub struct Callback {
    /// Thread-local scope token registered on the origin thread; no
    /// local Rc/RefCell reference lives in the Callback itself.
    scope_token: u64,
    interpreter_id: u64,
    id: u64,
    origin_thread: std::thread::ThreadId,
}

impl Callback {
    #[doc(hidden)]
    pub fn scope_owned(scope: Weak<CallbackScope>, interpreter_id: u64, id: u64) -> Callback {
        Callback {
            scope_token: register_callback_scope(scope),
            interpreter_id,
            id,
            origin_thread: std::thread::current().id(),
        }
    }
    #[doc(hidden)]
    pub fn scope_owned_with_thread(scope: Weak<CallbackScope>, interpreter_id: u64, id: u64, origin_thread: std::thread::ThreadId) -> Callback {
        Callback {
            scope_token: register_callback_scope(scope),
            interpreter_id,
            id,
            origin_thread,
        }
    }
    pub fn interpreter_id(&self) -> u64 { self.interpreter_id }
    pub fn origin_thread_id(&self) -> std::thread::ThreadId { self.origin_thread }
    pub fn check_origin_interpreter(&self, interpreter_id: u64) -> Result<(), HostError> {
        if self.interpreter_id != interpreter_id {
            return Err(HostError::host("callback belongs to a different interpreter"));
        }
        Ok(())
    }
    pub fn check_origin_thread(&self) -> Result<(), HostError> {
        if self.origin_thread != std::thread::current().id() {
            return Err(HostError::host("callback belongs to a different thread"));
        }
        Ok(())
    }
    pub fn check_origin(&self, interpreter_id: u64) -> Result<(), HostError> {
        self.check_origin_interpreter(interpreter_id)?;
        self.check_origin_thread()
    }
    pub fn resolve(&self) -> Result<Value, HostError> {
        if self.origin_thread != std::thread::current().id() {
            return Err(HostError::host("callback belongs to a different thread"));
        }
        CALLBACK_SCOPES.with(|cell| {
            let map = cell.borrow();
            let weak = map.get(&self.scope_token).ok_or_else(callback_scope_dead)?;
            let scope = weak.upgrade().ok_or_else(callback_scope_dead)?;
            let borrowed = scope.borrow();
            borrowed.get(&self.id).cloned().ok_or_else(callback_scope_dead)
        })
    }
}

fn expected_err(expected: &str, value: &Value) -> HostError {
    HostError::type_error(format!("expected {}, got {}", expected, value.type_name()))
}

impl Value {
    pub fn as_i64(&self) -> Result<i64, HostError> {
        match self {
            Value::Number(Number::Int(i)) => Ok(*i),
            other => Err(expected_err("integer", other)),
        }
    }
    pub fn as_f64(&self) -> Result<f64, HostError> {
        match self {
            Value::Number(n) => Ok(n.as_f64()),
            other => Err(expected_err("number", other)),
        }
    }
    pub fn as_bool(&self) -> Result<bool, HostError> {
        match self {
            Value::Bool(b) => Ok(*b),
            other => Err(expected_err("bool", other)),
        }
    }
    pub fn as_str(&self) -> Result<&str, HostError> {
        match self {
            Value::Str(s) => Ok(s.as_str()),
            other => Err(expected_err("string", other)),
        }
    }
    pub fn as_string(&self) -> Result<String, HostError> { Ok(self.as_str()?.to_string()) }
    pub fn as_bytes(&self) -> Result<&[u8], HostError> {
        match self {
            Value::Bytes(data) => Ok(data.as_slice()),
            other => Err(expected_err("bytes", other)),
        }
    }
    pub fn as_bytes_vec(&self) -> Result<Vec<u8>, HostError> { Ok(self.as_bytes()?.to_vec()) }
    pub fn as_list_slice(&self) -> Result<&[Value], HostError> {
        match self {
            Value::List(items) => Ok(items.as_slice()),
            other => Err(expected_err("list", other)),
        }
    }
    pub fn as_list(&self) -> Result<Vec<Value>, HostError> { Ok(self.as_list_slice()?.to_vec()) }
    pub fn as_map_slice(&self) -> Result<&[(Value, Value)], HostError> {
        match self {
            Value::Map(pairs) => Ok(pairs.as_slice()),
            other => Err(expected_err("map", other)),
        }
    }
    pub fn as_map(&self) -> Result<Vec<(Value, Value)>, HostError> { Ok(self.as_map_slice()?.to_vec()) }
    pub fn checked_map(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
        Value::map(pairs)
    }
}

pub fn to_i64(value: &Value) -> Result<i64, HostError> { value.as_i64() }
pub fn to_f64(value: &Value) -> Result<f64, HostError> { value.as_f64() }
pub fn to_bool(value: &Value) -> Result<bool, HostError> { value.as_bool() }
pub fn to_string(value: &Value) -> Result<String, HostError> { value.as_string() }
pub fn to_bytes(value: &Value) -> Result<Vec<u8>, HostError> { value.as_bytes_vec() }
pub fn to_list(value: &Value) -> Result<Vec<Value>, HostError> { value.as_list() }
pub fn to_map(value: &Value) -> Result<Vec<(Value, Value)>, HostError> { value.as_map() }
pub fn map_value(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> { Value::checked_map(pairs) }

const KEYWORDS: &[&str] = &[
    "function", "if", "else", "while", "for", "in", "return", "break", "continue",
    "true", "false", "none", "and", "or", "not", "record", "try", "catch",
    "finally", "throw", "enum", "match", "elif", "import", "from", "as",
];

pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn is_valid_export_name(name: &str) -> bool {
    is_valid_identifier(name) && !KEYWORDS.contains(&name)
}

fn is_valid_dotted_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_valid_export_name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    ReadOnly,
    Mutating,
    /// Async host operation (SPEC 10.6/10.7): calling the method
    /// behaves like calling an `async function` — the producer runs
    /// at task start and yields a `HostOp`, never a synchronous
    /// result. Host methods act through the shared handle either
    /// way, so `Async` replaces (not combines with) the other kinds.
    Async,
}

impl MethodKind {
    pub fn is_async(&self) -> bool {
        matches!(self, MethodKind::Async)
    }
    pub fn is_read_only(&self) -> bool {
        matches!(self, MethodKind::ReadOnly)
    }
    pub fn is_mutating(&self) -> bool {
        matches!(self, MethodKind::Mutating)
    }
}

/// How a host value crosses an isolate boundary (SPEC 10.6/10.7).
/// Local (default): belongs to one isolate, rejected by transfers.
/// Transfer: descriptor transfer/restore produce an independent local
/// handle in the destination; source/destination share no state.
/// Shared: Send+Sync state with internal synchronization; every
/// isolate gets another handle to the same thread-safe resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransferPolicy {
    #[default]
    Local,
    Transfer,
    Shared,
}

impl TransferPolicy {
    pub fn name(&self) -> &'static str {
        match self {
            TransferPolicy::Local => "local",
            TransferPolicy::Transfer => "transfer",
            TransferPolicy::Shared => "shared",
        }
    }
}

pub type HostMethodFn<T> = fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult;
/// (Async producer shape: see `AsyncHostMethodFn` above.)
pub type HostPropertyFn<T> = fn(&mut dyn HostContext, &T) -> NativeResult;
pub type HostDisplayFn<T> = fn(&T) -> String;
pub type HostEqFn<T> = fn(&T, &T) -> bool;
pub type HostHashFn<T> = fn(&T) -> u64;
pub type HostStepFn<T> = fn(&T) -> Result<Option<Value>, HostError>;
pub type HostCloseFn<T> = fn(&T) -> Result<(), HostError>;
/// Transfer half of a Transfer descriptor: copy an independent
/// Send+Sync payload out of the source value. The snapshot stores it
/// behind an Arc so one snapshot can materialize repeatedly.
pub type HostTransferFn<T> = fn(&T) -> Result<Arc<dyn Any + Send + Sync>, HostError>;
/// Restore half: build an independent destination T from the borrowed
/// snapshot payload (downcast to the payload type transfer produced).
/// Errors are catchable HostErrors and abort materialization atomically.
pub type HostRestoreFn<T> = fn(&dyn Any) -> Result<T, HostError>;

type ErasedMethodFn = Arc<dyn Fn(&mut dyn HostContext, &dyn Any, &[Value]) -> NativeResult + Send + Sync>;
type ErasedAsyncMethodFn = Arc<
    dyn Fn(&mut dyn HostContext, &dyn Any, &[Value]) -> Result<AsyncNativeStart, HostError> + Send + Sync,
>;
type ErasedPropertyFn = Arc<dyn Fn(&mut dyn HostContext, &dyn Any) -> NativeResult + Send + Sync>;
type ErasedDisplayFn = Arc<dyn Fn(&dyn Any) -> String + Send + Sync>;
type ErasedEqFn = Arc<dyn Fn(&dyn Any, &dyn Any) -> bool + Send + Sync>;
type ErasedHashFn = Arc<dyn Fn(&dyn Any) -> u64 + Send + Sync>;
type ErasedStepFn = Arc<dyn Fn(&dyn Any) -> Result<Option<Value>, HostError> + Send + Sync>;
type ErasedCloseFn = Arc<dyn Fn(&dyn Any) -> Result<(), HostError> + Send + Sync>;
type ErasedTransferFn = Arc<dyn Fn(&dyn Any) -> Result<Arc<dyn Any + Send + Sync>, HostError> + Send + Sync>;
type ErasedRestoreFn = Arc<dyn Fn(&dyn Any) -> Result<Box<dyn Any>, HostError> + Send + Sync>;

#[derive(Clone)]
struct ErasedMethod {
    name: String,
    arity: Arity,
    kind: MethodKind,
    /// Synchronous producer; `None` exactly when `kind` is `Async`.
    func: Option<ErasedMethodFn>,
    /// Async producer; `Some` exactly when `kind` is `Async`.
    async_func: Option<ErasedAsyncMethodFn>,
}

#[derive(Clone)]
struct ErasedProperty {
    name: String,
    func: ErasedPropertyFn,
}

#[derive(Debug, Clone)]
pub struct HostMethodInfo {
    pub name: String,
    pub arity: Arity,
    pub kind: MethodKind,
}

#[derive(Clone)]
pub struct HostDescriptor {
    name: String,
    type_id: TypeId,
    display: Option<ErasedDisplayFn>,
    // Declaration order, kept for order-preserving introspection
    // (method_names/async_method_names/Debug). Hot lookup goes
    // through the indexes below, never a scan of these vectors.
    methods: Vec<ErasedMethod>,
    properties: Vec<ErasedProperty>,
    // Name -> position in methods, built once in HostType::build
    // (build rejects duplicates, so positions are unique). Behind an
    // Arc so cloning a descriptor (shared-handle bridge) shares the
    // index instead of deep-cloning every key.
    method_index: Arc<HashMap<String, usize>>,
    // Name -> position in properties; same discipline as method_index.
    property_index: Arc<HashMap<String, usize>>,
    eq: Option<ErasedEqFn>,
    hash: Option<ErasedHashFn>,
    step: Option<ErasedStepFn>,
    close: Option<ErasedCloseFn>,
    transfer_policy: TransferPolicy,
    transfer: Option<ErasedTransferFn>,
    restore: Option<ErasedRestoreFn>,
}

impl std::fmt::Debug for HostDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostDescriptor")
            .field("name", &self.name)
            .field("methods", &self.methods.iter().map(|m| m.name.as_str()).collect::<Vec<_>>())
            .field("is_iterator", &self.step.is_some())
            .field("has_close", &self.close.is_some())
            .field("transfer_policy", &self.transfer_policy)
            .finish()
    }
}

impl HostDescriptor {
    pub fn name(&self) -> &str { &self.name }
    pub fn is_iterator(&self) -> bool { self.step.is_some() }
    pub fn has_close(&self) -> bool { self.close.is_some() }
    pub fn has_value_equality(&self) -> bool { self.eq.is_some() }
    // Indexed method lookup returning a reference (no String clone
    // on the hot path); None when undeclared.
    fn method_entry(&self, name: &str) -> Option<&ErasedMethod> {
        self.method_index.get(name).map(|&i| &self.methods[i])
    }
    fn property_entry(&self, name: &str) -> Option<&ErasedProperty> {
        self.property_index.get(name).map(|&i| &self.properties[i])
    }
    pub fn method(&self, name: &str) -> Option<HostMethodInfo> {
        self.method_entry(name).map(|m| HostMethodInfo {
            name: m.name.clone(),
            arity: m.arity,
            kind: m.kind,
        })
    }
    pub fn method_names(&self) -> Vec<String> {
        self.methods.iter().map(|m| m.name.clone()).collect()
    }
    /// Method classification by name (`Async` for async producers),
    /// or `None` when the descriptor declares no such method.
    pub fn method_kind(&self, name: &str) -> Option<MethodKind> {
        self.method_entry(name).map(|m| m.kind)
    }
    pub fn is_async_method(&self, name: &str) -> bool {
        self.method_kind(name) == Some(MethodKind::Async)
    }
    pub fn async_method_names(&self) -> Vec<String> {
        self.methods
            .iter()
            .filter(|m| m.kind.is_async())
            .map(|m| m.name.clone())
            .collect()
    }
    pub fn transfer_policy(&self) -> TransferPolicy { self.transfer_policy }
    pub fn is_local(&self) -> bool { self.transfer_policy == TransferPolicy::Local }
    pub fn is_transfer(&self) -> bool { self.transfer_policy == TransferPolicy::Transfer }
    pub fn is_shared(&self) -> bool { self.transfer_policy == TransferPolicy::Shared }
    pub(crate) fn arc_clone(&self) -> Arc<HostDescriptor> { Arc::new(self.clone()) }
    fn check_value_type<T: 'static>(&self) -> Result<(), HostError> {
        if TypeId::of::<T>() != self.type_id {
            return Err(HostError::host(format!("host type descriptor '{}' does not match the value type", self.name)));
        }
        Ok(())
    }
    pub fn wrap<T: 'static>(self: &Rc<Self>, value: T) -> Result<Value, HostError> {
        self.check_value_type::<T>()?;
        if self.transfer_policy == TransferPolicy::Shared {
            return Err(HostError::host(format!("host type '{}' is Shared; use wrap_shared() to create a shared handle", self.name)));
        }
        Ok(Value::Host(Rc::new(HostValue::local(self.clone(), Box::new(value)))))
    }
    pub fn wrap_shared<T: 'static + Send + Sync>(self: &Rc<Self>, value: T) -> Result<Value, HostError> {
        self.wrap_shared_arc(Arc::new(value))
    }
    pub fn wrap_shared_arc<T: 'static + Send + Sync>(self: &Rc<Self>, value: Arc<T>) -> Result<Value, HostError> {
        let handle = self.make_shared_handle_arc(value)?;
        Ok(Value::Host(Rc::new(HostValue::from_shared(self.clone(), handle))))
    }
    pub fn make_shared_handle<T: 'static + Send + Sync>(self: &Rc<Self>, value: T) -> Result<SharedHostHandle, HostError> {
        self.make_shared_handle_arc(Arc::new(value))
    }
    pub fn make_shared_handle_arc<T: 'static + Send + Sync>(self: &Rc<Self>, value: Arc<T>) -> Result<SharedHostHandle, HostError> {
        self.check_value_type::<T>()?;
        if self.transfer_policy != TransferPolicy::Shared {
            return Err(HostError::host(format!("host type '{}' is not Shared (policy: {})", self.name, self.transfer_policy.name())));
        }
        let state: Arc<dyn SharedStateErased> = Arc::new(SharedStateBox { value });
        Ok(SharedHostHandle::new(self.arc_clone(), state))
    }
    pub(crate) fn transfer_state(&self, state: &dyn Any) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
        match &self.transfer {
            Some(f) => f(state),
            None => Err(HostError::host(format!("host type '{}' declares Transfer policy without a transfer function", self.name))),
        }
    }
    pub fn restore_wrapped(self: &Rc<Self>, payload: &dyn Any) -> Result<Value, HostError> {
        let boxed = match &self.restore {
            Some(f) => f(payload)?,
            None => return Err(HostError::host(format!("host type '{}' declares Transfer policy without a restore function", self.name))),
        };
        Ok(Value::Host(Rc::new(HostValue::local(self.clone(), boxed))))
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.eq.is_some() != self.hash.is_some() {
            return Err(format!("host type '{}' declares value equality without a hash function", self.name));
        }
        match self.transfer_policy {
            TransferPolicy::Transfer if self.transfer.is_none() || self.restore.is_none() => {
                return Err(format!("host type '{}' declares Transfer policy without transfer and restore functions", self.name));
            }
            TransferPolicy::Local | TransferPolicy::Shared if self.transfer.is_some() || self.restore.is_some() => {
                return Err(format!("host type '{}' declares transfer functions without Transfer policy", self.name));
            }
            _ => {}
        }
        Ok(())
    }

    fn display_of(&self, state: &dyn Any) -> String {
        match &self.display {
            Some(f) => f(state),
            None => format!("<host {}>", self.name),
        }
    }
}

pub(crate) trait SharedStateErased: Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn as_t_any(&self) -> &dyn Any;
}

struct SharedStateBox<T: 'static> {
    value: Arc<T>,
}

impl<T: 'static + Send + Sync> SharedStateErased for SharedStateBox<T> {
    fn as_any(&self) -> &dyn Any { self }
    fn as_t_any(&self) -> &dyn Any { &*self.value }
}

struct SharedInner {
    descriptor: Arc<HostDescriptor>,
    state: Arc<dyn SharedStateErased>,
    closed: AtomicBool,
    exhausted: AtomicBool,
}

/// Strong, thread-safe handle to a Shared host resource (SPEC 10.6/10.7).
/// Clones reference the same resource; transfer snapshots store clones,
/// so dropping a snapshot deterministically releases its reference.
/// The handle itself is Send+Sync and can be used from any thread via
/// call_method/property/step with a thread-local HostContext.
#[derive(Clone)]
pub struct SharedHostHandle {
    inner: Arc<SharedInner>,
}

impl std::fmt::Debug for SharedHostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedHostHandle")
            .field("type", &self.inner.descriptor.name)
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl SharedHostHandle {
    pub(crate) fn new(descriptor: Arc<HostDescriptor>, state: Arc<dyn SharedStateErased>) -> Self {
        SharedHostHandle { inner: Arc::new(SharedInner { descriptor, state, closed: AtomicBool::new(false), exhausted: AtomicBool::new(false) }) }
    }
    pub fn descriptor(&self) -> &Arc<HostDescriptor> { &self.inner.descriptor }
    pub fn type_name(&self) -> &str { &self.inner.descriptor.name }
    pub fn transfer_policy(&self) -> TransferPolicy { TransferPolicy::Shared }
    pub fn is_closed(&self) -> bool { self.inner.closed.load(Ordering::SeqCst) }
    pub fn is_exhausted(&self) -> bool { self.inner.exhausted.load(Ordering::SeqCst) }
    pub fn strong_count(&self) -> usize { Arc::strong_count(&self.inner) }
    pub fn same_resource(&self, other: &SharedHostHandle) -> bool { Arc::ptr_eq(&self.inner, &other.inner) }
    pub(crate) fn identity_ptr(&self) -> usize { Arc::as_ptr(&self.inner) as usize }
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.inner.state.as_any().downcast_ref::<SharedStateBox<T>>().map(|b| &*b.value)
    }
    pub fn downcast_arc<T: 'static + Send + Sync>(&self) -> Option<Arc<T>> {
        self.inner.state.as_any().downcast_ref::<SharedStateBox<T>>().map(|b| b.value.clone())
    }
    pub fn to_value(&self) -> Value {
        Value::Host(Rc::new(HostValue::from_shared(Rc::new((*self.inner.descriptor).clone()), self.clone())))
    }
    pub fn to_value_with_descriptor(&self, descriptor: Rc<HostDescriptor>) -> Value {
        Value::Host(Rc::new(HostValue::from_shared(descriptor, self.clone())))
    }
    fn host_value(&self) -> Rc<HostValue> {
        Rc::new(HostValue::from_shared(Rc::new((*self.inner.descriptor).clone()), self.clone()))
    }
    pub fn call_method(&self, ctx: &mut dyn HostContext, method: &str, args: &[Value]) -> NativeResult {
        self.host_value().call_method(ctx, method, args)
    }
    pub fn property(&self, ctx: &mut dyn HostContext, name: &str) -> NativeResult {
        self.host_value().property(ctx, name)
    }
    pub fn step(&self) -> Result<Option<Value>, HostError> {
        self.host_value().step()
    }
}

struct HostFlags {
    closed: AtomicBool,
    exhausted: AtomicBool,
}

enum HostValueKind {
    Local { state: Box<dyn Any>, flags: Arc<HostFlags> },
    Shared(SharedHostHandle),
}

pub struct HostValue {
    descriptor: Rc<HostDescriptor>,
    kind: HostValueKind,
}

impl std::fmt::Debug for HostValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostValue")
            .field("type", &self.descriptor.name)
            .field("closed", &self.is_closed())
            .field("transfer_policy", &self.descriptor.transfer_policy)
            .finish_non_exhaustive()
    }
}

impl HostValue {
    pub(crate) fn local(descriptor: Rc<HostDescriptor>, state: Box<dyn Any>) -> Self {
        HostValue { descriptor, kind: HostValueKind::Local { state, flags: Arc::new(HostFlags { closed: AtomicBool::new(false), exhausted: AtomicBool::new(false) }) } }
    }
    pub(crate) fn from_shared(descriptor: Rc<HostDescriptor>, handle: SharedHostHandle) -> Self {
        HostValue { descriptor, kind: HostValueKind::Shared(handle) }
    }
    pub fn descriptor(&self) -> &Rc<HostDescriptor> { &self.descriptor }
    pub fn descriptor_type_id(&self) -> TypeId { self.descriptor.type_id }
    pub fn type_name(&self) -> &str { &self.descriptor.name }
    pub fn transfer_policy(&self) -> TransferPolicy { self.descriptor.transfer_policy }
    pub fn is_shared(&self) -> bool { matches!(self.kind, HostValueKind::Shared(_)) }
    pub fn shared_handle(&self) -> Option<SharedHostHandle> {
        match &self.kind { HostValueKind::Shared(h) => Some(h.clone()), HostValueKind::Local { .. } => None }
    }
    fn closed_flag(&self) -> &AtomicBool {
        match &self.kind {
            HostValueKind::Local { flags, .. } => &flags.closed,
            HostValueKind::Shared(h) => &h.inner.closed,
        }
    }
    fn exhausted_flag(&self) -> &AtomicBool {
        match &self.kind {
            HostValueKind::Local { flags, .. } => &flags.exhausted,
            HostValueKind::Shared(h) => &h.inner.exhausted,
        }
    }
    pub fn is_closed(&self) -> bool { self.closed_flag().load(Ordering::SeqCst) }
    pub fn is_exhausted(&self) -> bool { self.exhausted_flag().load(Ordering::SeqCst) }
    fn state_any(&self) -> &dyn Any {
        match &self.kind {
            HostValueKind::Local { state, .. } => &**state,
            HostValueKind::Shared(h) => h.inner.state.as_t_any(),
        }
    }
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        match &self.kind {
            HostValueKind::Local { state, .. } => state.downcast_ref::<T>(),
            HostValueKind::Shared(h) => h.downcast_ref::<T>(),
        }
    }
    pub fn state(&self) -> &dyn Any { self.state_any() }
    pub fn display_string(&self) -> String { self.descriptor.display_of(self.state_any()) }
    pub fn hash_value(&self) -> Option<u64> {
        self.descriptor.hash.as_ref().map(|h| h(self.state_any()))
    }
    pub(crate) fn values_equal_to(&self, other: &HostValue) -> bool {
        if self.descriptor.type_id != other.descriptor.type_id || self.descriptor.name != other.descriptor.name {
            return false;
        }
        if let (Some(a), Some(b)) = (self.shared_handle(), other.shared_handle()) {
            if a.same_resource(&b) { return true; }
        }
        match (&self.descriptor.eq, &other.descriptor.eq) {
            (Some(eq), Some(_)) => eq(self.state_any(), other.state_any()),
            _ => false,
        }
    }
    fn closed_error(&self) -> HostError {
        HostError::host(format!("host value of type '{}' is closed", self.descriptor.name))
    }
    pub fn transfer_payload(&self) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
        if self.descriptor.transfer_policy != TransferPolicy::Transfer {
            return Err(HostError::host(format!("host type '{}' does not declare Transfer policy", self.descriptor.name)));
        }
        self.descriptor.transfer_state(self.state_any())
    }
    pub fn call_method(&self, ctx: &mut dyn HostContext, method: &str, args: &[Value]) -> NativeResult {
        let desc = &self.descriptor;
        if method == "close" && desc.has_close() {
            Arity::Exact(0).check("close", args.len())?;
            if self.is_closed() { return Ok(Value::None); }
            let result = match &desc.close {
                Some(f) => f(self.state_any()),
                None => unreachable!("has_close checked above"),
            };
            self.closed_flag().store(true, Ordering::SeqCst);
            return result.map(|_| Value::None);
        }
        if method == "next" && desc.is_iterator() {
            Arity::Exact(0).check("next", args.len())?;
            return match self.step()? {
                Some(v) => Ok(Value::list(vec![Value::Bool(true), v])),
                None => Ok(Value::list(vec![Value::Bool(false), Value::None])),
            };
        }
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, args.len())?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if m.kind.is_async() {
            return Err(HostError::host(format!(
                "async host method '{}' on '{}' cannot be called synchronously: the executor bridge starts it as a lazy task (use start_async_method)",
                method, desc.name
            )));
        }
        match &m.func {
            Some(f) => f(ctx, self.state_any(), args),
            None => Err(HostError::host(format!(
                "host method '{}' on '{}' has no synchronous producer",
                method, desc.name
            ))),
        }
    }
    /// True when `method` is declared async on this value's descriptor.
    pub fn is_async_method(&self, method: &str) -> bool {
        self.descriptor.is_async_method(method)
    }
    /// Call-site validation for an async host method (SPEC 10.6): the
    /// method must exist, be declared async, match the declared arity,
    /// and the handle must not be closed. The executor bridge runs this
    /// immediately when the method is called, before returning the
    /// unstarted lazy task; the producer is NOT invoked here.
    pub fn check_async_method_call(&self, method: &str, arg_count: usize) -> Result<(), HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, arg_count)?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if !m.kind.is_async() {
            return Err(HostError::host(format!(
                "host method '{}' on '{}' is not async; use call_method",
                method, desc.name
            )));
        }
        Ok(())
    }
    /// Single-lookup async classification + validation for executor
    /// bridges (SPEC 10.6): returns Ok(true) only when the method is
    /// declared async and passes the same arity-then-closed checks as
    /// check_async_method_call. Returns Ok(false) for missing or
    /// non-async methods without arity/closed errors, so synchronous
    /// dispatch (call_method) remains authoritative for those cases:
    /// overall error kind/message and validation order at the call
    /// site are unchanged, while an async call site now does one
    /// indexed lookup instead of is_async_method plus
    /// check_async_method_call.
    pub fn check_async_method_call_if_async(
        &self,
        method: &str,
        arg_count: usize,
    ) -> Result<bool, HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Ok(false);
        };
        if !m.kind.is_async() {
            return Ok(false);
        }
        m.arity.check(method, arg_count)?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        Ok(true)
    }
    /// Start an async host method (SPEC 10.6): the executor bridge
    /// entry point, invoked at task start. Arity is checked here (the
    /// bridge contract), closed handles are rejected, and the
    /// producer runs now — at task start — so it can extract owned
    /// arguments before returning `Pending`. Calling this on a
    /// synchronous or unknown method is a host error, never a fake
    /// synchronous result.
    pub fn start_async_method(
        &self,
        ctx: &mut dyn HostContext,
        method: &str,
        args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, args.len())?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if !m.kind.is_async() {
            return Err(HostError::host(format!(
                "host method '{}' on '{}' is not async; use call_method",
                method, desc.name
            )));
        }
        match &m.async_func {
            Some(f) => f(ctx, self.state_any(), args),
            None => Err(HostError::host(format!(
                "async host method '{}' on '{}' has no producer",
                method, desc.name
            ))),
        }
    }
    pub fn property(&self, ctx: &mut dyn HostContext, name: &str) -> NativeResult {
        if self.is_closed() { return Err(self.closed_error()); }
        match self.descriptor.property_entry(name) {
            Some(p) => (p.func)(ctx, self.state_any()),
            None => Err(HostError::type_error(format!("host has no attribute '{}' (methods must be called)", name))),
        }
    }
    pub fn has_property(&self, name: &str) -> bool {
        self.descriptor.property_entry(name).is_some()
    }
    pub fn step(&self) -> Result<Option<Value>, HostError> {
        if self.is_closed() { return Err(self.closed_error()); }
        if self.is_exhausted() { return Ok(None); }
        let step = match &self.descriptor.step {
            Some(s) => s,
            None => return Err(HostError::type_error("host value is not an iterator")),
        };
        let result = step(self.state_any())?;
        if result.is_none() { self.exhausted_flag().store(true, Ordering::SeqCst); }
        Ok(result)
    }
}


pub struct HostType<T> {
    name: String,
    display: Option<HostDisplayFn<T>>,
    methods: Vec<(String, Arity, MethodKind, HostMethodFn<T>)>,
    async_methods: Vec<(String, Arity, AsyncHostMethodFn<T>)>,
    properties: Vec<(String, HostPropertyFn<T>)>,
    eq: Option<HostEqFn<T>>,
    hash: Option<HostHashFn<T>>,
    step: Option<HostStepFn<T>>,
    close: Option<HostCloseFn<T>>,
    transfer_policy_field: TransferPolicy,
    transfer: Option<HostTransferFn<T>>,
    restore: Option<HostRestoreFn<T>>,
    shared_declared: bool,
}

impl<T: 'static> HostType<T> {
    pub fn new(name: impl Into<String>) -> Self {
        HostType {
            name: name.into(),
            display: None,
            methods: Vec::new(),
            async_methods: Vec::new(),
            properties: Vec::new(),
            eq: None,
            hash: None,
            step: None,
            close: None,
            transfer_policy_field: TransferPolicy::Local,
            transfer: None,
            restore: None,
            shared_declared: false,
        }
    }
    pub fn display(mut self, f: HostDisplayFn<T>) -> Self { self.display = Some(f); self }
    pub fn method(mut self, name: impl Into<String>, arity: Arity, kind: MethodKind, f: HostMethodFn<T>) -> Self {
        self.methods.push((name.into(), arity, kind, f));
        self
    }
    pub fn read_only_method(self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.method(name, arity, MethodKind::ReadOnly, f)
    }
    pub fn mutating_method(self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.method(name, arity, MethodKind::Mutating, f)
    }
    /// Declare an async method (SPEC 10.6): `f` is the producer run
    /// at task start; it must extract owned arguments and return an
    /// immediate result or a pending `HostOp` (see `HostOp`).
    /// Classified `MethodKind::Async` in the built descriptor.
    pub fn async_method(mut self, name: impl Into<String>, arity: Arity, f: AsyncHostMethodFn<T>) -> Self {
        self.async_methods.push((name.into(), arity, f));
        self
    }
    pub fn property(mut self, name: impl Into<String>, f: HostPropertyFn<T>) -> Self {
        self.properties.push((name.into(), f));
        self
    }
    pub fn value_equality(mut self, eq: HostEqFn<T>, hash: HostHashFn<T>) -> Self {
        self.eq = Some(eq);
        self.hash = Some(hash);
        self
    }
    pub fn equality(mut self, eq: HostEqFn<T>) -> Self { self.eq = Some(eq); self }
    pub fn hash(mut self, hash: HostHashFn<T>) -> Self { self.hash = Some(hash); self }
    pub fn identity_equality(mut self) -> Self { self.eq = None; self.hash = None; self }
    pub fn iterator(mut self, step: HostStepFn<T>) -> Self { self.step = Some(step); self }
    pub fn close(mut self, f: HostCloseFn<T>) -> Self { self.close = Some(f); self }
    pub fn local(mut self) -> Self {
        self.transfer_policy_field = TransferPolicy::Local;
        self.transfer = None; self.restore = None; self.shared_declared = false;
        self
    }
    pub fn transfer_policy(mut self, policy: TransferPolicy) -> Self {
        self.transfer_policy_field = policy;
        if policy == TransferPolicy::Local { self.transfer = None; self.restore = None; self.shared_declared = false; }
        self
    }
    pub fn transfer(mut self, transfer: HostTransferFn<T>, restore: HostRestoreFn<T>) -> Self {
        self.transfer_policy_field = TransferPolicy::Transfer;
        self.transfer = Some(transfer); self.restore = Some(restore); self.shared_declared = false;
        self
    }
    pub fn build(self) -> Result<Rc<HostDescriptor>, HostError> {
        if self.name.is_empty() {
            return Err(HostError::host("host type name must not be empty"));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let declared: Vec<(&String, &Arity)> = self
            .methods
            .iter()
            .map(|(name, arity, _, _)| (name, arity))
            .chain(self.async_methods.iter().map(|(name, arity, _)| (name, arity)))
            .collect();
        for (name, arity) in declared {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!("invalid method name '{}' in host type '{}'", name, self.name)));
            }
            if name == "copy" {
                return Err(HostError::host(format!(
                    "host type '{}' cannot declare method 'copy' (copy() is the any-value method)",
                    self.name
                )));
            }
            if !seen.insert(name.as_str()) {
                return Err(HostError::host(format!("host type '{}' declares duplicate method '{}'", self.name, name)));
            }
            arity.validate().map_err(|e| HostError::host(format!("invalid arity for method '{}' in host type '{}': {}", name, self.name, e.message())))?;
        }
        let mut seen_props: HashSet<&str> = HashSet::new();
        for (name, _) in &self.properties {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!("invalid property name '{}' in host type '{}'", name, self.name)));
            }
            if !seen_props.insert(name.as_str()) {
                return Err(HostError::host(format!("host type '{}' declares duplicate property '{}'", self.name, name)));
            }
        }
        if self.eq.is_some() != self.hash.is_some() {
            return Err(HostError::host(format!(
                "host type '{}' declares value equality without a hash function",
                self.name
            )));
        }
        if self.transfer_policy_field == TransferPolicy::Transfer && (self.transfer.is_none() || self.restore.is_none()) {
            return Err(HostError::host(format!("host type '{}' declares Transfer policy without transfer and restore functions", self.name)));
        }
        if self.transfer_policy_field == TransferPolicy::Shared && !self.shared_declared {
            return Err(HostError::host(format!("host type '{}' cannot declare Shared policy without Send + Sync state; use shared() on a HostType<T> where T: Send + Sync", self.name)));
        }
        if self.transfer_policy_field != TransferPolicy::Transfer && (self.transfer.is_some() || self.restore.is_some()) {
            return Err(HostError::host(format!("host type '{}' declares transfer functions without Transfer policy", self.name)));
        }
        let display = self.display.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => "<host>".to_string(),
            }) as ErasedDisplayFn
        });
        let mut methods: Vec<ErasedMethod> = self.methods.into_iter().map(|(name, arity, kind, f)| ErasedMethod {
            name,
            arity,
            kind,
            func: Some(Arc::new(move |ctx: &mut dyn HostContext, state: &dyn Any, args: &[Value]| {
                match state.downcast_ref::<T>() {
                    Some(t) => f(ctx, t, args),
                    None => Err(HostError::host("host value has unexpected type")),
                }
            })),
            async_func: None,
        }).collect();
        methods.extend(self.async_methods.into_iter().map(|(name, arity, f)| ErasedMethod {
            name,
            arity,
            kind: MethodKind::Async,
            func: None,
            async_func: Some(Arc::new(move |ctx: &mut dyn HostContext, state: &dyn Any, args: &[Value]| {
                match state.downcast_ref::<T>() {
                    Some(t) => f(ctx, t, args),
                    None => Err(HostError::host("host value has unexpected type")),
                }
            })),
        }));
        let properties: Vec<ErasedProperty> = self.properties.into_iter().map(|(name, f)| ErasedProperty {
            name,
            func: Arc::new(move |ctx: &mut dyn HostContext, state: &dyn Any| {
                match state.downcast_ref::<T>() {
                    Some(t) => f(ctx, t),
                    None => Err(HostError::host("host value has unexpected type")),
                }
            }),
        }).collect();
        let eq = self.eq.map(|f| {
            Arc::new(move |a: &dyn Any, b: &dyn Any| match (a.downcast_ref::<T>(), b.downcast_ref::<T>()) {
                (Some(x), Some(y)) => f(x, y),
                _ => false,
            }) as ErasedEqFn
        });
        let hash = self.hash.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => 0,
            }) as ErasedHashFn
        });
        let step = self.step.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedStepFn
        });
        let close = self.close.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedCloseFn
        });
        let transfer = self.transfer.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedTransferFn
        });
        let restore = self.restore.map(|f| {
            Arc::new(move |payload: &dyn Any| f(payload).map(|t| Box::new(t) as Box<dyn Any>)) as ErasedRestoreFn
        });
        // Indexes are built once here; duplicate names were rejected
        // above, so each name maps to exactly its vector position.
        // The vectors above stay in declaration order for introspection.
        let method_index: Arc<HashMap<String, usize>> = Arc::new(
            methods.iter().enumerate().map(|(i, m)| (m.name.clone(), i)).collect(),
        );
        let property_index: Arc<HashMap<String, usize>> = Arc::new(
            properties.iter().enumerate().map(|(i, p)| (p.name.clone(), i)).collect(),
        );
        Ok(Rc::new(HostDescriptor {
            name: self.name,
            type_id: TypeId::of::<T>(),
            display,
            methods,
            properties,
            method_index,
            property_index,
            eq,
            hash,
            step,
            close,
            transfer_policy: self.transfer_policy_field,
            transfer,
            restore,
        }))
    }
    pub fn wrap(self, value: T) -> Result<Value, HostError> {
        self.build()?.wrap(value)
    }
}

fn async_native_not_wired(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Err(HostError::host(
        "async native function called synchronously: use the async host-operation bridge (NativeFnVal::start_async)",
    ))
}

impl<T: 'static + Send + Sync> HostType<T> {
    pub fn shared(mut self) -> Self {
        self.transfer_policy_field = TransferPolicy::Shared;
        self.transfer = None; self.restore = None; self.shared_declared = true;
        self
    }
    pub fn wrap_shared(self, value: Arc<T>) -> Result<Value, HostError> {
        self.build()?.wrap_shared_arc(value)
    }
    pub fn wrap_shared_value(self, value: T) -> Result<Value, HostError> {
        self.build()?.wrap_shared(value)
    }
    pub fn shared_handle(self, value: T) -> Result<SharedHostHandle, HostError> {
        self.build()?.make_shared_handle(value)
    }
}

#[derive(Debug)]
pub struct NativeFnVal {
    pub module: String,
    pub name: String,
    pub arity: Arity,
    /// Synchronous producer. For async values this is a stub that
    /// always errors: the real producer is `async_func` and must be
    /// invoked by the async bridge at task start, never here.
    pub func: NativeFn,
    /// Async producer, present exactly for async native values
    /// (SPEC 10.6). `None` for ordinary synchronous functions.
    pub async_func: Option<AsyncNativeFn>,
    pub interpreter_id: u64,
}

impl NativeFnVal {
    pub fn new_sync(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        func: NativeFn,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal { module: module.into(), name: name.into(), arity, func, async_func: None, interpreter_id }
    }
    pub fn new_async(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        func: AsyncNativeFn,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal {
            module: module.into(),
            name: name.into(),
            arity,
            func: async_native_not_wired,
            async_func: Some(func),
            interpreter_id,
        }
    }
    /// Start this async native value (SPEC 10.6 bridge entry, invoked
    /// at task start): arity is checked here, then the
    /// producer runs — at task start, never at call-site evaluation.
    /// Synchronous values are rejected; use `func` for those.
    pub fn start_async(
        &self,
        ctx: &mut dyn HostContext,
        args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        self.arity.check(&self.name, args.len())?;
        match self.async_func {
            Some(f) => f(ctx, args),
            None => Err(HostError::host(format!(
                "native function {} is not async; use its synchronous producer",
                self.qualified_name()
            ))),
        }
    }
    pub fn is_async(&self) -> bool {
        self.async_func.is_some()
    }
    pub fn is_sync(&self) -> bool {
        self.async_func.is_none()
    }
    pub fn qualified_name(&self) -> String { format!("{}.{}", self.module, self.name) }
    pub fn display(&self) -> String { format!("<native {}>", self.qualified_name()) }
}

#[derive(Debug, Clone)]
pub enum NativeExport {
    Function { name: String, arity: Arity, func: NativeFn },
    /// Async native callable (SPEC 10.6): calling it returns an
    /// unstarted lazy task; `func` is its producer, invoked by the
    /// bridge at task start after arity validation.
    AsyncFunction { name: String, arity: Arity, func: AsyncNativeFn },
    Constant { name: String, value: Value },
}

impl NativeExport {
    pub fn function(name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        NativeExport::Function { name: name.into(), arity, func }
    }
    pub fn async_function(name: impl Into<String>, arity: Arity, func: AsyncNativeFn) -> Self {
        NativeExport::AsyncFunction { name: name.into(), arity, func }
    }
    pub fn constant(name: impl Into<String>, value: Value) -> Self {
        NativeExport::Constant { name: name.into(), value }
    }
    pub fn name(&self) -> &str {
        match self {
            NativeExport::Function { name, .. } => name,
            NativeExport::AsyncFunction { name, .. } => name,
            NativeExport::Constant { name, .. } => name,
        }
    }
    pub fn is_async(&self) -> bool {
        matches!(self, NativeExport::AsyncFunction { .. })
    }
    pub fn is_function(&self) -> bool {
        matches!(self, NativeExport::Function { .. } | NativeExport::AsyncFunction { .. })
    }
    /// Declared arity for function exports (sync or async); `None`
    /// for constants.
    pub fn arity(&self) -> Option<Arity> {
        match self {
            NativeExport::Function { arity, .. } => Some(*arity),
            NativeExport::AsyncFunction { arity, .. } => Some(*arity),
            NativeExport::Constant { .. } => None,
        }
    }
}

pub fn validate_exports(module_name: &str, exports: &[NativeExport]) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for export in exports {
        let name = export.name();
        if !is_valid_export_name(name) {
            return Err(format!("invalid export name '{}' in native module '{}'", name, module_name));
        }
        if !seen.insert(name) {
            return Err(format!("duplicate export '{}' in native module '{}'", name, module_name));
        }
        if let Some(arity) = export.arity() {
            arity.validate().map_err(|e| format!("invalid arity for export '{}' in native module '{}': {}", name, module_name, e.message()))?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct NativeModule {
    name: String,
    exports: Vec<NativeExport>,
    host_types: Vec<Rc<HostDescriptor>>,
    init: Option<NativeInitFn>,
}

impl std::fmt::Debug for NativeModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeModule")
            .field("name", &self.name)
            .field("exports", &self.exports.iter().map(|e| e.name()).collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl NativeModule {
    pub fn new(name: impl Into<String>) -> Self {
        NativeModule { name: name.into(), exports: Vec::new(), host_types: Vec::new(), init: None }
    }
    pub fn function(mut self, name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        self.exports.push(NativeExport::function(name, arity, func));
        self
    }
    /// Declare an async native function export (SPEC 10.6): the
    /// materialized value is an ordinary native function value;
    /// calling it (through the executor bridge) returns an
    /// unstarted lazy task whose start runs `func` as the producer.
    pub fn async_function(mut self, name: impl Into<String>, arity: Arity, func: AsyncNativeFn) -> Self {
        self.exports.push(NativeExport::async_function(name, arity, func));
        self
    }
    pub fn constant(mut self, name: impl Into<String>, value: Value) -> Self {
        self.exports.push(NativeExport::constant(name, value));
        self
    }
    pub fn export(mut self, export: NativeExport) -> Self {
        self.exports.push(export);
        self
    }
    pub fn host_type(mut self, descriptor: Rc<HostDescriptor>) -> Self {
        self.host_types.push(descriptor);
        self
    }
    pub fn init(mut self, hook: NativeInitFn) -> Self {
        self.init = Some(hook);
        self
    }
    pub fn name(&self) -> &str { &self.name }
    pub fn exports(&self) -> &[NativeExport] { &self.exports }
    pub fn host_types(&self) -> &[Rc<HostDescriptor>] { &self.host_types }
    pub fn init_hook(&self) -> Option<NativeInitFn> { self.init }
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_dotted_name(&self.name) {
            return Err(format!(
                "invalid native module name '{}': expected a dotted name made of identifiers",
                self.name
            ));
        }
        validate_exports(&self.name, &self.exports)?;
        for desc in &self.host_types {
            desc.validate()?;
        }
        Ok(())
    }
    pub fn build(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arity_describe_and_check() {
        assert_eq!(Arity::Exact(2).describe(), "2");
        assert_eq!(Arity::Range(0, Some(1)).describe(), "0 or 1");
        assert_eq!(Arity::Range(1, Some(3)).describe(), "1 or 2 or 3");
        assert_eq!(Arity::Range(1, None).describe(), "at least 1");
        assert!(Arity::Exact(1).allows(1) && !Arity::Exact(1).allows(0));
        assert!(Arity::Range(1, None).allows(99));
        assert!(Arity::Any.allows(0));
        let e = Arity::Exact(2).check("add", 1).unwrap_err();
        assert_eq!(e.kind(), "arity");
        assert_eq!(e.message(), "add() expects 2 argument(s), got 1");
        let e2 = Arity::Range(1, None).check("f", 0).unwrap_err();
        assert_eq!(e2.message(), "f() expects at least 1 argument(s), got 0");
        assert!(Arity::Range(3, Some(1)).validate().is_err());
    }

    #[test]
    fn conversions_are_checked() {
        assert_eq!(Value::int(-5).as_i64().unwrap(), -5);
        let e = Value::float(1.0).as_i64().unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "expected integer, got number");
        assert_eq!(Value::str("x").as_i64().unwrap_err().message(), "expected integer, got string");
        assert_eq!(Value::int(3).as_f64().unwrap(), 3.0);
        assert_eq!(Value::float(2.5).as_f64().unwrap(), 2.5);
        assert!(Value::Bool(true).as_bool().unwrap());
        assert_eq!(Value::str("hi").as_str().unwrap(), "hi");
        assert_eq!(Value::bytes(vec![1, 2]).as_bytes_vec().unwrap(), vec![1, 2]);
        assert_eq!(Value::str("a").as_bytes().unwrap_err().kind(), "type");
        assert_eq!(Value::list(vec![Value::int(1)]).as_list().unwrap().len(), 1);
        assert_eq!(Value::int(1).as_list().unwrap_err().message(), "expected list, got number");
        let he = HostError::from_error_value(&Value::error("io", "disk")).unwrap();
        assert_eq!(he.kind(), "io");
        assert_eq!(he.message(), "disk");
        assert_eq!(he.to_value(), Value::error("io", "disk"));
        assert!(HostError::from_error_value(&Value::int(1)).is_none());
    }

    #[test]
    fn checked_map_rejects_nan_and_identifies_numeric_keys() {
        let e = Value::checked_map(vec![(Value::float(f64::NAN), Value::int(1))]).unwrap_err();
        assert_eq!(e.message(), "cannot use NaN as a map key");
        let e2 = Value::checked_map(vec![(Value::list(vec![Value::float(f64::NAN)]), Value::int(1))]).unwrap_err();
        assert_eq!(e2.message(), "cannot use NaN as a map key");
        let m = Value::checked_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::float(1.0), Value::str("b")),
        ]).unwrap();
        assert_eq!(m.repr(), "{1: \"b\"}");
    }

    #[test]
    fn poll_and_ready_op_unit() {
        assert!(Poll::<i32>::Pending.is_pending());
        assert_eq!(Poll::Ready(1).ready(), Some(1));
        let ctx = HostOpContext::new(HostWaker::noop());
        let mut op = ReadyHostOp::ready(Value::int(3));
        assert_eq!(op.poll(&ctx), Poll::Ready(Ok(Value::int(3))));
        let w1 = HostWaker::noop();
        let w2 = w1.clone();
        assert!(w1.same_handler(&w2));
        let w3 = HostWaker::noop();
        assert!(!w3.same_handler(&w1));
    }

    #[test]
    fn task_channel_cancelled_kinds_and_constructors() {
        assert_eq!(KIND_TASK, "task");
        assert_eq!(KIND_CHANNEL, "channel");
        assert_eq!(KIND_CANCELLED, "cancelled");
        let e = HostError::task("task has already started");
        assert_eq!(e.kind(), "task");
        assert_eq!(e.message(), "task has already started");
        assert_eq!(e.to_value(), Value::error("task", "task has already started"));
        let e = HostError::channel("send on closed channel");
        assert_eq!(e.kind(), "channel");
        assert_eq!(e.message(), "send on closed channel");
        let e = HostError::cancelled("task cancelled");
        assert_eq!(e.kind(), "cancelled");
        assert_eq!(e.message(), "task cancelled");
        let e = HostError::task_cancelled();
        assert_eq!(e.kind(), "cancelled");
        assert_eq!(e.message(), "task cancelled");
        assert_eq!(HostError::value("x").kind(), "value");
        assert_eq!(HostError::type_error("x").kind(), "type");
    }

    struct MinimalCtx;

    impl HostContext for MinimalCtx {
        fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
            Err(HostError::host("unused"))
        }
        fn callback(&mut self, _callee: &Value) -> Callback {
            let scope = Rc::new(RefCell::new(HashMap::new()));
            Callback::scope_owned(Rc::downgrade(&scope), 0, 0)
        }
        fn invoke(&mut self, _callback: &Callback, _args: &[Value]) -> NativeResult {
            Err(HostError::host("unused"))
        }
        fn interpreter_id(&self) -> u64 {
            1
        }
    }

    #[test]
    fn default_check_cancelled_is_ok() {
        // Contexts without a task engine keep the trait default
        // (SPEC 10.6): no pending request is deliverable.
        let mut ctx = MinimalCtx;
        assert!(ctx.check_cancelled().is_ok());
        assert!(ctx.task_cancel(&Value::task(1)).is_err());
        assert!(ctx.task_scope(&Value::None, &[], false).is_err());
    }

    struct ManyState {
        value: i64,
    }
    fn many_sync(_ctx: &mut dyn HostContext, s: &ManyState, _args: &[Value]) -> NativeResult {
        Ok(Value::int(s.value))
    }
    fn many_async(
        _ctx: &mut dyn HostContext,
        s: &ManyState,
        _args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        Ok(AsyncNativeStart::ready(Value::int(s.value + 1)))
    }
    fn many_prop(_ctx: &mut dyn HostContext, s: &ManyState) -> NativeResult {
        Ok(Value::int(s.value))
    }
    fn many_close(_s: &ManyState) -> Result<(), HostError> {
        Ok(())
    }

    #[test]
    fn host_descriptor_indexed_lookup_scales_and_preserves_order_and_errors() {
        // Acceptance (#67): lookup cost must be independent of the
        // total method/property count. Deterministic structural
        // proof: every name maps directly to its vector position in
        // the index built at build() time, including the last of 512
        // methods / 256 properties, so dispatch never scans by count.
        const SYNC: usize = 256;
        const ASYNC: usize = 256;
        const PROPS: usize = 256;
        let mut builder = HostType::<ManyState>::new("many");
        for i in 0..SYNC {
            builder = builder.read_only_method(format!("m{i:04}"), Arity::exact(0), many_sync);
        }
        for i in 0..ASYNC {
            builder = builder.async_method(format!("a{i:04}"), Arity::exact(0), many_async);
        }
        for i in 0..PROPS {
            builder = builder.property(format!("p{i:04}"), many_prop);
        }
        let desc = builder.close(many_close).build().expect("descriptor");

        assert_eq!(desc.method_index.len(), SYNC + ASYNC);
        assert_eq!(desc.property_index.len(), PROPS);
        for i in 0..SYNC {
            let name = format!("m{i:04}");
            assert_eq!(desc.method_index.get(&name), Some(&i), "{name}");
            assert_eq!(desc.methods[i].name, name);
        }
        for i in 0..ASYNC {
            let name = format!("a{i:04}");
            assert_eq!(desc.method_index.get(&name), Some(&(SYNC + i)), "{name}");
            assert_eq!(desc.methods[SYNC + i].name, name);
        }
        let last_async = format!("a{:04}", ASYNC - 1);
        assert_eq!(desc.method_index.get(&last_async), Some(&(SYNC + ASYNC - 1)));
        for i in 0..PROPS {
            let name = format!("p{i:04}");
            assert_eq!(desc.property_index.get(&name), Some(&i), "{name}");
        }
        // Cloning a descriptor shares the index instead of rebuilding it.
        let cloned = desc.clone();
        assert!(Arc::ptr_eq(&desc.method_index, &cloned.method_index));
        assert!(Arc::ptr_eq(&desc.property_index, &cloned.property_index));

        // Introspection order is the declaration order (vectors kept).
        let expected_methods: Vec<String> = (0..SYNC)
            .map(|i| format!("m{i:04}"))
            .chain((0..ASYNC).map(|i| format!("a{i:04}")))
            .collect();
        assert_eq!(desc.method_names(), expected_methods);
        let expected_async: Vec<String> = (0..ASYNC).map(|i| format!("a{i:04}")).collect();
        assert_eq!(desc.async_method_names(), expected_async);

        // Classification through the index, first and last entries.
        assert_eq!(desc.method_kind("m0000"), Some(MethodKind::ReadOnly));
        assert_eq!(desc.method_kind(&last_async), Some(MethodKind::Async));
        assert_eq!(desc.method_kind("nope"), None);
        assert!(desc.is_async_method(&last_async));
        assert!(!desc.is_async_method("m0000"));
        assert!(!desc.is_async_method("nope"));
        let info = desc.method(&last_async).expect("last async info");
        assert_eq!(info.name, last_async);
        assert_eq!(info.arity, Arity::exact(0));
        assert_eq!(info.kind, MethodKind::Async);
        assert!(desc.method("nope").is_none());

        let value = desc.wrap(ManyState { value: 7 }).expect("wrap");
        let host = match &value {
            Value::Host(h) => h.clone(),
            other => panic!("expected host, got {}", other.type_name()),
        };
        let mut ctx = MinimalCtx;

        // Hot dispatch uses references: first and last sync methods.
        assert_eq!(host.call_method(&mut ctx, "m0000", &[]).expect("first"), Value::int(7));
        let last_sync = format!("m{:04}", SYNC - 1);
        assert_eq!(host.call_method(&mut ctx, &last_sync, &[]).expect("last sync"), Value::int(7));
        assert!(host.has_property("p0000"));
        assert!(host.has_property(&format!("p{:04}", PROPS - 1)));
        assert!(!host.has_property("nope"));
        assert_eq!(host.property(&mut ctx, &format!("p{:04}", PROPS - 1)).expect("last prop"), Value::int(7));

        // Exact errors on the indexed paths.
        let e = host.call_method(&mut ctx, "nope", &[]).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "host has no method 'nope'");
        let e = host.call_method(&mut ctx, &last_sync, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        assert_eq!(e.message(), format!("{last_sync}() expects 0 argument(s), got 1"));
        let e = host.property(&mut ctx, "nope").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "host has no attribute 'nope' (methods must be called)");

        // Async paths: one indexed lookup per entry point.
        let e = host.call_method(&mut ctx, &last_async, &[]).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert!(e.message().contains("cannot be called synchronously"), "{}", e.message());
        assert!(host.check_async_method_call(&last_async, 0).is_ok());
        assert_eq!(host.check_async_method_call_if_async(&last_async, 0), Ok(true));
        assert_eq!(host.check_async_method_call_if_async("m0000", 0), Ok(false));
        assert_eq!(host.check_async_method_call_if_async("nope", 99), Ok(false));
        let e = host.check_async_method_call_if_async(&last_async, 1).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.check_async_method_call("m0000", 0).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert!(e.message().contains("is not async"), "{}", e.message());
        match host.start_async_method(&mut ctx, &last_async, &[]).expect("start last async") {
            AsyncNativeStart::Ready(r) => assert_eq!(r.expect("ready value"), Value::int(8)),
            _ => panic!("expected ready async start"),
        }
        let e = host.start_async_method(&mut ctx, "m0000", &[]).unwrap_err();
        assert!(e.message().contains("is not async"), "{}", e.message());

        // Validation order after close: arity before closed (sync and
        // async), closed before property/missing-attribute, and the
        // single-lookup async classifier leaves sync dispatch to
        // call_method (Ok(false), no closed error of its own).
        assert_eq!(host.call_method(&mut ctx, "close", &[]).expect("close"), Value::None);
        let e = host.call_method(&mut ctx, &last_sync, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.call_method(&mut ctx, &last_sync, &[]).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert_eq!(e.message(), "host value of type 'many' is closed");
        let e = host.start_async_method(&mut ctx, &last_async, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.start_async_method(&mut ctx, &last_async, &[]).unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
        let e = host.property(&mut ctx, "nope").unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
        assert_eq!(host.check_async_method_call_if_async("m0000", 0), Ok(false));
        let e = host.check_async_method_call_if_async(&last_async, 0).unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
    }
}