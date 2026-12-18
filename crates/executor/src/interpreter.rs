use levitas_analysis::bindings::collect_block_bindings;
use levitas_syntax::ast::*;
use levitas_core::error::{err_kind, IResult, RuntimeError};
use levitas_core::ops::{compare_values, resolve_index, to_byte};
use levitas_core::host::{
    validate_exports, Callback, CallbackScope, HostAsyncDriver, HostContext, HostError,
    NativeExport, NativeResult, NativeFnVal, NativeModule, ProcessStdio, ScriptStdio,
};
use levitas_core::value::{validate_map_key, write_repr, Captures, CellVal, ChannelShared, ChannelVal, EnumVal, MapVal, ModuleVal, RecordVal, TaskVal, Value, VmFunctionVal};
use levitas_core::transfer::{EnumTypeKey, NativeFunctionIdentity, RecordTypeKey, TransferResolver, TransferSnapshot, VmFunctionIdentity};
use levitas_core::value::{EnumTypeVal, RecordTypeVal};
use levitas_core::{ChannelGraph, ChannelGraphSweepReport};
use levitas_stdlib::call_builtin_with_stdio;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

pub mod vm;
pub mod module_transfer;
pub mod isolates;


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
struct EvaluatedArgs {
    positional: Vec<Value>,
    keywords: Vec<(String, Value)>,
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

struct ModuleEnv {
    display: String,
    /// Interned once per module environment so every closure defined
    /// in this module clones an Rc bump for VmFunctionVal.module_identity
    /// instead of a fresh String (#99). Module cache keys and transfer
    /// snapshots still carry plain String copies.
    identity: Rc<str>,
    #[allow(dead_code)]
    canonical: Option<PathBuf>,
    /// Module-owned global storage (SPEC §13.4): each statically known global
    /// has a fixed slot; None means declared but not yet assigned.
    global_names: Vec<String>,
    global_index: HashMap<String, usize>,
    global_slots: Vec<Option<Value>>,
    imports: HashMap<String, Value>,
    /// Symbolic import wiring (SPEC 10.7 module-environment transfer):
    /// binding name -> (dependency module id, exported name for
    /// `from ... import` bindings, `None` for namespace imports). The
    /// `imports` values alone cannot identify the dependency of a
    /// plain-data `from` import, so transfer rebuilds bindings from
    /// this map by module/export identity instead of copying values.
    import_sources: HashMap<String, (usize, Option<String>)>,
    exports: HashMap<String, Value>,
    initialized: bool,
}

impl ModuleEnv {
    fn new(display: String, identity: Rc<str>, canonical: Option<PathBuf>) -> Self {
        ModuleEnv {
            display,
            identity,
            canonical,
            global_names: Vec::new(),
            global_index: HashMap::new(),
            global_slots: Vec::new(),
            imports: HashMap::new(),
            import_sources: HashMap::new(),
            exports: HashMap::new(),
            initialized: false,
        }
    }
    fn ensure_global_slot(&mut self, name: &str) -> u16 {
        if let Some(idx) = self.global_index.get(name) {
            return *idx as u16;
        }
        let idx = self.global_names.len();
        self.global_names.push(name.to_string());
        self.global_index.insert(name.to_string(), idx);
        self.global_slots.push(None);
        idx as u16
    }
    fn global_get(&self, name: &str) -> Option<&Value> {
        let idx = *self.global_index.get(name)?;
        self.global_slots.get(idx).and_then(|v| v.as_ref())
    }
    fn global_contains(&self, name: &str) -> bool {
        self.global_get(name).is_some()
    }
    fn globals_clear(&mut self) {
        self.global_names.clear();
        self.global_index.clear();
        self.global_slots.clear();
    }
}

#[derive(Clone)]
enum ImportKind {
    Import { binding: String },
    From { items: Vec<(String, String)> },
}

#[derive(Clone)]
pub(crate) struct ImportDeclInfo {
    dotted: String,
    kind: ImportKind,
    dep_id: Option<usize>,
}

impl ImportDeclInfo {
    fn bindings(&self) -> Vec<String> {
        match &self.kind {
            ImportKind::Import { binding } => vec![binding.clone()],
            ImportKind::From { items } => items.iter().map(|(_, b)| b.clone()).collect(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LoadedModule {
    id: usize,
    stmts: Vec<Stmt>,
    decls: Vec<ImportDeclInfo>,
}

/// Build the `id -> position` index for a loaded-module table once, so
/// init planning/progress look modules up in O(1) instead of scanning
/// the Vec per module. First entry wins for a duplicate id, matching
/// the previous linear search for the first matching id; the Vec
/// itself is retained for load-order iteration.
pub(crate) fn loaded_module_index(loaded: &[LoadedModule]) -> HashMap<usize, usize> {
    let mut by_id = HashMap::with_capacity(loaded.len());
    for (pos, lm) in loaded.iter().enumerate() {
        by_id.entry(lm.id).or_insert(pos);
    }
    by_id
}

#[allow(dead_code)]
struct LoadFrame {
    id: usize,
    identity: String,
    display: String,
}

/// In-progress module load chain (`load_module_graph` recursion) with an
/// identity -> stack-position index for O(1) cycle checks. The Vec keeps
/// load order for cycle messages; the map mirrors it (identities on the
/// stack are unique: a repeat is reported as a cycle before it is pushed).
struct LoadStack {
    frames: Vec<LoadFrame>,
    pos_by_identity: HashMap<String, usize>,
}

impl LoadStack {
    fn new() -> Self {
        Self { frames: Vec::new(), pos_by_identity: HashMap::new() }
    }

    fn with_root(frame: LoadFrame) -> Self {
        let mut stack = Self::new();
        stack.push(frame);
        stack
    }

    fn push(&mut self, frame: LoadFrame) {
        let pos = self.frames.len();
        self.pos_by_identity.insert(frame.identity.clone(), pos);
        self.frames.push(frame);
    }

    fn pop(&mut self) {
        if let Some(frame) = self.frames.pop() {
            self.pos_by_identity.remove(&frame.identity);
        }
    }

    fn position(&self, identity: &str) -> Option<usize> {
        self.pos_by_identity.get(identity).copied()
    }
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
enum SegRef<'a> {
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
struct TrackedChannel {
    shared: Arc<ChannelShared>,
    wrappers: HashMap<usize, Weak<ChannelVal>>,
}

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
    modules: Vec<ModuleEnv>,
    script_args: Vec<String>,
    project_root: PathBuf,
    project_root_override: Option<PathBuf>,
    module_cache: HashMap<String, usize>,
    native_modules: HashMap<String, NativeModule>,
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
    // Live-cell registry for the scoped Cell-rooted cycle collector
    // (SPEC 10.5): Weak handles only, keyed by cell allocation address.
    // Empty (and never allocated beyond the map itself) for cell-free
    // scripts, which therefore pay zero collector cost.
    live_cells: HashMap<usize, Weak<CellVal>>,
    // Creations (new handles) since the last sweep; mere uses/dispatches
    // of already-known cells never increment this (SPEC 10.5 trigger).
    cell_creations_since_sweep: usize,
    // Set once any cell has ever been registered; gates deep scans of
    // native/host results so cell-free scripts allocate/scan nothing.
    cells_ever_existed: bool,
    // Last thread-local cell creation epoch observed by a deep boundary
    // scan; catches the first cell arriving nested inside a native/host
    // container without making cell-free calls scan repeatedly.
    cell_creation_epoch_seen: u64,
    cell_sweep_count: u64,
    // Task creations since the last scoped sweep (same bounded trigger
    // policy as cells, SPEC 10.5/10.7): mere handle uses never count.
    task_creations_since_sweep: usize,
    // Non-internal task registrations ever performed by this isolate
    // (#85): bumped only at the single registration chokepoint
    // (`vm_register_task`) for `!internal` tasks, so internal
    // root/wrapper tasks (the ModuleInit root, await wrappers, child
    // roots, external-sync entry scopes) never count. The deep-scan
    // gate consults this counter in place of `tasks.is_empty()`,
    // which the ever-present internal ModuleInit root made
    // permanently false during scripts.
    user_task_registrations: u64,
    // Channel handles adopted by this isolate (SPEC 10.7), keyed by
    // shared-core allocation. Empty — and never scanned beyond the
    // empty check — for channel-free scripts, which therefore pay
    // zero channel-collector cost.
    live_channels: HashMap<usize, TrackedChannel>,
    channels_ever_existed: bool,
    channel_creation_epoch_seen: u64,
    channel_creations_since_sweep: usize,
    // Single-bool collector gate (#152): set at the three creation
    // chokepoints (cell/task/channel registration) the moment any one
    // per-kind counter reaches the legacy threshold of 16, and cleared
    // when the sweep resets those counters. The per-kind counters are
    // retained so the trigger semantics are bit-for-bit the old
    // `any counter >= 16` (a mixed 15+15+15 heap does not arm); the hot
    // safepoint path now costs one bool load instead of three counter
    // loads/compares on every statement/loop boundary.
    scoped_sweep_armed: bool,
    // Generational nursery (#51): handles created since the last
    // FULL sweep. Nursery sweeps seed discovery only from these
    // handles, so retained handles appended to a list cost O(young)
    // per sweep instead of O(live heap) every 16 creations. Empty
    // (never allocated beyond the sets) for handle-free scripts.
    nursery_cells: HashSet<usize>,
    nursery_tasks: HashSet<usize>,
    nursery_channels: HashSet<(usize, usize)>,
    creations_since_full_sweep: usize,
    next_full_sweep_threshold: usize,
    // Nodes proven live by a recent sweep. Nursery discovery stops
    // at these (conservative old-generation boundary): edges out of
    // them count as external references, never as garbage. Cleared
    // and rebuilt by every full sweep; a stale entry (address
    // reuse) can only delay collection to the next full sweep.
    promoted_nodes: HashSet<usize>,
    nursery_sweep_count: u64,
    collector_nodes_visited: u64,
    // Deep boundary-scan node visits (#61 scaling diagnostic): one
    // per value popped by `register_values_deep_inner`'s scan loop.
    // Roots-batch adoption shares one seen set, so aliased roots
    // cost O(1) root pops instead of rescanning the shared graph.
    deep_registration_nodes_visited: u64,
    // Per-owner incomplete-child key sets (#51 F1): owner -> keys
    // whose owned-child entry is still incomplete. Maintained at
    // attach, completion, mark-observed, and bookkeeping pruning
    // (#38: pruning removes dropped incomplete keys from the set
    // instead of rebuilding it by rescanning) so the nursery
    // evictable check is an O(1) lookup, never a scan of the owner
    // children list (which grows with retained children).
    incomplete_owned_children: HashMap<usize, HashSet<usize>>,
    nursery_evictable_evaluations: u64,
    nursery_evictable_owner_steps: u64,
    // The thread-safe channel graph this isolate registers its
    // channels in and sweeps at safepoints. One graph should be
    // shared by every isolate of a program (see `set_channel_graph`);
    // the default per-interpreter graph keeps single-isolate scripts
    // correct without any setup. Lazily initialized on first channel
    // adoption or explicit access, so channel-free scripts never
    // initialize the channel collector (SPEC 10.7 zero-cost gate).
    channel_graph: OnceLock<Arc<ChannelGraph>>,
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
}

impl Interpreter {
    pub fn new() -> Self {
        let root = ModuleEnv::new("main".to_string(), Rc::from("repl:root"), None);
        Interpreter {
            id: next_interpreter_id(),
            modules: vec![root],
            script_args: Vec::new(),
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_root_override: None,
            module_cache: HashMap::new(),
            native_modules: HashMap::new(),
            host_async_driver: None,
            stdio: StdioHandle::process(),
            isolate_spawner: None,
            external_queue: Arc::new(isolates::ExternalWakeQueue::new()),
            external_cancel: None,
            external_cancel_applied: false,
            external_root_key: None,
            callback_scope: Rc::new(RefCell::new(HashMap::new())),
            next_callback_id: 1,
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
    pub fn set_project_root(&mut self, root: PathBuf) {
        let root = absolutize_path(&root);
        self.project_root_override = Some(root.clone());
        self.project_root = root;
    }

    pub fn set_project_root_override(&mut self, root: Option<PathBuf>) {
        if let Some(root) = root { self.set_project_root(root); }
    }

    pub fn project_root(&self) -> &Path { &self.project_root }

    /// This interpreter's unique identity. Values materialized for this
    /// interpreter (native functions, callbacks) are bound to it.
    pub fn interpreter_id(&self) -> u64 { self.id }

    /// Replace the standard I/O handles used by 'print', 'input', and
    /// standard-library I/O (SPEC 10.6). The default is the process
    /// stdin/stdout.
    pub fn set_stdio(&mut self, stdio: Box<dyn ScriptStdio>) {
        self.stdio = StdioHandle::Local(stdio);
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

    /// Register a native module descriptor (SPEC 10.2/10.6). Registration
    /// only records the descriptor: no namespace is allocated and no
    /// module code runs until first import. Rejected for the reserved
    /// `std` namespace, duplicate module names, and structurally invalid
    /// descriptors (bad names, duplicate exports, bad arities).
    pub fn register_native_module(&mut self, module: NativeModule) -> Result<(), String> {
        let name = module.name().to_string();
        if name == "std" || name.starts_with("std.") {
            return Err(format!("cannot register native module '{}': 'std' is reserved", name));
        }
        module.validate()?;
        if self.native_modules.contains_key(&name) {
            return Err(format!("cannot register native module '{}': already registered", name));
        }
        self.native_modules.insert(name, module);
        Ok(())
    }
    /// Track a cell handle in the live-cell registry (Weak only).
    /// Called when std.cell creates a cell, when a native/host call
    /// returns one, and when the interpreter dispatches a method on one
    /// (covering handles constructed by embedder Rust code).
    fn register_cell_value(&mut self, value: &Value) {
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

    /// Track a task handle in the task registry if absent (an
    /// already-registered handle is an O(1) map lookup and never counts
    /// toward the sweep trigger). Runtime state lives in the registry
    /// entry; the handle allocation itself is the key.
    fn register_task_value(&mut self, value: &Value) {
        if let Value::Task(_) = value {
            self.ensure_task_registered(value);
        }
    }

    /// The channel graph this isolate registers adopted channels in
    /// and sweeps at collection safepoints (SPEC 10.7). Isolates of
    /// one program should share one graph: a parent handing channels
    /// to a child isolate (or a channels runtime driving several
    /// interpreters) calls `set_channel_graph` with the same `Arc`
    /// on every isolate before channels are adopted, so cycles
    /// spanning isolates mark and sweep against one registry.
    pub fn channel_graph(&self) -> Arc<ChannelGraph> {
        self.graph_handle()
    }

    /// The channel graph if this isolate has initialized one (by
    /// adopting a channel, receiving one, sharing one with
    /// `set_channel_graph`, or calling `channel_graph`), without
    /// initializing it. `None` for an isolate that has never touched
    /// a channel: channel-free scripts never initialize the channel
    /// collector (SPEC 10.7 zero-cost gate), and embedders/tests can
    /// observe that here.
    pub fn channel_graph_if_initialized(&self) -> Option<Arc<ChannelGraph>> {
        self.channel_graph.get().cloned()
    }

    fn graph_handle(&self) -> Arc<ChannelGraph> {
        self.channel_graph
            .get_or_init(|| Arc::new(ChannelGraph::new()))
            .clone()
    }

    /// Share an existing channel graph with this isolate (SPEC 10.7
    /// integration contract). Channels already adopted by this
    /// isolate are registered in the new graph; adopt channels only
    /// after this call where possible. The previous graph keeps only
    /// weak registrations, pruned on its next use.
    pub fn set_channel_graph(&mut self, graph: Arc<ChannelGraph>) {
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
    pub fn note_channel_value(&mut self, value: &Value) {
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
    pub fn adopt_channel_value(&mut self, value: &Value) {
        self.track_channel_value(value, true);
    }

    fn track_channel_value(&mut self, value: &Value, charge: bool) {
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
    fn prune_dead_channel_wrappers(&mut self) -> bool {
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
    fn prune_dead_young_channel_wrappers(&mut self) -> bool {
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
    fn release_swept_channel_wrapper(&mut self, shared_key: usize, wrap_key: usize, shared: &Arc<ChannelShared>) -> bool {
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
    pub fn live_channel_count(&mut self) -> usize {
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
    pub fn collect_channel_graph(&mut self) -> ChannelGraphSweepReport {
        self.prune_dead_channel_wrappers();
        // No graph was ever initialized and no channel is tracked
        // (tracking initializes the graph), so a channel-free isolate
        // sweeps nothing without paying to initialize the collector.
        match self.channel_graph.get() {
            Some(graph) => graph.clone().sweep_unreachable(),
            None => ChannelGraphSweepReport::default(),
        }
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
            native_exports.insert(name.clone(), self.modules[id].exports.clone());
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

    /// Resolve a defining module's stable identity string to this
    /// isolate's module id (SPEC 10.7 symbolic module rebinding). A
    /// loaded/copied module's identity is preserved across the spawn
    /// tree, so functions sent over channels rebind by module identity
    /// without any per-spawn interpreter-id alias registry. The
    /// module cache is consulted first (it points at the copied
    /// module when the fresh child root shares the entry identity);
    /// otherwise module 0 is preferred only when no non-root module
    /// shares the identity.
    fn resolve_module_identity(&self, identity: &str) -> Option<usize> {
        if let Some(&id) = self.module_cache.get(identity) {
            return Some(id);
        }
        let mut matches = self
            .modules
            .iter()
            .enumerate()
            .filter(|(_, env)| &*env.identity == identity)
            .map(|(id, _)| id);
        let first = matches.next()?;
        if first == 0 {
            if let Some(copied) = matches.next() {
                return Some(copied);
            }
        }
        Some(first)
    }

    /// The destination module-environment binding for a capture-free
    /// named function: the value bound under `name` in `module_id`
    /// (global slot, export, or import) when it is a VM function with
    /// the same prototype. `None` when the destination environment
    /// does not bind that proto under that name.
    fn env_bound_function(&self, module_id: usize, name: &str, proto_id: usize) -> Option<Value> {
        let env = self.modules.get(module_id)?;
        for candidate in [env.global_get(name), env.exports.get(name), env.imports.get(name)] {
            if let Some(Value::VmFunction(func)) = candidate {
                if func.proto_id == proto_id {
                    return candidate.cloned();
                }
            }
        }
        None
    }

    /// The wake sink if initialized (scheduler drains must not
    /// initialize it for channel-free scripts).
    pub(crate) fn channel_wakes_if_initialized(&self) -> Option<Arc<vm::ChannelWakeQueue>> {
        self.channel_wakes.get().cloned()
    }

    /// Deep variant used for values crossing the native boundary: track
    /// every cell in the returned graph (cycle-safe via a visited set).
    /// Channel handles in the graph are noted the same way (opaque
    /// leaves: tracked in the isolate registry and channel graph,
    /// never traced through).
    /// Only native/host boundaries take this path; ordinary script values
    /// and builtins never pay for the scan. Zero-cost gate (SPEC 13.3):
    /// a top-level cell/channel registers in O(1) with no allocation, and
    /// container scans run only once some cell/channel has ever existed
    /// (cells_ever_existed/channels_ever_existed), a cell/channel was
    /// constructed on this thread since the last scan (creation epochs),
    /// or a user task has ever been registered here
    /// (user_task_registrations, #85) - handle-free native/host results
    /// allocate no Vec/HashSet and are not traversed.
    fn register_cells_deep(&mut self, value: &Value) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        self.register_values_deep_inner(value, false, false, &mut seen, &mut stack);
    }

    /// Charged deep adoption of every root of ONE materialization
    /// (module globals/exports, callable, and args), sharing a
    /// single seen set and stack across all roots (#61). Unlike
    /// native-boundary registration, channel wrappers here were
    /// never charged by a producer, so each new wrapper is charged
    /// one external reference (see adopt_channel_value). The scan
    /// is forced: a fresh destination isolate has no
    /// creation-epoch history to gate on.
    ///
    /// Exactly-once charging argument: one materialization universe
    /// (TransferSnapshot::materialize_roots) memoizes per snapshot
    /// node, so aliased roots contain clones of the SAME Rc
    /// allocations — a source channel node becomes one destination
    /// wrapper object, shared by every alias. The shared seen set
    /// (keyed by Rc allocation address) therefore skips
    /// re-expansion only for allocations already fully expanded in
    /// this batch; their children were pushed (and their
    /// cells/tasks/channels registered or charged) on that first
    /// expansion. A DISTINCT wrapper has a distinct allocation and
    /// is reachable only through a distinct parent expansion or as
    /// a bare root, so it cannot be skipped — and channel/task
    /// leaves are still visited per encounter from distinct expanded
    /// parents, where track_channel_value's already-tracked check
    /// (keyed by wrapper allocation) makes the same wrapper charge
    /// exactly once and register_task_value/register_cell_value
    /// are insert-if-absent. Bare channel/cell/task roots keep the
    /// same per-root pre-loop handling as the single-value path.
    /// One empty HashSet/Vec serve the whole batch (no heap
    /// allocation until the first trackable node is scanned).
    pub(crate) fn adopt_values_deep_roots(&mut self, roots: &[&Value]) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        for root in roots {
            self.register_values_deep_inner(root, true, true, &mut seen, &mut stack);
        }
    }

    /// Forced deep noting for values this interpreter just
    /// materialized from a snapshot whose channel handles were
    /// already external-charged by conversion
    /// (`materialize_snapshot_internal_edges`, as on the isolate
    /// result handoff): wrappers are tracked without charging, and
    /// the scan is forced so bare-cell/container roots on this
    /// thread cannot be epoch-gated away.
    pub(crate) fn note_values_deep(&mut self, value: &Value) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = Vec::new();
        self.register_values_deep_inner(value, false, true, &mut seen, &mut stack);
    }

    fn register_values_deep_inner(&mut self, value: &Value, charge_channels: bool, force: bool, seen: &mut HashSet<usize>, stack: &mut Vec<Value>) {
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
                self.register_task_value(value);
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
                    self.register_task_value(&current);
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

    /// Number of still-live registered cells (prunes dead Weak entries).
    pub fn live_cell_count(&mut self) -> usize {
        self.live_cells.retain(|_, weak| weak.upgrade().is_some());
        self.live_cells.len()
    }

    /// How many Cell-rooted collection sweeps have actually run.
    /// Cell-free scripts never run a sweep, so this stays 0 for them.
    pub fn cell_sweep_count(&self) -> u64 {
        self.cell_sweep_count
    }

    /// How many nursery (young-generation) sweeps have run (#51).
    /// Nursery sweeps only seed discovery from handles created
    /// since the last full sweep; full sweeps are counted by
    /// cell_sweep_count / scoped_sweep_count.
    pub fn nursery_sweep_count(&self) -> u64 {
        self.nursery_sweep_count
    }

    /// Deterministic total of graph nodes ever inserted into the
    /// scoped collector's working map, across nursery and full
    /// sweeps (#51 scaling diagnostic; the old every-16-creations
    /// full sweep made this quadratic for retained handles).
    pub fn scoped_collector_nodes_visited(&self) -> u64 {
        self.collector_nodes_visited
    }

    /// Deterministic total of values popped by deep boundary scans
    /// (register_values_deep_inner, #61 scaling diagnostic). Batch
    /// adoption via adopt_values_deep_roots shares one seen set
    /// across all roots of a materialization, so R aliased roots over
    /// an N-node shared graph visit O(N + R) nodes, not O(R x N).
    pub fn deep_registration_nodes_visited(&self) -> u64 {
        self.deep_registration_nodes_visited
    }

    /// How many garbage-task evictable checks nursery sweeps ran (#51 F1).
    pub fn nursery_evictable_evaluations(&self) -> u64 {
        self.nursery_evictable_evaluations
    }

    /// Deterministic work units spent inside nursery_task_evictable
    /// owner/waiter checks (#51 F1): waiter entries examined plus one
    /// per O(1) incomplete-set lookup. Must stay O(1) per evaluation;
    /// the pre-fix owner-children list scan made it O(owner children).
    pub fn nursery_evictable_owner_steps(&self) -> u64 {
        self.nursery_evictable_owner_steps
    }

    /// Number of tasks whose runtime is still registered. Completed
    /// tasks whose handle is no longer referenced by any value (the
    /// registry runtime's own handle is the only remaining strong
    /// reference to the handle allocation) are evicted first, so this
    /// also serves as the Weak-style eviction point for the registry:
    /// evicting drops the runtime, its frames and its cached outcome.
    /// A still-reachable handle (any alias anywhere) keeps the entry.
    pub fn live_task_count(&mut self) -> usize {
        self.prune_unreferenced_completed_tasks();
        self.tasks.values().filter(|r| !r.try_borrow().map(|t| t.internal).unwrap_or(false)).count()
    }

    /// Whether any non-internal (script-visible) task is registered.
    /// Internal root/wrapper tasks never trigger or count as scoped
    /// collector work, preserving the zero-cost gate for scripts that
    /// create no cell/task/channel of their own.
    pub(crate) fn has_user_tasks(&self) -> bool {
        self.tasks.values().any(|r| !r.try_borrow().map(|t| t.internal).unwrap_or(false))
    }

    /// Evict completed task runtimes no handle value references any
    /// more (SPEC 6.7: completed results live only as long as a handle
    /// is reachable). Queued/current tasks are never evicted here.
    fn prune_unreferenced_completed_tasks(&mut self) {
        let mut evict: Vec<usize> = Vec::new();
        for (key, runtime) in &self.tasks {
            if self.current_task == Some(*key) {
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
        let driver = self.host_async_driver.clone();
        for key in &evict {
            if let Some(runtime) = self.tasks.remove(key) {
                clear_task_runtime(&runtime, &driver);
            }
        }
        self.prune_task_bookkeeping(&evict);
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
    fn prune_task_bookkeeping(&mut self, _evicted: &[usize]) {
        let tasks_keys: HashSet<usize> = self.tasks.keys().copied().collect();
        for (key, runtime) in self.tasks.iter() {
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
        for key in self.ready_queue.drain(..) {
            if self.tasks.contains_key(&key) {
                queue.push_back(key);
            }
        }
        self.ready_queue = queue;
        // No parallel queued set to retain (#157): surviving queue
        // entries belong to runtimes still in `tasks`, whose `queued`
        // flag is already true; dropped entries' runtimes are gone
        // with them, so flag and queue stay in step by construction.
    }

    /// Alias naming the unified scoped sweep counter (cells + tasks).
    /// Counts full sweeps only; nursery sweeps are counted
    /// separately by nursery_sweep_count (#51).
    pub fn scoped_sweep_count(&self) -> u64 {
        self.cell_sweep_count
    }

    /// Reset the full-sweep pacer after a full sweep (#51): the next
    /// full sweep is due after at least as many new creations as
    /// there are registered handles (minimum 16), so full-heap work
    /// is geometrically spaced and amortizes to O(1) per creation.
    /// Nursery membership resets here; discovery in the next nursery
    /// sweeps starts from handles created after this point.
    fn finish_full_sweep_pacing(&mut self) {
        self.creations_since_full_sweep = 0;
        let registered = self
            .live_cells
            .len()
            .saturating_add(self.tasks.len())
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
    fn nursery_task_evictable(&mut self, key: usize, runtime: &Rc<RefCell<vm::TaskRuntime>>) -> bool {
        self.nursery_evictable_evaluations += 1;
        if self.current_task == Some(key) {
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
            if self.tasks.contains_key(&waiter) {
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
    fn maybe_collect_scoped_cycles(&mut self) {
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
        let registered = self.live_cells.len() + self.tasks.len() + self.live_channels.len();
        if registered <= 128 || self.creations_since_full_sweep >= self.next_full_sweep_threshold {
            self.collect_scoped_cycles();
        } else {
            let (cells, tasks) = self.collect_scoped_cycles_inner_impl(false);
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
    pub(crate) fn scoped_cycle_safepoint(&mut self) {
        self.maybe_collect_scoped_cycles();
    }

    /// Safepoint hook for the future async host bridge: call after a
    /// host/native operation returns so abandoned cycles are reclaimed
    /// promptly without waiting for the next statement boundary.
    pub(crate) fn host_return_safepoint(&mut self) {
        self.maybe_collect_scoped_cycles();
    }

    /// Run the scoped cycle collector now (SPEC 10.5/10.7) and return
    /// how many unreachable shared handles (cells + tasks) were
    /// reclaimed. Kept under its historical name; the sweep is unified.
    pub fn collect_cell_cycles(&mut self) -> usize {
        self.collect_scoped_cycles_inner_impl(true).0
    }

    /// Unified scoped sweep: returns cells + user tasks reclaimed.
    /// Internal root/wrapper tasks are evicted silently and never
    /// counted, so historical cell-only counts are preserved.
    pub fn collect_scoped_cycles(&mut self) -> usize {
        let (cells, tasks) = self.collect_scoped_cycles_inner_impl(true);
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
    fn collect_scoped_cycles_inner_impl(&mut self, full: bool) -> (usize, usize) {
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
            if self.live_cells.is_empty() && self.tasks.is_empty() {
                if channel_zero {
                    self.graph_handle().sweep_unreachable();
                }
                self.promoted_nodes.clear();
                self.finish_full_sweep_pacing();
                return (0, 0);
            }
            self.live_cells.retain(|_, weak| weak.upgrade().is_some());
            if self.live_cells.is_empty() && !self.has_user_tasks() {
                // Only internal root/wrapper tasks remain: evict completed
                // ones silently without counting a sweep (zero-cost gate).
                self.prune_unreferenced_completed_tasks();
                if channel_zero {
                    self.graph_handle().sweep_unreachable();
                }
                self.promoted_nodes.clear();
                self.finish_full_sweep_pacing();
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
            for (key, runtime) in &self.tasks {
                if matches!(runtime.try_borrow().map(|t| t.state), Ok(vm::TaskState::Running)) {
                    forced.insert(*key);
                }
            }
            forced.extend(self.ready_queue.iter().copied());
            if let Some(current) = self.current_task {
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
                for (key, runtime) in &self.tasks {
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
                    if let Some(runtime) = self.tasks.get(key) {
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
                    if let Some(child) = self.cycle_node_for(value) {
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
                if let Some(runtime) = self.tasks.get(&key).cloned() {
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
                self.current_task == Some(*ptr)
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
                    if self.nursery_task_evictable(*ptr, runtime) {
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
                    clear_task_runtime(runtime, &self.host_async_driver);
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
                self.tasks.remove(key);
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
            self.tasks.retain(|key, _| live.contains(key));
            self.prune_task_bookkeeping(&evicted_tasks);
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
            self.finish_full_sweep_pacing();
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
    fn cycle_node_for(&self, value: &Value) -> Option<CycleNode> {
        match value {
            Value::Task(rc) => {
                let ptr = Rc::as_ptr(rc) as usize;
                self.tasks.get(&ptr).map(|runtime| CycleNode::Task {
                    handle: rc.clone(),
                    runtime: runtime.clone(),
                })
            }
            _ => CycleNode::of(value),
        }
    }

    /// Register a bundled native module descriptor (SPEC 10.5/10.6). This is
    /// the internal counterpart of register_native_module for the
    /// reserved std.* namespace: embedder-registered modules are rejected
    /// there, bundled ones are accepted here. Registration only records
    /// the descriptor; the module materializes lazily, once, on first
    /// import (see load_module_graph).
    pub fn register_bundled_module(&mut self, module: NativeModule) -> Result<(), String> {
        let name = module.name().to_string();
        if !name.starts_with("std.") {
            return Err(format!("cannot register bundled module '{}': bundled modules live under 'std.'", name));
        }
        module.validate()?;
        if self.native_modules.contains_key(&name) {
            return Err(format!("cannot register native module '{}': already registered", name));
        }
        self.native_modules.insert(name, module);
        Ok(())
    }

    /// Enable every bundled standard-library module (std.math, std.json, std.cell, std.task, std.isolate, std.time, std.channel, std.fs, std.env, std.process)
    /// by registering their descriptors (SPEC 10.5/10.6). The CLI enables
    /// all bundled modules this way; an embedder may instead register a
    /// subset via register_bundled_module. An interpreter created with
    /// Interpreter::new() has no bundled modules enabled, so importing
    /// std.* is a module-not-found load error until this is called
    /// (capability scoping, SPEC 10.2/10.6).
    pub fn register_bundled_modules(&mut self) -> Result<(), String> {
        for module in levitas_stdlib::bundled_modules() {
            self.register_bundled_module(module)?;
        }
        Ok(())
    }

    fn make_callback(&mut self, callee: &Value) -> Callback {
        self.register_cells_deep(callee);
        let id = self.next_callback_id;
        self.next_callback_id += 1;
        self.callback_scope.borrow_mut().insert(id, callee.clone());
        Callback::scope_owned(Rc::downgrade(&self.callback_scope), self.id, id)
    }

    fn invoke_callback(&mut self, callback: &Callback, args: &[Value], line: usize) -> IResult<Value> {
        if callback.interpreter_id() != self.id {
            return Err(err_kind(line, "host", "callback belongs to a different interpreter"));
        }
        if let Err(e) = callback.check_origin_thread() {
            return Err(host_err(line, &e));
        }
        for arg in args {
            self.register_cells_deep(arg);
        }
        let callee = callback.resolve().map_err(|e| host_err(line, &e))?;
        self.call_value_slice(&callee, args, line)
    }

    fn host_context(&mut self, line: usize) -> EngineHostContext<'_> {
        EngineHostContext { interp: self, line }
    }

    fn dispatch_host_method(&mut self, receiver: &Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
        };
        if let Value::Host(h) = receiver {
            if h.check_async_method_call_if_async(method, args.len()).map_err(|e| host_err(line, &e))? {
                // Async host method (SPEC 10.6): arity/closed checks run
                // at the call site now; the producer runs only when the
                // returned lazy task starts. Keywords were rejected by
                // the caller paths before dispatch (positional-only).
                for arg in args { self.register_cells_deep(arg); }
                // Owned copy required (#98 audit): the lazy task outlives
                // this call and runs the producer only when started, so
                // the argument slice cannot be borrowed into it.
                return Ok(self.engine_make_async_host_method_task(receiver.clone(), method.to_string(), args.to_vec(), line));
            }
        }
        let mut ctx = self.host_context(line);
        let result = host.call_method(&mut ctx, method, args).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            self.host_return_safepoint();
            // The iterator protocol wraps each stepped value in a
            // [true, value] pair list (core host bridge), so also
            // register the payload element directly (O(1) for a cell).
            if method == "next" {
                if let Value::List(items) = value {
                    if let Some(payload) = items.get(1) {
                        self.register_cells_deep(payload);
                    }
                }
            }
        }
        result
    }

    fn host_property(&mut self, receiver: &Value, name: &str, line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
        };
        let mut ctx = self.host_context(line);
        let result = host.property(&mut ctx, name).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            self.host_return_safepoint();
        }
        result
    }

    fn get_attribute_ctx(&mut self, base: &Value, name: &str, line: usize) -> IResult<Value> {
        match base {
            Value::Host(_) => self.host_property(base, name, line),
            _ => get_attribute(base, name, line),
        }
    }

    fn host_iterator_step(&mut self, receiver: &Value, line: usize) -> IResult<Option<Value>> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            _ => return Err(err_kind(line, "type", "cannot iterate over host")),
        };
        let result = host.step().map_err(|e| host_err(line, &e));
        if let Ok(Some(value)) = &result {
            self.register_cells_deep(value);
        }
        result
    }

    fn module_export_value(&self, mv: &ModuleVal, name: &str, line: usize) -> IResult<Value> {
        if mv.interpreter_id != self.id {
            return Err(err_kind(line, "host", "module belongs to a different interpreter"));
        }
        if let Some(env) = self.modules.get(mv.id) {
            if &*env.identity != mv.identity.as_str() {
                return Err(err_kind(line, "host", "module belongs to a different interpreter"));
            }
            if let Some(v) = env.exports.get(name) { return Ok(v.clone()); }
        } else if !mv.identity.is_empty() {
            return Err(err_kind(line, "host", "module belongs to a different interpreter"));
        }
        if name.starts_with('_') {
            Err(err_kind(line, "value", format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err_kind(line, "key", format!("module '{}' has no exported name '{}'", mv.display, name)))
        }
    }

    fn namespace_value(&self, module_id: usize) -> Value {
        let env = &self.modules[module_id];
        Value::Module(Rc::new(ModuleVal {
            id: module_id,
            display: env.display.clone(),
            identity: env.identity.to_string(),
            interpreter_id: self.id,
        }))
    }


    pub fn run(&mut self, stmts: &[Stmt]) -> IResult<()> {
        let result = self.vm_run_stmts(stmts);
        self.collect_cell_cycles();
        result
    }

    /// REPL execution: returns the value of a trailing expression statement, if any.
    /// Success runs the paced safepoint; an error runs the forced
    /// full sweep before returning (#51 F2), mirroring run(), so
    /// cycles abandoned by a failing REPL batch are not left for
    /// the next batch to discover.
    pub fn run_repl(&mut self, stmts: &[Stmt]) -> IResult<Option<Value>> {
        match self.vm_run_repl(stmts) {
            Ok(value) => {
                self.maybe_collect_scoped_cycles();
                Ok(value)
            }
            Err(e) => {
                self.collect_cell_cycles();
                Err(e)
            }
        }
    }

    // Mutating-method classification lives on the interned MethodId
    // (core ops, #144): id.is_receiver_mutating(receiver) is the
    // receiver-dependent table and id.flags() carries the
    // receiver-independent MUTATING_NAME set, so the VM never
    // re-matches method name strings per call.

    fn call_module_export_value(&mut self, receiver: &Value, name: &str, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        let mv = match receiver {
            Value::Module(mv) => mv.clone(),
            _ => unreachable!("call_module_export_value on non-module"),
        };
        if let Some(env) = self.modules.get(mv.id) {
            if let Some(v) = env.exports.get(name) {
                let v = v.clone();
                return self.call_value_with_args(&v, args, line);
            }
        }
        if name.starts_with('_') {
            Err(err_kind(line, "value", format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err_kind(line, "key", format!("module '{}' has no exported name '{}': module has no method '{}'", mv.display, name, name)))
        }
    }

    /// Keywords-free module-export call on a borrowed positional slice
    /// (#98): the common dispatch shape (no keyword arguments) avoids
    /// materializing an `EvaluatedArgs` Vec at the module boundary. The
    /// slice is caller-owned storage external to the interpreter, so
    /// callee execution (`&mut self`) cannot mutate it; VM callees clone
    /// the headers into frame registers, native/builtin callees consume
    /// the slice directly, and lazy async native callees still copy into
    /// owned task args inside `call_native_function_slice`.
    fn call_module_export_value_slice(&mut self, receiver: &Value, name: &str, args: &[Value], line: usize) -> IResult<Value> {
        let mv = match receiver {
            Value::Module(mv) => mv.clone(),
            _ => unreachable!("call_module_export_value_slice on non-module"),
        };
        if let Some(env) = self.modules.get(mv.id) {
            if let Some(v) = env.exports.get(name) {
                let v = v.clone();
                return self.call_value_slice(&v, args, line);
            }
        }
        if name.starts_with('_') {
            Err(err_kind(line, "value", format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err_kind(line, "key", format!("module '{}' has no exported name '{}': module has no method '{}'", mv.display, name, name)))
        }
    }

    fn sorted_items(&mut self, items: &[Value], args: &[Value], line: usize) -> IResult<Vec<Value>> {
        let mut keys: Vec<Value> = Vec::with_capacity(items.len());
        if args.is_empty() {
            keys.extend(items.iter().cloned());
        } else {
            for item in items {
                // Stack temp (#98): the comparator clones the header
                // into its frame registers; no argument Vec materializes.
                let arg = [item.clone()];
                keys.push(self.call_value_slice(&args[0], &arg, line)?);
            }
        }
        // Keys must be mutually comparable in our ordering (all numbers, all
        // strings, or all bytes); checking up front lets the sort comparator
        // stay infallible.
        if !keys.is_empty()
            && !keys.iter().all(|k| matches!(k, Value::Number(_)))
            && !keys.iter().all(|k| matches!(k, Value::Str(_)))
            && !keys.iter().all(|k| matches!(k, Value::Bytes(_)))
        {
            return Err(err_kind(line, "type", "sort() keys must be all numbers, all strings, or all bytes"));
        }
        if keys.iter().any(|k| matches!(k, Value::Number(n) if n.is_nan())) {
            return Err(err_kind(line, "value", "cannot compare NaN"));
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|a, b| {
            let ord = compare_values(&keys[*a], &keys[*b], 0).unwrap_or(Ordering::Equal);
            ord.then_with(|| a.cmp(b))
        });
        Ok(order.iter().map(|i| items[*i].clone()).collect())
    }

    fn freeze_exports(&mut self, module_id: usize) {
        let env = &mut self.modules[module_id];
        let mut exports: HashMap<String, Value> = HashMap::new();
        for (idx, name) in env.global_names.iter().enumerate() {
            if name.starts_with('_') {
                continue;
            }
            if let Some(Some(value)) = env.global_slots.get(idx) {
                exports.insert(name.clone(), value.clone());
            }
        }
        env.exports = exports;
        env.initialized = true;
    }

    fn bind_import_decl(&mut self, importer_id: usize, decl: &ImportDeclInfo) -> IResult<()> {
        let dep_id = decl.dep_id.ok_or_else(|| err_kind(0, "value", "internal error: unresolved import"))?;
        match &decl.kind {
            ImportKind::Import { binding } => {
                let value = self.namespace_value(dep_id);
                self.modules[importer_id].imports.insert(binding.clone(), value);
                self.modules[importer_id].import_sources.insert(binding.clone(), (dep_id, None));
                Ok(())
            }
            ImportKind::From { items } => {
                let dep_display = self.modules[dep_id].display.clone();
                for (export_name, binding) in items {
                    let value = match self.modules[dep_id].exports.get(export_name) {
                        Some(v) => v.clone(),
                        None => {
                            if export_name.starts_with('_') {
                                return Err(err_kind(0, "value", format!("name '{}' in module '{}' is private", export_name, dep_display)));
                            }
                            return Err(err_kind(0, "key", format!("module '{}' has no exported name '{}'", dep_display, export_name)));
                        }
                    };
                    self.modules[importer_id].imports.insert(binding.clone(), value);
                    self.modules[importer_id].import_sources.insert(binding.clone(), (dep_id, Some(export_name.clone())));
                }
                Ok(())
            }
        }
    }

    fn load_module_graph(&mut self, loaded: &mut Vec<LoadedModule>, stack: &mut LoadStack, dotted: &str, root: &Path) -> IResult<usize> {
        let segments: Vec<&str> = dotted.split('.').collect();
        let is_native_name = segments.first() == Some(&"std") || self.native_modules.contains_key(dotted);
        if is_native_name {
            let identity = format!("native:{}", dotted);
            if let Some(pos) = stack.position(&identity) {
                let mut names: Vec<String> = stack.frames[pos..].iter().map(|f| f.display.clone()).collect();
                names.push(stack.frames[pos].display.clone());
                return Err(err_kind(0, "value", format!("circular import: {}", names.join(" -> "))));
            }
            if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
            let mapped = mapped_module_path(root, &segments);
            let Some(module) = self.native_modules.get(dotted).cloned() else {
                return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
            };
            // Lazy materialization (SPEC 10.6): registration recorded
            // only the descriptor; the init hook (if any) runs now, once
            // per interpreter, and its failure aborts loading before the
            // importing module's body runs.
            let declared: Vec<NativeExport> = match module.init_hook() {
                Some(hook) => {
                    let mut ctx = self.host_context(0);
                    let produced = hook(&mut ctx).map_err(|e| host_err(0, &e))?;
                    validate_exports(dotted, &produced).map_err(|m| err_kind(0, "host", m))?;
                    produced
                }
                None => module.exports().to_vec(),
            };
            let mut exports: HashMap<String, Value> = HashMap::new();
            for export in declared {
                match export {
                    NativeExport::Function { name, arity, func } => {
                        let value = Value::NativeFunction(Rc::new(NativeFnVal::new_sync(
                            dotted.to_string(),
                            name.clone(),
                            arity,
                            func,
                            self.id,
                        )));
                        exports.insert(name, value);
                    }
                    // Async native values materialize as ordinary
                    // native function values (SPEC 10.6); calling them
                    // returns a lazy task via the executor bridge.
                    NativeExport::AsyncFunction { name, arity, func } => {
                        let value = Value::NativeFunction(Rc::new(NativeFnVal::new_async(
                            dotted.to_string(),
                            name.clone(),
                            arity,
                            func,
                            self.id,
                        )));
                        exports.insert(name, value);
                    }
                    NativeExport::Constant { name, value } => {
                        exports.insert(name, value);
                    }
                }
            }
            let export_values: Vec<Value> = exports.values().cloned().collect();
            for value in &export_values {
                self.register_cells_deep(value);
            }
            let id = self.modules.len();
            let mut env = ModuleEnv::new(dotted.to_string(), Rc::from(identity.as_str()), None);
            env.imports = HashMap::new();
            env.exports = exports.into_iter().filter(|(name, _)| !name.starts_with('_')).collect();
            env.initialized = true;
            self.modules.push(env);
            loaded.push(LoadedModule { id, stmts: Vec::new(), decls: Vec::new() });
            self.module_cache.insert(identity, id);
            return Ok(id);
        }
        let mapped = mapped_module_path(root, &segments);
        let canonical = match std::fs::canonicalize(&mapped) {
            Ok(p) => p,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound || !mapped.exists() {
                    return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err_kind(0, "io", format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let identity = canonical_identity(&canonical);
        if let Some(pos) = stack.position(&identity) {
            let mut names: Vec<String> = stack.frames[pos..].iter().map(|f| f.display.clone()).collect();
            names.push(stack.frames[pos].display.clone());
            return Err(err_kind(0, "value", format!("circular import: {}", names.join(" -> "))));
        }
        if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
        let source = match std::fs::read_to_string(&mapped) {
            Ok(s) => s,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err_kind(0, "io", format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let stmts = levitas_syntax::parse_source(&source)
            .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", mapped.display(), e.line, e.col, e.message)))?;
        let id = self.modules.len();
        self.modules.push(ModuleEnv::new(dotted.to_string(), Rc::from(identity.as_str()), Some(canonical.clone())));
        let pos = loaded.len();
        loaded.push(LoadedModule { id, stmts, decls: Vec::new() });
        let decls = extract_import_decls(&loaded[pos].stmts);
        loaded[pos].decls = decls;
        stack.push(LoadFrame { id, identity: identity.clone(), display: dotted.to_string() });
        for i in 0..loaded[pos].decls.len() {
            let dep_dotted = loaded[pos].decls[i].dotted.clone();
            let dep_id = self.load_module_graph(loaded, stack, &dep_dotted, root)?;
            loaded[pos].decls[i].dep_id = Some(dep_id);
        }
        stack.pop();
        self.module_cache.insert(identity, id);
        Ok(id)
    }

    /// Drop cache entries for modules among `candidate_ids` that never
    /// finished initializing, in one pass over the cache: build the
    /// failed-id set once instead of scanning the whole cache per
    /// failed module. Root module 0 is never evicted (the VM REPL
    /// guards already skip it; load-path callers never pass it).
    /// Final cache contents are identical to the per-id scans.
    fn evict_uninitialized_from_module_cache(&mut self, candidate_ids: &[usize]) {
        let targets: HashSet<usize> = candidate_ids
            .iter()
            .copied()
            .filter(|id| *id != 0 && !self.modules[*id].initialized)
            .collect();
        if targets.is_empty() {
            return;
        }
        let stale: Vec<String> = self.module_cache.iter()
            .filter(|(_, v)| targets.contains(v))
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            self.module_cache.remove(&key);
        }
    }

    fn prepare_repl_imports(&mut self, stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<(Vec<LoadedModule>, Vec<ImportDeclInfo>)> {
        validate_import_decls(stmts, decls)?;
        let mut loaded: Vec<LoadedModule> = Vec::new();
        let mut resolved: Vec<ImportDeclInfo> = decls.to_vec();
        let result = self.prepare_repl_imports_inner(decls, &mut loaded, &mut resolved);
        if result.is_err() {
            // Do not leave failed (never-initialized) modules in the session
            // cache: their statements live only in this call's `loaded` vec,
            // so a retry must reload them rather than find a cached id with
            // no program to initialize. Modules that did finish initializing
            // stay cached (initialized at most once, \u00a79.7).
            let candidate_ids: Vec<usize> = loaded.iter().map(|m| m.id).collect();
            self.evict_uninitialized_from_module_cache(&candidate_ids);
        }
        result.map(|()| (loaded, resolved))
    }

    fn prepare_repl_imports_inner(&mut self, decls: &[ImportDeclInfo], loaded: &mut Vec<LoadedModule>, resolved: &mut Vec<ImportDeclInfo>) -> IResult<()> {
        let root = self.project_root.clone();
        let mut stack = LoadStack::with_root(LoadFrame { id: 0, identity: "repl:root".to_string(), display: "main".to_string() });
        for decl in resolved.iter_mut() {
            let dep_id = self.load_module_graph(loaded, &mut stack, &decl.dotted.clone(), &root)?;
            decl.dep_id = Some(dep_id);
        }
        for lm in loaded.iter() {
            validate_import_decls(&lm.stmts, &lm.decls)?;
        }
        // The REPL root is one persistent module: an import binding that
        // already exists there (from an earlier input) cannot be rebound,
        // whether by the same or a different module (\u00a79.7).
        for binding in decls.iter().flat_map(|d| d.bindings()) {
            if self.modules[0].imports.contains_key(&binding) {
                return Err(err_kind(0, "value", format!("duplicate import binding '{}'", binding)));
            }
            if self.modules[0].global_contains(&binding) {
                return Err(err_kind(0, "value", format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
        // Initialization itself runs as root-task steps in vm_run_repl,
        // so a dependency top-level await suspends the root task
        // instead of recursing through Rust module loading (SPEC 6.7).
        Ok(())
    }

    pub fn run_entry_file(&mut self, path: &Path) -> IResult<()> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| err_kind(0, "io", format!("cannot read '{}': {}", path.display(), e)))?;
        let stmts = levitas_syntax::parse_source(&source)
            .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", path.display(), e.line, e.col, e.message)))?;
        self.run_parsed_entry(path, &stmts)
    }

    pub fn run_parsed_entry(&mut self, entry_path: &Path, stmts: &[Stmt]) -> IResult<()> {
        let entry_abs = absolutize_path(entry_path);
        let canonical = std::fs::canonicalize(&entry_abs).unwrap_or_else(|_| entry_abs.clone());
        let entry_dir = canonical.parent().map(|p| strip_verbatim_prefix(p)).unwrap_or_else(|| PathBuf::from("."));
        let stem = canonical.file_stem().and_then(|s| s.to_str()).unwrap_or("main").to_string();
        let decls = extract_import_decls(stmts);
        let root = if let Some(ov) = self.project_root_override.clone() {
            ov
        } else if decls.is_empty() {
            // Lazy (§9.2): no levitas.toml probes for single-file programs.
            entry_dir.clone()
        } else {
            find_project_root_from(&entry_dir)
        };
        let identity = canonical_identity(&canonical);
        self.run_entry_inner(stmts, stem, identity, Some(canonical), root)
    }

    /// Run already-parsed source text as the entry module in the current
    /// project-root environment (SPEC 10.6 embedding entry point). The
    /// project root is the override set on this interpreter, or the
    /// interpreter's current project root; 'display_name' names the
    /// source in diagnostics and module identity.
    pub fn run_parsed_source(&mut self, stmts: &[Stmt], display_name: &str) -> IResult<()> {
        let root = self.project_root_override.clone().unwrap_or_else(|| self.project_root.clone());
        let identity = format!("source:{}", display_name);
        self.run_entry_inner(stmts, display_name.to_string(), identity, None, root)
    }

    fn run_entry_inner(&mut self, stmts: &[Stmt], stem: String, identity: String, canonical: Option<PathBuf>, root: PathBuf) -> IResult<()> {
        let decls = extract_import_decls(stmts);
        self.project_root = root.clone();
        {
            let env = &mut self.modules[0];
            env.display = stem.clone();
            env.identity = Rc::from(identity.as_str());
            env.canonical = canonical;
            env.globals_clear();
            env.imports.clear();
            env.import_sources.clear();
            env.exports.clear();
            env.initialized = false;
        }
        self.module_cache.insert(identity.clone(), 0);
        let mut loaded: Vec<LoadedModule> = vec![LoadedModule { id: 0, stmts: stmts.to_vec(), decls }];
        let mut stack = LoadStack::with_root(LoadFrame { id: 0, identity: identity.clone(), display: stem.clone() });
        for i in 0..loaded[0].decls.len() {
            let dotted = loaded[0].decls[i].dotted.clone();
            let dep_id = self.load_module_graph(&mut loaded, &mut stack, &dotted, &root)?;
            loaded[0].decls[i].dep_id = Some(dep_id);
        }
        for lm in loaded.iter() {
            validate_import_decls(&lm.stmts, &lm.decls)?;
        }
        let steps = self.module_init_steps(&mut loaded, 0);
        let result = self.vm_drive_module_init(loaded, steps).map(|_| ());
        self.collect_cell_cycles();
        result
    }

    /// Load a module by dotted name in this interpreter's project-root
    /// environment (SPEC 10.6/9.2): resolve through the native registry
    /// first, then the project-root file mapping, initialize it (and its
    /// dependencies) once, and return its namespace value.
    pub fn load_module_by_name(&mut self, dotted: &str) -> IResult<Value> {
        if dotted.is_empty() || dotted.split('.').any(|seg| seg.is_empty() || !seg.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            return Err(err_kind(0, "value", format!("invalid module name '{}'", dotted)));
        }
        let root = self.project_root.clone();
        let mut loaded: Vec<LoadedModule> = Vec::new();
        let mut stack = LoadStack::new();
        // Snapshot ids right after loading, before `loaded` moves
        // into the init drive: a drive failure evicts by snapshot,
        // an earlier load/validate failure by the still-owned table.
        let mut loaded_ids: Vec<usize> = Vec::new();
        let result = (|| -> IResult<usize> {
            let id = self.load_module_graph(&mut loaded, &mut stack, dotted, &root)?;
            loaded_ids = loaded.iter().map(|m| m.id).collect();
            if self.modules[id].initialized {
                return Ok(id);
            }
            for lm in loaded.iter() {
                validate_import_decls(&lm.stmts, &lm.decls)?;
            }
            let steps = self.module_init_steps(&mut loaded, id);
            let to_drive = std::mem::take(&mut loaded);
            self.vm_drive_module_init(to_drive, steps)?;
            Ok(id)
        })();
        // Forced full sweep on both arms (#51 F2), mirroring
        // run_entry_inner: module initialization may have created
        // and abandoned cycles whether it succeeded or failed.
        self.collect_cell_cycles();
        match result {
            Ok(id) => Ok(self.namespace_value(id)),
            Err(e) => {
                if loaded_ids.is_empty() {
                    loaded_ids = loaded.iter().map(|m| m.id).collect();
                }
                self.evict_uninitialized_from_module_cache(&loaded_ids);
                Err(e)
            }
        }
    }

    /// The entry/root module's binding for 'name' (its own globals first,
    /// then its imported bindings), if any. Used by embedders to retrieve
    /// function values defined by a run entry point.
    pub fn get_global(&self, name: &str) -> Option<Value> {
        let env = self.modules.get(0)?;
        env.global_get(name).or_else(|| env.imports.get(name)).cloned()
    }

    /// Read exported binding 'name' from a module namespace value owned
    /// by this interpreter. A namespace belonging to another interpreter
    /// is a catchable 'host' error (SPEC 10.6 identity rule).
    pub fn module_export(&self, module: &Value, name: &str) -> IResult<Value> {
        match module {
            Value::Module(mv) => self.module_export_value(mv, name, 0),
            other => Err(err_kind(0, "type", format!("{} is not a module", other.repr()))),
        }
    }

    /// Call a function value from Rust with positional arguments only
    /// (SPEC 10.6 'call_function'): omitted optional user-function
    /// parameters take their defaults, and script errors cross the
    /// boundary as 'HostError' with their original kind and message.
    /// A function defined by a different interpreter (including one that
    /// has been dropped) is a catchable 'host' error.
    pub fn call_function(&mut self, func: &Value, args: &[Value]) -> NativeResult {
        // Values handed in from Rust are a native boundary too: register any
        // nested cells so Cell-rooted cycles they participate in are tracked
        // (SPEC 10.5/10.6).
        self.register_cells_deep(func);
        for arg in args {
            self.register_cells_deep(arg);
        }
        let result = self.call_value_slice(func, args, 0).map_err(HostError::from);
        if let Ok(value) = &result {
            self.register_cells_deep(value);
        }
        result
    }

    /// Await and drive a task value from Rust (SPEC 10.6 embedding API):
    /// starts an unstarted task, drives the isolate's cooperative
    /// scheduler until the task and its owned scope complete, and
    /// returns its result or error crossed as a catchable HostError.
    /// Awaiting an already-completed task returns its cached outcome
    /// without re-running it. The target task is adopted by an internal
    /// root scope so any children it owns drain before completion.
    pub fn await_task(&mut self, task: &Value) -> NativeResult {
        let Value::Task(_) = task else {
            return Err(HostError::type_error(format!(
                "await expects a task, got {}",
                task.type_name()
            )));
        };
        if self.driving {
            return Err(HostError::host("cannot await a task while the scheduler is already driving"));
        }
        self.register_cells_deep(task);
        let handle = self.vm_make_task(vm::TaskKind::AwaitTask(task.clone()), true);
        let key = Self::vm_task_key_of(&handle);
        self.vm_enqueue_task(key);
        let result = self.vm_drive_scheduler(key).map_err(HostError::from);
        if let Ok(value) = &result {
            self.register_cells_deep(value);
        }
        result
    }

    /// Positional-only internal call on a borrowed argument slice
    /// (host callbacks, `call_function`, `sort` keys; #98): omitted
    /// optional parameters take their call-time defaults normally (§6.3).
    ///
    /// Borrow safety: `args` is caller-owned storage external to this
    /// interpreter (a frame-local stack array or Vec, a host-owned slice
    /// passed to `HostContext::call`/`invoke`, or a Rust caller's slice),
    /// so executing the callee with `&mut self` cannot mutate or
    /// reallocate it — no reference to that storage escapes into
    /// interpreter state. VM callees clone each header into frame
    /// registers (async VM callees build their task frame eagerly, so
    /// the task never borrows the slice); native callees consume the
    /// slice synchronously, except lazy async natives, which copy into
    /// owned task args inside `call_native_function_slice` (required,
    /// since that task outlives this call).
    fn call_value_slice(&mut self, func: &Value, args: &[Value], line: usize) -> IResult<Value> {
        match func {
            Value::VmFunction(f) => {
                let f = f.clone();
                self.call_vm_function_with_args(f, args, &[], line)
            }
            Value::NativeFunction(nf) => self.call_native_function_slice(nf, args, line),
            Value::Builtin(name) => {
                call_builtin_on_stdio(&mut self.stdio, name.as_str(), args, line, &self.script_args)
            }
            Value::BuiltinRef(name) => {
                call_builtin_on_stdio(&mut self.stdio, name, args, line, &self.script_args)
            }
            other => Err(err_kind(line, "type", format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }

    fn call_builtin_value(&mut self, name: &str, positional: &[Value], keywords: &[(String, Value)], line: usize) -> IResult<Value> {
        // Builtins are positional-only; keywords are rejected before the
        // arity check (SPEC §6.3, §8; kind "arity", §11.4).
        if !keywords.is_empty() {
            return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", name)));
        }
        call_builtin_on_stdio(&mut self.stdio, name, positional, line, &self.script_args)
    }

    fn call_value_with_args(&mut self, func: &Value, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        match func {
            Value::VmFunction(f) => {
                let f = f.clone();
                self.call_vm_function_with_args(f, &args.positional, &args.keywords, line)
            }
            Value::NativeFunction(nf) => {
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("native function {}() does not accept keyword arguments", nf.qualified_name())));
                }
                self.call_native_function_slice(nf, &args.positional, line)
            }
            Value::Builtin(name) => self.call_builtin_value(name.as_str(), &args.positional, &args.keywords, line),
            Value::BuiltinRef(name) => self.call_builtin_value(name, &args.positional, &args.keywords, line),
            other => Err(err_kind(line, "type", format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }

    /// Positional-only native call path used by OP_CALL's small-argument
    /// fast path so ordinary native calls do not materialize a Vec first.
    fn call_native_function_slice(
        &mut self,
        nf: &Rc<levitas_core::host::NativeFnVal>,
        args: &[Value],
        line: usize,
    ) -> IResult<Value> {
        let nf = nf.clone();
        if nf.interpreter_id != 0 && nf.interpreter_id != self.id {
            return Err(err_kind(line, "host", format!("cannot call native function {} from a different interpreter", nf.qualified_name())));
        }
        nf.arity.check(&nf.name, args.len()).map_err(|e| host_err(line, &e))?;
        if nf.is_async() {
            // Lazy async native call (SPEC 10.6): callee/args were
            // already evaluated in ordinary order and arity/keyword
            // checks ran above at the call site; the producer runs
            // only when the returned task starts.
            return Ok(self.engine_make_async_native_task(nf.clone(), args.to_vec(), line));
        }
        let mut ctx = self.host_context(line);
        let result = (nf.func)(&mut ctx, args).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            self.host_return_safepoint();
        }
        result
    }
}

struct EngineHostContext<'a> {
    interp: &'a mut Interpreter,
    line: usize,
}

impl HostContext for EngineHostContext<'_> {
    fn call(&mut self, callee: &Value, args: &[Value]) -> NativeResult {
        self.interp.register_cells_deep(callee);
        for arg in args {
            self.interp.register_cells_deep(arg);
        }
        let result = self.interp.call_value_slice(callee, args, self.line).map_err(|e| HostError::from(e));
        if let Ok(value) = &result {
            self.interp.register_cells_deep(value);
            self.interp.host_return_safepoint();
        }
        result
    }
    fn callback(&mut self, callee: &Value) -> Callback {
        self.interp.make_callback(callee)
    }
    fn invoke(&mut self, callback: &Callback, args: &[Value]) -> NativeResult {
        let result = self.interp.invoke_callback(callback, args, self.line).map_err(|e| HostError::from(e));
        if let Ok(value) = &result {
            self.interp.register_cells_deep(value);
            self.interp.host_return_safepoint();
        }
        result
    }
    fn register_cell(&mut self, cell: &Value) {
        self.interp.register_cell_value(cell);
    }
    fn task_spawn(&mut self, task: &Value) -> NativeResult {
        self.interp.engine_task_spawn(task)
    }
    fn task_yield_now(&mut self) -> NativeResult {
        Ok(self.interp.engine_task_yield_now())
    }
    fn check_cancelled(&mut self) -> Result<(), HostError> {
        self.interp.engine_check_cancelled()
    }
    fn task_cancel(&mut self, task: &Value) -> NativeResult {
        self.interp.engine_task_cancel(task)
    }
    fn task_scope(&mut self, callable: &Value, args: &[Value], shielded: bool) -> NativeResult {
        self.interp.engine_task_scope(callable, args, shielded)
    }
    fn isolate_spawn(&mut self, callable: &Value, args: &[Value]) -> NativeResult {
        self.interp.engine_isolate_spawn(callable, args)
    }
    fn channel_new(&mut self, capacity: usize) -> NativeResult {
        Ok(self.interp.engine_channel_new(capacity))
    }
    fn interpreter_id(&self) -> u64 {
        self.interp.id
    }
    fn write_stdout(&mut self, text: &str) -> Result<(), HostError> {
        self.interp.stdio.write(text).map_err(|e| HostError::io(e.to_string()))
    }
    fn flush_stdout(&mut self) -> Result<(), HostError> {
        self.interp.stdio.flush().map_err(|e| HostError::io(e.to_string()))
    }
    fn write_stderr(&mut self, text: &str) -> Result<(), HostError> {
        self.interp.stdio.write_stderr(text).map_err(|e| HostError::io(e.to_string()))
    }
    fn flush_stderr(&mut self) -> Result<(), HostError> {
        self.interp.stdio.flush_stderr().map_err(|e| HostError::io(e.to_string()))
    }
    fn read_line(&mut self, buf: &mut String) -> Result<usize, HostError> {
        self.interp.stdio.read_line(buf).map_err(|e| HostError::io(e.to_string()))
    }
}

/// One node of the Cell-reachable candidate graph traversed by the
/// scoped collector (SPEC 10.5). Host values are deliberately absent:
/// they are opaque leaves the collector never traces through.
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

/// Executor transfer resolver for channel messages (SPEC 10.7):
/// every send -- even within one isolate -- builds a core
/// TransferSnapshot through the build-side hooks and the receiver
/// materializes through this resolver, so cells copy independently
/// and cycles/aliasing are preserved by snapshot node identity.
/// Build-side identity is the core default (function code identity,
/// native module/export, record/enum descriptors, host policies:
/// Local rejected, Shared/Transfer via descriptor); each user
/// function also carries its defining module's stable identity
/// string (VmFunctionVal::module_identity). Materialize rebinds
/// through THIS isolate's environments: user functions resolve
/// their defining module identity to this isolate's copied module
/// environment, native functions to this isolate's freshly
/// initialized exports by module/export identity, and record/enum
/// types to this isolate's existing declarations where they match
/// nominally.
pub(crate) struct ChannelTransferResolver {
    dest_interpreter_id: u64,
    /// Defining-module identity string -> this isolate's module id,
    /// resolved for snapshot functions sent by another isolate.
    identity_modules: HashMap<String, usize>,
    /// Destination module-environment bindings for capture-free named
    /// functions, keyed by (destination module id, name, proto id):
    /// materializing such a function returns this very value, so the
    /// received handle is identical to the destination's own binding.
    env_bound: HashMap<(usize, String, usize), Value>,
    native_exports: HashMap<String, HashMap<String, Value>>,
    record_types: HashMap<RecordTypeKey, Rc<RecordTypeVal>>,
    enum_types: HashMap<EnumTypeKey, Rc<EnumTypeVal>>,
}

impl ChannelTransferResolver {
    fn for_build(interpreter_id: u64) -> Self {
        ChannelTransferResolver {
            dest_interpreter_id: interpreter_id,
            identity_modules: HashMap::new(),
            env_bound: HashMap::new(),
            native_exports: HashMap::new(),
            record_types: HashMap::new(),
            enum_types: HashMap::new(),
        }
    }
}

impl TransferResolver for ChannelTransferResolver {
    fn resolve_record_type(&self, key: &RecordTypeKey) -> Result<Rc<RecordTypeVal>, HostError> {
        Ok(self
            .record_types
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_type()))
    }

    fn resolve_enum_type(&self, key: &EnumTypeKey) -> Result<Rc<EnumTypeVal>, HostError> {
        // EnumTypeKey equality is the canonical nominal match
        // (name + variant names and field-name lists, in order).
        Ok(self
            .enum_types
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_type()))
    }

    fn resolve_named_module_function(
        &self,
        identity: &VmFunctionIdentity,
        captures: &[Option<Value>],
    ) -> Result<Option<Value>, HostError> {
        if !captures.is_empty() {
            return Ok(None);
        }
        let Some(name) = &identity.name else {
            return Ok(None);
        };
        let dest_module = if identity.source_interpreter_id == self.dest_interpreter_id {
            identity.module_id
        } else if let Some(module_identity) = &identity.module_identity {
            match self.identity_modules.get(module_identity) {
                Some(dest) => *dest,
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        Ok(self
            .env_bound
            .get(&(dest_module, name.clone(), identity.proto_id))
            .cloned())
    }

    fn resolve_vm_function(
        &self,
        identity: &VmFunctionIdentity,
        captures: Vec<Option<Value>>,
    ) -> Result<Value, HostError> {
        let module_id = if identity.source_interpreter_id == self.dest_interpreter_id {
            identity.module_id
        } else if let Some(module_identity) = &identity.module_identity {
            *self.identity_modules.get(module_identity).ok_or_else(|| {
                HostError::host("channel message function refers to a module outside the transfer graph")
            })?
        } else {
            return Err(HostError::host("channel message function refers to a module outside the transfer graph"));
        };
        Ok(Value::VmFunction(Rc::new(VmFunctionVal {
            name: identity.name.as_ref().map(|name| Rc::from(name.as_str())),
            proto_id: identity.proto_id,
            captures: Captures::from(captures),
            module_id,
            module_identity: identity.module_identity.as_ref().map(|identity| Rc::from(identity.as_str())),
            interpreter_id: self.dest_interpreter_id,
        })))
    }

    fn resolve_native_function(&self, identity: &NativeFunctionIdentity) -> Result<Value, HostError> {
        // Destination-fresh rebinding when this resolver was built
        // with this isolate's native exports (materialize path);
        // otherwise fall back to the stored producer pointer bound
        // to this isolate (same-process native functions).
        if let Some(value) = self
            .native_exports
            .get(&identity.module)
            .and_then(|exports| exports.get(&identity.name))
        {
            return Ok(value.clone());
        }
        let val = match identity.async_func {
            Some(f) => NativeFnVal::new_async(
                identity.module.clone(),
                identity.name.clone(),
                identity.arity,
                f,
                self.dest_interpreter_id,
            ),
            None => NativeFnVal::new_sync(
                identity.module.clone(),
                identity.name.clone(),
                identity.arity,
                identity.func,
                self.dest_interpreter_id,
            ),
        };
        Ok(Value::NativeFunction(Rc::new(val)))
    }
    // Builtins rebound by name, host values per descriptor policy
    // (core defaults).
}

/// Empty a garbage task runtime: drop suspended/unstarted frames, the
/// unstarted frame in `kind`, cached outcomes and module-init state,
/// and waiter/child bookkeeping. The registry entry is removed by the
/// caller, releasing the runtime (and its handle reference) entirely.
/// A runtime borrowed elsewhere (a running slice) is left alone; such
/// a task is a forced root and never reaches this path in practice.
fn clear_task_runtime(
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

/// Values held by one VM frame: registers (locals + temporaries), the
/// bound capture snapshot, pending try values, and the caught error.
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

fn canonical_identity(p: &Path) -> String {
    let text = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let text = p.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p.to_path_buf(),
    }
}

fn absolutize_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(p)
    }
}

fn find_project_root_from(start_dir: &Path) -> PathBuf {
    let mut dir = Some(start_dir);
    while let Some(d) = dir {
        if d.join("levitas.toml").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    start_dir.to_path_buf()
}

fn mapped_module_path(root: &Path, segments: &[&str]) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in &segments[..segments.len().saturating_sub(1)] {
        out.push(seg);
    }
    if let Some(last) = segments.last() {
        out.push(format!("{}.lv", last));
    }
    out
}

fn extract_import_decls(stmts: &[Stmt]) -> Vec<ImportDeclInfo> {
    let mut out = Vec::new();
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Import { module, alias } => {
                let dotted = module.join(".");
                let binding = alias.clone().unwrap_or_else(|| module.last().cloned().unwrap_or_default());
                out.push(ImportDeclInfo { dotted, kind: ImportKind::Import { binding }, dep_id: None });
            }
            StmtKind::FromImport { module, items } => {
                let dotted = module.join(".");
                let items = items.iter().map(|(name, alias)| (name.clone(), alias.clone().unwrap_or_else(|| name.clone()))).collect();
                out.push(ImportDeclInfo { dotted, kind: ImportKind::From { items }, dep_id: None });
            }
            _ => {}
        }
    }
    out
}

fn validate_import_decls(stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<()> {
    let mut seen: HashSet<String> = HashSet::new();
    for decl in decls {
        for binding in decl.bindings() {
            if !seen.insert(binding.clone()) {
                return Err(err_kind(0, "value", format!("duplicate import binding '{}'", binding)));
            }
        }
    }
    let mut own: HashSet<String> = HashSet::new();
    collect_block_bindings(stmts, &mut own);
    for decl in decls {
        for binding in decl.bindings() {
            if own.contains(&binding) {
                return Err(err_kind(0, "value", format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
    }
    Ok(())
}

fn enum_cannot_access(field: &str, enum_name: &str, line: usize) -> levitas_core::RuntimeError {
    err_kind(line, "immutable", format!("cannot access '.{}' on enum {} (match the value to extract its fields)", field, enum_name))
}

/// Attribute read (`obj.name`, spec 5.5): map key, error `.message`/`.kind`,
/// a nullary variant on an enum type value, or an error.
fn get_attribute(base: &Value, name: &str, line: usize) -> IResult<Value> {
    match base {
        Value::Map(_) => match base.map_get_str(name) {
            Some(v) => Ok(v.clone()),
            None => Err(err_kind(line, "key", format!("key not found: {:?}", name))),
        },
        Value::Record(rec) => match rec.typ.field_position(name) {
            Some(pos) => Ok(rec.fields[pos].clone()),
            None => Err(err_kind(line, "key", format!("record {} has no field '{}'", rec.typ.name(), name))),
        },
        Value::Error(payload) if name == "message" => Ok(Value::str(&payload.message)),
        Value::Error(payload) if name == "kind" => Ok(Value::str(&payload.kind)),
        Value::EnumType(decl) => match decl.variant_position(name) {
            // #100: index-based storage — no variant name String is
            // allocated for a nullary variant evaluation.
            Some(variant_index) if decl.variants()[variant_index].fields().is_empty() => {
                Ok(Value::EnumValue(Rc::new(EnumVal::new_declared(decl.clone(), variant_index, Vec::new()))))
            }
            Some(_) => Err(err_kind(line, "type", format!("variant {}.{} has fields; construct it with {}.{} {{ ... }}", decl.name(), name, decl.name(), name))),
            None => Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), name))),
        },
        Value::EnumValue(ev) => Err(enum_cannot_access(name, ev.enum_type().name(), line)),
        other => Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
    }
}

/// A sink retaining at most `limit` chars: once the limit is reached
/// the next char fails the write, so a `write_repr` walk aborts
/// instead of streaming a whole (possibly huge or deeply nested)
/// repr just to keep a bounded prefix.
struct CappedReprSink<'a> {
    out: &'a mut String,
    chars: usize,
    limit: usize,
}

impl fmt::Write for CappedReprSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for ch in s.chars() {
            if self.chars >= self.limit {
                return Err(fmt::Error);
            }
            self.out.push(ch);
            self.chars += 1;
        }
        Ok(())
    }
}

/// If `expr` is a pure dotted name path (`a.b.c`, parens transparent),
/// return its segments in order; otherwise None.
fn short(v: &Value) -> String {
    // Identical truncation semantics to building the full repr and
    // cutting it: if the repr has more than 40 chars, keep the first
    // 40 chars (Unicode scalars, never splitting one) plus "...";
    // otherwise keep it whole. The capped sink retains the first 41
    // chars -- enough to decide -- and aborts the walk beyond them,
    // so the cost is bounded by the prefix, not the full repr (#64).
    let mut out = String::new();
    let truncated = {
        let mut sink = CappedReprSink { out: &mut out, chars: 0, limit: 41 };
        let _ = write_repr(v, &mut sink);
        sink.chars > 40
    };
    if truncated {
        // Exactly 41 chars were retained; dropping the last char
        // (String::pop removes one Unicode scalar) leaves the first 40.
        out.pop();
        out.push_str("...");
    }
    out
}


/// Descend one segment into a uniquely-owned container, path-copying
/// through the COW `make_*_mut` helpers (#96).
fn descend_mut<'a>(cur: &'a mut Value, seg: SegRef<'_>, line: usize) -> IResult<&'a mut Value> {
    match seg {
        SegRef::Index(key) => match cur {
            Value::List(_) => {
                let items = cur.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items.get_mut(pos).ok_or_else(|| err_kind(line, "index", "index out of bounds"))
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                // Resolve the position through the side-index before
                // COW (#148); the clone preserves pair order, so the
                // position is valid in the uniquely-owned copy.
                let pos = cur.map_position_for_mutation(key).ok_or_else(|| err_kind(line, "key", format!("key not found: {}", key.repr())))?;
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut pairs[pos].1)
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "cannot mutate through a string index (strings are immutable)")),
            Value::Bytes(_) => Err(err_kind(line, "immutable", "cannot mutate through a bytes index (bytes elements are numbers)")),
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot index {} (type {})", cur.repr(), cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot index {} (type {})", other.repr(), other.type_name()))),
        },
        SegRef::Key(name) => match cur {
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, name))),
            Value::Map(_) => {
                let pos = cur.map_position_str_for_mutation(name).ok_or_else(|| err_kind(line, "key", format!("key not found: {:?}", name)))?;
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut pairs[pos].1)
            }
            Value::EnumValue(ev) => Err(enum_cannot_access(name, ev.enum_type().name(), line)),
            Value::Record(_) => {
                let pos = match cur.record_field_position(name) {
                    Some(pos) => pos,
                    None => {
                        let typ_name = match &*cur { Value::Record(rec) => rec.typ.name(), _ => unreachable!() };
                        return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name)));
                    }
                };
                let rec = cur.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut rec.fields[pos])
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot access '.{}' on {}", name, cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot access '.{}' on {}", name, other.type_name()))),
        },
    }
}

fn set_final(parent: &mut Value, seg: SegRef<'_>, value: Value, line: usize) -> IResult<()> {
    match seg {
        SegRef::Index(key) => match parent {
            Value::List(_) => {
                let items = parent.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items[pos] = value;
                Ok(())
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                parent.map_insert(key.clone(), value).map_err(|e| err_kind(line, "type", e))?;
                Ok(())
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "strings are immutable: cannot assign to a string index")),
            Value::Bytes(data) => {
                let len = data.len();
                let pos = resolve_index(key, len, line)?;
                let byte = to_byte(&value, line)?;
                let data = parent.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?;
                data[pos] = byte;
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign index on {} (type {})", parent.repr(), parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign index on {} (type {})", other.repr(), other.type_name()))),
        },
        SegRef::Key(name) => match parent {
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot assign '.{}'", mv.display, name))),
            Value::Map(_) => {
                parent.map_insert_str(name, value).map_err(|e| err_kind(line, "type", e))?;
                Ok(())
            }
            Value::EnumValue(ev) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {} (enum values are immutable; construct a new value)", name, ev.enum_type().name()))),
            Value::Record(_) => {
                let pos = match parent.record_field_position(name) {
                    Some(pos) => pos,
                    None => {
                        let typ_name = match &*parent { Value::Record(rec) => rec.typ.name(), _ => unreachable!() };
                        return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name)));
                    }
                };
                let rec = parent.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                rec.fields[pos] = value;
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {}", name, parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign '.{}' on {}", name, other.type_name()))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(interp.nursery_sweep_count() > 0, "nursery sweeps must engage for large heaps");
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
            interp.modules.push(ModuleEnv::new(format!("m{i}"), Rc::from(format!("test:{i}").as_str()), None));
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
            interp.modules.push(ModuleEnv::new(format!("m{i}"), Rc::from(format!("test:{i}").as_str()), None));
        }
        interp.modules[2].initialized = true;
        interp.module_cache.insert("repl:root".to_string(), 0);
        interp.module_cache.insert("test:1".to_string(), 1);
        interp.module_cache.insert("test:1-alias".to_string(), 1);
        interp.module_cache.insert("test:2".to_string(), 2);
        interp.module_cache.insert("test:3".to_string(), 3);
        interp.evict_uninitialized_from_module_cache(&[0, 1, 2, 3]);
        assert_eq!(interp.module_cache.len(), 2, "only root and the initialized module stay cached");
        assert_eq!(interp.module_cache.get("repl:root"), Some(&0));
        assert_eq!(interp.module_cache.get("test:2"), Some(&2));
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
        assert_eq!(interp.cell_sweep_count(), 0);
        assert_eq!(interp.nursery_sweep_count(), 0);
        assert_eq!(interp.scoped_collector_nodes_visited(), 0);
        assert!(interp.nursery_cells.is_empty() && interp.nursery_tasks.is_empty() && interp.nursery_channels.is_empty());
    }

    #[test]
    fn cell_free_deep_registration_is_gated_and_free() {
        let mut interp = Interpreter::new();
        // No cell has ever existed: container results (native/host
        // boundaries) must not be scanned, allocated for, or registered.
        interp.register_cells_deep(&Value::int(1));
        interp.register_cells_deep(&Value::list(vec![Value::int(1), Value::list(vec![Value::int(2)])]));
        interp.register_cells_deep(&Value::str("x"));
        assert!(interp.live_cells.is_empty());
        assert_eq!(interp.cell_creations_since_sweep, 0);
        assert!(!interp.cells_ever_existed);
        // A top-level cell still registers O(1) and flips the gate.
        let top = Value::cell(Value::int(1));
        interp.register_cells_deep(&top);
        assert!(interp.cells_ever_existed);
        assert_eq!(interp.live_cell_count(), 1);
        // Re-registering a known handle is a no-op for the trigger.
        let known = Value::cell(Value::int(2));
        interp.register_cell_value(&known);
        let creations = interp.cell_creations_since_sweep;
        interp.register_cell_value(&known);
        interp.register_cell_value(&known);
        assert_eq!(interp.cell_creations_since_sweep, creations);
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
        assert_eq!(interp.cell_creations_since_sweep, 15);
        assert_eq!(interp.task_creations_since_sweep, 15);
        assert!(!interp.scoped_sweep_armed, "15 cells + 15 tasks must not arm");
        interp.maybe_collect_scoped_cycles();
        assert_eq!(interp.cell_sweep_count(), 0);
        assert_eq!(interp.nursery_sweep_count(), 0);
        assert!(!interp.scoped_sweep_armed);
        // The 16th cell arms; the safepoint sweep disarms and resets
        // every per-kind counter together.
        let c = Value::cell(Value::None);
        interp.register_cell_value(&c);
        cells.push(c);
        assert!(interp.scoped_sweep_armed);
        interp.scoped_cycle_safepoint();
        assert!(!interp.scoped_sweep_armed);
        assert_eq!(interp.cell_creations_since_sweep, 0);
        assert_eq!(interp.task_creations_since_sweep, 0);
        assert_eq!(interp.channel_creations_since_sweep, 0);
        // Tasks arm independently on their own 16th registration
        // (already-registered handles from before the reset do not
        // recount).
        for n in 1..=16 {
            tasks.push(interp.vm_make_task(vm::TaskKind::ModuleInit, false));
            assert_eq!(interp.scoped_sweep_armed, n == 16, "after {n} new tasks");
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
            assert_eq!(interp2.scoped_sweep_armed, id == 15, "after {} channels", id + 1);
        }
        assert_eq!(interp2.channel_creations_since_sweep, 16);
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
        assert_eq!(interp.user_task_registrations, 0);
        interp.register_cells_deep(&Value::list(vec![Value::int(1), Value::list(vec![Value::int(2)])]));
        interp.register_cells_deep(&Value::str("x"));
        assert_eq!(interp.deep_registration_nodes_visited(), 0, "no scan ran for a handle-free container");
        assert!(interp.live_cells.is_empty());
    }

    #[test]
    fn user_task_registration_opens_deep_scan_and_registers_nested_handles() {
        // #85 correctness: once a user task exists, compound results
        // are scanned again and nested bare tasks are registered at
        // the boundary exactly as before the gate fix.
        let mut interp = Interpreter::new();
        let _user = interp.vm_make_task(vm::TaskKind::YieldNow, false);
        assert_eq!(interp.user_task_registrations, 1);
        assert!(interp.has_user_tasks());
        assert_eq!(interp.live_task_count(), 1);
        let bare = Value::task(987_654_321);
        let nested = Value::list(vec![Value::int(1), bare]);
        let before = interp.deep_registration_nodes_visited();
        interp.register_cells_deep(&nested);
        assert!(interp.deep_registration_nodes_visited() > before, "scan ran once a user task exists");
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
        assert_eq!(interp.user_task_registrations, 0);
        let cell = Value::cell(Value::int(3));
        let with_cell = Value::list(vec![Value::list(vec![cell])]);
        interp.register_cells_deep(&with_cell);
        assert_eq!(interp.live_cell_count(), 1);
        assert!(interp.cells_ever_existed);
        drop(with_cell);
        let ch = Value::channel_with_capacity(987_660, 1);
        let shared = ch.as_channel_shared().expect("channel shared core");
        assert_eq!(shared.external_ref_count(), 1, "creation charge only");
        let with_ch = Value::list(vec![ch]);
        interp.register_cells_deep(&with_ch);
        assert!(interp.channels_ever_existed);
        assert_eq!(interp.live_channels.len(), 1);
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
        let before = interp.deep_registration_nodes_visited();
        let value = run(&mut interp, "s = 0\nfor i in range(10000) { pair = divmod(i + 1, 3); s += pair[0] + pair[1] }\ns").expect("trailing value");
        let expected: i64 = (1..=10_000).map(|i: i64| i / 3 + i % 3).sum();
        assert_eq!(value, Value::int(expected));
        assert_eq!(interp.user_task_registrations, 0);
        assert_eq!(interp.deep_registration_nodes_visited(), before, "divmod results were not deep-scanned");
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
        assert_eq!(interp.deep_registration_nodes_visited(), 103);
        assert!(interp.deep_registration_nodes_visited() < 68 * 32 / 4);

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
