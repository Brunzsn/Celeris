//! Isolate-local collector subsystem (SPEC 10.5/10.7).
//!
//! Owns the cell/channel registries, nursery/promotion state, sweep pacing,
//! cycle-collector telemetry, and the shared channel graph. Sweep traversal
//! receives task state through an explicit `SweepWorld` borrow; it does not
//! reach into `Interpreter` fields.

mod channels;
mod sweep;

pub(crate) use sweep::SweepWorld;
#[cfg(test)]
pub(super) use sweep::clear_task_runtime as sweep_clear_task_runtime;
use channels::TrackedChannel;

use levitas_core::value::{CellVal, Value};
use levitas_core::ChannelGraph;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};

pub(crate) struct Collector {
    // Live-cell registry for the scoped Cell-rooted cycle collector
    // (SPEC 10.5): Weak handles only, keyed by cell allocation address.
    // Empty (and never allocated beyond the map itself) for cell-free
    // scripts, which therefore pay zero collector cost.
    pub(in crate::interpreter) live_cells: HashMap<usize, Weak<CellVal>>,
    // Creations (new handles) since the last sweep; mere uses/dispatches
    // of already-known cells never increment this (SPEC 10.5 trigger).
    pub(in crate::interpreter) cell_creations_since_sweep: usize,
    // Set once any cell has ever been registered; gates deep scans of
    // native/host results so cell-free scripts allocate/scan nothing.
    pub(in crate::interpreter) cells_ever_existed: bool,
    // Last thread-local cell creation epoch observed by a deep boundary
    // scan; catches the first cell arriving nested inside a native/host
    // container without making cell-free calls scan repeatedly.
    pub(in crate::interpreter) cell_creation_epoch_seen: u64,
    pub(in crate::interpreter) cell_sweep_count: u64,
    // Task creations since the last scoped sweep (same bounded trigger
    // policy as cells, SPEC 10.5/10.7): mere handle uses never count.
    pub(in crate::interpreter) task_creations_since_sweep: usize,
    // Non-internal task registrations ever performed by this isolate
    // (#85): bumped only at the single registration chokepoint
    // (`vm_register_task`) for `!internal` tasks, so internal
    // root/wrapper tasks (the ModuleInit root, await wrappers, child
    // roots, external-sync entry scopes) never count. The deep-scan
    // gate consults this counter in place of `tasks.is_empty()`,
    // which the ever-present internal ModuleInit root made
    // permanently false during scripts.
    pub(in crate::interpreter) user_task_registrations: u64,
    // Channel handles adopted by this isolate (SPEC 10.7), keyed by
    // shared-core allocation. Empty — and never scanned beyond the
    // empty check — for channel-free scripts, which therefore pay
    // zero channel-collector cost.
    pub(in crate::interpreter) live_channels: HashMap<usize, TrackedChannel>,
    pub(in crate::interpreter) channels_ever_existed: bool,
    pub(in crate::interpreter) channel_creation_epoch_seen: u64,
    pub(in crate::interpreter) channel_creations_since_sweep: usize,
    // Single-bool collector gate (#152): set at the three creation
    // chokepoints (cell/task/channel registration) the moment any one
    // per-kind counter reaches the legacy threshold of 16, and cleared
    // when the sweep resets those counters. The per-kind counters are
    // retained so the trigger semantics are bit-for-bit the old
    // `any counter >= 16` (a mixed 15+15+15 heap does not arm); the hot
    // safepoint path now costs one bool load instead of three counter
    // loads/compares on every statement/loop boundary.
    pub(in crate::interpreter) scoped_sweep_armed: bool,
    // Generational nursery (#51): handles created since the last
    // FULL sweep. Nursery sweeps seed discovery only from these
    // handles, so retained handles appended to a list cost O(young)
    // per sweep instead of O(live heap) every 16 creations. Empty
    // (never allocated beyond the sets) for handle-free scripts.
    pub(in crate::interpreter) nursery_cells: HashSet<usize>,
    pub(in crate::interpreter) nursery_tasks: HashSet<usize>,
    pub(in crate::interpreter) nursery_channels: HashSet<(usize, usize)>,
    pub(in crate::interpreter) creations_since_full_sweep: usize,
    pub(in crate::interpreter) next_full_sweep_threshold: usize,
    // Nodes proven live by a recent sweep. Nursery discovery stops
    // at these (conservative old-generation boundary): edges out of
    // them count as external references, never as garbage. Cleared
    // and rebuilt by every full sweep; a stale entry (address
    // reuse) can only delay collection to the next full sweep.
    pub(in crate::interpreter) promoted_nodes: HashSet<usize>,
    pub(in crate::interpreter) nursery_sweep_count: u64,
    pub(in crate::interpreter) collector_nodes_visited: u64,
    // Deep boundary-scan node visits (#61 scaling diagnostic): one
    // per value popped by `register_values_deep_inner`'s scan loop.
    // Roots-batch adoption shares one seen set, so aliased roots
    // cost O(1) root pops instead of rescanning the shared graph.
    pub(in crate::interpreter) deep_registration_nodes_visited: u64,
    // Per-owner incomplete-child key sets (#51 F1): owner -> keys
    // whose owned-child entry is still incomplete. Maintained at
    // attach, completion, mark-observed, and bookkeeping pruning
    // (#38: pruning removes dropped incomplete keys from the set
    // instead of rebuilding it by rescanning) so the nursery
    // evictable check is an O(1) lookup, never a scan of the owner
    // children list (which grows with retained children).
    pub(in crate::interpreter) incomplete_owned_children: HashMap<usize, HashSet<usize>>,
    pub(in crate::interpreter) nursery_evictable_evaluations: u64,
    pub(in crate::interpreter) nursery_evictable_owner_steps: u64,
    // The thread-safe channel graph this isolate registers its
    // channels in and sweeps at safepoints. One graph should be
    // shared by every isolate of a program (see `set_channel_graph`);
    // the default per-interpreter graph keeps single-isolate scripts
    // correct without any setup. Lazily initialized on first channel
    // adoption or explicit access, so channel-free scripts never
    // initialize the channel collector (SPEC 10.7 zero-cost gate).
    pub(in crate::interpreter) channel_graph: OnceLock<Arc<ChannelGraph>>,
}

