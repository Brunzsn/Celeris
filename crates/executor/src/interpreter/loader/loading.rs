//! Module graph loading, import declaration handling, and REPL import
//! preparation. Graph loading stays on `Interpreter` because lazy native
//! module initialization must call the interpreter's host context; all module
//! state itself is owned by `ModuleLoader`.

use super::paths::{canonical_identity, mapped_module_path};
use super::registry::ModuleEnv;
use crate::interpreter::{host_err, Interpreter};
use levitas_analysis::bindings::collect_block_bindings;
use levitas_core::error::{err_kind, IResult};
use levitas_core::host::{validate_exports, NativeExport, NativeFnVal};
use levitas_core::value::Value;
use levitas_syntax::ast::{Stmt, StmtKind};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

#[derive(Clone)]
pub(in crate::interpreter) enum ImportKind {
    Import { binding: String },
    From { items: Vec<(String, String)> },
}

#[derive(Clone)]
pub(in crate::interpreter) struct ImportDeclInfo {
    pub(in crate::interpreter) dotted: String,
    pub(in crate::interpreter) kind: ImportKind,
    pub(in crate::interpreter) dep_id: Option<usize>,
}

impl ImportDeclInfo {
    pub(in crate::interpreter) fn bindings(&self) -> Vec<String> {
        match &self.kind {
            ImportKind::Import { binding } => vec![binding.clone()],
            ImportKind::From { items } => items.iter().map(|(_, b)| b.clone()).collect(),
        }
    }
}

#[derive(Clone)]
pub(in crate::interpreter) struct LoadedModule {
    pub(in crate::interpreter) id: usize,
    pub(in crate::interpreter) stmts: Vec<Stmt>,
    pub(in crate::interpreter) decls: Vec<ImportDeclInfo>,
}

/// Build the `id -> position` index for a loaded-module table once, so
/// init planning/progress look modules up in O(1) instead of scanning
/// the Vec per module. First entry wins for a duplicate id, matching
/// the previous linear search for the first matching id; the Vec
/// itself is retained for load-order iteration.
pub(in crate::interpreter) fn loaded_module_index(loaded: &[LoadedModule]) -> HashMap<usize, usize> {
    let mut by_id = HashMap::with_capacity(loaded.len());
    for (pos, lm) in loaded.iter().enumerate() {
        by_id.entry(lm.id).or_insert(pos);
    }
    by_id
}

#[allow(dead_code)]
pub(in crate::interpreter) struct LoadFrame {
    pub(in crate::interpreter) id: usize,
    pub(in crate::interpreter) identity: String,
    pub(in crate::interpreter) display: String,
}

/// In-progress module load chain (`load_module_graph` recursion) with an
/// identity -> stack-position index for O(1) cycle checks. The Vec keeps
/// load order for cycle messages; the map mirrors it (identities on the
/// stack are unique: a repeat is reported as a cycle before it is pushed).
pub(in crate::interpreter) struct LoadStack {
    pub(in crate::interpreter) frames: Vec<LoadFrame>,
    pub(in crate::interpreter) pos_by_identity: HashMap<String, usize>,
}

impl LoadStack {
    pub(in crate::interpreter) fn new() -> Self {
        Self { frames: Vec::new(), pos_by_identity: HashMap::new() }
    }

    pub(in crate::interpreter) fn with_root(frame: LoadFrame) -> Self {
        let mut stack = Self::new();
        stack.push(frame);
        stack
    }

    pub(in crate::interpreter) fn push(&mut self, frame: LoadFrame) {
        let pos = self.frames.len();
        self.pos_by_identity.insert(frame.identity.clone(), pos);
        self.frames.push(frame);
    }

    pub(in crate::interpreter) fn pop(&mut self) {
        if let Some(frame) = self.frames.pop() {
            self.pos_by_identity.remove(&frame.identity);
        }
    }

    pub(in crate::interpreter) fn position(&self, identity: &str) -> Option<usize> {
        self.pos_by_identity.get(identity).copied()
    }
}


