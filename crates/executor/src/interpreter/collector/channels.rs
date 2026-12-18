//! Channel adoption, wrapper tracking, and channel-graph bookkeeping for the
//! isolate-local collector (SPEC 10.7).

use super::Collector;
use levitas_core::value::{ChannelShared, ChannelVal, Value};
use levitas_core::{ChannelGraph, ChannelGraphSweepReport};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// One channel tracked by this isolate (SPEC 10.7): the strong shared
/// core (kept so the channel's queue and its snapshots' internal-edge
/// accounting stay coherent until this isolate releases its external
/// references and the graph sweep clears the queue) plus every local
/// `Rc<ChannelVal>` wrapper this isolate has adopted for that core,
/// keyed by wrapper allocation. Each adopted wrapper carries exactly
/// one external reference (charged by its producer: fresh creation,
/// core delivery conversion, or `adopt_channel_value`); it is
/// released exactly once when the wrapper dies — plain drop (prune)
/// or local-cycle sweep — never per alias or per occurrence.
pub(in crate::interpreter) struct TrackedChannel {
    shared: Arc<ChannelShared>,
    wrappers: HashMap<usize, Weak<ChannelVal>>,
}

impl Collector {
    /// The channel graph this isolate registers adopted channels in
    /// and sweeps at collection safepoints (SPEC 10.7). Isolates of
    /// one program should share one graph: a parent handing channels
    /// to a child isolate (or a channels runtime driving several
    /// interpreters) calls `set_channel_graph` with the same `Arc`
    /// on every isolate before channels are adopted, so cycles
    /// spanning isolates mark and sweep against one registry.
    pub(in crate::interpreter) fn channel_graph(&self) -> Arc<ChannelGraph> {
        self.graph_handle()
    }

    /// The channel graph if this isolate has initialized one (by
    /// adopting a channel, receiving one, sharing one with
    /// `set_channel_graph`, or calling `channel_graph`), without
    /// initializing it. `None` for an isolate that has never touched
    /// a channel: channel-free scripts never initialize the channel
    /// collector (SPEC 10.7 zero-cost gate), and embedders/tests can
    /// observe that here.
    pub(in crate::interpreter) fn channel_graph_if_initialized(&self) -> Option<Arc<ChannelGraph>> {
        self.channel_graph.get().cloned()
    }

    pub(in crate::interpreter) fn graph_handle(&self) -> Arc<ChannelGraph> {
        self.channel_graph
            .get_or_init(|| Arc::new(ChannelGraph::new()))
            .clone()
    }

    /// Share an existing channel graph with this isolate (SPEC 10.7
    /// integration contract). Channels already adopted by this
    /// isolate are registered in the new graph; adopt channels only
    /// after this call where possible. The previous graph keeps only
    /// weak registrations, pruned on its next use.
    pub(in crate::interpreter) fn set_channel_graph(&mut self, graph: Arc<ChannelGraph>) {
        for tracked in self.live_channels.values() {
            graph.register(&tracked.shared);
        }
        match self.channel_graph.get_mut() {
            Some(slot) => *slot = graph,
            None => {
                let _ = self.channel_graph.set(graph);
            }
        }
    }

    /// Record one local channel wrapper in this isolate's tracking
    /// registry and in the channel graph WITHOUT charging an
    /// external reference (SPEC 10.7 integration contract). Use when
    /// the wrapper's external reference was already counted by its
    /// producer — fresh channel creation (the creating handle is
    /// the first external reference), an embedder wrapping a shared
    /// core after `add_external_ref`, or a snapshot delivered
    /// through the core channel operations (delivery converts its
    /// internal edge to exactly this external reference). The
    /// isolate releases that one reference exactly once, when the
    /// wrapper dies (plain-drop prune or local-cycle sweep). A
    /// wrapper first noted here keeps this accounting on later
    /// calls (aliases and copies never double-count). Channel
    /// values crossing native/host boundaries are noted
    /// automatically; a channels runtime must note wrappers it
    /// materializes from delivered snapshots.
    pub(in crate::interpreter) fn note_channel_value(&mut self, value: &Value) {
        self.track_channel_value(value, false);
    }

    /// Adopt one local channel wrapper into this isolate, charging
    /// one external reference (SPEC 10.7 integration contract). Use
    /// when the wrapper was materialized by a transfer that never
    /// registered internal edges — isolate-spawn results/arguments
    /// and module-environment materialization — so no producer
    /// counted it. The isolate releases that reference exactly once
    /// when the wrapper dies. First adoption wins: noting or
    /// adopting the same wrapper afterwards never charges again.
    /// A wrapper (one `Rc<ChannelVal>` allocation and its clones)
    /// belongs to exactly one isolate heap; cross-isolate movement
    /// goes through transfer snapshots, which materialize a fresh
    /// wrapper in the destination.
    pub(in crate::interpreter) fn adopt_channel_value(&mut self, value: &Value) {
        self.track_channel_value(value, true);
    }

