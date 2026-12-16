//! Thread-safe channel core state machine, atomic multi-endpoint waiter
//! registration, and channel-graph bookkeeping (SPEC 10.7, 6.7).
//!
//! This module is the pure-core engine behind `ChannelShared` (see
//! `crate::value`). It deliberately knows nothing about executors,
//! isolates, tasks, or `std.channel`: a runtime drives it through
//! `register_wait` (the atomic multi-endpoint primitive) or the
//! single-endpoint `try_send`/`try_receive` wrappers, suspends the
//! waiting task on the returned `WaitToken`, and resumes it with the
//! token's `WaitOutcome` when the token completes. Blocking helpers
//! (`send_blocking`/`receive_blocking`) exist for synchronous core
//! callers and tests.
//!
//! State machine (per channel, all under one `Mutex`):
//! - capacity is exact: `0` is rendezvous (a send commits only when a
//!   receiver consumes its snapshot), positive `n` holds at most `n`
//!   buffered snapshots (send waits while full). No unbounded channel.
//! - `queue`: FIFO buffered `TransferSnapshot`s (committed sends).
//! - `senders`/`receivers`: FIFO waiting entries. A waiting sender
//!   holds its transferred snapshot; a waiting receiver holds only its
//!   completion token. Invariants maintained by `pump_locked` after
//!   every mutation: buffered messages are delivered to waiting
//!   receivers FIFO before any sender is promoted, a full buffer frees
//!   exactly one slot per receive and promotes the head sender, and a
//!   rendezvous pairs head sender with head receiver. A token never
//!   matches its own send entry to its own receive entry.
//! - `closed`: no further send commits; buffered messages still drain
//!   FIFO, then receivers observe closed-empty. Waiting senders fail
//!   with `send on closed channel` (kind `"channel"`).
//! - cancellation is a caller-supplied flag/hook checked before any
//!   commit or registration: a cancelled operation enqueues and
//!   consumes nothing. Cancelling a waiting operation removes its
//!   entries and drops its snapshot; an already-committed operation
//!   stays committed. The request itself is sticky runtime state; the
//!   runtime re-applies it at later cancellation points.
//!
//! Atomic multi-endpoint registration: `register_wait` locks every
//! involved channel in a fixed order (by inner-allocation address),
//! evaluates all endpoints under those locks, and either commits
//! exactly one immediately-ready endpoint, returns a terminal
//! closed/empty outcome, or registers the live endpoints as one token.
//! Losing endpoints are never registered (or, when a token completed
//! on one channel races entries on others, are logically removed:
//! completion makes them stale, pumps prune stale fronts, and the
//! completing operation runs a one-channel-at-a-time cleanup pass).
//! Cross-channel commit races are decided by token reservation: a
//! pump reserves a token (Pending -> Reserved) *before* popping the
//! entry or message it would complete with, and only the reserver
//! stores the outcome (Reserved -> Completed) under the token lock.
//! A pump that loses the reservation leaves every queued/waiting
//! snapshot untouched, so no message is ever lost or reordered by a
//! losing endpoint; cleanup then pumps each channel it cleaned so
//! pairs unblocked by stale-entry removal still match.
//!
//! Channel graph: every channel counts external references (handles
//! held by isolate heaps/frames/registers and in-progress roots; a
//! fresh channel starts at 1 for its creating handle, a waiting entry
//! holds one more while registered) and incoming internal references
//! (distinct queued/waiting snapshots, in any channel, whose
//! `channel_handles()` include this channel). Snapshot enqueue adds
//! internal edges; delivery to a receiver converts them to external
//! references; dropping a snapshot without delivery (cancel, close,
//! sweep, losing-endpoint removal) releases them. Edge adjustments
//! made by channel operations are *deferred* to the post-lock phase
//! and applied under each target channel's own lock (one at a time),
//! marked in-flight from pop time, so they are atomic with respect
//! to the guarded sweep's revalidation under that lock.
//! `ChannelGraph` marks from externally referenced channels
//! following `internal_channel_handles()` edges, then sweeps
//! each candidate only after revalidating under all candidate
//! locks simultaneously (no external refs, no waiters, nothing
//! in flight, internal count exactly the edges enumerated from
//! the candidate set in one pass over its snapshots), processing
//! cascade releases through a worklist over those recorded
//! candidate edges instead of restarting full passes.
//!
//! Fixed lock ordering (never inverted anywhere in this module):
//! 1. `ChannelGraph` registry lock — never held while locking a
//!    channel (the live list is copied out first).
//! 2. Channel state locks, in ascending inner-allocation address when
//!    more than one is taken. Single-channel operations take one.
//! 3. `WaitInner` outcome/waker locks and atomics — leaf locks: no
//!    channel lock is ever acquired while holding one, and waker
//!    wakeups, snapshot drops, and cross-channel stale-entry cleanup
//!    are deferred until after all channel locks are released.
//! Deferred edges then take their *target* lock one at a time
//! (never nested), which is what synchronizes them with the guarded
//! sweep. Waker wakeups, snapshot drops, and cross-channel cleanup
//! are likewise deferred until after all channel locks are released.
//! Collection therefore never races a mutating operation on a
//! channel being swept: sweeping revalidates and clears under that
//! channel's own lock.

use crate::host::HostError;
use crate::transfer::TransferSnapshot;
use crate::value::{ChannelShared, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::Waker;

/// Exact message for a send that can no longer commit (SPEC 10.7).
pub const SEND_ON_CLOSED_CHANNEL_MESSAGE: &str = "send on closed channel";
/// Exact message for the cooperative-cancellation error (SPEC 6.7).
pub const TASK_CANCELLED_MESSAGE: &str = "task cancelled";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn atomic_inc(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, SeqCst) + 1
}

fn atomic_dec(counter: &AtomicU64) -> u64 {
    let previous = counter
        .try_update(SeqCst, SeqCst, |value| Some(value.saturating_sub(1)))
        .unwrap_or(0);
    previous.saturating_sub(1)
}

/// Errors a channel operation can report before it commits/registers
/// (SPEC 6.7/10.7). `kind()`/`message()` are the exact script-facing
/// data; `to_host_error()`/`to_value()` convert for a runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOpError {
    /// Send on a channel closed before the send committed:
    /// kind `"channel"`, message `send on closed channel`.
    SendOnClosed,
    /// Unmasked pending cancellation delivered before commit:
    /// kind `"cancelled"`, message `task cancelled`.
    Cancelled,
    /// `register_wait` was given no endpoints.
    EmptyWait,
}

impl ChannelOpError {
    pub fn kind(&self) -> &'static str {
        match self {
            ChannelOpError::SendOnClosed => "channel",
            ChannelOpError::Cancelled => "cancelled",
            ChannelOpError::EmptyWait => "value",
        }
    }
    pub fn message(&self) -> &'static str {
        match self {
            ChannelOpError::SendOnClosed => SEND_ON_CLOSED_CHANNEL_MESSAGE,
            ChannelOpError::Cancelled => TASK_CANCELLED_MESSAGE,
            ChannelOpError::EmptyWait => "channel wait requires at least one endpoint",
        }
    }
    pub fn to_host_error(&self) -> HostError {
        HostError::new(self.kind(), self.message())
    }
    /// The catchable Levitas error value for this failure.
    pub fn to_value(&self) -> Value {
        Value::error(self.kind(), self.message())
    }
}

impl std::fmt::Display for ChannelOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind(), self.message())
    }
}
impl std::error::Error for ChannelOpError {}

/// Terminal outcome of a completed wait registration. `endpoint_index`
/// is the position of the winning endpoint in the slice passed to
/// `register_wait` (always `0` for the single-endpoint wrappers).
#[derive(Debug)]
pub enum WaitOutcome {
    /// The send endpoint committed (buffered or handed to a receiver).
    Sent { endpoint_index: usize },
    /// The receive endpoint consumed this snapshot atomically with the
    /// send commit that produced it. Materializing it converts its
    /// channel handles to external references in the destination heap.
    Received {
        endpoint_index: usize,
        snapshot: TransferSnapshot,
    },
    /// The receive endpoint observed the channel closed and drained.
    ClosedEmpty { endpoint_index: usize },
    /// The send endpoint found the channel closed before committing.
    SendClosed { endpoint_index: usize },
    /// The waiting operation was cancelled before committing.
    Cancelled,
}

impl WaitOutcome {
    pub fn endpoint_index(&self) -> Option<usize> {
        match self {
            WaitOutcome::Sent { endpoint_index }
            | WaitOutcome::Received { endpoint_index, .. }
            | WaitOutcome::ClosedEmpty { endpoint_index }
            | WaitOutcome::SendClosed { endpoint_index } => Some(*endpoint_index),
            WaitOutcome::Cancelled => None,
        }
    }
    /// The script error this outcome carries, if any.
    pub fn channel_error(&self) -> Option<ChannelOpError> {
        match self {
            WaitOutcome::SendClosed { .. } => Some(ChannelOpError::SendOnClosed),
            WaitOutcome::Cancelled => Some(ChannelOpError::Cancelled),
            _ => None,
        }
    }
    /// The snapshot carried by a `Received` outcome.
    pub fn into_snapshot(self) -> Option<TransferSnapshot> {
        match self {
            WaitOutcome::Received { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }
}

/// Result of `register_wait`: the wait completed atomically during
/// registration, or the caller now holds a token to suspend on.
#[derive(Debug)]
pub enum WaitRegistration {
    Completed(WaitOutcome),
    Waiting(WaitToken),
}

impl WaitRegistration {
    pub fn is_waiting(&self) -> bool {
        matches!(self, WaitRegistration::Waiting(_))
    }
    pub fn token(&self) -> Option<&WaitToken> {
        match self {
            WaitRegistration::Waiting(token) => Some(token),
            WaitRegistration::Completed(_) => None,
        }
    }
    pub fn into_completed(self) -> Option<WaitOutcome> {
        match self {
            WaitRegistration::Completed(outcome) => Some(outcome),
            WaitRegistration::Waiting(_) => None,
        }
    }
}

/// Result of a single-endpoint `try_send` that did not fail outright.
#[derive(Debug)]
pub enum TrySend {
    Committed,
    Waiting(WaitToken),
}

/// Result of a single-endpoint `try_receive` that did not fail outright.
#[derive(Debug)]
pub enum TryReceive {
    Received(TransferSnapshot),
    ClosedEmpty,
    Waiting(WaitToken),
}

/// One endpoint of `register_wait`: send a transferred snapshot on a
/// channel, or receive the next message from a channel.
pub enum WaitEndpoint {
    Send {
        channel: Arc<ChannelShared>,
        snapshot: TransferSnapshot,
    },
    Receive {
        channel: Arc<ChannelShared>,
    },
}

impl WaitEndpoint {
    pub fn send(channel: &Arc<ChannelShared>, snapshot: TransferSnapshot) -> Self {
        WaitEndpoint::Send {
            channel: channel.clone(),
            snapshot,
        }
    }
    pub fn receive(channel: &Arc<ChannelShared>) -> Self {
        WaitEndpoint::Receive {
            channel: channel.clone(),
        }
    }
    pub fn channel(&self) -> &Arc<ChannelShared> {
        match self {
            WaitEndpoint::Send { channel, .. } | WaitEndpoint::Receive { channel } => channel,
        }
    }
}

/// Result of `release_external_ref`: the count after release and
/// whether it reached zero (the runtime's collection safepoint signal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalRefRelease {
    pub remaining: u64,
    pub reached_zero: bool,
}

/// Point snapshot of one channel's graph-relevant state for the
/// collector: lock taken once, targets copied out.
#[derive(Debug, Clone)]
pub struct ChannelGraphSnapshot {
    pub external_refs: u64,
    pub internal_refs: u64,
    pub capacity: usize,
    pub closed: bool,
    pub swept: bool,
    pub queued: usize,
    pub waiting_senders: usize,
    pub waiting_receivers: usize,
    /// Distinct internal-edge targets (queued then waiting snapshots),
    /// deduplicated by allocation identity, first-encountered order.
    pub internal_targets: Vec<Arc<ChannelShared>>,
}

/// What one channel `sweep` dropped.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChannelSweepReport {
    pub buffered_dropped: usize,
    pub waiting_senders_dropped: usize,
    pub waiting_receivers_dropped: usize,
    /// Distinct (snapshot, target) internal edges released.
    pub internal_edges_released: usize,
}

/// What one `ChannelGraph` sweep dropped, aggregated over channels.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChannelGraphSweepReport {
    pub channels_swept: usize,
    pub buffered_dropped: usize,
    pub waiting_senders_dropped: usize,
    pub waiting_receivers_dropped: usize,
    /// Distinct (snapshot, target) internal edges released.
    pub internal_edges_released: usize,
}

// ----- internal state -------------------------------------------------

pub(crate) struct ChannelInner {
    pub(crate) capacity: usize,
    pub(crate) state: Mutex<ChannelState>,
    pub(crate) changed: Condvar,
    pub(crate) external_refs: AtomicU64,
    pub(crate) internal_refs: AtomicU64,
    /// Deferred edge adjustments recorded but not yet applied under
    /// this channel's lock (register/release/materialize), plus
    /// registration-entry claims for send snapshots in flight.
    /// Raised (lock-free) at record/entry time; decremented inside
    /// the target lock when the deferred adjustment applies (or via
    /// rollback). The guarded sweep refuses to sweep a channel with
    /// a nonzero in-flight count, so an enqueue, delivery, or drop
    /// racing collection is never swept out from under its operator.
    pub(crate) in_flight_edges: AtomicU64,
}

impl ChannelInner {
    pub(crate) fn new(capacity: usize) -> Self {
        ChannelInner {
            capacity,
            state: Mutex::new(ChannelState::default()),
            changed: Condvar::new(),
            // The creating handle is the first external reference; the
            // runtime releases it when that handle leaves every heap.
            external_refs: AtomicU64::new(1),
            internal_refs: AtomicU64::new(0),
            in_flight_edges: AtomicU64::new(0),
        }
    }
}

#[derive(Default)]
pub(crate) struct ChannelState {
    closed: bool,
    swept: bool,
    queue: VecDeque<TransferSnapshot>,
    senders: VecDeque<SenderEntry>,
    receivers: VecDeque<ReceiverEntry>,
}

struct SenderEntry {
    token: Arc<WaitInner>,
    endpoint_index: usize,
    snapshot: TransferSnapshot,
}

struct ReceiverEntry {
    token: Arc<WaitInner>,
    endpoint_index: usize,
}

