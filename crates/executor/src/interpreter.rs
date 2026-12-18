use levitas_syntax::ast::*;
use levitas_core::error::{err_kind, IResult, RuntimeError};
use levitas_core::ops::{compare_values, resolve_index, to_byte};
use levitas_core::host::{
    Callback, CallbackScope, HostAsyncDriver, HostContext, HostError,
    NativeResult, NativeModule, ProcessStdio, ScriptStdio,
};
use levitas_core::value::{validate_map_key, write_repr, Captures, EnumVal, ModuleVal, Value};
use levitas_core::transfer::TransferSnapshot;
use levitas_core::{ChannelGraph, ChannelGraphSweepReport};
use levitas_stdlib::call_builtin_with_stdio;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

mod collector;
mod access;
mod host;
mod invoke;
pub(crate) use access::{descend_mut, get_attribute, set_final, short};
mod loader;
use loader::{
    absolutize_path, canonical_identity, extract_import_decls, find_project_root_from,
    loaded_module_index, strip_verbatim_prefix, validate_import_decls,
    ImportDeclInfo, LoadFrame, LoadStack, LoadedModule, ModuleEnv,
};
pub mod vm;
pub mod transfer;
pub(crate) use transfer::ChannelTransferResolver;
pub mod isolates;


#[cfg(test)]
use collector::sweep_clear_task_runtime as clear_task_runtime;
static NEXT_INTERPRETER_ID: AtomicU64 = AtomicU64::new(1);

fn next_interpreter_id() -> u64 {
    NEXT_INTERPRETER_ID.fetch_add(1, AtomicOrdering::SeqCst)
}

/// Interpreter stdio (SPEC 10.6/10.7): either thread-shareable
/// (default process stdio, or a `Send` stdio installed with
/// `set_stdio_send`) so child isolates inherit the same handles
/// behind a per-call Mutex, or a plain local `Box<dyn ScriptStdio>`
/// (the original `set_stdio` API, unchanged for embedders whose
/// handles are not `Send`; such stdio cannot cross to a child
/// thread; spawning a child isolate with such non-shareable stdio
/// fails atomically with a catchable host error instead of silently
/// substituting different handles (SPEC 10.7 configuration inheritance)).
pub(crate) enum StdioHandle {
    Shared(Arc<std::sync::Mutex<Box<dyn ScriptStdio + Send>>>),
    Local(Box<dyn ScriptStdio>),
}

impl StdioHandle {
    pub(crate) fn process() -> Self {
        StdioHandle::Shared(Arc::new(std::sync::Mutex::new(
            Box::new(ProcessStdio::new()) as Box<dyn ScriptStdio + Send>
        )))
    }
    pub(crate) fn from_send(stdio: Box<dyn ScriptStdio + Send>) -> Self {
        StdioHandle::Shared(Arc::new(std::sync::Mutex::new(stdio)))
    }
    pub(crate) fn shared_arc(&self) -> Option<Arc<std::sync::Mutex<Box<dyn ScriptStdio + Send>>>> {
        match self {
            StdioHandle::Shared(arc) => Some(arc.clone()),
            StdioHandle::Local(_) => None,
        }
    }
    pub(crate) fn is_shareable(&self) -> bool {
        matches!(self, StdioHandle::Shared(_))
    }
    pub(crate) fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        match self {
            StdioHandle::Shared(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).write(text),
            StdioHandle::Local(stdio) => stdio.write(text),
        }
    }
    pub(crate) fn flush(&mut self) -> Result<(), std::io::Error> {
        match self {
            StdioHandle::Shared(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).flush(),
            StdioHandle::Local(stdio) => stdio.flush(),
        }
    }
    pub(crate) fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error> {
        match self {
            StdioHandle::Shared(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).read_line(buf),
            StdioHandle::Local(stdio) => stdio.read_line(buf),
        }
    }
    pub(crate) fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        match self {
            StdioHandle::Shared(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).write_stderr(text),
            StdioHandle::Local(stdio) => stdio.write_stderr(text),
        }
    }
    pub(crate) fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        match self {
            StdioHandle::Shared(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).flush_stderr(),
            StdioHandle::Local(stdio) => stdio.flush_stderr(),
        }
    }
}

/// Run a builtin against whichever stdio kind this isolate holds.
pub(crate) fn call_builtin_on_stdio(
    handle: &mut StdioHandle,
    name: &str,
    args: &[Value],
    line: usize,
    script_args: &[String],
) -> IResult<Value> {
    match handle {
        StdioHandle::Shared(arc) => {
            let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
            call_builtin_with_stdio(name, args, line, script_args, &mut **guard)
        }
        StdioHandle::Local(stdio) => call_builtin_with_stdio(name, args, line, script_args, &mut **stdio),
    }
}
fn host_err(line: usize, e: &HostError) -> RuntimeError {
    err_kind(line, e.kind(), e.message())
}

/// Arguments of a call after caller-side evaluation: positional values plus
/// keyword values kept in source order (SPEC §6.3).
pub(crate) struct EvaluatedArgs {
    pub(crate) positional: Vec<Value>,
    pub(crate) keywords: Vec<(String, Value)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Local,
    LocalUninitialized,
    Captured,
    CapturedUninitialized,
    Global,
    Imported,
    BuiltinOnly,
    Undefined,
}

fn uninitialized_error(line: usize, name: &str) -> RuntimeError {
    err_kind(line, "undefined", format!("local variable '{}' is used before assignment", name))
}

fn captured_mutation_error(line: usize, name: &str) -> RuntimeError {
    err_kind(line, "immutable", format!("cannot mutate captured binding '{}' (captured by value; use a cell)", name))
}