    pub(in crate::interpreter) fn track_channel_value(&mut self, value: &Value, charge: bool) {
        let Value::Channel(rc) = value else { return };
        let shared = rc.shared().clone();
        let shared_key = Arc::as_ptr(&shared) as usize;
        let wrap_key = Rc::as_ptr(rc) as usize;
        let mut stale_zero = false;
        if let Some(tracked) = self.live_channels.get_mut(&shared_key) {
            if let Some(weak) = tracked.wrappers.get(&wrap_key) {
                if weak.upgrade().is_some() {
                    return; // already tracked: aliases never re-count
                }
                // Stale entry for a dead wrapper at a reused address:
                // its counted reference is due now.
                tracked.wrappers.remove(&wrap_key);
                stale_zero = shared.release_external_ref().reached_zero;
            }
        }
        let tracked = self.live_channels.entry(shared_key).or_insert_with(|| TrackedChannel {
            shared: shared.clone(),
            wrappers: HashMap::new(),
        });
        tracked.wrappers.insert(wrap_key, Rc::downgrade(rc));
        self.channels_ever_existed = true;
        self.channel_creations_since_sweep += 1;
        if self.channel_creations_since_sweep >= 16 {
            self.scoped_sweep_armed = true;
        }
        self.creations_since_full_sweep += 1;
        self.nursery_channels.insert((shared_key, wrap_key));
        if charge {
            shared.add_external_ref();
        }
        self.graph_handle().register(&shared);
        if stale_zero {
            self.graph_handle().sweep_unreachable();
        }
    }

    /// Release the counted external reference of every tracked
    /// wrapper that has plainly died (no `Value` clone remains
    /// anywhere), untracking it. Returns whether any channel
    /// reached external zero and should be graph-swept. Wrapper
    /// death is the plain (non-cycle) exit path; cycle-held wrappers
    /// stay alive until the scoped sweep clears their holders and
    /// are released there (`on_scoped_channel_leaf_swept`).
    pub(in crate::interpreter) fn prune_dead_channel_wrappers(&mut self) -> bool {
        if self.live_channels.is_empty() {
            return false;
        }
        let mut dead_shared: Vec<Arc<ChannelShared>> = Vec::new();
        let mut empty_keys: Vec<usize> = Vec::new();
        for (key, tracked) in &mut self.live_channels {
            let mut dead = 0usize;
            tracked.wrappers.retain(|_, weak| {
                let alive = weak.upgrade().is_some();
                if !alive { dead += 1; }
                alive
            });
            for _ in 0..dead {
                dead_shared.push(tracked.shared.clone());
            }
            if tracked.wrappers.is_empty() {
                empty_keys.push(*key);
            }
        }
        for key in empty_keys {
            self.live_channels.remove(&key);
        }
        let mut any_zero = false;
        for shared in dead_shared {
            if shared.release_external_ref().reached_zero {
                any_zero = true;
            }
        }
        any_zero
    }

    /// Nursery variant of the plain-death channel prune (#51): only
    /// wrappers created since the last full sweep are inspected, so
    /// retained channels cost O(young), not O(live channels), per
    /// sweep. Older wrappers that die plainly are released by the
    /// next full sweep (or an explicit collection), exactly once.
    pub(in crate::interpreter) fn prune_dead_young_channel_wrappers(&mut self) -> bool {
        if self.nursery_channels.is_empty() {
            return false;
        }
        let young = std::mem::take(&mut self.nursery_channels);
        let mut dead_shared: Vec<Arc<ChannelShared>> = Vec::new();
        let mut empty_keys: Vec<usize> = Vec::new();
        for (shared_key, wrap_key) in young {
            let Some(tracked) = self.live_channels.get_mut(&shared_key) else { continue };
            let alive = matches!(tracked.wrappers.get(&wrap_key), Some(w) if w.upgrade().is_some());
            if alive {
                continue;
            }
            if tracked.wrappers.remove(&wrap_key).is_some() {
                dead_shared.push(tracked.shared.clone());
            }
            if tracked.wrappers.is_empty() {
                empty_keys.push(shared_key);
            }
        }
        for key in empty_keys {
            self.live_channels.remove(&key);
        }
        let mut any_zero = false;
        for shared in dead_shared {
            if shared.release_external_ref().reached_zero {
                any_zero = true;
            }
        }
        any_zero
    }