/// Side effects accumulated while channel locks are held; executed
/// after every lock is released (snapshot drops outside locks, stale
/// cross-channel cleanup one lock at a time, waker wakeups last).
#[derive(Default)]
struct Effects {
    wakes: Vec<Waker>,
    completed_tokens: Vec<Arc<WaitInner>>,
    dropped_snapshots: Vec<TransferSnapshot>,
    /// Internal-edge adjustments deferred until after the current
    /// channel locks are released. Applying each under its *target*
    /// channel lock (one lock at a time, fixed order) synchronizes
    /// counter changes with the guarded sweep's revalidation under
    /// that same lock; no channel lock is ever taken nested here.
    deferred_edges: Vec<DeferredEdge>,
}

enum DeferredEdge {
    Register(Arc<ChannelShared>),
    Release(Arc<ChannelShared>),
    Materialize(Arc<ChannelShared>),
}

/// Raise in-flight claims for a send snapshot at registration
/// entry — before any channel lock is taken. From this moment a
/// guarded sweep of any target channel observes the pending edge
/// and stands down, covering the whole commit window (verdict,
/// locks, pump), not just the record point. Each claim is settled
/// exactly once: transferred to the deferred Register entry at
/// record time (decremented when that entry applies or is rolled
/// back), or released directly when the snapshot is dropped as a
/// losing/dead endpoint.
fn raise_registration_claims(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
    }
}

fn release_registration_claims(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_dec(&target.inner.in_flight_edges);
    }
}

fn defer_register_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    // Transfer the entry claim (see raise_registration_claims): the
    // Register arm decrements it under the target lock when applied
    // (or rollback_deferred settles it). No counter change here.
    for target in snapshot.channel_handles() {
        effects.deferred_edges.push(DeferredEdge::Register(target));
    }
}

fn defer_release_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
        effects.deferred_edges.push(DeferredEdge::Release(target));
    }
}

/// Undo deferred edges recorded since `mark` (abandoned-delivery
/// rollback): truncate the queue and settle the in-flight counts
/// raised at record time. Counters themselves were never touched.
fn rollback_deferred(effects: &mut Effects, mark: usize) {
    let removed: Vec<DeferredEdge> = effects.deferred_edges.split_off(mark);
    for edge in removed {
        let target = match edge {
            DeferredEdge::Register(target)
            | DeferredEdge::Release(target)
            | DeferredEdge::Materialize(target) => target,
        };
        atomic_dec(&target.inner.in_flight_edges);
    }
}

/// Record a delivery conversion for a snapshot just popped from a
/// queue/waiting entry. The in-flight count is raised now (under the
/// source lock, lock-free on the target) so a concurrent guarded
/// sweep of the target observes it and stands down; the conversion
/// itself applies later under the target lock.
fn defer_materialize_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
        effects
            .deferred_edges
            .push(DeferredEdge::Materialize(target));
    }
}

fn apply_deferred_edges(edges: Vec<DeferredEdge>) {
    for edge in edges {
        let target = match edge {
            DeferredEdge::Register(target) => {
                let _guard = lock(&target.inner.state);
                atomic_inc(&target.inner.internal_refs);
                atomic_dec(&target.inner.in_flight_edges);
                continue;
            }
            DeferredEdge::Release(target) => {
                let _guard = lock(&target.inner.state);
                atomic_dec(&target.inner.internal_refs);
                atomic_dec(&target.inner.in_flight_edges);
                continue;
            }
            DeferredEdge::Materialize(target) => target,
        };
        let _guard = lock(&target.inner.state);
        atomic_dec(&target.inner.internal_refs);
        atomic_inc(&target.inner.external_refs);
        atomic_dec(&target.inner.in_flight_edges);
    }
}

fn finish_effects(mut effects: Effects) {
    // Deferred edge adjustments first (each under its target lock):
    // counters are coherent before any cleanup pump observes them.
    apply_deferred_edges(std::mem::take(&mut effects.deferred_edges));
    // Drop snapshots outside any channel lock: dropping frees nodes and
    // strong shared handles deterministically.
    let dropped = std::mem::take(&mut effects.dropped_snapshots);
    drop(dropped);
    // Remove completed tokens' losing entries on other channels (one
    // channel lock at a time, snapshots dropped after releasing it),
    // pumping each cleaned channel so pairs unblocked by the removal
    // still match. Tokens completed by those pumps join the worklist.
    let mut wakes = std::mem::take(&mut effects.wakes);
    let mut pending: VecDeque<Arc<WaitInner>> = effects.completed_tokens.into();
    let mut seen: HashSet<usize> = HashSet::new();
    while let Some(token) = pending.pop_front() {
        if !seen.insert(Arc::as_ptr(&token) as usize) {
            continue;
        }
        let mut cleanup_effects = cleanup_token_channels(&token);
        apply_deferred_edges(std::mem::take(&mut cleanup_effects.deferred_edges));
        let dropped = std::mem::take(&mut cleanup_effects.dropped_snapshots);
        drop(dropped);
        wakes.append(&mut cleanup_effects.wakes);
        pending.extend(cleanup_effects.completed_tokens);
    }
    for waker in wakes {
        waker.wake();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenPhase {
    Pending,
    Reserved,
    Completed,
}

struct TokenState {
    phase: TokenPhase,
    outcome: Option<WaitOutcome>,
    taken: bool,
    /// Set when the last `WaitToken` owner dropped the token while
    /// the wait was Pending or Reserved. A reserver that observes it
    /// at store time must roll its delivery back and complete the
    /// token as `Cancelled` instead of storing the intended outcome.
    abandoned: bool,
}

struct WaitInner {
    id: u64,
    /// Number of live `WaitToken` clones (owner counting for Drop:
    /// only the last clone's drop abandons/cancels the wait).
    owners: AtomicU64,
    state: Mutex<TokenState>,
    changed: Condvar,
    waker: Mutex<Option<Waker>>,
    /// Distinct channel inners this token registered on (for
    /// unregister/cleanup). Strong `Arc`s keep the state alive while
    /// entries may still reference the token.
    channels: Vec<Arc<ChannelInner>>,
}

static NEXT_WAIT_ID: AtomicU64 = AtomicU64::new(1);

impl WaitInner {
    fn new(channels: Vec<Arc<ChannelInner>>) -> Self {
        WaitInner {
            id: NEXT_WAIT_ID.fetch_add(1, SeqCst),
            owners: AtomicU64::new(1),
            state: Mutex::new(TokenState {
                phase: TokenPhase::Pending,
                outcome: None,
                taken: false,
                abandoned: false,
            }),
            changed: Condvar::new(),
            waker: Mutex::new(None),
            channels,
        }
    }
    fn is_completed(&self) -> bool {
        lock(&self.state).phase == TokenPhase::Completed
    }
    fn is_pending(&self) -> bool {
        lock(&self.state).phase == TokenPhase::Pending
    }
    fn is_abandoned(&self) -> bool {
        lock(&self.state).abandoned
    }
    /// Atomically claim the right to complete this token. Pumps claim
    /// a token *before* popping the receiver/sender entry or message
    /// it will complete with, so losing a cross-channel race can never
    /// consume or reorder a message: the loser simply finds the token
    /// already reserved/completed and leaves payloads untouched.
    fn try_reserve(&self) -> bool {
        let mut state = lock(&self.state);
        if state.phase == TokenPhase::Pending {
            state.phase = TokenPhase::Reserved;
            true
        } else {
            false
        }
    }
    /// Roll back a reservation whose match partner was claimed first.
    fn release_reservation(&self) {
        let mut state = lock(&self.state);
        if state.phase == TokenPhase::Reserved {
            state.phase = TokenPhase::Pending;
        }
    }
    fn take_outcome(&self) -> Option<WaitOutcome> {
        let taken = {
            let mut state = lock(&self.state);
            let outcome = state.outcome.take();
            if outcome.is_some() {
                state.taken = true;
            }
            outcome
        };
        if taken.is_some() {
            self.changed.notify_all();
        }
        taken
    }
}

/// A handle to one registered multi-endpoint wait. Exactly one
/// endpoint commits; the token's completion is consumed exactly once
/// (by `take_completion`, `wait_blocking`, or a consuming cancel that
/// finds it already completed). Dropping a still-pending token
/// cancels its wait (see the `Drop` impl).
pub struct WaitToken {
    inner: Arc<WaitInner>,
}

/// Cloning a token adds an owner: the wait is abandoned only when
/// the *last* clone drops (see the Drop impl). Dropping any single
/// clone while others remain has no effect on the wait.
impl Clone for WaitToken {
    fn clone(&self) -> Self {
        self.inner.owners.fetch_add(1, SeqCst);
        WaitToken {
            inner: self.inner.clone(),
        }
    }
}

impl std::fmt::Debug for WaitToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "WaitToken(id={}, completed={})",
            self.inner.id,
            self.inner.is_completed()
        )
    }
}

impl WaitToken {
    pub fn id(&self) -> u64 {
        self.inner.id
    }
    pub fn is_completed(&self) -> bool {
        self.inner.is_completed()
    }
    /// Take the completion outcome if present. Single-consumer: a
    /// second take returns `None`.
    pub fn take_completion(&self) -> Option<WaitOutcome> {
        self.inner.take_outcome()
    }
    /// Block the current thread until the wait completes, then take
    /// its outcome. For synchronous core callers; an executor should
    /// instead suspend the task (optionally via `set_waker`).
    pub fn wait_blocking(&self) -> Option<WaitOutcome> {
        let mut state = lock(&self.inner.state);
        loop {
            if state.outcome.is_some() {
                state.taken = true;
                let outcome = state.outcome.take();
                drop(state);
                self.inner.changed.notify_all();
                return outcome;
            }
            if state.taken {
                return None;
            }
            state = self
                .inner
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
    /// Register the waker to wake on completion (e.g. an executor's
    /// task waker). If already completed, wakes it immediately.
    pub fn set_waker(&self, waker: &Waker) {
        *lock(&self.inner.waker) = Some(waker.clone());
        if self.inner.is_completed() {
            waker.wake_by_ref();
        }
    }
    /// Cancel this wait if it has not committed: removes every waiter
    /// entry (dropping waiting send snapshots, consuming nothing) and
    /// completes the token as `Cancelled`. If an endpoint already
    /// committed, returns that outcome instead and it stays committed;
    /// persistent cancellation then applies at the runtime's next
    /// cancellation point.
    pub fn cancel(&self) -> UnregisterOutcome {
        unregister_token(&self.inner)
    }
}

impl Drop for WaitToken {
    /// Only the *last* clone's drop acts. If the wait is Pending it
    /// is cancelled outright (entries removed, waiting send
    /// snapshots dropped, nothing consumed), exactly like `cancel`.
    /// If a pump currently has the token Reserved, the drop marks it
    /// abandoned instead: the reserver observes the flag when storing
    /// its outcome, rolls the delivery back (entries/payloads
    /// restored, deferred edges undone), and completes the token as
    /// `Cancelled` — so no zombie entry can survive a rollback back
    /// to Pending. After completion, dropping is a no-op.
    fn drop(&mut self) {
        if self.inner.owners.fetch_sub(1, SeqCst) != 1 {
            return;
        }
        let cancel_now = {
            let mut state = lock(&self.inner.state);
            match state.phase {
                TokenPhase::Pending => {
                    state.abandoned = true;
                    true
                }
                TokenPhase::Reserved => {
                    state.abandoned = true;
                    false
                }
                TokenPhase::Completed => false,
            }
        };
        if cancel_now {
            let _ = unregister_token(&self.inner);
        }
    }
}

/// Outcome of cancelling/unregistering a wait token.
pub enum UnregisterOutcome {
    /// Entries were removed and no endpoint had committed.
    Removed,
    /// An endpoint had already committed; this is its outcome
    /// (token consumption is transferred to the caller).
    AlreadyCompleted(WaitOutcome),
}

/// Cancel a registered wait (see `WaitToken::cancel`).
pub fn unregister_wait(token: &WaitToken) -> UnregisterOutcome {
    unregister_token(&token.inner)
}

/// Result of storing a reserved token's outcome.
enum StoreResult {
    Stored,
    /// The token was abandoned (last owner dropped) or not actually
    /// Reserved; the intended outcome is handed back so the caller
    /// can roll its delivery back (restore entries/payloads, undo
    /// deferred edges) before completing the token as `Cancelled`.
    Abandoned(WaitOutcome),
}

fn store_reserved_outcome(
    token: &Arc<WaitInner>,
    outcome: WaitOutcome,
    effects: &mut Effects,
) -> StoreResult {
    {
        let mut state = lock(&token.state);
        if state.phase != TokenPhase::Reserved {
            return StoreResult::Abandoned(outcome);
        }
        if state.abandoned && !matches!(outcome, WaitOutcome::Cancelled) {
            return StoreResult::Abandoned(outcome);
        }
        state.outcome = Some(outcome);
        state.phase = TokenPhase::Completed;
    }
    token.changed.notify_all();
    if let Some(waker) = lock(&token.waker).take() {
        effects.wakes.push(waker);
    }
    effects.completed_tokens.push(token.clone());
    StoreResult::Stored
}

fn complete_token(token: &Arc<WaitInner>, outcome: WaitOutcome, effects: &mut Effects) -> bool {
    if !token.try_reserve() {
        return false;
    }
    match store_reserved_outcome(token, outcome, effects) {
        StoreResult::Stored => true,
        StoreResult::Abandoned(intended) => {
            // Owner dropped the token mid-completion: the intended
            // outcome's payload (if any) is the caller's to roll
            // back; here there is none (close/sweep completions carry
            // no snapshot), so complete as Cancelled instead.
            drop(intended);
            matches!(
                store_reserved_outcome(token, WaitOutcome::Cancelled, effects),
                StoreResult::Stored
            )
        }
    }
}

fn remove_token_entries_locked(
    inner: &ChannelInner,
    state: &mut ChannelState,
    token: &Arc<WaitInner>,
    dropped: &mut Vec<TransferSnapshot>,
    effects: &mut Effects,
) {
    let mut kept_senders: VecDeque<SenderEntry> = VecDeque::with_capacity(state.senders.len());
    for entry in state.senders.drain(..) {
        if Arc::ptr_eq(&entry.token, token) {
            atomic_dec(&inner.external_refs);
            defer_release_edges(effects, &entry.snapshot);
            dropped.push(entry.snapshot);
        } else {
            kept_senders.push_back(entry);
        }
    }
    state.senders = kept_senders;
    let mut kept_receivers: VecDeque<ReceiverEntry> =
        VecDeque::with_capacity(state.receivers.len());
    for entry in state.receivers.drain(..) {
        if Arc::ptr_eq(&entry.token, token) {
            atomic_dec(&inner.external_refs);
        } else {
            kept_receivers.push_back(entry);
        }
    }
    state.receivers = kept_receivers;
}

/// Remove the token's entries from every channel it registered on
/// (one lock at a time), then pump each cleaned channel: pairs that
/// were blocked behind this token's entries may now match. Returns
/// the pumps' effects; the caller finishes them after releasing locks.
fn cleanup_token_channels(token: &Arc<WaitInner>) -> Effects {
    let mut effects = Effects::default();
    for inner in &token.channels {
        let mut dropped: Vec<TransferSnapshot> = Vec::new();
        {
            let mut state = lock(&inner.state);
            remove_token_entries_locked(inner, &mut state, token, &mut dropped, &mut effects);
            pump_locked(inner, inner.capacity, &mut state, &mut effects);
            inner.changed.notify_all();
        }
        drop(dropped);
    }
    effects
}

fn unregister_token(token: &Arc<WaitInner>) -> UnregisterOutcome {
    if let Some(outcome) = token.take_outcome() {
        finish_effects(cleanup_token_channels(token));
        return UnregisterOutcome::AlreadyCompleted(outcome);
    }
    if token.is_completed() {
        // Completed phase with no outcome means another consumer took
        // it concurrently (single-consumer contract); entries are
        // still cleaned up deterministically.
        finish_effects(cleanup_token_channels(token));
        return UnregisterOutcome::AlreadyCompleted(WaitOutcome::Cancelled);
    }
    let mut effects = cleanup_token_channels(token);
    if complete_token(token, WaitOutcome::Cancelled, &mut effects) {
        finish_effects(effects);
        UnregisterOutcome::Removed
    } else {
        finish_effects(effects);
        match token.take_outcome() {
            Some(outcome) => UnregisterOutcome::AlreadyCompleted(outcome),
            None => UnregisterOutcome::Removed,
        }
    }
}

// ----- snapshot channel-graph edges -----------------------------------

/// Add one internal edge per distinct channel handle in `snapshot`
/// (its `channel_handles()`), as when a snapshot is enqueued in a
/// channel queue or a waiting sender entry. Each adjustment is made
/// under the target channel's lock; callers must not hold any channel
/// lock (internal engine paths defer instead — see `Effects`).
pub fn register_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        let _guard = lock(&target.inner.state);
        atomic_inc(&target.inner.internal_refs);
    }
}

