//! Dynamic native plugin resolution and materialization (SPEC 10.8).
//!
//! Resolution order for a non-`std` single-identifier module name is:
//! native registry (handled by the caller), project source mapping (handled
//! by the caller), then enabled plugin search directories in order. Relative
//! search directories are resolved against the project root; absolute ones
//! are used as supplied.

use super::ModuleEnv;
use crate::interpreter::Interpreter;
use levitas_core::host::{HostError, NativeFnVal};
use levitas_core::Value;
use levitas_plugin_loader::{PluginExport, PluginModule, library_filename};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

impl super::ModuleLoader {
    /// Resolve a candidate plugin library path for `dotted` in the enabled
    /// search directories, using `root` as the project root for relative
    /// directory entries. Returns the first existing library file.
    pub(in crate::interpreter) fn resolve_plugin_path(&self, dotted: &str, root: &Path) -> Option<PathBuf> {
        if !self.dynamic_plugins {
            return None;
        }
        if dotted.is_empty() || dotted.contains('.') || dotted == "std" {
            return None;
        }
        let filename = library_filename(dotted);
        if filename.is_empty() {
            return None;
        }
        for dir in &self.plugin_search_dirs {
            let base = if dir.is_absolute() { dir.clone() } else { root.join(dir) };
            let candidate = base.join(&filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
}

impl Interpreter {
    /// Open, validate, and materialize one dynamic plugin module for this
    /// interpreter/isolate. Failure leaves no module environment or cache
    /// entry behind; the library remains process-resident if it loaded.
    pub(in crate::interpreter) fn materialize_dynamic_plugin(
        &mut self,
        dotted: &str,
        path: &Path,
    ) -> Result<usize, HostError> {
        let plugin = PluginModule::load(path, dotted)
            .map_err(|e| HostError::new(e.kind(), e.message()))?;
        // Read the host-context borrow only while instantiating constants and
        // building closures; drop it before mutating module loader state.
        let instantiated = {
            let mut ctx = self.host_context(0);
            plugin.instantiate(&mut ctx)?
        };
        let mut exports: HashMap<String, Value> = HashMap::new();
        for export in instantiated {
            match export {
                PluginExport::Function { name, arity, closure } => {
                    let value = Value::NativeFunction(Rc::new(NativeFnVal::new_sync_closure(
                        dotted.to_string(),
                        name.clone(),
                        arity,
                        closure,
                        self.id,
                    )));
                    exports.insert(name, value);
                }
                PluginExport::AsyncFunction { name, arity, closure } => {
                    let value = Value::NativeFunction(Rc::new(NativeFnVal::new_async_closure(
                        dotted.to_string(),
                        name.clone(),
                        arity,
                        closure,
                        self.id,
                    )));
                    exports.insert(name, value);
                }
                PluginExport::Constant { name, value } => {
                    exports.insert(name, value);
                }
            }
        }
        let export_values: Vec<Value> = exports.values().cloned().collect();
        for value in &export_values {
            self.register_cells_deep(value);
        }
        let identity = format!("native:{}", dotted);
        let id = self.loader.modules.len();
        let mut env = ModuleEnv::new(dotted.to_string(), Rc::from(identity.as_str()), None);
        env.exports = exports
            .into_iter()
            .filter(|(name, _)| !name.starts_with('_'))
            .collect();
        env.initialized = true;
        self.loader.modules.push(env);
        self.loader.module_cache.insert(identity, id);
        Ok(id)
    }
}
