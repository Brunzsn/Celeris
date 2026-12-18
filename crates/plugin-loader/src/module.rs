//! Plugin library loading, descriptor validation, and per-interpreter
//! export instantiation (SPEC 10.8).

use crate::host::{self, HOST_API};
use crate::platform::Library;
use levitas_abi::*;
use levitas_core::host::{Arity, HostContext, HostError, NativeClosure};
use levitas_core::host::{is_valid_export_name};
use levitas_core::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Error returned while opening or validating a dynamic plugin library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoadError {
    kind: &'static str,
    message: String,
}

impl PluginLoadError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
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
/// Cargo's default `cdylib` output names (SPEC 10.8).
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
    Constant {
        name: String,
        value: Value,
    },
}

#[derive(Clone, Copy)]
enum PluginExportKind {
    Function(LvNativeFn),
    Constant(LvConstFn),
}

struct PluginExportDef {
    name: String,
    arity: Arity,
    kind: PluginExportKind,
}

struct PluginModuleInner {
    /// Keeps the OS library handle logically alive; handles are never closed
    /// in this implementation, and the registry keeps every module Arc alive
    /// for process lifetime.
    _library: Arc<Library>,
    name: String,
    exports: Vec<PluginExportDef>,
}

/// A loaded, validated plugin module description. Cheap to clone; the
/// underlying library is loaded once per canonical path and stays resident.
#[derive(Clone)]
pub struct PluginModule {
    inner: Arc<PluginModuleInner>,
}

impl std::fmt::Debug for PluginModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginModule")
            .field("name", &self.inner.name)
            .field("exports", &self.inner.exports.iter().map(|e| e.name.as_str()).collect::<Vec<_>>())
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

unsafe fn slice_from_raw<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        // SAFETY: descriptor slices come from the loaded plugin's static
        // metadata and are checked non-null before this helper is called.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

fn descriptor_text(ptr: *const u8, len: usize) -> Result<&'static str, ()> {
    if len > 0 && ptr.is_null() {
        return Err(());
    }
    // SAFETY: length checked; descriptor memory is plugin-static and valid
    // while the library remains loaded (process lifetime).
    let bytes = unsafe { slice_from_raw(ptr, len) };
    std::str::from_utf8(bytes).map_err(|_| ())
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

impl PluginModule {
    /// Load and validate a plugin shared library for `module_name`.
    ///
    /// The library is opened once per canonical path and kept resident for
    /// process lifetime; the entry symbol [`LV_PLUGIN_ENTRY_SYMBOL`] is
    /// called once with the static [`LvHostApi`] table. All ABI, descriptor,
    /// module-name, export-name, arity, and duplicate-export validation
    /// happens here, before any script code runs.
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
        // signature LvEntryFn (SPEC 10.8 ABI v1). Host and plugin must agree
        // on the versioned ABI; descriptor/table checks follow immediately.
        let entry: LvEntryFn = unsafe { std::mem::transmute::<*mut core::ffi::c_void, LvEntryFn>(symbol) };

        // SAFETY: zeroed is a valid initial state for the raw C descriptor
        // fields (null pointers/zero lengths/zero version). The plugin entry
        // fills it before returning LV_OK.
        let mut desc: LvModuleDesc = unsafe { std::mem::zeroed() };
        // SAFETY: HOST_API is a static table valid for process lifetime.
        let status = entry(&HOST_API as *const LvHostApi, &mut desc);
        if status != LV_OK {
            if status == LV_ERR_ABI {
                let plugin_abi = if desc.abi_version != 0 { desc.abi_version } else { 0 };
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
            // SAFETY: the plugin descriptor supplies a static array of
            // exports_len descriptors; plugin metadata is trusted native
            // code and validated below.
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
                if !is_valid_export_name(export_name) {
                    return Err(PluginLoadError::new(
                        "host",
                        format!(
                            "native module '{}' has invalid export name '{}'",
                            module_name, export_name
                        ),
                    ));
                }
                if !seen.insert(export_name.to_string()) {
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
                        let arity = arity_from_abi(module_name, export_name, export.arity)?;
                        exports.push(PluginExportDef {
                            name: export_name.to_string(),
                            arity,
                            kind: PluginExportKind::Function(func),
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
                            name: export_name.to_string(),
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

        let inner = Arc::new(PluginModuleInner {
            _library: library,
            name: module_name.to_string(),
            exports,
        });
        guard.modules.insert(canonical, inner.clone());
        Ok(PluginModule { inner })
    }

    /// Module name declared by the plugin descriptor.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Export names in descriptor order (for diagnostics/tests).
    pub fn export_names(&self) -> Vec<String> {
        self.inner.exports.iter().map(|export| export.name.clone()).collect()
    }

    /// Materialize this module's exports once for one interpreter/isolate.
    /// Function exports become closure-backed native values; constant
    /// factories are called with `host_ctx` to create their per-interpreter
    /// value.
    pub fn instantiate(&self, host_ctx: &mut dyn HostContext) -> Result<Vec<PluginExport>, HostError> {
        let mut out = Vec::with_capacity(self.inner.exports.len());
        for export in &self.inner.exports {
            let qualified = format!("{}.{}", self.inner.name, export.name);
            match export.kind {
                PluginExportKind::Function(func) => {
                    let qualified_for_closure = qualified.clone();
                    let closure = host::make_native_closure(move |ctx, args| {
                        host::invoke_native_export(func, &qualified_for_closure, ctx, args)
                    });
                    out.push(PluginExport::Function {
                        name: export.name.clone(),
                        arity: export.arity,
                        closure,
                    });
                }
                PluginExportKind::Constant(maker) => {
                    let value = host::invoke_const_export(maker, &qualified, host_ctx)?;
                    out.push(PluginExport::Constant { name: export.name.clone(), value });
                }
            }
        }
        Ok(out)
    }
}