/// Release the internal edges `register_snapshot_internal_edges`
/// added for `snapshot`, as when it is dropped without delivery
/// (cancelled/closed/swept/losing entries). Saturating: releasing
/// more often than registering never underflows.
pub fn release_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        let _guard = lock(&target.inner.state);
        atomic_dec(&target.inner.internal_refs);
    }
}

/// Convert `snapshot`'s internal edges to external references, as
/// when a queued/waiting snapshot is delivered to a receiver for
/// materialization into the destination heap (SPEC 10.7).
///
/// Precondition: each distinct channel in the snapshot currently
/// carries this snapshot's internal edge — i.e. the snapshot was
/// registered with `register_snapshot_internal_edges`, enqueued in
/// a channel queue/waiting entry, or is being delivered through
/// the core operations (which perform the conversion themselves;
/// do not convert twice). Converting an unregistered snapshot
/// would decrement another snapshot's edge (the counter is
/// saturating and cannot tell edges apart); callers materializing
/// a never-enqueued snapshot (isolate spawn) should instead charge
/// the destination handle directly with `add_external_ref` (the
/// executor's `adopt_channel_value` hook does exactly this).
/// Callers must not hold any channel lock.
pub fn materialize_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        // Both counters move inside the target lock, atomically with
        // respect to the guarded sweep's revalidation under it.
        let _guard = lock(&target.inner.state);
        atomic_dec(&target.inner.internal_refs);
        atomic_inc(&target.inner.external_refs);
    }
}

// ----- per-channel engine ---------------------------------------------

fn prune_stale_fronts(inner: &ChannelInner, state: &mut ChannelState, effects: &mut Effects) {
    while state
        .receivers
        .front()
        .map(|entry| entry.token.is_completed())
        .unwrap_or(false)
    {
        let _entry = state.receivers.pop_front().expect("stale receiver checked");
        atomic_dec(&inner.external_refs);
    }
    while state
        .senders
        .front()
        .map(|entry| entry.token.is_completed())
        .unwrap_or(false)
    {
        let entry = state.senders.pop_front().expect("stale sender checked");
        atomic_dec(&inner.external_refs);
        defer_release_edges(effects, &entry.snapshot);
        effects.dropped_snapshots.push(entry.snapshot);
    }
}

/// Match waiting receivers/senders and promote senders into freed
/// buffer space, FIFO. Caller holds the channel lock. After close,
/// only buffered-to-receiver delivery runs (no sender commits).
fn pump_locked(
    inner: &ChannelInner,
    capacity: usize,
    state: &mut ChannelState,
    effects: &mut Effects,
) {
    loop {
        prune_stale_fronts(inner, state, effects);
        // 1. Buffered message -> head receiver (also after close).
        // Reserve before popping anything: if the token was claimed
        // via another channel, the message stays queued untouched.
        if !state.receivers.is_empty() && !state.queue.is_empty() {
            let token = state
                .receivers
                .front()
                .expect("receiver checked")
                .token
                .clone();
            if !token.try_reserve() {
                break;
            }
            let deferred_mark = effects.deferred_edges.len();
            let receiver = state.receivers.pop_front().expect("receiver checked");
            let snapshot = state.queue.pop_front().expect("message checked");
            atomic_dec(&inner.external_refs);
            defer_materialize_edges(effects, &snapshot);
            match store_reserved_outcome(
                &receiver.token,
                WaitOutcome::Received {
                    endpoint_index: receiver.endpoint_index,
                    snapshot,
                },
                effects,
            ) {
                StoreResult::Stored => {}
                StoreResult::Abandoned(outcome) => {
                    // Owner dropped the token mid-delivery: restore
                    // queue/entry positions and waiter hold, undo the
                    // deferred conversion, and complete as Cancelled.
                    // The message stays queued for the next receiver.
                    let snapshot = outcome
                        .into_snapshot()
                        .expect("receiver outcome carries its snapshot");
                    rollback_deferred(effects, deferred_mark);
                    state.queue.push_front(snapshot);
                    state.receivers.push_front(receiver);
                    atomic_inc(&inner.external_refs);
                    // receiver was moved above; re-borrow via front entry
                    let token = state
                        .receivers
                        .front()
                        .expect("restored receiver")
                        .token
                        .clone();
                    token.release_reservation();
                    complete_token(&token, WaitOutcome::Cancelled, effects);
                }
            }
            continue;
        }
        if state.closed {
            break;
        }
        // 2. Rendezvous: head sender -> head receiver, never one token
        //    to itself (the other front would be skipped, reordering).
        if capacity == 0 && !state.receivers.is_empty() && !state.senders.is_empty() {
            let same_token = match (state.receivers.front(), state.senders.front()) {
                (Some(r), Some(s)) => Arc::ptr_eq(&r.token, &s.token),
                _ => false,
            };
            if same_token {
                break;
            }
            let receiver_token = state
                .receivers
                .front()
                .expect("receiver checked")
                .token
                .clone();
            if !receiver_token.try_reserve() {
                break;
            }
            let sender_token = state.senders.front().expect("sender checked").token.clone();
            if !sender_token.try_reserve() {
                receiver_token.release_reservation();
                break;
            }
            let deferred_mark = effects.deferred_edges.len();
            let receiver = state.receivers.pop_front().expect("receiver checked");
            let sender = state.senders.pop_front().expect("sender checked");
            atomic_dec(&inner.external_refs);
            atomic_dec(&inner.external_refs);
            defer_materialize_edges(effects, &sender.snapshot);
            match store_reserved_outcome(
                &receiver.token,
                WaitOutcome::Received {
                    endpoint_index: receiver.endpoint_index,
                    snapshot: sender.snapshot,
                },
                effects,
            ) {
                StoreResult::Stored => {}
                StoreResult::Abandoned(outcome) => {
                    // Receiver abandoned mid-match: restore both
                    // entries and both waiter holds, undo the deferred
                    // conversion, release both reservations, and
                    // complete the receiver as Cancelled. The sender
                    // stays queued for the next receiver.
                    let snapshot = outcome
                        .into_snapshot()
                        .expect("receiver outcome carries its snapshot");
                    rollback_deferred(effects, deferred_mark);
                    state.senders.push_front(SenderEntry {
                        token: sender.token.clone(),
                        endpoint_index: sender.endpoint_index,
                        snapshot,
                    });
                    state.receivers.push_front(receiver);
                    atomic_inc(&inner.external_refs);
                    atomic_inc(&inner.external_refs);
                    let receiver_token = state
                        .receivers
                        .front()
                        .expect("restored receiver")
                        .token
                        .clone();
                    let sender_token = state
                        .senders
                        .front()
                        .expect("restored sender")
                        .token
                        .clone();
                    receiver_token.release_reservation();
                    complete_token(&receiver_token, WaitOutcome::Cancelled, effects);
                    if sender_token.is_abandoned() {
                        // Sender was abandoned too: releasing its
                        // reservation would return it to Pending with
                        // no completer (zombie). It is still Reserved
                        // here, so store Cancelled directly.
                        let _ =
                            store_reserved_outcome(&sender_token, WaitOutcome::Cancelled, effects);
                    } else {
                        sender_token.release_reservation();
                    }
                    continue;
                }
            }
            // Sender abandoned at store time: its snapshot was already
            // delivered to the receiver above, which stands; the
            // sender token completes as Cancelled instead of Sent.
            // The token is still Reserved here, so store Cancelled
            // directly — complete_token's try_reserve would fail.
            match store_reserved_outcome(
                &sender.token,
                WaitOutcome::Sent {
                    endpoint_index: sender.endpoint_index,
                },
                effects,
            ) {
                StoreResult::Stored => {}
                StoreResult::Abandoned(_) => {
                    let _ = store_reserved_outcome(&sender.token, WaitOutcome::Cancelled, effects);
                }
            }
            continue;
        }
        // 3. Buffer space -> promote head sender into the queue.
        if state.queue.len() < capacity && !state.senders.is_empty() {
            let same_token_own_receive = state.queue.is_empty()
                && match (state.receivers.front(), state.senders.front()) {
                    (Some(r), Some(s)) => Arc::ptr_eq(&r.token, &s.token),
                    _ => false,
                };
            if same_token_own_receive {
                break;
            }
            let sender_token = state.senders.front().expect("sender checked").token.clone();
            if !sender_token.try_reserve() {
                break;
            }
            let sender = state.senders.pop_front().expect("sender checked");
            atomic_dec(&inner.external_refs);
            // Internal edges were registered when the sender waited;
            // the snapshot now waits in the buffer instead.
            state.queue.push_back(sender.snapshot);
            match store_reserved_outcome(
                &sender.token,
                WaitOutcome::Sent {
                    endpoint_index: sender.endpoint_index,
                },
                effects,
            ) {
                StoreResult::Stored => {}
                StoreResult::Abandoned(_) => {
                    // Sender abandoned at store time: withdraw the
                    // just-promoted snapshot from the queue tail
                    // (dropping it and releasing its edges) and
                    // complete the sender as Cancelled.
                    let snapshot = state
                        .queue
                        .pop_back()
                        .expect("just-promoted snapshot is at the tail");
                    defer_release_edges(effects, &snapshot);
                    effects.dropped_snapshots.push(snapshot);
                    // Token is still Reserved: store Cancelled
                    // directly (complete_token would fail to reserve).
                    let _ = store_reserved_outcome(&sender.token, WaitOutcome::Cancelled, effects);
                }
            }
            continue;
        }
        break;
    }
}

fn close_locked(
    inner: &ChannelInner,
    capacity: usize,
    state: &mut ChannelState,
    effects: &mut Effects,
) -> bool {
    if state.closed {
        return false;
    }
    state.closed = true;
    // Drain buffered messages FIFO into waiting receivers first…
    pump_locked(inner, capacity, state, effects);
    // …receivers still waiting observe closed-empty…
    while let Some(receiver) = state.receivers.pop_front() {
        atomic_dec(&inner.external_refs);
        complete_token(
            &receiver.token,
            WaitOutcome::ClosedEmpty {
                endpoint_index: receiver.endpoint_index,
            },
            effects,
        );
    }
    // …and waiting senders fail: closed before commit.
    while let Some(sender) = state.senders.pop_front() {
        atomic_dec(&inner.external_refs);
        defer_release_edges(effects, &sender.snapshot);
        effects.dropped_snapshots.push(sender.snapshot);
        complete_token(
            &sender.token,
            WaitOutcome::SendClosed {
                endpoint_index: sender.endpoint_index,
            },
            effects,
        );
    }
    true
}

fn clear_locked(
    inner: &ChannelInner,
    state: &mut ChannelState,
    effects: &mut Effects,
) -> ChannelSweepReport {
    let mut report = ChannelSweepReport::default();
    state.closed = true;
    state.swept = true;
    while let Some(snapshot) = state.queue.pop_front() {
        report.internal_edges_released += snapshot.channel_handles().len();
        defer_release_edges(effects, &snapshot);
        effects.dropped_snapshots.push(snapshot);
        report.buffered_dropped += 1;
    }
    while let Some(sender) = state.senders.pop_front() {
        atomic_dec(&inner.external_refs);
        report.internal_edges_released += sender.snapshot.channel_handles().len();
        defer_release_edges(effects, &sender.snapshot);
        effects.dropped_snapshots.push(sender.snapshot);
        report.waiting_senders_dropped += 1;
        complete_token(
            &sender.token,
            WaitOutcome::SendClosed {
                endpoint_index: sender.endpoint_index,
            },
            effects,
        );
    }
    while let Some(receiver) = state.receivers.pop_front() {
        atomic_dec(&inner.external_refs);
        report.waiting_receivers_dropped += 1;
        complete_token(
            &receiver.token,
            WaitOutcome::ClosedEmpty {
                endpoint_index: receiver.endpoint_index,
            },
            effects,
        );
    }
    report
}

// ----- atomic multi-endpoint registration -----------------------------

enum RawKind {
    Send(TransferSnapshot),
    Receive,
}

struct RawEndpoint {
    /// Lock-order key: address of the channel's inner allocation.
    key: usize,
    inner: Arc<ChannelInner>,
    capacity: usize,
    kind: RawKind,
}

