//! Parallel isolates (SPEC 10.7): `std.isolate.spawn` runs work on its
//! own OS thread with a fresh interpreter, and results cross back
//! through a thread-safe insertion queue into the parent isolate's
//! FIFO scheduler. No threads exist until the first spawn, and a
//! synchronous/no-isolate script never starts one (SPEC 13.3).
//!
//! Program sharing: immutable compiled protos are sent to the child
//! thread as plain-data `SharedProto` snapshots and rebuilt as local
//! `Rc<Proto>` values there, preserving proto ids/code identity
//! while sharing no heap state (see `vm::bytecode`).
//!
//! Embedding intercept (SPEC 10.6): `IsolateSpawner` replaces thread
//! creation. The default spawner creates one dedicated OS thread per
//! live isolate and joins it when the child root drains. A custom
//! spawner may reject creation with a `HostError`; `std.isolate.spawn`
//! then fails atomically (no isolate, no task handle attached).

use super::vm::{SharedProto, TaskKind, TaskState};
use super::{Interpreter, StdioHandle};
use levitas_core::error::{err_kind, RuntimeError};
use levitas_core::host::{
    Arity, AsyncNativeFn, HostAsyncDriver, HostDescriptor, HostError, NativeExport, NativeFn,
    NativeInitFn, NativeModule, NativeResult,
};
use levitas_core::transfer::{
    EnumTypeKey, NativeFunctionIdentity, RecordTypeKey, TransferNode, TransferResolver, TransferSnapshot,
    VmFunctionIdentity,
};
use levitas_core::value::{EnumTypeVal, EnumVariantVal, RecordTypeVal, Value, VmFunctionVal};
use levitas_core::{
    materialize_snapshot_internal_edges, register_snapshot_internal_edges,
    release_snapshot_internal_edges, ChannelGraph,
};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// Join handle for one isolate thread, returned by an
/// `IsolateSpawner`. Joining waits for the child isolate's root scope
/// to drain and its thread to exit.
pub struct IsolateJoinHandle {
    inner: Option<JoinHandle<()>>,
}

impl IsolateJoinHandle {
    pub fn new(handle: JoinHandle<()>) -> Self {
        IsolateJoinHandle { inner: Some(handle) }
    }
    pub fn join(mut self) {
        if let Some(handle) = self.inner.take() {
            let _ = handle.join();
        }
    }
}

/// Factory/intercept for isolate OS threads (SPEC 10.6/10.7).
/// Implementations create the thread that runs one child isolate and
/// return a handle the parent joins after the child's outcome is
/// delivered. Rejecting with `Err(HostError)` fails the spawn
/// atomically: no isolate is created and no task handle is attached.
pub trait IsolateSpawner: Send + Sync {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<IsolateJoinHandle, HostError>;
    fn name(&self) -> &str {
        "custom-isolate-spawner"
    }
}

/// The default spawner: one dedicated OS thread per live isolate,
/// created lazily on spawn and joined when the isolate completes.
#[derive(Debug, Default, Clone, Copy)]
pub struct DedicatedThreadIsolateSpawner;

impl DedicatedThreadIsolateSpawner {
    pub fn new() -> Self {
        DedicatedThreadIsolateSpawner
    }
    pub fn as_arc() -> Arc<dyn IsolateSpawner> {
        Arc::new(DedicatedThreadIsolateSpawner)
    }
}

impl IsolateSpawner for DedicatedThreadIsolateSpawner {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<IsolateJoinHandle, HostError> {
        std::thread::Builder::new()
            .name("levitas-isolate".to_string())
            .spawn(job)
            .map(IsolateJoinHandle::new)
            .map_err(|_| HostError::host("failed to create isolate thread"))
    }
    fn name(&self) -> &str {
        "dedicated-thread"
    }
}

/// Sticky cross-thread cancellation signal for one child isolate:
/// setting it wakes the child's scheduler (through its insertion
/// queue) so the request is applied to the child root task tree at
/// the child's next safepoint/slice boundary.
pub(crate) struct CancelSignal {
    flag: AtomicBool,
    queue: Arc<ExternalWakeQueue>,
}

