//! Host async-operation contracts: Poll, wakers/drivers, HostOp, ready ops, and AsyncNativeStart.

use super::*;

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

pub(crate) fn no_driver_error() -> HostError {
    HostError::host("no host async driver configured for this interpreter")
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