impl Collector {
    pub(crate) fn new() -> Self {
        Collector {
            live_cells: HashMap::new(),
            cell_creations_since_sweep: 0,
            cells_ever_existed: false,
            cell_creation_epoch_seen: 0,
            cell_sweep_count: 0,
            task_creations_since_sweep: 0,
            user_task_registrations: 0,
            live_channels: HashMap::new(),
            channels_ever_existed: false,
            channel_creation_epoch_seen: 0,
            channel_creations_since_sweep: 0,
            scoped_sweep_armed: false,
            nursery_cells: HashSet::new(),
            nursery_tasks: HashSet::new(),
            nursery_channels: HashSet::new(),
            creations_since_full_sweep: 0,
            next_full_sweep_threshold: 16,
            promoted_nodes: HashSet::new(),
            nursery_sweep_count: 0,
            collector_nodes_visited: 0,
            deep_registration_nodes_visited: 0,
            incomplete_owned_children: HashMap::new(),
            nursery_evictable_evaluations: 0,
            nursery_evictable_owner_steps: 0,
            channel_graph: OnceLock::new(),
        }
    }

    /// Record a non-internal (script-visible) task registration at the
    /// single task chokepoint (#85).
    pub(in crate::interpreter) fn note_task_registered(&mut self, key: usize) {
        self.task_creations_since_sweep += 1;
        if self.task_creations_since_sweep >= 16 {
            self.scoped_sweep_armed = true;
        }
        self.creations_since_full_sweep += 1;
        self.nursery_tasks.insert(key);
        // #85: the sole user-task registration chokepoint (every
        // spawn/adopt/root path funnels through here via
        // `vm_make_task`/`vm_ensure_task`); internal tasks never
        // bump this, keeping the deep-scan gate closed for
        // handle-free scripts.
        self.user_task_registrations += 1;
    }

    /// Maintain the per-owner incomplete-child set (#51 F1) when an owned
    /// child is attached.
    pub(in crate::interpreter) fn mark_incomplete_child(&mut self, owner: usize, child: usize) {
        self.incomplete_owned_children
            .entry(owner)
            .or_default()
            .insert(child);
    }

    /// Remove one incomplete child from its owner's set (O(1)).
    pub(in crate::interpreter) fn remove_incomplete_child(&mut self, owner: usize, child: usize) {
        if let Some(set) = self.incomplete_owned_children.get_mut(&owner) {
            set.remove(&child);
        }
    }

    /// Drop all incomplete-child bookkeeping owned by a completed task.
    pub(in crate::interpreter) fn remove_owner_children(&mut self, owner: usize) {
        self.incomplete_owned_children.remove(&owner);
    }

