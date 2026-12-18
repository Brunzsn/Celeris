//! Plugin library loading, descriptor validation, and per-interpreter
//! export instantiation (SPEC 10.8).

use crate::host;
use crate::platform::Library;
use levitas_abi::*;
use levitas_core::host::{
    is_valid_export_name, Arity, HostContext, HostDescriptor, HostError, NativeAsyncClosure,
    NativeClosure,
};
use levitas_core::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Error returned while opening or validating a dynamic plugin library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoadError {
    kind: &'static str,
    message: String,
}

impl PluginLoadError {
    pub(crate) fn new(kind: &'static str, message: impl Into<String>) -> Self {
        PluginLoadError { kind, message: message.into() }
    }
    pub fn kind(&self) -> &'static str {
        self.kind
    }
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PluginLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for PluginLoadError {}

/// The platform file name for a single-identifier plugin module, matching
/// Cargo's default cdylib output names (SPEC 10.8).
pub fn library_filename(module_name: &str) -> String {
    #[cfg(windows)]
    {
        format!("{module_name}.dll")
    }
    #[cfg(all(unix, target_os = "macos"))]
    {
        format!("lib{module_name}.dylib")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        format!("lib{module_name}.so")
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = module_name;
        String::new()
    }
}

/// One materialized export for an interpreter instance.
#[derive(Clone, Debug)]
pub enum PluginExport {
    Function {
        name: String,
        arity: Arity,
        closure: NativeClosure,
    },
    AsyncFunction {
        name: String,
        arity: Arity,
        closure: NativeAsyncClosure,
    },
    Constant {
        name: String,
        value: Value,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum PluginExportKind {
    Function(LvNativeFn),
    AsyncFunction(LvAsyncNativeFn),
    Constant(LvConstFn),
}

pub(crate) struct PluginExportDef {
    pub(crate) name: String,
    pub(crate) arity: Arity,
    pub(crate) kind: PluginExportKind,
}

pub(crate) struct HostMethodDef {
    pub(crate) name: String,
    pub(crate) kind: u32,
    pub(crate) arity: Arity,
    pub(crate) op_id: u64,
}

pub(crate) struct HostPropertyDef {
    pub(crate) name: String,
    pub(crate) op_id: u64,
}

pub(crate) struct HostTypeDef {
    pub(crate) type_id: u64,
    pub(crate) name: String,
    pub(crate) policy: u32,
    pub(crate) state_drop: LvStateDropFn,
    pub(crate) dispatch: LvHostTypeDispatchFn,
    pub(crate) methods: Vec<HostMethodDef>,
    pub(crate) properties: Vec<HostPropertyDef>,
    pub(crate) display_op: u64,
    pub(crate) eq_op: u64,
    pub(crate) hash_op: u64,
    pub(crate) step_op: u64,
    pub(crate) close_op: u64,
    pub(crate) transfer_op: u64,
    pub(crate) restore_op: u64,
}

pub(crate) struct HostTypeRuntime {
    pub(crate) type_id: u64,
    #[allow(dead_code)]
    pub(crate) name: String,
    pub(crate) dispatch: LvHostTypeDispatchFn,
    pub(crate) template: Arc<HostDescriptor>,
}

pub(crate) struct PluginModuleInner {
    pub(crate) module_id: u64,
    #[allow(dead_code)]
    _library: Arc<Library>,
    pub(crate) name: String,
    pub(crate) exports: Vec<PluginExportDef>,
    host_types: OnceLock<Vec<HostTypeRuntime>>,
}

impl PluginModuleInner {
    pub(crate) fn host_type(&self, type_id: u64) -> Option<&HostTypeRuntime> {
        self.host_types
            .get()
            .and_then(|types| types.iter().find(|runtime| runtime.type_id == type_id))
    }
}

/// A loaded, validated plugin module description. Cheap to clone; the
/// underlying library is loaded once per canonical path and stays resident.
#[derive(Clone)]
pub struct PluginModule {
    pub(crate) inner: Arc<PluginModuleInner>,
}

impl std::fmt::Debug for PluginModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginModule")
            .field("name", &self.inner.name)
            .field(
                "exports",
                &self.inner.exports.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

struct Registry {
    modules: HashMap<PathBuf, Arc<PluginModuleInner>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry { modules: HashMap::new() }))
}

fn next_module_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

unsafe fn slice_from_raw<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        // SAFETY: descriptor slices come from plugin-static metadata and are
        // checked non-null before this helper is called.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

fn descriptor_text(ptr: *const u8, len: usize) -> Result<String, ()> {
    if len > 0 && ptr.is_null() {
        return Err(());
    }
    // SAFETY: length checked; descriptor memory is plugin-static and valid
    // while the library remains loaded (process lifetime).
    let bytes = unsafe { slice_from_raw(ptr, len) };
    std::str::from_utf8(bytes).map(str::to_string).map_err(|_| ())
}

fn arity_from_abi(
    module_name: &str,
    export_name: &str,
    arity: LvArity,
) -> Result<Arity, PluginLoadError> {
    if !arity.is_valid() {
        return Err(PluginLoadError::new(
            "host",
            format!(
                "native module '{}' has invalid arity for export '{}'",
                module_name, export_name
            ),
        ));
    }
    let converted = match arity.kind {
        LV_ARITY_EXACT => Arity::Exact(arity.min),
        LV_ARITY_RANGE if arity.unbounded != 0 => Arity::Range(arity.min, None),
        LV_ARITY_RANGE => Arity::Range(arity.min, Some(arity.max)),
        LV_ARITY_ANY => Arity::Any,
        _ => {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' has invalid arity for export '{}'",
                    module_name, export_name
                ),
            ));
        }
    };
    converted.validate().map_err(|_| {
        PluginLoadError::new(
            "host",
            format!(
                "native module '{}' has invalid arity for export '{}'",
                module_name, export_name
            ),
        )
    })?;
    Ok(converted)
}

