//! Destination-side transfer resolvers: module/function/native rebinding for
//! module environment transfer, channel materialization, and isolate results.

use super::*;
use levitas_core::transfer::{EnumTypeKey, RecordTypeKey};
use levitas_core::value::{EnumTypeVal, RecordTypeVal};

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
    pub(crate) dest_interpreter_id: u64,
    /// Defining-module identity string -> this isolate's module id,
    /// resolved for snapshot functions sent by another isolate.
    pub(crate) identity_modules: HashMap<String, usize>,
    /// Destination module-environment bindings for capture-free named
    /// functions, keyed by (destination module id, name, proto id):
    /// materializing such a function returns this very value, so the
    /// received handle is identical to the destination's own binding.
    pub(crate) env_bound: HashMap<(usize, String, usize), Value>,
    pub(crate) native_exports: HashMap<String, HashMap<String, Value>>,
    pub(crate) record_types: HashMap<RecordTypeKey, Rc<RecordTypeVal>>,
    pub(crate) enum_types: HashMap<EnumTypeKey, Rc<EnumTypeVal>>,
}

impl ChannelTransferResolver {
    pub(crate) fn for_build(interpreter_id: u64) -> Self {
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

/// Destination-side resolver: rebinds snapshot identities to this
/// isolate's copied module environments and fresh native instances.
pub(crate) struct DestResolver<'a> {
    pub(crate) dest_interpreter_id: u64,
    pub(crate) module_map: HashMap<usize, usize>,
    pub(crate) env_bound: &'a HashSet<(usize, String, usize)>,
    pub(crate) native_exports: HashMap<String, HashMap<String, Value>>,
    pub(crate) canonical: RefCell<HashMap<(usize, String, usize), Value>>,
}

impl TransferResolver for DestResolver<'_> {
    fn resolve_named_module_function(
        &self,
        identity: &VmFunctionIdentity,
        captures: &[Option<Value>],
    ) -> Result<Option<Value>, HostError> {
        let Some(name) = &identity.name else {
            return Ok(None);
        };
        // Only true module-environment bindings resolve through the
        // copied environment. They are top-level functions: created
        // once by the module body with no captures. Any other named
        // function (a closure stored in a global, an inner function)
        // falls through to capture-based rebinding below.
        if !captures.is_empty()
            || !self.env_bound.contains(&(identity.module_id, name.clone(), identity.proto_id))
        {
            return Ok(None);
        }
        let dest_module = self.module_map.get(&identity.module_id).copied().ok_or_else(|| {
            HostError::host("transfer snapshot function refers to a module outside the transfer graph")
        })?;
        let key = (dest_module, name.clone(), identity.proto_id);
        if let Some(existing) = self.canonical.borrow().get(&key) {
            return Ok(Some(existing.clone()));
        }
        let value = Value::VmFunction(Rc::new(VmFunctionVal {
            name: Some(Rc::from(name.as_str())),
            proto_id: identity.proto_id,
            captures: Captures::Empty,
            module_id: dest_module,
            module_identity: identity.module_identity.as_ref().map(|identity| Rc::from(identity.as_str())),
            interpreter_id: self.dest_interpreter_id,
        }));
        self.canonical.borrow_mut().insert(key, value.clone());
        Ok(Some(value))
    }

    fn resolve_vm_function(
        &self,
        identity: &VmFunctionIdentity,
        captures: Vec<Option<Value>>,
    ) -> Result<Value, HostError> {
        let dest_module = self.module_map.get(&identity.module_id).copied().ok_or_else(|| {
            HostError::host("transfer snapshot function refers to a module outside the transfer graph")
        })?;
        Ok(Value::VmFunction(Rc::new(VmFunctionVal {
            name: identity.name.as_ref().map(|name| Rc::from(name.as_str())),
            proto_id: identity.proto_id,
            captures: Captures::from(captures),
            module_id: dest_module,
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
    // Builtins rebound by name (core default), record/enum types fresh
    // per snapshot type node (core default, memoized by the
    // materializer), host values rejected at build time (core default).
}

// ---- reachable-closure computation -------------------------------------------
