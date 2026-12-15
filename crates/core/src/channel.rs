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
//! sweep, losing-endpoint removal) releases them. `ChannelGraph`
//! marks from externally referenced channels following
//! `internal_channel_handles()` edges and sweeps the rest.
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
//! External/internal reference counts are lock-free atomics, so edge
//! adjustments on *other* channels never lock those channels.
//! Collection therefore never races a mutating operation on a channel
//! being swept: sweeping takes that channel's own lock.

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
}

fn finish_effects(mut effects: Effects) {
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
}

struct WaitInner {
    id: u64,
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
            state: Mutex::new(TokenState {
                phase: TokenPhase::Pending,
                outcome: None,
                taken: false,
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
/// finds it already completed).
#[derive(Clone)]
pub struct WaitToken {
    inner: Arc<WaitInner>,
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

fn store_reserved_outcome(
    token: &Arc<WaitInner>,
    outcome: WaitOutcome,
    effects: &mut Effects,
) -> bool {
    {
        let mut state = lock(&token.state);
        if state.phase != TokenPhase::Reserved {
            return false;
        }
        state.outcome = Some(outcome);
        state.phase = TokenPhase::Completed;
    }
    token.changed.notify_all();
    if let Some(waker) = lock(&token.waker).take() {
        effects.wakes.push(waker);
    }
    effects.completed_tokens.push(token.clone());
    true
}

fn complete_token(token: &Arc<WaitInner>, outcome: WaitOutcome, effects: &mut Effects) -> bool {
    token.try_reserve() && store_reserved_outcome(token, outcome, effects)
}

fn remove_token_entries_locked(
    inner: &ChannelInner,
    state: &mut ChannelState,
    token: &Arc<WaitInner>,
    dropped: &mut Vec<TransferSnapshot>,
) {
    let mut kept_senders: VecDeque<SenderEntry> = VecDeque::with_capacity(state.senders.len());
    for entry in state.senders.drain(..) {
        if Arc::ptr_eq(&entry.token, token) {
            atomic_dec(&inner.external_refs);
            release_snapshot_internal_edges(&entry.snapshot);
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
            remove_token_entries_locked(inner, &mut state, token, &mut dropped);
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
/// channel queue or a waiting sender entry.
pub fn register_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.internal_refs);
    }
}

/// Release the internal edges `register_snapshot_internal_edges`
/// added for `snapshot`, as when it is dropped without delivery
/// (cancelled/closed/swept/losing entries). Saturating: releasing
/// more often than registering never underflows.
pub fn release_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_dec(&target.inner.internal_refs);
    }
}

/// Convert `snapshot`'s internal edges to external references, as
/// when a queued/waiting snapshot is delivered to a receiver for
/// materialization into the destination heap (SPEC 10.7).
pub fn materialize_snapshot_internal_edges(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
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
        release_snapshot_internal_edges(&entry.snapshot);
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
            let receiver = state.receivers.pop_front().expect("receiver checked");
            let snapshot = state.queue.pop_front().expect("message checked");
            atomic_dec(&inner.external_refs);
            materialize_snapshot_internal_edges(&snapshot);
            store_reserved_outcome(
                &receiver.token,
                WaitOutcome::Received {
                    endpoint_index: receiver.endpoint_index,
                    snapshot,
                },
                effects,
            );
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
            let receiver = state.receivers.pop_front().expect("receiver checked");
            let sender = state.senders.pop_front().expect("sender checked");
            atomic_dec(&inner.external_refs);
            atomic_dec(&inner.external_refs);
            materialize_snapshot_internal_edges(&sender.snapshot);
            store_reserved_outcome(
                &receiver.token,
                WaitOutcome::Received {
                    endpoint_index: receiver.endpoint_index,
                    snapshot: sender.snapshot,
                },
                effects,
            );
            store_reserved_outcome(
                &sender.token,
                WaitOutcome::Sent {
                    endpoint_index: sender.endpoint_index,
                },
                effects,
            );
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
            store_reserved_outcome(
                &sender.token,
                WaitOutcome::Sent {
                    endpoint_index: sender.endpoint_index,
                },
                effects,
            );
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
        release_snapshot_internal_edges(&sender.snapshot);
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

fn sweep_locked(
    inner: &ChannelInner,
    state: &mut ChannelState,
    effects: &mut Effects,
) -> ChannelSweepReport {
    let mut report = ChannelSweepReport::default();
    state.closed = true;
    state.swept = true;
    while let Some(snapshot) = state.queue.pop_front() {
        report.internal_edges_released += snapshot.channel_handles().len();
        release_snapshot_internal_edges(&snapshot);
        effects.dropped_snapshots.push(snapshot);
        report.buffered_dropped += 1;
    }
    while let Some(sender) = state.senders.pop_front() {
        atomic_dec(&inner.external_refs);
        report.internal_edges_released += sender.snapshot.channel_handles().len();
        release_snapshot_internal_edges(&sender.snapshot);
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

fn drain_losing_snapshots(endpoints: &mut [Option<RawEndpoint>], effects: &mut Effects) {
    for endpoint in endpoints.iter_mut() {
        if let Some(RawEndpoint {
            kind: RawKind::Send(snapshot),
            ..
        }) = endpoint.take()
        {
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
            } else if state.queue.len() < endpoint.capacity || !state.receivers.is_empty() {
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
            if !state.queue.is_empty() || pending_sender {
                Verdict::Committable
            } else if state.closed || state.swept {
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
    slots: &[ChannelSlot],
    guards: &mut [MutexGuard<'_, ChannelState>],
    options: &mut [Option<RawEndpoint>],
    effects: &mut Effects,
) -> WaitRegistration {
    let mut live_channels: Vec<Arc<ChannelInner>> = Vec::new();
    let mut any_live = false;
    let mut first_closed_send: Option<usize> = None;
    for (index, endpoint) in options.iter().enumerate() {
        let endpoint = endpoint.as_ref().expect("present");
        let key = endpoint.key;
        let verdict = {
            let state = &*guards[slots
                .iter()
                .position(|slot| slot.key == key)
                .expect("slot exists for endpoint channel")];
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
                if !live_channels
                    .iter()
                    .any(|c| Arc::ptr_eq(c, &endpoint.inner))
                {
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
                    let state = &*guards[slots
                        .iter()
                        .position(|slot| slot.key == key)
                        .expect("slot exists for endpoint channel")];
                    state.closed || state.swept
                };
                if is_closed {
                    effects.dropped_snapshots.push(snapshot);
                } else {
                    register_snapshot_internal_edges(&snapshot);
                    atomic_inc(&inner.external_refs);
                    let state = &mut *guards[slots
                        .iter()
                        .position(|slot| slot.key == key)
                        .expect("slot exists for endpoint channel")];
                    state.senders.push_back(SenderEntry {
                        token: token.clone(),
                        endpoint_index: index,
                        snapshot,
                    });
                }
            }
            RawKind::Receive => {
                atomic_inc(&inner.external_refs);
                let state = &mut *guards[slots
                    .iter()
                    .position(|slot| slot.key == key)
                    .expect("slot exists for endpoint channel")];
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
    // Distinct channels in fixed (address) lock order.
    let mut slots: Vec<ChannelSlot> = Vec::new();
    for endpoint in &endpoints {
        if !slots.iter().any(|slot| slot.key == endpoint.key) {
            slots.push(ChannelSlot {
                key: endpoint.key,
                inner: endpoint.inner.clone(),
            });
        }
    }
    slots.sort_by_key(|slot| slot.key);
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
            let state = &mut *guards[slots
                .iter()
                .position(|slot| slot.key == key)
                .expect("slot exists for endpoint channel")];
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
                            let state = &mut *guards[slots
                                .iter()
                                .position(|slot| slot.key == key)
                                .expect("slot exists for endpoint channel")];
                            prune_stale_fronts(&inner, state, &mut effects);
                            state.receivers.front().map(|entry| entry.token.clone())
                        };
                        match receiver_token {
                            Some(token) if token.try_reserve() => {
                                let state = &mut *guards[slots
                                    .iter()
                                    .position(|slot| slot.key == key)
                                    .expect("slot exists for endpoint channel")];
                                let receiver = state
                                    .receivers
                                    .pop_front()
                                    .expect("reserved receiver still queued");
                                atomic_dec(&inner.external_refs);
                                materialize_snapshot_internal_edges(&snapshot);
                                store_reserved_outcome(
                                    &receiver.token,
                                    WaitOutcome::Received {
                                        endpoint_index: receiver.endpoint_index,
                                        snapshot,
                                    },
                                    &mut effects,
                                );
                                drain_losing_snapshots(&mut options, &mut effects);
                                WaitRegistration::Completed(WaitOutcome::Sent {
                                    endpoint_index: index,
                                })
                            }
                            _ => {
                                options[index] = Some(RawEndpoint {
                                    key,
                                    inner: inner.clone(),
                                    capacity,
                                    kind: RawKind::Send(snapshot),
                                });
                                insert_waiting(&slots, &mut guards, &mut options, &mut effects)
                            }
                        }
                    } else {
                        register_snapshot_internal_edges(&snapshot);
                        let state = &mut *guards[slots
                            .iter()
                            .position(|slot| slot.key == key)
                            .expect("slot exists for endpoint channel")];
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
                        let state = &mut *guards[slots
                            .iter()
                            .position(|slot| slot.key == key)
                            .expect("slot exists for endpoint channel")];
                        prune_stale_fronts(&inner, state, &mut effects);
                        if let Some(snapshot) = state.queue.pop_front() {
                            materialize_snapshot_internal_edges(&snapshot);
                            Some(snapshot)
                        } else if let Some(sender_token) =
                            state.senders.front().map(|entry| entry.token.clone())
                        {
                            if sender_token.try_reserve() {
                                let sender = state
                                    .senders
                                    .pop_front()
                                    .expect("reserved sender still queued");
                                atomic_dec(&inner.external_refs);
                                materialize_snapshot_internal_edges(&sender.snapshot);
                                let snapshot = sender.snapshot;
                                store_reserved_outcome(
                                    &sender.token,
                                    WaitOutcome::Sent {
                                        endpoint_index: sender.endpoint_index,
                                    },
                                    &mut effects,
                                );
                                Some(snapshot)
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
                            let state = &mut *guards[slots
                                .iter()
                                .position(|slot| slot.key == key)
                                .expect("slot exists for endpoint channel")];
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
                            insert_waiting(&slots, &mut guards, &mut options, &mut effects)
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
                let state = &mut *guards[slots
                    .iter()
                    .position(|slot| slot.key == key)
                    .expect("slot exists for endpoint channel")];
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
                insert_waiting(&slots, &mut guards, &mut options, &mut effects)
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
/// (taken in fixed address order): the first immediately committable
/// endpoint commits exactly once, a first terminal closed/drained
/// receive completes closed-empty, closed send endpoints are ignored
/// while any live endpoint remains, and otherwise every live endpoint
/// is registered under one returned token. Losing endpoints never
/// consume or reorder messages.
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
        atomic_inc(&self.inner.external_refs)
    }
    /// Release one external handle. Reaching zero is the runtime's
    /// signal to run channel-graph collection.
    pub fn release_external_ref(&self) -> ExternalRefRelease {
        let remaining = atomic_dec(&self.inner.external_refs);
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
            for target in snapshot.channel_handles() {
                if seen.insert(Arc::as_ptr(&target) as usize) {
                    out.push(target);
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

    /// Deterministic sweep of this channel's queued/waiting snapshots
    /// (collector use on an unreachable channel): releases their
    /// internal edges, drops the snapshots, wakes any waiters with
    /// the closed outcomes, and marks the channel swept so later
    /// sends fail closed and receives observe closed-empty.
    pub fn sweep(&self) -> ChannelSweepReport {
        let mut effects = Effects::default();
        let report = {
            let mut state = lock(&self.inner.state);
            let report = sweep_locked(&self.inner, &mut state, &mut effects);
            self.inner.changed.notify_all();
            report
        };
        finish_effects(effects);
        report
    }

    /// Single-endpoint `try_send` through the multi-wait engine:
    /// commits if capacity/receiver available, else registers a
    /// waiting sender holding `snapshot`. `cancelled` (unmasked
    /// pending cancellation) fails before anything is enqueued.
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
/// A runtime registers each channel on creation/materialization;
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
        let inserted = !channels.contains_key(&Self::key(shared));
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
        channels.retain(|_, weak| weak.upgrade().is_some());
        channels
            .values()
            .filter_map(|weak| weak.upgrade())
            .collect()
    }

    pub fn registered_count(&self) -> usize {
        self.live_channels().len()
    }

    /// Mark phase: allocation keys of every channel reachable from a
    /// channel with a positive external reference count, following
    /// internal edges. Unregistered targets reached by an edge are
    /// included and traversed (their own edges are read directly).
    pub fn mark_reachable(&self) -> HashSet<usize> {
        let mut visited: HashSet<usize> = HashSet::new();
        let mut pending: VecDeque<Arc<ChannelShared>> = VecDeque::new();
        for channel in self.live_channels() {
            if channel.external_ref_count() > 0 && visited.insert(Self::key(&channel)) {
                pending.push_back(channel);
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

    pub fn is_reachable(&self, shared: &Arc<ChannelShared>) -> bool {
        self.mark_reachable().contains(&Self::key(shared))
    }

    /// Sweep phase: clear every registered channel the mark phase did
    /// not reach, cascading internal-edge releases, and unregister
    /// them. Channels with live waiters are never swept: a waiting
    /// entry holds an external reference, so such channels mark.
    pub fn sweep_unreachable(&self) -> ChannelGraphSweepReport {
        let live = self.live_channels();
        let reachable = self.mark_reachable();
        let mut report = ChannelGraphSweepReport::default();
        for channel in &live {
            if !reachable.contains(&Self::key(channel)) {
                let swept = channel.sweep();
                report.channels_swept += 1;
                report.buffered_dropped += swept.buffered_dropped;
                report.waiting_senders_dropped += swept.waiting_senders_dropped;
                report.waiting_receivers_dropped += swept.waiting_receivers_dropped;
                report.internal_edges_released += swept.internal_edges_released;
                self.unregister(channel);
            }
        }
        report
    }

    /// Alias for `sweep_unreachable`.
    pub fn collect(&self) -> ChannelGraphSweepReport {
        self.sweep_unreachable()
    }
}
