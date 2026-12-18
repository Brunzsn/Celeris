//! Isolate-local scoped cycle collection: trial-deletion traversal over
//! Cell/List/Map/Record/Enum/Function/Task nodes, nursery/full sweep pacing,
//! task bookkeeping pruning, and CycleNode edge traversal (SPEC 10.5/10.7).

use super::Collector;
use crate::interpreter::vm;
use levitas_core::host::HostAsyncDriver;
use levitas_core::value::{
    CellVal, ChannelShared, ChannelVal, EnumVal, MapVal, RecordVal, TaskVal, Value, VmFunctionVal,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

/// Non-collector state needed by a sweep. The task registry remains owned by
/// the interpreter/VM until the scheduler extraction; the collector receives
/// an explicit borrow instead of reaching back into `Interpreter`.
pub(crate) struct SweepWorld<'a> {
    pub tasks: &'a mut HashMap<usize, Rc<RefCell<vm::TaskRuntime>>>,
    pub ready_queue: &'a mut VecDeque<usize>,
    pub current_task: Option<usize>,
    pub host_async_driver: &'a Option<Arc<dyn HostAsyncDriver>>,
}

pub(super) fn has_user_tasks(tasks: &HashMap<usize, Rc<RefCell<vm::TaskRuntime>>>) -> bool {
    tasks.values().any(|r| !r.try_borrow().map(|t| t.internal).unwrap_or(false))
}

impl Collector {
    /// Evict completed task runtimes no handle value references any
    /// more (SPEC 6.7: completed results live only as long as a handle
    /// is reachable). Queued/current tasks are never evicted here.
    pub(in crate::interpreter) fn prune_unreferenced_completed_tasks(&mut self, world: &mut SweepWorld<'_>) {
        let mut evict: Vec<usize> = Vec::new();
        for (key, runtime) in world.tasks.iter() {
            if world.current_task == Some(*key) {
                continue;
            }
            let Ok(t) = runtime.try_borrow() else { continue };
            // Ready-queue membership is the runtime's own flag (#157):
            // a queued task is never evicted, exactly as the former
            // parallel queued set guaranteed. (A borrow failure above
            // likewise skips, as before.)
            if t.queued || !matches!(t.state, vm::TaskState::Completed) {
                continue;
            }
            let handle_refs = match &t.handle {
                Value::Task(rc) => Rc::strong_count(rc),
                _ => 1,
            };
            // 1 == only the runtime's own handle field remains.
            if handle_refs <= 1 {
                evict.push(*key);
            }
        }
        if evict.is_empty() {
            return;
        }
        let driver = world.host_async_driver.clone();
        for key in &evict {
            if let Some(runtime) = world.tasks.remove(key) {
                clear_task_runtime(&runtime, &driver);
            }
        }
        self.prune_task_bookkeeping(&evict, world);
    }

    /// Drop owner/waiter bookkeeping that references evicted tasks and
    /// completed-child entries that have been observed (or succeeded):
    /// an unobserved child error stays recorded until the owner closes
    /// (SPEC 6.7 owner bookkeeping pruning). Crucially, an entry with
    /// an unobserved error is retained even after its child runtime
    /// has been evicted: the entry carries the plain kind/message
    /// RuntimeError, so the owner still fails with the earliest such
    /// error at scope close when no child handle remains anywhere.
    /// Runs only at full sweeps (#51): nursery sweeps never evict a
    /// task with a registered incomplete owner or waiter, and any
    /// stale key entries left by nursery evictions are removed
    /// here at the next (geometrically spaced) full sweep.
    pub(in crate::interpreter) fn prune_task_bookkeeping(&mut self, _evicted: &[usize], world: &mut SweepWorld<'_>) {
        let tasks_keys: HashSet<usize> = world.tasks.keys().copied().collect();
        for (key, runtime) in world.tasks.iter() {
            if let Ok(mut t) = runtime.try_borrow_mut() {
                // Indexed prune (#38): walks only the owner's present
                // entries (incomplete children plus retained
                // unobserved errors — successful/cancelled entries
                // were released at completion), drops stale ones in
                // O(1) each, and reports dropped incomplete keys.
                // This runs only at full sweeps, whose collector
                // traversal is already O(registered nodes + edges)
                // and which #51 spaces geometrically, so visiting
                // present bookkeeping here adds no asymptotic work
                // beyond the sweep itself.
                let dropped_incomplete = t.children.prune_bookkeeping(&tasks_keys);
                t.waiters.retain_alive(&tasks_keys);
                // Keep this owner's incomplete-child set (#51 F1) in
                // step incrementally: kept incomplete entries are
                // already in the set (maintained at attach /
                // completion / mark-observed), so only dropped
                // incomplete keys leave it — no rebuild rescan and
                // no fresh HashSet allocation per owner per sweep.
                if let Some(set) = self.incomplete_owned_children.get_mut(key) {
                    for dropped in &dropped_incomplete {
                        set.remove(dropped);
                    }
                    if set.is_empty() {
                        self.incomplete_owned_children.remove(key);
                    }
                }
            }
        }
        self.incomplete_owned_children.retain(|owner, _| tasks_keys.contains(owner));
        let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
        for key in world.ready_queue.drain(..) {
            if world.tasks.contains_key(&key) {
                queue.push_back(key);
            }
        }
        *world.ready_queue = queue;
        // No parallel queued set to retain (#157): surviving queue
        // entries belong to runtimes still in `tasks`, whose `queued`
        // flag is already true; dropped entries' runtimes are gone
        // with them, so flag and queue stay in step by construction.
    }