fn read_host_type_def(
    module_name: &str,
    raw: &LvHostTypeDesc,
) -> Result<HostTypeDef, PluginLoadError> {
    let type_name = descriptor_text(raw.name_ptr, raw.name_len).map_err(|_| {
        PluginLoadError::new(
            "host",
            format!("native module '{}' has a host type with invalid name bytes", module_name),
        )
    })?;
    if type_name.is_empty() {
        return Err(PluginLoadError::new(
            "host",
            format!("native module '{}' declares a host type with an empty name", module_name),
        ));
    }
    if raw.policy > LV_HOST_POLICY_SHARED {
        return Err(PluginLoadError::new(
            "host",
            format!(
                "native module '{}' host type '{}' has invalid transfer policy {}",
                module_name, type_name, raw.policy
            ),
        ));
    }
    let mut methods = Vec::new();
    if raw.methods_len > 0 {
        if raw.methods_ptr.is_null() {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' host type '{}' has null method table",
                    module_name, type_name
                ),
            ));
        }
        // SAFETY: plugin metadata array supplied by the trusted plugin;
        // validated entry-by-entry below.
        let raws = unsafe { std::slice::from_raw_parts(raw.methods_ptr, raw.methods_len) };
        for method in raws {
            let name = descriptor_text(method.name_ptr, method.name_len).map_err(|_| {
                PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' has invalid method name bytes",
                        module_name, type_name
                    ),
                )
            })?;
            if method.kind > LV_HOST_METHOD_ASYNC {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' method '{}' has invalid kind {}",
                        module_name, type_name, name, method.kind
                    ),
                ));
            }
            if method.op_id == LV_OP_NONE {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' method '{}' has no operation id",
                        module_name, type_name, name
                    ),
                ));
            }
            let arity = arity_from_abi(module_name, &format!("{}.{}", type_name, name), method.arity)?;
            methods.push(HostMethodDef { name, kind: method.kind, arity, op_id: method.op_id });
        }
    }
    let mut properties = Vec::new();
    if raw.properties_len > 0 {
        if raw.properties_ptr.is_null() {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' host type '{}' has null property table",
                    module_name, type_name
                ),
            ));
        }
        // SAFETY: plugin metadata array supplied by the trusted plugin.
        let raws = unsafe { std::slice::from_raw_parts(raw.properties_ptr, raw.properties_len) };
        for property in raws {
            let name = descriptor_text(property.name_ptr, property.name_len).map_err(|_| {
                PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' has invalid property name bytes",
                        module_name, type_name
                    ),
                )
            })?;
            if property.op_id == LV_OP_NONE {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' property '{}' has no operation id",
                        module_name, type_name, name
                    ),
                ));
            }
            properties.push(HostPropertyDef { name, op_id: property.op_id });
        }
    }
    let has_eq = raw.eq_op != LV_OP_NONE;
    let has_hash = raw.hash_op != LV_OP_NONE;
    if has_eq != has_hash {
        return Err(PluginLoadError::new(
            "host",
            format!(
                "native module '{}' host type '{}' declares incomplete value equality",
                module_name, type_name
            ),
        ));
    }
    let has_transfer = raw.transfer_op != LV_OP_NONE;
    let has_restore = raw.restore_op != LV_OP_NONE;
    match raw.policy {
        LV_HOST_POLICY_TRANSFER => {
            if !has_transfer || !has_restore {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' declares Transfer policy without transfer and restore operations",
                        module_name, type_name
                    ),
                ));
            }
        }
        LV_HOST_POLICY_LOCAL | LV_HOST_POLICY_SHARED => {
            if has_transfer || has_restore {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}' declares transfer operations without Transfer policy",
                        module_name, type_name
                    ),
                ));
            }
        }
        _ => {}
    }
    Ok(HostTypeDef {
        type_id: raw.type_id,
        name: type_name,
        policy: raw.policy,
        state_drop: raw.state_drop,
        dispatch: raw.dispatch,
        methods,
        properties,
        display_op: raw.display_op,
        eq_op: raw.eq_op,
        hash_op: raw.hash_op,
        step_op: raw.step_op,
        close_op: raw.close_op,
        transfer_op: raw.transfer_op,
        restore_op: raw.restore_op,
    })
}