impl RawEndpoint {
    fn from_public(endpoint: WaitEndpoint) -> Self {
        match endpoint {
            WaitEndpoint::Send { channel, snapshot } => RawEndpoint {
                key: Arc::as_ptr(&channel.inner) as usize,
                inner: channel.inner.clone(),
                capacity: channel.capacity,
                kind: RawKind::Send(snapshot),
            },
            WaitEndpoint::Receive { channel } => RawEndpoint {
                key: Arc::as_ptr(&channel.inner) as usize,
                inner: channel.inner.clone(),
                capacity: channel.capacity,
                kind: RawKind::Receive,
            },
        }
    }
    fn from_self(channel: &ChannelShared, kind: RawKind) -> Self {
        RawEndpoint {
            key: Arc::as_ptr(&channel.inner) as usize,
            inner: channel.inner.clone(),
            capacity: channel.capacity,
            kind,
        }
    }
}

#[derive(Clone)]
struct ChannelSlot {
    key: usize,
    inner: Arc<ChannelInner>,
}

/// O(1) slot lookup by lock-order key, from the map precomputed
/// once in register_wait_inner after the distinct slots are
/// sorted into fixed lock order. Every endpoint's channel is
/// guaranteed to have a slot in the map.
fn slot_position(slot_index_by_key: &HashMap<usize, usize>, key: usize) -> usize {
    *slot_index_by_key
        .get(&key)
        .expect("slot exists for endpoint channel")
}

