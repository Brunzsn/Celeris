//! Cell, task, and channel handle values plus creation-epoch tracking.

use super::*;

/// A std.cell shared box (SPEC 10.5): a shared-handle cell whose interior can be mutated through any alias. Identity is the Rc allocation. The interior is an Option so the scoped cycle collector can clear unreachable cells to break Cell-rooted cycles (SPEC 10.5); cleared cells are unreachable garbage and read as none.
pub struct CellVal {
    pub(super) interior: RefCell<Option<Value>>,
}

thread_local! {
    // Monotonic per-thread count of cells ever constructed. The interpreter
    // uses it to know when a native/host boundary first needs to deep-scan a
    // container for cells (SPEC 10.5/10.6), while cell-free threads pay zero
    // scan cost.
    static CELL_CREATION_EPOCH: StdCell<u64> = const { StdCell::new(0) };
}

/// Monotonic count of cells constructed on the current thread.
pub fn cell_creation_epoch() -> u64 {
    CELL_CREATION_EPOCH.with(|epoch| epoch.get())
}

thread_local! {
    // Monotonic per-thread count of channel cores constructed and of
    // channel wrappers materialized from existing cores on this
    // thread. The executor uses it like the cell epoch above to know
    // when a native/host boundary first needs to deep-scan a
    // container for channel handles (SPEC 10.5/10.7), while
    // channel-free threads pay zero scan cost.
    static CHANNEL_CREATION_EPOCH: StdCell<u64> = const { StdCell::new(0) };
}

/// Monotonic count of channel constructions/wrapper materializations
/// on the current thread.
pub fn channel_creation_epoch() -> u64 {
    CHANNEL_CREATION_EPOCH.with(|epoch| epoch.get())
}

fn bump_channel_creation_epoch() {
    CHANNEL_CREATION_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

impl CellVal {
    pub fn new(initial: Value) -> Self {
        CELL_CREATION_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
        CellVal { interior: RefCell::new(Some(initial)) }
    }
    pub fn get(&self) -> Value {
        self.interior.borrow().clone().unwrap_or(Value::None)
    }
    pub fn set(&self, value: Value) {
        *self.interior.borrow_mut() = Some(value);
    }
    /// Break cycles through this cell by dropping its interior (collector use).
    pub fn clear(&self) {
        *self.interior.borrow_mut() = None;
    }
    pub fn is_cleared(&self) -> bool {
        self.interior.borrow().is_none()
    }
    pub fn with_interior<R>(&self, f: impl FnOnce(Option<&Value>) -> R) -> R {
        let borrowed = self.interior.borrow();
        f(borrowed.as_ref())
    }
}

impl fmt::Debug for CellVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into the interior, so cyclic cells are safe to debug.
        write!(f, "<cell>")
    }
}

/// A cooperative task shared handle (SPEC 4.1/4.3/4.4/4.7, 6.7): one-shot
/// task state shared by every alias. This is a lightweight shell for the
/// value-model slice: it carries only the opaque `id` label later runtime
/// slices can use to index scheduler state. Identity is the Rc allocation
/// itself (`Rc::ptr_eq`), never `id` — two handles built with the same
/// `id` are different tasks. Later slices extend this struct with
/// state/frame/awaiter fields; the constructor signature stays stable.
pub struct TaskVal {
    pub id: u64,
}

impl TaskVal {
    pub fn new(id: u64) -> Self {
        TaskVal { id }
    }
}

impl fmt::Debug for TaskVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into task state/results (SPEC 4.7).
        write!(f, "<task>")
    }
}

/// Thread-safe shared core of a channel (SPEC 4.1/4.3/4.4/4.7, 10.7):
/// every handle alias, in any isolate, refers to the same channel through
/// one `Arc` allocation, so identity is `Arc::ptr_eq`, never the opaque
/// `id` label — two channels built with the same `id` are different
/// channels. The thread-safe queue/waiter/closed state and the
/// channel-graph reference counts live in `crate::channel::ChannelInner`
/// behind `std::sync` synchronization (see that module for the state
/// machine, the atomic multi-endpoint registration primitive, and the
/// fixed lock ordering); this struct only adds the immutable `id` label
/// and `capacity`. The type is `Send + Sync`: it holds no
/// local-isolate (`Rc`/`RefCell`) state.
pub struct ChannelShared {
    pub id: u64,
    /// Exact capacity: `0` is a rendezvous channel, a positive value is
    /// the maximum number of buffered messages. There is no unbounded
    /// channel (SPEC 10.7).
    pub capacity: usize,
    pub(crate) inner: Arc<ChannelInner>,
}