impl CancelSignal {
    pub(crate) fn new(queue: Arc<ExternalWakeQueue>) -> Self {
        CancelSignal { flag: AtomicBool::new(false), queue }
    }
    pub(crate) fn request_cancel(&self) {
        // Notify on *every* request (repeats are harmless spurious
        // wakes): the flag store precedes `notify_all`, which bumps
        // the queue generation under the queue lock, so a scheduler
        // that snapshotted the generation before checking the flag
        // (see `vm_drive_scheduler`) always observes the bump.
        self.flag.store(true, Ordering::SeqCst);
        self.queue.notify_all();
    }
    pub(crate) fn is_requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Shared state for one live child isolate, held by the parent task
/// runtime (and by the completion event once delivered).
pub(crate) struct IsolateShared {
    pub(crate) signal: Arc<CancelSignal>,
    join: Mutex<Option<IsolateJoinHandle>>,
}

impl IsolateShared {
    pub(crate) fn new(signal: Arc<CancelSignal>) -> Self {
        IsolateShared { signal, join: Mutex::new(None) }
    }
    pub(crate) fn store_join(&self, handle: IsolateJoinHandle) {
        if let Ok(mut slot) = self.join.lock() {
            *slot = Some(handle);
        }
    }
    pub(crate) fn join_thread(&self) {
        let handle = {
            let Ok(mut slot) = self.join.lock() else { return };
            slot.take()
        };
        if let Some(handle) = handle {
            handle.join();
        }
    }
}

/// Outcome of a child isolate root, carried across threads as an
/// isolate-neutral snapshot (or a plain kind/message error).
pub(crate) enum ExternalOutcome {
    Value(TransferSnapshot),
    Error { kind: String, message: String },
}

/// One cross-thread delivery into an isolate's insertion queue.
pub(crate) struct ExternalEvent {
    /// Parent-isolate task key (handle allocation address).
    pub(crate) task_key: usize,
    pub(crate) shared: Arc<IsolateShared>,
    pub(crate) outcome: ExternalOutcome,
    /// Child module id -> parent module id (for rebounding returned
    /// functions through the parent's module environments).
    pub(crate) reverse_modules: HashMap<usize, usize>,
    /// The child interpreter that produced this event (0 when
    /// unknown): keys cross-isolate module aliases so functions
    /// arriving later over shared channels -- outside any isolate
    /// result handoff -- rebind by (source interpreter, module).
    pub(crate) child_interpreter_id: u64,
}

#[derive(Default)]
struct ExternalQueueInner {
    events: VecDeque<ExternalEvent>,
    /// Registered isolate tasks whose completion has not been
    /// processed yet. The scheduler blocks only while this is > 0.
    pending: usize,
    generation: u64,
}

/// Thread-safe insertion queue into one isolate (SPEC 10.7): child
/// threads push completions here; the owning isolate's scheduler
/// pops them FIFO and blocks on the condvar only when its ready
/// queue is empty and external work is pending. Stale/duplicate
/// deliveries are ignored by the consumer (task already completed
/// or evicted). The same queue wakes a child scheduler when its
/// cancellation signal fires.
pub(crate) struct ExternalWakeQueue {
    inner: Mutex<ExternalQueueInner>,
    cond: Condvar,
}

impl ExternalWakeQueue {
    pub(crate) fn new() -> Self {
        ExternalWakeQueue {
            inner: Mutex::new(ExternalQueueInner::default()),
            cond: Condvar::new(),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, ExternalQueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn register_pending(&self) {
        self.lock().pending += 1;
    }
    pub(crate) fn pending_count(&self) -> usize {
        self.lock().pending
    }
    pub(crate) fn has_events(&self) -> bool {
        !self.lock().events.is_empty()
    }
    pub(crate) fn push_completion(&self, event: ExternalEvent) {
        {
            let mut inner = self.lock();
            inner.events.push_back(event);
            inner.generation += 1;
        }
        self.cond.notify_all();
    }
    pub(crate) fn pop_event(&self) -> Option<ExternalEvent> {
        let mut inner = self.lock();
        let event = inner.events.pop_front()?;
        inner.pending = inner.pending.saturating_sub(1);
        Some(event)
    }

    /// Release the snapshot internal edges of every still-queued
    /// completion (see `run_child_isolate`: edges are registered
    /// before `push_completion` and converted/released exactly once
    /// by the consumer). Dropping the queue without processing —
    /// isolate teardown with pending deliveries — must not leak
    /// those edges: after release, the channels are ordinary
    /// external-zero candidates for the next graph sweep on any
    /// isolate sharing the graph.
    fn release_queued_snapshot_edges(&self) {
        let events: Vec<ExternalEvent> = {
            let mut inner = self.lock();
            inner.events.drain(..).collect()
        };
        for event in &events {
            if let ExternalOutcome::Value(snapshot) = &event.outcome {
                release_snapshot_internal_edges(snapshot);
            }
        }
    }
    pub(crate) fn notify_all(&self) {
        {
            let mut inner = self.lock();
            inner.generation += 1;
        }
        self.cond.notify_all();
    }
    /// Current queue generation (bumped under the lock by every
    /// event push and every notification). Schedulers snapshot this
    /// *before* checking external state (e.g. a cancellation flag),
    /// then wait for a change since the snapshot: any push/request
    /// landing between the check and the wait therefore flips the
    /// generation first and the wait returns immediately instead of
    /// sleeping through a missed wake.
    pub(crate) fn generation(&self) -> u64 {
        self.lock().generation
    }
    /// Block until an event arrives or the generation moves past
    /// `generation` (a push or notification since the snapshot).
    pub(crate) fn wait_for_change_since(&self, generation: u64) {
        let mut inner = self.lock();
        while inner.events.is_empty() && inner.generation == generation {
            inner = self.cond.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Dropping the queue releases internal edges of completions that
/// were never processed (stale/teardown path), exactly once each;
/// processed events already converted or released their edges
/// before leaving the queue.
impl Drop for ExternalWakeQueue {
    fn drop(&mut self) {
        self.release_queued_snapshot_edges();
    }
}

// ---- native descriptor sharing ----------------------------------------------

/// Thread-shareable form of a `NativeModule` descriptor: function
/// exports are fn pointers, host descriptors are `Arc`s, init hooks
/// are fn pointers, and constant exports travel as transfer
/// snapshots (materialized fresh in the child).
pub(crate) enum SharedNativeExport {
    Function { name: String, arity: Arity, func: NativeFn },
    AsyncFunction { name: String, arity: Arity, func: AsyncNativeFn },
    Constant { name: String, snapshot: Result<TransferSnapshot, (String, String)> },
}

pub(crate) struct SharedNativeDescriptor {
    name: String,
    exports: Vec<SharedNativeExport>,
    host_types: Vec<Arc<HostDescriptor>>,
    init: Option<NativeInitFn>,
}

impl SharedNativeDescriptor {
    fn from_native(module: &NativeModule) -> Self {
        let exports = module
            .exports()
            .iter()
            .map(|export| match export {
                NativeExport::Function { name, arity, func } => SharedNativeExport::Function {
                    name: name.clone(),
                    arity: *arity,
                    func: *func,
                },
                NativeExport::AsyncFunction { name, arity, func } => SharedNativeExport::AsyncFunction {
                    name: name.clone(),
                    arity: *arity,
                    func: *func,
                },
                NativeExport::Constant { name, value } => SharedNativeExport::Constant {
                    name: name.clone(),
                    snapshot: TransferSnapshot::from_value(value)
                        .map_err(|e| (e.kind().to_string(), e.message().to_string())),
                },
            })
            .collect();
        SharedNativeDescriptor {
            name: module.name().to_string(),
            exports,
            host_types: module.host_types().iter().map(|d| Arc::new((**d).clone())).collect(),
            init: module.init_hook(),
        }
    }

    fn into_native_module(self) -> NativeModule {
        let mut module = NativeModule::new(self.name);
        for descriptor in &self.host_types {
            module = module.host_type(Rc::new((**descriptor).clone()));
        }
        if let Some(hook) = self.init {
            module = module.init(hook);
        }
        match self.init {
            Some(_) => {
                // The init hook produces exports per isolate; declared
                // exports are ignored by materialization (spec 10.6),
                // exactly as in the parent descriptor.
                let _ = &self.exports;
            }
            None => {
                for export in self.exports {
                    module = match export {
                        SharedNativeExport::Function { name, arity, func } => {
                            module.function(name, arity, func)
                        }
                        SharedNativeExport::AsyncFunction { name, arity, func } => {
                            module.async_function(name, arity, func)
                        }
                        SharedNativeExport::Constant { name, snapshot } => match snapshot {
                            Ok(snapshot) => match snapshot.materialize_default() {
                                Ok(value) => module.constant(name, value),
                                Err(_) => module,
                            },
                            Err(_) => module,
                        },
                    };
                }
            }
        }
        module
    }
}

/// Parent configuration inherited by a child isolate (SPEC 10.7):
/// bundled/native descriptors, script args, stdio, project root, and
/// the host async driver. All per-isolate mutable state stays fresh.
pub(crate) struct IsolateChildConfig {
    script_args: Vec<String>,
    project_root: PathBuf,
    project_root_override: Option<PathBuf>,
    native_modules: Vec<SharedNativeDescriptor>,
    host_async_driver: Option<Arc<dyn HostAsyncDriver>>,
    stdio: Option<Arc<std::sync::Mutex<Box<dyn levitas_core::host::ScriptStdio + Send>>>>,
    isolate_spawner: Option<Arc<dyn IsolateSpawner>>,
    /// The parent's thread-safe channel graph (SPEC 10.7): child
    /// isolates register adopted channels in the same registry so
    /// cross-isolate channel cycles mark/sweep against one graph
    /// no matter which isolate releases the last external reference.
    channel_graph: Arc<ChannelGraph>,
    /// The spawn tree's shared module-alias registry: the child
    /// records its parent->child steps into the same registry the
    /// parent (and any grandparent) reads, so alias resolution can
    /// follow a function handed across multiple isolate hops over a
    /// shared channel back to the receiving isolate's environment.
    module_aliases: Arc<Mutex<HashMap<(u64, usize, u64), usize>>>,
}

impl Interpreter {
    fn build_child_config(&self) -> IsolateChildConfig {
        IsolateChildConfig {
            script_args: self.script_args.clone(),
            project_root: self.project_root.clone(),
            project_root_override: self.project_root_override.clone(),
            native_modules: self
                .native_modules
                .values()
                .map(SharedNativeDescriptor::from_native)
                .collect(),
            host_async_driver: self.host_async_driver.clone(),
            stdio: self.stdio.shared_arc(),
            isolate_spawner: self.isolate_spawner.clone(),
            channel_graph: self.channel_graph(),
            module_aliases: self.module_aliases.clone(),
        }
    }

    fn configure_child(config: IsolateChildConfig, dest: &mut Interpreter) {
        dest.set_script_args(config.script_args);
        if let Some(root) = &config.project_root_override {
            dest.set_project_root(root.clone());
        } else {
            dest.set_project_root(config.project_root.clone());
        }
        match config.stdio {
            Some(arc) => dest.set_stdio_shared_arc(arc),
            // Non-Send parent stdio cannot cross threads; the child
            // falls back to its default process stdio.
            None => dest.stdio = StdioHandle::process(),
        }
        dest.set_host_async_driver(config.host_async_driver);
        dest.set_isolate_spawner(config.isolate_spawner);
        dest.set_channel_graph(config.channel_graph);
        dest.module_aliases = config.module_aliases;
        for shared in config.native_modules {
            let module = shared.into_native_module();
            if module.name().starts_with("std.") {
                let _ = dest.register_bundled_module(module);
            } else {
                let _ = dest.register_native_module(module);
            }
        }
    }

    /// Apply a parent cancellation request (child isolates only): on
    /// first observation, record it on the child root task and all
    /// descendants through the ordinary local cancellation tree.
    pub(crate) fn apply_external_cancel(&mut self) {
        let Some(signal) = self.external_cancel.clone() else { return };
        if self.external_cancel_applied || !signal.is_requested() {
            return;
        }
        // Do not consume the request until the root key exists (a
        // native init hook could observe cancellation before the
        // child root task is created).
        let Some(root_key) = self.external_root_key else { return };
        self.external_cancel_applied = true;
        let shielded_unstarted = self
            .tasks
            .get(&root_key)
            .map(|r| {
                let t = r.borrow();
                t.shielded && matches!(t.state, TaskState::Unstarted)
            })
            .unwrap_or(false);
        if shielded_unstarted {
            // Shielded: record the request (masked) without completing
            // the unstarted root, matching shield semantics.
            if let Some(runtime) = self.tasks.get(&root_key) {
                runtime.borrow_mut().pending_cancelled = true;
            }
            return;
        }
        self.vm_cancel_task_tree(root_key);
    }

    /// Drain queued cross-thread completions into this isolate:
    /// materialize each result snapshot in this heap, join the child
    /// thread, and complete the parent task (waking waiters FIFO).
    /// Stale/duplicate deliveries are ignored.
    pub(crate) fn process_external_events(&mut self) {
        while let Some(event) = self.external_queue.pop_event() {
            let key = event.task_key;
            let live = self
                .tasks
                .get(&key)
                .map(|r| !matches!(r.borrow().state, TaskState::Completed))
                .unwrap_or(false);
            if !live {
                // Stale delivery: nobody will materialize this
                // snapshot, so release the child's registered
                // internal edges exactly once before dropping it.
                if let ExternalOutcome::Value(snapshot) = &event.outcome {
                    release_snapshot_internal_edges(snapshot);
                }
                event.shared.join_thread();
                continue;
            }
            // Record cross-isolate module aliases for this child so
            // functions arriving later over shared channels rebind
            // through the parent's copied module environments.
            if event.child_interpreter_id != 0 {
                for (child_mod, parent_mod) in &event.reverse_modules {
                    self.record_module_alias(
                        event.child_interpreter_id,
                        *child_mod,
                        self.id,
                        *parent_mod,
                    );
                }
            }
            let outcome: Result<Value, RuntimeError> = match event.outcome {
                ExternalOutcome::Error { kind, message } => Err(err_kind(0, &kind, message)),
                ExternalOutcome::Value(snapshot) => {
                    match self.materialize_isolate_result(&snapshot, &event.reverse_modules) {
                        Ok(value) => {
                            // Convert the child's registered internal
                            // edges to parent external references
                            // (exactly one charge per distinct channel,
                            // replacing adopt-charge for this handoff),
                            // then note the materialized wrappers
                            // without charging again. The conversion
                            // happens before the child thread is joined
                            // below; either race order (child Drop
                            // sweep before/after this conversion) keeps
                            // the channel alive: internal edges block
                            // the sweep until conversion, the converted
                            // external blocks it afterwards.
                            materialize_snapshot_internal_edges(&snapshot);
                            self.note_values_deep(&value);
                            Ok(value)
                        }
                        Err(e) => {
                            // Materialization failed atomically: no
                            // wrapper was published, so release the
                            // registered internal edges exactly once.
                            release_snapshot_internal_edges(&snapshot);
                            Err(err_kind(0, e.kind(), e.message()))
                        }
                    }
                }
            };
            // The child root has drained before its outcome was sent;
            // joining here guarantees the thread has exited before
            // the parent task reports completion.
            event.shared.join_thread();
            self.vm_complete_task(key, outcome);
        }
    }

    /// Existing record/enum type allocations in this isolate's module
    /// environments, keyed nominally, so values created in a child
    /// from a copied declaration rebind to the parent's own type
    /// identity (records/enums compare by allocation identity).
    pub(crate) fn parent_type_registry(
        &self,
    ) -> (Vec<(RecordTypeKey, Rc<RecordTypeVal>)>, Vec<(EnumTypeKey, Rc<EnumTypeVal>)>) {
        let mut records: Vec<(RecordTypeKey, Rc<RecordTypeVal>)> = Vec::new();
        let mut enums: Vec<(EnumTypeKey, Rc<EnumTypeVal>)> = Vec::new();
        let visit = |value: &Value, records: &mut Vec<(RecordTypeKey, Rc<RecordTypeVal>)>, enums: &mut Vec<(EnumTypeKey, Rc<EnumTypeVal>)>| {
            match value {
                Value::RecordType(t) => {
                    let key = RecordTypeKey::from_type(t);
                    if !records.iter().any(|(k, _)| *k == key) {
                        records.push((key, t.clone()));
                    }
                }
                Value::EnumType(t) => {
                    let key = EnumTypeKey::from_type(t);
                    let exists = enums.iter().any(|(k, _)| k.name == key.name && variants_match(&k.variants, &key.variants));
                    if !exists {
                        enums.push((key, t.clone()));
                    }
                }
                _ => {}
            }
        };
        for env in &self.modules {
            for slot in env.global_slots.iter().flatten() {
                visit(slot, &mut records, &mut enums);
            }
            for value in env.exports.values() {
                visit(value, &mut records, &mut enums);
            }
            for value in env.imports.values() {
                visit(value, &mut records, &mut enums);
            }
        }
        (records, enums)
    }

    fn materialize_isolate_result(
        &mut self,
        snapshot: &TransferSnapshot,
        reverse_modules: &HashMap<usize, usize>,
    ) -> Result<Value, HostError> {
        // Freshly initialize (once) in this isolate each native module
        // the result references, then rebind by module/export identity.
        let mut native_names: Vec<String> = Vec::new();
        let mut env_bound: HashMap<(usize, String, usize), Value> = HashMap::new();
        for node in snapshot.nodes() {
            match node {
                TransferNode::NativeFunction(identity) => {
                    if !native_names.contains(&identity.module) {
                        native_names.push(identity.module.clone());
                    }
                }
                TransferNode::VmFunction { identity, captures } => {
                    // A capture-free named function that is bound in
                    // the parent module environment (the same proto)
                    // resolves to that very binding, preserving handle
                    // identity with the parent's own function — the
                    // same transfer semantics as channel messages
                    // (SPEC 10.7 applies one transfer discipline to
                    // results and channel sends alike).
                    if captures.is_empty() {
                        if let Some(name) = &identity.name {
                            if let Some(dest_module) =
                                reverse_modules.get(&identity.module_id).copied()
                            {
                                if let Some(bound) =
                                    self.env_bound_function(dest_module, name, identity.proto_id)
                                {
                                    env_bound
                                        .insert((dest_module, name.clone(), identity.proto_id), bound);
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
        let resolver = ReturnResolver {
            dest_interpreter_id: self.id,
            reverse_modules: reverse_modules.clone(),
            env_bound,
            native_exports,
            record_types,
            enum_types,
        };
        snapshot.materialize(&resolver)
    }

    /// Engine side of `std.isolate.spawn` (SPEC 10.7): validate and
    /// snapshot the whole transfer before creating anything; on any
    /// failure (non-transferable value, host transfer error, spawner
    /// rejection/thread failure) no isolate and no task handle exist.
    pub(crate) fn engine_isolate_spawn(&mut self, callable: &Value, args: &[Value]) -> NativeResult {
        let mut prepared = self.prepare_module_transfer(callable, args)?;
        // Protect channels inside the spawn transfer snapshot as
        // internal graph edges while the snapshot is in flight to the
        // child thread (SPEC 10.7); Drop releases them on spawner
        // failure or materialization error, and successful destination
        // adoption releases them after charging external references.
        prepared.register_channel_edges();
        // Apply any pending cross-isolate cancellation before reading
        // the owner's pending/shielded state, so a child spawned by an
        // already-cancelled owner inherits it at attachment.
        self.apply_external_cancel();
        let shared_program: Vec<SharedProto> =
            self.vm_protos.iter().map(|p| p.to_shared()).collect();
        let config = self.build_child_config();
        let owner_key = self.current_task;
        let (owner_pending, owner_shielded) = owner_key
            .and_then(|k| self.tasks.get(&k).map(|r| { let t = r.borrow(); (t.pending_cancelled, t.shielded) }))
            .unwrap_or((false, false));
        // Pre-allocate the parent handle so the child thread knows the
        // completion key before the thread starts; registration in
        // this isolate happens only after the thread exists, so a
        // spawner failure leaves nothing attached.
        let id = self.next_task_id;
        self.next_task_id += 1;
        let handle = Value::task(id);
        let parent_key = Self::vm_task_key_of(&handle);
        let child_queue = Arc::new(ExternalWakeQueue::new());
        let signal = Arc::new(CancelSignal::new(child_queue.clone()));
        if owner_pending && !owner_shielded {
            // Inherited pending request: the child root completes
            // cancelled at its first slice without running its body.
            signal.request_cancel();
        }
        let shared = Arc::new(IsolateShared::new(signal.clone()));
        let parent_queue = self.external_queue.clone();
        let job_shared = shared.clone();
        let job_signal = signal.clone();
        let initial_shielded = owner_shielded;
        let initial_masked_pending = owner_pending && owner_shielded;
        let parent_interpreter_id = self.id;
        // Allocate the child interpreter id up front and predict
        // its module ids: materialize_into allocates destination
        // environments in PreparedModuleTransfer order (ascending
        // source id) into a fresh child holding only its root
        // module, so dest ids are 1..=n in source_module_ids()
        // order. Recording them now lets functions the child sends
        // over shared channels BEFORE its completion event is
        // processed rebind correctly; the authoritative
        // reverse_modules at completion overwrite these entries.
        // Both directions are recorded, keyed by destination isolate
        // as well as source: with the destination in the key the two
        // directions (and later hops to grandchildren) cannot collide
        // even though source ids and predicted dest ids overlap
        // numerically. A spawner failure removes the entries again
        // (below), so a failed spawn leaves no stale aliases behind.
        let child_interpreter_id = super::next_interpreter_id();
        for (index, source_id) in prepared.source_module_ids().iter().enumerate() {
            // Both directions, keyed by the predicted child module id:
            // functions the child sends back over shared channels
            // before its completion event is processed resolve through
            // the parent's copies, and functions the parent sends the
            // child resolve through the child's copies. The registry
            // is shared down the spawn tree, so a grandchild's records
            // extend these chains transitively.
            self.record_module_alias(child_interpreter_id, index + 1, self.id, *source_id);
            self.record_module_alias(self.id, *source_id, child_interpreter_id, index + 1);
        }
        let job: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            run_child_isolate(
                prepared,
                shared_program,
                config,
                parent_queue,
                parent_key,
                job_shared,
                child_queue,
                job_signal,
                initial_shielded,
                initial_masked_pending,
                parent_interpreter_id,
                child_interpreter_id,
            );
        });
        let spawner: Arc<dyn IsolateSpawner> = self
            .isolate_spawner
            .clone()
            .unwrap_or_else(|| Arc::new(DedicatedThreadIsolateSpawner));
        let join_handle = match spawner.spawn_isolate_thread(job) {
            Ok(handle) => handle,
            Err(e) => {
                // Atomic failure: drop the predicted aliases recorded
                // above so repeated failed spawns cannot grow the map
                // with entries keyed by never-reused child ids. Edges
                // are keyed by (source, module, destination), and the
                // predicted parent->child edges carry the child id as
                // destination, so retention must exclude both roles.
                self.clear_module_aliases_for_isolate(child_interpreter_id);
                return Err(e);
            }
        };
        shared.store_join(join_handle);
        self.external_queue.register_pending();
        let key = self.vm_register_task(handle.clone(), TaskKind::External, false);
        debug_assert_eq!(key, parent_key);
        {
            let runtime = self.vm_task_runtime(key);
            let mut t = runtime.borrow_mut();
            t.state = TaskState::Running;
            t.external = Some(shared);
        }
        if let Some(owner) = owner_key {
            self.vm_attach_child(owner, key);
        }
        Ok(handle)
    }
}

/// Child-thread entry: build a fresh interpreter, materialize the
/// prepared transfer, drive the root invoke task to completion, and
/// deliver the outcome snapshot/error to the parent queue.
///
/// A panic anywhere in child execution (a panicking native function,
/// a panicking host transfer/restore hook, or runtime code reached
/// from them) must never hang the parent: without containment the
/// thread would unwind out of the job, no completion would ever be
/// delivered, and the parent task would block on its insertion queue
/// forever. The wrapper catches the unwind and delivers a catchable
/// "host" error outcome instead; if the panic landed after the real
/// outcome was already queued (e.g. during child teardown), the
/// fallback delivery is simply a stale duplicate the parent ignores.
/// Native code is still expected to return HostError rather than
/// panic (SPEC 10.6); this is containment, not a panic API.
#[allow(clippy::too_many_arguments)]
fn run_child_isolate(
    prepared: super::module_transfer::PreparedModuleTransfer,
    shared_program: Vec<SharedProto>,
    config: IsolateChildConfig,
    parent_queue: Arc<ExternalWakeQueue>,
    parent_task_key: usize,
    shared: Arc<IsolateShared>,
    child_queue: Arc<ExternalWakeQueue>,
    signal: Arc<CancelSignal>,
    initial_shielded: bool,
    initial_masked_pending: bool,
    parent_interpreter_id: u64,
    child_interpreter_id: u64,
) {
    let fallback_queue = parent_queue.clone();
    let fallback_shared = shared.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_child_isolate_inner(
            prepared,
            shared_program,
            config,
            parent_queue,
            parent_task_key,
            shared,
            child_queue,
            signal,
            initial_shielded,
            initial_masked_pending,
            parent_interpreter_id,
            child_interpreter_id,
        )
    }));
    if result.is_err() {
        fallback_queue.push_completion(ExternalEvent {
            task_key: parent_task_key,
            shared: fallback_shared,
            outcome: ExternalOutcome::Error {
                kind: "host".to_string(),
                message: "isolate panicked".to_string(),
            },
            reverse_modules: HashMap::new(),
            child_interpreter_id,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_child_isolate_inner(
    prepared: super::module_transfer::PreparedModuleTransfer,
    shared_program: Vec<SharedProto>,
    config: IsolateChildConfig,
    parent_queue: Arc<ExternalWakeQueue>,
    parent_task_key: usize,
    shared: Arc<IsolateShared>,
    child_queue: Arc<ExternalWakeQueue>,
    signal: Arc<CancelSignal>,
    initial_shielded: bool,
    initial_masked_pending: bool,
    parent_interpreter_id: u64,
    child_interpreter_id: u64,
) {
    let mut child = Interpreter::new();
    child.id = child_interpreter_id;
    Interpreter::configure_child(config, &mut child);
    child.vm_protos = shared_program
        .into_iter()
        .map(|proto| Rc::new(proto.into_proto()))
        .collect();
    child.external_queue = child_queue;
    child.external_cancel = Some(signal);
    let prepared_result = prepared.materialize_into(&mut child);
    let transfer = match prepared_result {
        Ok(transfer) => transfer,
        Err(e) => {
            parent_queue.push_completion(ExternalEvent {
                task_key: parent_task_key,
                shared,
                outcome: ExternalOutcome::Error {
                    kind: e.kind().to_string(),
                    message: e.message().to_string(),
                },
                reverse_modules: HashMap::new(),
                child_interpreter_id: child.id,
            });
            return;
        }
    };
    let mut reverse_modules: HashMap<usize, usize> = HashMap::new();
    for (source_id, dest_id) in transfer.module_map() {
        reverse_modules.insert(*dest_id, *source_id);
    }
    // Record parent->child module aliases so functions the parent
    // later sends over shared channels rebind through this child's
    // copied module environments (channel transfer resolver).
    for (source_id, dest_id) in transfer.module_map() {
        child.record_module_alias(parent_interpreter_id, *source_id, child.id, *dest_id);
    }
    let (callable, args) = transfer.into_parts();
    let handle = child.vm_make_task(
        TaskKind::Invoke { callable, args },
        true,
    );
    let root_key = Interpreter::vm_task_key_of(&handle);
    child.external_root_key = Some(root_key);
    if initial_shielded || initial_masked_pending {
        if let Some(runtime) = child.tasks.get(&root_key) {
            let mut t = runtime.borrow_mut();
            t.shielded = initial_shielded;
            t.pending_cancelled = initial_masked_pending;
        }
    }
    child.vm_enqueue_task(root_key);
    let result = child.vm_drive_scheduler(root_key);
    let outcome = match result {
        Ok(value) => match TransferSnapshot::from_value(&value) {
            Ok(snapshot) => {
                // Protect snapshot channels across the handoff
                // (SPEC 10.7): register one internal edge per
                // distinct channel in the result snapshot BEFORE
                // delivery. The child interpreter drops (and its
                // Drop releases wrapper externals + sweeps the
                // shared graph) before the parent materializes;
                // the guarded sweep then refuses these channels
                // (internal count exceeds edges enumerated from
                // candidate queues) instead of sweeping a channel
                // the parent is about to adopt. The parent converts
                // the edges on materialize, or releases them on
                // stale/error/drop paths — exactly once either way.
                register_snapshot_internal_edges(&snapshot);
                ExternalOutcome::Value(snapshot)
            }
            Err(e) => ExternalOutcome::Error {
                kind: e.kind().to_string(),
                message: e.message().to_string(),
            },
        },
        Err(err) => ExternalOutcome::Error { kind: err.kind, message: err.msg },
    };
    parent_queue.push_completion(ExternalEvent {
        task_key: parent_task_key,
        shared,
        outcome,
        reverse_modules,
        child_interpreter_id: child.id,
    });
}

fn variants_match(a: &[EnumVariantVal], b: &[EnumVariantVal]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| x.name == y.name && x.fields == y.fields)
}

/// Parent-side resolver for values returned from a child isolate:
/// user functions rebind to the parent's source module ids, native
/// functions to the parent's freshly initialized exports.
struct ReturnResolver {
    dest_interpreter_id: u64,
    reverse_modules: HashMap<usize, usize>,
    /// Destination (parent) module-environment bindings for
    /// capture-free named functions, keyed by (parent module id,
    /// name, proto id): materializing such a function returns this
    /// very value, so the returned handle is identical to the
    /// parent's own binding.
    env_bound: HashMap<(usize, String, usize), Value>,
    native_exports: HashMap<String, HashMap<String, Value>>,
    record_types: Vec<(RecordTypeKey, Rc<RecordTypeVal>)>,
    enum_types: Vec<(EnumTypeKey, Rc<EnumTypeVal>)>,
}

impl TransferResolver for ReturnResolver {
    fn resolve_record_type(&self, key: &RecordTypeKey) -> Result<Rc<RecordTypeVal>, HostError> {
        Ok(self
            .record_types
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| key.to_type()))
    }

    fn resolve_enum_type(&self, key: &EnumTypeKey) -> Result<Rc<EnumTypeVal>, HostError> {
        Ok(self
            .enum_types
            .iter()
            .find(|(k, _)| k.name == key.name && variants_match(&k.variants, &key.variants))
            .map(|(_, t)| t.clone())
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
        let Some(dest_module) = self.reverse_modules.get(&identity.module_id).copied() else {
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
        let module_id = self
            .reverse_modules
            .get(&identity.module_id)
            .copied()
            .ok_or_else(|| {
                HostError::host("returned function refers to a module outside the transfer graph")
            })?;
        Ok(Value::VmFunction(Rc::new(VmFunctionVal {
            name: identity.name.clone(),
            proto_id: identity.proto_id,
            captures: Rc::from(captures),
            module_id,
            interpreter_id: self.dest_interpreter_id,
        })))
    }

    fn resolve_native_function(&self, identity: &NativeFunctionIdentity) -> Result<Value, HostError> {
        self.native_exports
            .get(&identity.module)
            .and_then(|exports| exports.get(&identity.name))
            .cloned()
            .ok_or_else(|| {
                HostError::host(format!(
                    "native module '{}' export '{}' is not available in the destination isolate",
                    identity.module, identity.name
                ))
            })
    }
}

