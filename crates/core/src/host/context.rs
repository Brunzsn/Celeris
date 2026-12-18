//! HostContext/HostOpContext bridge traits and callback scope/value types.

use super::*;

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