impl ChannelShared {
    /// New rendezvous channel (capacity `0`, as when `std.channel`
    /// omits the capacity argument). Signature preserved from the
    /// foundation slice.
    pub fn new(id: u64) -> Self {
        ChannelShared::new_with_capacity(id, 0)
    }

    /// New channel with an exact capacity: `0` is rendezvous, a
    /// positive value bounds the FIFO buffer at that many messages.
    pub fn new_with_capacity(id: u64, capacity: usize) -> Self {
        bump_channel_creation_epoch();
        ChannelShared { id, capacity, inner: Arc::new(ChannelInner::new(capacity)) }
    }

    /// Validated construction from the script-level capacity shape
    /// (SPEC 10.7): `None` (omitted) is rendezvous; `Some(n)` with
    /// `n < 0` is rejected with the exact `channel()` construction
    /// error. The `std.channel` surface performs its own type checks
    /// and delegates the range validation here.
    pub fn try_new(id: u64, capacity: Option<i64>) -> Result<Self, HostError> {
        match capacity {
            None => Ok(ChannelShared::new_with_capacity(id, 0)),
            Some(n) if n < 0 => Err(HostError::value("channel() capacity must not be negative")),
            Some(n) => Ok(ChannelShared::new_with_capacity(id, n as usize)),
        }
    }
}

impl fmt::Debug for ChannelShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into channel/queue state (SPEC 4.7).
        write!(f, "<channel>")
    }
}

/// A bounded channel shared handle (SPEC 4.1/4.3/4.4/4.7, 10.7): every
/// alias refers to the same thread-safe channel. Identity is the shared
/// core allocation (`Arc::ptr_eq` on `shared`), never `id` — two
/// handles built with the same `id` are different channels, while two
/// independently materialized `Value::Channel` handles wrapping the same
/// `Arc<ChannelShared>` are the same channel. The local `Rc` wrapper
/// keeps the isolate-local value representation (and `copy()`
/// semantics) unchanged; the cross-isolate identity lives in the `Arc`.
/// Capacity/queue/waiter state lives in `ChannelShared`'s inner
/// (`crate::channel`); the original `new(id)` constructor signature
/// stays stable and means rendezvous.
#[derive(Clone)]
pub struct ChannelVal {
    pub id: u64,
    pub(super) shared: Arc<ChannelShared>,
}

impl ChannelVal {
    /// New rendezvous channel with a fresh shared identity (SPEC 10.7).
    pub fn new(id: u64) -> Self {
        ChannelVal::new_with_capacity(id, 0)
    }

    /// New channel with an exact capacity and a fresh shared identity:
    /// `0` is rendezvous, positive bounds the FIFO buffer (SPEC 10.7).
    pub fn new_with_capacity(id: u64, capacity: usize) -> Self {
        let shared = Arc::new(ChannelShared::new_with_capacity(id, capacity));
        ChannelVal { id, shared }
    }

    /// Validated construction (see `ChannelShared::try_new`): `None`
    /// is rendezvous, `Some(n < 0)` raises the exact construction
    /// error (kind `"value"`).
    pub fn try_new(id: u64, capacity: Option<i64>) -> Result<Self, HostError> {
        let shared = Arc::new(ChannelShared::try_new(id, capacity)?);
        Ok(ChannelVal { id, shared })
    }

    /// Handle to an existing shared channel core (transfer snapshot
    /// materialization, channel runtime). `id` mirrors `shared.id`.
    pub fn from_shared(shared: Arc<ChannelShared>) -> Self {
        bump_channel_creation_epoch();
        let id = shared.id;
        ChannelVal { id, shared }
    }

    /// Strong shared-handle reference to the channel core. Cloning it
    /// keeps the same channel alive and compares by `Arc::ptr_eq`;
    /// snapshots store exactly this strong reference.
    pub fn shared_handle(&self) -> Arc<ChannelShared> {
        self.shared.clone()
    }

    /// Borrowed view of the shared core (identity via `Arc::ptr_eq`).
    pub fn shared(&self) -> &Arc<ChannelShared> {
        &self.shared
    }

    /// Whether two handles refer to the same shared channel.
    pub fn same_channel(&self, other: &ChannelVal) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

impl fmt::Debug for ChannelVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into queued values (SPEC 4.7).
        write!(f, "<channel>")
    }
}
