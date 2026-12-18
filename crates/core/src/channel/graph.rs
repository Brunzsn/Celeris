//! Channel graph bookkeeping, snapshots, sweeps, and internal-edge
//! registration helpers.

use super::*;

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
    pub(crate) channels: Mutex<HashMap<usize, Weak<ChannelShared>>>,
}

impl ChannelGraph {
    pub fn new() -> Self {
        ChannelGraph::default()
    }

    pub(crate) fn key(shared: &Arc<ChannelShared>) -> usize {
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
    pub(crate) fn mark_reachable_from(live: &[Arc<ChannelShared>]) -> HashSet<usize> {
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
    pub(crate) fn candidate_still_unreachable(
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