/// Borrowed view of a place segment for traversal (#88, #98): key
/// segments borrow the compiled name (proto `SegmentDesc` metadata)
/// instead of cloning it into a fresh segment or a temporary
/// `Value::Str` map key, so map dot access allocates no temporary key
/// name. Index segments borrow the already-resolved key value. The
/// borrowed key is never stored in the traversed value.
#[derive(Clone, Copy)]
pub(crate) enum SegRef<'a> {
    Index(&'a Value),
    Key(&'a str),
}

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

/// One isolate's interpreter state (SPEC 10.7).
///
/// Dropping an interpreter releases every still-tracked channel
/// wrapper's counted external reference exactly once and runs a
/// guarded sweep of its channel graph (see the `Drop` impl), so
/// abandoning an isolate cannot strand channel-graph counts.
/// Prefer an explicit `collect_channel_graph()` before drop when
/// the sweep report or wakeup timing matters; values retained by
/// the embedder after drop do not keep channels alive.
pub struct Interpreter {
    id: u64,
    loader: loader::ModuleLoader,
    script_args: Vec<String>,
    /// Configured host async-operation driver/reactor (SPEC 10.6
    /// embedding config): handed to pending `HostOp`s via
    /// `HostOpContext` by the executor bridge. `None` (the default)
    /// starts no threads and costs nothing for synchronous scripts
    /// (SPEC 13.3); operations needing a driver then fail clearly.
    host_async_driver: Option<Arc<dyn HostAsyncDriver>>,
    stdio: StdioHandle,
    /// Configured isolate thread spawner (SPEC 10.6/10.7 embedding
    /// intercept). `None` (the default) uses a dedicated OS thread
    /// per isolate, created lazily on spawn.
    isolate_spawner: Option<Arc<dyn isolates::IsolateSpawner>>,
    /// Thread-safe insertion queue for cross-thread wakeups into this
    /// isolate (isolate completions land here; SPEC 10.7). Fresh per
    /// isolate; no background thread drains it - the cooperative
    /// scheduler blocks on it only while waiting for external work.
    external_queue: Arc<isolates::ExternalWakeQueue>,
    /// Parent-isolate cancellation signal for a child isolate root
    /// (SPEC 10.7): set only on the child interpreter created by a
    /// spawn, applied to its root task tree at safepoints/slices.
    external_cancel: Option<Arc<isolates::CancelSignal>>,
    external_cancel_applied: bool,
    external_root_key: Option<usize>,
    callback_scope: Rc<CallbackScope>,
    next_callback_id: u64,
    collector: collector::Collector,
    // std.channel runtime (SPEC 10.7): opaque id labels for fresh
    // channels and the lazily initialized thread-safe wake sink for
    // channel-operation completions (initialized on first channel
    // wait, so channel-free scripts pay nothing). Functions crossing
    // channels carry their defining module's stable identity string
    // in the transfer snapshot (VmFunctionVal::module_identity), so
    // rebinding needs no per-spawn interpreter-id alias registry.
    next_channel_id: u64,
    channel_wakes: OnceLock<Arc<vm::ChannelWakeQueue>>,
    vm_protos: Vec<Rc<vm::Proto>>,
    /// Cached per-type field-order indexes for record/enum construction
    /// (#43); built once per type allocation and keyed by that allocation
    /// (weakly, so no type is kept alive by the cache).
    construct_index_cache: vm::ConstructIndexCache,
    /// Shared empty captures (always the Empty variant) reused as the
    /// reset value for recycled frames and capture-free frames/
    /// closures, so recycling never allocates a captures box (#99).
    empty_captures: Captures,
    /// Cached immutable program snapshot shared read-only by every
    /// child isolate spawned from this program (SPEC 10.7). Rebuilt
    /// only when the compiled program table grows; child isolates
    /// still construct their local Proto wrappers/constants.
    shared_program_cache: Option<(usize, Arc<Vec<vm::SharedProto>>)>,
    vm_frames: Vec<vm::Frame>,
    vm_frame_pool: Vec<vm::Frame>,
    /// Sum of `registers.capacity()` over the frames currently in
    /// `vm_frame_pool`; maintained on every pool push/pop so retention
    /// decisions are O(1) (#97).
    vm_frame_pool_register_slots: usize,
    /// Sum of retained Vec-buffer bytes (registers + bound_params +
    /// try_states capacities) over the pooled frames (#97).
    vm_frame_pool_retained_bytes: usize,
    // Single-isolate task runtime (SPEC 6.7): every task handle this
    // interpreter creates registers one runtime here, keyed by the
    // TaskVal allocation address (identity is the allocation). The
    // runtime holds the handle Value, keeping the key address stable.
    tasks: HashMap<usize, Rc<RefCell<vm::TaskRuntime>>>,
    ready_queue: std::collections::VecDeque<usize>,
    /// Thread-safe wake insertion queue for pending host operations
    /// (SPEC 10.6): wakers fired from any thread push (task key,
    /// generation) here; the scheduler drains it into the FIFO ready
    /// queue and blocks on it when no task is ready.
    host_wakes: Arc<vm::HostWakeQueue>,
    next_host_op_generation: u64,
    current_task: Option<usize>,
    active_slice_base: Option<usize>,
    driving: bool,
    /// Fast cancellation safepoint gate (#152, the single combined
    /// flag): true iff this isolate has an external cancellation
    /// signal installed (child isolates set it at install time) or any
    /// task has recorded a sticky cancellation request (every site
    /// that flips `pending_cancelled` on a registered task sets this).
    /// While false, no safepoint can deliver: `vm_check_safepoint` and
    /// its loop/call callers skip the task-map check entirely (the
    /// common no-cancellation path). Monotonic once true, exactly as
    /// the former `cancel_safepoints_active` + `external_cancel`
    /// discriminant pair it replaces.
    safepoint_checks_active: bool,
    next_task_id: u64,
    /// Deterministic VM work counters; only compiled in with `vm-counters`.
    #[cfg(feature = "vm-counters")]
    exec_counters: vm::ExecCounters,
}

impl Default for Interpreter { fn default() -> Self { Self::new() } }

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
impl Drop for Interpreter {
    fn drop(&mut self) {
        self.collector.teardown();
    }
}

impl Interpreter {
    pub fn new() -> Self {
        Interpreter {
            id: next_interpreter_id(),
            loader: loader::ModuleLoader::new(),
            script_args: Vec::new(),
            host_async_driver: None,
            stdio: StdioHandle::process(),
            isolate_spawner: None,
            external_queue: Arc::new(isolates::ExternalWakeQueue::new()),
            external_cancel: None,
            external_cancel_applied: false,
            external_root_key: None,
            callback_scope: Rc::new(RefCell::new(HashMap::new())),
            next_callback_id: 1,
            collector: collector::Collector::new(),
            next_channel_id: 1,
            channel_wakes: OnceLock::new(),
            vm_protos: Vec::new(),
            construct_index_cache: vm::ConstructIndexCache::new(),
            empty_captures: Captures::Empty,
            shared_program_cache: None,
            vm_frames: Vec::new(),
            vm_frame_pool: Vec::new(),
            vm_frame_pool_register_slots: 0,
            vm_frame_pool_retained_bytes: 0,
            tasks: HashMap::new(),
            ready_queue: std::collections::VecDeque::new(),
            host_wakes: vm::HostWakeQueue::new(),
            next_host_op_generation: 1,
            current_task: None,
            active_slice_base: None,
            driving: false,
            safepoint_checks_active: false,
            next_task_id: 1,
            #[cfg(feature = "vm-counters")]
            exec_counters: vm::ExecCounters::default(),
        }
    }
    pub fn set_script_args(&mut self, args: Vec<String>) { self.script_args = args; }

    /// Deterministic VM execution counters (`vm-counters` feature).
    #[cfg(feature = "vm-counters")]
    pub fn vm_counters(&self) -> &vm::ExecCounters {
        &self.exec_counters
    }

    /// Reset the deterministic VM execution counters to zero.
    #[cfg(feature = "vm-counters")]
    pub fn reset_vm_counters(&mut self) {
        self.exec_counters.reset();
    }



    /// Install thread-shareable stdio (SPEC 10.7): child isolates
    /// inherit these same handles, serialized per call.
    pub fn set_stdio_send(&mut self, stdio: Box<dyn ScriptStdio + Send>) {
        self.stdio = StdioHandle::from_send(stdio);
    }

    pub(crate) fn set_stdio_shared_arc(&mut self, arc: Arc<std::sync::Mutex<Box<dyn ScriptStdio + Send>>>) {
        self.stdio = StdioHandle::Shared(arc);
    }

    /// Supply the host async-operation driver/reactor (SPEC 10.6
    /// embedding configuration). Storing the handle starts no threads
    /// or background work; the executor bridge hands it to pending
    /// `HostOp`s through `HostOpContext`.
    pub fn set_host_async_driver(&mut self, driver: Option<Arc<dyn HostAsyncDriver>>) {
        self.host_async_driver = driver;
    }

    pub fn host_async_driver(&self) -> Option<&Arc<dyn HostAsyncDriver>> {
        self.host_async_driver.as_ref()
    }

    pub fn has_host_async_driver(&self) -> bool {
        self.host_async_driver.is_some()
    }

    /// Intercept isolate creation (SPEC 10.6/10.7 embedding hook):
    /// supply a spawner to enforce resource limits, choose the OS
    /// thread policy, or reject creation with a `HostError` (which
    /// makes `std.isolate.spawn` fail atomically). `None` restores
    /// the default dedicated-thread spawner. Configuration only:
    /// no thread is created until a script actually spawns.
    pub fn set_isolate_spawner(&mut self, spawner: Option<Arc<dyn isolates::IsolateSpawner>>) {
        self.isolate_spawner = spawner;
    }

    pub fn isolate_spawner(&self) -> Option<&Arc<dyn isolates::IsolateSpawner>> {
        self.isolate_spawner.as_ref()
    }

    pub fn has_isolate_spawner(&self) -> bool {
        self.isolate_spawner.is_some()
    }















    /// Engine side of std.channel construction (SPEC 10.7): a fresh
    /// shared handle whose creating reference is the core's initial
    /// external reference (1); noted (uncharged) in the tracked
    /// wrapper registry so its death releases that one reference
    /// exactly once (#32 tracked-wrapper model). The channel graph
    /// initializes lazily here, on first channel adoption.
    pub(crate) fn engine_channel_new(&mut self, capacity: usize) -> Value {
        let id = self.next_channel_id;
        self.next_channel_id += 1;
        let value = Value::channel_with_capacity(id, capacity);
        self.note_channel_value(&value);
        value
    }

    /// The thread-safe channel wake sink for this isolate,
    /// initialized on first use (first channel wait) so
    /// channel-free scripts never allocate it. Wakes also notify
    /// this isolate's ExternalWakeQueue (one blocked-wait
    /// discipline for channel/host/isolate wakes).
    pub(crate) fn channel_wakes_handle(&self) -> Arc<vm::ChannelWakeQueue> {
        self.channel_wakes
            .get_or_init(|| Arc::new(vm::ChannelWakeQueue::new(self.external_queue.clone())))
            .clone()
    }

    /// Build the materialize-side channel resolver for one
    /// received snapshot in this isolate: freshly initialize (once)
    /// each referenced native module, resolve each snapshot
    /// function identity's defining module by its stable module
    /// identity string, and reuse this isolate's existing
    /// record/enum declarations where they match (the same
    /// destination-environment discipline as isolate results).
    pub(crate) fn channel_materialize_resolver(
        &mut self,
        snapshot: &TransferSnapshot,
    ) -> Result<ChannelTransferResolver, HostError> {
        use levitas_core::transfer::TransferNode;
        // HashSet dedupe in O(1) per node; the Vec keeps
        // first-encounter order, preserving initialization and
        // first-error order of the former linear contains() scan.
        let mut native_seen: HashSet<String> = HashSet::new();
        let mut native_names: Vec<String> = Vec::new();
        let mut identity_modules: HashMap<String, usize> = HashMap::new();
        let mut env_bound: HashMap<(usize, String, usize), Value> = HashMap::new();
        for node in snapshot.nodes() {
            match node {
                TransferNode::NativeFunction(identity) => {
                    if native_seen.insert(identity.module.clone()) {
                        native_names.push(identity.module.clone());
                    }
                }
                TransferNode::VmFunction { identity, captures } => {
                    let dest_module = if identity.source_interpreter_id == self.id {
                        Some(identity.module_id)
                    } else if let Some(module_identity) = &identity.module_identity {
                        let resolved = self.resolve_module_identity(module_identity);
                        if let Some(dest_module) = resolved {
                            identity_modules.insert(module_identity.clone(), dest_module);
                        }
                        resolved
                    } else {
                        None
                    };
                    if let Some(dest_module) = dest_module {
                        // A capture-free named function that is bound
                        // in the destination module environment (the
                        // same proto) resolves to that very binding
                        // value, preserving handle identity with the
                        // destination's own function (SPEC 10.7:
                        // named module functions resolve through the
                        // destination's copied module environment).
                        if captures.is_empty() {
                            if let Some(name) = &identity.name {
                                if let Some(bound) =
                                    self.env_bound_function(dest_module, name, identity.proto_id)
                                {
                                    env_bound.insert((dest_module, name.clone(), identity.proto_id), bound);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let mut native_exports: HashMap<String, HashMap<String, Value>> = HashMap::new();
        for name in &native_names {
            let id = self.ensure_native_module(name)?;
            native_exports.insert(name.clone(), self.loader.modules[id].exports.clone());
        }
        let (record_types, enum_types) = self.parent_type_registry();
        Ok(ChannelTransferResolver {
            dest_interpreter_id: self.id,
            identity_modules,
            native_exports,
            record_types,
            enum_types,
            env_bound,
        })
    }



    /// The wake sink if initialized (scheduler drains must not
    /// initialize it for channel-free scripts).
    pub(crate) fn channel_wakes_if_initialized(&self) -> Option<Arc<vm::ChannelWakeQueue>> {
        self.channel_wakes.get().cloned()
    }



























    fn register_cell_value(&mut self, value: &Value) {
        self.collector.register_cell_value(value);
    }

    /// Whether any non-internal (script-visible) task is registered.
    #[allow(dead_code)]
    fn has_user_tasks(&self) -> bool {
        self.tasks.values().any(|r| !r.try_borrow().map(|t| t.internal).unwrap_or(false))
    }

    /// The channel graph this isolate registers adopted channels in and
    /// sweeps at collection safepoints (SPEC 10.7).
    pub fn channel_graph(&self) -> Arc<ChannelGraph> {
        self.collector.channel_graph()
    }

    /// The channel graph if this isolate has initialized one, without
    /// initializing it.
    pub fn channel_graph_if_initialized(&self) -> Option<Arc<ChannelGraph>> {
        self.collector.channel_graph_if_initialized()
    }

    /// Share an existing channel graph with this isolate (SPEC 10.7).
    pub fn set_channel_graph(&mut self, graph: Arc<ChannelGraph>) {
        self.collector.set_channel_graph(graph)
    }

    /// Record one local channel wrapper without charging an external reference.
    pub fn note_channel_value(&mut self, value: &Value) {
        self.collector.note_channel_value(value)
    }

    /// Adopt one local channel wrapper into this isolate, charging one external reference.
    pub fn adopt_channel_value(&mut self, value: &Value) {
        self.collector.adopt_channel_value(value)
    }

    /// Number of distinct channels with at least one live wrapper in this isolate.
    pub fn live_channel_count(&mut self) -> usize {
        self.collector.live_channel_count()
    }

    /// Channel-graph safepoint (SPEC 10.7): prune plainly-dead wrappers and sweep.
    pub fn collect_channel_graph(&mut self) -> ChannelGraphSweepReport {
        self.collector.collect_channel_graph()
    }

    /// Deep variant used for values crossing the native boundary.
    fn register_cells_deep(&mut self, value: &Value) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        let mut found_tasks: Vec<Value> = Vec::new();
        self.collector.register_values_deep_inner(value, false, false, &mut seen, &mut stack, &mut found_tasks);
        for task in &found_tasks {
            self.ensure_task_registered(task);
        }
    }

    /// Charged deep adoption of every root of one materialization.
    pub(crate) fn adopt_values_deep_roots(&mut self, roots: &[&Value]) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        let mut found_tasks: Vec<Value> = Vec::new();
        for root in roots {
            self.collector.register_values_deep_inner(root, true, true, &mut seen, &mut stack, &mut found_tasks);
        }
        for task in &found_tasks {
            self.ensure_task_registered(task);
        }
    }

    /// Forced deep noting for values materialized from a snapshot.
    pub(crate) fn note_values_deep(&mut self, value: &Value) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        let mut found_tasks: Vec<Value> = Vec::new();
        self.collector.register_values_deep_inner(value, false, true, &mut seen, &mut stack, &mut found_tasks);
        for task in &found_tasks {
            self.ensure_task_registered(task);
        }
    }

    /// Number of still-live registered cells.
    pub fn live_cell_count(&mut self) -> usize {
        self.collector.live_cell_count()
    }

    /// How many Cell-rooted collection sweeps have actually run.
    pub fn cell_sweep_count(&self) -> u64 {
        self.collector.cell_sweep_count()
    }

    /// How many nursery sweeps have run (#51).
    pub fn nursery_sweep_count(&self) -> u64 {
        self.collector.nursery_sweep_count()
    }

    /// Deterministic total of graph nodes ever inserted into the scoped collector.
    pub fn scoped_collector_nodes_visited(&self) -> u64 {
        self.collector.scoped_collector_nodes_visited()
    }

    /// Deterministic total of values popped by deep boundary scans.
    pub fn deep_registration_nodes_visited(&self) -> u64 {
        self.collector.deep_registration_nodes_visited()
    }

    /// How many garbage-task evictable checks nursery sweeps ran.
    pub fn nursery_evictable_evaluations(&self) -> u64 {
        self.collector.nursery_evictable_evaluations()
    }

    /// Deterministic work units spent inside nursery_task_evictable checks.
    pub fn nursery_evictable_owner_steps(&self) -> u64 {
        self.collector.nursery_evictable_owner_steps()
    }

    /// Number of tasks whose runtime is still registered.
    pub fn live_task_count(&mut self) -> usize {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.live_task_count(&mut world)
    }

    /// Alias naming the unified scoped sweep counter (cells + tasks).
    pub fn scoped_sweep_count(&self) -> u64 {
        self.collector.scoped_sweep_count()
    }

    fn maybe_collect_scoped_cycles(&mut self) {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.maybe_collect_scoped_cycles(&mut world);
    }

    /// Collection safepoint (SPEC 10.7).
    pub(crate) fn scoped_cycle_safepoint(&mut self) {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.scoped_cycle_safepoint(&mut world);
    }

    /// Safepoint hook after host/native operation returns.
    pub(crate) fn host_return_safepoint(&mut self) {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.host_return_safepoint(&mut world);
    }

    /// Run the scoped cycle collector now and return unreachable cells reclaimed.
    pub fn collect_cell_cycles(&mut self) -> usize {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.collect_cell_cycles(&mut world)
    }

    /// Unified scoped sweep: returns cells + user tasks reclaimed.
    pub fn collect_scoped_cycles(&mut self) -> usize {
        let Interpreter { collector, tasks, ready_queue, current_task, host_async_driver, .. } = self;
        let mut world = collector::SweepWorld {
            tasks,
            ready_queue,
            current_task: *current_task,
            host_async_driver,
        };
        collector.collect_scoped_cycles(&mut world)
    }














    pub fn set_project_root(&mut self, root: PathBuf) {
        self.loader.set_project_root(root)
    }

    pub fn set_project_root_override(&mut self, root: Option<PathBuf>) {
        self.loader.set_project_root_override(root)
    }

    pub fn project_root(&self) -> &Path {
        self.loader.project_root()
    }

    /// Enable or disable dynamic native plugin loading (SPEC 10.8).
    /// Disabled by default for embedded interpreters.
    pub fn set_dynamic_plugin_loading(&mut self, enabled: bool) {
        self.loader.set_dynamic_plugin_loading(enabled);
    }

    pub fn dynamic_plugin_loading(&self) -> bool {
        self.loader.dynamic_plugins
    }

    /// Replace the ordered plugin search directories. Relative entries
    /// resolve against the interpreter's project root.
    pub fn set_plugin_search_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.loader.set_plugin_search_dirs(dirs);
    }

    pub fn add_plugin_search_dir(&mut self, dir: PathBuf) {
        self.loader.add_plugin_search_dir(dir);
    }

    pub fn plugin_search_dirs(&self) -> &[PathBuf] {
        &self.loader.plugin_search_dirs
    }

    /// This interpreter's unique identity. Values materialized for this
    /// interpreter (native functions, callbacks) are bound to it.
    pub fn interpreter_id(&self) -> u64 { self.id }

    /// Replace the standard I/O handles used by 'print', 'input', and
    /// standard-library I/O (SPEC 10.6). The default is the process
    /// stdin/stdout.
    pub fn set_stdio(&mut self, stdio: Box<dyn ScriptStdio>) {
        self.stdio = StdioHandle::Local(stdio);
    }

    /// Register a native module descriptor (SPEC 10.2/10.6).
    pub fn register_native_module(&mut self, module: NativeModule) -> Result<(), String> {
        self.loader.register_native_module(module)
    }

    fn resolve_module_identity(&self, identity: &str) -> Option<usize> {
        self.loader.resolve_module_identity(identity)
    }

    fn env_bound_function(&self, module_id: usize, name: &str, proto_id: usize) -> Option<Value> {
        self.loader.env_bound_function(module_id, name, proto_id)
    }

    /// Register a bundled native-module descriptor under the reserved std namespace.
    pub fn register_bundled_module(&mut self, module: NativeModule) -> Result<(), String> {
        self.loader.register_bundled_module(module)
    }

    /// Register every bundled native module descriptor.
    pub fn register_bundled_modules(&mut self) -> Result<(), String> {
        self.loader.register_bundled_modules()
    }

    fn module_export_value(&self, mv: &ModuleVal, name: &str, line: usize) -> IResult<Value> {
        self.loader.module_export_value(mv, name, line, self.id)
    }

    fn namespace_value(&self, module_id: usize) -> Value {
        self.loader.namespace_value(module_id, self.id)
    }

    fn freeze_exports(&mut self, module_id: usize) {
        self.loader.freeze_exports(module_id)
    }

    fn bind_import_decl(&mut self, importer_id: usize, decl: &ImportDeclInfo) -> IResult<()> {
        self.loader.bind_import_decl(importer_id, decl, self.id)
    }

    fn evict_uninitialized_from_module_cache(&mut self, candidate_ids: &[usize]) {
        self.loader.evict_uninitialized_from_module_cache(candidate_ids)
    }



    // Mutating-method classification lives on the interned MethodId
    // (core ops, #144): id.is_receiver_mutating(receiver) is the
    // receiver-dependent table and id.flags() carries the
    // receiver-independent MUTATING_NAME set, so the VM never
    // re-matches method name strings per call.






















}







/// Empty a garbage task runtime: drop suspended/unstarted frames, the
/// unstarted frame in `kind`, cached outcomes and module-init state,
/// and waiter/child bookkeeping. The registry entry is removed by the
/// caller, releasing the runtime (and its handle reference) entirely.
/// A runtime borrowed elsewhere (a running slice) is left alone; such
/// a task is a forced root and never reaches this path in practice.


/// Values held by one VM frame: registers (locals + temporaries), the
/// bound capture snapshot, pending try values, and the caught error.
















#[cfg(test)]
mod tests {
    use super::*;
    use super::loader::ImportKind;
    use levitas_core::value::Number;
    use levitas_core::RuntimeError;
    use levitas_syntax::{lexer, parser};

    fn run_source(source: &str) -> IResult<Option<Value>> {
        let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let mut interp = Interpreter::new();
        interp.run_repl(&stmts)
    }


    #[cfg(feature = "vm-counters")]
    #[test]
    fn vm_counters_track_steps_and_are_deterministic() {
        let source = "function add_one(x) { return x + 1 }\ntotal = 0\nfor i in range(8) { total = add_one(total) }\ntotal";
        let tokens = lexer::lex(source).unwrap();
        let stmts = parser::parse(tokens).unwrap();
        let mut first = Interpreter::new();
        first.run_repl(&stmts).unwrap();
        let first_counts = first.vm_counters().clone();
        assert!(first_counts.steps > 0);
        assert_eq!(
            first_counts.steps,
            first_counts.opcodes.iter().sum::<u64>()
        );
        assert!(first_counts.opcodes[vm::bytecode::OP_LOOP_JUMP as usize] > 0);
        assert!(first_counts.calls > 0);

        let mut second = Interpreter::new();
        second.run_repl(&stmts).unwrap();
        let second_counts = second.vm_counters();
        assert_eq!(first_counts.steps, second_counts.steps);
        assert_eq!(first_counts.opcodes, second_counts.opcodes);
        assert_eq!(first_counts.calls, second_counts.calls);
        assert_eq!(first_counts.method_calls, second_counts.method_calls);
        assert_eq!(first_counts.awaits, second_counts.awaits);

        second.reset_vm_counters();
        assert_eq!(second.vm_counters().steps, 0);
    }

    fn ok_value(source: &str) -> Value {
        run_source(source).unwrap().expect("expected a trailing value")
    }
    fn repr_of(source: &str) -> String { ok_value(source).repr() }
    fn err_contains(source: &str, needle: &str) {
        let err = run_source(source).unwrap_err();
        assert!(err.msg().contains(needle), "expected {:?} in {:?}", needle, err.msg());
    }

    fn run_value(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing expression value")
    }

    fn assert_number(source: &str, expected: f64) {
        match run_value(source) {
            Value::Number(n) => assert_eq!(n, Number::Float(expected)),
            other => panic!("expected number {}, got {}", expected, other.repr()),
        }
    }

    fn assert_bool(source: &str, expected: bool) {
        match run_value(source) {
            Value::Bool(b) => assert_eq!(b, expected),
            other => panic!("expected bool {}, got {}", expected, other.repr()),
        }
    }

    fn assert_repr(source: &str, expected: &str) {
        assert_eq!(run_value(source).repr(), expected);
    }

    fn assert_error(source: &str, expected: &str) {
        let e = run_source(source).unwrap_err();
        assert!(e.msg().contains(expected), "expected error containing {:?}, got {:?}", expected, e.msg());
    }

    #[test]
    fn async_functions_and_top_level_await_run() {
        assert_eq!(ok_value("async function f() { return 1 }\nawait f()").repr(), "1");
        assert_eq!(ok_value("x = async () => 2\nawait x()").repr(), "2");
        // Synchronous programs are unaffected.
        assert_eq!(ok_value("function f() { return 1 }\nf()").repr(), "1");
    }

    #[test]
    fn caller_locals_are_not_visible_in_callee() {
        let err = run_source(
            "function helper() { return x }\nfunction outer() {\n  x = 41\n  return helper()\n}\nouter()",
        )
        .unwrap_err();
        assert!(err.msg().contains("undefined variable 'x'"), "{}", err.msg());
    }

    #[test]
    fn closure_does_not_capture_caller_locals() {
        let err = run_source(
            "function make() { return () => x }\nfunction caller() {\n  x = 7\n  return make()()\n}\ncaller()",
        )
        .unwrap_err();
        assert!(err.msg().contains("undefined variable 'x'"), "{}", err.msg());
    }

    #[test]
    fn lexical_closure_capture_still_works() {
        let value = run_source(
            "function make() {\n  n = 10\n  return (d) => n + d\n}\nmake()(5)",
        )
        .unwrap()
        .expect("value");
        assert!(matches!(value, Value::Number(Number::Int(15))), "{}", value.repr());
    }

    #[test]
    fn globals_are_visible_inside_functions() {
        let value = run_source("g = 3\nfunction f() { return g }\nf()").unwrap().expect("value");
        assert!(matches!(value, Value::Number(Number::Int(3))), "{}", value.repr());
    }


    #[test]
    fn record_declaration_and_construction() {
        let src = "record Point { x, y, }\np = Point { y: 2, x: 1 }\n";
        assert_eq!(repr_of(&format!("{src}p")), "Point { x: 1, y: 2 }");
        assert_eq!(repr_of(&format!("{src}type(p)")), "\"Point\"");
        assert_eq!(repr_of(&format!("{src}p.x")), "1");
        assert_eq!(repr_of(&format!("{src}string(p)")), "\"Point { x: 1, y: 2 }\"");
        assert_eq!(
            repr_of("record Point { x, y }\nPoint { y: 2, x: none }"),
            "Point { x: none, y: 2 }"
        );
        assert_eq!(
            repr_of("record Point { x, y }\nPoint { x: 1, y: 2, }"),
            "Point { x: 1, y: 2 }"
        );
    }


    #[test]
    fn record_declaration_and_literal_across_lines() {
        assert_eq!(
            repr_of("record Point {\n    x,\n    y\n}\np = Point {\n    x: 1,\n    y: 2\n}\np"),
            "Point { x: 1, y: 2 }"
        );
    }

    #[test]
    fn zero_field_record() {
        let src = "record Empty {}\ne = Empty {}";
        assert_eq!(repr_of(&format!("{src}\ne")), "Empty {}");
        assert_eq!(repr_of(&format!("{src}\ntype(e)")), "\"Empty\"");
        assert_eq!(repr_of(&format!("{src}\nboolean(e)")), "true");
        assert_eq!(repr_of(&format!("{src}\ne == Empty {{}}")), "true");
    }

    #[test]
    fn record_declaration_errors() {
        err_contains("record Point { x, x }", "duplicate field 'x' in record Point");
        err_contains("record Point { x, y, x }", "duplicate field 'x' in record Point");
        err_contains(
            "function f() { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "if true { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "while true { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "function f() {\n  if true {\n    record P { x }\n  }\n}",
            "record declarations are only allowed at the top level",
        );
    }

    #[test]
    fn construction_field_errors() {
        err_contains(
            "record Point { x, y }\np = Point { x: 1 }",
            "missing field 'y' for record Point",
        );
        err_contains(
            "record Point { x, y }\np = Point { x: 1, y: 2, z: 3 }",
            "record Point has no field 'z'",
        );
        err_contains(
            "record Point { x, y }\np = Point { x: 1, x: 2, y: 3 }",
            "duplicate field 'x' in record Point",
        );
        err_contains(
            "record Point { x }\np = Point {}",
            "missing field 'x' for record Point",
        );
    }

    #[test]
    fn construction_evaluation_order_and_head_alias() {
        let base = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x, y }\n";
        assert_eq!(repr_of(&format!("{base}p = Point {{ y: track(2), x: track(1) }}\nlog")), "[2, 1]");
        assert_eq!(
            repr_of(&format!("{base}p = Point {{ y: track(2), x: track(1) }}\np")),
            "Point { x: 1, y: 2 }"
        );
        err_contains("record Point { x }\np = Missing { x: missing_var }", "undefined variable 'Missing'");
        assert_eq!(
            repr_of("record Point { x }\nAlias = Point\nAlias { x: 9 }"),
            "Point { x: 9 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nholders = {\"Point\": Point}\nholders.Point { x: 3 }"),
            "Point { x: 3 }"
        );
    }

    #[test]
    fn construction_head_errors() {
        err_contains(
            "record Point { x }\np = Point.Circle { x: 1 }",
            "record type Point has no variants",
        );
        err_contains(
            "record Point { x }\nn = 42\np = n { x: 1 }",
            "cannot construct record from 42 (type number)",
        );
        err_contains(
            "record Point { x }\ns = \"hi\"\np = s { x: 1 }",
            "cannot construct record from \"hi\" (type string)",
        );
        err_contains(
            "record Point { x }\np = Point { x: 1 }\nq = p { x: 2 }",
            "cannot construct record from Point { x: 1 } (type Point)",
        );
    }

    #[test]
    fn record_type_value_semantics() {
        let src = "record Point { x }\n";
        assert_eq!(repr_of(&format!("{src}type(Point)")), "\"type\"");
        assert_eq!(repr_of(&format!("{src}string(Point)")), "\"<record Point>\"");
        assert_eq!(repr_of(&format!("{src}Point")), "<record Point>");
        assert_eq!(repr_of(&format!("{src}Point == Point")), "true");
        assert_eq!(repr_of(&format!("{src}Point == Point.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}boolean(Point)")), "true");
        err_contains(&format!("{src}Point.foo()"), "type has no method 'foo'");
        err_contains(&format!("{src}y = Point.foo"), "type has no attribute 'foo' (methods must be called)");
        err_contains(&format!("{src}Point()"), "cannot call value of type type (<record Point>)");
    }

    #[test]
    fn record_type_redeclaration_and_reassignment() {
        let src = "record Point { x }\nold_type = Point\nold_val = Point { x: 1 }\nrecord Point { x }\n";
        assert_eq!(repr_of(&format!("{src}old_type == Point")), "false");
        assert_eq!(repr_of(&format!("{src}old_type == old_type.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}old_val == Point {{ x: 1 }}")), "false");
        assert_eq!(repr_of(&format!("{src}old_val == old_val.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}old_val")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src}type(old_val)")), "\"Point\"");
        let src2 = "record Point { x }\np = Point { x: 1 }\nPoint = 42\n";
        assert_eq!(repr_of(&format!("{src2}type(Point)")), "\"number\"");
        assert_eq!(repr_of(&format!("{src2}p")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src2}type(p)")), "\"Point\"");
    }

    #[test]
    fn field_read_and_unknown_field() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\n";
        assert_eq!(repr_of(&format!("{src}p.x")), "1");
        err_contains(&format!("{src}p.z"), "record Point has no field 'z'");
        err_contains(&format!("{src}p.z = 3"), "record Point has no field 'z'");
        err_contains(&format!("{src}p.z += 3"), "record Point has no field 'z'");
        err_contains("record Inner { v }\nrecord Outer { pos }\no = Outer { pos: Inner { v: 1 } }\no.pos.z = 2", "record Inner has no field 'z'");
    }

    #[test]
    fn record_field_lookup_small_large_and_nested_149() {
        // Small record (linear lookup): reads, writes, compound.
        assert_eq!(repr_of("record Point { x, y }\np = Point { x: 1, y: 2 }\np.x = 10\np.y += 5\n[p.x, p.y]"), "[10, 7]");
        // Just above the linear limit (cheap-hash lookup):
        // first, middle, and last fields read and written.
        assert_eq!(repr_of("record Five { a, b, c, d, e }\nf = Five { a: 1, b: 2, c: 3, d: 4, e: 5 }\nf.a = 100\nf.e += 1\n[f.a, f.e, f.c]"), "[100, 6, 3]");
        // 8-field record nested in a small outer record: writes
        // through the nested path copy-on-write, so the aliased
        // flat record keeps its original values.
        let wide = "record Wide { f0, f1, f2, f3, f4, f5, f6, f7 }\n";
        let wide_vals = "Wide { f0: 0, f1: 1, f2: 2, f3: 3, f4: 4, f5: 5, f6: 6, f7: 7 }";
        assert_eq!(repr_of(&format!("{wide}record Outer {{ inner }}\nw = {wide_vals}\no = Outer {{ inner: w }}\no.inner.f0 = 100\no.inner.f7 += 1\n[w.f0, o.inner.f0, o.inner.f7]")), "[0, 100, 8]");
        // Missing fields: exact message on read, write, and
        // compound-assign, for linear and hashed sizes alike.
        err_contains("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z", "record Point has no field 'z'");
        err_contains("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z = 3", "record Point has no field 'z'");
        err_contains("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z += 3", "record Point has no field 'z'");
        err_contains(&format!("{wide}w = {wide_vals}\nw.f8"), "record Wide has no field 'f8'");
        err_contains(&format!("{wide}w = {wide_vals}\nw.f8 = 1"), "record Wide has no field 'f8'");
        err_contains(&format!("{wide}w = {wide_vals}\nw.f8 += 1"), "record Wide has no field 'f8'");
        // Nested missing fields keep the inner type name.
        err_contains(&format!("{wide}record Outer {{ inner }}\no = Outer {{ inner: {wide_vals} }}\no.inner.nope = 1"), "record Wide has no field 'nope'");
        err_contains(&format!("{wide}record Outer {{ inner }}\no = Outer {{ inner: {wide_vals} }}\nx = o.inner.nope"), "record Wide has no field 'nope'");
        // Kind, message, and line are exact for a hashed-path
        // write (line 3) and a linear-path read (line 3).
        let e = run_source(&format!("{wide}w = {wide_vals}\nw.f8 = 1")).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("key", "record Wide has no field 'f8'", 3));
        let e = run_source("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z").unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("key", "record Point has no field 'z'", 3));
    }

    #[test]
    fn record_method_restrictions_and_callable_field() {
        let src = "record R { cb, val }\nfunction inc(x) { return x + 1 }\nr = R { cb: inc, val: 41 }\n";
        assert_eq!(repr_of(&format!("{src}result = (r.cb)(r.val)\nresult")), "42");
        assert_eq!(repr_of(&format!("{src}f = r.cb\nf(41)")), "42");
        assert_eq!(repr_of(&format!("{src}r.copy().val")), "41");
        err_contains(&format!("{src}r.cb(41)"), "R has no method 'cb'");
        err_contains(&format!("{src}r.length()"), "R has no method 'length'");
        err_contains(&format!("{src}r.anything(1)"), "R has no method 'anything'");
    }


    #[test]
    fn parenthesized_mutating_receivers_discard_mutation() {
        // SPEC 7.1: a mutating COW method whose receiver is a parenthesized
        // expression (not a place) is applied to a temporary: the return
        // value is kept, the mutation is discarded.
        assert_eq!(repr_of("xs = [1]; (xs).append(2); xs"), "[1]");
        assert_eq!(repr_of("xs = [1]; xs.append(2); xs"), "[1, 2]");
        assert_eq!(repr_of("xs = [1, 2]; result = (xs).pop(); result"), "2");
        assert_eq!(repr_of("xs = [1, 2]; (xs).pop(); xs"), "[1, 2]");
        assert_eq!(repr_of("xs = [2, 1]; (xs).sort(); xs"), "[2, 1]");
        // Nested place-shaped receiver: (b.items) is parenthesized, so the
        // append/pop lands on a temporary list, not on b.items.
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; (b.items).append(2); b"), "Box { items: [1] }");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; result = (b.items).pop(); result"), "1");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; (b.items).pop(); b"), "Box { items: [1] }");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; b.items.append(2); b"), "Box { items: [1, 2] }");
    }



    #[test]
    fn records_with_exact_numbers_and_paren_dispatch() {
        // Exact integer fields keep full i64 precision (SPEC 4.1/4.4).
        assert_eq!(repr_of("record Point { x }\nPoint { x: 9007199254740993 }"), "Point { x: 9007199254740993 }");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 9007199254740993 }\np.x + 1"), "9007199254740994");
        assert_eq!(repr_of("record Point { x }\nPoint { x: 9007199254740993 } == Point { x: 9007199254740992.0 }"), "false");
        // Whole-number floats equal the corresponding integers, including
        // as record fields and as record map keys.
        assert_eq!(repr_of("record Point { x }\nPoint { x: 1 } == Point { x: 1.0 }"), "true");
        assert_eq!(repr_of("record Point { x }\nm = {Point { x: 1 }: \"intkey\"}\nm[Point { x: 1.0 }]"), "\"intkey\"");
        // Bitwise operators work on exact integer fields.
        assert_eq!(repr_of("record Point { x }\nPoint { x: 12 }.x & 10"), "8");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n~p.x"), "-13");
        // Checked exact overflow inside a record place assignment.
        assert_eq!(
            repr_of("record Point { x }\ntry { q = Point { x: 9223372036854775807 }\n q.x += 1 } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"value\", \"integer overflow\"]"
        );
        // Parenthesized record reads and copies dispatch normally.
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n(p).x"), "12");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n(p.copy()).x"), "12");
        assert_eq!(repr_of("record Point { x }\n(Point { x: 5 }).x"), "5");
        // Mutating a captured record field list through a closure is
        // rejected as a captured binding (kind immutable, SPEC 6.4/7.1),
        // while read-only methods on captured records still work.
        assert_eq!(
            repr_of("record Box { items }\nfunction make(b) { return () => b.items.append(1) }\ntry { make(Box { items: [] })() } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"immutable\", \"cannot mutate captured binding 'b' (captured by value; use a cell)\"]"
        );
        assert_eq!(
            repr_of("record Box { items }\nfunction make(b) { return () => b.items.length() }\nmake(Box { items: [1, 2] })()"),
            "2"
        );
    }

    #[test]
    fn records_with_defaults_and_kwargs() {
        // A record-typed default is constructed fresh at call time on every
        // call (never cached/shared): mutating one call's default record
        // does not leak into the next call.
        let fresh = "record Point { x }\nfunction f(p = Point { x: 1 }) { p.x += 1\n return p }\na = f()\nb = f()\na.x = 99\nresult = [a, b]\nresult";
        assert_eq!(repr_of(fresh), "[Point { x: 99 }, Point { x: 2 }]");
        // The default is not evaluated at definition time, and is evaluated
        // once per call that omits the argument.
        let base = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\nfunction g(p = Point { x: track(7) }) { return p.x }\n";
        assert_eq!(repr_of(&format!("{base}log")), "[]");
        assert_eq!(repr_of(&format!("{base}g()\ng()\nlog")), "[7, 7]");
        // A default may read an earlier parameter holding a record.
        assert_eq!(
            repr_of("record Point { x, y }\nfunction h(p, q = Point { x: p.x + 1, y: 0 }) { return q }\nh(Point { x: 4, y: 9 })"),
            "Point { x: 5, y: 0 }"
        );
        // Records pass positionally and by keyword, in any keyword order.
        let kw = "record Point { x, y }\nfunction make(p, q = Point { x: 0, y: 0 }) { return q }\n";
        assert_eq!(repr_of(&format!("{kw}make(Point {{ x: 1, y: 2 }})")), "Point { x: 0, y: 0 }");
        assert_eq!(repr_of(&format!("{kw}make(Point {{ x: 1, y: 2 }}, q = Point {{ x: 3, y: 4 }})")), "Point { x: 3, y: 4 }");
        assert_eq!(repr_of(&format!("{kw}make(q = Point {{ x: 5, y: 6 }}, p = Point {{ x: 1, y: 2 }})")), "Point { x: 5, y: 6 }");
        err_contains(&format!("{kw}make(p = Point {{ x: 1, y: 2 }}, z = 1)"), "unexpected keyword argument 'z'");
        // Argument evaluation order: positional first, then the keyword
        // value, whose record construction initializers run left-to-right.
        let order = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x, y }\nfunction take(a, q) { return q }\ntake(track(1), q = Point { x: track(2), y: track(3) })\nlog";
        assert_eq!(repr_of(order), "[1, 2, 3]");
        // An arrow default may construct a record; captured records work as defaults.
        assert_eq!(repr_of("record Point { x }\ng = (p = Point { x: 3 }) => p.x\ng()"), "3");
        assert_eq!(repr_of("record Point { x }\nfunction make(p) { return (q = p) => q.x }\nmake(Point { x: 9 })()"), "9");
        // Method calls reject keywords (after receiver resolution, before
        // dispatch); positional calls on records still report no method.
        let rec = "record Point { x }\np = Point { x: 1 }\n";
        err_contains(&format!("{rec}p.copy(v = 1)"), "copy() does not accept keyword arguments");
        err_contains(&format!("{rec}p.foo(v = 1)"), "foo() does not accept keyword arguments");
        err_contains(&format!("{rec}p.foo(1)"), "Point has no method 'foo'");
        // Method arguments evaluate before the receiver is read: the
        // track() side effect happens even though reading p.z then fails.
        assert_eq!(
            repr_of("log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\np = Point { x: 1 }\ntry { p.z.copy(track(7)) } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"key\", \"record Point has no field 'z'\"]"
        );
        assert_eq!(
            repr_of("log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\np = Point { x: 1 }\ntry { p.z.copy(track(7)) } catch e { result = log }\nresult"),
            "[7]"
        );
    }

    #[test]
    fn records_in_try_catch_elif_and_fstrings() {
        // Record construction errors are catchable with stable kinds.
        assert_eq!(
            repr_of("record Point { x, y }\ntry { p = Point { x: 1 } } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"value\", \"missing field 'y' for record Point\"]"
        );
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\ntry { q = p.z } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"key\", \"record Point has no field 'z'\"]"
        );
        assert_eq!(
            repr_of("record Point { x }\nn = 42\ntry { q = n { x: 1 } } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"type\", \"cannot construct record from 42 (type number)\"]"
        );
        // finally runs after a caught record error.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\nresult = 0\ntry { q = p.z } catch e { result = 1 } finally { result += 10 }\nresult"),
            "11"
        );
        // elif chains (statement and expression) over record conditions.
        assert_eq!(
            repr_of("record Point { ok }\nresult = 0\nif (Point { ok: false }).ok { result = 1 } elif (Point { ok: true }).ok { result = 2 } else { result = 3 }\nresult"),
            "2"
        );
        assert_eq!(
            repr_of("record Point { ok }\nv = if (Point { ok: false }).ok { 1 } elif (Point { ok: true }).ok { 2 } else { 3 }\nv"),
            "2"
        );
        // Formatted strings interpolate records and record types by Display,
        // and construction literals work inside interpolations.
        let displayed = ok_value("record Point { x, y }\np = Point { x: 1, y: 2 }\nf\"p={p} type={Point} x={p.x}\"");
        match &displayed {
            Value::Str(s) => assert_eq!(&**s, "p=Point { x: 1, y: 2 } type=<record Point> x=1"),
            other => panic!("expected string, got {}", other.repr()),
        }
        let built = ok_value("record Point { x, y }\nf\"{Point { x: 7, y: 8 } }\"");
        match &built {
            Value::Str(s) => assert_eq!(&**s, "Point { x: 7, y: 8 }"),
            other => panic!("expected string, got {}", other.repr()),
        }
        // Comparisons remain non-associative; parenthesized grouping works.
        err_contains(
            "record Point { x }\np = Point { x: 1 }\nq = Point { x: 1 }\np == q == true",
            "comparison operators cannot be chained",
        );
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\nq = Point { x: 1 }\nresult = (p == q) == true\nresult"),
            "true"
        );
    }

    #[test]
    fn method_extraction_is_an_error_for_other_types() {
        err_contains("y = \"hi\".upper", "string has no attribute 'upper' (methods must be called)");
        err_contains("xs = [1]\ny = xs.append", "list has no attribute 'append' (methods must be called)");
        err_contains("y = (1).foo", "number has no attribute 'foo' (methods must be called)");
        err_contains("y = true.foo", "bool has no attribute 'foo' (methods must be called)");
        err_contains("y = none.foo", "none has no attribute 'foo' (methods must be called)");
        assert_eq!(repr_of("m = {\"a\": 1}\nm.a"), "1");
    }

    #[test]
    fn record_cow_simple_and_compound() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\nq = p\nq.x = 99\nq.y += 1\n";
        assert_eq!(repr_of(&format!("{src}p")), "Point { x: 1, y: 2 }");
        assert_eq!(repr_of(&format!("{src}q")), "Point { x: 99, y: 3 }");
        assert_eq!(repr_of(&format!("{src}result = [p, q]\nresult")), "[Point { x: 1, y: 2 }, Point { x: 99, y: 3 }]");
        assert_eq!(repr_of(&format!("{src}p.copy() == p")), "true");
    }

    #[test]
    fn record_cow_nested_and_list_fields() {
        let src = "record Inner { v }\nrecord Outer { pos, items }\ninner = Inner { v: 1 }\no1 = Outer { pos: inner, items: [10, 20] }\no2 = o1\no2.pos.v = 99\no2.items[0] = 77\no2.items.append(30)\no2.pos.v += 1\n";
        assert_eq!(repr_of(&format!("{src}o1")), "Outer { pos: Inner { v: 1 }, items: [10, 20] }");
        assert_eq!(repr_of(&format!("{src}o2")), "Outer { pos: Inner { v: 100 }, items: [77, 20, 30] }");
        assert_eq!(repr_of(&format!("{src}inner")), "Inner { v: 1 }");
        let src2 = "record Inner { v }\nrecord Outer { pos }\no = Outer { pos: Inner { v: 1 } }\narr = [o]\narr2 = arr.copy()\narr[0].pos.v = 55\n";
        assert_eq!(repr_of(&format!("{src2}arr")), "[Outer { pos: Inner { v: 55 } }]");
        assert_eq!(repr_of(&format!("{src2}arr2")), "[Outer { pos: Inner { v: 1 } }]");
        assert_eq!(repr_of(&format!("{src2}o")), "Outer { pos: Inner { v: 1 } }");
        let src3 = "record Box { items }\na = Box { items: [3, 1, 2] }\nb = a\na.items.sort()\n";
        assert_eq!(repr_of(&format!("{src3}a")), "Box { items: [1, 2, 3] }");
        assert_eq!(repr_of(&format!("{src3}b")), "Box { items: [3, 1, 2] }");
    }

    #[test]
    fn record_mutation_through_function_and_global() {
        let src = "record Point { x }\nfunction bump(p) { p.x += 10\n return p }\norig = Point { x: 1 }\nchanged = bump(orig)\n";
        assert_eq!(repr_of(&format!("{src}orig")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src}changed")), "Point { x: 11 }");
        let src2 = "record Box { items }\ng = Box { items: [] }\nfunction add() { g.items.append(5) }\nadd()\n";
        assert_eq!(repr_of(&format!("{src2}g")), "Box { items: [5] }");
        let src3 = "record Point { x }\nfunction make(v) { p = Point { x: v }\n return () => p.x }\n";
        assert_eq!(repr_of(&format!("{src3}make(7)()")), "7");
    }

    #[test]
    fn record_equality() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\n";
        assert_eq!(repr_of(&format!("{src}p == Point {{ y: 2, x: 1 }}")), "true");
        assert_eq!(repr_of(&format!("{src}p != Point {{ x: 1, y: 3 }}")), "true");
        assert_eq!(repr_of(&format!("{src}p == {{\"x\": 1, \"y\": 2}}")), "false");
        assert_eq!(repr_of(&format!("{src}p == [1, 2]")), "false");
        assert_eq!(repr_of(&format!("{src}p == \"x\"")), "false");
        assert_eq!(
            repr_of("record A { x }\nrecord B { x }\nA { x: 1 } == B { x: 1 }"),
            "false"
        );
        assert_eq!(
            repr_of("record Inner { v }\nrecord Outer { pos }\nOuter { pos: Inner { v: 1 } } == Outer { pos: Inner { v: 1 } }"),
            "true"
        );
    }

    #[test]
    fn record_and_type_map_keys() {
        let src = "record Point { x, y }\nm = {}\nm[Point { x: 1, y: 2 }] = \"a\"\n";
        assert_eq!(repr_of(&format!("{src}m[Point {{ y: 2, x: 1 }}]")), "\"a\"");
        assert_eq!(repr_of(&format!("{src}m.get(Point {{ x: 9, y: 9 }}, \"missing\")")), "\"missing\"");
        assert_eq!(repr_of(&format!("{src}Point {{ x: 1, y: 2 }} in m")), "true");
        assert_eq!(repr_of(&format!("{src}Point {{ x: 9, y: 9 }} in m")), "false");
        assert_eq!(
            repr_of("record Point { x }\nlit = {Point { x: 1 }: \"lit\"}\nlit[Point { x: 1 }]"),
            "\"lit\""
        );
        let src2 = "record Point { x }\nm = {}\nm[Point] = \"typekey\"\n";
        assert_eq!(repr_of(&format!("{src2}m[Point.copy()]")), "\"typekey\"");
        assert_eq!(repr_of(&format!("{src2}Point in m")), "true");
        let src3 = "record Point { x }\nm = {Point { x: 1 }: \"a\", Point { x: 2 }: \"b\", Point { x: 1 }: \"c\"}\n";
        assert_eq!(repr_of(&format!("{src3}result = [m[Point {{ x: 1 }}], length(m)]\nresult")), "[\"c\", 2]");
        err_contains(
            "record Point { x }\nold = Point\nrecord Point { x }\nm = {old { x: 1 }: \"a\"}\nm[Point { x: 1 }]",
            "key not found:",
        );
    }

    #[test]
    fn nan_record_map_keys_rejected() {
        err_contains(
            "record Point { x, y }\nm = {Point { x: float(\"NaN\"), y: 1 }: 1}",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nm[Point { x: [float(\"NaN\")] }] = 1",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.get(rec)",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nrec in m",
            "cannot use NaN as a map key",
        );
        err_contains(
            "m = {}\nm[float(\"NaN\")] = 1",
            "cannot use NaN as a map key",
        );
        err_contains("record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.set(rec, 1)", "cannot use NaN as a map key");
        err_contains("record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.contains(rec)", "cannot use NaN as a map key");
        assert_eq!(repr_of("record Point { x }\nPoint { x: float(\"NaN\") }"), "Point { x: NaN }");
    }

    #[test]
    fn record_display_repr_and_truthiness() {
        let src = "record Inner { s }\nrecord Outer { inner, xs }\no = Outer { xs: [Inner { s: \"a\" }], inner: Inner { s: \"b\" }}\n";
        assert_eq!(repr_of(&format!("{src}o")), "Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }");
        let displayed = ok_value(&format!("{src}string(o)"));
        match &displayed {
            Value::Str(s) => assert_eq!(&**s, "Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }"),
            other => panic!("expected string, got {}", other.repr()),
        }
        assert_eq!(repr_of(&format!("{src}result = [o]\nresult")), "[Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }]");
        assert_eq!(repr_of(&format!("{src}boolean(o)")), "true");
        assert_eq!(repr_of(&format!("{src}result = if o {{ 1 }} else {{ 2 }}\nresult")), "1");
        assert_eq!(repr_of("record User { name }\nUser { name: \"ada\" }"), "User { name: \"ada\" }");
    }

    #[test]
    fn record_restriction_errors() {
        let src = "record Point { x }\np = Point { x: 1 }\n";
        err_contains(&format!("{src}for i in p {{ print(i) }}"), "cannot iterate over Point");
        err_contains(&format!("{src}p[0]"), "cannot index Point { x: 1 } (type Point)");
        err_contains(&format!("{src}p[0:1]"), "cannot slice Point { x: 1 } (type Point)");
        err_contains(&format!("{src}length(p)"), "length() of Point { x: 1 } (type Point)");
        err_contains(&format!("{src}p < p"), "cannot compare Point and Point");
        err_contains(&format!("{src}p <= p"), "cannot compare Point and Point");
        err_contains(&format!("{src}min(p, p)"), "cannot compare Point and Point");
        err_contains(&format!("{src}max(p, p)"), "cannot compare Point and Point");
        err_contains(&format!("{src}enumerate(p)"), "enumerate() expects a list, string, map or bytes, got Point");
        err_contains(&format!("{src}p()"), "cannot call value of type Point (Point { x: 1 })");
        err_contains(&format!("{src}p[0] = 2"), "cannot assign index on Point { x: 1 } (type Point)");
        err_contains("record Point { x }\nlength(Point)", "length() of <record Point> (type type)");
        err_contains("record Point { x }\nfor i in Point { print(i) }", "cannot iterate over type");
        err_contains("record Point { x }\nPoint[0]", "cannot index <record Point> (type type)");
        err_contains("record Point { x }\nPoint < Point", "cannot compare type and type");
    }

    #[test]
    fn construction_block_header_positions() {
        let src = "record Point { ok, x }\nresult = 0\nif (Point { ok: true, x: 1 }).ok { result = 1 }\n";
        assert_eq!(repr_of(&format!("{src}result")), "1");
        assert_eq!(
            repr_of("record Point { ok }\nv = if (Point { ok: false }).ok { 10 } else { 20 }\nv"),
            "20"
        );
        let srcw = "record Point { ok, x }\ni = 0\nwhile (Point { ok: true, x: i }).x < 2 { i += 1 }\n";
        assert_eq!(repr_of(&format!("{srcw}i")), "2");
        assert_eq!(
            repr_of("record Outer { items }\ntotal = 0\nfor v in (Outer { items: [1, 2, 3] }).items { total += v }\ntotal"),
            "6"
        );
        err_contains(
            "record Point { ok }\nif Point { ok: true }.ok { print(1) }",
            "expected expression",
        );
        err_contains(
            "record Point { x }\nfor i in Point { x: 1 } { print(i) }",
            "expected expression",
        );
        err_contains(
            "record Point { x }\nwhile Point { x: 1 }.x { print(1) }",
            "expected expression",
        );
        // A variable at the end of a header condition is not mistaken
        // for a construction head: the brace opens the block.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 9 }\nq = Point { x: 9 }\nresult = 0\nif p == q { result = 1 }\nresult"),
            "1"
        );
        // Parenthesized on the right-hand side works; directly it does not.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 9 }\nresult = 0\nif p == (Point { x: 9 }) { result = 1 }\nresult"),
            "1"
        );
        err_contains(
            "record Point { x }\np = Point { x: 9 }\nif p == Point { x: 9 } { print(1) }",
            "expected expression",
        );
    }

    #[test]
    fn construction_in_various_contexts() {
        assert_eq!(
            repr_of("record Point { x, y }\nfunction make() { return Point { x: 1, y: 2 } }\nmake()"),
            "Point { x: 1, y: 2 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nfunction identity(v) { return v }\nidentity(Point { x: 5 }).x"),
            "5"
        );
        assert_eq!(
            repr_of("record Point { x }\nxs = [Point { x: 3 }]\nxs[0]"),
            "Point { x: 3 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nm = {\"p\": Point { x: 5 }}\nm.p"),
            "Point { x: 5 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nPoint { x: 1 }.x"),
            "1"
        );
        assert_eq!(
            repr_of("record Point { x }\nPoint { x: 1 }.copy()"),
            "Point { x: 1 }"
        );
    }

    #[test]
    fn map_dot_access_unchanged_with_records() {
        assert_eq!(
            repr_of("record Point { x }\nm = {\"fn\": Point { x: 9 }}\nm.fn.x"),
            "9"
        );
        assert_eq!(
            repr_of("function inc(x) { return x + 1 }\nm = {\"f\": inc}\ng = m.f\ng(41)"),
            "42"
        );
        err_contains(
            "function inc(x) { return x + 1 }\nm = {\"f\": inc}\nm.f(41)",
            "map has no method 'f'",
        );
        assert_eq!(
            repr_of("record Holder { m }\nh = Holder { m: {\"a\": 1} }\nh.m.a"),
            "1"
        );
        let src = "record Holder { m }\nh = Holder { m: {\"a\": 1} }\nh.m.a = 2\n";
        assert_eq!(repr_of(&format!("{src}h")), "Holder { m: {\"a\": 2} }");
    }

    fn eval_value(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }

    fn eval_repr(source: &str) -> String {
        eval_value(source).repr()
    }

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg().contains("cannot compare NaN"), "{}", err.msg());
    }

    fn eval_display(source: &str) -> String { format!("{}", eval_value(source)) }

    fn assert_display(source: &str, expected: &str) {
        assert_eq!(eval_display(source), expected, "source: {}", source);
    }

    fn assert_int(source: &str, expected: i64) {
        let v = eval_value(source);
        assert!(matches!(v, Value::Number(Number::Int(n)) if n == expected), "source {} got {}", source, v.repr());
    }

    fn assert_float(source: &str, expected: f64) {
        let v = eval_value(source);
        assert!(matches!(v, Value::Number(Number::Float(f)) if f == expected), "source {} got {}", source, v.repr());
    }

    #[test]
    fn number_literals_have_exact_subtypes() {
        assert_int("9223372036854775807", i64::MAX);
        assert_int("42", 42);
        assert_float("1.0", 1.0);
        assert_float(".5", 0.5);
        assert_float("1e3", 1000.0);
        assert_float("1e+3", 1000.0);
        assert_float("1e-2", 0.01);
        assert_display("type(1)", "number");
        assert_display("type(1.0)", "number");
        assert_error("9223372036854775808", "integer literal out of range");
        assert_error("99999999999999999999999999", "integer literal out of range");
        assert_error("-9223372036854775808", "integer literal out of range");
    }

    #[test]
    fn number_formatting() {
        for (src, expected) in [
            ("0.0", "0"), ("-0.0", "0"), ("4 / 2", "2"), ("string(1.0)", "1"),
            ("1.5", "1.5"), ("0.5 + 0.25", "0.75"), ("1e20", "100000000000000000000"),
            ("float(\"inf\")", "inf"), ("float(\"-inf\")", "-inf"), ("float(\"NaN\")", "NaN"),
            ("9223372036854775807", "9223372036854775807"),
            ("-9223372036854775807 - 1", "-9223372036854775808"),
        ] {
            assert_display(src, expected);
        }
        assert_float("4 / 2", 2.0);
    }

    #[test]
    fn exact_mixed_equality() {
        for (src, expected) in [
            ("9007199254740993 == 9007199254740992.0", "false"),
            ("9007199254740993 != 9007199254740992.0", "true"),
            ("9007199254740993 == 9007199254740993", "true"),
            ("1 == 1.0", "true"),
            ("1.0 == 1", "true"),
            ("-0.0 == 0", "true"),
            ("0.0 == -0.0", "true"),
            ("float(\"NaN\") == float(\"NaN\")", "false"),
            ("float(\"NaN\") != float(\"NaN\")", "true"),
            ("[9007199254740993] == [9007199254740992.0]", "false"),
            ("[1] == [1.0]", "true"),
            ("{1: \"a\"} == {1.0: \"a\"}", "true"),
            ("9223372036854775807 == 9223372036854775808.0", "false"),
            ("(-9223372036854775807 - 1) == -9223372036854775808.0", "true"),
            ("1 == 1.5", "false"),
        ] {
            assert_display(src, expected);

        }
    }

    #[test]
    fn exact_mixed_ordering_and_min_max() {
        for (src, expected) in [
            ("9007199254740993 > 9007199254740992.0", "true"),
            ("9007199254740993 < 9007199254740992.0", "false"),
            ("9007199254740993 <= 9007199254740992.0", "false"),
            ("9007199254740992.0 < 9007199254740993", "true"),
            ("1 < 1.5", "true"),
            ("-1 > -1.5", "true"),
            ("-1 < -1.5", "false"),
            ("1 <= 1.0", "true"),
            ("1 >= 1.0", "true"),
            ("9223372036854775807 < 9223372036854775808.0", "true"),
            ("max(9007199254740992.0, 9007199254740993)", "9007199254740993"),
            ("min(3, 1, 2)", "1"),
            ("max(\"a\", \"b\")", "b"),
        ] {
            assert_display(src, expected);
        }
        // Ties keep the earlier argument, preserving its subtype.
        assert_int("max(1, 1.0)", 1);
        assert_float("max(1.0, 1)", 1.0);
        assert_float("min(2.0, 2)", 2.0);
        assert_int("min(1, 2.5)", 1);
        assert_error("float(\"NaN\") < 1", "cannot compare NaN");
        assert_error("1 < float(\"NaN\")", "cannot compare NaN");
        assert_error("min(float(\"NaN\"), 1)", "cannot compare NaN");
        assert_error("1 < \"a\"", "cannot compare number and string");
        assert_error("\"a\" < 1", "cannot compare string and number");
        assert_error("min(1, \"a\")", "cannot compare");
        assert_error("min()", "min() expects at least 1 argument, got 0");
        assert_error("max()", "max() expects at least 1 argument, got 0");
    }

    #[test]
    fn map_keys_exact_across_subtypes() {
        assert_display("m = {1: \"a\"}\nm[1.0]", "a");
        assert_display("m = {1.0: \"a\"}\nm[1]", "a");
        assert_display("length({1: \"a\", 1.0: \"b\"})", "1");
        assert_display("{1: \"a\", 1.0: \"b\"}[1]", "b");
        assert_display("1.0 in {1: \"a\"}", "true");
        assert_display("9007199254740992.0 in {9007199254740993: \"a\"}", "false");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm[1.0] = \"c\"\nm"), "{1: \"c\", 2: \"b\"}");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm[1.0] = \"c\"\nm.keys()"), "[1, 2]");
        assert_display("m = {1: \"a\"}\nm.get(1.0)", "a");
        assert_display("m = {}\nm.get(1.0, \"d\")", "d");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm.set(1.0, \"c\")\nm"), "{1: \"c\", 2: \"b\"}");
        assert_display("m = {1: \"a\"}\nm.contains(1.0)", "true");
        assert_display("m = {1: \"a\"}\nm.has(1.0)", "true");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nx = m.pop(1.0); [x, m]"), "[\"a\", {2: \"b\"}]");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nx = m.remove(1.0); [x, m]"), "[\"a\", {2: \"b\"}]");
        assert_error("{9007199254740993: \"a\"}[9007199254740992.0]", "key not found");
        // NaN keys are rejected everywhere a key is used.
        assert_error("{float(\"NaN\"): 1}", "cannot use NaN as a map key");
        assert_error("{[float(\"NaN\")]: 1}", "cannot use NaN as a map key");
        assert_error("m = {}\nm[float(\"NaN\")] = 1", "cannot use NaN as a map key");
        assert_error("float(\"NaN\") in {1: 2}", "cannot use NaN as a map key");
        assert_error("m = {1: 2}\nm.get(float(\"NaN\"))", "cannot use NaN as a map key");
        assert_error("m = {1: 2}\nm.set(float(\"NaN\"), 3)", "cannot use NaN as a map key");
    }
    #[test]
    fn map_literal_large_construction_folds_and_preserves_order() {
        // OP_MAKE_MAP over a generated literal above the construction
        // threshold: the numeric duplicate (1, then 1.0) folds to one
        // entry at the first position with the last value, order is
        // first-occurrence, and lookups stay exact.
        let mut src = String::from("m = {1: \"a\"");
        for i in 0..512 {
            src.push_str(&format!(", \"k{i}\": {i}"));
        }
        src.push_str(", 1.0: \"b\"}\nks = m.keys()\n[length(m), m[1.0], m[\"k511\"], ks[0], ks[1], ks[512]]");
        assert_eq!(eval_repr(&src), "[513, \"b\", 511, 1, \"k0\", \"k511\"]");
        // A NaN key above the threshold is still rejected through
        // the VM map-literal path.
        let mut src = String::from("m = {");
        for i in 0..20 {
            if i > 0 {
                src.push_str(", ");
            }
            src.push_str(&format!("\"k{i}\": {i}"));
        }
        src.push_str(", float(\"NaN\"): 1}");
        assert_error(&src, "cannot use NaN as a map key");
    }

    #[test]
    fn checked_exact_arithmetic() {
        assert_int("9223372036854775807 - 1", 9223372036854775806);
        assert_display("9007199254740993 * 3", "27021597764222979");
        assert_int("2 ** 62", 4611686018427387904);
        assert_int("2 ** 10", 1024);
        assert_int("(-2) ** 3", -8);
        assert_int("0 ** 0", 1);
        assert_int("5 % 3", 2);
        assert_int("-5 % 3", -2);
        assert_int("5 % -3", 2);
        assert_display("5.5 % 2", "1.5");
        assert_int("x = -9223372036854775807 - 1\nx % -1", 0);
        assert_float("x = -9223372036854775807 - 1\nx / -1", 9223372036854775808.0);
        assert_float("5 / 2", 2.5);
        assert_float("2 ** -1", 0.5);
        assert_float("4 ** 0.5", 2.0);
        assert_float("2.0 ** 3", 8.0);
        assert_float("1 + 0.5", 1.5);
        assert_float("2 * 1.5", 3.0);
        assert_float("9223372036854775807 + 1.0", 9223372036854775808.0);
        assert_float("x = 4\nx /= 2\nx", 2.0);
        assert_int("x = 2\nx **= 10\nx", 1024);
        assert_error("9223372036854775807 + 1", "integer overflow");
        assert_error("9223372036854775807 * 2", "integer overflow");
        assert_error("4611686018427387904 * 2", "integer overflow");
        assert_error("(-9223372036854775807 - 1) - 1", "integer overflow");
        assert_error("x = -9223372036854775807 - 1; -x", "integer overflow");
        assert_error("x = 9223372036854775807\nx += 1", "integer overflow");
        assert_error("2 ** 63", "integer overflow");
        assert_error("10 ** 19", "integer overflow");
        assert_error("1 / 0", "division by zero");
        assert_error("1 / 0.0", "division by zero");
        assert_error("1 / -0.0", "division by zero");
        assert_error("5 % 0", "division by zero (in '%')");
        assert_error("5.5 % 0.0", "division by zero (in '%')");
    }

    #[test]
    fn arithmetic_type_errors() {
        assert_error("\"a\" + 1", "cannot add string and number");
        assert_error("1 + \"a\"", "cannot add number and string");
        assert_error("\"a\" * \"b\"", "cannot multiply string and string");
        assert_error("[1] * \"b\"", "cannot multiply list and string");
        assert_error("\"a\" - 1", "left operand must be a number, got string");
        assert_error("1 - \"a\"", "right operand must be a number, got string");
        assert_error("\"a\" / 2", "left operand must be a number, got string");
        assert_error("1 / \"a\"", "right operand must be a number, got string");
        assert_error("\"a\" ** 2", "left operand must be a number, got string");
        assert_error("1 ** \"a\"", "right operand must be a number, got string");
        assert_error("-\"a\"", "operand of '-' must be a number, got string");
        assert_error("-[1]", "operand of '-' must be a number, got list");
    }

    #[test]
    fn repetition_counts() {
        assert_display("\"ab\" * 3", "ababab");
        assert_display("3 * \"ab\"", "ababab");
        assert_eq!(eval_repr("[1, 2] * 2"), "[1, 2, 1, 2]");
        assert_display("\"a\" * 0", "");
        assert_display("\"a\" * -3", "");
        assert_eq!(eval_repr("[1] * 0"), "[]");
        assert_display("\"a\" * 2.0", "aa");
        assert_error("\"a\" * 2.5", "repeat count must be an integer");
        assert_int("length(\"a\" * 1000000)", 1000000);
        assert_error("\"a\" * 1000001", "repeat count is too large");
        assert_error("9223372036854775807 * \"a\"", "repeat count is too large");
    }

    #[test]
    fn integer_requirement_applications() {
        assert_int("[10, 20, 30][1.0]", 20);
        assert_display("\"abc\"[1.0]", "b");
        assert_int("[10, 20, 30].get(1.0)", 20);
        assert_int("l = [10, 20, 30]\nl.pop(1.0)", 20);
        assert_eq!(eval_repr("l = [1, 3]\nl.insert(1.0, 2)\nl"), "[1, 2, 3]");
        assert_eq!(eval_repr("[1, 2, 3, 4][1.0:3.0]"), "[2, 3]");
        assert_eq!(eval_repr("[1, 2, 3, 4, 5][::2.0]"), "[1, 3, 5]");
        assert_display("\"abcd\"[1.0:3.0]", "bc");
        assert_eq!(eval_repr("l = [1, 2]\nl[1.0] = 99\nl"), "[1, 99]");
        assert_eq!(eval_repr("[0, 1, 2][::9223372036854775807]"), "[0]");
        assert_eq!(eval_repr("s = -9223372036854775807 - 1; [0, 1, 2][::s]"), "[2]");
        assert_error("[1][1.5]", "index must be an integer");
        assert_error("[1][\"a\"]", "index must be a number, got string");
        assert_error("[1][9007199254740993]", "index out of bounds: 9007199254740993 (length 1)");
        assert_error("[1][9007199254740992.0]", "index out of bounds: 9007199254740992 (length 1)");
        assert_error("[1, 2, 3][::1.5]", "slice step must be an integer");
        assert_error("[1, 2, 3][\"a\":]", "slice index must be a number, got string");
        assert_error("l = [1]\nl.insert(1.5, 9)", "insert index must be an integer");
        assert_error("exit(1.5)", "exit() argument must be an integer");
        assert_error("exit(\"a\")", "exit() argument must be a number, got string");
    }

    #[test]
    fn bitwise_operators_and_precedence() {
        for (src, expected) in [
            ("5 & 3", "1"), ("5 | 3", "7"), ("5 ^ 3", "6"), ("~5", "-6"), ("~0", "-1"),
            ("~~5", "5"), ("1 << 4", "16"), ("256 >> 4", "16"), ("-8 >> 2", "-2"),
            ("-1 >> 1", "-1"), ("1 << 62", "4611686018427387904"), ("255 & 15", "15"),
            ("1 << 63", "-9223372036854775808"),
            // precedence: | loosest here, then ^, then &, then shifts, then +;
            // unary ~ applies after ** on its operand; comparisons are loosest.
            ("1 | 2 & 3", "3"), ("1 ^ 3 & 1", "0"), ("1 | 2 ^ 3", "1"),
            ("4 & 1 << 2", "4"), ("1 << 2 + 1", "8"), ("1 + 2 << 1", "6"),
            ("1 | 2 == 3", "true"), ("1 & 3 == 1", "true"),
            ("~2 ** 2", "-5"), ("-2 ** 2", "-4"), ("2 ** -1", "0.5"), ("2 ** ~0", "0.5"),
            ("--5", "5"), ("~1 + 1", "-1"),
        ] {
            assert_display(src, expected);
        }
        assert_int("5 & 3", 1);
        assert_int("1 << 4", 16);
        assert_int("~0", -1);
        // Integral floats satisfy the integer rule for bitwise operands.
        assert_display("5.0 & 3", "1");
        assert_display("5 & 3.0", "1");
        assert_display("~1.0", "-2");
        assert_display("1 << 4.0", "16");
        assert_error("1.5 & 1", "bitwise operand must be an integer");
        assert_error("1 & 1.5", "bitwise operand must be an integer");
        assert_error("~1.5", "bitwise operand must be an integer");
        assert_error("\"a\" & 1", "bitwise operand must be a number, got string");
        assert_error("1 | \"a\"", "bitwise operand must be a number, got string");
        assert_error("~\"a\"", "bitwise operand must be a number, got string");
        assert_error("1.5 << 1", "bitwise operand must be an integer");
        assert_error("1 << 1.5", "bitwise operand must be an integer");
        assert_error("1 << 64", "shift count out of range");
        assert_error("1 << -1", "shift count out of range");
        assert_error("1 >> 64.0", "shift count out of range");
        assert_error("1 << 9223372036854775807", "shift count out of range");
    }
    #[test]
    fn builtin_numeric_conversions() {
        assert_int("integer(1.9)", 1);
        assert_int("integer(-1.9)", -1);
        assert_int("integer(1.0)", 1);
        assert_int("integer(42)", 42);
        assert_int("integer(true)", 1);
        assert_int("integer(false)", 0);
        assert_int("integer(9223372036854775807)", i64::MAX);
        assert_int("integer(\" 42 \")", 42);
        assert_int("integer(\"42.9\")", 42);
        assert_int("integer(\"-42.9\")", -42);
        assert_int("integer(\"4e2\")", 400);
        assert_int("integer(\"+7\")", 7);
        assert_error("integer(1e30)", "cannot convert number to integer");
        assert_error("integer(float(\"inf\"))", "cannot convert number to integer");
        assert_error("integer(float(\"NaN\"))", "cannot convert number to integer");
        assert_error("integer(9223372036854775808.0)", "cannot convert number to integer");
        assert_error("integer(\"abc\")", "invalid integer: \"abc\"");
        assert_error("integer(\"9999999999999999999\")", "invalid integer: \"9999999999999999999\"");
        assert_error("integer(none)", "cannot convert none to integer");
        assert_error("integer([1])", "cannot convert list to integer");

        assert_float("float(1)", 1.0);
        assert_float("float(1.5)", 1.5);
        assert_float("float(true)", 1.0);
        assert_float("float(false)", 0.0);
        assert_float("float(\" 1.5 \")", 1.5);
        assert_display("float(\"inf\")", "inf");
        assert_float("float(9223372036854775807)", 9223372036854775808.0);
        assert_error("float(\"abc\")", "invalid float: \"abc\"");
        assert_error("float(none)", "cannot convert none to float");
        assert_error("float([1])", "cannot convert list to float");

        assert_int("abs(-5)", 5);
        assert_float("abs(-5.5)", 5.5);
        assert_int("abs(5)", 5);
        assert_display("abs(-0.0)", "0");
        assert_error("abs(-9223372036854775807 - 1)", "integer overflow");
        assert_error("abs(\"a\")", "abs() argument must be a number, got string");
    }

    #[test]
    fn range_length_enumerate_and_indices_are_exact() {
        assert_eq!(eval_repr("range(3)"), "[0, 1, 2]");
        assert_eq!(eval_repr("range(1, 4)"), "[1, 2, 3]");
        assert_eq!(eval_repr("range(5, 0, -2)"), "[5, 3, 1]");
        assert_eq!(eval_repr("range(0)"), "[]");
        assert_eq!(eval_repr("range(5, 0)"), "[]");
        assert_eq!(eval_repr("range(0, 10, 3)"), "[0, 3, 6, 9]");
        assert_eq!(eval_repr("range(1.0, 4.0)"), "[1, 2, 3]");
        assert_eq!(eval_repr("range(9007199254740993, 9007199254740996)"), "[9007199254740993, 9007199254740994, 9007199254740995]");
        match eval_value("range(9007199254740993, 9007199254740996)") {
            Value::List(items) => assert!(matches!(items[0], Value::Number(Number::Int(9007199254740993))), "{:?}", items[0]),
            other => panic!("expected list, got {}", other.repr()),
        }
        assert_error("range(1.5)", "range() argument must be an integer");
        assert_error("range(\"a\")", "range() argument must be a number, got string");
        assert_error("range(0, 10, 0)", "range() step must not be zero");
        assert_error("range(0, 10000001)", "range() is too large");
        assert_error("range(9223372036854775807, -9223372036854775807, -1)", "range() is too large");

        assert_int("length([1, 2])", 2);
        assert_int("length(\"abc\")", 3);
        assert_int("length({1: \"a\"})", 1);
        assert_eq!(eval_repr("enumerate([10, 20])"), "[[0, 10], [1, 20]]");
        match eval_value("enumerate([10, 20])") {
            Value::List(items) => match &items[0] {
                Value::List(pair) => assert!(matches!(pair[0], Value::Number(Number::Int(0))), "{:?}", pair[0]),
                other => panic!("expected pair list, got {}", other.repr()),
            },
            other => panic!("expected list, got {}", other.repr()),
        }
        assert_error("enumerate(1)", "enumerate() expects a list, string, map or bytes, got number");
        assert_int("[10, 20].index(20)", 1);
        assert_int("[1, 1, 2].count(1)", 2);
        assert_int("\"abc\".find(\"b\")", 1);
        assert_int("\"abc\".find(\"z\")", -1);
        assert_int("[1, 2].length()", 2);
        assert_int("\"abc\".length()", 3);
    }

    #[test]
    fn sort_uses_exact_mixed_ordering() {
        assert_eq!(
            eval_repr("l = [9007199254740993, 9007199254740992.0]\nl.sort()\nl"),
            "[9007199254740992, 9007199254740993]"
        );
    }

    #[test]
    fn numeric_errors_carry_spec_kinds() {
        // Error-kind mechanism (upstream err_kind): numeric/runtime sites keep
        // their messages/lines and carry the SPEC 6.2/11.4 kind categories.
        let cases: &[(&str, &str)] = &[
            ("x = 9223372036854775807 + 1", "value:integer overflow"),
            ("x = -9223372036854775807 - 1; x = -x", "value:integer overflow"),
            ("x = 1 / 0", "zero_division:division by zero"),
            ("x = 5 % 0", "zero_division:division by zero (in '%')"),
            ("x = 1.5 & 1", "value:bitwise operand must be an integer"),
            ("x = \"a\" & 1", "type:bitwise operand must be a number, got string"),
            ("x = ~1.5", "value:bitwise operand must be an integer"),
            ("x = 1 << 64", "value:shift count out of range"),
            ("x = integer(1e30)", "value:cannot convert number to integer"),
            ("x = integer(\"abc\")", "value:invalid integer: \"abc\""),
            ("x = integer(none)", "type:cannot convert none to integer"),
            ("x = float(\"abc\")", "value:invalid float: \"abc\""),
            ("x = float(none)", "type:cannot convert none to float"),
            ("x = abs(\"a\")", "type:abs() argument must be a number, got string"),
            ("x = abs(-9223372036854775807 - 1)", "value:integer overflow"),
            ("x = range(0, 10000001)", "value:range() is too large"),
            ("x = range(0, 10, 0)", "value:range() step must not be zero"),
            ("x = \"a\" * 1000001", "value:repeat count is too large"),
            ("x = \"a\" + 1", "type:cannot add string and number"),
            ("x = 1 < \"a\"", "type:cannot compare number and string"),
            ("x = float(\"NaN\") < 1", "value:cannot compare NaN"),
            ("x = [1][5]", "index:index out of bounds: 5 (length 1)"),
            ("x = [1][1.5]", "value:index must be an integer"),
            ("m = {}; m[float(\"NaN\")] = 1", "value:cannot use NaN as a map key"),
            ("x = exit(1.5)", "value:exit() argument must be an integer"),
        ];
        for &(stmt, expected) in cases {
            let source = format!(
                "s = \"\"\ntry {{ {} }} catch e {{ s = e.kind + \":\" + e.message }}\ns",
                stmt
            );
            assert_eq!(eval_display(&source), expected, "source: {}", source);
        }
    }

    #[test]
    fn defaults_and_keyword_combinations() {
        let source = "function f(a, b=2, c=3) { return [a, b, c] };[f(1), f(1, 5), f(1, c=9), f(a=1, c=9), f(c=9, a=1), f(1, 5, c=9), f(b=8, a=1), f(a=1, b=7, c=6)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 5, 3], [1, 2, 9], [1, 2, 9], [1, 2, 9], [1, 5, 9], [1, 8, 3], [1, 7, 6]]");
    }

    #[test]
    fn required_params_can_be_supplied_by_keyword_in_any_order() {
        let source = "function f(a, b, c=30) { return [a, b, c] };[f(c=3, b=2, a=1), f(1, b=2), f(b=2, a=1)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 2, 30], [1, 2, 30]]");
    }

    #[test]
    fn defaults_read_earlier_params_and_earlier_defaults() {
        let source = "function f(a, b=a+1, c=b+1) { return [a, b, c] }\nfunction g(a=2, b=a*10) { return b };[f(1), f(3), f(a=10), g(), g(5)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [3, 4, 5], [10, 11, 12], 20, 50]");
    }

    #[test]
    fn defaults_are_fresh_per_call() {
        let source = "function counter(xs=[]) { xs.append(1); return xs };[counter(), counter(), counter()]";
        assert_eq!(eval_repr(source), "[[1], [1], [1]]");
        // A fresh default list is not shared with a supplied argument either.
        let source2 = "function f(xs=[9]) { return xs }\na=f()\na.append(8);[f(), a]";
        assert_eq!(eval_repr(source2), "[[9], [9, 8]]");
    }

    #[test]
    fn defaults_not_evaluated_at_definition_time() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a=mark(1), b=mark(2)) { return [a, b] }\nlog";
        assert_eq!(eval_repr(source), "[]");
    }

    #[test]
    fn defaults_evaluated_left_to_right_only_when_omitted() {
        let prefix = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a=mark(1), b=mark(2), c=mark(3)) { return [a, b, c] }\n";
        // All omitted: declaration order.
        assert_eq!(eval_repr(&format!("{}r=f();[r, log]", prefix)), "[[1, 2, 3], [1, 2, 3]]");
        // Leading supplied positionally: its default is skipped.
        assert_eq!(eval_repr(&format!("{}r=f(9);[r, log]", prefix)), "[[9, 2, 3], [2, 3]]");
        // Supplied by keyword (out of declaration order): only the rest run,
        // still in declaration order.
        assert_eq!(eval_repr(&format!("{}r=f(c=99);[r, log]", prefix)), "[[1, 2, 99], [1, 2]]");
        assert_eq!(eval_repr(&format!("{}r=f(b=20);[r, log]", prefix)), "[[1, 20, 3], [1, 3]]");
        // All supplied: no default runs at all.
        assert_eq!(eval_repr(&format!("{}r=f(7, 8, 9);[r, log]", prefix)), "[[7, 8, 9], []]");
        assert_eq!(eval_repr(&format!("{}r=f(a=7, b=8, c=9);[r, log]", prefix)), "[[7, 8, 9], []]");
    }

    #[test]
    fn supplied_arguments_skip_defaults_that_would_raise() {
        assert_eq!(eval_repr("function f(a=missing_name) { return a }\nf(3)"), "3");
        assert_eq!(eval_repr("function f(a=1/0) { return a }\nf(9)"), "9");
        assert_eq!(eval_repr("function f(a=1, b=missing_name) { return [a, b] }\nf(b=4)"), "[1, 4]");
    }

    #[test]
    fn default_errors_propagate_from_the_call() {
        err_contains("function f(a=missing_name) { return a }\nf()", "undefined variable 'missing_name'");
        err_contains("function f(a=1/0) { return a }\nf()", "division by zero");
    }

    #[test]
    fn default_reading_later_param_is_uninitialized_local() {
        err_contains("function f(a=b, b=2) { return a }\nf()", "local variable 'b' is used before assignment");
        // No fall-through to a same-named global.
        err_contains("b=99\nfunction f(a=b, b=2) { return a }\nf()", "local variable 'b' is used before assignment");
        // Also when the later parameter is a method receiver in a default.
        err_contains("function f(a=b.append(1), b=[]) { return a }\nf()", "local variable 'b' is used before assignment");
    }

    #[test]
    fn default_reading_body_local_is_uninitialized_local() {
        err_contains("function f(a=local) { local=5; return a }\nf()", "local variable 'local' is used before assignment");
        err_contains("local=99\nfunction f(a=local) { local=5; return a }\nf()", "local variable 'local' is used before assignment");
    }

    #[test]
    fn default_may_read_globals_and_builtins() {
        // Global assigned after definition but before the call.
        assert_eq!(eval_repr("function f(a=g) { return a }\ng=42\nf()"), "42");
        assert_eq!(eval_repr("function f(a=length([1, 2, 3])) { return a }\nf()"), "3");
        assert_eq!(eval_repr("function f(a=string(7)) { return a }\nf()"), "\"7\"");
    }

    #[test]
    fn default_reads_functions_own_name() {
        let value = eval_value("function f(a=f) { return a == f }\nf()");
        assert!(matches!(value, Value::Bool(true)), "{}", value.repr());
        assert_eq!(eval_repr("function f(a=f) { return type(a) }\nf()"), "\"function\"");
        // The own-name default can drive recursion.
        let source = "function count(n, me=count) { if n == 0 { return 0 } return 1 + me(n - 1) }\ncount(3)";
        assert_eq!(eval_repr(source), "3");
    }

    #[test]
    fn too_many_positional_arguments_errors() {
        err_contains("function f(a, b=2) { return a }\nf(1, 2, 3)", "function 'f' expects at most 2 argument(s), got 3");
        err_contains("g=(a)=>a\ng(1, 2)", "function '<function>' expects at most 1 argument(s), got 2");
        err_contains("g=function foo(a) { return a }\ng(1, 2)", "function 'foo' expects at most 1 argument(s), got 2");
        err_contains("function f() { return 1 }\nf(1)", "function 'f' expects at most 0 argument(s), got 1");
    }

    #[test]
    fn missing_required_argument_errors() {
        err_contains("function f(a, b) { return a }\nf(1)", "function 'f' missing required argument(s): 'b'");
        err_contains("function f(a, b, c=3) { return a }\nf()", "function 'f' missing required argument(s): 'a', 'b'");
        err_contains("function f(a, b=2, c=3) { return a }\nf(c=9)", "function 'f' missing required argument(s): 'a'");
        err_contains("g=(a, b)=>a\ng(1)", "function '<function>' missing required argument(s): 'b'");
    }

    #[test]
    fn unexpected_keyword_argument_errors() {
        err_contains("function f(a) { return a }\nf(1, zz=2)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("function f(a) { return a }\nf(zz=2)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("g=(a)=>a\ng(a=1, zz=2)", "function '<function>' got an unexpected keyword argument 'zz'");
    }

    #[test]
    fn multiple_values_for_argument_errors() {
        err_contains("function f(a, b=2) { return a }\nf(1, a=5)", "function 'f' got multiple values for argument 'a'");
        err_contains("function f(a, b=2) { return a }\nf(1, 2, b=5)", "function 'f' got multiple values for argument 'b'");
    }

    #[test]
    fn binding_error_precedence_follows_spec_steps() {
        // Step 1 (too many positional) before step 2 (unknown keyword).
        err_contains("function f(a) { return a }\nf(1, 2, zz=3)", "function 'f' expects at most 1 argument(s), got 2");
        // Step 2 (unknown keyword) before step 3 (missing required).
        err_contains("function f(a, b=2) { return a }\nf(zz=1)", "function 'f' got an unexpected keyword argument 'zz'");
    }

    #[test]
    fn binding_checks_complete_before_any_default_runs() {
        // Each default below would raise division by zero; the binding error
        // must win, proving defaults (and the body) never ran.
        err_contains("function f(a=1/0) { return a }\nf(1, 2)", "function 'f' expects at most 1 argument(s), got 2");
        err_contains("function f(a=1/0) { return a }\nf(zz=1)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("function f(a, b=1/0) { return a }\nf(1, a=2)", "function 'f' got multiple values for argument 'a'");
        err_contains("function f(r, a=1/0) { return r }\nf()", "function 'f' missing required argument(s): 'r'");
        // Unknown keyword also beats a default side effect: the mark() call
        // in the default must not happen, proven by a raising default above.
    }

    #[test]
    fn defaults_capture_enclosing_bindings_at_definition_time() {
        // Nested definition: default reads the enclosing local.
        assert_eq!(eval_repr("function make() { n=10; function inner(a=n+1) { return a } return inner() }\nmake()"), "11");
        // Snapshot is taken at definition time: later reassignment in the
        // defining scope is not visible to the default.
        assert_eq!(eval_repr("function make() { n=10; function inner(a=n) { return a } n=99; return inner() }\nmake()"), "10");
        // A default that is itself a closure captures the enclosing local.
        assert_eq!(eval_repr("function make() { n=5; function inner(f=()=>n) { return f() } return inner() }\nmake()"), "5");
        // A default can call a function captured from the enclosing scope.
        assert_eq!(eval_repr("function make() { function helper(x) { return x*3 } function inner(a=helper(4)) { return a } return inner() }\nmake()"), "12");
        // Enclosing parameters are captured into defaults too, whether the
        // inner function is a definition or a function expression.
        assert_eq!(eval_repr("function make(n) { function inner(a=n) { return a } return inner() }\nmake(7)"), "7");
        assert_eq!(eval_repr("function make() { n=10; g=function(a=n) { return a }; return g() }\nmake()"), "10");
        // Default is a lambda with its own default, closing over an outer local.
        assert_eq!(eval_repr("function make() { n=2; function inner(f=(x=n)=>x*10) { return f() } return inner() }\nmake()"), "20");
    }

    #[test]
    fn nested_function_defaults_capture_like_the_body() {
        let source = "function make() { n=10; return (d=n) => d + 1 }\nmake()()";
        assert_eq!(eval_repr(source), "11");
        let source2 = "function make() { n=10; f=(d=n) => d + 1; n=99; return f() }\nmake()";
        assert_eq!(eval_repr(source2), "11");
    }

    #[test]
    fn lambda_and_function_expression_defaults() {
        let source = "g=(a, b=2)=>[a, b]\nh=x=>x*2;[g(1), g(1, 9), g(b=5, a=1), h(21)]";
        assert_eq!(eval_repr(source), "[[1, 2], [1, 9], [1, 5], 42]");
        // Parenthesized arrow with only defaults, and with no parameters.
        assert_eq!(eval_repr("g=(a=5)=>a;[g(), g(9), g(a=3)]"), "[5, 9, 3]");
        assert_eq!(eval_repr("g=()=>7\ng()"), "7");
        // Anonymous and named function expressions.
        assert_eq!(eval_repr("g=function(a, b=a+1) { return [a, b] };[g(1), g(b=9, a=1)]"), "[[1, 2], [1, 9]]");
        assert_eq!(eval_repr("g=function foo(a, b=2) { return [a, b] }\ng(a=1)"), "[1, 2]");
        // Single-identifier arrow still works unchanged.
        assert_eq!(eval_repr("g=x=>x+1\ng(41)"), "42");
    }

    #[test]
    fn trailing_commas_in_params_and_args() {
        let source = "function f(a, b=2,) { return [a, b] }\ng=(a, b=3,)=>[a, b];[f(1,), f(1, b=9,), g(1,), g(b=4, a=2,)]";
        assert_eq!(eval_repr(source), "[[1, 2], [1, 9], [1, 3], [2, 4]]");
    }

    #[test]
    fn arbitrary_default_expressions() {
        // Lists, maps, calls with keyword arguments, and lambdas as defaults.
        assert_eq!(eval_repr("function f(a=[1, 2]) { return a }\nf()"), "[1, 2]");
        assert_eq!(eval_repr("function f(d={\"k\": 3}) { return d[\"k\"] }\nf()"), "3");
        assert_eq!(eval_repr("function g(u, v=10) { return u+v }\nfunction f(a=g(u=1, v=2)) { return a }\nf()"), "3");
        assert_eq!(eval_repr("function f(c=(x=4)=>x*2) { return c() }\nf()"), "8");
        assert_eq!(eval_repr("function f(c=(x)=>(y=3)=>x+y) { return c(10)() }\nf()"), "13");
    }

    #[test]
    fn duplicate_parameter_parse_errors() {
        err_contains("function f(a, a) { return a }", "duplicate parameter 'a'");
        err_contains("function f(a, b=1, a=2) { return a }", "duplicate parameter 'a'");
        err_contains("x=function(a, a) { return a }", "duplicate parameter 'a'");
        err_contains("g=(a, b, a)=>a", "duplicate parameter 'a'");
        err_contains("g=(a=1, a)=>a", "duplicate parameter 'a'");
    }

    #[test]
    fn required_after_default_parse_errors() {
        err_contains("function f(a=1, b) { return b }", "required parameter 'b' cannot follow parameter 'a' with a default value");
        err_contains("function f(a, b=1, c) { return c }", "required parameter 'c' cannot follow parameter 'b' with a default value");
        err_contains("x=function(a=1, b) { return b }", "required parameter 'b' cannot follow parameter 'a' with a default value");
        err_contains("g=(a=1, b)=>b", "required parameter 'b' cannot follow parameter 'a' with a default value");
        // Defaults-only and required-then-defaults remain valid.
        assert_eq!(eval_repr("function f(a=1, b=2) { return [a, b] }\nf()"), "[1, 2]");
    }

    #[test]
    fn call_argument_parse_errors() {
        err_contains("function f(a, b=2) { return a }\nf(a=1, 2)", "positional argument follows keyword argument");
        err_contains("function f(a=1) { return a }\nf(a=1, a=2)", "duplicate keyword argument 'a'");
        err_contains("function f(timeout=1) { return timeout }\nf(timeout=1, timeout=2)", "duplicate keyword argument 'timeout'");
        // The same grammar rules apply inside method calls.
        err_contains("xs=[]\nxs.append(x=1, x=2)", "duplicate keyword argument 'x'");
        err_contains("xs=[]\nxs.append(x=1, 2)", "positional argument follows keyword argument");
    }

    #[test]
    fn equality_in_calls_and_defaults_is_not_a_keyword_argument() {
        // `==` must not be mistaken for keyword `=`.
        assert_eq!(eval_repr("function f(a) { return a }\nf(1 == 1)"), "true");
        assert_eq!(eval_repr("function f(a=1 == 1) { return a }\nf()"), "true");
        assert_eq!(eval_repr("function f(a) { return a }\nf(a=1 == 2)"), "false");
    }

    #[test]
    fn builtins_are_positional_only() {
        err_contains("print(length(x=[1]))", "length() does not accept keyword arguments");
        // Keyword rejection wins over the arity check (type wants 1 positional).
        err_contains("x=type(a=1, b=2)", "type() does not accept keyword arguments");
        err_contains("x=length([1], extra=2)", "length() does not accept keyword arguments");
        err_contains("print(x=1)", "print() does not accept keyword arguments");
        // Also when the builtin is reached through a variable alias.
        err_contains("g=length\nprint(g(x=[1]))", "length() does not accept keyword arguments");
        // Argument expressions are still evaluated before the rejection:
        // `missing_name` as the keyword value errors first.
        err_contains("x=length(v=missing_name)", "undefined variable 'missing_name'");
    }

    #[test]
    fn builtin_methods_are_positional_only() {
        err_contains("xs=[]\nxs.append(x=1)", "append() does not accept keyword arguments");
        err_contains("s=\"hi\"\nprint(s.length(x=1))", "length() does not accept keyword arguments");
        err_contains("xs=[1]\nprint(xs.pop(x=0))", "pop() does not accept keyword arguments");
        err_contains("xs=[2, 1]\nxs.sort(key=1)", "sort() does not accept keyword arguments");
        err_contains("xs=[2, 1]\nxs.sort(1, 2, key=3)", "sort() does not accept keyword arguments");
        err_contains("xs=[]\nprint(xs.copy(x=1))", "copy() does not accept keyword arguments");
        // Keyword rejection wins over arity (append wants exactly 1 argument).
        err_contains("xs=[]\nxs.append(1, x=2)", "append() does not accept keyword arguments");
    }

    #[test]
    fn evaluation_order_callee_then_arguments() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction getf() { log.append(\"callee\"); return (x, y)=>x }\ngetf()(mark(\"a1\"), mark(\"a2\"))\nlog";
        assert_eq!(eval_repr(source), "[\"callee\", \"a1\", \"a2\"]");
    }

    #[test]
    fn evaluation_order_keyword_values_in_source_order() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a, b=0, c=0) { return [a, b, c] }\nr=f(mark(1), c=mark(3), b=mark(2));[r, log]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 3, 2]]");
    }

    #[test]
    fn evaluation_order_method_arguments_before_receiver() {
        // Temporary receiver: the receiver call runs after the argument.
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction getlist() { log.append(\"recv\"); return [] }\ngetlist().append(mark(\"arg\"))\nlog";
        assert_eq!(eval_repr(source), "[\"arg\", \"recv\"]");
        // Place receiver: index sub-expressions run after the arguments.
        let source2 = "log=[]\nlists=[[1]]\nfunction idx() { log.append(\"idx\"); return 0 }\nfunction mark(v) { log.append(v); return 9 }\nlists[idx()].append(mark(\"arg\"));[lists, log]";
        assert_eq!(eval_repr(source2), "[[[1, 9]], [\"arg\", \"idx\"]]");
    }

    #[test]
    fn evaluation_order_sort_arguments_before_receiver() {
        let source = "log=[]\nfunction getlist() { log.append(\"recv\"); return [2, 1] }\nfunction keyfn() { log.append(\"arg\"); return (x)=>x }\ngetlist().sort(keyfn())\nlog";
        assert_eq!(eval_repr(source), "[\"arg\", \"recv\"]");
        // Place receiver: arguments first, then receiver index expressions
        // exactly once, and the sorted list is written back in place.
        let source2 = "log=[]\nlists=[[3, 1, 2]]\nfunction idx() { log.append(\"idx\"); return 0 }\nfunction keyfn() { log.append(\"arg\"); return (x)=>x }\nlists[idx()].sort(keyfn());[lists, log]";
        assert_eq!(eval_repr(source2), "[[[1, 2, 3]], [\"arg\", \"idx\"]]");
    }

    #[test]
    fn function_values_display_unchanged() {
        assert_eq!(eval_repr("function foo(a) { return a }\nstring(foo)"), "\"<fn foo>\"");
        assert_eq!(eval_repr("g=(a)=>a\nstring(g)"), "\"<function>\"");
        assert_eq!(eval_repr("g=function bar(a) { return a }\nstring(g)"), "\"<fn bar>\"");
        assert_eq!(eval_repr("string(length)"), "\"<builtin length>\"");
    }

    #[test]
    fn existing_calls_and_recursion_still_work() {
        assert_eq!(eval_repr("function fib(n) { if n < 2 { return n } return fib(n-1) + fib(n-2) }\nfib(10)"), "55");
        // Too few arguments for a plain function now uses the §6.3 message.
        err_contains("function f(a, b) { return a }\nf(1)", "function 'f' missing required argument(s): 'b'");
        err_contains("function f(a, b) { return a }\nf(1, 2, 3)", "function 'f' expects at most 2 argument(s), got 3");
        // Non-callable values keep their existing error shape.
        err_contains("x=1\nx()", "cannot call value of type number");
    }

    #[test]
    fn default_expression_control_flow_stays_in_callee_frame() {
        // A break/continue block arm in a default belongs to the callee frame:
        // it is an outside-loop error, never control flow for the caller's loop.
        assert_error(
            "function f(x = match 1 { _ => { break } }) {\n}\nwhile true {\n  f()\n  break\n}\n",
            "'break' outside a loop",
        );
        assert_error(
            "function f(x = match 1 { _ => { continue } }) {\n}\nwhile true {\n  f()\n  break\n}\n",
            "'continue' outside a loop",
        );
        // A return in a default returns from the callee, not the caller.
        assert_repr(
            "function f(x = match 1 { _ => { return 5 } }) {\n}\nfunction g() {\n  y = f()\n  return [y, \"g\"]\n}\ng()",
            "[5, \"g\"]",
        );
        // Returning from a default skips later defaults and the body.
        assert_repr(
            "function f(a = match 1 { _ => { return 7 } }, b = 1 / 0) { return a }\nf()",
            "7",
        );
        // The outside-loop error is catchable and finally still runs.
        assert_repr(
            "function f(x = match 1 { _ => { break } }) {\n}\nwhile true {\n  try { f() } catch e { result = [e.kind, e.message]\n  break }\n}\nresult",
            "[\"value\", \"'break' outside a loop\"]",
        );
    }

    #[test]
    fn sort_key_function_receives_defaults() {
        // Internal positional calls fill omitted optional parameters.
        let source = "xs=[3, 1, 2]\nxs.sort((x, unused=0)=>x)\nxs";
        assert_eq!(eval_repr(source), "[1, 2, 3]");
    }

    #[test]
    fn keyword_argument_can_supply_every_parameter() {
        let source = "function f(a=1, b=2, c=3) { return [a, b, c] };[f(), f(c=30, b=20, a=10)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [10, 20, 30]]");
    }

    #[test]
    fn multiline_params_defaults_and_kwargs() {
        // Parameter list spread over lines, with defaults and a trailing comma.
        let source = "function f(\n  a,\n  b=2,\n  c=3,\n) { return [a, b, c] }\n[f(1), f(1, 5), f(c=9, a=1)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 5, 3], [1, 2, 9]]");
        // Newline after '=' in a default continues the default expression.
        assert_eq!(eval_repr("function f(a =\n 2 + 3) { return a }\n[f(), f(9)]"), "[5, 9]");
        // A default list spread over lines inside the parameter list.
        assert_eq!(eval_repr("function f(a=[1,\n2]) { return a }\nf()"), "[1, 2]");
        // Multiline call: newline after '(', after commas, around a keyword
        // argument's '=', and a trailing comma after the keyword argument.
        let source2 = "function f(a, b=2, c=3) { return [a, b, c] }\nf(\n 1,\n c=9,\n b=8,\n)";
        assert_eq!(eval_repr(source2), "[1, 8, 9]");
        assert_eq!(eval_repr("function f(a, b=2) { return [a, b] }\n[f(a =\n 1), f(1, b\n= 7)]"), "[[1, 2], [1, 7]]");
        // Parenthesized arrow with multiline parameters and a default.
        assert_eq!(eval_repr("g = (\n a,\n b=a+1,\n) => [a, b]\ng(1)"), "[1, 2]");
        // Parameter error positions point at the offending name's line.
        err_contains("function f(a,\na) { return a }", "2:1: duplicate parameter 'a'");
        err_contains("function f(a=1,\nb=2,\nc) { return c }", "required parameter 'c' cannot follow parameter 'b' with a default value");
    }

    #[test]
    fn newline_before_postfix_starts_a_new_statement() {
        // '(' on a new line does not call the previous expression.
        assert_eq!(eval_repr("f = (x) => x + 1\nx = f\n(5)\nx"), "<function>");
        // '[' on a new line does not index the previous expression
        // (indexing 5 would be a runtime error).
        assert_eq!(eval_repr("x = 5\n[0]\nx"), "5");
    }

    fn value_of(source: &str) -> Value {
        run_source(source).unwrap().expect("value")
    }

    #[test]
    fn trailing_operators_evaluate_on_next_line() {
        assert!(matches!(value_of("x = 10 -\n3\nx"), Value::Number(Number::Int(7))));
        assert!(matches!(value_of("x = 2 **\n3\nx"), Value::Number(Number::Int(8))));
        assert!(matches!(value_of("x = 1\nx +=\n5\nx"), Value::Number(Number::Int(6))));
        assert!(matches!(value_of("x = 1\nx *=\n4\nx"), Value::Number(Number::Int(4))));
        assert!(matches!(value_of("x = true and\nfalse\nx"), Value::Bool(false)));
        assert!(matches!(value_of("x = not\nfalse\nx"), Value::Bool(true)));
        assert!(matches!(value_of("x = -\n5\nx"), Value::Number(Number::Int(-5))));
        assert!(matches!(value_of("x = 2 in\n[1, 2]\nx"), Value::Bool(true)));
        assert!(matches!(value_of("x = 1 ==\n1\nx"), Value::Bool(true)));
    }

    #[test]
    fn fluent_chain_on_next_lines_evaluates() {
        assert!(matches!(&value_of("s = \"  ABC \"\n.strip()\n.lower()\ns"), Value::Str(s) if &**s == "abc"));
        assert!(matches!(&value_of("s = \"  AB \"\nt = s.\nstrip()\nt"), Value::Str(s) if &**s == "AB"));
        assert!(matches!(value_of("x = .5\nx"), Value::Number(Number::Float(0.5))));
    }

    #[test]
    fn else_and_brace_on_next_line_evaluate() {
        assert!(matches!(value_of("x = 0\nif false { x = 1 }\nelse { x = 2 }\nx"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("x = 0\nif false { x = 1 }\nelse if true { x = 3 }\nelse { x = 2 }\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("x = 0\nif true\n{\n x = 3\n}\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("x = 0\nwhile x < 2\n{\n x += 1\n}\nx"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("x = 0\nfor i in [1, 2]\n{\n x += i\n}\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("function f()\n{\n return 9\n}\nf()"), Value::Number(Number::Int(9))));
        assert!(matches!(value_of("x = 0\nif false { x = 1 } else\n{ x = 4 }\nx"), Value::Number(Number::Int(4))));
    }

    #[test]
    fn paren_or_bracket_on_new_line_starts_new_statement_when_run() {
        // If "(note)" were parsed as a call of callee, callee would append 1.
        let log = value_of("log = []\nfunction callee(x) { log.append(1) return 0 }\nfunction note() { log.append(2) return 0 }\ncallee\n(note)\nlog");
        assert_eq!(log.repr(), "[]");
        // If "[0]" indexed the result of f(), this would be a runtime error.
        assert!(matches!(value_of("function f() { return 5 }\nf()\n[0]\n7"), Value::Number(Number::Int(7))));
        // x = y is complete before the destructuring assignment on the next line.
        assert!(matches!(value_of("pair = [7, 8]\nx = 0\n[a, b] = pair\na + b"), Value::Number(Number::Int(15))));
    }

    #[test]
    fn leading_operators_when_run() {
        let err = run_source("a = 1\n+ a\n").unwrap_err();
        assert!(err.msg().contains("2:1: expected expression, found Plus"), "{}", err.msg());
        let err = run_source("a = true\nand false\n").unwrap_err();
        assert!(err.msg().contains("2:1: expected expression, found 'and'"), "{}", err.msg());
        // "- x" is a separate unary-negation statement, so x keeps its value.
        assert!(matches!(value_of("x = 5\n- x\nx"), Value::Number(Number::Int(5))));
    }

    #[test]
    fn return_same_line_vs_next_line_when_run() {
        assert!(matches!(value_of("function f() { return 5 }\nf()"), Value::Number(Number::Int(5))));
        assert!(matches!(value_of("function f() {\n return\n 5\n}\nf()"), Value::None));
        assert!(matches!(value_of("function f(c) { return if c { 1 } else { 2 } }\nf(true)"), Value::Number(Number::Int(1))));
        assert!(matches!(value_of("function f(c) { return if c { 1 } else { 2 } }\nf(false)"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("function f() { return function() { return 7 } }\ng = f()\ng()"), Value::Number(Number::Int(7))));
        let err = run_source("return 5\n").unwrap_err();
        assert!(err.msg().contains("'return' outside a function"), "{}", err.msg());
    }

    #[test]
    fn multiline_containers_and_comments_when_run() {
        assert_eq!(value_of("x = [\n1,\n2,\n]\nx").repr(), "[1, 2]");
        assert!(matches!(value_of("m = {\"a\":\n42}\nm[\"a\"]"), Value::Number(Number::Int(42))));
        assert!(matches!(value_of("m = {\n\"b\": 2\n}\nm[\"b\"]"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("y = max(\n3,\n9\n)\ny"), Value::Number(Number::Int(9))));
        assert!(matches!(value_of("x = (10\n+ 5)\nx"), Value::Number(Number::Int(15))));
        assert!(matches!(value_of("x = 1 /* multi\nline */ + 2\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("function f() {\n return /* c\n*/ 5\n}\nf()"), Value::Number(Number::Int(5))));
    }

    #[test]
    fn if_expression_and_arrow_continuations_when_run() {
        assert!(matches!(value_of("x = if true {\n 10\n}\nelse {\n 20\n}\nx"), Value::Number(Number::Int(10))));
        assert!(matches!(value_of("x = if false {\n 10\n}\nelse {\n 20\n}\nx"), Value::Number(Number::Int(20))));
        assert!(matches!(value_of("f = x =>\n x + 1\nf(4)"), Value::Number(Number::Int(5))));
        assert!(matches!(value_of("g = (a, b) => a +\n b\ng(1, 2)"), Value::Number(Number::Int(3))));
    }

    #[test]
    fn semicolons_when_run() {
        assert!(matches!(value_of("x = 1; y = 2;;\nx + y"), Value::Number(Number::Int(3))));
    }

    #[test]
    fn static_local_read_before_assignment_does_not_fall_back_to_global() {
        assert_error(r#"
g = 99
function f() {
  result = g
  g = 1
  return result
}
f()
"#, "local variable 'g' is used before assignment");
        assert_error(r#"
g = 99
function f() {
  if true { result = g }
  g = 1
  return result
}
f()
"#, "local variable 'g' is used before assignment");
    }

    #[test]
    fn bare_assignment_in_function_writes_local_not_global() {
        assert_number(r#"
g = 99
function f() {
  g = 1
  return g
}
f()
"#, 1.0);
        assert_number(r#"
g = 99
function f() {
  g = 1
  return g
}
f()
g
"#, 99.0);
    }

    #[test]
    fn compound_assignment_to_global_name_is_uninitialized_local() {
        assert_error(r#"
x = 100
function f() {
  x += 1
  return x
}
f()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn compound_assignment_updates_initialized_local_and_top_level_global() {
        assert_number(r#"
function f() {
  x = 10
  x += 5
  x *= 2
  return x
}
f()
"#, 30.0);
        assert_number(r#"
x = 10
x += 5
x
"#, 15.0);
    }

    #[test]
    fn parameter_shadows_captured_and_global() {
        assert_number(r#"
x = 100
function outer() {
  x = 10
  function inner(x) { return x }
  return inner(5)
}
outer()
"#, 5.0);
    }

    #[test]
    fn local_assignment_shadows_captured_without_changing_outer() {
        assert_repr(r#"
function outer() {
  x = 10
  function inner() {
    x = 20
    return x
  }
  y = inner()
  return [y, x]
}
outer()
"#, "[20, 10]");
    }

    #[test]
    fn uninitialized_local_shadows_captured_value() {
        assert_error(r#"
function grand() {
  x = 7
  function mid() {
    result = x
    x = 20
    return result
  }
  return mid()
}
grand()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn captured_value_shadows_global() {
        assert_number(r#"
v = 99
function outer() {
  v = 10
  function inner() { return v }
  return inner()
}
outer()
"#, 10.0);
    }

    #[test]
    fn closure_snapshot_ignores_later_reassignment() {
        assert_number(r#"
function make() {
  n = 10
  f = () => n
  n = 99
  return f()
}
make()
"#, 10.0);
    }

    #[test]
    fn closure_snapshot_is_cow_isolated_from_later_mutation() {
        assert_repr(r#"
function make() {
  xs = [1, 2]
  f = () => xs
  xs.append(3)
  xs[0] = 99
  return f()
}
make()
"#, "[1, 2]");
    }

    #[test]
    fn closure_captures_each_loop_iteration_by_value() {
        assert_repr(r#"
function make() {
  fs = []
  for x in [1, 2, 3] { fs.append(() => x) }
  return [fs[0](), fs[1](), fs[2]()]
}
make()
"#, "[1, 2, 3]");
    }

    #[test]
    fn uninitialized_outer_local_suppresses_capture() {
        assert_error(r#"
function outer() {
  function inner() { return y }
  y = 42
  return inner()
}
outer()
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn uninitialized_capture_suppresses_outer_captured_value() {
        assert_error(r#"
function grand() {
  y = 7
  function outer() {
    function inner() { return y }
    y = 42
    return inner()
  }
  return outer()
}
grand()
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn nested_closure_capture_merging_precedence() {
        assert_number(r#"
function a() {
  x = 1
  y = 10
  function b() {
    x = 2
    function c() { return x + y }
    return c()
  }
  return b()
}
a()
"#, 12.0);
    }

    #[test]
    fn nested_named_function_recursion() {
        assert_number(r#"
function outer() {
  function fact(n) {
    if n <= 1 { return 1 }
    return n * fact(n - 1)
  }
  return fact(5)
}
outer()
"#, 120.0);
    }

    #[test]
    fn named_function_expression_recursion() {
        assert_number(r#"
fact = function fact(n) {
  if n <= 1 { return 1 }
  return n * fact(n - 1)
}
fact(5)
"#, 120.0);
    }

    #[test]
    fn top_level_mutual_recursion_via_globals() {
        assert_bool(r#"
function is_even(n) {
  if n == 0 { return true }
  return is_odd(n - 1)
}
function is_odd(n) {
  if n == 0 { return false }
  return is_even(n - 1)
}
is_even(10)
"#, true);
    }

    #[test]
    fn globals_are_looked_up_dynamically_not_captured() {
        assert_number(r#"
g = 1
function f() { return g }
g = 2
f()
"#, 2.0);
        assert_number(r#"
g = 1
function outer() {
  function inner() { return g }
  return inner
}
f = outer()
g = 2
f()
"#, 2.0);
    }


    #[test]
    fn binding_and_keyword_errors_are_catchable_with_arity_kind() {
        let prefix = "function f(a, b=2) { return a }\nxs=[]\n";
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, 2, 3) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' expects at most 2 argument(s), got 3\"]");
        assert_eq!(eval_repr("function g(a, b) { return a }\ntry { y = g(1) } catch e { result = [e.kind, e.message] }\nresult"), "[\"arity\", \"function 'g' missing required argument(s): 'b'\"]");
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, zz=2) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' got an unexpected keyword argument 'zz'\"]");
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, a=2) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' got multiple values for argument 'a'\"]");
        assert_eq!(eval_repr("try { y = length(x=[1]) } catch e { result = [e.kind, e.message] }\nresult"), "[\"arity\", \"length() does not accept keyword arguments\"]");
        assert_eq!(eval_repr(&format!("{}try {{ xs.append(v=1) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"append() does not accept keyword arguments\"]");
    }

    #[test]
    fn defaults_raising_errors_are_catchable_with_their_kind() {
        assert_eq!(eval_repr("function f(a=1/0) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"zero_division\", \"division by zero\"]");
        assert_eq!(eval_repr("function f(a=1+\"x\") { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"type\", \"cannot add number and string\"]");
        assert_eq!(eval_repr("function f(a=missing_xyz) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"undefined\", \"undefined variable 'missing_xyz'\"]");
        assert_eq!(eval_repr("function boom() { throw \"bang\" }\nfunction f(a=boom()) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"user\", \"bang\"]");
    }

    #[test]
    fn elif_and_try_with_defaulted_functions() {
        // elif statements dispatch on a parameter supplied by its default.
        let source = "function f(a=2) { if a == 1 { return 1 } elif a == 2 { return 2 } else { return 3 } };[f(), f(1), f(9)]";
        assert_eq!(eval_repr(source), "[2, 1, 3]");
        // A function defined in an elif branch, with defaults and keywords.
        let source2 = "x=2\nif x == 1 { function gg(a=1) { return a } } elif x == 2 { function gg(a=4) { return a } } else { function gg(a=3) { return a } }\ngg()";
        assert_eq!(eval_repr(source2), "4");
        // An arrow with defaults defined in an elif branch.
        let source3 = "x=2\nif x == 1 { g=(a=1)=>a } elif x == 2 { g=(a=2, b=a+10)=>[a, b] } else { g=(a=3)=>a }\ng(b=5, a=1)";
        assert_eq!(eval_repr(source3), "[1, 5]");
        // finally runs on a caught binding error raised by a defaulted call.
        let source4 = "function f(a, b) { return a }\nresult=\"\"\ntry { y=f(1) } catch e { result=e.kind } finally { result=result+\"!\" }\nresult";
        assert_eq!(eval_repr(source4), "\"arity!\"");
        // A named function expression with defaults, defined and called in try.
        let source5 = "try { g=function fact(n, acc=1) { if n == 0 { return acc } return fact(n-1, acc=acc*n) } y=g(5) } catch e { y=e.message }\ny";
        assert_eq!(eval_repr(source5), "120");
        // An elif expression is a valid default expression.
        let source6 = "function f(a=if false { 1 } elif true { 2 } else { 3 }) { return a };[f(), f(9)]";
        assert_eq!(eval_repr(source6), "[2, 9]");
    }

    #[test]
    fn global_container_mutation_from_function_persists() {
        assert_repr(r#"
g = [1]
function f() {
  g.append(2)
  g[0] = 99
  return g
}
f()
g
"#, "[99, 2]");
        assert_number(r#"
m = {}
function f() { m["k"] = 7 }
f()
m["k"]
"#, 7.0);
    }

    #[test]
    fn global_container_mutation_is_cow_isolated_from_alias() {
        assert_repr(r#"
g = [1]
h = g
function f() { g.append(2) }
f()
h
"#, "[1]");
    }

    #[test]
    fn captured_index_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [1, 2]
  function inner() { xs[0] = 99 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn captured_key_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  m = {"k": 1}
  function inner() { m.k = 2 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'm' (captured by value; use a cell)");
    }

    #[test]
    fn captured_compound_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [10]
  function inner() { xs[0] += 5 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn captured_mutating_methods_are_read_only() {
        assert_error(r#"
function outer() {
  xs = [1]
  function inner() { xs.append(2) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
        assert_error(r#"
function outer() {
  xs = [1]
  function inner() { return xs.pop() }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
        assert_error(r#"
function outer() {
  m = {}
  function inner() { m.set("k", 1) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'm' (captured by value; use a cell)");
    }

    #[test]
    fn captured_sort_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [3, 1, 2]
  function inner() { xs.sort() }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn mutating_method_through_captured_place_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [[1]]
  function inner() { xs[0].append(2) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn read_only_methods_on_captured_values_are_allowed() {
        assert_repr(r#"
function outer() {
  xs = [1, 2, 3]
  m = {"a": 5}
  s = "hi"
  function inner() {
    return [xs.length(), xs.get(1), m.get("a"), m.keys().length(), s.upper(), xs.copy().length()]
  }
  return inner()
}
outer()
"#, "[3, 2, 5, 1, \"HI\", 3]");
    }

    #[test]
    fn copy_of_captured_value_is_locally_mutable() {
        assert_repr(r#"
function outer() {
  xs = [1, 2]
  function inner() {
    ys = xs.copy()
    ys.append(3)
    return ys
  }
  return [inner(), xs]
}
outer()
"#, "[[1, 2, 3], [1, 2]]");
    }

    #[test]
    fn place_assignment_to_uninitialized_local_errors() {
        assert_error(r#"
function f() {
  xs[0] = 1
  xs = [9]
  return xs
}
f()
"#, "local variable 'xs' is used before assignment");
    }

    #[test]
    fn compound_place_assignment_updates_local_and_global() {
        assert_repr(r#"
function f() {
  xs = [10]
  xs[0] += 5
  return xs
}
f()
"#, "[15]");
        assert_repr(r#"
g = [10]
function f() { g[0] += 5 }
f()
g
"#, "[15]");
    }

    #[test]
    fn local_mutating_methods_and_sort_persist() {
        assert_repr(r#"
function f() {
  xs = [3, 1, 2]
  xs.sort()
  xs.append(4)
  return xs
}
f()
"#, "[1, 2, 3, 4]");
        assert_repr(r#"
g = [3, 1, 2]
function f() { g.sort() }
f()
g
"#, "[1, 2, 3]");
    }


    #[test]
    fn destructuring_binds_nested_locals() {
        assert_number(r#"
function f() {
  [a, [b, c]] = [1, [2, 3]]
  return a + b + c
}
f()
"#, 6.0);
        assert_number(r#"
[a, [b, c]] = [1, [2, 3]]
a + b + c
"#, 6.0);
    }

    #[test]
    fn destructuring_errors_are_exact() {
        assert_error("[a, b] = 5", "cannot destructure 5 (type number) as a list");
        assert_error("[a, b] = [1, 2, 3]", "cannot destructure list of length 3 into 2 names");
        assert_error("[a, [b, c]] = [1, [2]]", "cannot destructure list of length 1 into 2 names");
        assert_error("[a, [b, c]] = [1, 2]", "cannot destructure 2 (type number) as a list");
    }

    #[test]
    fn destructuring_evaluates_rhs_first_and_binds_locals() {
        assert_repr(r#"
log = []
function rhs() {
  log.append(1)
  return [10, 20]
}
[a, b] = rhs();
result = [log, a, b]
result
"#, "[[1], 10, 20]");
        assert_number(r#"
x = 99
function f() {
  [x, y] = [1, 2]
  return x + y
}
f()
"#, 3.0);
    }

    #[test]
    fn destructuring_read_before_assignment_is_uninitialized_local() {
        assert_error(r#"
v = 99
function f() {
  result = v;
  [v] = [1]
  return result
}
f()
"#, "local variable 'v' is used before assignment");
    }

    #[test]
    fn invalid_destructuring_pattern_ast_is_rejected() {
        let stmt = Stmt {
            line: 1,
            kind: StmtKind::Assign {
                target: Box::new(Expr {
                    line: 1,
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(1)) }]),
                }),
                op: AssignOp::Set,
                value: Expr {
                    line: 1,
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(2)) }]),
                },
            },
        };
        let mut interp = Interpreter::new();
        let e = interp.run(&[stmt]).unwrap_err();
        assert!(e.msg().contains("invalid destructuring pattern"), "{}", e.msg());
    }

    #[test]
    fn invalid_assignment_target_ast_is_rejected() {
        let stmt = Stmt {
            line: 1,
            kind: StmtKind::Assign {
                target: Box::new(Expr {
                    line: 1,
                    kind: ExprKind::Call(Box::new(Expr { line: 1, kind: ExprKind::Var("f".to_string()) }), vec![]),
                }),
                op: AssignOp::Set,
                value: Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(2)) },
            },
        };
        let mut interp = Interpreter::new();
        let e = interp.run(&[stmt]).unwrap_err();
        assert!(e.msg().contains("invalid assignment target"), "{}", e.msg());
    }

    #[test]
    fn non_rooted_place_assignment_is_invalid_target() {
        assert_error(r#"
function make() { return [1, 2] }
make()[0] = 99
"#, "invalid assignment target");
    }

    #[test]
    fn builtin_only_and_undefined_roots_are_not_places() {
        assert_error("print[0] = 99", "undefined variable 'print'");
        assert_error("print.foo = 99", "undefined variable 'print'");
        assert_error("missing[0] = 99", "undefined variable 'missing'");
    }

    #[test]
    fn place_assignment_evaluation_order_rhs_then_indices_left_to_right() {
        assert_repr(r#"
log = []
function rhs() {
  log.append("rhs")
  return 99
}
function idx1() {
  log.append("i1")
  return 0
}
function idx2() {
  log.append("i2")
  return 1
}
a = [[0, 0], [0, 0]]
a[idx1()][idx2()] = rhs()
log
"#, "[\"rhs\", \"i1\", \"i2\"]");
    }

    #[test]
    fn place_assignment_path_copies_for_cow_isolation() {
        assert_repr(r#"
a = [[1, 2], [3]]
b = a
b[0][1] = 99;
[a, b]
"#, "[[[1, 2], [3]], [[1, 99], [3]]]");
    }

    #[test]
    fn intermediate_and_final_place_errors() {
        assert_error(r#"
m = {}
m["k"][0] = 1
"#, "key not found: \"k\"");
        assert_error("a = [1]\na[5] = 2", "index out of bounds: 5 (length 1)");
        assert_error(r#"
s = "hi"
s[0] = "x"
"#, "strings are immutable: cannot assign to a string index");
        assert_error(r#"
s = "hi"
s[0].x = 1
"#, "cannot mutate through a string index (strings are immutable)");
    }

    #[test]
    fn map_final_place_assignment_inserts_new_key() {
        assert_number(r#"
m = {}
m["k"] = 1
m["k"]
"#, 1.0);
    }

    #[test]
    fn loop_variable_remains_bound_after_loop() {
        assert_repr(r#"
function f() {
  total = 0
  for x in [1, 2, 3] { total += x }
  return [total, x]
}
f()
"#, "[6, 3]");
        assert_number(r#"
for x in [1, 2] {}
x
"#, 2.0);
    }

    #[test]
    fn loop_variable_is_static_local_before_loop() {
        assert_error(r#"
x = 99
function f() {
  result = x
  for x in [1] {}
  return result
}
f()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn for_pattern_destructuring_remains_bound() {
        assert_repr(r#"
function f() {
  total = 0
  for [a, b] in [[1, 2], [3, 4]] { total += a + b }
  return [total, a, b]
}
f()
"#, "[10, 3, 4]");
    }

    #[test]
    fn no_block_scope_if_bindings_remain_in_frame() {
        assert_number(r#"
function f() {
  if true { y = 5 }
  return y
}
f()
"#, 5.0);
        assert_number(r#"
function f() {
  n = 0
  while n < 1 {
    z = 9
    n += 1
  }
  return z
}
f()
"#, 9.0);
    }

    #[test]
    fn nested_function_bindings_do_not_leak_to_enclosing() {
        assert_error(r#"
function outer() {
  function inner() {
    z = 5
    return z
  }
  inner()
  return z
}
outer()
"#, "undefined variable 'z'");
    }

    #[test]
    fn nested_function_name_is_enclosing_local_before_definition() {
        assert_error(r#"
function outer() {
  result = inner
  function inner() { return 1 }
  return result
}
outer()
"#, "local variable 'inner' is used before assignment");
    }

    #[test]
    fn builtins_can_be_shadowed_by_parameters_and_locals() {
        assert_number(r#"
function f(print) { return print }
f(42)
"#, 42.0);
        assert_number(r#"
function g() {
  length = 5
  return length
}
g()
"#, 5.0);
    }

    #[test]
    fn uninitialized_local_never_falls_back_to_builtin() {
        assert_error(r#"
function f() {
  x = print
  print = 42
  return x
}
f()
"#, "local variable 'print' is used before assignment");
    }

    #[test]
    fn builtin_is_a_first_class_value() {
        assert_repr(r#"
p = print
p
"#, "<builtin print>");
    }


    #[test]
    fn retained_cells_scaling_is_linear_in_collector_work() {
        let mut interp = Interpreter::new();
        interp.register_bundled_modules().expect("bundled modules");
        let src = "from std.cell import cell\ncells = []\nfor i in range(4000) { cells.append(cell(i)) }\ns = 0\nfor c in cells { s += c.get() }\ns";
        let tokens = lexer::lex(src).expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        let value = interp.run_repl(&stmts).expect("run").expect("trailing value");
        assert_eq!(value, Value::int(7_998_000));
        assert_eq!(interp.live_cell_count(), 4000, "every retained cell stays reachable");
        // Deterministic scaling evidence (#51): full sweeps are
        // geometrically spaced (dozens, not 4000/16=250), nursery
        // sweeps carry the frequent trigger, and total discovered
        // graph nodes stay linear in N (the old full sweep every
        // 16 creations visited ~N^2/32 nodes).
        assert!(interp.scoped_sweep_count() <= 20, "full sweeps: {}", interp.scoped_sweep_count());
        assert!(interp.collector.nursery_sweep_count() > 0, "nursery sweeps must engage for large heaps");
        let visited = interp.scoped_collector_nodes_visited();
        assert!(visited <= 8 * 4000, "nodes visited {visited} must stay linear for 4000 retained cells");
    }

    #[test]
    fn loaded_module_index_preserves_first_match() {
        let loaded = vec![
            LoadedModule { id: 7, stmts: Vec::new(), decls: Vec::new() },
            LoadedModule { id: 3, stmts: Vec::new(), decls: Vec::new() },
            LoadedModule { id: 7, stmts: Vec::new(), decls: Vec::new() },
        ];
        let by_id = loaded_module_index(&loaded);
        assert_eq!(by_id.len(), 2);
        assert_eq!(by_id[&7], 0, "duplicate id keeps the first entry, as the old linear search did");
        assert_eq!(by_id[&3], 1);
    }

    #[test]
    fn module_init_planning_scales_linearly_with_module_count() {
        use std::time::{Duration, Instant};
        // Wide diamond: root imports COUNT leaves, every leaf imports
        // one shared base. `loaded` is in reverse visitation order
        // (leaves COUNT..1, base, root) — the worst case for the old
        // per-module linear scan of `loaded` (quadratic in COUNT).
        const COUNT: usize = 50_000;
        const BASE: usize = COUNT + 1;
        fn decl(binding: &str, dep: usize) -> ImportDeclInfo {
            ImportDeclInfo {
                dotted: format!("m{dep}"),
                kind: ImportKind::Import { binding: binding.to_string() },
                dep_id: Some(dep),
            }
        }
        let mut interp = Interpreter::new();
        for i in 1..=BASE {
            interp.loader.modules.push(ModuleEnv::new(format!("m{i}"), Rc::from(format!("test:{i}").as_str()), None));
        }
        let mut loaded: Vec<LoadedModule> = Vec::with_capacity(COUNT + 2);
        for dep in (1..=COUNT).rev() {
            loaded.push(LoadedModule { id: dep, stmts: Vec::new(), decls: vec![decl("base", BASE)] });
        }
        loaded.push(LoadedModule { id: BASE, stmts: Vec::new(), decls: Vec::new() });
        let mut root_decls = Vec::with_capacity(COUNT);
        for dep in 1..=COUNT {
            root_decls.push(decl(&format!("m{dep}"), dep));
        }
        loaded.push(LoadedModule { id: 0, stmts: Vec::new(), decls: root_decls });

        let started = Instant::now();
        let steps = interp.module_init_steps(&mut loaded, 0);
        let elapsed = started.elapsed();
        eprintln!("module_init_steps COUNT={COUNT} elapsed={elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "init planning must stay linear in module count, took {elapsed:?}");

        // Dependency-first order, shared base exactly once (planned
        // dedupe), leaves in decl order, root last.
        let runs: Vec<usize> = steps.iter().filter_map(|s| match s {
            vm::InitStep::Run { module_id, .. } => Some(*module_id),
            _ => None,
        }).collect();
        let freezes: Vec<usize> = steps.iter().filter_map(|s| match s {
            vm::InitStep::Freeze { module_id } => Some(*module_id),
            _ => None,
        }).collect();
        let mut expected_runs: Vec<usize> = Vec::with_capacity(COUNT + 2);
        expected_runs.push(BASE);
        expected_runs.extend(1..=COUNT);
        expected_runs.push(0);
        assert_eq!(runs, expected_runs);
        assert_eq!(freezes, expected_runs, "each module freezes right after its run, in run order");
        let binds: Vec<(usize, usize)> = steps.iter().filter_map(|s| match s {
            vm::InitStep::Bind { importer, decl } => Some((*importer, decl.dep_id.expect("resolved dep"))),
            _ => None,
        }).collect();
        assert_eq!(binds.len(), 2 * COUNT, "one bind per import edge (root->leaf and leaf->base)");
        assert_eq!(binds[0], (1, BASE));
        assert_eq!(binds[1], (0, 1));
        assert_eq!(binds[2], (2, BASE));
        assert_eq!(binds[3], (0, 2));
        assert_eq!(*binds.last().expect("binds present"), (0, COUNT));
        assert_eq!(binds.iter().filter(|b| b.1 == BASE).count(), COUNT, "every leaf binds the shared base");
        assert_eq!(steps.len(), 4 * COUNT + 4);
    }

    #[test]
    fn evict_uninitialized_from_module_cache_keeps_initialized_and_root() {
        let mut interp = Interpreter::new();
        for i in 1..=3 {
            interp.loader.modules.push(ModuleEnv::new(format!("m{i}"), Rc::from(format!("test:{i}").as_str()), None));
        }
        interp.loader.modules[2].initialized = true;
        interp.loader.module_cache.insert("repl:root".to_string(), 0);
        interp.loader.module_cache.insert("test:1".to_string(), 1);
        interp.loader.module_cache.insert("test:1-alias".to_string(), 1);
        interp.loader.module_cache.insert("test:2".to_string(), 2);
        interp.loader.module_cache.insert("test:3".to_string(), 3);
        interp.evict_uninitialized_from_module_cache(&[0, 1, 2, 3]);
        assert_eq!(interp.loader.module_cache.len(), 2, "only root and the initialized module stay cached");
        assert_eq!(interp.loader.module_cache.get("repl:root"), Some(&0));
        assert_eq!(interp.loader.module_cache.get("test:2"), Some(&2));
    }

    #[test]
    fn nursery_sweep_reclaims_new_cycle_under_large_retained_heap() {
        let mut interp = Interpreter::new();
        interp.register_bundled_modules().expect("bundled modules");
        let run = |interp: &mut Interpreter, src: &str| {
            let tokens = lexer::lex(src).expect("lex");
            let stmts = parser::parse(tokens).expect("parse");
            interp.run_repl(&stmts).expect("run");
        };
        run(&mut interp, "from std.cell import cell\ncells = []\nfor i in range(300) { cells.append(cell(i)) }");
        assert_eq!(interp.live_cell_count(), 300);
        // A fresh self-cycle dropped under a large retained heap is
        // young garbage: the next nursery sweep (triggered by the
        // following 16 creations) must reclaim it, not wait for a
        // full sweep, and must not touch the retained cells.
        run(&mut interp, "g = cell(none)\ng.set(g)\ng = none\nfor i in range(16) { cells.append(cell(i)) }");
        assert_eq!(interp.live_cell_count(), 316, "young cycle reclaimed, retained cells intact");
    }

    #[test]
    fn handle_free_script_pays_no_collector_work() {
        let mut interp = Interpreter::new();
        interp.register_bundled_modules().expect("bundled modules");
        let tokens = lexer::lex("xs = [1, 2, 3]\nxs.append(4)\nxs.length()").expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        let value = interp.run_repl(&stmts).expect("run").expect("trailing value");
        assert_eq!(value, Value::int(4));
        assert_eq!(interp.collector.cell_sweep_count(), 0);
        assert_eq!(interp.collector.nursery_sweep_count(), 0);
        assert_eq!(interp.scoped_collector_nodes_visited(), 0);
        assert!(interp.collector.nursery_cells.is_empty() && interp.collector.nursery_tasks.is_empty() && interp.collector.nursery_channels.is_empty());
    }

    #[test]
    fn cell_free_deep_registration_is_gated_and_free() {
        let mut interp = Interpreter::new();
        // No cell has ever existed: container results (native/host
        // boundaries) must not be scanned, allocated for, or registered.
        interp.register_cells_deep(&Value::int(1));
        interp.register_cells_deep(&Value::list(vec![Value::int(1), Value::list(vec![Value::int(2)])]));
        interp.register_cells_deep(&Value::str("x"));
        assert!(interp.collector.live_cells.is_empty());
        assert_eq!(interp.collector.cell_creations_since_sweep, 0);
        assert!(!interp.collector.cells_ever_existed);
        // A top-level cell still registers O(1) and flips the gate.
        let top = Value::cell(Value::int(1));
        interp.register_cells_deep(&top);
        assert!(interp.collector.cells_ever_existed);
        assert_eq!(interp.live_cell_count(), 1);
        // Re-registering a known handle is a no-op for the trigger.
        let known = Value::cell(Value::int(2));
        interp.register_cell_value(&known);
        let creations = interp.collector.cell_creations_since_sweep;
        interp.register_cell_value(&known);
        interp.register_cell_value(&known);
        assert_eq!(interp.collector.cell_creations_since_sweep, creations);
    }

    #[test]
    fn scoped_sweep_armed_preserves_per_kind_thresholds() {
        // #152: the single armed bool must reproduce the former
        // `any single per-kind counter >= 16` trigger exactly. Mixed
        // creations summing past 16 do NOT arm; the 16th creation of
        // one kind does, for each kind independently.
        let mut interp = Interpreter::new();
        let mut cells = Vec::new();
        for _ in 0..15 {
            let c = Value::cell(Value::None);
            interp.register_cell_value(&c);
            cells.push(c);
        }
        let mut tasks = Vec::new();
        for _ in 0..15 {
            tasks.push(interp.vm_make_task(vm::TaskKind::ModuleInit, false));
        }
        assert_eq!(interp.collector.cell_creations_since_sweep, 15);
        assert_eq!(interp.collector.task_creations_since_sweep, 15);
        assert!(!interp.collector.scoped_sweep_armed, "15 cells + 15 tasks must not arm");
        interp.maybe_collect_scoped_cycles();
        assert_eq!(interp.collector.cell_sweep_count(), 0);
        assert_eq!(interp.collector.nursery_sweep_count(), 0);
        assert!(!interp.collector.scoped_sweep_armed);
        // The 16th cell arms; the safepoint sweep disarms and resets
        // every per-kind counter together.
        let c = Value::cell(Value::None);
        interp.register_cell_value(&c);
        cells.push(c);
        assert!(interp.collector.scoped_sweep_armed);
        interp.scoped_cycle_safepoint();
        assert!(!interp.collector.scoped_sweep_armed);
        assert_eq!(interp.collector.cell_creations_since_sweep, 0);
        assert_eq!(interp.collector.task_creations_since_sweep, 0);
        assert_eq!(interp.collector.channel_creations_since_sweep, 0);
        // Tasks arm independently on their own 16th registration
        // (already-registered handles from before the reset do not
        // recount).
        for n in 1..=16 {
            tasks.push(interp.vm_make_task(vm::TaskKind::ModuleInit, false));
            assert_eq!(interp.collector.scoped_sweep_armed, n == 16, "after {n} new tasks");
        }
        drop(cells);
        drop(tasks);

        // Channels arm independently on their 16th adoption.
        let mut interp2 = Interpreter::new();
        let mut channels = Vec::new();
        for id in 0..16u64 {
            let ch = Value::channel_with_capacity(987_000 + id, 1);
            interp2.note_channel_value(&ch);
            channels.push(ch);
            assert_eq!(interp2.collector.scoped_sweep_armed, id == 15, "after {} channels", id + 1);
        }
        assert_eq!(interp2.collector.channel_creations_since_sweep, 16);
        drop(channels);
    }

    #[test]
    fn internal_module_init_task_does_not_open_deep_scan_gate() {
        // #85: the internal ModuleInit root task lives in `tasks` for
        // the whole script, so gating on `tasks.is_empty()` forced a
        // deep scan (HashSet + Vec growth) of every compound native/
        // host result. With only that internal task present, container
        // results must not be scanned at all: the #61 pop counter is
        // the deterministic witness (the scan loop is the only place
        // the scratch seen set/stack grow).
        let mut interp = Interpreter::new();
        let _root = interp.vm_make_task(vm::TaskKind::ModuleInit, true);
        assert!(!interp.tasks.is_empty(), "internal root task is registered");
        assert!(!interp.has_user_tasks(), "internal tasks never count as user tasks");
        assert_eq!(interp.collector.user_task_registrations, 0);
        interp.register_cells_deep(&Value::list(vec![Value::int(1), Value::list(vec![Value::int(2)])]));
        interp.register_cells_deep(&Value::str("x"));
        assert_eq!(interp.collector.deep_registration_nodes_visited(), 0, "no scan ran for a handle-free container");
        assert!(interp.collector.live_cells.is_empty());
    }

    #[test]
    fn user_task_registration_opens_deep_scan_and_registers_nested_handles() {
        // #85 correctness: once a user task exists, compound results
        // are scanned again and nested bare tasks are registered at
        // the boundary exactly as before the gate fix.
        let mut interp = Interpreter::new();
        let _user = interp.vm_make_task(vm::TaskKind::YieldNow, false);
        assert_eq!(interp.collector.user_task_registrations, 1);
        assert!(interp.has_user_tasks());
        assert_eq!(interp.live_task_count(), 1);
        let bare = Value::task(987_654_321);
        let nested = Value::list(vec![Value::int(1), bare]);
        let before = interp.collector.deep_registration_nodes_visited();
        interp.register_cells_deep(&nested);
        assert!(interp.collector.deep_registration_nodes_visited() > before, "scan ran once a user task exists");
        assert_eq!(interp.live_task_count(), 2, "nested bare task registered as an orphan shell");
        // A native-returned cell nested in a container registers too.
        let cell = Value::cell(Value::int(7));
        let with_cell = Value::list(vec![cell]);
        interp.register_cells_deep(&with_cell);
        assert_eq!(interp.live_cell_count(), 1);
        drop(with_cell);
    }

    #[test]
    fn cell_and_channel_nested_in_native_result_register_via_epoch_gate() {
        // #85 correctness for the epoch path: a first cell/channel
        // arriving nested inside a native/host container (none ever
        // registered here, no user tasks) still registers, because
        // construction on this thread bumped the creation epoch.
        let mut interp = Interpreter::new();
        assert_eq!(interp.collector.user_task_registrations, 0);
        let cell = Value::cell(Value::int(3));
        let with_cell = Value::list(vec![Value::list(vec![cell])]);
        interp.register_cells_deep(&with_cell);
        assert_eq!(interp.live_cell_count(), 1);
        assert!(interp.collector.cells_ever_existed);
        drop(with_cell);
        let ch = Value::channel_with_capacity(987_660, 1);
        let shared = ch.as_channel_shared().expect("channel shared core");
        assert_eq!(shared.external_ref_count(), 1, "creation charge only");
        let with_ch = Value::list(vec![ch]);
        interp.register_cells_deep(&with_ch);
        assert!(interp.collector.channels_ever_existed);
        assert_eq!(interp.collector.live_channels.len(), 1);
        assert_eq!(shared.external_ref_count(), 1, "native-boundary noting never charges an external reference");
    }

    #[test]
    fn divmod_loop_script_correct_and_scan_free() {
        // #85 trigger script: no cells/channels/user tasks, so the
        // 10,000 compound divmod results must not deep-scan. Warm up
        // first so one-time import/module work is outside the delta.
        let mut interp = Interpreter::new();
        interp.register_bundled_modules().expect("bundled modules");
        let run = |interp: &mut Interpreter, src: &str| {
            let tokens = lexer::lex(src).expect("lex");
            let stmts = parser::parse(tokens).expect("parse");
            interp.run_repl(&stmts).expect("run")
        };
        let _ = run(&mut interp, "from std.math import divmod\ns = 0\nfor i in range(3) { pair = divmod(i + 1, 3); s += pair[0] + pair[1] }\ns");
        let before = interp.collector.deep_registration_nodes_visited();
        let value = run(&mut interp, "s = 0\nfor i in range(10000) { pair = divmod(i + 1, 3); s += pair[0] + pair[1] }\ns").expect("trailing value");
        let expected: i64 = (1..=10_000).map(|i: i64| i / 3 + i % 3).sum();
        assert_eq!(value, Value::int(expected));
        assert_eq!(interp.collector.user_task_registrations, 0);
        assert_eq!(interp.collector.deep_registration_nodes_visited(), before, "divmod results were not deep-scanned");
    }

    #[test]
    fn adopt_roots_shares_seen_across_aliased_roots_and_charges_once() {
        // #61: R roots aliasing one shared graph must be adopted in
        // O(distinct nodes + roots), with each distinct channel
        // wrapper charged exactly once and every distinct cell
        // registered, however many roots reach it.
        let mut interp = Interpreter::new();
        let ch = Value::channel_with_capacity(987_654, 1);
        let shared_ch = ch.as_channel_shared().expect("channel shared core");
        assert_eq!(shared_ch.external_ref_count(), 1, "creation charge only");
        let ch2 = Value::channel_with_capacity(987_655, 1);
        let shared_ch2 = ch2.as_channel_shared().expect("channel shared core");
        // Shared graph: 64 scalars + cell(ch) + ch itself.
        let cell_a = Value::cell(ch.clone());
        let mut items: Vec<Value> = (0..64).map(Value::int).collect();
        items.push(cell_a.clone());
        items.push(ch.clone());
        let shared = Value::list(items);
        // Distinct cell wrapping a DISTINCT channel wrapper.
        let cell_b = Value::cell(ch2.clone());

        // 32 aliased roots of the shared graph, a bare-cell root
        // whose interior the shared graph already covers, a bare
        // channel root, the distinct cell, and one more alias
        // standing in for the callable/arg roots of a transfer.
        let mut roots: Vec<&Value> = Vec::new();
        for _ in 0..32 {
            roots.push(&shared);
        }
        roots.push(&cell_a);
        roots.push(&ch);
        roots.push(&cell_b);
        roots.push(&shared);
        interp.adopt_values_deep_roots(&roots);

        // Exactly one charge per distinct wrapper despite the
        // aliasing; both distinct cells registered.
        assert_eq!(shared_ch.external_ref_count(), 2, "aliased wrapper charged once");
        assert_eq!(shared_ch2.external_ref_count(), 2, "distinct wrapper charged once");
        assert_eq!(interp.live_channel_count(), 2);
        assert_eq!(interp.live_cell_count(), 2);
        // Exact scan work: first shared root pops the list, its 66
        // children, and cell_a's interior channel (68); each further
        // aliased list root pops once (31 + final 1); the bare-cell
        // root pops once (interior already seen); the bare channel
        // root pops nothing; cell_b pops itself + interior (2).
        // Total 68 + 32 + 1 + 0 + 2 = 103. Per-root adoption would
        // have rescanned the 68-node graph for every aliased root.
        assert_eq!(interp.collector.deep_registration_nodes_visited(), 103);
        assert!(interp.collector.deep_registration_nodes_visited() < 68 * 32 / 4);

        // Interpreter drop releases each charge exactly once; the
        // creation charges held by these test values remain.
        drop(interp);
        assert_eq!(shared_ch.external_ref_count(), 1);
        assert_eq!(shared_ch2.external_ref_count(), 1);
    }

    #[test]
    fn builtin_only_root_mutating_method_calls_are_undefined() {
        for source in [
            "print.append(1)",
            "print.push(1)",
            "print.extend([1])",
            "print.pop()",
            "print.insert(0, 1)",
            "print.remove(1)",
            "print.clear()",
            "print.set(\"k\", 1)",
            "print.sort()",
        ] {
            assert_error(source, "undefined variable 'print'");
        }
    }

    #[test]
    fn bound_builtin_name_mutating_methods_work() {
        assert_repr(r#"
print = [1]
print.append(2)
print
"#, "[1, 2]");
        assert_repr(r#"
function f(print) {
  print.append(2)
  return print
}
f([1])
"#, "[1, 2]");
        assert_repr(r#"
function f() {
  print = [1]
  print.append(2)
  return print
}
f()
"#, "[1, 2]");
    }



    fn display_of(source: &str) -> String {
        let value = run_source(source).unwrap_or_else(|e| panic!("run failed: {e}")).expect("value");
        format!("{value}")
    }

    #[test]
    fn elif_statement_selects_each_branch_and_else() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three"), (4, "other")] {
            let source = format!(
                "x = {x}\nresult = \"unset\"\nif x == 1 {{\n  result = \"one\"\n}} elif x == 2 {{\n  result = \"two\"\n}} elif x == 3 {{\n  result = \"three\"\n}} else {{\n  result = \"other\"\n}}\nresult"
            );
            assert_eq!(display_of(&source), expected, "x={x}");
        }
    }

    #[test]
    fn bitwise_and_numbers_with_newline_continuations() {
        // Trailing bitwise/shift operators continue onto the next line.
        assert_int("x = 5 &\n3\nx", 1);
        assert_int("x = 1 |\n2 & 3\nx", 3);
        assert_int("x = 1 <<\n4\nx", 16);
        assert_int("x = 256 >>\n4\nx", 16);
        assert_int("x = ~\n5\nx", -6);
        assert_int("x = 9007199254740992 +\n1\nx", 9007199254740993);
        // Inside parentheses newlines are ignored, even before an operator.
        assert_int("x = (5 &\n3)\nx", 1);
        assert_int("x = (1\n| 2)\nx", 3);
        // Fluent chains on following lines compose with number results.
        assert_int("x = \" 42 \"\n.strip()\n.length()\nx", 2);
        assert_display("x = 4 /\n2\nx", "2");
        assert_display("x = 1 <\n2\nx", "true");
        // A leading bitwise/comparison operator does not continue the statement.
        assert_error("x = 5\n& 3\nx", "expected expression");
        assert_error("x = 1\n| 2\nx", "expected expression");
        // Chaining is still rejected across newlines.
        assert_error("x = 1 <\n2 <\n3\nx", "comparison operators cannot be chained");
        assert_error("x = 1 ==\n1 ==\ntrue\nx", "comparison operators cannot be chained");
    }
    #[test]
    fn bytes_values_are_exact_integers_and_keys() {
        assert_int("b = b\"\\x00\\xff\"\nb[1]", 255);
        assert_int("b\"\\xff\"[0] & 15", 15);
        assert_int("length(b\"abc\")", 3);
        assert_int("enumerate(b\"ab\")[1][0]", 1);
        assert_int("enumerate(b\"ab\")[1][1]", 98);
        assert_eq!(eval_repr("b = b\"ab\" + b\"cd\"\nb"), "b\"abcd\"");
        assert_eq!(eval_repr("l = [b\"b\", b\"a\"]\nl.sort()\nl"), "[b\"a\", b\"b\"]");
        assert_display("m = {b\"k\": 1}\nm[b\"k\"]", "1");
        assert_eq!(eval_repr("b = bytes([65.0, 66])\nb"), "b\"AB\"");
        assert_error("b = bytes([256])", "byte value must be in 0..255");
        assert_error("b = bytes([1.5])", "byte must be an integer");
    }
    #[test]
    fn numeric_defaults_and_keyword_arguments() {
        assert_int("function f(x=1, y=0.5) { return x }\nf()", 1);
        assert_float("function f(x=1, y=0.5) { return y }\nf()", 0.5);
        assert_eq!(eval_repr("function f(x=1, y=0.5) { return [x, y] }\nf(x=9007199254740993)"), "[9007199254740993, 0.5]");
        assert_eq!(eval_repr("function f(x=1, y=0.5) { return [x, y] }\nf(y=2.5)"), "[1, 2.5]");
        assert_int("function f(a=2, b=a * 3) { return b }\nf()", 6);
        assert_int("function f(a=2, b=a * 3) { return b }\nf(a=9007199254740993)", 27021597764222979);
        // Keyword binding failures carry the arity kind (SPEC 6.3).
        for (stmt, expected) in [
            ("function f(a) { return a }\nx = f(zz=2)", "arity:function 'f' got an unexpected keyword argument 'zz'"),
            ("function f(a, b=2) { return a }\nx = f(1, a=5)", "arity:function 'f' got multiple values for argument 'a'"),
            ("function f(a, b) { return a }\nx = f(1)", "arity:function 'f' missing required argument(s): 'b'"),
            ("x = length([1], extra=2)", "arity:length() does not accept keyword arguments"),
        ] {
            let source = format!(
                "s = \"\"\ntry {{ {} }} catch e {{ s = e.kind + \":\" + e.message }}\ns",
                stmt
            );
            assert_eq!(eval_display(&source), expected, "source: {}", source);
        }
    }
    #[test]
    fn chained_comparisons_are_rejected_through_interpreter() {
        let cases: &[(&str, &str)] = &[
            ("1 < 2 < 3", "1:7: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("a < b == c", "1:7: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("a == b < c", "1:8: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("x in ys in zs", "1:9: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("not a == b == c", "1:12: comparison operators cannot be chained; use parentheses to group comparisons"),
            (
                "a = 1\nb = 2\nc = 3\na == b == c",
                "4:8: comparison operators cannot be chained; use parentheses to group comparisons",
            ),
        ];
        for &(source, expected) in cases {
            let err = run_source(source).unwrap_err();
            assert_eq!(err.msg(), expected, "source: {:?}", source);
        }
    }
    #[test]
    fn normal_comparisons_equality_and_membership_still_work() {
        let cases: &[(&str, bool)] = &[
            ("1 < 2", true),
            ("2 <= 2", true),
            ("3 > 4", false),
            ("3 >= 3", true),
            ("1 != 2", true),
            ("1 == 1", true),
            ("1 + 2 == 3", true),
            ("2 * 3 > 5", true),
            ("1 + 2 < 3 + 4", true),
            ("1 < 2 and 2 < 3", true),
            ("1 < 2 and 3 < 2", false),
            ("not 1 == 1", false),
            ("not 1 == 2", true),
            ("not 1 in [1, 2]", false),
            ("2 in [1, 2, 3]", true),
            ("4 in [1, 2, 3]", false),
            ("ys = [1, 2]\n2 in ys and 1 in ys", true),
            ("\"a\" in \"abc\"", true),
        ];
        for &(source, expected) in cases {
            let value = run_source(source).unwrap().expect("value");
            assert!(
                matches!(value, Value::Bool(actual) if actual == expected),
                "{:?} evaluated to {}, expected {}",
                source,
                value.repr(),
                expected
            );
        }
    }

    #[test]
    fn for_loop_in_keyword_still_parses() {
        let value = run_source("total = 0\nfor x in [1, 2, 3] { total = total + x }\ntotal")
            .unwrap()
            .expect("value");
        assert!(matches!(value, Value::Number(Number::Int(6))), "{}", value.repr());
    }

    #[test]
    fn parenthesized_comparisons_still_work() {
        let cases: &[(&str, bool)] = &[
            ("(1 < 2) == true", true),
            ("(1 < 2) == false", false),
            ("(1 == 1) == true", true),
            ("not (1 == 1) == false", true),
            ("(2 in [1, 2]) == true", true),
            ("x = 3; (x == 3) == true", true),
            ("a = 1; b = 1; c = true; (a == b) == c", true),
        ];
        for &(source, expected) in cases {
            let value = run_source(source).unwrap().expect("value");
            assert!(
                matches!(value, Value::Bool(actual) if actual == expected),
                "{:?} evaluated to {}, expected {}",
                source,
                value.repr(),
                expected
            );
        }
    }

    fn nan_key_error(source: &str) {
        let err = run_source(source).unwrap_err();
        assert_eq!(err.msg(), "cannot use NaN as a map key", "source: {source}");
        assert_eq!(err.kind(), "value", "source: {source}");
    }

    fn nan_ok(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing expression value")
    }

    #[test]
    fn nan_map_keys_rejected_in_literals_and_indexing() {
        for source in [
            // Map literals: direct, nested list, map-as-key carrying NaN as a value.
            "m = {float(\"NaN\"): 1}",
            "m = {[float(\"NaN\")]: 1}",
            "m = {[1, [float(\"NaN\")]]: 1}",
            "m = {{\"a\": float(\"NaN\")}: 1}",
            "m = {{\"a\": [float(\"NaN\")]}: 1}",
            "m = {[{\"a\": float(\"NaN\")}]: 1}",
            "m = {\"a\": 1, float(\"NaN\"): 2}",
            // Index reads.
            "m = {\"a\": 1}\nm[float(\"NaN\")]",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]]",
            "m = {\"a\": 1}\nm[[1, [float(\"NaN\")]]]",
            "m = {\"a\": 1}\nm[{\"a\": float(\"NaN\")}]",
            // Index assignment: final and intermediate segments.
            "m = {\"a\": 1}\nm[float(\"NaN\")] = 2",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]] = 2",
            "m = {\"a\": 1}\nm[{\"b\": [float(\"NaN\")]}] = 2",
            "m = {\"a\": {\"b\": 1}}\nm[[float(\"NaN\")]][\"b\"] = 2",
            "m = {\"a\": {\"b\": 1}}\nm[\"a\"][[float(\"NaN\")]][\"b\"] = 2",
            // Compound assignment: final and intermediate segments.
            "m = {\"a\": 1}\nm[float(\"NaN\")] += 2",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]] += 2",
            "m = {\"a\": {\"b\": 1}}\nm[\"a\"][[float(\"NaN\")]][\"b\"] += 2",
            // Membership against a map.
            "m = {\"a\": 1}\nfloat(\"NaN\") in m",
            "m = {\"a\": 1}\n[float(\"NaN\")] in m",
            "m = {\"a\": 1}\n{\"x\": float(\"NaN\")} in m",
        ] {
            nan_key_error(source);
        }
    }

    #[test]
    fn nan_map_keys_rejected_in_map_methods() {
        for source in [
            "m = {\"a\": 1}\nm.get(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.get(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.get([float(\"NaN\")], 0)",
            "m = {\"a\": 1}\nm.set(float(\"NaN\"), 2)",
            "m = {\"a\": 1}\nm.set([1, float(\"NaN\")], 2)",
            "m = {\"a\": 1}\nm.set({\"x\": float(\"NaN\")}, 2)",
            "m = {\"a\": 1}\nm.contains(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.has([float(\"NaN\")])",
            "m = {\"a\": 1}\nm.pop(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.pop(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.remove(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.remove([float(\"NaN\")])",
            "m = {\"a\": {}}\nm[\"a\"].set(float(\"NaN\"), 1)",
            "m = {\"a\": {\"b\": 1}}\nm[[float(\"NaN\")]].get(\"b\")",
            "{}.get(float(\"NaN\"), 0)",
            "{}.set(float(\"NaN\"), 1)",
        ] {
            nan_key_error(source);
        }
    }

    #[test]
    fn nan_variable_keys_rejected_everywhere() {
        let prelude = "nan = float(\"NaN\")\n";
        for tail in [
            "m = {nan: 1}",
            "m = {[nan]: 1}",
            "m = {\"a\": 1}\nm[nan]",
            "m = {\"a\": 1}\nm[[nan]]",
            "d = {\"a\": 1}\nd[nan] = 1",
            "d = {\"a\": 1}\nd[[nan]] = 1",
            "d = {\"a\": 1}\nd[nan] += 1",
            "m = {\"a\": 1}\nnan in m",
            "m = {\"a\": 1}\nm.get(nan)",
            "m = {\"a\": 1}\nm.get(nan, 0)",
            "m = {\"a\": 1}\nm.set(nan, 1)",
            "m = {\"a\": 1}\nm.contains(nan)",
            "m = {\"a\": 1}\nm.has(nan)",
            "m = {\"a\": 1}\nm.pop(nan, 0)",
            "m = {\"a\": 1}\nm.remove(nan)",
        ] {
            nan_key_error(&format!("{prelude}{tail}"));
        }
    }

    #[test]
    fn nan_values_and_safe_keys_still_work() {
        // NaN as a map value, in a list, and in a nested map value is fine.
        assert!(matches!(nan_ok("m = {\"a\": float(\"NaN\")}\nm[\"a\"]"), Value::Number(n) if n.is_nan()));
        assert!(matches!(nan_ok("[float(\"NaN\"), 1][0]"), Value::Number(n) if n.is_nan()));
        assert!(matches!(nan_ok("m = {\"k\": {\"a\": float(\"NaN\")}}\nm[\"k\"][\"a\"]"), Value::Number(n) if n.is_nan()));
        // Safe composite keys: lists and maps without NaN.
        assert!(matches!(nan_ok("m = {[1, [2, 3]]: 5}\nm[[1, [2, 3]]]"), Value::Number(Number::Int(5))));
        assert!(matches!(nan_ok("m = {{\"a\": 1}: 5}\nm[{\"a\": 1}]"), Value::Number(Number::Int(5))));
        // Safe scalar keys: bool, none, string, non-integer float, function.
        assert!(matches!(nan_ok("m = {true: 1, none: 2, \"x\": 3, 1.5: 4}\nm[true] + m[none] + m[\"x\"] + m[1.5]"), Value::Number(Number::Int(10))));
        assert!(matches!(nan_ok("function f() { return 1 }\nm = {f: 7}\nm[f]"), Value::Number(Number::Int(7))));
        // Duplicate folding and ordinary map operations are unchanged.
        assert!(matches!(nan_ok("m = {\"a\": 1, \"a\": 2}\nm[\"a\"] + length(m)"), Value::Number(Number::Int(3))));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.get(\"missing\", 42)"), Value::Number(Number::Int(42))));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.contains(\"a\")"), Value::Bool(true)));
        assert!(matches!(nan_ok("m = {}\nm.set(\"a\", 3)\nm[\"a\"]"), Value::Number(Number::Int(3))));
        assert!(matches!(nan_ok("\"a\" in {\"a\": 1}"), Value::Bool(true)));
        // Equality and list membership are unchanged (NaN != NaN, not rejected).
        assert!(matches!(nan_ok("float(\"NaN\") == float(\"NaN\")"), Value::Bool(false)));
        assert!(matches!(nan_ok("[float(\"NaN\")] == [float(\"NaN\")]"), Value::Bool(false)));
        assert!(matches!(nan_ok("float(\"NaN\") in [float(\"NaN\")]"), Value::Bool(false)));
        assert!(matches!(nan_ok("{\"a\": float(\"NaN\")} == {\"a\": float(\"NaN\")}"), Value::Bool(false)));
    }

    #[test]
    fn non_map_nan_uses_keep_existing_errors() {
        let err = run_source("[10, 20][float(\"NaN\")]").unwrap_err();
        assert!(err.msg().contains("index must be an integer"), "{}", err.msg());
        let err = run_source("\"ab\"[float(\"NaN\")]").unwrap_err();
        assert!(err.msg().contains("index must be an integer"), "{}", err.msg());
        let err = run_source("{\"a\": 1}[\"b\"]").unwrap_err();
        assert!(err.msg().contains("key not found"), "{}", err.msg());
    }

    fn run_on(interp: &mut Interpreter, source: &str) -> IResult<Option<Value>> {
        let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        interp.run_repl(&stmts)
    }

    #[test]
    fn failed_nan_key_operations_do_not_mutate_the_map() {
        let mut interp = Interpreter::new();
        run_on(&mut interp, "d = {\"a\": 1}").unwrap();
        for source in [
            "d[float(\"NaN\")] = 2",
            "d[[float(\"NaN\")]] = 2",
            "d[float(\"NaN\")] += 2",
            "d.set(float(\"NaN\"), 2)",
            "d.pop(float(\"NaN\"), 0)",
            "d.remove(float(\"NaN\"), 0)",
        ] {
            let err = run_on(&mut interp, source).unwrap_err();
            assert_eq!(err.msg(), "cannot use NaN as a map key", "source: {source}");
            assert_eq!(err.kind(), "value", "source: {source}");
            let len = run_on(&mut interp, "length(d)").unwrap().expect("length");
            assert!(matches!(len, Value::Number(Number::Int(1))), "source: {source}");
            let a = run_on(&mut interp, "d[\"a\"]").unwrap().expect("d[a]");
            assert!(matches!(a, Value::Number(Number::Int(1))), "source: {source}");
        }
    }

    #[test]
    fn nan_key_validation_happens_after_rhs_and_index_evaluation() {
        // SPEC 6.5: RHS first, then index sub-expressions, then validation.
        let mut interp = Interpreter::new();
        run_on(
            &mut interp,
            "log = []\nfunction rhs() {\n  log.append(\"rhs\")\n  return 2\n}\nfunction idx() {\n  log.append(\"idx\")\n  return [float(\"NaN\")]\n}\nd = {}",
        )
        .unwrap();
        let err = run_on(&mut interp, "d[idx()] = rhs()").unwrap_err();
        assert_eq!(err.msg(), "cannot use NaN as a map key");
        assert_eq!(err.kind(), "value");
        let order = run_on(&mut interp, "log[0] + \",\" + log[1]").unwrap().expect("order");
        assert!(matches!(&order, Value::Str(s) if &**s == "rhs,idx"), "{}", order.repr());
        let len = run_on(&mut interp, "length(d)").unwrap().expect("length");
        assert!(matches!(len, Value::Number(Number::Int(0))));
    }

    #[test]
    fn elif_statement_without_else_and_first_truthy_wins() {
        assert_eq!(
            display_of("result = \"unset\"\nif true {\n  result = \"first\"\n} elif true {\n  result = \"elif\"\n} else {\n  result = \"else\"\n}\nresult"),
            "first"
        );
        assert_eq!(
            display_of("result = \"unset\"\nif false {\n  result = \"first\"\n} elif false {\n  result = \"elif\"\n}\nresult"),
            "unset"
        );
    }

    #[test]
    fn elif_expression_chains_and_missing_else_is_none() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three")] {
            let source = format!("x = {x}\ny = if x == 1 {{ \"one\" }} elif x == 2 {{ \"two\" }} elif x == 3 {{ \"three\" }} else {{ \"other\" }}\ny");
            assert_eq!(display_of(&source), expected, "x={x}");
        }
        assert_eq!(display_of("x = 9\ny = if x == 1 { \"one\" } elif x == 2 { \"two\" } else { \"other\" }\ny"), "other");
        let missing = run_source("y = if false { \"one\" } elif false { \"two\" }\ny").expect("run").expect("value");
        assert!(matches!(missing, Value::None), "{}", missing.repr());
        assert_eq!(display_of("y = if false { \"one\" } elif false { \"two\" }\ny"), "none");
    }

    #[test]
    fn elif_mixes_with_else_if_in_statements_and_expressions() {
        assert_eq!(
            display_of("x = 3\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n} else if x == 2 {\n  result = \"two\"\n} elif x == 3 {\n  result = \"three\"\n} else {\n  result = \"other\"\n}\nresult"),
            "three"
        );
        assert_eq!(
            display_of("x = 3\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n} elif x == 2 {\n  result = \"two\"\n} else if x == 3 {\n  result = \"three\"\n} else {\n  result = \"other\"\n}\nresult"),
            "three"
        );
        assert_eq!(display_of("x = 3\ny = if x == 1 { 1 } else if x == 2 { 2 } elif x == 3 { 3 } else { 4 }\ny"), "3");
        assert_eq!(display_of("x = 3\ny = if x == 9 { 9 } elif x == 8 { 8 } else if x == 3 { 33 } else { 44 }\ny"), "33");
        assert_eq!(
            display_of("x = 2\ny = if x == 1 { \"one\" } elif x == 2 { \"two\" }\ny"),
            display_of("x = 2\ny = if x == 1 { \"one\" } else if x == 2 { \"two\" }\ny")
        );
    }

    #[test]
    fn elif_conditions_run_in_order_only_until_truthy() {
        let source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\nx = 0\nif check(\"a\", false) {\n  x = 1\n} elif check(\"b\", true) {\n  x = 2\n} elif check(\"c\", true) {\n  x = 3\n} else {\n  x = 4\n}\n[x, log]";
        assert_eq!(display_of(source), "[2, {\"a\": true, \"b\": true}]");
        let expr_source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\ny = if check(\"d\", true) { \"picked\" } elif check(\"e\", true) { \"no\" } else { \"else\" }\nresult = [y, log]\nresult";
        assert_eq!(display_of(expr_source), "[\"picked\", {\"d\": true}]");
        let falsy_source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\nz = if check(\"f\", false) { \"no\" } elif check(\"g\", false) { \"no\" }\nresult = [z, log]\nresult";
        assert_eq!(display_of(falsy_source), "[none, {\"f\": true, \"g\": true}]");
    }

    #[test]
    fn elif_expression_evaluates_only_the_selected_branch() {
        let source = "log = {}\nfunction boom() {\n  log[\"boom\"] = true\n  return \"boom\"\n}\na = if true { \"ok\" } elif boom() == \"boom\" { \"bad\" } else { boom() }\nb = if false { boom() } elif true { \"elif-ok\" } else { boom() }\nresult = [a, b, log]\nresult";
        assert_eq!(display_of(source), "[\"ok\", \"elif-ok\", {}]");
    }

    #[test]
    fn elif_and_else_may_start_a_new_line_after_the_closing_brace() {
        let stmt = "x = 2\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n}\nelif x == 2 {\n  result = \"two\"\n}\nelse {\n  result = \"other\"\n}\nresult";
        assert_eq!(display_of(stmt), "two");
        let expr = "x = 2\ny = if x == 1 { \"one\" }\nelif x == 2 { \"two\" }\nelse { \"other\" }\ny";
        assert_eq!(display_of(expr), "two");
    }

    #[test]
    fn elif_conditions_use_truthiness() {
        let source = "a = if 0 { \"zero\" } elif true { \"no\" } else { \"else\" }\nb = if none { \"no\" } elif \"\" { \"empty\" } else { \"else\" }\nc = if false { \"no\" } elif none { \"no\" } else { \"else\" }\nresult = [a, b, c]\nresult";
        assert_eq!(display_of(source), "[\"zero\", \"empty\", \"else\"]");
        let stmt = "result = \"unset\"\nif 0 {\n  result = \"zero\"\n} elif true {\n  result = \"no\"\n}\nresult";
        assert_eq!(display_of(stmt), "zero");
    }

    #[test]
    fn elif_inside_functions_loops_and_return() {
        let classify = "function classify(n) {\n  if n < 0 {\n    return \"neg\"\n  } elif n == 0 {\n    return \"zero\"\n  } elif n == 1 {\n    return \"one\"\n  }\n  return \"big\"\n}\n[classify(-1), classify(0), classify(1), classify(2)]";
        assert_eq!(display_of(classify), "[\"neg\", \"zero\", \"one\", \"big\"]");
        let ret = "function f(x) {\n  return if x == 1 { \"one\" } elif x == 2 { \"two\" } else { \"other\" }\n}\n[f(1), f(2), f(3)]";
        assert_eq!(display_of(ret), "[\"one\", \"two\", \"other\"]");
        let break_loop = "x = 0\nwhile true {\n  x = x + 1\n  if x == 1 {\n    y = \"one\"\n  } elif x == 2 {\n    break\n  } else {\n    y = \"other\"\n  }\n}\n[x, y]";
        assert_eq!(display_of(break_loop), "[2, \"one\"]");
    }

    #[test]
    fn identifiers_containing_elif_are_not_keywords() {
        assert_eq!(display_of("elifx = 5\nmyelif = 6\nelifx + myelif"), "11");
    }

    #[test]
    fn elif_else_on_new_lines_evaluate() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three"), (4, "other")] {
            let source = format!(
                "x = {x}\nresult = \"unset\"\nif x == 1 {{\n  result = \"one\"\n}}\nelif x == 2 {{\n  result = \"two\"\n}}\nelif x == 3 {{\n  result = \"three\"\n}}\nelse {{\n  result = \"other\"\n}}\nresult"
            );
            assert_eq!(display_of(&source), expected, "x={x}");
        }
        assert!(matches!(value_of("x = 2\ny = if x == 1 { 10 }\nelif x == 2 { 20 }\nelse { 30 }\ny"), Value::Number(Number::Int(20))));
    }

    #[test]
    fn catch_finally_on_new_lines_evaluate() {
        assert!(matches!(&value_of("result = \"\"\ntry { throw \"boom\" }\ncatch e { result = e.message }\nresult"), Value::Str(s) if &**s == "boom"));
        assert!(matches!(&value_of("result = \"\"\ntry { throw \"boom\" }\ncatch e { result = e.kind }\nresult"), Value::Str(s) if &**s == "user"));
        assert!(matches!(value_of("x = 0\ntry { x = 1 }\nfinally { x = x + 10 }\nx"), Value::Number(Number::Int(11))));
        assert!(matches!(value_of("x = 0\ntry { throw \"e\" }\ncatch e { x = 2 }\nfinally { x = x + 10 }\nx"), Value::Number(Number::Int(12))));
        assert!(matches!(&value_of("result = \"\"\ntry\n{\n throw\n \"zap\"\n}\ncatch e\n{\n result = e.message\n}\nresult"), Value::Str(s) if &**s == "zap"));
    }

    #[test]
    fn return_inside_catch_and_newline_rule() {
        assert!(matches!(value_of("function f() {\n try { throw \"x\" }\n catch e { return 7 }\n return 9\n}\nf()"), Value::Number(Number::Int(7))));
        assert!(matches!(value_of("function f() {\n try { throw \"x\" }\n catch e { return\n 7 }\n return 9\n}\nf()"), Value::None));
    }

    #[test]
    fn chained_comparisons_across_lines_are_rejected_when_run() {
        let err = run_source("a = 1\nb = 2\nc = 3\na == b\n== c").unwrap_err();
        assert_eq!(err.msg(), "5:1: comparison operators cannot be chained; use parentheses to group comparisons");
        let err = run_source("x = (1 < 2\n< 3)").unwrap_err();
        assert!(err.msg().contains("comparison operators cannot be chained"), "{}", err.msg());
    }
    #[test]
    fn formatted_strings_with_newline_termination_when_run() {
        assert!(matches!(&value_of("name = \"ada\"\nx = f\"hi {name}\"\nx"), Value::Str(s) if &**s == "hi ada"));
        assert!(matches!(&value_of("x = f\"a\" +\n\"b\"\nx"), Value::Str(s) if &**s == "ab"));
        assert!(matches!(&value_of("s = \" AB \"\nx = f\" {s} \"\n.strip()\nx"), Value::Str(s) if &**s == "AB"));
        assert!(matches!(&value_of("name = \"ada\"\nx = [\nf\"{name}\",\n]\nx[0]"), Value::Str(s) if &**s == "ada"));
        assert!(matches!(&value_of("v = 3\nx = f\"outer {f'inner {v}'}\"\nx"), Value::Str(s) if &**s == "outer inner 3"));
    }

    #[test]
    fn catch_binding_is_function_wide_local_before_try() {
        assert_error(r#"
e = "global"
function f() {
  result = e
  try { throw "boom" } catch e { }
  return result
}
f()
"#, "local variable 'e' is used before assignment");
    }

    #[test]
    fn catch_binding_binds_error_locally_and_remains_after_try() {
        assert_repr(r#"
function f() {
  try { throw "boom" } catch e { note = e.kind }
  return [e.kind, e.message, note]
}
f()
"#, "[\"user\", \"boom\", \"user\"]");
        assert_repr(r#"
e = "global"
function f() {
  try { throw "x" } catch e { }
  return e.kind
}
f()
"#, "\"user\"");
    }

    #[test]
    fn elif_branches_share_the_function_frame() {
        assert_repr(r#"
function f(x) {
  if x == 1 { y = "one" } elif x == 2 { y = "two" } else { y = "other" }
  return y
}
[f(1), f(2), f(3)]
"#, "[\"one\", \"two\", \"other\"]");
        assert_error(r#"
y = "global"
function f(x) {
  result = y
  if x == 1 { y = "one" } elif x == 2 { y = "two" }
  return result
}
f(2)
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn finally_return_flow_and_finally_bindings_remain_bound() {
        assert_repr(r#"
g = []
function f() {
  try { g.append("t"); return 7 } finally { g.append("f") }
}
r = f()
result = [r, g]
result
"#, "[7, [\"t\", \"f\"]]");
        assert_number(r#"
function f() {
  try { throw "x" } catch e { } finally { z = 5 }
  return z
}
f()
"#, 5.0);
    }

    #[test]
    fn closure_captures_catch_binding_and_uninitialized_catch_suppresses() {
        assert_repr(r#"
function f() {
  try { throw "hi" } catch e { g = () => e.message }
  return g()
}
f()
"#, "\"hi\"");
        assert_error(r#"
function f() {
  g = () => e
  try { throw "hi" } catch e { }
  return g()
}
f()
"#, "local variable 'e' is used before assignment");
    }

    #[test]
    fn scoping_error_kinds_match_upstream_catalogue() {
        assert_repr(r#"
function outer() {
  xs = [1]
  function inner() {
    try { xs.append(2) } catch e { return [e.kind, e.message] }
    return ["no-error"]
  }
  return inner()
}
outer()
"#, "[\"immutable\", \"cannot mutate captured binding 'xs' (captured by value; use a cell)\"]");
        assert_repr(r#"
x = 99
function f() {
  try { result = x; x = 1 } catch e { return [e.kind, e.message] }
  return "no-error"
}
f()
"#, "[\"undefined\", \"local variable 'x' is used before assignment\"]");
        assert_repr(r#"
result = "none"
try { print.append(1) } catch e { result = [e.kind, e.message] }
result
"#, "[\"undefined\", \"undefined variable 'print'\"]");
    }

    // ---- method dispatch tests (SPEC 5.5, 6.3, 6.4, 7.1-7.6) ----

    fn val(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }
    fn err_msg(source: &str) -> String {
        run_source(source).unwrap_err().into_parts().1
    }
    fn num(n: f64) -> Value { Value::float(n) }
    fn list(items: Vec<Value>) -> Value { Value::list(items) }
    fn map_of(items: Vec<(Value, Value)>) -> Value { Value::map(items).expect("valid map") }
    fn s(text: &str) -> Value { Value::str(text) }

    #[test]
    fn readonly_methods_work_on_captured_bindings() {
        let got = val(r#"
            function make() {
                xs = [10, 20, 20]
                m = {"a": 1}
                s = " Hi "
                return () => [xs.length(), xs.count(20), xs.index(20), xs.get(-1), m.length(), m.keys(), m.get("a"), m.has("a"), s.strip(), s.upper(), xs.copy()]
            }
            make()()
        "#);
        assert_eq!(got, list(vec![
            num(3.0), num(2.0), num(1.0), num(20.0), num(1.0),
            list(vec![s("a")]), num(1.0), Value::Bool(true),
            s("Hi"), s(" HI "), list(vec![num(10.0), num(20.0), num(20.0)]),
        ]));
    }

    #[test]
    fn readonly_methods_work_on_temporaries_locals_and_globals() {
        assert_eq!(
            val(r#"[[10, 20].length(), {"a": 1}.get("a", 9), "ab".upper(), "abc"[0].upper(), [1, 2].pop()]"#),
            list(vec![num(2.0), num(1.0), s("AB"), s("A"), num(2.0)])
        );
        assert_eq!(
            val("g = [1, 2, 3]
function f(xs) { return [xs.length(), g.length(), xs.get(0)] }
f([9])"),
            list(vec![num(1.0), num(3.0), num(9.0)])
        );
        assert_eq!(val("[10, 20, 30].get(-1)"), num(30.0));
    }

    #[test]
    fn mutating_methods_on_local_places_inside_functions() {
        assert_eq!(
            val(r#"
                function f(xs) {
                    ys = [1]
                    ys.append(2)
                    xs.push(3)
                    m = {}
                    m.set("a", 1)
                    return [xs, ys, m]
                }
                f([9])
            "#),
            list(vec![
                list(vec![num(9.0), num(3.0)]),
                list(vec![num(1.0), num(2.0)]),
                map_of(vec![(s("a"), num(1.0))]),
            ])
        );
    }

    #[test]
    fn mutating_methods_on_global_places_inside_functions_persist() {
        assert_eq!(
            val(r#"
                g = [1]
                m = {"a": 1}
                function f() {
                    g.append(2)
                    m.set("b", 2)
                }
                f();
                [g, m]
            "#),
            list(vec![
                list(vec![num(1.0), num(2.0)]),
                map_of(vec![(s("a"), num(1.0)), (s("b"), num(2.0))]),
            ])
        );
    }

    #[test]
    fn mutating_nested_place_path_copies_and_isolates_aliases() {
        assert_eq!(
            val(r#"
                xs = [[1], [2]]
                ys = xs
                xs[0].append(99)
                m = {"inner": [1]}
                n = m
                m.inner.append(2)
                bag = [{"v": [1]}]
                bag2 = bag
                bag[0]["v"].append(5);
                [xs, ys, m, n, bag, bag2]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(99.0)]), list(vec![num(2.0)])]),
                list(vec![list(vec![num(1.0)]), list(vec![num(2.0)])]),
                map_of(vec![(s("inner"), list(vec![num(1.0), num(2.0)]))]),
                map_of(vec![(s("inner"), list(vec![num(1.0)]))]),
                list(vec![map_of(vec![(s("v"), list(vec![num(1.0), num(5.0)]))])]),
                list(vec![map_of(vec![(s("v"), list(vec![num(1.0)]))])]),
            ])
        );
    }

    #[test]
    fn captured_mutating_methods_are_rejected() {
        assert_eq!(
            err_msg("function make() { xs = [1, 2]; return () => xs.append(3) }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [1, 2]; return () => xs.pop() }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { m = {}; return () => m.set(\"a\", 1) }
make()()"),
            "cannot mutate captured binding 'm' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [[1]]; return () => xs[0].append(2) }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [2, 1]; return () => xs.sort() }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
    }

    #[test]
    fn temp_receiver_mutation_is_discarded_but_return_value_kept() {
        assert_eq!(val("[1, 2, 3].pop()"), num(3.0));
        assert_eq!(val("([1, 2, 3]).pop()"), num(3.0));
        assert_eq!(
            val("base = [1, 2]\nfunction getbase() { return base }\n(getbase()).append(3)\nbase"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(val("{\"a\": 1}.pop(\"a\")"), num(1.0));
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().append(3)
base"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().pop()
base"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().pop()"),
            num(2.0)
        );
    }

    #[test]
    fn builtin_only_and_undefined_roots() {
        assert_eq!(err_msg("print.append(1)"), "undefined variable 'print'");
        assert_eq!(err_msg("nope.append(1)"), "undefined variable 'nope'");
        assert_eq!(err_msg("nope.length()"), "undefined variable 'nope'");
        assert_eq!(err_msg("print.length()"), "function has no method 'length'");
        assert_eq!(val("print.copy()"), Value::Builtin("print".to_string()));
    }

    #[test]
    fn unknown_method_messages_by_receiver_type() {
        assert_eq!(err_msg("[1].foo()"), "list has no method 'foo'");
        assert_eq!(err_msg("{\"a\": 1}.foo()"), "map has no method 'foo'");
        assert_eq!(err_msg("\"x\".foo()"), "string has no method 'foo'");
        assert_eq!(err_msg("none.foo()"), "none has no method 'foo'");
        assert_eq!(err_msg("true.foo()"), "bool has no method 'foo'");
        assert_eq!(err_msg("(5).foo()"), "number has no method 'foo'");
        assert_eq!(err_msg("function f() { return 1 }
f.foo()"), "function has no method 'foo'");
        assert_eq!(err_msg("print.foo()"), "function has no method 'foo'");
        assert_eq!(err_msg("[1].has(1)"), "list has no method 'has'");
        // A mutating name on a bound non-container dispatches by type.
        assert_eq!(err_msg("s = \"x\"\ns.append(1)"), "string has no method 'append'");
        assert_eq!(err_msg("n = 5\nn.append(1)"), "number has no method 'append'");
    }

    #[test]
    fn copy_works_on_any_value_with_arity_check() {
        assert_eq!(
            val(r#"[(5).copy(), none.copy(), true.copy(), "x".copy(), [1].copy(), {"a": 1}.copy()]"#),
            list(vec![
                num(5.0), Value::None, Value::Bool(true), s("x"),
                list(vec![num(1.0)]),
                map_of(vec![(s("a"), num(1.0))]),
            ])
        );
        assert_eq!(val("function f(x) { return x }
f.copy() == f"), Value::Bool(true));
        assert_eq!(
            val(r#"
                function make() {
                    xs = [1, 2]
                    function inner() { c = xs.copy(); c.append(9); return [c, xs.copy()] }
                    return inner
                }
                make()()
            "#),
            list(vec![
                list(vec![num(1.0), num(2.0), num(9.0)]),
                list(vec![num(1.0), num(2.0)]),
            ])
        );
        assert_eq!(err_msg("[1].copy(1)"), "copy() expects 0 argument(s), got 1");
        assert_eq!(err_msg("(5).copy(1, 2)"), "copy() expects 0 argument(s), got 2");
    }

    #[test]
    fn map_dot_call_is_always_method_dispatch() {
        assert_eq!(err_msg("m = {\"f\": (x) => x + 1}
m.f(1)"), "map has no method 'f'");
        assert_eq!(val("m = {\"f\": (x) => x + 1}
m[\"f\"](41)"), num(42.0));
        assert_eq!(val("m = {\"f\": (x) => x + 1}
m.get(\"f\")(41)"), num(42.0));
        assert_eq!(
            val("m = {\"length\": 99, \"a\": 1};
[m.length(), m.length, m.a]"),
            list(vec![num(2.0), num(99.0), num(1.0)])
        );
        assert_eq!(err_msg("m = {\"a\": 1}
m.b"), "key not found: \"b\"");
        assert_eq!(val("m = {\"f\": (x) => x}\ntype(m.f)"), s("function"));
    }

    #[test]
    fn map_dot_access_with_mixed_key_types() {
        // Dot reads/writes match only string keys, by content; numeric,
        // bool and bytes keys stay reachable only through indexing (#88).
        assert_eq!(
            val("m = {1: \"one\", true: \"yes\", b\"k\": \"bytes\", \"x\": 10}\nm.x"),
            num(10.0)
        );
        // Dot read and the equivalent string-index read hit the same entry.
        assert_eq!(
            val("m = {\"x\": 10}\n[m.x, m[\"x\"]]"),
            list(vec![num(10.0), num(10.0)])
        );
        // Misses keep the exact key-not-found message with the quoted
        // name, even when only non-string keys are present.
        assert_eq!(err_msg("m = {1: \"one\", \"x\": 10}\nm.y"), "key not found: \"y\"");
        assert_eq!(err_msg("m = {b\"k\": 1}\nm.k"), "key not found: \"k\"");
        // Dot-set of an existing string key replaces in place: length and
        // non-string keys are unchanged.
        assert_eq!(
            val("m = {1: \"one\", true: \"yes\", \"x\": 10}\nm.x = 20\n[m[1], m[true], m.x, m.length()]"),
            list(vec![s("one"), s("yes"), num(20.0), num(3.0)])
        );
        // Dot-set of a new name appends a string key; a numeric key with
        // lookalike text is not matched by a string index.
        assert_eq!(
            val("m = {1: \"one\"}\nm.x = 5\n[m[1], m.x, m.length()]"),
            list(vec![s("one"), num(5.0), num(2.0)])
        );
        assert_eq!(
            val("m = {1: \"one\"}\nm[\"1\"] = 11\n[m[1], m[\"1\"], m.length()]"),
            list(vec![s("one"), num(11.0), num(2.0)])
        );
        // Insertion order: new dot keys append, existing dot sets keep position.
        assert_repr("m = {\"b\": 1, \"a\": 2}\nm.c = 3\nm.a = 9\nm", "{\"b\": 1, \"a\": 9, \"c\": 3}");
        // Local-rooted dot-set (VM fast path) behaves the same in a loop.
        assert_eq!(
            val("function run() { m = {\"x\": 0}\nfor i in range(3) { m.x = i }\nreturn m.x }\nrun()"),
            num(2.0)
        );
    }

    #[test]
    fn map_dot_nested_paths_and_cow_alias_isolation() {
        assert_eq!(val("a = {\"b\": {\"c\": 42}}\na.b.c"), num(42.0));
        assert_eq!(
            val("a = {\"b\": {\"c\": 42}}\na.b.c = 7\na"),
            map_of(vec![(s("b"), map_of(vec![(s("c"), num(7.0))]))])
        );
        assert_eq!(
            val("a = {\"b\": {\"c\": 42}}\na.b.d = 8\na"),
            map_of(vec![(s("b"), map_of(vec![(s("c"), num(42.0)), (s("d"), num(8.0))]))])
        );
        assert_eq!(
            val("a = {\"b\": {\"c\": 42}}\na.b.c += 1\na.b.c"),
            num(43.0)
        );
        // Intermediate and final misses keep the exact key-not-found message.
        assert_eq!(err_msg("a = {\"b\": {\"c\": 42}}\na.z.c = 1"), "key not found: \"z\"");
        assert_eq!(err_msg("a = {\"b\": {\"c\": 42}}\na.b.z"), "key not found: \"z\"");
        assert_eq!(err_msg("a = {\"b\": {\"c\": 42}}\na.z.c"), "key not found: \"z\"");
        // COW isolation: dot-set clones an aliased map first (make_map_mut),
        // for existing and new keys, at the top level and nested.
        assert_eq!(
            val("m = {\"x\": 1}\nn = m\nn.x = 99\nn.y = 2\n[m, n]"),
            list(vec![
                map_of(vec![(s("x"), num(1.0))]),
                map_of(vec![(s("x"), num(99.0)), (s("y"), num(2.0))]),
            ])
        );
        assert_eq!(
            val("a = {\"b\": {\"c\": 1}}\nb = a\nb.b.c = 9\n[a, b]"),
            list(vec![
                map_of(vec![(s("b"), map_of(vec![(s("c"), num(1.0))]))]),
                map_of(vec![(s("b"), map_of(vec![(s("c"), num(9.0))]))]),
            ])
        );
    }

    #[test]
    fn attribute_extraction_is_an_error_for_non_maps() {
        assert_eq!(err_msg("xs = [1]\nxs.length"), "list has no attribute 'length' (methods must be called)");
        assert_eq!(err_msg("\"x\".upper"), "string has no attribute 'upper' (methods must be called)");
        assert_eq!(err_msg("(5).foo"), "number has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("none.foo"), "none has no attribute 'foo' (methods must be called)");
    }

    #[test]
    fn sort_is_stable_and_calls_key_in_item_order() {
        assert_eq!(
            val("xs = [3, 1, 2]\nxs.sort()\nxs"),
            list(vec![num(1.0), num(2.0), num(3.0)])
        );
        assert_eq!(
            val("xs = [\"b\", \"a\"]\nxs.sort()\nxs"),
            list(vec![s("a"), s("b")])
        );
        assert_eq!(
            val(r#"
                xs = [[1, "a"], [1, "b"], [0, "c"]]
                function byfirst(p) { return p[0] }
                xs.sort(byfirst)
                xs
            "#),
            list(vec![
                list(vec![num(0.0), s("c")]),
                list(vec![num(1.0), s("a")]),
                list(vec![num(1.0), s("b")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function key(x) { log.append(x); return 0 - x }
                xs = [3, 1, 2]
                xs.sort(key);
                [xs, log]
            "#),
            list(vec![
                list(vec![num(3.0), num(2.0), num(1.0)]),
                list(vec![num(3.0), num(1.0), num(2.0)]),
            ])
        );
        assert_eq!(val("xs = [2, 1]\nxs.sort() == none"), Value::Bool(true));
        assert_eq!(val("xs = []\nxs.sort()\nxs"), list(vec![]));
        assert_eq!(val("xs = []\nxs.sort((x) => x.foo)\nxs"), list(vec![]));
        assert_eq!(val("[2, 1].sort()"), Value::None);
    }

    #[test]
    fn sort_errors() {
        assert_eq!(err_msg("\"abc\".sort()"), "sort() must be called on a list, got string");
        assert_eq!(err_msg("(5).sort()"), "sort() must be called on a list, got number");
        assert_eq!(err_msg("m = {}\nm.sort()"), "sort() must be called on a list, got map");
        assert_eq!(
            err_msg("xs = [1, \"a\"]\nxs.sort()"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(
            err_msg("xs = [true, false]\nxs.sort()"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(
            err_msg("function key(x) { if x == 1 { return \"a\" } return 2 }
xs = [1, 2]
xs.sort(key)"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(err_msg("[1, 2].sort((x) => float(\"NaN\"))"), "cannot compare NaN");
        assert_eq!(
            err_msg("function key(x) { return x.foo }
xs = [1]
xs.sort(key)"),
            "number has no attribute 'foo' (methods must be called)"
        );
        assert_eq!(err_msg("[1].sort(1, 2)"), "sort() expects 0 or 1 argument(s), got 2");
    }

    #[test]
    fn sort_mutating_semantics_global_nested_temp() {
        assert_eq!(
            val("g = [2, 1]
function srt() { g.sort() }
srt()
g"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(val("m = [[2, 1]]\nm[0].sort()\nm"), list(vec![list(vec![num(1.0), num(2.0)])]));
        assert_eq!(
            val("o = {\"xs\": [2, 1]}\no.xs.sort()\no"),
            map_of(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
        );
        assert_eq!(
            val("base = [2, 1]
function getbase() { return base }
getbase().sort()
base"),
            list(vec![num(2.0), num(1.0)])
        );
        assert_eq!(
            val("xs = [2, 1]\nys = xs\nxs.sort();\n[xs, ys]"),
            list(vec![
                list(vec![num(1.0), num(2.0)]),
                list(vec![num(2.0), num(1.0)]),
            ])
        );
    }

    #[test]
    fn method_args_evaluate_before_receiver_left_to_right() {
        assert_eq!(
            val(r#"
                log = []
                function mark(v) { log.append(v); return v }
                function getlist() { log.append("recv"); return [10, 20] }
                r = getlist().get(mark(1));
                [r, log]
            "#),
            list(vec![num(20.0), list(vec![num(1.0), s("recv")])])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 0 }
                function argval() { log.append("arg"); return 99 }
                xs = [[1], [2]]
                xs[idx()].append(argval());
                [xs, log]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(99.0)]), list(vec![num(2.0)])]),
                list(vec![s("arg"), s("idx")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function idxf() { log.append("index"); return 1 }
                function valf() { log.append("value"); return 9 }
                xs = [0, 0]
                xs.insert(idxf(), valf());
                [xs, log]
            "#),
            list(vec![
                list(vec![num(0.0), num(9.0), num(0.0)]),
                list(vec![s("index"), s("value")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function getlist() { log.append("recv"); return [2, 1] }
                function getkey() { log.append("keyarg"); return (x) => 0 - x }
                getlist().sort(getkey())
                log
            "#),
            list(vec![s("keyarg"), s("recv")])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 0 }
                m = [[2, 1], [4, 3]]
                m[idx()].sort();
                [m, log]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(2.0)]), list(vec![num(4.0), num(3.0)])]),
                list(vec![s("idx")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 1 }
                a = ["x", "yy"]
                r = a[idx()].length();
                [r, log]
            "#),
            list(vec![num(2.0), list(vec![s("idx")])])
        );
    }

    #[test]
    fn method_arity_errors_are_uniform() {
        assert_eq!(err_msg("[1].pop(1, 2)"), "pop() expects 0 or 1 argument(s), got 2");
        assert_eq!(err_msg("[1].get()"), "get() expects 1 argument(s), got 0");
        assert_eq!(err_msg("[1].append()"), "append() expects 1 argument(s), got 0");
        assert_eq!(err_msg("[1].length(1)"), "length() expects 0 argument(s), got 1");
        assert_eq!(err_msg("m = {}\nm.get()"), "get() expects 1 or 2 argument(s), got 0");
        assert_eq!(err_msg("m = {}\nm.pop(\"a\", 1, 2)"), "pop() expects 1 or 2 argument(s), got 3");
        assert_eq!(err_msg("\"x\".upper(1)"), "upper() expects 0 argument(s), got 1");
        assert_eq!(err_msg("\"a b\".split(\"x\", \"y\")"), "split() expects 0 or 1 argument(s), got 2");
    }

    #[test]
    fn list_method_semantics_edges() {
        assert_eq!(err_msg("[].pop()"), "pop from empty list");
        assert_eq!(err_msg("[].pop(0)"), "index out of bounds: 0 (length 0)");
        assert_eq!(
            val("xs = [1, 2]\nxs.insert(-99, 0)\nxs.insert(99, 3)\nxs"),
            list(vec![num(0.0), num(1.0), num(2.0), num(3.0)])
        );
        assert_eq!(err_msg("xs = [1]\nxs.insert(\"a\", 1)"), "insert index must be a number, got string");
        assert_eq!(err_msg("[1].extend(\"x\")"), "extend() expects a list, got string");
        assert_eq!(err_msg("xs = [1]\nxs.remove(9)"), "remove: value not in list: 9");
        assert_eq!(err_msg("xs = [1]\nxs.index(9)"), "index: value not in list: 9");
        assert_eq!(err_msg("[1].get(5)"), "index out of bounds: 5 (length 1)");
        assert_eq!(
            val("xs = [1]\nxs.extend(xs)\nxs"),
            list(vec![num(1.0), num(1.0)])
        );
        assert_eq!(
            val("xs = [1, 2, 3]\nr = xs.pop();\n[r, xs]"),
            list(vec![num(3.0), list(vec![num(1.0), num(2.0)])])
        );
        assert_eq!(val("xs = [1, 2]\nxs.clear()\nxs"), list(vec![]));
        assert_eq!(val("xs = []\nxs.append(1) == none"), Value::Bool(true));
    }

    #[test]
    fn map_method_semantics_and_nan_keys() {
        assert_eq!(
            val("m = {\"a\": 1};\n[m.get(\"x\"), m.get(\"x\", 7), m.get(\"a\"), m.contains(\"a\"), m.has(\"x\")]"),
            list(vec![Value::None, num(7.0), num(1.0), Value::Bool(true), Value::Bool(false)])
        );
        assert_eq!(
            val("m = {\"a\": 1, \"b\": 2, \"c\": 3}\nm.pop(\"b\")\nm.keys()"),
            list(vec![s("a"), s("c")])
        );
        assert_eq!(err_msg("m = {\"a\": 1}\nm.pop(\"x\")"), "key not found: \"x\"");
        assert_eq!(val("m = {\"a\": 1}\nm.pop(\"x\", 9)"), num(9.0));
        assert_eq!(
            val("m = {\"a\": 1, \"b\": 2}\nm.set(\"a\", 9)\nm.set(\"c\", 3)\nm.items()"),
            list(vec![
                list(vec![s("a"), num(9.0)]),
                list(vec![s("b"), num(2.0)]),
                list(vec![s("c"), num(3.0)]),
            ])
        );
        assert_eq!(val("m = {\"a\": 1}\nm.values()"), list(vec![num(1.0)]));
        assert_eq!(err_msg("m = {}\nm.get(float(\"NaN\"))"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.pop(float(\"NaN\"), 1)"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.set(float(\"NaN\"), 1)"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.contains([float(\"NaN\")])"), "cannot use NaN as a map key");
    }

    #[test]
    fn large_map_indexed_operations_end_to_end() {
        // Index get/contains (`in`, contains/has methods) at 256
        // entries, including the float spelling of an int key.
        assert_eq!(
            val("m = {}\nfor i in range(256) { m[i] = i * 2 }\ns = 0\nfor i in range(256) { s += m[i] }\n[s, m[255], m[255.0], 255 in m, 999 in m, m.contains(128), m.has(999)]"),
            list(vec![
                num(65280.0),
                num(510.0),
                num(510.0),
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(false),
            ])
        );
        // Index set (existing keeps position, new appends), pop and
        // remove return the value, pop default covers a miss, and
        // survivors keep their order.
        assert_eq!(
            val("m = {}\nfor i in range(64) { m[i] = i }\nm[63] = 630\nm[64] = 64\na = m.pop(0)\nb = m.remove(64)\nc = m.pop(999, 7)\n[a, b, c, length(m), m[1], m.keys()[0], m.keys()[62]]"),
            list(vec![num(0.0), num(64.0), num(7.0), num(63.0), num(1.0), num(1.0), num(63.0)])
        );
        // Dot get/set at scale (128 literal string keys): existing
        // dot-set keeps length, new dot-set appends in order.
        let mut src = String::from("m = {");
        for i in 0..128 {
            if i > 0 {
                src.push_str(", ");
            }
            src.push_str(&format!("\"k{i}\": {i}"));
        }
        src.push_str("}\nfirst = [m.k0, m.k127, \"k64\" in m]\nm.k127 = 999\nm.newkey = 5\n[first, m.k127, m.newkey, length(m), m.keys()[128]]");
        assert_eq!(
            val(&src),
            list(vec![
                list(vec![num(0.0), num(127.0), Value::Bool(true)]),
                num(999.0),
                num(5.0),
                num(129.0),
                s("newkey"),
            ])
        );
        // Nested place descent through a large inner map resolves
        // the indexed segment before COW.
        assert_eq!(
            val("inner = {}\nfor i in range(64) { inner[i] = i }\nm = {\"inner\": inner}\nm.inner[63] = 630\n[m.inner[63], m.inner[0], length(m.inner)]"),
            list(vec![num(630.0), num(0.0), num(64.0)])
        );
        // COW alias isolation at scale: mutating the alias (set,
        // append, pop) never disturbs the base.
        assert_eq!(
            val("base = {}\nfor i in range(128) { base[i] = i }\nalias = base\nalias[127] = 999\nalias[1000] = 1\nalias.pop(0)\n[base[127], length(base), 1000 in base, base[0], alias[127], length(alias)]"),
            list(vec![num(127.0), num(128.0), Value::Bool(false), num(0.0), num(999.0), num(128.0)])
        );
        // clear() then recreate on the same binding.
        assert_eq!(
            val("m = {}\nfor i in range(64) { m[i] = i }\nm.clear()\nm[\"fresh\"] = 1\n[m[\"fresh\"], length(m)]"),
            list(vec![num(1.0), num(1.0)])
        );
        // Exact diagnostics are unchanged at scale.
        assert_eq!(
            err_msg("m = {}\nfor i in range(64) { m[i] = i }\nm[float(\"NaN\")]"),
            "cannot use NaN as a map key"
        );
        assert_eq!(
            err_msg("m = {}\nfor i in range(64) { m[i] = i }\nm.nope"),
            "key not found: \"nope\""
        );
        assert_eq!(
            err_msg("m = {}\nfor i in range(64) { m[i] = i }\nm.pop(999)"),
            "key not found: 999"
        );
    }

    #[test]
    fn string_method_semantics_and_errors() {
        assert_eq!(
            val(r#"
                s = "  Hello World  ";
                [s.strip(), s.trim(), s.lstrip(), s.rstrip(), s.upper(), s.lower(), s.length()]
            "#),
            list(vec![
                s("Hello World"), s("Hello World"), s("Hello World  "), s("  Hello World"),
                s("  HELLO WORLD  "), s("  hello world  "), num(15.0),
            ])
        );
        assert_eq!(val("\"a  b c\".split()"), list(vec![s("a"), s("b"), s("c")]));
        assert_eq!(val("\"a,,b\".split(\",\")"), list(vec![s("a"), s(""), s("b")]));
        assert_eq!(val("\"-\".join([1, true, none])"), s("1-true-none"));
        assert_eq!(val("\"aaa\".replace(\"a\", \"b\")"), s("bbb"));
        assert_eq!(val("\"ab\".replace(\"\", \"-\")"), s("-a-b-"));
        assert_eq!(
            val("[\"hello\".contains(\"ell\"), \"hello\".starts_with(\"he\"), \"hello\".ends_with(\"lo\"), \"hello\".find(\"l\"), \"hello\".find(\"z\")]"),
            list(vec![Value::Bool(true), Value::Bool(true), Value::Bool(true), num(2.0), num(-1.0)])
        );
        assert_eq!(err_msg("\"x\".split(1)"), "split() separator must be a string, got number");
        assert_eq!(err_msg("\"x\".split(\"\")"), "split() separator must not be empty");
        assert_eq!(err_msg("\"x\".join(\"ab\")"), "join() expects a list, got string");
        assert_eq!(err_msg("\"x\".replace(1, \"y\")"), "replace() first argument must be a string, got number");
        assert_eq!(err_msg("\"x\".replace(\"y\", 1)"), "replace() second argument must be a string, got number");
        assert_eq!(err_msg("\"x\".contains(1)"), "contains() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".starts_with(1)"), "starts_with() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".ends_with(1)"), "ends_with() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".find(1)"), "find() argument must be a string, got number");
    }


    #[test]
    fn sort_on_builtin_only_root_is_undefined_variable() {
        assert_eq!(err_msg("print.sort()"), "undefined variable 'print'");
        assert_eq!(err_msg("nope.sort()"), "undefined variable 'nope'");
        assert_eq!(err_msg("print.pop()"), "undefined variable 'print'");
        assert_eq!(err_msg("print.clear()"), "undefined variable 'print'");
    }

    #[test]
    fn mutating_method_receiver_uses_attribute_read_semantics() {
        assert_eq!(err_msg("xs = [1]\nxs.foo.append(1)"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("xs = [1]\nxs.foo.pop()"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("m = {\"xs\": [1]}\nm.xs.foo.append(1)"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("s = \"abc\"\ns[0].append(1)"), "string has no method 'append'");
        assert_eq!(err_msg("m = {}\nm.foo.append(1)"), "key not found: \"foo\"");
        assert_eq!(err_msg("n = 5\nn[0].append(1)"), "cannot index 5 (type number)");
        assert_eq!(
            val("m = {\"xs\": [1]}\nm.xs.append(2)\nm"),
            map_of(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
        );
    }

    #[test]
    fn parenthesized_receiver_is_a_temporary() {
        assert_eq!(
            val("xs = [1]\nr = (xs).append(2)\n[r, xs]"),
            list(vec![Value::None, list(vec![num(1.0)])])
        );
        assert_eq!(
            val("xs = [[1]]\n(xs[0]).append(2)\nxs"),
            list(vec![list(vec![num(1.0)])])
        );
        assert_eq!(val("xs = [10, 20]\n(xs).length()"), num(2.0));
        assert_eq!(
            val("xs = [1, 2]\nr = (xs).pop()\n[r, xs]"),
            list(vec![num(2.0), list(vec![num(1.0), num(2.0)])])
        );
        assert_eq!(
            val("xs = [2, 1]\n(xs).sort()\nxs"),
            list(vec![num(2.0), num(1.0)])
        );
        assert_eq!(val("m = {\"f\": (x) => x + 1}\n(m.f)(41)"), num(42.0));
        assert_eq!(val("function f(x) { return x + 1 }\n(f)(41)"), num(42.0));
        assert!(err_msg("xs = [1]\n(xs) = [9]").contains("invalid assignment target"));
    }


    #[test]
    fn bytes_methods_use_place_dispatch() {
        // Local/global places mutate in place with COW alias isolation.
        assert_eq!(
            val(r#"b = b"hi"
c = b
b.append(33)
[b, c]"#),
            list(vec![Value::bytes(vec![104, 105, 33]), Value::bytes(vec![104, 105])])
        );
        assert_eq!(
            val(r#"m = {"b": b"a"}
m.b.extend(b"bc")
m"#),
            map_of(vec![(s("b"), Value::bytes(vec![97, 98, 99]))])
        );
        assert_eq!(
            val("g = b\"ab\"\nfunction f() { g.reverse() }\nf()\ng"),
            Value::bytes(vec![98, 97])
        );
        // Read-only bytes methods work on captured bindings; copy() works.
        assert_eq!(
            val(r#"function make() {
                b = b"hi"
                return () => [b.length(), b.get(0), b.hex(), b.copy()]
            }
            make()()"#),
            list(vec![num(2.0), num(104.0), s("6869"), Value::bytes(vec![104, 105])])
        );
        assert_eq!(val(r#"b"hi".copy()"#), Value::bytes(vec![104, 105]));
        // Captured bytes mutating methods are rejected.
        assert_eq!(
            err_msg(r#"function make() { b = b"hi"; return () => b.append(33) }
make()()"#),
            "cannot mutate captured binding 'b' (captured by value; use a cell)"
        );
        // Temporary and parenthesized receivers discard mutation, keep returns.
        assert_eq!(val(r#"b"hi".pop()"#), num(105.0));
        assert_eq!(
            val(r#"b = b"hi"
r = (b).append(33)
[r, b]"#),
            list(vec![Value::None, Value::bytes(vec![104, 105])])
        );
        assert_eq!(
            val(r#"b = b"hi"
r = (b).pop()
[r, b]"#),
            list(vec![num(105.0), Value::bytes(vec![104, 105])])
        );
        // Unknown-method and builtin-only-root errors for bytes names.
        assert_eq!(err_msg(r#"b"hi".foo()"#), "bytes has no method 'foo'");
        assert_eq!(err_msg("print.reverse()"), "undefined variable 'print'");
        assert_eq!(err_msg("b = b\"hi\"\nb[0].append(33)"), "number has no method 'append'");
        // sort() with bytes keys (items themselves and via a key function).
        assert_eq!(
            val("xs = [b\"b\", b\"a\"]\nxs.sort()\nxs"),
            list(vec![Value::bytes(vec![97]), Value::bytes(vec![98])])
        );
        assert_eq!(
            val(r#"function key(x) { if x == 1 { return b"b" } return b"a" }
xs = [1, 2]
xs.sort(key)
xs"#),
            list(vec![num(2.0), num(1.0)])
        );
    }

    #[test]
    fn method_keyword_arguments_are_rejected_before_arity() {
        assert_eq!(err_msg("xs = []\nxs.append(x=1)"), "append() does not accept keyword arguments");
        assert_eq!(err_msg("[1].copy(x=1)"), "copy() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [2, 1]\nxs.sort(1, key=2)"), "sort() does not accept keyword arguments");
        assert_eq!(err_msg("[10, 20].get(index=0)"), "get() does not accept keyword arguments");
        assert_eq!(err_msg("m = {}\nm.get(key=\"a\")"), "get() does not accept keyword arguments");
        assert_eq!(err_msg(r#"b = b"hi"
b.get(index=0)"#), "get() does not accept keyword arguments");
        assert_eq!(err_msg("\"x\".upper(y=1)"), "upper() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [1]\n(xs).append(x=2)"), "append() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [2, 1]\n(xs).sort(key=1)"), "sort() does not accept keyword arguments");
        assert_eq!(err_msg("print(x=1)"), "print() does not accept keyword arguments");
        assert_eq!(err_msg("length(x=[1])"), "length() does not accept keyword arguments");
        // Keyword rejection carries kind "arity" and is catchable.
        assert_eq!(
            val(r#"r = "none"
try { xs = []
xs.append(x=1) } catch e { r = [e.kind, e.message] }
r"#),
            list(vec![s("arity"), s("append() does not accept keyword arguments")])
        );
        // Keyword values evaluate (in source order) before the receiver.
        assert_eq!(
            val(r#"log = []
function mark(v) { log.append(v); return v }
function getlist() { log.append("recv"); return [1] }
r = "none"
try { getlist().append(x=mark(1)) } catch e { r = e.message }
[r, log]"#),
            list(vec![s("append() does not accept keyword arguments"), list(vec![num(1.0), s("recv")])])
        );
        // User-function keyword arguments and defaults still work.
        assert_eq!(
            val("function f(a, b=2) { return [a, b] }\n[f(1, b=5), f(a=9), f(3)]"),
            list(vec![list(vec![num(1.0), num(5.0)]), list(vec![num(9.0), num(2.0)]), list(vec![num(3.0), num(2.0)])])
        );
    }

    #[test]
    fn clear_task_runtime_cancels_drops_and_unregisters_pending_host_op_once() {
        use levitas_core::host::{HostOp, HostOpContext, HostWaker, Poll as HostPoll};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        struct CountingOp {
            cancels: StdArc<AtomicUsize>,
            drops: StdArc<AtomicUsize>,
        }
        impl HostOp for CountingOp {
            fn poll(&mut self, _context: &HostOpContext) -> HostPoll<NativeResult> {
                HostPoll::Pending
            }
            fn cancel(&mut self) {
                self.cancels.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl Drop for CountingOp {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        struct CountingDriver {
            unregisters: StdArc<AtomicUsize>,
            wakers: StdMutex<Vec<usize>>,
        }
        impl HostAsyncDriver for CountingDriver {
            fn name(&self) -> &str {
                "counting-clear-driver"
            }
            fn unregister_waker(&self, waker: &HostWaker) {
                self.unregisters.fetch_add(1, Ordering::SeqCst);
                self.wakers.lock().unwrap().push(waker.identity());
            }
        }

        let cancels = StdArc::new(AtomicUsize::new(0));
        let drops = StdArc::new(AtomicUsize::new(0));
        let unregisters = StdArc::new(AtomicUsize::new(0));
        let driver: Option<Arc<dyn HostAsyncDriver>> = Some(Arc::new(CountingDriver {
            unregisters: unregisters.clone(),
            wakers: StdMutex::new(Vec::new()),
        }));

        let mut interp = Interpreter::new();
        let _handle = interp.vm_make_task(vm::TaskKind::Orphan, false);
        let runtime = interp.tasks.values().next().expect("registered task").clone();
        let waker = HostWaker::noop();
        runtime.borrow_mut().host_op = Some(vm::PendingHostOp {
            op: Box::new(CountingOp { cancels: cancels.clone(), drops: drops.clone() }),
            waker: waker.clone(),
            generation: 7,
            line: 0,
        });

        clear_task_runtime(&runtime, &driver);
        assert_eq!(cancels.load(Ordering::SeqCst), 1, "cancel exactly once");
        assert_eq!(drops.load(Ordering::SeqCst), 1, "op dropped exactly once");
        assert_eq!(unregisters.load(Ordering::SeqCst), 1, "waker detached from driver exactly once");

        // Clearing again finds no pending operation: counters stay put.
        clear_task_runtime(&runtime, &driver);
        assert_eq!(cancels.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(unregisters.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn short_keeps_first_40_chars_and_appends_ellipsis() {
        // At or under 40 chars the repr is kept whole.
        assert_eq!(short(&Value::int(1)), "1");
        assert_eq!(short(&Value::list(vec![Value::int(1), Value::int(2)])), "[1, 2]");
        assert_eq!(short(&Value::str("hi")), "\"hi\"");
        // Exactly 40 chars (quote + 38 + quote): still kept whole.
        assert_eq!(short(&Value::str_owned("a".repeat(38))), format!("\"{}\"", "a".repeat(38)));
        // 41 chars: first 40 chars plus "..." (the closing quote drops).
        assert_eq!(short(&Value::str_owned("a".repeat(39))), format!("\"{}...", "a".repeat(39)));
        // Long reprs cut at 40 chars, not bytes: 20 euro signs are 22
        // repr chars (kept whole) though well over 40 bytes.
        assert_eq!(short(&Value::str_owned("€".repeat(20))), format!("\"{}\"", "€".repeat(20)));
        assert_eq!(short(&Value::str_owned("€".repeat(39))), format!("\"{}...", "€".repeat(39)));
        // The cut is by char of the repr text, even mid-escape: 30
        // newlines repr as quote, 60 escape chars, quote; the first
        // 40 chars end on the backslash of the 20th escape.
        let mut expected = String::from("\"");
        for _ in 0..19 {
            expected.push_str("\\n");
        }
        expected.push('\\');
        expected.push_str("...");
        assert_eq!(short(&Value::str_owned("\n".repeat(30))), expected);
        // Deeply nested values truncate after the 40-char prefix.
        let mut deep = Value::int(1);
        for _ in 0..2_000 {
            deep = Value::list(vec![deep]);
        }
        assert_eq!(short(&deep), format!("{}...", "[".repeat(40)));
    }

    // #105: results of the shared `range()` template cache must
    // be indistinguishable from fresh lists under every script
    // mutation path (global place, function-local fast path,
    // nested places, sort, `copy()`). The sibling result and a
    // later `range()` for the same spec are asserted unchanged
    // in every case.
    #[test]
    fn range_template_results_independent_under_script_mutation() {
        // append / push / extend / insert (global place path).
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs.append(9)\n[xs, ys]"),
            "[[0, 1, 2, 3, 4, 9], [0, 1, 2, 3, 4]]"
        );
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs.push(9)\nxs.extend([10])\nxs.insert(0, -1)\n[xs, ys]"),
            "[[-1, 0, 1, 2, 3, 4, 9, 10], [0, 1, 2, 3, 4]]"
        );
        // Index assignment and compound index assignment
        // (`set_final` after a COW descend).
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs[0] = 99\n[xs, ys]"),
            "[[99, 1, 2, 3, 4], [0, 1, 2, 3, 4]]"
        );
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs[1] += 10\n[xs, ys]"),
            "[[0, 11, 2, 3, 4], [0, 1, 2, 3, 4]]"
        );
        // pop / remove / clear.
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\np = xs.pop()\n[p, xs, ys]"),
            "[4, [0, 1, 2, 3], [0, 1, 2, 3, 4]]"
        );
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs.remove(1)\n[xs, ys]"),
            "[[0, 2, 3, 4], [0, 1, 2, 3, 4]]"
        );
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs.clear()\n[xs, ys]"),
            "[[], [0, 1, 2, 3, 4]]"
        );
        // sort through the Place path replaces the sorted
        // variable's value; the sibling keeps the original
        // (descending) order, with and without a key function.
        assert_eq!(
            eval_repr("xs = range(5, 0, -1)\nys = range(5, 0, -1)\nxs.sort()\n[xs, ys]"),
            "[[1, 2, 3, 4, 5], [5, 4, 3, 2, 1]]"
        );
        assert_eq!(
            eval_repr("xs = range(5)\nys = range(5)\nxs.sort((x) => 0 - x)\n[xs, ys]"),
            "[[4, 3, 2, 1, 0], [0, 1, 2, 3, 4]]"
        );
        // Sorting a temporary range result discards the sorted
        // copy (existing value-receiver semantics) and leaves
        // every other result untouched.
        assert_eq!(
            eval_repr("xs = range(5, 0, -1)\nrange(5, 0, -1).sort()\nxs"),
            "[5, 4, 3, 2, 1]"
        );
        // Nested places: mutating the nested range result
        // COW-clones it; a fresh `range(3)` is unaffected.
        assert_eq!(
            eval_repr("outer = [range(3)]\nouter[0].append(9)\n[outer, range(3)]"),
            "[[[0, 1, 2, 9]], [0, 1, 2]]"
        );
        assert_eq!(
            eval_repr("outer = [range(3)]\nouter[0][1] = 99\n[outer, range(3)]"),
            "[[[0, 99, 2]], [0, 1, 2]]"
        );
        // `copy()` shares the `Rc`; mutating the copy leaves
        // the original and the template untouched.
        assert_eq!(
            eval_repr("xs = range(4)\nys = xs.copy()\nys.append(9)\n[xs, ys, range(4)]"),
            "[[0, 1, 2, 3], [0, 1, 2, 3, 9], [0, 1, 2, 3]]"
        );
        // Function locals take the VM local fast path for
        // mutating methods and the local place-assignment path.
        assert_eq!(
            eval_repr("function make() { xs = range(5); xs.append(9); xs[0] = 99; return xs }\n[make(), range(5)]"),
            "[[99, 1, 2, 3, 4, 9], [0, 1, 2, 3, 4]]"
        );
        // A closure producing its own range result per call:
        // both calls mutate their own result only.
        assert_eq!(
            eval_repr("function make() { ys = range(3); ys.append(9); return ys }\n[make(), make(), range(3)]"),
            "[[0, 1, 2, 9], [0, 1, 2, 9], [0, 1, 2]]"
        );
        // Mutating a captured binding stays rejected, so a
        // template result captured by a closure cannot be
        // mutated through the capture at all.
        assert_error(
            "function outer() { xs = range(3); function inner() { xs.append(9) }; inner() }\nouter()",
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        // Empty template: appending to one empty result leaves
        // every other empty shape empty.
        assert_eq!(
            eval_repr("xs = range(0)\nys = range(5, 5)\nxs.append(1)\n[xs, ys]"),
            "[[1], []]"
        );
        // Type, equality and repr are exactly as for a fresh
        // list literal.
        assert_eq!(eval_repr("type(range(3))"), "\"list\"");
        assert_eq!(eval_repr("range(3) == [0, 1, 2]"), "true");
        assert_eq!(eval_repr("range(0) == []"), "true");
        assert_eq!(eval_repr("range(3)"), "[0, 1, 2]");
        // Iterating a range result snapshots its `Rc` handle
        // (`OP_FOR_PREPARE`): appending to the variable during
        // iteration COW-clones, so the snapshot still yields
        // exactly the original three elements.
        assert_eq!(
            eval_repr("r = range(3)\ns = 0\nfor x in r { r.append(9); s += x }\n[s, r, range(3)]"),
            "[3, [0, 1, 2, 9, 9, 9], [0, 1, 2]]"
        );
        // The counted `for i in range(...)` fast path is
        // untouched and still never materializes a list.
        assert_eq!(eval_repr("s = 0\nfor i in range(5) { s += i }\ns"), "10");
        assert_eq!(eval_repr("s = 0\nfor i in range(5, 0, -1) { s += i }\ns"), "15");
    }
}
