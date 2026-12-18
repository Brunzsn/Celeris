//! Multi-endpoint wait tokens, reservation/cancellation outcomes, snapshot
//! edge registration, and atomic wait registration.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenPhase {
    Pending,
    Reserved,
    Completed,
}

pub(crate) struct TokenState {
    pub(crate) phase: TokenPhase,
    pub(crate) outcome: Option<WaitOutcome>,
    pub(crate) taken: bool,
    /// Set when the last `WaitToken` owner dropped the token while
    /// the wait was Pending or Reserved. A reserver that observes it
    /// at store time must roll its delivery back and complete the
    /// token as `Cancelled` instead of storing the intended outcome.
    pub(crate) abandoned: bool,
}

pub(crate) struct WaitInner {
    pub(crate) id: u64,
    /// Number of live `WaitToken` clones (owner counting for Drop:
    /// only the last clone's drop abandons/cancels the wait).
    pub(crate) owners: AtomicU64,
    pub(crate) state: Mutex<TokenState>,
    pub(crate) changed: Condvar,
    pub(crate) waker: Mutex<Option<Waker>>,
    /// Distinct channel inners this token registered on (for
    /// unregister/cleanup). Strong `Arc`s keep the state alive while
    /// entries may still reference the token.
    pub(crate) channels: Vec<Arc<ChannelInner>>,
}

pub(crate) static NEXT_WAIT_ID: AtomicU64 = AtomicU64::new(1);

impl WaitInner {
    pub(crate) fn new(channels: Vec<Arc<ChannelInner>>) -> Self {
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
    pub(crate) fn is_completed(&self) -> bool {
        lock(&self.state).phase == TokenPhase::Completed
    }
    pub(crate) fn is_pending(&self) -> bool {
        lock(&self.state).phase == TokenPhase::Pending
    }
    pub(crate) fn is_abandoned(&self) -> bool {
        lock(&self.state).abandoned
    }
    /// Atomically claim the right to complete this token. Pumps claim
    /// a token *before* popping the receiver/sender entry or message
    /// it will complete with, so losing a cross-channel race can never
    /// consume or reorder a message: the loser simply finds the token
    /// already reserved/completed and leaves payloads untouched.
    pub(crate) fn try_reserve(&self) -> bool {
        let mut state = lock(&self.state);
        if state.phase == TokenPhase::Pending {
            state.phase = TokenPhase::Reserved;
            true
        } else {
            false
        }
    }
    /// Roll back a reservation whose match partner was claimed first.
    pub(crate) fn release_reservation(&self) {
        let mut state = lock(&self.state);
        if state.phase == TokenPhase::Reserved {
            state.phase = TokenPhase::Pending;
        }
    }
    pub(crate) fn take_outcome(&self) -> Option<WaitOutcome> {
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
    pub(crate) inner: Arc<WaitInner>,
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
pub(crate) enum StoreResult {
    Stored,
    /// The token was abandoned (last owner dropped) or not actually
    /// Reserved; the intended outcome is handed back so the caller
    /// can roll its delivery back (restore entries/payloads, undo
    /// deferred edges) before completing the token as `Cancelled`.
    Abandoned(WaitOutcome),
}

pub(crate) fn store_reserved_outcome(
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

pub(crate) fn complete_token(token: &Arc<WaitInner>, outcome: WaitOutcome, effects: &mut Effects) -> bool {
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

pub(crate) fn remove_token_entries_locked(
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
pub(crate) fn cleanup_token_channels(token: &Arc<WaitInner>) -> Effects {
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

pub(crate) fn unregister_token(token: &Arc<WaitInner>) -> UnregisterOutcome {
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


pub(crate) enum RawKind {
    Send(TransferSnapshot),
    Receive,
}

pub(crate) struct RawEndpoint {
    /// Lock-order key: address of the channel's inner allocation.
    pub(crate) key: usize,
    pub(crate) inner: Arc<ChannelInner>,
    pub(crate) capacity: usize,
    pub(crate) kind: RawKind,
}

impl RawEndpoint {
    pub(crate) fn from_public(endpoint: WaitEndpoint) -> Self {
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
    pub(crate) fn from_self(channel: &ChannelShared, kind: RawKind) -> Self {
        RawEndpoint {
            key: Arc::as_ptr(&channel.inner) as usize,
            inner: channel.inner.clone(),
            capacity: channel.capacity,
            kind,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ChannelSlot {
    pub(crate) key: usize,
    pub(crate) inner: Arc<ChannelInner>,
}

/// O(1) slot lookup by lock-order key, from the map precomputed
/// once in register_wait_inner after the distinct slots are
/// sorted into fixed lock order. Every endpoint's channel is
/// guaranteed to have a slot in the map.
pub(crate) fn slot_position(slot_index_by_key: &HashMap<usize, usize>, key: usize) -> usize {
    *slot_index_by_key
        .get(&key)
        .expect("slot exists for endpoint channel")
}

pub(crate) fn drain_losing_snapshots(endpoints: &mut [Option<RawEndpoint>], effects: &mut Effects) {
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
pub(crate) enum Verdict {
    Committable,
    TerminalClosedEmpty,
    ClosedSend,
    Live,
}

/// Whether an endpoint can commit right now. A rendezvous counterpart
/// counts only when its token is still pending: a reserved/completed
/// front token is already being serviced via its other endpoint, and
/// FIFO order forbids skipping it.
pub(crate) fn verdict(endpoint: &RawEndpoint, state: &ChannelState) -> Verdict {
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
pub(crate) fn insert_waiting(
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

pub(crate) fn register_wait_inner(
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

