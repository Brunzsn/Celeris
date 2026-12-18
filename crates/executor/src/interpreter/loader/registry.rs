//! Module environment/registry state owned by the module loader.

use levitas_core::value::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

pub(in crate::interpreter) struct ModuleEnv {
    pub(in crate::interpreter) display: String,
    /// Interned once per module environment so every closure defined
    /// in this module clones an Rc bump for VmFunctionVal.module_identity
    /// instead of a fresh String (#99). Module cache keys and transfer
    /// snapshots still carry plain String copies.
    pub(in crate::interpreter) identity: Rc<str>,
    #[allow(dead_code)]
    pub(in crate::interpreter) canonical: Option<PathBuf>,
    /// Module-owned global storage (SPEC §13.4): each statically known global
    /// has a fixed slot; None means declared but not yet assigned.
    pub(in crate::interpreter) global_names: Vec<String>,
    pub(in crate::interpreter) global_index: HashMap<String, usize>,
    pub(in crate::interpreter) global_slots: Vec<Option<Value>>,
    pub(in crate::interpreter) imports: HashMap<String, Value>,
    /// Symbolic import wiring (SPEC 10.7 module-environment transfer):
    /// binding name -> (dependency module id, exported name for
    /// `from ... import` bindings, `None` for namespace imports). The
    /// `imports` values alone cannot identify the dependency of a
    /// plain-data `from` import, so transfer rebuilds bindings from
    /// this map by module/export identity instead of copying values.
    pub(in crate::interpreter) import_sources: HashMap<String, (usize, Option<String>)>,
    pub(in crate::interpreter) exports: HashMap<String, Value>,
    pub(in crate::interpreter) initialized: bool,
}

impl ModuleEnv {
    pub(in crate::interpreter) fn new(display: String, identity: Rc<str>, canonical: Option<PathBuf>) -> Self {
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
    pub(in crate::interpreter) fn ensure_global_slot(&mut self, name: &str) -> u16 {
        if let Some(idx) = self.global_index.get(name) {
            return *idx as u16;
        }
        let idx = self.global_names.len();
        self.global_names.push(name.to_string());
        self.global_index.insert(name.to_string(), idx);
        self.global_slots.push(None);
        idx as u16
    }
    pub(in crate::interpreter) fn global_get(&self, name: &str) -> Option<&Value> {
        let idx = *self.global_index.get(name)?;
        self.global_slots.get(idx).and_then(|v| v.as_ref())
    }
    pub(in crate::interpreter) fn global_contains(&self, name: &str) -> bool {
        self.global_get(name).is_some()
    }
    pub(in crate::interpreter) fn globals_clear(&mut self) {
        self.global_names.clear();
        self.global_index.clear();
        self.global_slots.clear();
    }
}

