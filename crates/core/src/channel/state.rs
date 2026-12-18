//! Channel inner state machine: queues, effects, pumping, closing, and
//! clearing under the per-channel lock.

use super::*;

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
    pub(crate) closed: bool,
    pub(crate) swept: bool,
    pub(crate) queue: VecDeque<TransferSnapshot>,
    pub(crate) senders: VecDeque<SenderEntry>,
    pub(crate) receivers: VecDeque<ReceiverEntry>,
}

pub(crate) struct SenderEntry {
    pub(crate) token: Arc<WaitInner>,
    pub(crate) endpoint_index: usize,
    pub(crate) snapshot: TransferSnapshot,
}

pub(crate) struct ReceiverEntry {
    pub(crate) token: Arc<WaitInner>,
    pub(crate) endpoint_index: usize,
}

/// Side effects accumulated while channel locks are held; executed
/// after every lock is released (snapshot drops outside locks, stale
/// cross-channel cleanup one lock at a time, waker wakeups last).
#[derive(Default)]
pub(crate) struct Effects {
    pub(crate) wakes: Vec<Waker>,
    pub(crate) completed_tokens: Vec<Arc<WaitInner>>,
    pub(crate) dropped_snapshots: Vec<TransferSnapshot>,
    /// Internal-edge adjustments deferred until after the current
    /// channel locks are released. Applying each under its *target*
    /// channel lock (one lock at a time, fixed order) synchronizes
    /// counter changes with the guarded sweep's revalidation under
    /// that same lock; no channel lock is ever taken nested here.
    pub(crate) deferred_edges: Vec<DeferredEdge>,
}

pub(crate) enum DeferredEdge {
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
pub(crate) fn raise_registration_claims(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
    }
}

pub(crate) fn release_registration_claims(snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_dec(&target.inner.in_flight_edges);
    }
}

pub(crate) fn defer_register_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    // Transfer the entry claim (see raise_registration_claims): the
    // Register arm decrements it under the target lock when applied
    // (or rollback_deferred settles it). No counter change here.
    for target in snapshot.channel_handles() {
        effects.deferred_edges.push(DeferredEdge::Register(target));
    }
}

pub(crate) fn defer_release_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
        effects.deferred_edges.push(DeferredEdge::Release(target));
    }
}

/// Undo deferred edges recorded since `mark` (abandoned-delivery
/// rollback): truncate the queue and settle the in-flight counts
/// raised at record time. Counters themselves were never touched.
pub(crate) fn rollback_deferred(effects: &mut Effects, mark: usize) {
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
pub(crate) fn defer_materialize_edges(effects: &mut Effects, snapshot: &TransferSnapshot) {
    for target in snapshot.channel_handles() {
        atomic_inc(&target.inner.in_flight_edges);
        effects
            .deferred_edges
            .push(DeferredEdge::Materialize(target));
    }
}

pub(crate) fn apply_deferred_edges(edges: Vec<DeferredEdge>) {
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

pub(crate) fn finish_effects(mut effects: Effects) {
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


pub(crate) fn prune_stale_fronts(inner: &ChannelInner, state: &mut ChannelState, effects: &mut Effects) {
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
pub(crate) fn pump_locked(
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

pub(crate) fn close_locked(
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

pub(crate) fn clear_locked(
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