    /// Hot-path collector gate: true once any per-kind creation counter
    /// reached the sweep threshold and no sweep has reset it yet.
    #[inline]
    pub(in crate::interpreter) fn scoped_sweep_armed(&self) -> bool {
        self.scoped_sweep_armed
    }

    /// Forced deep noting for values materialized from a snapshot whose
    /// channel handles were already external-charged by conversion; wrappers
    /// are tracked without charging, and the scan is forced so bare-cell or
    /// container roots on this thread cannot be epoch-gated away.
    pub(in crate::interpreter) fn register_values_deep_inner(
        &mut self,
        value: &Value,
        charge_channels: bool,
        force: bool,
        seen: &mut HashSet<usize>,
        stack: &mut Vec<Value>,
        found_tasks: &mut Vec<Value>,
    ) {
        match value {
            Value::Cell(_) => {
                self.register_cell_value(value);
                // Bare-cell roots fall through to the scan loop when
                // an interior channel/task could be hidden inside:
                // forced adoption (transfer destinations) always
                // scans, and ordinary native/host returns scan when
                // channels exist here or a channel was constructed/
                // materialized on this thread since the last scan
                // (epoch gate mirrors the container gate below; the
                // seen-set in the loop handles self-cycles). Without
                // this, `cell(ch)` roots would never be tracked or
                // adopt-charged and their external reference would
                // leak or be stolen by the source isolate's release.
                let scan_interior = force
                    || self.channels_ever_existed
                    || levitas_core::value::channel_creation_epoch() != self.channel_creation_epoch_seen;
                if !scan_interior {
                    return;
                }
            }
            Value::Task(_) => {
                found_tasks.push(value.clone());
                return;
            }
            Value::Channel(_) => {
                self.track_channel_value(value, charge_channels);
                return;
            }
            Value::List(_) | Value::Map(_) | Value::Record(_) | Value::EnumValue(_) | Value::VmFunction(_) => {
                // If no cell/channel has ever been registered, none has
                // been constructed anywhere on this thread, and no user
                // (non-internal) task has ever been registered here, a
                // container cannot contain a handle needing registration:
                // keep cell/channel/user-task-free native/host calls
                // allocation-free. Internal root/wrapper tasks (the
                // ModuleInit root present for every script, await
                // wrappers, child roots) deliberately do not open this
                // gate (#85); they are tracked by `user_task_registrations`,
                // bumped only for `!internal` registrations at
                // `vm_register_task`. (Bare task handles nested in a
                // container are registered on await/spawn if this gate
                // skips; once any cell/channel/user task exists here, or
                // a cell/channel was constructed on this thread since
                // the last scan, the scan tracks nested handles too.)
                if !force {
                    let epoch = levitas_core::value::cell_creation_epoch();
                    let channel_epoch = levitas_core::value::channel_creation_epoch();
                    if !self.cells_ever_existed && !self.channels_ever_existed && epoch == self.cell_creation_epoch_seen && channel_epoch == self.channel_creation_epoch_seen && self.user_task_registrations == 0 {
                        return;
                    }
                }
            }
            _ => return,
        }
        let epoch = levitas_core::value::cell_creation_epoch();
        let channel_epoch = levitas_core::value::channel_creation_epoch();
        stack.push(value.clone());
        while let Some(current) = stack.pop() {
            self.deep_registration_nodes_visited += 1;
            match &current {
                Value::Cell(cell) => {
                    self.register_cell_value(&current);
                    if seen.insert(Rc::as_ptr(cell) as usize) {
                        stack.push(cell.get());
                    }
                }
                Value::List(items) => {
                    if seen.insert(Rc::as_ptr(items) as usize) {
                        stack.extend(items.iter().cloned());
                    }
                }
                Value::Map(pairs) => {
                    if seen.insert(Rc::as_ptr(pairs) as usize) {
                        for (k, v) in pairs.iter() {
                            stack.push(k.clone());
                            stack.push(v.clone());
                        }
                    }
                }
                Value::Record(rec) => {
                    if seen.insert(Rc::as_ptr(rec) as usize) {
                        stack.extend(rec.fields.iter().cloned());
                    }
                }
                Value::EnumValue(ev) => {
                    if seen.insert(Rc::as_ptr(ev) as usize) {
                        stack.extend(ev.iter_fields().map(|(_, v)| v.clone()));
                    }
                }
                Value::VmFunction(func) => {
                    if seen.insert(Rc::as_ptr(func) as usize) {
                        stack.extend(func.captures.iter().flatten().cloned());
                    }
                }
                Value::Task(_) => {
                    // Register the runtime shell; the scoped collector
                    // traverses the runtime frames/outcome itself.
                    found_tasks.push(current.clone());
                }
                Value::Channel(_) => {
                    // Opaque leaf (SPEC 10.7): never traced through,
                    // but the wrapper is noted/adopted so its death
                    // releases exactly one external reference.
                    self.track_channel_value(&current, charge_channels);
                }
                _ => {}
            }
        }
        self.cell_creation_epoch_seen = epoch;
        self.channel_creation_epoch_seen = channel_epoch;
    }

