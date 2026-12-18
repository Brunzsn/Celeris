//! Module loader subsystem: owns module environments, the module cache,
//! native-module descriptors, project-root configuration, imports/exports, and
//! module path mapping.

mod loading;
mod paths;
mod plugins;
mod registry;

pub(in crate::interpreter) use loading::{
    extract_import_decls, loaded_module_index, validate_import_decls, ImportDeclInfo, ImportKind,
    LoadFrame, LoadStack, LoadedModule,
};
pub(in crate::interpreter) use paths::{
    absolutize_path, canonical_identity, find_project_root_from, strip_verbatim_prefix,
};
pub(in crate::interpreter) use registry::ModuleEnv;

use levitas_core::error::{err_kind, IResult};
use levitas_core::host::NativeModule;
use levitas_core::value::ModuleVal;
use levitas_core::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(in crate::interpreter) struct ModuleLoader {
    pub(in crate::interpreter) modules: Vec<ModuleEnv>,
    pub(in crate::interpreter) module_cache: HashMap<String, usize>,
    pub(in crate::interpreter) native_modules: HashMap<String, NativeModule>,
    pub(in crate::interpreter) project_root: PathBuf,
    pub(in crate::interpreter) project_root_override: Option<PathBuf>,
    /// Whether dynamic native plugin resolution is enabled (SPEC 10.8).
    /// Disabled by default for embedded interpreters; the CLI opts in.
    pub(in crate::interpreter) dynamic_plugins: bool,
    /// Ordered plugin search directories. Relative entries resolve against
    /// the active project root; absolute entries are used as supplied.
    pub(in crate::interpreter) plugin_search_dirs: Vec<PathBuf>,
}

impl ModuleLoader {
    pub(in crate::interpreter) fn new() -> Self {
        let root = ModuleEnv::new("main".to_string(), Rc::from("repl:root"), None);
        ModuleLoader {
            modules: vec![root],
            module_cache: HashMap::new(),
            native_modules: HashMap::new(),
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_root_override: None,
            dynamic_plugins: false,
            plugin_search_dirs: Vec::new(),
        }
    }

    pub(in crate::interpreter) fn set_dynamic_plugin_loading(&mut self, enabled: bool) {
        self.dynamic_plugins = enabled;
    }

    pub(in crate::interpreter) fn set_plugin_search_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.plugin_search_dirs = dirs;
    }

    pub(in crate::interpreter) fn add_plugin_search_dir(&mut self, dir: PathBuf) {
        self.plugin_search_dirs.push(dir);
    }

    pub(in crate::interpreter) fn set_project_root(&mut self, root: PathBuf) {
        let root = absolutize_path(&root);
        self.project_root_override = Some(root.clone());
        self.project_root = root;
    }

    pub(in crate::interpreter) fn set_project_root_override(&mut self, root: Option<PathBuf>) {
        if let Some(root) = root { self.set_project_root(root); }
    }

    pub(in crate::interpreter) fn project_root(&self) -> &Path { &self.project_root }

    /// Register a native module descriptor (SPEC 10.2/10.6). Registration
    /// only records the descriptor: no namespace is allocated and no
    /// module code runs until first import. Rejected for the reserved
    /// `std` namespace, duplicate module names, and structurally invalid
    /// descriptors (bad names, duplicate exports, bad arities).
    pub(in crate::interpreter) fn register_native_module(&mut self, module: NativeModule) -> Result<(), String> {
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

    /// Resolve a defining module's stable identity string to this
    /// isolate's module id (SPEC 10.7 symbolic module rebinding). A
    /// loaded/copied module's identity is preserved across the spawn
    /// tree, so functions sent over channels rebind by module identity
    /// without any per-spawn interpreter-id alias registry. The
    /// module cache is consulted first (it points at the copied
    /// module when the fresh child root shares the entry identity);
    /// otherwise module 0 is preferred only when no non-root module
    /// shares the identity.
    pub(in crate::interpreter) fn resolve_module_identity(&self, identity: &str) -> Option<usize> {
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
    pub(in crate::interpreter) fn env_bound_function(&self, module_id: usize, name: &str, proto_id: usize) -> Option<Value> {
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

    /// Register a bundled native module descriptor (SPEC 10.5/10.6). This is
    /// the internal counterpart of register_native_module for the
    /// reserved std.* namespace: embedder-registered modules are rejected
    /// there, bundled ones are accepted here. Registration only records
    /// the descriptor; the module materializes lazily, once, on first
    /// import (see load_module_graph).
    pub(in crate::interpreter) fn register_bundled_module(&mut self, module: NativeModule) -> Result<(), String> {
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
    pub(in crate::interpreter) fn register_bundled_modules(&mut self) -> Result<(), String> {
        for module in levitas_stdlib::bundled_modules() {
            self.register_bundled_module(module)?;
        }
        Ok(())
    }

    pub(in crate::interpreter) fn module_export_value(&self, mv: &ModuleVal, name: &str, line: usize, interpreter_id: u64) -> IResult<Value> {
        if mv.interpreter_id != interpreter_id {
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

    pub(in crate::interpreter) fn namespace_value(&self, module_id: usize, interpreter_id: u64) -> Value {
        let env = &self.modules[module_id];
        Value::Module(Rc::new(ModuleVal {
            id: module_id,
            display: env.display.clone(),
            identity: env.identity.to_string(),
            interpreter_id: interpreter_id,
        }))
    }

    pub(in crate::interpreter) fn freeze_exports(&mut self, module_id: usize) {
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

    pub(in crate::interpreter) fn bind_import_decl(&mut self, importer_id: usize, decl: &ImportDeclInfo, interpreter_id: u64) -> IResult<()> {
        let dep_id = decl.dep_id.ok_or_else(|| err_kind(0, "value", "internal error: unresolved import"))?;
        match &decl.kind {
            ImportKind::Import { binding } => {
                let value = self.namespace_value(dep_id, interpreter_id);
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

    /// Drop cache entries for modules among `candidate_ids` that never
    /// finished initializing, in one pass over the cache: build the
    /// failed-id set once instead of scanning the whole cache per
    /// failed module. Root module 0 is never evicted (the VM REPL
    /// guards already skip it; load-path callers never pass it).
    /// Final cache contents are identical to the per-id scans.
    pub(in crate::interpreter) fn evict_uninitialized_from_module_cache(&mut self, candidate_ids: &[usize]) {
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
}