    /// Release one wrapper's counted external reference because the
    /// scoped sweep proved its last local holders are garbage
    /// (see `on_scoped_channel_leaf_swept`), untracking it so the
    /// plain-drop prune can never release it a second time. Returns
    /// whether the channel reached external zero.
    ///
    /// Only a wrapper this isolate actually tracked is released:
    /// an untracked wrapper (never noted/adopted here, so its
    /// external charge was never counted for this isolate) must
    /// never decrement the shared counter — doing so could steal
    /// the creating/other isolate wrapper's reference and sweep a
    /// channel that is still held. Legitimate wrappers reach here
    /// only through tracked entries (boundary note/adopt scans,
    /// including bare-cell interiors).
    pub(in crate::interpreter) fn release_swept_channel_wrapper(&mut self, shared_key: usize, wrap_key: usize, shared: &Arc<ChannelShared>) -> bool {
        let mut removed = false;
        let mut remove_entry = false;
        if let Some(tracked) = self.live_channels.get_mut(&shared_key) {
            removed = tracked.wrappers.remove(&wrap_key).is_some();
            remove_entry = removed && tracked.wrappers.is_empty();
        }
        if remove_entry {
            self.live_channels.remove(&shared_key);
        }
        removed && shared.release_external_ref().reached_zero
    }

    /// Number of distinct channels with at least one live wrapper in
    /// this isolate. Like `live_task_count`, this prunes dead
    /// wrappers first (releasing their external references and
    /// running a guarded graph sweep if one reached zero).
    pub(in crate::interpreter) fn live_channel_count(&mut self) -> usize {
        if self.prune_dead_channel_wrappers() {
            self.graph_handle().sweep_unreachable();
        }
        self.live_channels.len()
    }

    /// Channel-graph safepoint (SPEC 10.7): prune plainly-dead local
    /// wrappers (releasing their external references), then run the
    /// guarded thread-safe graph sweep — mark from channels with a
    /// positive external count through queued/waiting snapshot
    /// edges, sweep the unmarked (dropping their snapshots and
    /// cascading internal releases), repeat to a fixed point. Only
    /// thread-safe channel state is observed; isolate-local values
    /// are never traced here. Safe to call at any safepoint; a
    /// channel-free isolate pays only the empty-registry check in
    /// the prune plus one empty live-list scan in the sweep.
    ///
    /// # Drop precondition
    /// Call this (or a due scoped collect) before dropping the
    /// interpreter while it shares a channel graph with other
    /// isolates, so releases and the sweep happen at a controlled
    /// safepoint. The `Drop` impl is the backstop — it releases
    /// every still-tracked wrapper exactly once and sweeps — but
    /// explicit collection is preferred: it returns the sweep
    /// report and keeps waker wakeups out of teardown. Values
    /// retained by the embedder after drop do not keep channels
    /// alive; charge a fresh external (`add_external_ref` +
    /// `note_channel_value` in a live isolate) to retain one.
    pub(in crate::interpreter) fn collect_channel_graph(&mut self) -> ChannelGraphSweepReport {
        self.prune_dead_channel_wrappers();
        // No graph was ever initialized and no channel is tracked
        // (tracking initializes the graph), so a channel-free isolate
        // sweeps nothing without paying to initialize the collector.
        match self.channel_graph.get() {
            Some(graph) => graph.clone().sweep_unreachable(),
            None => ChannelGraphSweepReport::default(),
        }
    }

    /// Isolate teardown for channel-graph accounting (SPEC 10.7):
    /// release each still-tracked wrapper's one counted external
    /// reference (untracking the whole registry first, so no
    /// double-release is possible), then sweep the shared graph if
    /// any channel reached zero. This is the backstop for embedders
    /// that drop an interpreter without an explicit
    /// `collect_channel_graph()`; explicit collection before drop
    /// remains the preferred path (it reports what was swept and
    /// keeps wakeups out of teardown). Soundness: releases lock one
    /// channel state at a time and the sweep follows the core fixed
    /// lock order, with only the initialized graph touched (a
    /// channel-free interpreter never initializes one here). The
    /// sweep is wrapped in `catch_unwind` so waker/user code woken
    /// by it can never abort an in-progress unwind; counters are
    /// already settled before the sweep runs.
    pub(in crate::interpreter) fn teardown(&mut self) {
        if self.live_channels.is_empty() {
            return;
        }
        let tracked = std::mem::take(&mut self.live_channels);
        let mut any_zero = false;
        for (_, entry) in tracked {
            for _ in 0..entry.wrappers.len() {
                if entry.shared.release_external_ref().reached_zero {
                    any_zero = true;
                }
            }
        }
        if any_zero {
            if let Some(graph) = self.channel_graph.get() {
                let graph = graph.clone();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    graph.sweep_unreachable();
                }));
            }
        }
    }

    /// Number of live wrappers this isolate tracks for a shared channel key.
    pub(in crate::interpreter) fn tracked_wrapper_count(&self, shared_key: &usize) -> u64 {
        self.live_channels
            .get(shared_key)
            .map(|tracked| tracked.wrappers.len() as u64)
            .unwrap_or(0)
    }
}