pub(in crate::interpreter) fn extract_import_decls(stmts: &[Stmt]) -> Vec<ImportDeclInfo> {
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
pub(in crate::interpreter) fn validate_import_decls(stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<()> {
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

impl Interpreter {
    pub(in crate::interpreter) fn load_module_graph(&mut self, loaded: &mut Vec<LoadedModule>, stack: &mut LoadStack, dotted: &str, root: &Path) -> IResult<usize> {
        let segments: Vec<&str> = dotted.split('.').collect();
        let is_native_name = segments.first() == Some(&"std") || self.loader.native_modules.contains_key(dotted);
        if is_native_name {
            let identity = format!("native:{}", dotted);
            if let Some(pos) = stack.position(&identity) {
                let mut names: Vec<String> = stack.frames[pos..].iter().map(|f| f.display.clone()).collect();
                names.push(stack.frames[pos].display.clone());
                return Err(err_kind(0, "value", format!("circular import: {}", names.join(" -> "))));
            }
            if let Some(id) = self.loader.module_cache.get(&identity) { return Ok(*id); }
            let mapped = mapped_module_path(root, &segments);
            let Some(module) = self.loader.native_modules.get(dotted).cloned() else {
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
            let id = self.loader.modules.len();
            let mut env = ModuleEnv::new(dotted.to_string(), Rc::from(identity.as_str()), None);
            env.imports = HashMap::new();
            env.exports = exports.into_iter().filter(|(name, _)| !name.starts_with('_')).collect();
            env.initialized = true;
            self.loader.modules.push(env);
            loaded.push(LoadedModule { id, stmts: Vec::new(), decls: Vec::new() });
            self.loader.module_cache.insert(identity, id);
            return Ok(id);
        }
        let mapped = mapped_module_path(root, &segments);
        let canonical = match std::fs::canonicalize(&mapped) {
            Ok(p) => p,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound || !mapped.exists() {
                    // Dynamic plugin fallback (SPEC 10.8): single-identifier
                    // non-std module names probe enabled plugin search dirs
                    // only after the source mapping finds no file.
                    if segments.len() == 1 && dotted != "std" {
                        let plugin_identity = format!("native:{}", dotted);
                        if let Some(id) = self.loader.module_cache.get(&plugin_identity) {
                            return Ok(*id);
                        }
                        if let Some(path) = self.loader.resolve_plugin_path(dotted, root) {
                            let id = self.materialize_dynamic_plugin(dotted, &path).map_err(|e| host_err(0, &e))?;
                            loaded.push(LoadedModule { id, stmts: Vec::new(), decls: Vec::new() });
                            return Ok(id);
                        }
                    }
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
        if let Some(id) = self.loader.module_cache.get(&identity) { return Ok(*id); }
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
        let id = self.loader.modules.len();
        self.loader.modules.push(ModuleEnv::new(dotted.to_string(), Rc::from(identity.as_str()), Some(canonical.clone())));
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
        self.loader.module_cache.insert(identity, id);
        Ok(id)
    }

    pub(in crate::interpreter) fn prepare_repl_imports(&mut self, stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<(Vec<LoadedModule>, Vec<ImportDeclInfo>)> {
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

    pub(in crate::interpreter) fn prepare_repl_imports_inner(&mut self, decls: &[ImportDeclInfo], loaded: &mut Vec<LoadedModule>, resolved: &mut Vec<ImportDeclInfo>) -> IResult<()> {
        let root = self.loader.project_root.clone();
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
            if self.loader.modules[0].imports.contains_key(&binding) {
                return Err(err_kind(0, "value", format!("duplicate import binding '{}'", binding)));
            }
            if self.loader.modules[0].global_contains(&binding) {
                return Err(err_kind(0, "value", format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
        // Initialization itself runs as root-task steps in vm_run_repl,
        // so a dependency top-level await suspends the root task
        // instead of recursing through Rust module loading (SPEC 6.7).
        Ok(())
    }
}
