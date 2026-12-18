//! Native function value types, exports, validation, and native module descriptors.

use super::*;

pub type NativeFn = fn(&mut dyn HostContext, &[Value]) -> NativeResult;

pub type NativeInitFn = fn(&mut dyn HostContext) -> Result<Vec<NativeExport>, HostError>;

/// Owned Rust callable for a dynamically loaded native export (SPEC
/// 10.8): captures the plugin export binding while presenting the same
/// `HostContext`/`Value` call contract as a static `NativeFn`. Closures
/// are per-interpreter values; isolate transfer rebinds them by
/// module/export identity to fresh destination instances.
#[derive(Clone)]
pub struct NativeClosure(Rc<dyn Fn(&mut dyn HostContext, &[Value]) -> NativeResult>);

impl NativeClosure {
    pub fn new<F>(func: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &[Value]) -> NativeResult + 'static,
    {
        NativeClosure(Rc::new(func))
    }
    pub fn call(&self, ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
        (self.0)(ctx, args)
    }
}

impl std::fmt::Debug for NativeClosure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeClosure(..)")
    }
}

/// Owned async producer for a dynamically loaded native export or host
/// type method (SPEC 10.8): runs at lazy-task start and returns either an
/// immediate result or a pending host operation.
#[derive(Clone)]
pub struct NativeAsyncClosure(
    Rc<dyn Fn(&mut dyn HostContext, &[Value]) -> Result<AsyncNativeStart, HostError>>,
);

impl NativeAsyncClosure {
    pub fn new<F>(func: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &[Value]) -> Result<AsyncNativeStart, HostError> + 'static,
    {
        NativeAsyncClosure(Rc::new(func))
    }
    pub fn call(
        &self,
        ctx: &mut dyn HostContext,
        args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        (self.0)(ctx, args)
    }
}

impl std::fmt::Debug for NativeAsyncClosure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeAsyncClosure(..)")
    }
}

fn closure_not_available(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Err(HostError::host(
        "dynamic native closure was materialized without its defining module",
    ))
}

#[derive(Debug)]
pub struct NativeFnVal {
    pub module: String,
    pub name: String,
    pub arity: Arity,
    /// Synchronous producer. For async values, or for closure-backed
    /// dynamic exports, this is a stub: use `call` / `async_func`.
    pub func: NativeFn,
    /// Closure implementation for dynamically loaded plugin exports
    /// (SPEC 10.8). `None` for ordinary static native functions.
    pub closure: Option<NativeClosure>,
    /// Async producer, present exactly for async native values
    /// (SPEC 10.6). `None` for ordinary synchronous functions or
    /// closure-backed async exports.
    pub async_func: Option<AsyncNativeFn>,
    /// Closure-backed async producer for dynamically loaded plugin exports
    /// (SPEC 10.8). `None` for static native functions.
    pub async_closure: Option<NativeAsyncClosure>,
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
        NativeFnVal {
            module: module.into(),
            name: name.into(),
            arity,
            func,
            closure: None,
            async_func: None,
            async_closure: None,
            interpreter_id,
        }
    }
    /// Synchronous native function backed by an owned closure (SPEC
    /// 10.8 dynamic plugin exports).
    pub fn new_sync_closure(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        closure: NativeClosure,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal {
            module: module.into(),
            name: name.into(),
            arity,
            func: closure_not_available,
            closure: Some(closure),
            async_func: None,
            async_closure: None,
            interpreter_id,
        }
    }
    /// Invoke this synchronous native value: closure-backed exports use
    /// their owned binding, static exports use the function pointer.
    pub fn call(&self, ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
        match &self.closure {
            Some(closure) => closure.call(ctx, args),
            None => (self.func)(ctx, args),
        }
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
            closure: None,
            async_func: Some(func),
            async_closure: None,
            interpreter_id,
        }
    }
    /// Async native function backed by an owned closure (SPEC 10.8
    /// dynamic plugin exports).
    pub fn new_async_closure(
        module: impl Into<String>,
        name: impl Into<String>,
        arity: Arity,
        async_closure: NativeAsyncClosure,
        interpreter_id: u64,
    ) -> Self {
        NativeFnVal {
            module: module.into(),
            name: name.into(),
            arity,
            func: async_native_not_wired,
            closure: None,
            async_func: None,
            async_closure: Some(async_closure),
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
        if let Some(closure) = &self.async_closure {
            return closure.call(ctx, args);
        }
        match self.async_func {
            Some(f) => f(ctx, args),
            None => Err(HostError::host(format!(
                "native function {} is not async; use its synchronous producer",
                self.qualified_name()
            ))),
        }
    }
    pub fn is_async(&self) -> bool {
        self.async_func.is_some() || self.async_closure.is_some()
    }
    pub fn is_sync(&self) -> bool {
        !self.is_async()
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