    /// Track a cell handle in the live-cell registry (Weak only).
    /// Called when std.cell creates a cell, when a native/host call
    /// returns one, and when the interpreter dispatches a method on one
    /// (covering handles constructed by embedder Rust code).
    pub(in crate::interpreter) fn register_cell_value(&mut self, value: &Value) {
        if let Value::Cell(cell) = value {
            let ptr = Rc::as_ptr(cell) as usize;
            // Already-known live handles are free: no re-insert and no
            // trigger-counter increment on mere uses (method dispatch
            // calls this on every cell method call).
            if let Some(weak) = self.live_cells.get(&ptr) {
                if weak.upgrade().is_some() {
                    return;
                }
            }
            self.live_cells.insert(ptr, Rc::downgrade(cell));
            self.cells_ever_existed = true;
            self.cell_creations_since_sweep += 1;
            if self.cell_creations_since_sweep >= 16 {
                self.scoped_sweep_armed = true;
            }
            self.creations_since_full_sweep += 1;
            self.nursery_cells.insert(ptr);
        }
    }

    /// Number of still-live registered cells (prunes dead Weak entries).
    pub(in crate::interpreter) fn live_cell_count(&mut self) -> usize {
        self.live_cells.retain(|_, weak| weak.upgrade().is_some());
        self.live_cells.len()
    }

    /// How many Cell-rooted collection sweeps have actually run.
    /// Cell-free scripts never run a sweep, so this stays 0 for them.
    pub(in crate::interpreter) fn cell_sweep_count(&self) -> u64 {
        self.cell_sweep_count
    }

    /// How many nursery (young-generation) sweeps have run (#51).
    /// Nursery sweeps only seed discovery from handles created
    /// since the last full sweep; full sweeps are counted by
    /// cell_sweep_count / scoped_sweep_count.
    pub(in crate::interpreter) fn nursery_sweep_count(&self) -> u64 {
        self.nursery_sweep_count
    }

    /// Deterministic total of graph nodes ever inserted into the
    /// scoped collector's working map, across nursery and full
    /// sweeps (#51 scaling diagnostic; the old every-16-creations
    /// full sweep made this quadratic for retained handles).
    pub(in crate::interpreter) fn scoped_collector_nodes_visited(&self) -> u64 {
        self.collector_nodes_visited
    }

    /// Deterministic total of values popped by deep boundary scans
    /// (register_values_deep_inner, #61 scaling diagnostic). Batch
    /// adoption via adopt_values_deep_roots shares one seen set
    /// across all roots of a materialization, so R aliased roots over
    /// an N-node shared graph visit O(N + R) nodes, not O(R x N).
    pub(in crate::interpreter) fn deep_registration_nodes_visited(&self) -> u64 {
        self.deep_registration_nodes_visited
    }

    /// How many garbage-task evictable checks nursery sweeps ran (#51 F1).
    pub(in crate::interpreter) fn nursery_evictable_evaluations(&self) -> u64 {
        self.nursery_evictable_evaluations
    }

    /// Deterministic work units spent inside nursery_task_evictable
    /// owner/waiter checks (#51 F1): waiter entries examined plus one
    /// per O(1) incomplete-set lookup. Must stay O(1) per evaluation;
    /// the pre-fix owner-children list scan made it O(owner children).
    pub(in crate::interpreter) fn nursery_evictable_owner_steps(&self) -> u64 {
        self.nursery_evictable_owner_steps
    }

    /// Alias naming the unified scoped sweep counter (cells + tasks).
    /// Counts full sweeps only; nursery sweeps are counted
    /// separately by nursery_sweep_count (#51).
    pub(in crate::interpreter) fn scoped_sweep_count(&self) -> u64 {
        self.cell_sweep_count
    }
}