    /// Reset the full-sweep pacer after a full sweep (#51): the next
    /// full sweep is due after at least as many new creations as
    /// there are registered handles (minimum 16), so full-heap work
    /// is geometrically spaced and amortizes to O(1) per creation.
    /// Nursery membership resets here; discovery in the next nursery
    /// sweeps starts from handles created after this point.
    pub(in crate::interpreter) fn finish_full_sweep_pacing(&mut self, task_count: usize) {
        self.creations_since_full_sweep = 0;
        let registered = self
            .live_cells
            .len()
            .saturating_add(task_count)
            .saturating_add(self.live_channels.len());
        self.next_full_sweep_threshold = registered.max(16);
        self.nursery_cells.clear();
        self.nursery_tasks.clear();
        self.nursery_channels.clear();
    }

    /// Whether a garbage task found by a nursery sweep may be
    /// evicted without stranding a key-edge dependent the nursery
    /// did not discover (#51): not current/queued/running, no
    /// registered waiter still awaits it, and its registered owner
    /// (if any) no longer tracks it as an incomplete child (a
    /// completed entry keeps only its standalone error value, which
    /// the owner retains independently of this runtime).
    ///
    /// Cost is O(1) in the owner children count (#51 F1): completed
    /// tasks skip the owner check entirely (vm_complete_task made
    /// the owner entry completed-or-removed before any safepoint),
    /// and incomplete tasks consult the maintained per-owner
    /// incomplete-child set instead of scanning the children list.
    pub(in crate::interpreter) fn nursery_task_evictable(&mut self, key: usize, runtime: &Rc<RefCell<vm::TaskRuntime>>, world: &mut SweepWorld<'_>) -> bool {
        self.nursery_evictable_evaluations += 1;
        if world.current_task == Some(key) {
            return false;
        }
        let Ok(t) = runtime.try_borrow() else { return false };
        // Queued (ready-queue member, #157 flag) or running tasks are
        // never nursery-evictable; a borrow failure above also
        // refuses, exactly as the former queued-set check did.
        if t.queued || matches!(t.state, vm::TaskState::Running) {
            return false;
        }
        let mut steps = 0;
        let mut live_waiter = false;
        t.waiters.any(&mut |waiter| {
            steps += 1;
            if world.tasks.contains_key(&waiter) {
                live_waiter = true;
                true
            } else {
                false
            }
        });
        self.nursery_evictable_owner_steps += steps;
        if live_waiter {
            return false;
        }
        if matches!(t.state, vm::TaskState::Completed) {
            return true;
        }
        if let Some(owner) = t.owner {
            self.nursery_evictable_owner_steps += 1;
            if self
                .incomplete_owned_children
                .get(&owner)
                .map(|set| set.contains(&key))
                .unwrap_or(false)
            {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(in crate::interpreter) fn maybe_collect_scoped_cycles(&mut self, world: &mut SweepWorld<'_>) {
        // Fast path (#152): one bool. `scoped_sweep_armed` is set only
        // when a single per-kind creation counter reaches 16 (see the
        // three registration chokepoints) and cleared with the counters
        // at sweep entry, so this is exactly the former
        // `cell < 16 && task < 16 && channel < 16` early return.
        if !self.scoped_sweep_armed {
            return;
        }
        // Two-tier pacing (#51): small heaps keep the exact legacy
        // full-sweep timing (a full sweep costs O(registered), a
        // bounded constant there). Large heaps run nursery sweeps
        // seeded only from handles created since the last full
        // sweep, with full sweeps geometrically respaced by
        // finish_full_sweep_pacing, so retained handles appended
        // to a list no longer cost a full-heap sweep every 16
        // creations. Forced collection always runs the full sweep.
        let registered = self.live_cells.len() + world.tasks.len() + self.live_channels.len();
        if registered <= 128 || self.creations_since_full_sweep >= self.next_full_sweep_threshold {
            self.collect_scoped_cycles(world);
        } else {
            let (cells, tasks) = self.collect_scoped_cycles_inner_impl(false, world);
            let _ = (cells, tasks);
        }
    }

    /// Collection safepoint (SPEC 10.7): statement boundaries (the VM's
    /// clear-temps step), await suspension/resumption, task completion,
    /// and host-operation returns call this. It is a no-op unless at
    /// least 16 new cell/task/channel creations accumulated since
    /// the last sweep, and always a no-op for scripts with no
    /// shared handles. A due sweep also prunes plainly-dead channel
    /// wrappers and runs the guarded channel-graph sweep when a
    /// release reaches external zero (SPEC 10.7 safepoints).
    #[inline]
    pub(in crate::interpreter) fn scoped_cycle_safepoint(&mut self, world: &mut SweepWorld<'_>) {
        self.maybe_collect_scoped_cycles(world);
    }

    /// Safepoint hook for the future async host bridge: call after a
    /// host/native operation returns so abandoned cycles are reclaimed
    /// promptly without waiting for the next statement boundary.
    pub(in crate::interpreter) fn host_return_safepoint(&mut self, world: &mut SweepWorld<'_>) {
        self.maybe_collect_scoped_cycles(world);
    }

    /// Run the scoped cycle collector now (SPEC 10.5/10.7) and return
    /// how many unreachable shared handles (cells + tasks) were
    /// reclaimed. Kept under its historical name; the sweep is unified.
    pub(in crate::interpreter) fn collect_cell_cycles(&mut self, world: &mut SweepWorld<'_>) -> usize {
        self.collect_scoped_cycles_inner_impl(true, world).0
    }

    /// Unified scoped sweep: returns cells + user tasks reclaimed.
    /// Internal root/wrapper tasks are evicted silently and never
    /// counted, so historical cell-only counts are preserved.
    pub(in crate::interpreter) fn collect_scoped_cycles(&mut self, world: &mut SweepWorld<'_>) -> usize {
        let (cells, tasks) = self.collect_scoped_cycles_inner_impl(true, world);
        cells + tasks
    }

    /// Run the isolate-local scoped cycle collector now (SPEC
    /// 10.5/10.7) and return how many unreachable shared handles
    /// (cells + tasks) were reclaimed.
    ///
    /// Trigger timing: automatically at safepoints (statement
    /// boundaries, await suspension/resumption, task completion, host
    /// returns) once at least 16 new cell/task/channel creations accumulated
    /// since the last sweep (uses of already-known handles never
    /// count), forcibly at the end of run/entry and by-name module
    /// initialization and on REPL error, and on
    /// demand via this method. Sweeps never run when no cell/task
    /// exists, so shared-handle-free scripts pay zero collector cost
    /// (no sweep, no registry work, no GC headers on ordinary values).
    ///
    /// Pacing (#51): this method always runs the full sweep below.
    /// Automatic safepoints run full sweeps for small heaps and, for
    /// large heaps, nursery sweeps seeded only from handles created
    /// since the last full sweep (stopping at previously-live
    /// promoted nodes), with full sweeps geometrically respaced.
    /// Nursery sweeps are conservative: holders outside the
    /// discovered graph count as external references, and garbage
    /// tasks with a registered incomplete owner or waiter act as
    /// liveness barriers, so a nursery sweep can only delay a
    /// collection the next full sweep completes - never drop a
    /// reachable node.
    ///
    /// Algorithm (trial deletion over a temporary external-count map,
    /// no GC headers on ordinary values): discover every node
    /// reachable from live registered cells and from every registered
    /// task runtime (Cell/List/Map/Record/Enum/Function/Task; host and
    /// channel values are opaque leaves). A task node's value edges
    /// are its handle, frame registers/captures/try values, unstarted
    /// frame, cached outcome/body outcome, pending delivery and init
    /// result; its key edges (pending-await target, waiters,
    /// incomplete children) are traversal-only and never counted as
    /// handle references. For each node, external references are
    /// Rc::strong_count minus internal incoming *value* edges minus
    /// the one holder reference this sweep keeps in its map (for a
    /// task, strong_count of the handle allocation; the runtime's own
    /// handle field is the self-edge). Running tasks (executing,
    /// suspended at await, or ready-queued) and the current task are
    /// forced live roots, as are nodes with external references
    /// (globals, module envs/imports, captures, callback scope, active
    /// frame registers, host values). Everything forward-reachable
    /// from live roots is live. Garbage cells are cleared and garbage
    /// task runtimes are emptied and evicted from the registry,
    /// breaking every isolate-local cycle (every such cycle passes
    /// through a cell and/or a task handle); dropping the sweep's
    /// holders then frees the rest. Channel handles (opaque leaves,
    /// never nodes) are tallied across garbage holders before
    /// clearing: a wrapper with no holder outside the garbage
    /// releases its one counted external reference exactly once
    /// (`on_scoped_channel_leaf_swept`), and any channel reaching
    /// external zero runs the guarded channel-graph sweep, so
    /// local cycles keep their channels alive until swept and
    /// cross-isolate channel cycles cascade from there.
    pub(in crate::interpreter) fn collect_scoped_cycles_inner_impl(&mut self, full: bool, world: &mut SweepWorld<'_>) -> (usize, usize) {
        self.cell_creations_since_sweep = 0;
        self.task_creations_since_sweep = 0;
        self.channel_creations_since_sweep = 0;
        self.scoped_sweep_armed = false;
        // Plainly-dead channel wrappers exit here (SPEC 10.7): their
        // counted external references are released exactly once;
        // a channel reaching zero is graph-swept below/after. Nursery
        // sweeps (#51) inspect only wrappers created since the last
        // full sweep; the full prune remains at full sweeps.
        let nursery_had_channels = !full && !self.nursery_channels.is_empty();
        let mut channel_zero = if full {
            self.prune_dead_channel_wrappers()
        } else {
            self.prune_dead_young_channel_wrappers()
        };
        if full {
            if self.live_cells.is_empty() && world.tasks.is_empty() {
                if channel_zero {
                    self.graph_handle().sweep_unreachable();
                }
                self.promoted_nodes.clear();
                self.finish_full_sweep_pacing(world.tasks.len());
                return (0, 0);
            }
            self.live_cells.retain(|_, weak| weak.upgrade().is_some());
            if self.live_cells.is_empty() && !has_user_tasks(world.tasks) {
                // Only internal root/wrapper tasks remain: evict completed
                // ones silently without counting a sweep (zero-cost gate).
                self.prune_unreferenced_completed_tasks(world);
                if channel_zero {
                    self.graph_handle().sweep_unreachable();
                }
                self.promoted_nodes.clear();
                self.finish_full_sweep_pacing(world.tasks.len());
                return (0, 0);
            }
            self.cell_sweep_count += 1;
        } else {
            // Nursery sweep (#51): nothing to discover when no handle
            // was created since the last full sweep. Channel-only
            // nursery work was already pruned above.
            if self.nursery_cells.is_empty() && self.nursery_tasks.is_empty() && !nursery_had_channels {
                if channel_zero {
                    self.graph_handle().sweep_unreachable();
                }
                return (0, 0);
            }
            self.nursery_sweep_count += 1;
        }
        let mut forced: HashSet<usize> = HashSet::new();
        if full {
            for (key, runtime) in world.tasks.iter() {
                if matches!(runtime.try_borrow().map(|t| t.state), Ok(vm::TaskState::Running)) {
                    forced.insert(*key);
                }
            }
            forced.extend(world.ready_queue.iter().copied());
            if let Some(current) = world.current_task {
                forced.insert(current);
            }
        }
        // Nursery sweeps check current/queued/running per discovered
        // node instead of scanning every task for running ones (#51).
        let mut nodes: HashMap<usize, CycleNode> = HashMap::new();
        let mut work: Vec<usize> = Vec::new();
        {
            let mut seeds: Vec<(usize, CycleNode)> = Vec::new();
            if full {
                seeds = self.live_cells.iter()
                    .filter_map(|(ptr, weak)| weak.upgrade().map(|cell| (*ptr, CycleNode::Cell(cell))))
                    .collect();
                for (key, runtime) in world.tasks.iter() {
                    if let Ok(t) = runtime.try_borrow() {
                        if let Value::Task(rc) = &t.handle {
                            seeds.push((*key, CycleNode::Task { handle: rc.clone(), runtime: runtime.clone() }));
                        }
                    }
                }
            } else {
                // Nursery seeds (#51): only handles created since the
                // last full sweep. Membership is consumed here, so
                // surviving young handles promote out of the nursery;
                // plainly-dead young cells leave the registry now.
                let young_cells = std::mem::take(&mut self.nursery_cells);
                let mut dead_young: Vec<usize> = Vec::new();
                for ptr in &young_cells {
                    match self.live_cells.get(ptr) {
                        Some(weak) => match weak.upgrade() {
                            Some(cell) => seeds.push((*ptr, CycleNode::Cell(cell))),
                            None => dead_young.push(*ptr),
                        },
                        None => {}
                    }
                }
                for ptr in dead_young {
                    self.live_cells.remove(&ptr);
                }
                let young_tasks = std::mem::take(&mut self.nursery_tasks);
                for key in &young_tasks {
                    if let Some(runtime) = world.tasks.get(key) {
                        if let Ok(t) = runtime.try_borrow() {
                            if let Value::Task(rc) = &t.handle {
                                seeds.push((*key, CycleNode::Task { handle: rc.clone(), runtime: runtime.clone() }));
                            }
                        }
                    }
                }
            }
            for (ptr, node) in seeds {
                if nodes.insert(ptr, node).is_none() {
                    self.collector_nodes_visited += 1;
                    work.push(ptr);
                }
            }
        }
        while let Some(ptr) = work.pop() {
            let (children, child_keys): (Vec<CycleNode>, Vec<usize>) = {
                let Some(node) = nodes.get(&ptr) else { continue };
                let mut found = Vec::new();
                let mut keys = Vec::new();
                node.for_each_child(&mut |value| {
                    if let Some(child) = self.cycle_node_for(value, world.tasks) {
                        found.push(child);
                    }
                });
                node.for_each_task_child_key(&mut |key| keys.push(key));
                (found, keys)
            };
            for child in children {
                let child_ptr = child.ptr();
                // Nursery boundary (#51): promoted (previously live)
                // nodes are not expanded. Holders outside the
                // discovered graph still count in strong counts, so
                // stopping here is conservative: it can only delay
                // collection of a cycle through a promoted node to
                // the next full sweep, never drop a reachable node.
                if !nodes.contains_key(&child_ptr) && (full || !self.promoted_nodes.contains(&child_ptr)) {
                    nodes.insert(child_ptr, child);
                    self.collector_nodes_visited += 1;
                    work.push(child_ptr);
                }
            }
            for key in child_keys {
                if nodes.contains_key(&key) {
                    continue;
                }
                if !full && self.promoted_nodes.contains(&key) {
                    continue;
                }
                if let Some(runtime) = world.tasks.get(&key).cloned() {
                    let handle = {
                        let Ok(t) = runtime.try_borrow() else { continue };
                        match &t.handle {
                            Value::Task(rc) => Some(rc.clone()),
                            _ => None,
                        }
                    };
                    if let Some(handle) = handle {
                        nodes.insert(key, CycleNode::Task { handle, runtime });
                        self.collector_nodes_visited += 1;
                        work.push(key);
                    }
                }
            }
        }
        let mut incoming: HashMap<usize, usize> = HashMap::new();
        for node in nodes.values() {
            node.for_each_child(&mut |value| {
                if let Some(child_ptr) = CycleNode::ptr_of(value) {
                    if nodes.contains_key(&child_ptr) {
                        *incoming.entry(child_ptr).or_insert(0) += 1;
                    }
                }
            });
        }
        // External reference counts: strong count minus internal
        // incoming value edges minus this sweep's holder reference.
        // Key edges (owner/children/waiters/await target) hold no Rc,
        // so they are deliberately excluded here.
        let mut live: HashSet<usize> = HashSet::new();
        for (ptr, node) in &nodes {
            let internal = incoming.get(ptr).copied().unwrap_or(0);
            let external = node.strong_count().saturating_sub(internal + 1);
            let forced_live = if full {
                forced.contains(ptr)
            } else {
                // Current, queued (#157 runtime flag), or running:
                // a task node whose runtime cannot be borrowed right
                // now is treated as forced live (conservative: it
                // can only delay collection to a later sweep).
                world.current_task == Some(*ptr)
                    || matches!(node, CycleNode::Task { runtime, .. } if match runtime.try_borrow() {
                        Ok(t) => t.queued || matches!(t.state, vm::TaskState::Running),
                        Err(_) => true,
                    })
            };
            if external > 0 || forced_live {
                live.insert(*ptr);
            }
        }
        let mut stack: Vec<usize> = live.iter().copied().collect();
        while let Some(ptr) = stack.pop() {
            let child_ptrs: Vec<usize> = {
                let Some(node) = nodes.get(&ptr) else { continue };
                let mut found = Vec::new();
                node.for_each_child(&mut |value| {
                    if let Some(child_ptr) = CycleNode::ptr_of(value) {
                        if nodes.contains_key(&child_ptr) {
                            found.push(child_ptr);
                        }
                    }
                });
                node.for_each_task_child_key(&mut |key| {
                    if nodes.contains_key(&key) {
                        found.push(key);
                    }
                });
                found
            };
            for child_ptr in child_ptrs {
                if live.insert(child_ptr) {
                    stack.push(child_ptr);
                }
            }
        }
        // Nursery barrier (#51): a garbage task that is not safely
        // evictable (a registered owner still tracks it as an
        // incomplete child, or a registered waiter still awaits it)
        // may be reachable through key edges from roots this nursery
        // sweep did not discover. Treat such tasks as live roots
        // and propagate liveness through them, so their reachable
        // cells are never cleared out from under a suspended frame.
        // Evictable garbage tasks keep the trial-deletion verdict.
        let mut nursery_evictable: HashSet<usize> = HashSet::new();
        if !full {
            let mut barrier: Vec<usize> = Vec::new();
            for (ptr, node) in &nodes {
                if live.contains(ptr) {
                    continue;
                }
                if let CycleNode::Task { runtime, .. } = node {
                    if self.nursery_task_evictable(*ptr, runtime, world) {
                        nursery_evictable.insert(*ptr);
                    } else {
                        barrier.push(*ptr);
                    }
                }
            }
            while let Some(ptr) = barrier.pop() {
                let child_ptrs: Vec<usize> = {
                    let Some(node) = nodes.get(&ptr) else { continue };
                    let mut found = Vec::new();
                    node.for_each_child(&mut |value| {
                        if let Some(child_ptr) = CycleNode::ptr_of(value) {
                            if nodes.contains_key(&child_ptr) {
                                found.push(child_ptr);
                            }
                        }
                    });
                    node.for_each_task_child_key(&mut |key| {
                        if nodes.contains_key(&key) {
                            found.push(key);
                        }
                    });
                    found
                };
                for child_ptr in child_ptrs {
                    if live.insert(child_ptr) {
                        barrier.push(child_ptr);
                    }
                }
            }
        }
        // Channel leaves in garbage (SPEC 10.7 hook): tally every
        // wrapper occurrence reachable from garbage nodes BEFORE
        // clearing anything (strong counts still include the garbage
        // slots). A wrapper is dead after this sweep iff
        // strong_count - garbage occurrences - tally holder == 0:
        // live nodes, globals, frames, host values, and embedder
        // clones all keep it counted and therefore externally alive.
        // Aliases/duplicates in the garbage tally exactly, so each
        // dead wrapper is released once — never per occurrence.
        struct ChannelLeafTally {
            occurrences: usize,
            shared: Arc<ChannelShared>,
            wrapper: Rc<ChannelVal>,
        }
        let mut channel_tally: HashMap<usize, ChannelLeafTally> = HashMap::new();
        for (ptr, node) in &nodes {
            if live.contains(ptr) {
                continue;
            }
            // Nursery tally (#51): only holders this sweep actually
            // clears (cells, plus evictable tasks) may release a
            // channel wrapper; a retained task still holding the
            // wrapper keeps its strong count above the release bar.
            if !full {
                if let CycleNode::Task { .. } = node {
                    if !nursery_evictable.contains(ptr) {
                        continue;
                    }
                }
            }
            self.on_scoped_channel_leaf_swept(node, &mut |wrap_key, shared, wrapper| {
                let entry = channel_tally.entry(wrap_key).or_insert_with(|| ChannelLeafTally {
                    occurrences: 0,
                    shared: shared.clone(),
                    wrapper: wrapper.clone(),
                });
                entry.occurrences += 1;
            });
        }
        let mut dead_channel_wrappers: Vec<(usize, usize, Arc<ChannelShared>)> = Vec::new();
        for (wrap_key, tally) in &channel_tally {
            let remaining = Rc::strong_count(&tally.wrapper)
                .saturating_sub(tally.occurrences + 1); // +1: tally holder
            if remaining == 0 {
                dead_channel_wrappers.push((Arc::as_ptr(&tally.shared) as usize, *wrap_key, tally.shared.clone()));
            }
        }
        let mut cells_reclaimed = 0;
        let mut tasks_reclaimed = 0;
        let mut evicted_tasks: Vec<usize> = Vec::new();
        for (ptr, node) in &nodes {
            if live.contains(ptr) {
                continue;
            }
            match node {
                CycleNode::Cell(cell) => {
                    cell.clear();
                    cells_reclaimed += 1;
                }
                CycleNode::Task { runtime, .. } => {
                    if !full && !nursery_evictable.contains(ptr) {
                        continue;
                    }
                    let internal = runtime.try_borrow().map(|t| t.internal).unwrap_or(false);
                    clear_task_runtime(runtime, &world.host_async_driver);
                    evicted_tasks.push(*ptr);
                    if !internal {
                        tasks_reclaimed += 1;
                    }
                }
                _ => {}
            }
        }
        if full {
            self.live_cells.retain(|ptr, _| nodes.contains_key(ptr) && live.contains(ptr));
        } else {
            // Nursery post-processing (#51): touch only discovered
            // garbage (registry entries for cleared cells, runtimes
            // for evicted tasks); never scan the full registries.
            // Stale owner/waiter key entries for evicted tasks are
            // removed by prune_task_bookkeeping at the next full
            // sweep; lookups already tolerate missing runtimes.
            for (ptr, node) in &nodes {
                if !live.contains(ptr) {
                    if matches!(node, CycleNode::Cell(_)) {
                        self.live_cells.remove(ptr);
                        self.promoted_nodes.remove(ptr);
                    }
                }
            }
            for key in &evicted_tasks {
                world.tasks.remove(key);
                self.incomplete_owned_children.remove(key);
            }
        }
        for (ptr, node) in &nodes {
            if live.contains(ptr) {
                if let CycleNode::Cell(cell) = node {
                    if !self.live_cells.contains_key(ptr) {
                        self.live_cells.insert(*ptr, Rc::downgrade(cell));
                        self.cells_ever_existed = true;
                    }
                }
            }
        }
        if full {
            world.tasks.retain(|key, _| live.contains(key));
            self.prune_task_bookkeeping(&evicted_tasks, world);
            self.promoted_nodes.clear();
        }
        // Promotion (#51): every node proven live by this sweep is
        // an old-generation boundary for later nursery sweeps.
        // Full sweeps rebuilt the set above; a reused address can
        // only delay collection to the next full sweep.
        for ptr in &live {
            if nodes.contains_key(ptr) {
                self.promoted_nodes.insert(*ptr);
            }
        }
        // Release each dead wrapper's one counted external reference
        // (untracking it) and graph-sweep any channel that reached
        // zero, cascading through channel-only cycles (SPEC 10.7).
        for (shared_key, wrap_key, shared) in &dead_channel_wrappers {
            if self.release_swept_channel_wrapper(*shared_key, *wrap_key, shared) {
                channel_zero = true;
            }
        }
        if channel_zero {
            self.graph_handle().sweep_unreachable();
        }
        if full {
            self.finish_full_sweep_pacing(world.tasks.len());
        }
        (cells_reclaimed, tasks_reclaimed)
    }

    /// SPEC 10.7 hook for channel leaves in the isolate-local
    /// collector: channels are opaque shared leaves — never traced
    /// through, never nodes — so this reports each channel wrapper
    /// occurrence among a node's direct children once per holder
    /// slot (containers, records, enums, captures, task frames, and
    /// cell interiors all route through the same child edges the
    /// trial-deletion walk uses, including map keys). The sweep
    /// tallies occurrences across all garbage nodes and releases a
    /// wrapper's external reference only when no holder outside the
    /// garbage remains, so local cycles keep their channels
    /// externally referenced until swept, then release exactly once.
    fn on_scoped_channel_leaf_swept<F>(&self, node: &CycleNode, f: &mut F)
    where
        F: FnMut(usize, &Arc<ChannelShared>, &Rc<ChannelVal>),
    {
        node.for_each_child(&mut |value| {
            if let Value::Channel(ch) = value {
                f(Rc::as_ptr(ch) as usize, ch.shared(), ch);
            }
        });
    }

    /// Node for a value edge, resolving task handles through the
    /// registry (unregistered host-made tasks are opaque leaves: they
    /// carry no frames/outcome a cycle could pass through).
    fn cycle_node_for(&self, value: &Value, tasks: &HashMap<usize, Rc<RefCell<vm::TaskRuntime>>>) -> Option<CycleNode> {
        match value {
            Value::Task(rc) => {
                let ptr = Rc::as_ptr(rc) as usize;
                tasks.get(&ptr).map(|runtime| CycleNode::Task {
                    handle: rc.clone(),
                    runtime: runtime.clone(),
                })
            }
            _ => CycleNode::of(value),
        }
    }

    /// Number of tasks whose runtime is still registered. Completed
    /// tasks whose handle is no longer referenced by any value (the
    /// registry runtime's own handle is the only remaining strong
    /// reference to the handle allocation) are evicted first, so this
    /// also serves as the Weak-style eviction point for the registry:
    /// evicting drops the runtime, its frames and its cached outcome.
    /// A still-reachable handle (any alias anywhere) keeps the entry.
    pub(in crate::interpreter) fn live_task_count(&mut self, world: &mut SweepWorld<'_>) -> usize {
        self.prune_unreferenced_completed_tasks(world);
        world.tasks.values().filter(|r| !r.try_borrow().map(|t| t.internal).unwrap_or(false)).count()
    }
}

enum CycleNode {
    Cell(Rc<CellVal>),
    List(Rc<Vec<Value>>),
    Map(Rc<MapVal>),
    Record(Rc<RecordVal>),
    Enum(Rc<EnumVal>),
    VmFunction(Rc<VmFunctionVal>),
    /// A registered task: `handle` is the shared-handle allocation
    /// (identity/key, strong-counted for trial deletion) and `runtime`
    /// is the scheduler state (frames/outcome/waiters) it points to.
    Task {
        handle: Rc<TaskVal>,
        runtime: Rc<RefCell<vm::TaskRuntime>>,
    },
}

impl CycleNode {
    fn of(value: &Value) -> Option<CycleNode> {
        match value {
            Value::Cell(rc) => Some(CycleNode::Cell(rc.clone())),
            Value::List(rc) => Some(CycleNode::List(rc.clone())),
            Value::Map(rc) => Some(CycleNode::Map(rc.clone())),
            Value::Record(rc) => Some(CycleNode::Record(rc.clone())),
            Value::EnumValue(rc) => Some(CycleNode::Enum(rc.clone())),
            Value::VmFunction(rc) => Some(CycleNode::VmFunction(rc.clone())),
            // Tasks resolve through the registry in ``cycle_node_for``;
            // channels and host values are opaque leaves.
            _ => None,
        }
    }
    fn ptr_of(value: &Value) -> Option<usize> {
        match value {
            Value::Cell(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::List(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Map(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Record(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::EnumValue(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::VmFunction(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Task(rc) => Some(Rc::as_ptr(rc) as usize),
            _ => None,
        }
    }
    fn ptr(&self) -> usize {
        match self {
            CycleNode::Cell(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::List(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Map(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Record(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Enum(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::VmFunction(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Task { handle, .. } => Rc::as_ptr(handle) as usize,
        }
    }
    fn strong_count(&self) -> usize {
        match self {
            CycleNode::Cell(rc) => Rc::strong_count(rc),
            CycleNode::List(rc) => Rc::strong_count(rc),
            CycleNode::Map(rc) => Rc::strong_count(rc),
            CycleNode::Record(rc) => Rc::strong_count(rc),
            CycleNode::Enum(rc) => Rc::strong_count(rc),
            CycleNode::VmFunction(rc) => Rc::strong_count(rc),
            CycleNode::Task { handle, .. } => Rc::strong_count(handle),
        }
    }
    fn for_each_child(&self, f: &mut dyn FnMut(&Value)) {
        match self {
            CycleNode::Cell(cell) => cell.with_interior(|interior| {
                if let Some(value) = interior {
                    f(value);
                }
            }),
            CycleNode::List(items) => {
                for item in items.iter() { f(item); }
            }
            CycleNode::Map(pairs) => {
                for (key, value) in pairs.iter() { f(key); f(value); }
            }
            CycleNode::Record(rec) => {
                for field in rec.fields.iter() { f(field); }
            }
            CycleNode::Enum(ev) => {
                for (_, field) in ev.iter_fields() { f(field); }
            }
            CycleNode::VmFunction(func) => {
                for value in func.captures.iter().flatten() { f(value); }
            }
            CycleNode::Task { runtime, .. } => {
                let Ok(t) = runtime.try_borrow() else { return };
                f(&t.handle);
                for frame in &t.frames {
                    for_each_frame_child(frame, f);
                }
                if let vm::TaskKind::VmFrame(frame) = &t.kind {
                    for_each_frame_child(frame, f);
                }
                // Unstarted std.task.scope/shield tasks hold their
                // callable and arguments in TaskKind::Invoke; traverse
                // them as value edges so cycles through these handles
                // are reclaimable (SPEC 6.7/10.7 collector).
                if let vm::TaskKind::Invoke { callable, args } = &t.kind {
                    f(callable);
                    for arg in args {
                        f(arg);
                    }
                }
                if let vm::TaskKind::AwaitTask(target) = &t.kind {
                    f(target);
                }
                if let vm::TaskKind::ChannelSend { value, .. } = &t.kind {
                    f(value);
                }
                if let vm::TaskKind::HostOp(start) = &t.kind {
                    match start {
                        vm::HostOpStart::Native { args, .. } => { for a in args { f(a); } }
                        vm::HostOpStart::HostMethod { receiver, args, .. } => { f(receiver); for a in args { f(a); } }
                    }
                }
                if let Some(Ok(value)) = &t.outcome {
                    f(value);
                }
                if let Some(Ok(value)) = &t.body_outcome {
                    f(value);
                }
                if let Some(p) = &t.pending_await {
                    if let Some(Ok(value)) = &p.delivery {
                        f(value);
                    }
                }
                if let Some(init) = &t.init {
                    f(&init.result);
                }
            }
        }
    }
    /// Traversal-only task key edges: the await target, current
    /// waiters, and incomplete owned children. These hold no Rc (the
    /// registry owns runtimes), so they extend liveness propagation
    /// but never count as handle references. The owner edge is
    /// deliberately absent: a live child must not retain its owner's
    /// cached outcome, and completed children are pruned from the
    /// owner's bookkeeping so they are not retained through it either.
    fn for_each_task_child_key(&self, f: &mut dyn FnMut(usize)) {
        if let CycleNode::Task { runtime, .. } = self {
            let Ok(t) = runtime.try_borrow() else { return };
            if let Some(p) = &t.pending_await {
                f(p.target);
            }
            t.waiters.for_each(f);
            t.children.for_each_incomplete(f);
        }
    }
}

pub(in crate::interpreter) fn clear_task_runtime(
    runtime: &Rc<RefCell<vm::TaskRuntime>>,
    driver: &Option<Arc<dyn HostAsyncDriver>>,
) {
    if let Ok(mut t) = runtime.try_borrow_mut() {
        t.frames.clear();
        t.kind = vm::TaskKind::Orphan;
        t.outcome = None;
        t.body_outcome = None;
        t.pending_await = None;
        if let Some(mut pending) = t.host_op.take() {
            // Deterministic release (SPEC 10.6), matching the normal
            // completion/cancellation paths: cancel the operation
            // exactly once, detach its waker from the configured
            // driver so no scheduled wakeup leaks against a dead
            // task, then drop it.
            pending.op.cancel();
            if let Some(driver) = driver {
                driver.unregister_waker(&pending.waker);
            }
            drop(pending);
        }
        // Dropping a suspended channel wait token cancels its core
        // waiter entry (removing it without consuming a message).
        t.channel_wait = None;
        t.channel_delivery = None;
        t.init = None;
        t.waiters.clear();
        t.children.clear();
        t.external = None;
        // The runtime is being evicted (or cleared in tests): no
        // ready-queue entry may claim it afterwards (#157). Any
        // stale key still sitting in the queue is filtered by the
        // scheduler's missing-runtime pop and by
        // prune_task_bookkeeping, exactly as before.
        t.queued = false;
        t.state = vm::TaskState::Completed;
    }
}

fn for_each_frame_child(frame: &vm::Frame, f: &mut dyn FnMut(&Value)) {
    for value in frame.registers.iter().flatten() {
        f(value);
    }
    for value in frame.captures.iter().flatten() {
        f(value);
    }
    for state in &frame.try_states {
        if let Some(value) = &state.value {
            f(value);
        }
    }
    if let Some(value) = &frame.caught_error {
        f(value);
    }
}