impl PluginModule {
    /// Load and validate a plugin shared library for module_name.
    pub fn load(path: &Path, module_name: &str) -> Result<PluginModule, PluginLoadError> {
        if module_name == "std"
            || module_name.contains('.')
            || !is_valid_export_name(module_name)
        {
            return Err(PluginLoadError::new(
                "host",
                format!("invalid dynamic plugin module name '{}'", module_name),
            ));
        }
        let canonical = std::fs::canonicalize(path).map_err(|e| {
            PluginLoadError::new(
                "io",
                format!(
                    "cannot load native module '{}' ({}): {}",
                    module_name,
                    path.display(),
                    e
                ),
            )
        })?;
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.modules.get(&canonical) {
            if existing.name != module_name {
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' descriptor declares module name '{}'",
                        module_name, existing.name
                    ),
                ));
            }
            return Ok(PluginModule { inner: existing.clone() });
        }

        let library = Arc::new(Library::open(&canonical).map_err(|e| {
            PluginLoadError::new(
                "io",
                format!(
                    "cannot load native module '{}' ({}): {}",
                    module_name,
                    path.display(),
                    e
                ),
            )
        })?);

        let symbol = unsafe { library.symbol(LV_PLUGIN_ENTRY_SYMBOL) }.map_err(|e| {
            PluginLoadError::new(
                "host",
                format!(
                    "cannot load native module '{}' ({}): {}",
                    module_name,
                    path.display(),
                    e
                ),
            )
        })?;
        // SAFETY: the symbol is the plugin's documented entry point with
        // signature LvEntryFn (SPEC 10.8 ABI v1).
        let entry: LvEntryFn =
            unsafe { std::mem::transmute::<*mut core::ffi::c_void, LvEntryFn>(symbol) };

        // SAFETY: zeroed is a valid initial state for the raw C descriptor
        // fields. The plugin entry fills it before returning LV_OK.
        let mut desc: LvModuleDesc = unsafe { std::mem::zeroed() };
        // SAFETY: HOST_API is a static table valid for process lifetime.
        let status = entry(&host::HOST_API as *const LvHostApi, &mut desc);
        if status != LV_OK {
            if status == LV_ERR_ABI {
                let plugin_abi = desc.abi_version;
                return Err(PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' has incompatible ABI (plugin ABI {}, host ABI {})",
                        module_name, plugin_abi, LV_ABI_VERSION
                    ),
                ));
            }
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' entry point failed (status {})",
                    module_name, status
                ),
            ));
        }

        if desc.struct_size < std::mem::size_of::<LvModuleDesc>() {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' has incompatible ABI (descriptor size {}, expected at least {})",
                    module_name,
                    desc.struct_size,
                    std::mem::size_of::<LvModuleDesc>()
                ),
            ));
        }
        if desc.abi_version != LV_ABI_VERSION {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' has incompatible ABI (plugin ABI {}, host ABI {})",
                    module_name, desc.abi_version, LV_ABI_VERSION
                ),
            ));
        }

        let declared_name = descriptor_text(desc.name_ptr, desc.name_len).map_err(|_| {
            PluginLoadError::new(
                "host",
                format!("native module '{}' has invalid module name bytes", module_name),
            )
        })?;
        if declared_name != module_name {
            return Err(PluginLoadError::new(
                "host",
                format!(
                    "native module '{}' descriptor declares module name '{}'",
                    module_name, declared_name
                ),
            ));
        }

        let mut exports = Vec::new();
        if desc.exports_len > 0 {
            if desc.exports_ptr.is_null() {
                return Err(PluginLoadError::new(
                    "host",
                    format!("native module '{}' has invalid export table", module_name),
                ));
            }
            // SAFETY: plugin-static export array validated entry-by-entry.
            let raw_exports = unsafe { std::slice::from_raw_parts(desc.exports_ptr, desc.exports_len) };
            let mut seen: HashSet<String> = HashSet::with_capacity(raw_exports.len());
            for export in raw_exports {
                let export_name = descriptor_text(export.name_ptr, export.name_len).map_err(|_| {
                    PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' has an export with invalid name bytes",
                            module_name
                        ),
                    )
                })?;
                if !is_valid_export_name(&export_name) {
                    return Err(PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' has invalid export name '{}'",
                            module_name, export_name
                        ),
                    ));
                }
                if !seen.insert(export_name.clone()) {
                    return Err(PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' has duplicate export '{}'",
                            module_name, export_name
                        ),
                    ));
                }
                match export.kind {
                    LV_EXPORT_FUNCTION => {
                        let Some(func) = export.func else {
                            return Err(PluginLoadError::new(
                                "host",
                                format!(
                                    "native module '{}' function export '{}' has no entry point",
                                    module_name, export_name
                                ),
                            ));
                        };
                        let arity = arity_from_abi(module_name, &export_name, export.arity)?;
                        exports.push(PluginExportDef {
                            name: export_name,
                            arity,
                            kind: PluginExportKind::Function(func),
                        });
                    }
                    LV_EXPORT_ASYNC_FUNCTION => {
                        let Some(func) = export.async_func else {
                            return Err(PluginLoadError::new(
                                "host",
                                format!(
                                    "native module '{}' async function export '{}' has no producer",
                                    module_name, export_name
                                ),
                            ));
                        };
                        let arity = arity_from_abi(module_name, &export_name, export.arity)?;
                        exports.push(PluginExportDef {
                            name: export_name,
                            arity,
                            kind: PluginExportKind::AsyncFunction(func),
                        });
                    }
                    LV_EXPORT_CONSTANT => {
                        let Some(maker) = export.make_constant else {
                            return Err(PluginLoadError::new(
                                "host",
                                format!(
                                    "native module '{}' constant export '{}' has no factory",
                                    module_name, export_name
                                ),
                            ));
                        };
                        exports.push(PluginExportDef {
                            name: export_name,
                            arity: Arity::Any,
                            kind: PluginExportKind::Constant(maker),
                        });
                    }
                    other => {
                        return Err(PluginLoadError::new(
                            "host",
                            format!(
                                "native module '{}' export '{}' has unsupported kind {}",
                                module_name, export_name, other
                            ),
                        ));
                    }
                }
            }
        }

        let mut host_type_defs: Vec<HostTypeDef> = Vec::new();
        if desc.host_types_len > 0 {
            if desc.host_types_ptr.is_null() {
                return Err(PluginLoadError::new(
                    "host",
                    format!("native module '{}' has invalid host type table", module_name),
                ));
            }
            // SAFETY: plugin-static host type array validated during copying.
            let raw_types =
                unsafe { std::slice::from_raw_parts(desc.host_types_ptr, desc.host_types_len) };
            let mut seen_ids = HashSet::new();
            let mut seen_names = HashSet::new();
            for raw in raw_types {
                let def = read_host_type_def(module_name, raw)?;
                if !seen_ids.insert(def.type_id) {
                    return Err(PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' declares duplicate host type id {}",
                            module_name, def.type_id
                        ),
                    ));
                }
                if !seen_names.insert(def.name.clone()) {
                    return Err(PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' declares duplicate host type '{}'",
                            module_name, def.name
                        ),
                    ));
                }
                host_type_defs.push(def);
            }
        }

        let inner = Arc::new(PluginModuleInner {
            module_id: next_module_id(),
            _library: library,
            name: module_name.to_string(),
            exports,
            host_types: OnceLock::new(),
        });
        let mut runtimes = Vec::with_capacity(host_type_defs.len());
        for def in &host_type_defs {
            let runtime = host::build_host_type_template(&inner, def).map_err(|e| {
                PluginLoadError::new(
                    "host",
                    format!(
                        "native module '{}' host type '{}': {}",
                        module_name, def.name, e.message()
                    ),
                )
            })?;
            runtimes.push(runtime);
        }
        let _ = inner.host_types.set(runtimes);
        guard.modules.insert(canonical, inner.clone());
        Ok(PluginModule { inner })
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn export_names(&self) -> Vec<String> {
        self.inner.exports.iter().map(|export| export.name.clone()).collect()
    }

    /// Materialize this module's exports once for one interpreter/isolate.
    pub fn instantiate(
        &self,
        host_ctx: &mut dyn HostContext,
    ) -> Result<Vec<PluginExport>, HostError> {
        let mut out = Vec::with_capacity(self.inner.exports.len());
        for export in &self.inner.exports {
            let qualified = format!("{}.{}", self.inner.name, export.name);
            match export.kind {
                PluginExportKind::Function(func) => {
                    let module: Arc<PluginModuleInner> = self.inner.clone();
                    let qualified_for_closure = qualified.clone();
                    let closure = NativeClosure::new(move |ctx, args| {
                        host::invoke_native_export(
                            func,
                            &qualified_for_closure,
                            module.clone(),
                            ctx,
                            args,
                        )
                    });
                    out.push(PluginExport::Function {
                        name: export.name.clone(),
                        arity: export.arity,
                        closure,
                    });
                }
                PluginExportKind::AsyncFunction(func) => {
                    let module: Arc<PluginModuleInner> = self.inner.clone();
                    let qualified_for_closure = qualified.clone();
                    let closure = NativeAsyncClosure::new(move |ctx, args| {
                        host::invoke_async_export(
                            func,
                            &qualified_for_closure,
                            module.clone(),
                            ctx,
                            args,
                        )
                    });
                    out.push(PluginExport::AsyncFunction {
                        name: export.name.clone(),
                        arity: export.arity,
                        closure,
                    });
                }
                PluginExportKind::Constant(maker) => {
                    let value =
                        host::invoke_const_export(maker, &qualified, self.inner.clone(), host_ctx)?;
                    out.push(PluginExport::Constant { name: export.name.clone(), value });
                }
            }
        }
        Ok(out)
    }
}
