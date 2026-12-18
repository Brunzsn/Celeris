//! Native function value types, exports, validation, and native module descriptors.

use super::*;

pub type NativeFn = fn(&mut dyn HostContext, &[Value]) -> NativeResult;

pub type NativeInitFn = fn(&mut dyn HostContext) -> Result<Vec<NativeExport>, HostError>;

#[derive(Debug)]
pub struct NativeFnVal {
    pub module: String,
    pub name: String,
    pub arity: Arity,
    /// Synchronous producer. For async values this is a stub that
    /// always errors: the real producer is `async_func` and must be
    /// invoked by the async bridge at task start, never here.
    pub func: NativeFn,
    /// Async producer, present exactly for async native values
    /// (SPEC 10.6). `None` for ordinary synchronous functions.
    pub async_func: Option<AsyncNativeFn>,
    pub interpreter_id: u64,
}

impl NativeFnVal {
    pub fn new_sync(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        func: NativeFn,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal { module: module.into(), name: name.into(), arity, func, async_func: None, interpreter_id }
    }
    pub fn new_async(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        func: AsyncNativeFn,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal {
            module: module.into(),
            name: name.into(),
            arity,
            func: async_native_not_wired,
            async_func: Some(func),
            interpreter_id,
        }
    }
    /// Start this async native value (SPEC 10.6 bridge entry, invoked
    /// at task start): arity is checked here, then the
    /// producer runs — at task start, never at call-site evaluation.
    /// Synchronous values are rejected; use `func` for those.
    pub fn start_async(
        &self,
        ctx: &mut dyn HostContext,
        args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        self.arity.check(&self.name, args.len())?;
        match self.async_func {
            Some(f) => f(ctx, args),
            None => Err(HostError::host(format!(
                "native function {} is not async; use its synchronous producer",
                self.qualified_name()
            ))),
        }
    }
    pub fn is_async(&self) -> bool {
        self.async_func.is_some()
    }
    pub fn is_sync(&self) -> bool {
        self.async_func.is_none()
    }
    pub fn qualified_name(&self) -> String { format!("{}.{}", self.module, self.name) }
    pub fn display(&self) -> String { format!("<native {}>", self.qualified_name()) }
}

#[derive(Debug, Clone)]
pub enum NativeExport {
    Function { name: String, arity: Arity, func: NativeFn },
    /// Async native callable (SPEC 10.6): calling it returns an
    /// unstarted lazy task; `func` is its producer, invoked by the
    /// bridge at task start after arity validation.
    AsyncFunction { name: String, arity: Arity, func: AsyncNativeFn },
    Constant { name: String, value: Value },
}

impl NativeExport {
    pub fn function(name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        NativeExport::Function { name: name.into(), arity, func }
    }
    pub fn async_function(name: impl Into<String>, arity: Arity, func: AsyncNativeFn) -> Self {
        NativeExport::AsyncFunction { name: name.into(), arity, func }
    }
    pub fn constant(name: impl Into<String>, value: Value) -> Self {
        NativeExport::Constant { name: name.into(), value }
    }
    pub fn name(&self) -> &str {
        match self {
            NativeExport::Function { name, .. } => name,
            NativeExport::AsyncFunction { name, .. } => name,
            NativeExport::Constant { name, .. } => name,
        }
    }
    pub fn is_async(&self) -> bool {
        matches!(self, NativeExport::AsyncFunction { .. })
    }
    pub fn is_function(&self) -> bool {
        matches!(self, NativeExport::Function { .. } | NativeExport::AsyncFunction { .. })
    }
    /// Declared arity for function exports (sync or async); `None`
    /// for constants.
    pub fn arity(&self) -> Option<Arity> {
        match self {
            NativeExport::Function { arity, .. } => Some(*arity),
            NativeExport::AsyncFunction { arity, .. } => Some(*arity),
            NativeExport::Constant { .. } => None,
        }
    }
}

pub fn validate_exports(module_name: &str, exports: &[NativeExport]) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for export in exports {
        let name = export.name();
        if !is_valid_export_name(name) {
            return Err(format!("invalid export name '{}' in native module '{}'", name, module_name));
        }
        if !seen.insert(name) {
            return Err(format!("duplicate export '{}' in native module '{}'", name, module_name));
        }
        if let Some(arity) = export.arity() {
            arity.validate().map_err(|e| format!("invalid arity for export '{}' in native module '{}': {}", name, module_name, e.message()))?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct NativeModule {
    name: String,
    exports: Vec<NativeExport>,
    host_types: Vec<Rc<HostDescriptor>>,
    init: Option<NativeInitFn>,
}

impl std::fmt::Debug for NativeModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeModule")
            .field("name", &self.name)
            .field("exports", &self.exports.iter().map(|e| e.name()).collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl NativeModule {
    pub fn new(name: impl Into<String>) -> Self {
        NativeModule { name: name.into(), exports: Vec::new(), host_types: Vec::new(), init: None }
    }
    pub fn function(mut self, name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        self.exports.push(NativeExport::function(name, arity, func));
        self
    }
    /// Declare an async native function export (SPEC 10.6): the
    /// materialized value is an ordinary native function value;
    /// calling it (through the executor bridge) returns an
    /// unstarted lazy task whose start runs `func` as the producer.
    pub fn async_function(mut self, name: impl Into<String>, arity: Arity, func: AsyncNativeFn) -> Self {
        self.exports.push(NativeExport::async_function(name, arity, func));
        self
    }
    pub fn constant(mut self, name: impl Into<String>, value: Value) -> Self {
        self.exports.push(NativeExport::constant(name, value));
        self
    }
    pub fn export(mut self, export: NativeExport) -> Self {
        self.exports.push(export);
        self
    }
    pub fn host_type(mut self, descriptor: Rc<HostDescriptor>) -> Self {
        self.host_types.push(descriptor);
        self
    }
    pub fn init(mut self, hook: NativeInitFn) -> Self {
        self.init = Some(hook);
        self
    }
    pub fn name(&self) -> &str { &self.name }
    pub fn exports(&self) -> &[NativeExport] { &self.exports }
    pub fn host_types(&self) -> &[Rc<HostDescriptor>] { &self.host_types }
    pub fn init_hook(&self) -> Option<NativeInitFn> { self.init }
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_dotted_name(&self.name) {
            return Err(format!(
                "invalid native module name '{}': expected a dotted name made of identifiers",
                self.name
            ));
        }
        validate_exports(&self.name, &self.exports)?;
        for desc in &self.host_types {
            desc.validate()?;
        }
        Ok(())
    }
    pub fn build(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}
