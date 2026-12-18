//! Child-isolate configuration, native descriptors, spawned child execution,
//! and return-result materialization.

use super::*;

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
    dynamic_plugins: bool,
    plugin_search_dirs: Vec<PathBuf>,
    host_async_driver: Option<Arc<dyn HostAsyncDriver>>,
    stdio: Option<Arc<std::sync::Mutex<Box<dyn levitas_core::host::ScriptStdio + Send>>>>,
    isolate_spawner: Option<Arc<dyn IsolateSpawner>>,
    /// The parent's thread-safe channel graph (SPEC 10.7): child
    /// isolates register adopted channels in the same registry so
    /// cross-isolate channel cycles mark/sweep against one graph
    /// no matter which isolate releases the last external reference.
    channel_graph: Arc<ChannelGraph>,
}


impl Interpreter {
    pub(crate) fn build_child_config(&self) -> IsolateChildConfig {
        IsolateChildConfig {
            script_args: self.script_args.clone(),
            project_root: self.loader.project_root.clone(),
            project_root_override: self.loader.project_root_override.clone(),
            native_modules: self
                .loader.native_modules
                .values()
                .map(SharedNativeDescriptor::from_native)
                .collect(),
            dynamic_plugins: self.loader.dynamic_plugins,
            plugin_search_dirs: self.loader.plugin_search_dirs.clone(),
            host_async_driver: self.host_async_driver.clone(),
            stdio: self.stdio.shared_arc(),
            isolate_spawner: self.isolate_spawner.clone(),
            channel_graph: self.channel_graph(),
        }
    }

    pub(crate) fn configure_child(config: IsolateChildConfig, dest: &mut Interpreter) {
        dest.set_script_args(config.script_args);
        if let Some(root) = &config.project_root_override {
            dest.set_project_root(root.clone());
        } else {
            dest.set_project_root(config.project_root.clone());
        }
        match config.stdio {
            Some(arc) => dest.set_stdio_shared_arc(arc),
            // Spawn validates that the parent stdio is thread-shareable
            // before creating the child; this fallback is unreachable for
            // normal spawns and only guards custom in-process configuration.
            None => dest.stdio = StdioHandle::process(),
        }
        dest.set_dynamic_plugin_loading(config.dynamic_plugins);
        dest.set_plugin_search_dirs(config.plugin_search_dirs);
        dest.set_host_async_driver(config.host_async_driver);
        dest.set_isolate_spawner(config.isolate_spawner);
        dest.set_channel_graph(config.channel_graph);
        for shared in config.native_modules {
            let module = shared.into_native_module();
            if module.name().starts_with("std.") {
                let _ = dest.register_bundled_module(module);
            } else {
                let _ = dest.register_native_module(module);
            }
        }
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
pub(crate) fn run_child_isolate(
    prepared: crate::interpreter::transfer::PreparedModuleTransfer,
    shared_program: Arc<Vec<SharedProto>>,
    config: IsolateChildConfig,
    parent_queue: Arc<ExternalWakeQueue>,
    parent_task_key: usize,
    shared: Arc<IsolateShared>,
    child_queue: Arc<ExternalWakeQueue>,
    signal: Arc<CancelSignal>,
    initial_shielded: bool,
    initial_masked_pending: bool,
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
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_child_isolate_inner(
    prepared: crate::interpreter::transfer::PreparedModuleTransfer,
    shared_program: Arc<Vec<SharedProto>>,
    config: IsolateChildConfig,
    parent_queue: Arc<ExternalWakeQueue>,
    parent_task_key: usize,
    shared: Arc<IsolateShared>,
    child_queue: Arc<ExternalWakeQueue>,
    signal: Arc<CancelSignal>,
    initial_shielded: bool,
    initial_masked_pending: bool,
    child_interpreter_id: u64,
) {
    let mut child = Interpreter::new();
    child.id = child_interpreter_id;
    Interpreter::configure_child(config, &mut child);
    child.vm_protos = shared_program
        .iter()
        .map(|proto| Rc::new(proto.clone().into_proto()))
        .collect();
    child.external_queue = child_queue;
    child.external_cancel = Some(signal);
    // Installing the parent signal arms the single safepoint gate
    // (#152): every loop/call boundary must poll apply_external_cancel
    // until the request is consumed.
    child.safepoint_checks_active = true;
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
            });
            return;
        }
    };
    let mut reverse_modules: HashMap<usize, usize> = HashMap::new();
    for (source_id, dest_id) in transfer.module_map() {
        reverse_modules.insert(*dest_id, *source_id);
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
            if initial_masked_pending {
                child.safepoint_checks_active = true;
            }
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
        Err(err) => {
            let (kind, message, _line) = err.into_parts();
            ExternalOutcome::Error { kind, message }
        }
    };
    parent_queue.push_completion(ExternalEvent {
        task_key: parent_task_key,
        shared,
        outcome,
        reverse_modules,
    });
}

/// Probe every Transfer host payload in a spawn transfer snapshot
/// before any child isolate/thread is created (SPEC 10.7 atomic
/// transfer). The default resolver's restore path is the same one the
/// destination materializer uses, so a restore failure surfaces here
/// with the host's exact HostError kind and message.
pub(crate) fn validate_spawn_host_restores(snapshot: &TransferSnapshot) -> Result<(), HostError> {
    let resolver = DefaultTransferResolver;
    for node in snapshot.nodes() {
        if let TransferNode::Host(host @ HostTransferSnapshot::Transferred(_)) = node {
            let probe = resolver.resolve_host(host)?;
            drop(probe);
        }
    }
    Ok(())
}

/// Parent-side resolver for values returned from a child isolate:
/// user functions rebind to the parent's source module ids, native
/// functions to the parent's freshly initialized exports.
pub(crate) struct ReturnResolver {
    pub(crate) dest_interpreter_id: u64,
    pub(crate) reverse_modules: HashMap<usize, usize>,
    /// Destination (parent) module-environment bindings for
    /// capture-free named functions, keyed by (parent module id,
    /// name, proto id): materializing such a function returns this
    /// very value, so the returned handle is identical to the
    /// parent's own binding.
    pub(crate) env_bound: HashMap<(usize, String, usize), Value>,
    pub(crate) native_exports: HashMap<String, HashMap<String, Value>>,
    pub(crate) record_types: HashMap<RecordTypeKey, Rc<RecordTypeVal>>,
    pub(crate) enum_types: HashMap<EnumTypeKey, Rc<EnumTypeVal>>,
}

impl TransferResolver for ReturnResolver {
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
            name: identity.name.as_ref().map(|name| Rc::from(name.as_str())),
            proto_id: identity.proto_id,
            captures: Captures::from(captures),
            module_id,
            module_identity: identity.module_identity.as_ref().map(|identity| Rc::from(identity.as_str())),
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