fn drain_losing_snapshots(endpoints: &mut [Option<RawEndpoint>], effects: &mut Effects) {
    for endpoint in endpoints.iter_mut() {
        if let Some(RawEndpoint {
            kind: RawKind::Send(snapshot),
            ..
        }) = endpoint.take()
        {
            release_registration_claims(&snapshot);
            effects.dropped_snapshots.push(snapshot);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Committable,
    TerminalClosedEmpty,
    ClosedSend,
    Live,
}

/// Whether an endpoint can commit right now. A rendezvous counterpart
/// counts only when its token is still pending: a reserved/completed
/// front token is already being serviced via its other endpoint, and
/// FIFO order forbids skipping it.
fn verdict(endpoint: &RawEndpoint, state: &ChannelState) -> Verdict {
    match &endpoint.kind {
        RawKind::Send(_) => {
            if state.closed || state.swept {
                Verdict::ClosedSend
            } else if endpoint.capacity == 0 {
                let pending_receiver = state
                    .receivers
                    .front()
                    .map(|entry| entry.token.is_pending())
                    .unwrap_or(false);
                if pending_receiver {
                    Verdict::Committable
                } else {
                    Verdict::Live
                }
            } else if state.queue.len() < endpoint.capacity {
                // Bounded commit requires actual buffer space. A
                // waiting receiver is *not* sufficient: if the front
                // receiver's token is Reserved (completing via another
                // channel), the pump cannot deliver into it, and
                // pushing anyway would exceed capacity. With space
                // available the enqueue is safe regardless of receiver
                // state (pump delivers head-first when it can).
                Verdict::Committable
            } else {
                Verdict::Live
            }
        }
        RawKind::Receive => {
            let pending_sender = state
                .senders
                .front()
                .map(|entry| entry.token.is_pending())
                .unwrap_or(false);
            // A receive may commit only when no receiver is ahead of
            // it. A Reserved front receiver is ahead even though it
            // cannot be pumped yet (its token is completing via
            // another endpoint): popping the queue or taking the head
            // sender now would bypass it and could steal a message
            // its reservation rolls back to claim. Registering behind
            // it is safe — the completer's cleanup pumps this channel.
            let nobody_ahead = state.receivers.is_empty();
            if nobody_ahead && (!state.queue.is_empty() || pending_sender) {
                Verdict::Committable
            } else if (state.closed || state.swept) && state.queue.is_empty() && !pending_sender {
                Verdict::TerminalClosedEmpty
            } else {
                Verdict::Live
            }
        }
    }
}

/// Phase 3 of registration: wait on the live endpoints only. Closed
/// send endpoints are dead and dropped; if none are live, the first
/// closed send completes the wait with its error. Caller holds every
/// involved channel lock.
fn insert_waiting(
    slot_index_by_key: &HashMap<usize, usize>,
    guards: &mut [MutexGuard<'_, ChannelState>],
    options: &mut [Option<RawEndpoint>],
    effects: &mut Effects,
) -> WaitRegistration {
    let mut live_channels: Vec<Arc<ChannelInner>> = Vec::new();
    // Distinct live channels by allocation identity, kept in
    // first-encounter (endpoint) order without rescanning the vec.
    let mut seen_live_channels: HashSet<usize> = HashSet::with_capacity(options.len());
    let mut any_live = false;
    let mut first_closed_send: Option<usize> = None;
    for (index, endpoint) in options.iter().enumerate() {
        let endpoint = endpoint.as_ref().expect("present");
        let key = endpoint.key;
        let verdict = {
            let state = &*guards[slot_position(slot_index_by_key, key)];
            verdict(endpoint, state)
        };
        match verdict {
            Verdict::ClosedSend => {
                if first_closed_send.is_none() {
                    first_closed_send = Some(index);
                }
            }
            _ => {
                any_live = true;
                // Arc::as_ptr identity is the same allocation the
                // endpoint key was taken from; HashSet::insert keeps
                // the first-encounter order of live_channels.
                if seen_live_channels.insert(Arc::as_ptr(&endpoint.inner) as usize) {
                    live_channels.push(endpoint.inner.clone());
                }
            }
        }
    }
    if !any_live {
        let index = first_closed_send.expect("no live endpoint means a closed send");
        drain_losing_snapshots(options, effects);
        return WaitRegistration::Completed(WaitOutcome::SendClosed {
            endpoint_index: index,
        });
    }
    let token = Arc::new(WaitInner::new(live_channels));
    for (index, endpoint) in options.iter_mut().enumerate() {
        let taken = endpoint.take().expect("present");
        let key = taken.key;
        let inner = taken.inner.clone();
        match taken.kind {
            RawKind::Send(snapshot) => {
                let is_closed = {
                    let state = &*guards[slot_position(slot_index_by_key, key)];
                    state.closed || state.swept
                };
                if is_closed {
                    release_registration_claims(&snapshot);
                    effects.dropped_snapshots.push(snapshot);
                } else {
                    defer_register_edges(effects, &snapshot);
                    atomic_inc(&inner.external_refs);
                    let state = &mut *guards[slot_position(slot_index_by_key, key)];
                    state.senders.push_back(SenderEntry {
                        token: token.clone(),
                        endpoint_index: index,
                        snapshot,
                    });
                }
            }
            RawKind::Receive => {
                atomic_inc(&inner.external_refs);
                let state = &mut *guards[slot_position(slot_index_by_key, key)];
                state.receivers.push_back(ReceiverEntry {
                    token: token.clone(),
                    endpoint_index: index,
                });
            }
        }
    }
    WaitRegistration::Waiting(WaitToken { inner: token })
}

fn register_wait_inner(
    endpoints: Vec<RawEndpoint>,
    cancelled: bool,
) -> Result<WaitRegistration, ChannelOpError> {
    if cancelled {
        // Before any lock, commit, enqueue, or edge registration.
        drop(endpoints);
        return Err(ChannelOpError::Cancelled);
    }
    if endpoints.is_empty() {
        return Err(ChannelOpError::EmptyWait);
    }
    // In-flight claims for every send snapshot, raised before any
    // lock: a concurrent guarded sweep of a target channel observes
    // them and stands down for the whole registration window.
    for endpoint in &endpoints {
        if let RawKind::Send(snapshot) = &endpoint.kind {
            raise_registration_claims(snapshot);
        }
    }
    // Distinct channels in fixed (address) lock order: dedupe by
    // key membership (first encounter wins), then sort by key.
    // The key -> slot index map is built ONCE here, after sorting,
    // so every per-endpoint guard lookup in the phases below (and
    // in insert_waiting) is O(1) instead of a linear slot scan.
    let mut slots: Vec<ChannelSlot> = Vec::with_capacity(endpoints.len());
    let mut seen_keys: HashSet<usize> = HashSet::with_capacity(endpoints.len());
    for endpoint in &endpoints {
        if seen_keys.insert(endpoint.key) {
            slots.push(ChannelSlot {
                key: endpoint.key,
                inner: endpoint.inner.clone(),
            });
        }
    }
    slots.sort_by_key(|slot| slot.key);
    let slot_index_by_key: HashMap<usize, usize> = slots
        .iter()
        .enumerate()
        .map(|(index, slot)| (slot.key, index))
        .collect();
    let mut options: Vec<Option<RawEndpoint>> = endpoints.into_iter().map(Some).collect();

    let (result, effects) = {
        let mut guards: Vec<MutexGuard<'_, ChannelState>> =
            slots.iter().map(|slot| lock(&slot.inner.state)).collect();
        let mut effects = Effects::default();
        // Lazily drop stale fronts whose tokens completed elsewhere.
        for (position, slot) in slots.iter().enumerate() {
            let inner = slot.inner.clone();
            prune_stale_fronts(&inner, &mut *guards[position], &mut effects);
        }

        // Phase 1: first committable endpoint, in supplied order.
        let mut winner: Option<usize> = None;
        for (index, endpoint) in options.iter().enumerate() {
            let endpoint = endpoint.as_ref().expect("present");
            let key = endpoint.key;
            let state = &mut *guards[slot_position(&slot_index_by_key, key)];
            if verdict(endpoint, state) == Verdict::Committable {
                winner = Some(index);
                break;
            }
        }

        let result = if let Some(index) = winner {
            let endpoint = options[index].take().expect("winner present");
            let key = endpoint.key;
            let inner = endpoint.inner.clone();
            let capacity = endpoint.capacity;
            match endpoint.kind {
                RawKind::Send(snapshot) => {
                    if capacity == 0 {
                        // Direct handoff to the head waiting receiver,
                        // reserving its token before popping anything.
                        // If the token was claimed via another channel
                        // in the meantime, fall back to registering
                        // this wait normally (phase 3) instead.
                        let receiver_token = {
                            let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                            prune_stale_fronts(&inner, state, &mut effects);
                            state.receivers.front().map(|entry| entry.token.clone())
                        };
                        match receiver_token {
                            Some(token) if token.try_reserve() => {
                                let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                                let deferred_mark = effects.deferred_edges.len();
                                let receiver = state
                                    .receivers
                                    .pop_front()
                                    .expect("reserved receiver still queued");
                                atomic_dec(&inner.external_refs);
                                // The snapshot arrives unregistered on
                                // this direct path: register its edges
                                // first, then convert, so internal
                                // counts are unchanged net and external
                                // gains exactly one (delivery).
                                defer_register_edges(&mut effects, &snapshot);
                                defer_materialize_edges(&mut effects, &snapshot);
                                match store_reserved_outcome(
                                    &receiver.token,
                                    WaitOutcome::Received {
                                        endpoint_index: receiver.endpoint_index,
                                        snapshot,
                                    },
                                    &mut effects,
                                ) {
                                    StoreResult::Stored => {
                                        drain_losing_snapshots(&mut options, &mut effects);
                                        WaitRegistration::Completed(WaitOutcome::Sent {
                                            endpoint_index: index,
                                        })
                                    }
                                    StoreResult::Abandoned(outcome) => {
                                        // Receiver abandoned mid-handoff:
                                        // restore its entry/hold, undo the
                                        // deferred edges, complete it as
                                        // Cancelled, and wait normally.
                                        let snapshot = outcome
                                            .into_snapshot()
                                            .expect("receiver outcome carries its snapshot");
                                        // Re-raise the registration claim
                                        // *before* rolling back deferred
                                        // edges, so the target's in-flight
                                        // count never touches zero while
                                        // this snapshot is about to be
                                        // re-registered as a waiting sender
                                        // (a guarded sweep stands down
                                        // throughout the overlap).
                                        raise_registration_claims(&snapshot);
                                        rollback_deferred(&mut effects, deferred_mark);
                                        state.receivers.push_front(receiver);
                                        atomic_inc(&inner.external_refs);
                                        let token = state
                                            .receivers
                                            .front()
                                            .expect("restored receiver")
                                            .token
                                            .clone();
                                        token.release_reservation();
                                        complete_token(
                                            &token,
                                            WaitOutcome::Cancelled,
                                            &mut effects,
                                        );
                                        options[index] = Some(RawEndpoint {
                                            key,
                                            inner: inner.clone(),
                                            capacity,
                                            kind: RawKind::Send(snapshot),
                                        });
                                        insert_waiting(
                                            &slot_index_by_key,
                                            &mut guards,
                                            &mut options,
                                            &mut effects,
                                        )
                                    }
                                }
                            }
                            _ => {
                                options[index] = Some(RawEndpoint {
                                    key,
                                    inner: inner.clone(),
                                    capacity,
                                    kind: RawKind::Send(snapshot),
                                });
                                insert_waiting(
                                    &slot_index_by_key,
                                    &mut guards,
                                    &mut options,
                                    &mut effects,
                                )
                            }
                        }
                    } else {
                        defer_register_edges(&mut effects, &snapshot);
                        let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                        state.queue.push_back(snapshot);
                        pump_locked(&inner, capacity, state, &mut effects);
                        drain_losing_snapshots(&mut options, &mut effects);
                        WaitRegistration::Completed(WaitOutcome::Sent {
                            endpoint_index: index,
                        })
                    }
                }
                RawKind::Receive => {
                    let received: Option<TransferSnapshot> = {
                        let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                        prune_stale_fronts(&inner, state, &mut effects);
                        // Never bypass a receiver ahead (pending or
                        // Reserved): fall back to registering behind it.
                        if !state.receivers.is_empty() {
                            None
                        } else if let Some(snapshot) = state.queue.pop_front() {
                            defer_materialize_edges(&mut effects, &snapshot);
                            Some(snapshot)
                        } else if let Some(sender_token) =
                            state.senders.front().map(|entry| entry.token.clone())
                        {
                            if sender_token.try_reserve() {
                                let deferred_mark = effects.deferred_edges.len();
                                let sender = state
                                    .senders
                                    .pop_front()
                                    .expect("reserved sender still queued");
                                atomic_dec(&inner.external_refs);
                                defer_materialize_edges(&mut effects, &sender.snapshot);
                                let snapshot = sender.snapshot;
                                match store_reserved_outcome(
                                    &sender.token,
                                    WaitOutcome::Sent {
                                        endpoint_index: sender.endpoint_index,
                                    },
                                    &mut effects,
                                ) {
                                    StoreResult::Stored => Some(snapshot),
                                    StoreResult::Abandoned(_) => {
                                        // Sender abandoned: restore its
                                        // entry/hold, undo the deferred
                                        // conversion, complete it as
                                        // Cancelled, and fall back to
                                        // registering this receive.
                                        rollback_deferred(&mut effects, deferred_mark);
                                        state.senders.push_front(SenderEntry {
                                            token: sender.token.clone(),
                                            endpoint_index: sender.endpoint_index,
                                            snapshot,
                                        });
                                        atomic_inc(&inner.external_refs);
                                        let token = state
                                            .senders
                                            .front()
                                            .expect("restored sender")
                                            .token
                                            .clone();
                                        token.release_reservation();
                                        complete_token(
                                            &token,
                                            WaitOutcome::Cancelled,
                                            &mut effects,
                                        );
                                        None
                                    }
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    match received {
                        Some(snapshot) => {
                            // The freed slot may now service other waiters.
                            let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                            pump_locked(&inner, capacity, state, &mut effects);
                            drain_losing_snapshots(&mut options, &mut effects);
                            WaitRegistration::Completed(WaitOutcome::Received {
                                endpoint_index: index,
                                snapshot,
                            })
                        }
                        None => {
                            options[index] = Some(RawEndpoint {
                                key,
                                inner: inner.clone(),
                                capacity,
                                kind: RawKind::Receive,
                            });
                            insert_waiting(
                                &slot_index_by_key,
                                &mut guards,
                                &mut options,
                                &mut effects,
                            )
                        }
                    }
                }
            }
        } else {
            // Phase 2: first terminal closed/drained receive.
            let mut terminal: Option<usize> = None;
            for (index, endpoint) in options.iter().enumerate() {
                let endpoint = endpoint.as_ref().expect("present");
                let key = endpoint.key;
                let state = &mut *guards[slot_position(&slot_index_by_key, key)];
                if verdict(endpoint, state) == Verdict::TerminalClosedEmpty {
                    terminal = Some(index);
                    break;
                }
            }
            if let Some(index) = terminal {
                drain_losing_snapshots(&mut options, &mut effects);
                WaitRegistration::Completed(WaitOutcome::ClosedEmpty {
                    endpoint_index: index,
                })
            } else {
                insert_waiting(&slot_index_by_key, &mut guards, &mut options, &mut effects)
            }
        };
        for slot in &slots {
            slot.inner.changed.notify_all();
        }
        (result, effects)
    };
    finish_effects(effects);
    Ok(result)
}

/// Atomically register interest in one or more channel endpoints.
///
/// `cancelled` is the caller's unmasked-pending-cancellation state:
/// when true, returns `Err(ChannelOpError::Cancelled)` before
/// committing, consuming, enqueueing, or registering anything (any
/// send snapshots are dropped without edge registration). Endpoints
/// are evaluated in supplied order under all involved channel locks
/// (taken in fixed address order) with pinned precedence: phase 1 —
/// the first immediately committable endpoint (in supplied order)
/// commits exactly once, and committable outcomes always beat
/// terminal ones regardless of endpoint order; phase 2 — otherwise
/// the first terminal closed/drained receive (in supplied order)
/// completes closed-empty; closed send endpoints are ignored while
/// any live endpoint remains (a wait of only closed sends completes
/// with the first one's `send on closed channel` error); otherwise
/// every live endpoint is registered under one returned token.
/// Losing endpoints never consume or reorder messages.
pub fn register_wait(
    endpoints: Vec<WaitEndpoint>,
    cancelled: bool,
) -> Result<WaitRegistration, ChannelOpError> {
    let raw: Vec<RawEndpoint> = endpoints
        .into_iter()
        .map(RawEndpoint::from_public)
        .collect();
    register_wait_inner(raw, cancelled)
}

/// Hook form of `register_wait`: `is_cancelled` is consulted once,
/// before any lock is taken, and must report unmasked pending
/// cancellation.
pub fn register_wait_cancellable(
    endpoints: Vec<WaitEndpoint>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WaitRegistration, ChannelOpError> {
    let cancelled = is_cancelled();
    register_wait(endpoints, cancelled)
}

/// Single-endpoint send through the atomic registration primitive,
/// for callers holding the shared handle directly.
pub fn try_send_channel(
    channel: &Arc<ChannelShared>,
    snapshot: TransferSnapshot,
    cancelled: bool,
) -> Result<TrySend, ChannelOpError> {
    channel.try_send(snapshot, cancelled)
}

/// Single-endpoint receive through the atomic registration primitive,
/// for callers holding the shared handle directly.
pub fn try_receive_channel(
    channel: &Arc<ChannelShared>,
    cancelled: bool,
) -> Result<TryReceive, ChannelOpError> {
    channel.try_receive(cancelled)
}

// ----- ChannelShared operations ---------------------------------------

impl ChannelShared {
    pub fn is_closed(&self) -> bool {
        lock(&self.inner.state).closed
    }
    pub fn is_swept(&self) -> bool {
        lock(&self.inner.state).swept
    }
    /// Handles held by isolate heaps/frames/registers/in-progress
    /// roots, plus one per currently-registered waiter entry.
    pub fn external_ref_count(&self) -> u64 {
        self.inner.external_refs.load(SeqCst)
    }
    /// Distinct queued/waiting snapshots (in any channel) holding a
    /// strong handle to this channel.
    pub fn internal_ref_count(&self) -> u64 {
        self.inner.internal_refs.load(SeqCst)
    }
    /// Record one more external handle (e.g. materializing this
    /// channel into a heap, or a waiting task taking its handle).
    /// Returns the new count.
    pub fn add_external_ref(&self) -> u64 {
        // Under the state lock so the guarded sweep's revalidation
        // (external == 0 under the same lock) is atomic against this.
        let _guard = lock(&self.inner.state);
        atomic_inc(&self.inner.external_refs)
    }
    /// Release one external handle. Reaching zero is the runtime's
    /// signal to run channel-graph collection.
    pub fn release_external_ref(&self) -> ExternalRefRelease {
        let remaining = {
            let _guard = lock(&self.inner.state);
            atomic_dec(&self.inner.external_refs)
        };
        ExternalRefRelease {
            remaining,
            reached_zero: remaining == 0,
        }
    }

    fn internal_targets_locked(state: &ChannelState) -> Vec<Arc<ChannelShared>> {
        let mut out: Vec<Arc<ChannelShared>> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for snapshot in state
            .queue
            .iter()
            .chain(state.senders.iter().map(|sender| &sender.snapshot))
        {
            // Borrowed distinct handles: clone an Arc only when this
            // channel first references that target (no strong-count
            // churn for discarded duplicates).
            for target in snapshot.channel_handle_refs() {
                if seen.insert(Arc::as_ptr(target) as usize) {
                    out.push(target.clone());
                }
            }
        }
        out
    }

    /// Distinct channels referenced by this channel's queued and
    /// waiting snapshots — its outgoing internal edges for marking.
    pub fn internal_channel_handles(&self) -> Vec<Arc<ChannelShared>> {
        let state = lock(&self.inner.state);
        Self::internal_targets_locked(&state)
    }

    /// Lock-once graph snapshot for the collector.
    pub fn graph_snapshot(&self) -> ChannelGraphSnapshot {
        let state = lock(&self.inner.state);
        ChannelGraphSnapshot {
            external_refs: self.inner.external_refs.load(SeqCst),
            internal_refs: self.inner.internal_refs.load(SeqCst),
            capacity: self.capacity,
            closed: state.closed,
            swept: state.swept,
            queued: state.queue.len(),
            waiting_senders: state.senders.len(),
            waiting_receivers: state.receivers.len(),
            internal_targets: Self::internal_targets_locked(&state),
        }
    }

    pub fn queued_count(&self) -> usize {
        lock(&self.inner.state).queue.len()
    }
    pub fn waiting_sender_count(&self) -> usize {
        lock(&self.inner.state).senders.len()
    }
    pub fn waiting_receiver_count(&self) -> usize {
        lock(&self.inner.state).receivers.len()
    }

    /// Idempotent close (SPEC 10.7): returns true only for the call
    /// that transitioned the channel. Buffered messages remain
    /// deliverable FIFO; waiting receivers then observe closed-empty
    /// and waiting senders fail with `send on closed channel`.
    pub fn close(&self) -> bool {
        let mut effects = Effects::default();
        let newly_closed = {
            let mut state = lock(&self.inner.state);
            let closed = close_locked(&self.inner, self.capacity, &mut state, &mut effects);
            self.inner.changed.notify_all();
            closed
        };
        finish_effects(effects);
        newly_closed
    }

    /// Deterministic *unconditional* clear of this channel's
    /// queued/waiting snapshots: releases their internal edges, drops
    /// the snapshots, wakes any waiters with the closed outcomes, and
    /// marks the channel swept so later sends fail closed and
    /// receives observe closed-empty. Collector sweeps of channels
    /// that must be proven unreachable should use the guarded
    /// `sweep_if_unreachable` path (via `ChannelGraph`) instead;
    /// this entry point is for explicit teardown where the caller
    /// has already established unreachability.
    pub fn sweep(&self) -> ChannelSweepReport {
        let mut effects = Effects::default();
        let report = {
            let mut state = lock(&self.inner.state);
            let report = clear_locked(&self.inner, &mut state, &mut effects);
            self.inner.changed.notify_all();
            report
        };
        finish_effects(effects);
        report
    }

    /// Single-channel guarded sweep: revalidates
    /// unreachability *under this channel's lock* and only then
    /// clears, atomically with respect to every operation that takes
    /// the same lock (waiter registration/removal, external-ref
    /// add/release, deferred edge application, public edge helpers).
    /// Refuses (returns `None`, channel untouched) when any live
    /// claim appeared since the mark phase: external refs nonzero,
    /// waiters present, a delivery conversion still in flight, or an
    /// internal-ref count differing from
    /// `expected_internal_from_candidates` (the edges into this
    /// channel enumerated from the unreachable candidate set — a
    /// mismatch means a new edge arrived from outside the set, e.g.
    /// a concurrent enqueue or an in-flight delivery from a live
    /// channel, so this channel may be reachable after all).
    pub fn sweep_if_unreachable(
        &self,
        expected_internal_from_candidates: u64,
    ) -> Option<ChannelSweepReport> {
        let mut effects = Effects::default();
        let report = {
            let mut state = lock(&self.inner.state);
            let still_unreachable = !state.swept
                && self.inner.external_refs.load(SeqCst) == 0
                && self.inner.in_flight_edges.load(SeqCst) == 0
                && state.senders.is_empty()
                && state.receivers.is_empty()
                && self.inner.internal_refs.load(SeqCst) == expected_internal_from_candidates;
            if !still_unreachable {
                return None;
            }
            let report = clear_locked(&self.inner, &mut state, &mut effects);
            self.inner.changed.notify_all();
            report
        };
        finish_effects(effects);
        Some(report)
    }

    /// Single-endpoint `try_send` through the multi-wait engine:
    /// commits if capacity/receiver available, else registers a
    /// waiting sender holding `snapshot`. `cancelled` (unmasked
    /// pending cancellation) fails before anything is enqueued.
    ///
    /// Graph protection for channels referenced by `snapshot`
    /// starts at this call's entry claim. Before entry, the caller
    /// — e.g. an executor task frame holding the send value and
    /// its wrapper's external reference — is the in-progress root
    /// keeping those targets alive (SPEC 10.7).
    pub fn try_send(
        &self,
        snapshot: TransferSnapshot,
        cancelled: bool,
    ) -> Result<TrySend, ChannelOpError> {
        let raw = vec![RawEndpoint::from_self(self, RawKind::Send(snapshot))];
        match register_wait_inner(raw, cancelled)? {
            WaitRegistration::Completed(WaitOutcome::Sent { .. }) => Ok(TrySend::Committed),
            WaitRegistration::Completed(outcome) => Err(outcome
                .channel_error()
                .expect("completed send outcome is sent, closed, or cancelled")),
            WaitRegistration::Waiting(token) => Ok(TrySend::Waiting(token)),
        }
    }

    /// Single-endpoint `try_receive` through the multi-wait engine.
    pub fn try_receive(&self, cancelled: bool) -> Result<TryReceive, ChannelOpError> {
        let raw = vec![RawEndpoint::from_self(self, RawKind::Receive)];
        match register_wait_inner(raw, cancelled)? {
            WaitRegistration::Completed(WaitOutcome::Received { snapshot, .. }) => {
                Ok(TryReceive::Received(snapshot))
            }
            WaitRegistration::Completed(WaitOutcome::ClosedEmpty { .. }) => {
                Ok(TryReceive::ClosedEmpty)
            }
            WaitRegistration::Completed(outcome) => Err(outcome
                .channel_error()
                .expect("completed receive outcome carries no other error")),
            WaitRegistration::Waiting(token) => Ok(TryReceive::Waiting(token)),
        }
    }

    /// Clone of the head message a receiver would consume next --
    /// the oldest buffered snapshot, else the head live waiting
    /// sender's snapshot (rendezvous) -- without popping it or
    /// converting any channel-graph edges. Lets an executor
    /// materialize-before-commit: if materialization fails the
    /// message stays queued (or with its waiting sender) untouched
    /// and unreordered; if it succeeds the real receive pops the
    /// same snapshot (recognizable by `TransferSnapshot::id`).
    /// Advisory only: concurrent receivers may consume the head
    /// first, in which case callers fall back to materializing the
    /// actually-popped snapshot (and `requeue_received_snapshot`
    /// on failure).
    pub fn peek_receive_snapshot(&self) -> Option<TransferSnapshot> {
        let state = lock(&self.inner.state);
        if let Some(snapshot) = state.queue.front() {
            return Some(snapshot.clone());
        }
        for entry in &state.senders {
            if entry.token.is_completed() {
                continue;
            }
            return Some(entry.snapshot.clone());
        }
        None
    }

    /// Roll back one delivered snapshot back to the FRONT of this
    /// channel's queue (SPEC 10.7 atomic transfer): the exact
    /// inverse of a delivery -- per distinct channel handle in the
    /// snapshot, the internal->external conversion is undone
    /// (internal +1, external -1) with in-flight claims raised
    /// first and settled under each target's own lock, so the
    /// guarded sweep stands down throughout and edge counts end
    /// exactly as before delivery. The snapshot then pumps to any
    /// waiting receivers FIFO. Used when a receiver materialized
    /// a popped snapshot and materialization failed: the message
    /// is neither lost nor reordered (it predates everything
    /// queued behind it; a transient over-capacity length is the
    /// restored, previously delivered message itself).
    pub fn requeue_received_snapshot(&self, snapshot: TransferSnapshot) {
        for target in snapshot.channel_handles() {
            atomic_inc(&target.inner.in_flight_edges);
            let _guard = lock(&target.inner.state);
            atomic_inc(&target.inner.internal_refs);
            atomic_dec(&target.inner.external_refs);
            atomic_dec(&target.inner.in_flight_edges);
        }
        let mut effects = Effects::default();
        {
            let mut state = lock(&self.inner.state);
            state.queue.push_front(snapshot);
            pump_locked(&self.inner, self.capacity, &mut state, &mut effects);
            self.inner.changed.notify_all();
        }
        finish_effects(effects);
    }

    /// Blocking send for synchronous callers: registers through the
    /// same engine and waits its token. Not for executor threads.
    pub fn send_blocking(&self, snapshot: TransferSnapshot) -> Result<(), ChannelOpError> {
        match self.try_send(snapshot, false)? {
            TrySend::Committed => Ok(()),
            TrySend::Waiting(token) => match token.wait_blocking() {
                Some(WaitOutcome::Sent { .. }) => Ok(()),
                Some(outcome) => Err(outcome.channel_error().unwrap_or(ChannelOpError::Cancelled)),
                None => Err(ChannelOpError::Cancelled),
            },
        }
    }

    /// Blocking receive for synchronous callers. `Ok(None)` is
    /// closed-and-drained (`[false, none]` at the script surface).
    pub fn receive_blocking(&self) -> Result<Option<TransferSnapshot>, ChannelOpError> {
        match self.try_receive(false)? {
            TryReceive::Received(snapshot) => Ok(Some(snapshot)),
            TryReceive::ClosedEmpty => Ok(None),
            TryReceive::Waiting(token) => match token.wait_blocking() {
                Some(WaitOutcome::Received { snapshot, .. }) => Ok(Some(snapshot)),
                Some(WaitOutcome::ClosedEmpty { .. }) => Ok(None),
                Some(outcome) => Err(outcome.channel_error().unwrap_or(ChannelOpError::Cancelled)),
                None => Err(ChannelOpError::Cancelled),
            },
        }
    }
}

// ----- channel graph registry -----------------------------------------

/// Registry of live channels for mark/sweep collection (SPEC 10.7).
/// A runtime registers each channel on creation/materialization —
/// every channel that can participate in a cross-isolate cycle
/// (including unregistered intermediates reached through queued
/// snapshots, which are traversed during marking) must be
/// registered, because only registered channels are swept;
/// `sweep_unreachable` marks from channels with a positive external
/// reference count, following internal edges through queued/waiting
/// snapshots, then sweeps unmarked registered channels (dropping
/// their snapshots and releasing internal edges, cascading through
/// cycles) and unregisters them. The registry lock is never held
/// while a channel lock is taken.
#[derive(Default)]
pub struct ChannelGraph {
    channels: Mutex<HashMap<usize, Weak<ChannelShared>>>,
}

impl ChannelGraph {
    pub fn new() -> Self {
        ChannelGraph::default()
    }

    fn key(shared: &Arc<ChannelShared>) -> usize {
        Arc::as_ptr(shared) as usize
    }

    pub fn register(&self, shared: &Arc<ChannelShared>) -> bool {
        let mut channels = lock(&self.channels);
        // A stale entry whose allocation already dropped (and whose
        // address may since have been reused) does not count as a
        // live registration of this channel.
        let inserted = match channels.get(&Self::key(shared)) {
            Some(weak) => weak.upgrade().is_none(),
            None => true,
        };
        channels.insert(Self::key(shared), Arc::downgrade(shared));
        inserted
    }

    pub fn unregister(&self, shared: &Arc<ChannelShared>) {
        lock(&self.channels).remove(&Self::key(shared));
    }

    /// Strong handles to registered channels still strongly held
    /// anywhere; dead weak entries are pruned.
    pub fn live_channels(&self) -> Vec<Arc<ChannelShared>> {
        let mut channels = lock(&self.channels);
        let mut out = Vec::with_capacity(channels.len());
        // One upgrade per entry: collect live strong handles and
        // prune dead weak entries in the same pass.
        channels.retain(|_, weak| match weak.upgrade() {
            Some(shared) => {
                out.push(shared);
                true
            }
            None => false,
        });
        out
    }

    pub fn registered_count(&self) -> usize {
        self.live_channels().len()
    }

    /// Mark phase over an already-collected live-channel list:
    /// allocation keys of every channel reachable from a channel
    /// with a positive external reference count, following
    /// internal edges. Unregistered targets reached by an edge are
    /// included and traversed (their own edges are read directly).
    /// Each visited channel's snapshots are enumerated once.
    fn mark_reachable_from(live: &[Arc<ChannelShared>]) -> HashSet<usize> {
        let mut visited: HashSet<usize> = HashSet::with_capacity(live.len());
        let mut pending: VecDeque<Arc<ChannelShared>> = VecDeque::new();
        for channel in live {
            if channel.external_ref_count() > 0 && visited.insert(Self::key(channel)) {
                pending.push_back(channel.clone());
            }
        }
        while let Some(channel) = pending.pop_front() {
            for target in channel.internal_channel_handles() {
                if visited.insert(Self::key(&target)) {
                    pending.push_back(target);
                }
            }
        }
        visited
    }

    /// Mark phase: allocation keys of every channel reachable from a
    /// channel with a positive external reference count, following
    /// internal edges. Unregistered targets reached by an edge are
    /// included and traversed (their own edges are read directly).
    pub fn mark_reachable(&self) -> HashSet<usize> {
        Self::mark_reachable_from(&self.live_channels())
    }

    /// Guarded-sweep revalidation for one candidate, evaluated
    /// under all candidate locks from counters captured at the
    /// start of the locked epoch (and, for worklist dependents,
    /// predicted counters after subtracting the swept
    /// predecessors' recorded edges from both sides).
    fn candidate_still_unreachable(
        state: &ChannelState,
        external_refs: u64,
        in_flight_edges: u64,
        internal_refs: i64,
        expected_internal_from_candidates: i64,
    ) -> bool {
        !state.swept
            && external_refs == 0
            && in_flight_edges == 0
            && state.senders.is_empty()
            && state.receivers.is_empty()
            && internal_refs == expected_internal_from_candidates
    }

    pub fn is_reachable(&self, shared: &Arc<ChannelShared>) -> bool {
        self.mark_reachable().contains(&Self::key(shared))
    }

    /// Sweep phase: clear every registered channel the mark phase did
    /// not reach, cascading internal-edge releases, and unregister
    /// them. Channels with live waiters are never swept: a waiting
    /// entry holds an external reference, so such channels mark.
    ///
    /// One mark over one live-channel list, then one locked epoch:
    /// all candidates are locked simultaneously (fixed
    /// inner-address order, the same order multi-endpoint
    /// registration uses). Candidate-to-candidate edge counts are
    /// computed in a single pass over every candidate queued and
    /// waiting snapshot (distinct handles per snapshot, looked up
    /// in O(1) by allocation identity, recorded as outgoing
    /// edges), instead of rescanning every snapshot once per
    /// candidate. Every candidate is revalidated under all of
    /// those locks (external refs zero, no waiters, no delivery
    /// in flight, internal-ref count exactly the edges enumerated
    /// from the candidate set), and the still-unreachable ones
    /// are cleared before any lock is released, through a
    /// worklist seeded in lock order: sweeping a candidate
    /// subtracts its recorded edges from each dependent predicted
    /// internal and expected counts and revalidates that dependent
    /// under the same locks, so cascade releases are processed in
    /// place, one recorded edge per dependent visit, instead of
    /// restarting a full mark-and-scan pass per layer. No waiter
    /// registration, delivery pop, or edge conversion on any
    /// candidate can interleave with the check-and-clear, so a
    /// channel that became live after the mark is never swept.
    /// Deferred edge releases, snapshot drops, and unregistering
    /// run after all candidate locks are released, in the
    /// original clear order.
    pub fn sweep_unreachable(&self) -> ChannelGraphSweepReport {
        let mut report = ChannelGraphSweepReport::default();
        let live = self.live_channels();
        let reachable = Self::mark_reachable_from(&live);
        let mut candidates: Vec<Arc<ChannelShared>> = live
            .into_iter()
            .filter(|channel| !reachable.contains(&Self::key(channel)))
            .collect();
        if candidates.is_empty() {
            return report;
        }
        candidates.sort_by_key(|channel| Arc::as_ptr(&channel.inner) as usize);
        let candidate_count = candidates.len();
        let candidate_index_by_key: HashMap<usize, usize> = candidates
            .iter()
            .enumerate()
            .map(|(index, channel)| (Self::key(channel), index))
            .collect();
        let swept: Vec<Arc<ChannelShared>> = {
            let mut guards: Vec<MutexGuard<'_, ChannelState>> = candidates
                .iter()
                .map(|channel| lock(&channel.inner.state))
                .collect();
            // One pass over all candidate snapshots: count distinct
            // candidate-to-candidate edges per target and record
            // each source candidate outgoing target indexes (one
            // entry per (snapshot, target) incidence) for the
            // worklist. i64 counters let a dependent predicted
            // internal and expected counts move together when a
            // predecessor is swept, preserving the equality check
            // exactly without saturation artifacts.
            let mut expected: Vec<i64> = vec![0; candidate_count];
            let mut outgoing: Vec<Vec<usize>> = vec![Vec::new(); candidate_count];
            for (source, state) in guards.iter().enumerate() {
                let snapshots = state
                    .queue
                    .iter()
                    .chain(state.senders.iter().map(|sender| &sender.snapshot));
                for snapshot in snapshots {
                    for target in snapshot.channel_handle_refs() {
                        if let Some(&target_index) =
                            candidate_index_by_key.get(&(Arc::as_ptr(target) as usize))
                        {
                            expected[target_index] += 1;
                            outgoing[source].push(target_index);
                        }
                    }
                }
            }
            // Counter snapshot for this locked epoch. External,
            // internal, waiter, and swept state can only change
            // under these locks (all held), so only lock-free
            // in-flight claims can move concurrently, exactly as
            // with the previous per-candidate loads.
            let mut external_refs: Vec<u64> = Vec::with_capacity(candidate_count);
            let mut in_flight: Vec<u64> = Vec::with_capacity(candidate_count);
            let mut internal_refs: Vec<i64> = Vec::with_capacity(candidate_count);
            for channel in &candidates {
                external_refs.push(channel.inner.external_refs.load(SeqCst));
                in_flight.push(channel.inner.in_flight_edges.load(SeqCst));
                internal_refs.push(channel.inner.internal_refs.load(SeqCst) as i64);
            }
            let mut effects = Effects::default();
            let mut swept_arcs: Vec<Arc<ChannelShared>> = Vec::new();
            let mut swept_flag: Vec<bool> = vec![false; candidate_count];
            let mut enqueued: Vec<bool> = vec![false; candidate_count];
            let mut worklist: VecDeque<usize> = VecDeque::new();
            for index in 0..candidate_count {
                if Self::candidate_still_unreachable(
                    &guards[index],
                    external_refs[index],
                    in_flight[index],
                    internal_refs[index],
                    expected[index],
                ) {
                    enqueued[index] = true;
                    worklist.push_back(index);
                }
            }
            while let Some(index) = worklist.pop_front() {
                if swept_flag[index] {
                    continue;
                }
                swept_flag[index] = true;
                let swept_one =
                    clear_locked(&candidates[index].inner, &mut guards[index], &mut effects);
                report.channels_swept += 1;
                report.buffered_dropped += swept_one.buffered_dropped;
                report.waiting_senders_dropped += swept_one.waiting_senders_dropped;
                report.waiting_receivers_dropped += swept_one.waiting_receivers_dropped;
                report.internal_edges_released += swept_one.internal_edges_released;
                candidates[index].inner.changed.notify_all();
                swept_arcs.push(candidates[index].clone());
                // Cascade: this candidate queued and waiting
                // snapshots are being dropped, so each dependent
                // actual internal count will fall by its recorded
                // edges from here (deferred release, applied
                // after the locks drop) and its expected count
                // falls by the same amount. Revalidate dependents
                // in place under the still-held locks instead of
                // restarting the scan.
                for target_index in std::mem::take(&mut outgoing[index]) {
                    if swept_flag[target_index] {
                        continue;
                    }
                    internal_refs[target_index] -= 1;
                    expected[target_index] -= 1;
                    if !enqueued[target_index]
                        && Self::candidate_still_unreachable(
                            &guards[target_index],
                            external_refs[target_index],
                            in_flight[target_index],
                            internal_refs[target_index],
                            expected[target_index],
                        )
                    {
                        enqueued[target_index] = true;
                        worklist.push_back(target_index);
                    }
                }
            }
            if swept_arcs.is_empty() {
                Vec::new()
            } else {
                drop(guards);
                finish_effects(effects);
                swept_arcs
            }
        };
        for channel in &swept {
            self.unregister(channel);
        }
        report
    }

    /// Alias for `sweep_unreachable`.
    pub fn collect(&self) -> ChannelGraphSweepReport {
        self.sweep_unreachable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;

    fn snap_int(n: i64) -> TransferSnapshot {
        TransferSnapshot::from_value(&Value::int(n)).expect("snapshot")
    }

    fn snap_value(value: &Value) -> TransferSnapshot {
        TransferSnapshot::from_value(value).expect("snapshot")
    }

    /// A Reserved front receiver (its multi-wait token is being
    /// completed via another channel) must block bounded sends from
    /// overflowing the buffer and immediate receives from bypassing
    /// it. Reservation is forced directly here to deterministically
    /// reproduce the transient state a cross-channel pump creates.
    #[test]
    fn reserved_front_receiver_blocks_bounded_overflow_and_receive_bypass() {
        let a = Arc::new(ChannelShared::new_with_capacity(1, 1));
        let b = Arc::new(ChannelShared::new_with_capacity(2, 0));
        let token = match register_wait(
            vec![WaitEndpoint::receive(&a), WaitEndpoint::receive(&b)],
            false,
        )
        .expect("register")
        {
            WaitRegistration::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        assert!(
            token.inner.try_reserve(),
            "simulate other-channel pump claiming the token"
        );

        // First bounded send fits (queue 0 -> 1) and commits; the pump
        // cannot deliver into the Reserved receiver, so it stays queued.
        assert!(matches!(
            a.try_send(snap_int(1), false),
            Ok(TrySend::Committed)
        ));
        assert_eq!(a.queued_count(), 1);

        // Second bounded send must wait behind the full buffer — never
        // push past capacity just because a receiver entry exists.
        let overflowed_sender = match a.try_send(snap_int(2), false).expect("send 2") {
            TrySend::Waiting(token) => token,
            TrySend::Committed => {
                panic!("bounded send overflowed capacity behind Reserved receiver")
            }
        };
        assert_eq!(
            a.queued_count(),
            1,
            "queued_count must never exceed capacity"
        );

        // An immediate receive must not bypass the Reserved receiver.
        let behind_receiver = match a.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("receive bypassed Reserved front receiver: {other:?}"),
        };
        assert_eq!(a.queued_count(), 1);

        // Roll the reservation back and cancel the multi-wait token:
        // cleanup pumps a, delivering 1 to the receiver behind it and
        // promoting the waiting sender's 2 into the freed slot (FIFO).
        token.inner.release_reservation();
        assert!(matches!(token.cancel(), UnregisterOutcome::Removed));
        match behind_receiver.take_completion() {
            Some(WaitOutcome::Received { snapshot, .. }) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(1)
                );
            }
            other => panic!("expected Received(1), got {other:?}"),
        }
        match overflowed_sender.take_completion() {
            Some(WaitOutcome::Sent { endpoint_index: 0 }) => {}
            other => panic!("expected Sent, got {other:?}"),
        }
        assert_eq!(a.queued_count(), 1);
        match a.try_receive(false).expect("receive 2") {
            TryReceive::Received(snapshot) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(2)
                );
            }
            other => panic!("expected immediate 2, got {other:?}"),
        }
        assert_eq!(a.external_ref_count(), 1);
        assert_eq!(b.external_ref_count(), 1);
    }

    #[test]
    fn guarded_sweep_revalidates_external_waiter_and_internal_count() {
        let ch = Arc::new(ChannelShared::new_with_capacity(1, 1));
        // External reference present: refuse.
        assert!(ch.sweep_if_unreachable(0).is_none());
        assert!(!ch.is_swept());
        assert!(ch.release_external_ref().reached_zero);

        // A registered waiter (holds an external reference): refuse.
        let waiter = match ch.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        assert!(ch.sweep_if_unreachable(0).is_none());
        assert!(!ch.is_swept());
        assert!(matches!(waiter.cancel(), UnregisterOutcome::Removed));

        // Internal-count mismatch (a self-edge arrived from outside
        // the prediction): refuse; matching prediction sweeps.
        let self_value = Value::channel_with_shared(ch.clone());
        assert!(matches!(
            ch.try_send(snap_value(&self_value), false),
            Ok(TrySend::Committed)
        ));
        assert_eq!(ch.internal_ref_count(), 1);
        assert!(ch.sweep_if_unreachable(0).is_none());
        assert!(!ch.is_swept());
        assert_eq!(ch.queued_count(), 1);
        let report = ch.sweep_if_unreachable(1).expect("matching count sweeps");
        assert_eq!(report.buffered_dropped, 1);
        assert!(ch.is_swept());
        assert_eq!(ch.internal_ref_count(), 0);
        assert_eq!(ch.queued_count(), 0);
    }

    #[test]
    fn guarded_sweep_refuses_while_delivery_in_flight() {
        let target = Arc::new(ChannelShared::new_with_capacity(2, 0));
        assert!(target.release_external_ref().reached_zero);
        let held = Value::channel_with_shared(target.clone());
        let snapshot = snap_value(&held);
        register_snapshot_internal_edges(&snapshot);
        assert_eq!(target.internal_ref_count(), 1);
        drop(snapshot);
        // Simulate a delivery pop whose conversion is deferred: the
        // target is still counted internal, plus one in flight.
        atomic_inc(&target.inner.in_flight_edges);
        assert!(target.sweep_if_unreachable(1).is_none());
        assert!(!target.is_swept());
        atomic_dec(&target.inner.in_flight_edges);
        assert!(target.sweep_if_unreachable(1).is_some());
        assert!(target.is_swept());
    }

    /// Last-owner drop while a pump has the token Reserved marks it
    /// abandoned; when the reservation is released and a later pump
    /// re-reserves, stores, and must roll back, the token completes
    /// as Cancelled and no zombie entry blocks FIFO.
    #[test]
    fn abandoned_reserved_receiver_rolls_back_pump_and_completes_cancelled() {
        let a = Arc::new(ChannelShared::new_with_capacity(3, 0));
        let receiver_token = match a.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        let receiver_inner = receiver_token.inner.clone();
        assert!(receiver_token.inner.try_reserve());
        // Sender waits behind the Reserved receiver (not pending).
        let sender_token = match a.try_send(snap_int(7), false).expect("send") {
            TrySend::Waiting(token) => token,
            other => panic!("expected sender Waiting, got {other:?}"),
        };
        assert_eq!(a.waiting_receiver_count(), 1);
        assert_eq!(a.waiting_sender_count(), 1);
        // Last owner drops during the Reserved window: abandonment only.
        drop(receiver_token);
        receiver_inner.release_reservation();
        // Pump re-reserves, pops both, finds abandonment at store
        // time, rolls back (entries + deferred edges restored), and
        // completes the receiver as Cancelled.
        {
            let mut effects = Effects::default();
            {
                let mut state = lock(&a.inner.state);
                pump_locked(&a.inner, 0, &mut state, &mut effects);
            }
            finish_effects(effects);
        }
        assert_eq!(
            a.waiting_receiver_count(),
            0,
            "abandoned entry must not zombify"
        );
        assert_eq!(
            a.waiting_sender_count(),
            1,
            "sender survives receiver rollback"
        );
        match receiver_inner.take_outcome() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected Cancelled, got {other:?}"),
        }
        // Next receiver gets the sender's snapshot; sender completes.
        match a.try_receive(false).expect("receive") {
            TryReceive::Received(snapshot) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(7)
                );
            }
            other => panic!("expected Received(7), got {other:?}"),
        }
        match sender_token.take_completion() {
            Some(WaitOutcome::Sent { endpoint_index: 0 }) => {}
            other => panic!("expected Sent, got {other:?}"),
        }
        assert_eq!(a.external_ref_count(), 1);
    }

    #[test]
    fn deferred_register_raises_in_flight_and_blocks_guarded_sweep() {
        use std::sync::atomic::Ordering::SeqCst;
        let target = Arc::new(ChannelShared::new_with_capacity(4, 0));
        assert!(target.release_external_ref().reached_zero);
        let held = Value::channel_with_shared(target.clone());
        let snapshot = snap_value(&held);
        let mut effects = Effects::default();
        raise_registration_claims(&snapshot);
        defer_register_edges(&mut effects, &snapshot);
        assert_eq!(target.inner.in_flight_edges.load(SeqCst), 1);
        assert_eq!(target.internal_ref_count(), 0, "deferred: not yet applied");
        // Candidate-only prediction (0): in-flight blocks the sweep.
        assert!(target.sweep_if_unreachable(0).is_none());
        assert!(!target.is_swept());
        apply_deferred_edges(std::mem::take(&mut effects.deferred_edges));
        assert_eq!(target.internal_ref_count(), 1);
        assert_eq!(target.inner.in_flight_edges.load(SeqCst), 0);
        // Applied edge still mismatches a candidate-only prediction.
        assert!(target.sweep_if_unreachable(0).is_none());
        defer_release_edges(&mut effects, &snapshot);
        assert_eq!(target.inner.in_flight_edges.load(SeqCst), 1);
        apply_deferred_edges(std::mem::take(&mut effects.deferred_edges));
        assert_eq!(target.internal_ref_count(), 0);
        assert_eq!(target.inner.in_flight_edges.load(SeqCst), 0);
        assert!(target.sweep_if_unreachable(0).is_some());
        assert!(target.is_swept());
    }

    fn set_abandoned(token: &Arc<WaitInner>) {
        lock(&token.state).abandoned = true;
    }

    /// Sender abandoned at store time in the rendezvous pump: the
    /// receiver still gets the message, and the sender completes as
    /// Cancelled (stored while Reserved — a reserve-first completion
    /// would wedge it forever).
    #[test]
    fn abandoned_sender_in_rendezvous_pump_completes_cancelled() {
        let a = Arc::new(ChannelShared::new_with_capacity(5, 0));
        let receiver_token = match a.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        let receiver_inner = receiver_token.inner.clone();
        assert!(receiver_token.inner.try_reserve());
        let sender_token = match a.try_send(snap_int(7), false).expect("send") {
            TrySend::Waiting(token) => token,
            other => panic!("expected sender Waiting, got {other:?}"),
        };
        let sender_inner = sender_token.inner.clone();
        set_abandoned(&sender_inner);
        receiver_inner.release_reservation();
        {
            let mut effects = Effects::default();
            {
                let mut state = lock(&a.inner.state);
                pump_locked(&a.inner, 0, &mut state, &mut effects);
            }
            finish_effects(effects);
        }
        match receiver_token.take_completion() {
            Some(WaitOutcome::Received { snapshot, .. }) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(7)
                );
            }
            other => panic!("expected Received(7), got {other:?}"),
        }
        match sender_token.take_completion() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected sender Cancelled (not wedged Reserved), got {other:?}"),
        }
        assert_eq!(a.waiting_receiver_count(), 0);
        assert_eq!(a.waiting_sender_count(), 0);
        assert_eq!(a.external_ref_count(), 1);
    }

    /// Sender abandoned at store time in bounded promotion: the
    /// just-promoted snapshot is withdrawn, the sender completes as
    /// Cancelled, and its other-channel (multi-wait) entry is cleaned.
    #[test]
    fn abandoned_sender_in_promotion_completes_cancelled_and_cleans_multiwait() {
        let a = Arc::new(ChannelShared::new_with_capacity(6, 1));
        let b = Arc::new(ChannelShared::new_with_capacity(7, 0));
        assert!(matches!(
            a.try_send(snap_int(1), false),
            Ok(TrySend::Committed)
        ));
        let sender_token = match register_wait(
            vec![
                WaitEndpoint::send(&a, snap_int(2)),
                WaitEndpoint::receive(&b),
            ],
            false,
        )
        .expect("register")
        {
            WaitRegistration::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        assert_eq!(b.waiting_receiver_count(), 1);
        set_abandoned(&sender_token.inner);
        // Receiving frees the slot and pumps promotion into the
        // abandoned-store rollback path.
        match a.try_receive(false).expect("receive") {
            TryReceive::Received(snapshot) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(1)
                );
            }
            other => panic!("expected Received(1), got {other:?}"),
        }
        match sender_token.take_completion() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected sender Cancelled (not wedged Reserved), got {other:?}"),
        }
        assert_eq!(
            a.queued_count(),
            0,
            "abandoned promotion snapshot withdrawn"
        );
        assert_eq!(a.waiting_sender_count(), 0);
        assert_eq!(
            b.waiting_receiver_count(),
            0,
            "multiwait loser entry cleaned"
        );
        assert_eq!(a.external_ref_count(), 1);
        assert_eq!(b.external_ref_count(), 1);
    }

    /// Both endpoints abandoned inside one rendezvous match: receiver
    /// rollback must also complete the restored sender as Cancelled
    /// instead of releasing it back to Pending as a zombie.
    #[test]
    fn simultaneous_abandonment_rolls_back_without_zombie() {
        let a = Arc::new(ChannelShared::new_with_capacity(8, 0));
        let receiver_token = match a.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        let receiver_inner = receiver_token.inner.clone();
        assert!(receiver_token.inner.try_reserve());
        let sender_token = match a.try_send(snap_int(7), false).expect("send") {
            TrySend::Waiting(token) => token,
            other => panic!("expected sender Waiting, got {other:?}"),
        };
        let sender_inner = sender_token.inner.clone();
        set_abandoned(&receiver_inner);
        set_abandoned(&sender_inner);
        receiver_inner.release_reservation();
        {
            let mut effects = Effects::default();
            {
                let mut state = lock(&a.inner.state);
                pump_locked(&a.inner, 0, &mut state, &mut effects);
            }
            finish_effects(effects);
        }
        match receiver_inner.take_outcome() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected receiver Cancelled, got {other:?}"),
        }
        match sender_token.take_completion() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected sender Cancelled (not zombie Pending), got {other:?}"),
        }
        assert_eq!(a.waiting_receiver_count(), 0);
        assert_eq!(a.waiting_sender_count(), 0);
        assert_eq!(a.queued_count(), 0, "abandoned snapshot never delivered");
        // FIFO not wedged: a fresh pair completes normally.
        let sender2 = match a.try_send(snap_int(9), false).expect("send 9") {
            TrySend::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        match a.try_receive(false).expect("receive 9") {
            TryReceive::Received(snapshot) => {
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(9)
                );
            }
            other => panic!("expected Received(9), got {other:?}"),
        }
        match sender2.take_completion() {
            Some(WaitOutcome::Sent { endpoint_index: 0 }) => {}
            other => panic!("expected Sent, got {other:?}"),
        }
        assert_eq!(a.external_ref_count(), 1);
    }

    /// Direct-handoff abandonment: the registration claim is
    /// re-raised before deferred rollback (no zero window), then
    /// transfers to the waiting-sender registration.
    #[test]
    fn direct_handoff_abandonment_reraises_claim_and_waits() {
        use std::sync::atomic::Ordering::SeqCst;
        let target = Arc::new(ChannelShared::new_with_capacity(9, 0));
        let a = Arc::new(ChannelShared::new_with_capacity(10, 0));
        let receiver_token = match a.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        let receiver_inner = receiver_token.inner.clone();
        set_abandoned(&receiver_inner);
        let held = Value::list(vec![Value::channel_with_shared(target.clone())]);
        let sender_token = match a.try_send(snap_value(&held), false).expect("send") {
            TrySend::Waiting(token) => token,
            other => panic!("expected fallback Waiting sender, got {other:?}"),
        };
        assert_eq!(a.waiting_sender_count(), 1);
        assert_eq!(a.waiting_receiver_count(), 0, "abandoned receiver cleaned");
        assert_eq!(
            target.internal_ref_count(),
            1,
            "waiting sender edge registered"
        );
        assert_eq!(
            target.inner.in_flight_edges.load(SeqCst),
            0,
            "claims settled after apply"
        );
        match receiver_inner.take_outcome() {
            Some(WaitOutcome::Cancelled) => {}
            other => panic!("expected receiver Cancelled, got {other:?}"),
        }
        match a.try_receive(false).expect("drain") {
            TryReceive::Received(snapshot) => {
                assert_eq!(snapshot.materialize_default().expect("materialize"), held);
            }
            other => panic!("expected Received(held), got {other:?}"),
        }
        match sender_token.take_completion() {
            Some(WaitOutcome::Sent { endpoint_index: 0 }) => {}
            other => panic!("expected Sent, got {other:?}"),
        }
        assert_eq!(target.internal_ref_count(), 0);
        assert_eq!(target.external_ref_count(), 2);
    }

    /// Multi-endpoint registration must scale near-linearly, not
    /// quadratically, in the endpoint count E (#47): registration
    /// used to rescan all E slots per endpoint (slot dedupe, the
    /// phase-1/phase-2/winner guard lookups, and insert_waiting's
    /// verdict/live-channel/registration passes), so per-endpoint
    /// cost grew with E. Best-of-many timings (the minimum is robust
    /// to scheduler pauses) for E and 4E must have comparable
    /// per-endpoint cost: linear/log-linear registration (including
    /// the E log E slot sort) predicts a ratio near 1, while
    /// quadratic registration predicts ~4. Endpoint construction
    /// and cancellation (also linear) are outside the timed window.
    #[test]
    fn multiwait_registration_scales_near_linearly_in_endpoints() {
        use std::time::{Duration, Instant};

        const SMALL: usize = 1024;
        const LARGE: usize = 4096;
        const WARMUP_REPS: usize = 2;
        const REPS: usize = 15;

        let channels: Vec<Arc<ChannelShared>> = (0..LARGE)
            .map(|id| Arc::new(ChannelShared::new_with_capacity(1000 + id as u64, 1)))
            .collect();

        // Register an all-live multi-receive wait over the given
        // channels (empty channels, no committable or terminal
        // endpoint), timing only the registration, then cancel it.
        let timed_register = |channels: &[Arc<ChannelShared>], reps: usize| -> Duration {
            let mut best = Duration::MAX;
            for _ in 0..reps {
                let endpoints: Vec<WaitEndpoint> =
                    channels.iter().map(WaitEndpoint::receive).collect();
                let start = Instant::now();
                let registration = register_wait(endpoints, false).expect("register wait");
                let elapsed = start.elapsed();
                let token = match registration {
                    WaitRegistration::Waiting(token) => token,
                    other => panic!("expected Waiting, got {other:?}"),
                };
                assert!(matches!(token.cancel(), UnregisterOutcome::Removed));
                best = best.min(elapsed);
            }
            best
        };

        timed_register(&channels[..SMALL], WARMUP_REPS);
        timed_register(&channels[..LARGE], WARMUP_REPS);
        let small_best = timed_register(&channels[..SMALL], REPS);
        let large_best = timed_register(&channels[..LARGE], REPS);
        let small_per_endpoint = small_best / SMALL as u32;
        let large_per_endpoint = large_best / LARGE as u32;
        eprintln!(
            "multiwait registration: E={SMALL} best={small_best:?} ({small_per_endpoint:?}/endpoint), E={LARGE} best={large_best:?} ({large_per_endpoint:?}/endpoint)"
        );
        assert!(
            large_per_endpoint <= small_per_endpoint * 2,
            "per-endpoint registration cost grew quadratically: E={SMALL} {small_per_endpoint:?}/endpoint vs E={LARGE} {large_per_endpoint:?}/endpoint"
        );

        // Registration at scale is also exact: every cancelled wait
        // above left no waiter entries or external references behind
        // on any channel...
        for channel in &channels {
            assert_eq!(channel.waiting_receiver_count(), 0);
            assert_eq!(channel.external_ref_count(), 1);
        }

        // ...and the committable winner at the last endpoint reports
        // its exact endpoint index and payload.
        let last = LARGE - 1;
        assert!(matches!(
            channels[last].try_send(snap_int(47), false),
            Ok(TrySend::Committed)
        ));
        let outcome = register_wait(channels.iter().map(WaitEndpoint::receive).collect(), false)
            .expect("register wait")
            .into_completed()
            .expect("last endpoint committable");
        match outcome {
            WaitOutcome::Received {
                endpoint_index,
                snapshot,
            } => {
                assert_eq!(endpoint_index, last);
                assert_eq!(
                    snapshot.materialize_default().expect("materialize"),
                    Value::int(47)
                );
            }
            other => panic!("expected Received from last endpoint, got {other:?}"),
        }
        assert_eq!(channels[last].external_ref_count(), 1);
    }

    /// Channel-graph sweep must scale near-linearly in the
    /// unreachable candidate count C (#50): the previous sweep
    /// recomputed the expected internal count of every candidate
    /// by rescanning every candidate queued and waiting snapshot
    /// (O(C*C*Q) per pass) and restarted full mark/scan passes
    /// after sweeping, so per-candidate sweep cost grew with C.
    /// Best-of-many timings (the minimum is robust to scheduler
    /// pauses) for N and 4N candidates, each channel queueing
    /// several messages referencing the next channel in a cycle,
    /// must have comparable per-candidate cost: a one-pass count
    /// plus worklist predicts a ratio near 1, while the previous
    /// per-candidate rescan predicts roughly 4.
    #[test]
    fn channel_graph_sweep_scales_near_linearly_in_candidates() {
        use std::time::{Duration, Instant};

        const SMALL: usize = 1024;
        const LARGE: usize = 4096;
        const MESSAGES: usize = 2;
        const WARMUP_REPS: usize = 2;
        const REPS: usize = 11;

        // A registered cycle: each channel queues MESSAGES snapshots
        // referencing the next channel, then every creation
        // external reference is released, so the whole cycle is one
        // unreachable candidate set with N*MESSAGES buffered
        // snapshots and internal edges.
        let build_cycle =
            |n: usize, messages: usize, id_base: u64| -> (ChannelGraph, Vec<Arc<ChannelShared>>) {
                let graph = ChannelGraph::new();
                let channels: Vec<Arc<ChannelShared>> = (0..n)
                    .map(|index| {
                        Arc::new(ChannelShared::new_with_capacity(
                            id_base + index as u64,
                            messages,
                        ))
                    })
                    .collect();
                for channel in &channels {
                    graph.register(channel);
                }
                for (index, channel) in channels.iter().enumerate() {
                    let target = &channels[(index + 1) % n];
                    for message in 0..messages {
                        let held = Value::list(vec![
                            Value::int(message as i64),
                            Value::channel_with_shared(target.clone()),
                        ]);
                        assert!(matches!(
                            channel.try_send(snap_value(&held), false),
                            Ok(TrySend::Committed)
                        ));
                    }
                }
                for channel in &channels {
                    assert!(channel.release_external_ref().reached_zero);
                }
                (graph, channels)
            };

        let timed_sweep = |n: usize, messages: usize, reps: usize| -> Duration {
            let mut best = Duration::MAX;
            for rep in 0..reps {
                let (graph, channels) = build_cycle(n, messages, 900_000 + rep as u64 * 10_000);
                let start = Instant::now();
                let report = graph.sweep_unreachable();
                let elapsed = start.elapsed();
                assert_eq!(report.channels_swept, n);
                assert_eq!(report.buffered_dropped, n * messages);
                assert_eq!(report.internal_edges_released, n * messages);
                assert_eq!(report.waiting_senders_dropped, 0);
                assert_eq!(report.waiting_receivers_dropped, 0);
                for channel in &channels {
                    assert!(channel.is_swept());
                    assert_eq!(channel.internal_ref_count(), 0);
                }
                assert_eq!(graph.registered_count(), 0);
                best = best.min(elapsed);
            }
            best
        };

        timed_sweep(SMALL, MESSAGES, WARMUP_REPS);
        timed_sweep(LARGE, MESSAGES, WARMUP_REPS);
        let small_best = timed_sweep(SMALL, MESSAGES, REPS);
        let large_best = timed_sweep(LARGE, MESSAGES, REPS);
        let small_per_candidate = small_best / SMALL as u32;
        let large_per_candidate = large_best / LARGE as u32;
        eprintln!(
            "channel graph sweep: N={SMALL} best={small_best:?} ({small_per_candidate:?}/candidate), N={LARGE} best={large_best:?} ({large_per_candidate:?}/candidate)"
        );
        assert!(
            large_per_candidate <= small_per_candidate * 2,
            "per-candidate sweep cost grew superlinearly: N={SMALL} {small_per_candidate:?}/candidate vs N={LARGE} {large_per_candidate:?}/candidate"
        );

        // Exact deterministic end state on a fresh cycle, including
        // no leaked strong references once the test handles drop.
        let (graph, channels) = build_cycle(128, 3, 700_000);
        let weaks: Vec<_> = channels
            .iter()
            .map(|channel| Arc::downgrade(channel))
            .collect();
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 128);
        assert_eq!(report.buffered_dropped, 384);
        assert_eq!(report.internal_edges_released, 384);
        assert_eq!(graph.registered_count(), 0);
        drop(channels);
        for weak in &weaks {
            assert!(weak.upgrade().is_none(), "swept cycle leaked a strong ref");
        }
    }

    /// Graph-level guarded revalidation: a candidate cycle whose
    /// channels gain in-flight delivery claims (simulated directly,
    /// as in the single-channel guarded tests) is refused under
    /// the candidate locks, untouched; once the claims settle the
    /// same sweep sweeps the whole cycle with exact counts.
    #[test]
    fn graph_sweep_refuses_candidates_with_in_flight_edges() {
        use std::sync::atomic::Ordering::SeqCst;

        let graph = ChannelGraph::new();
        let a = Arc::new(ChannelShared::new_with_capacity(41, 1));
        let b = Arc::new(ChannelShared::new_with_capacity(42, 1));
        graph.register(&a);
        graph.register(&b);
        a.try_send(snap_value(&Value::channel_with_shared(b.clone())), false)
            .expect("a queues b");
        b.try_send(snap_value(&Value::channel_with_shared(a.clone())), false)
            .expect("b queues a");
        assert!(a.release_external_ref().reached_zero);
        assert!(b.release_external_ref().reached_zero);

        atomic_inc(&a.inner.in_flight_edges);
        atomic_inc(&b.inner.in_flight_edges);
        assert_eq!(a.inner.in_flight_edges.load(SeqCst), 1);
        assert_eq!(b.inner.in_flight_edges.load(SeqCst), 1);
        let refused = graph.sweep_unreachable();
        assert_eq!(refused.channels_swept, 0);
        assert_eq!(refused.buffered_dropped, 0);
        assert_eq!(refused.internal_edges_released, 0);
        assert!(!a.is_swept() && !b.is_swept());
        assert_eq!(a.queued_count(), 1);
        assert_eq!(b.queued_count(), 1);
        assert_eq!(graph.registered_count(), 2);

        atomic_dec(&a.inner.in_flight_edges);
        atomic_dec(&b.inner.in_flight_edges);
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 2);
        assert_eq!(report.buffered_dropped, 2);
        assert_eq!(report.internal_edges_released, 2);
        assert!(a.is_swept() && b.is_swept());
        assert_eq!(a.internal_ref_count(), 0);
        assert_eq!(b.internal_ref_count(), 0);
        assert_eq!(graph.registered_count(), 0);
    }

    /// Graph-level guarded revalidation: a candidate with a live
    /// waiter entry is refused under the candidate locks even when
    /// its external count reads zero (the entry state is rechecked
    /// directly, isolating the no-waiters condition). Its
    /// unreachable predecessor still sweeps exactly; cancelling
    /// the waiter then lets the candidate sweep.
    #[test]
    fn graph_sweep_refuses_candidate_with_waiter_entry() {
        let graph = ChannelGraph::new();
        let a = Arc::new(ChannelShared::new_with_capacity(51, 1));
        let b = Arc::new(ChannelShared::new_with_capacity(52, 1));
        graph.register(&a);
        graph.register(&b);
        // a queues a snapshot referencing b; b itself is empty.
        a.try_send(snap_value(&Value::channel_with_shared(b.clone())), false)
            .expect("a queues b");
        assert!(a.release_external_ref().reached_zero);
        assert!(b.release_external_ref().reached_zero);

        let waiter = match b.try_receive(false).expect("receive") {
            TryReceive::Waiting(token) => token,
            other => panic!("expected Waiting, got {other:?}"),
        };
        assert_eq!(b.waiting_receiver_count(), 1);
        // Isolate the waiter-entry check: drop the waiter-held
        // external reference directly so the mark phase sees zero
        // while the entry remains registered.
        assert!(b.release_external_ref().reached_zero);
        assert_eq!(b.external_ref_count(), 0);

        let refused = graph.sweep_unreachable();
        assert_eq!(refused.channels_swept, 1, "only the predecessor sweeps");
        assert_eq!(refused.buffered_dropped, 1);
        assert_eq!(refused.internal_edges_released, 1);
        assert!(a.is_swept());
        assert!(!b.is_swept(), "waiter entry must refuse the candidate");
        assert_eq!(b.internal_ref_count(), 0, "predecessor edge released");
        assert_eq!(b.waiting_receiver_count(), 1);

        assert!(matches!(waiter.cancel(), UnregisterOutcome::Removed));
        assert_eq!(b.waiting_receiver_count(), 0);
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 1);
        assert_eq!(report.buffered_dropped, 0);
        assert_eq!(report.internal_edges_released, 0);
        assert!(b.is_swept());
        assert_eq!(graph.registered_count(), 0);
    }

    /// Graph-level external-reference refusal: while any cycle
    /// member retains an external reference the whole cycle marks
    /// and nothing sweeps; releasing the last one sweeps it all
    /// with exact counts.
    #[test]
    fn graph_sweep_refuses_externally_referenced_cycle() {
        let graph = ChannelGraph::new();
        let a = Arc::new(ChannelShared::new_with_capacity(61, 1));
        let b = Arc::new(ChannelShared::new_with_capacity(62, 1));
        graph.register(&a);
        graph.register(&b);
        a.try_send(snap_value(&Value::channel_with_shared(b.clone())), false)
            .expect("a queues b");
        b.try_send(snap_value(&Value::channel_with_shared(a.clone())), false)
            .expect("b queues a");
        assert!(a.release_external_ref().reached_zero);
        // b retains its creation external reference.
        let refused = graph.sweep_unreachable();
        assert_eq!(refused.channels_swept, 0);
        assert!(!a.is_swept() && !b.is_swept());
        assert_eq!(a.queued_count(), 1);
        assert_eq!(b.queued_count(), 1);

        assert!(b.release_external_ref().reached_zero);
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 2);
        assert_eq!(report.buffered_dropped, 2);
        assert_eq!(report.internal_edges_released, 2);
        assert!(a.is_swept() && b.is_swept());
        assert_eq!(graph.registered_count(), 0);
    }
}
