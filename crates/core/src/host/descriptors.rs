//! Type-erased host descriptors, HostType, HostValue, shared handles, and method metadata.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    ReadOnly,
    Mutating,
    /// Async host operation (SPEC 10.6/10.7): calling the method
    /// behaves like calling an `async function` — the producer runs
    /// at task start and yields a `HostOp`, never a synchronous
    /// result. Host methods act through the shared handle either
    /// way, so `Async` replaces (not combines with) the other kinds.
    Async,
}

impl MethodKind {
    pub fn is_async(&self) -> bool {
        matches!(self, MethodKind::Async)
    }
    pub fn is_read_only(&self) -> bool {
        matches!(self, MethodKind::ReadOnly)
    }
    pub fn is_mutating(&self) -> bool {
        matches!(self, MethodKind::Mutating)
    }
}

/// How a host value crosses an isolate boundary (SPEC 10.6/10.7).
/// Local (default): belongs to one isolate, rejected by transfers.
/// Transfer: descriptor transfer/restore produce an independent local
/// handle in the destination; source/destination share no state.
/// Shared: Send+Sync state with internal synchronization; every
/// isolate gets another handle to the same thread-safe resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransferPolicy {
    #[default]
    Local,
    Transfer,
    Shared,
}

impl TransferPolicy {
    pub fn name(&self) -> &'static str {
        match self {
            TransferPolicy::Local => "local",
            TransferPolicy::Transfer => "transfer",
            TransferPolicy::Shared => "shared",
        }
    }
}

pub type HostMethodFn<T> = fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult;

/// (Async producer shape: see `AsyncHostMethodFn` above.)
pub type HostPropertyFn<T> = fn(&mut dyn HostContext, &T) -> NativeResult;

pub type HostDisplayFn<T> = fn(&T) -> String;

pub type HostEqFn<T> = fn(&T, &T) -> bool;

pub type HostHashFn<T> = fn(&T) -> u64;

pub type HostStepFn<T> = fn(&T) -> Result<Option<Value>, HostError>;

pub type HostCloseFn<T> = fn(&T) -> Result<(), HostError>;

/// Transfer half of a Transfer descriptor: copy an independent
/// Send+Sync payload out of the source value. The snapshot stores it
/// behind an Arc so one snapshot can materialize repeatedly.
pub type HostTransferFn<T> = fn(&T) -> Result<Arc<dyn Any + Send + Sync>, HostError>;

/// Restore half: build an independent destination T from the borrowed
/// snapshot payload (downcast to the payload type transfer produced).
/// Errors are catchable HostErrors and abort materialization atomically.
pub type HostRestoreFn<T> = fn(&dyn Any) -> Result<T, HostError>;

type ErasedMethodFn = Arc<dyn Fn(&mut dyn HostContext, &dyn Any, &[Value]) -> NativeResult + Send + Sync>;

type ErasedAsyncMethodFn = Arc<
    dyn Fn(&mut dyn HostContext, &dyn Any, &[Value]) -> Result<AsyncNativeStart, HostError> + Send + Sync,
>;

type ErasedPropertyFn = Arc<dyn Fn(&mut dyn HostContext, &dyn Any) -> NativeResult + Send + Sync>;

type ErasedDisplayFn = Arc<dyn Fn(&dyn Any) -> String + Send + Sync>;

type ErasedEqFn = Arc<dyn Fn(&dyn Any, &dyn Any) -> bool + Send + Sync>;

type ErasedHashFn = Arc<dyn Fn(&dyn Any) -> u64 + Send + Sync>;

type ErasedStepFn = Arc<dyn Fn(&dyn Any) -> Result<Option<Value>, HostError> + Send + Sync>;

type ErasedCloseFn = Arc<dyn Fn(&dyn Any) -> Result<(), HostError> + Send + Sync>;

type ErasedTransferFn = Arc<dyn Fn(&dyn Any) -> Result<Arc<dyn Any + Send + Sync>, HostError> + Send + Sync>;

type ErasedRestoreFn = Arc<dyn Fn(&dyn Any) -> Result<Box<dyn Any>, HostError> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ErasedMethod {
    pub(crate) name: String,
    pub(crate) arity: Arity,
    pub(crate) kind: MethodKind,
    /// Synchronous producer; `None` exactly when `kind` is `Async`.
    pub(crate) func: Option<ErasedMethodFn>,
    /// Async producer; `Some` exactly when `kind` is `Async`.
    pub(crate) async_func: Option<ErasedAsyncMethodFn>,
}

#[derive(Clone)]
pub(crate) struct ErasedProperty {
    pub(crate) name: String,
    pub(crate) func: ErasedPropertyFn,
}

#[derive(Debug, Clone)]
pub struct HostMethodInfo {
    pub name: String,
    pub arity: Arity,
    pub kind: MethodKind,
}

#[derive(Clone)]
pub struct HostDescriptor {
    pub(crate) name: String,
    pub(crate) type_id: TypeId,
    pub(crate) display: Option<ErasedDisplayFn>,
    // Declaration order, kept for order-preserving introspection
    // (method_names/async_method_names/Debug). Hot lookup goes
    // through the indexes below, never a scan of these vectors.
    pub(crate) methods: Vec<ErasedMethod>,
    pub(crate) properties: Vec<ErasedProperty>,
    // Name -> position in methods, built once in HostType::build
    // (build rejects duplicates, so positions are unique). Behind an
    // Arc so cloning a descriptor (shared-handle bridge) shares the
    // index instead of deep-cloning every key.
    pub(crate) method_index: Arc<HashMap<String, usize>>,
    // Name -> position in properties; same discipline as method_index.
    pub(crate) property_index: Arc<HashMap<String, usize>>,
    pub(crate) eq: Option<ErasedEqFn>,
    pub(crate) hash: Option<ErasedHashFn>,
    pub(crate) step: Option<ErasedStepFn>,
    pub(crate) close: Option<ErasedCloseFn>,
    pub(crate) transfer_policy: TransferPolicy,
    pub(crate) transfer: Option<ErasedTransferFn>,
    pub(crate) restore: Option<ErasedRestoreFn>,
}

impl std::fmt::Debug for HostDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostDescriptor")
            .field("name", &self.name)
            .field("methods", &self.methods.iter().map(|m| m.name.as_str()).collect::<Vec<_>>())
            .field("is_iterator", &self.step.is_some())
            .field("has_close", &self.close.is_some())
            .field("transfer_policy", &self.transfer_policy)
            .finish()
    }
}

impl HostDescriptor {
    pub fn name(&self) -> &str { &self.name }
    pub fn is_iterator(&self) -> bool { self.step.is_some() }
    pub fn has_close(&self) -> bool { self.close.is_some() }
    pub fn has_value_equality(&self) -> bool { self.eq.is_some() }
    // Indexed method lookup returning a reference (no String clone
    // on the hot path); None when undeclared.
    fn method_entry(&self, name: &str) -> Option<&ErasedMethod> {
        self.method_index.get(name).map(|&i| &self.methods[i])
    }
    fn property_entry(&self, name: &str) -> Option<&ErasedProperty> {
        self.property_index.get(name).map(|&i| &self.properties[i])
    }
    pub fn method(&self, name: &str) -> Option<HostMethodInfo> {
        self.method_entry(name).map(|m| HostMethodInfo {
            name: m.name.clone(),
            arity: m.arity,
            kind: m.kind,
        })
    }
    pub fn method_names(&self) -> Vec<String> {
        self.methods.iter().map(|m| m.name.clone()).collect()
    }
    /// Method classification by name (`Async` for async producers),
    /// or `None` when the descriptor declares no such method.
    pub fn method_kind(&self, name: &str) -> Option<MethodKind> {
        self.method_entry(name).map(|m| m.kind)
    }
    pub fn is_async_method(&self, name: &str) -> bool {
        self.method_kind(name) == Some(MethodKind::Async)
    }
    pub fn async_method_names(&self) -> Vec<String> {
        self.methods
            .iter()
            .filter(|m| m.kind.is_async())
            .map(|m| m.name.clone())
            .collect()
    }
    pub fn transfer_policy(&self) -> TransferPolicy { self.transfer_policy }
    pub fn is_local(&self) -> bool { self.transfer_policy == TransferPolicy::Local }
    pub fn is_transfer(&self) -> bool { self.transfer_policy == TransferPolicy::Transfer }
    pub fn is_shared(&self) -> bool { self.transfer_policy == TransferPolicy::Shared }
    pub(crate) fn arc_clone(&self) -> Arc<HostDescriptor> { Arc::new(self.clone()) }
    fn check_value_type<T: 'static>(&self) -> Result<(), HostError> {
        if TypeId::of::<T>() != self.type_id {
            return Err(HostError::host(format!("host type descriptor '{}' does not match the value type", self.name)));
        }
        Ok(())
    }
    pub fn wrap<T: 'static>(self: &Rc<Self>, value: T) -> Result<Value, HostError> {
        self.check_value_type::<T>()?;
        if self.transfer_policy == TransferPolicy::Shared {
            return Err(HostError::host(format!("host type '{}' is Shared; use wrap_shared() to create a shared handle", self.name)));
        }
        Ok(Value::Host(Rc::new(HostValue::local(self.clone(), Box::new(value)))))
    }
    pub fn wrap_shared<T: 'static + Send + Sync>(self: &Rc<Self>, value: T) -> Result<Value, HostError> {
        self.wrap_shared_arc(Arc::new(value))
    }
    pub fn wrap_shared_arc<T: 'static + Send + Sync>(self: &Rc<Self>, value: Arc<T>) -> Result<Value, HostError> {
        let handle = self.make_shared_handle_arc(value)?;
        Ok(Value::Host(Rc::new(HostValue::from_shared(self.clone(), handle))))
    }
    pub fn make_shared_handle<T: 'static + Send + Sync>(self: &Rc<Self>, value: T) -> Result<SharedHostHandle, HostError> {
        self.make_shared_handle_arc(Arc::new(value))
    }
    pub fn make_shared_handle_arc<T: 'static + Send + Sync>(self: &Rc<Self>, value: Arc<T>) -> Result<SharedHostHandle, HostError> {
        self.check_value_type::<T>()?;
        if self.transfer_policy != TransferPolicy::Shared {
            return Err(HostError::host(format!("host type '{}' is not Shared (policy: {})", self.name, self.transfer_policy.name())));
        }
        let state: Arc<dyn SharedStateErased> = Arc::new(SharedStateBox { value });
        Ok(SharedHostHandle::new(self.arc_clone(), state))
    }
    pub(crate) fn transfer_state(&self, state: &dyn Any) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
        match &self.transfer {
            Some(f) => f(state),
            None => Err(HostError::host(format!("host type '{}' declares Transfer policy without a transfer function", self.name))),
        }
    }
    pub fn restore_wrapped(self: &Rc<Self>, payload: &dyn Any) -> Result<Value, HostError> {
        let boxed = match &self.restore {
            Some(f) => f(payload)?,
            None => return Err(HostError::host(format!("host type '{}' declares Transfer policy without a restore function", self.name))),
        };
        Ok(Value::Host(Rc::new(HostValue::local(self.clone(), boxed))))
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.eq.is_some() != self.hash.is_some() {
            return Err(format!("host type '{}' declares value equality without a hash function", self.name));
        }
        match self.transfer_policy {
            TransferPolicy::Transfer if self.transfer.is_none() || self.restore.is_none() => {
                return Err(format!("host type '{}' declares Transfer policy without transfer and restore functions", self.name));
            }
            TransferPolicy::Local | TransferPolicy::Shared if self.transfer.is_some() || self.restore.is_some() => {
                return Err(format!("host type '{}' declares transfer functions without Transfer policy", self.name));
            }
            _ => {}
        }
        Ok(())
    }

    fn display_of(&self, state: &dyn Any) -> String {
        match &self.display {
            Some(f) => f(state),
            None => format!("<host {}>", self.name),
        }
    }
}

pub(crate) trait SharedStateErased: Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn as_t_any(&self) -> &dyn Any;
}

struct SharedStateBox<T: 'static> {
    value: Arc<T>,
}

impl<T: 'static + Send + Sync> SharedStateErased for SharedStateBox<T> {
    fn as_any(&self) -> &dyn Any { self }
    fn as_t_any(&self) -> &dyn Any { &*self.value }
}

struct SharedInner {
    descriptor: Arc<HostDescriptor>,
    state: Arc<dyn SharedStateErased>,
    closed: AtomicBool,
    exhausted: AtomicBool,
}

/// Strong, thread-safe handle to a Shared host resource (SPEC 10.6/10.7).
/// Clones reference the same resource; transfer snapshots store clones,
/// so dropping a snapshot deterministically releases its reference.
/// The handle itself is Send+Sync and can be used from any thread via
/// call_method/property/step with a thread-local HostContext.
#[derive(Clone)]
pub struct SharedHostHandle {
    inner: Arc<SharedInner>,
}

impl std::fmt::Debug for SharedHostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedHostHandle")
            .field("type", &self.inner.descriptor.name)
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl SharedHostHandle {
    pub(crate) fn new(descriptor: Arc<HostDescriptor>, state: Arc<dyn SharedStateErased>) -> Self {
        SharedHostHandle { inner: Arc::new(SharedInner { descriptor, state, closed: AtomicBool::new(false), exhausted: AtomicBool::new(false) }) }
    }
    pub fn descriptor(&self) -> &Arc<HostDescriptor> { &self.inner.descriptor }
    pub fn type_name(&self) -> &str { &self.inner.descriptor.name }
    pub fn transfer_policy(&self) -> TransferPolicy { TransferPolicy::Shared }
    pub fn is_closed(&self) -> bool { self.inner.closed.load(Ordering::SeqCst) }
    pub fn is_exhausted(&self) -> bool { self.inner.exhausted.load(Ordering::SeqCst) }
    pub fn strong_count(&self) -> usize { Arc::strong_count(&self.inner) }
    pub fn same_resource(&self, other: &SharedHostHandle) -> bool { Arc::ptr_eq(&self.inner, &other.inner) }
    pub(crate) fn identity_ptr(&self) -> usize { Arc::as_ptr(&self.inner) as usize }
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.inner.state.as_any().downcast_ref::<SharedStateBox<T>>().map(|b| &*b.value)
    }
    pub fn downcast_arc<T: 'static + Send + Sync>(&self) -> Option<Arc<T>> {
        self.inner.state.as_any().downcast_ref::<SharedStateBox<T>>().map(|b| b.value.clone())
    }
    pub fn to_value(&self) -> Value {
        Value::Host(Rc::new(HostValue::from_shared(Rc::new((*self.inner.descriptor).clone()), self.clone())))
    }
    pub fn to_value_with_descriptor(&self, descriptor: Rc<HostDescriptor>) -> Value {
        Value::Host(Rc::new(HostValue::from_shared(descriptor, self.clone())))
    }
    fn host_value(&self) -> Rc<HostValue> {
        Rc::new(HostValue::from_shared(Rc::new((*self.inner.descriptor).clone()), self.clone()))
    }
    pub fn call_method(&self, ctx: &mut dyn HostContext, method: &str, args: &[Value]) -> NativeResult {
        self.host_value().call_method(ctx, method, args)
    }
    pub fn property(&self, ctx: &mut dyn HostContext, name: &str) -> NativeResult {
        self.host_value().property(ctx, name)
    }
    pub fn step(&self) -> Result<Option<Value>, HostError> {
        self.host_value().step()
    }
}

struct HostFlags {
    closed: AtomicBool,
    exhausted: AtomicBool,
}

enum HostValueKind {
    Local { state: Box<dyn Any>, flags: Arc<HostFlags> },
    Shared(SharedHostHandle),
}

pub struct HostValue {
    descriptor: Rc<HostDescriptor>,
    kind: HostValueKind,
}

impl std::fmt::Debug for HostValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostValue")
            .field("type", &self.descriptor.name)
            .field("closed", &self.is_closed())
            .field("transfer_policy", &self.descriptor.transfer_policy)
            .finish_non_exhaustive()
    }
}

impl HostValue {
    pub(crate) fn local(descriptor: Rc<HostDescriptor>, state: Box<dyn Any>) -> Self {
        HostValue { descriptor, kind: HostValueKind::Local { state, flags: Arc::new(HostFlags { closed: AtomicBool::new(false), exhausted: AtomicBool::new(false) }) } }
    }
    pub(crate) fn from_shared(descriptor: Rc<HostDescriptor>, handle: SharedHostHandle) -> Self {
        HostValue { descriptor, kind: HostValueKind::Shared(handle) }
    }
    pub fn descriptor(&self) -> &Rc<HostDescriptor> { &self.descriptor }
    pub fn descriptor_type_id(&self) -> TypeId { self.descriptor.type_id }
    pub fn type_name(&self) -> &str { &self.descriptor.name }
    pub fn transfer_policy(&self) -> TransferPolicy { self.descriptor.transfer_policy }
    pub fn is_shared(&self) -> bool { matches!(self.kind, HostValueKind::Shared(_)) }
    pub fn shared_handle(&self) -> Option<SharedHostHandle> {
        match &self.kind { HostValueKind::Shared(h) => Some(h.clone()), HostValueKind::Local { .. } => None }
    }
    fn closed_flag(&self) -> &AtomicBool {
        match &self.kind {
            HostValueKind::Local { flags, .. } => &flags.closed,
            HostValueKind::Shared(h) => &h.inner.closed,
        }
    }
    fn exhausted_flag(&self) -> &AtomicBool {
        match &self.kind {
            HostValueKind::Local { flags, .. } => &flags.exhausted,
            HostValueKind::Shared(h) => &h.inner.exhausted,
        }
    }
    pub fn is_closed(&self) -> bool { self.closed_flag().load(Ordering::SeqCst) }
    pub fn is_exhausted(&self) -> bool { self.exhausted_flag().load(Ordering::SeqCst) }
    fn state_any(&self) -> &dyn Any {
        match &self.kind {
            HostValueKind::Local { state, .. } => &**state,
            HostValueKind::Shared(h) => h.inner.state.as_t_any(),
        }
    }
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        match &self.kind {
            HostValueKind::Local { state, .. } => state.downcast_ref::<T>(),
            HostValueKind::Shared(h) => h.downcast_ref::<T>(),
        }
    }
    pub fn state(&self) -> &dyn Any { self.state_any() }
    pub fn display_string(&self) -> String { self.descriptor.display_of(self.state_any()) }
    pub fn hash_value(&self) -> Option<u64> {
        self.descriptor.hash.as_ref().map(|h| h(self.state_any()))
    }
    pub(crate) fn values_equal_to(&self, other: &HostValue) -> bool {
        if self.descriptor.type_id != other.descriptor.type_id || self.descriptor.name != other.descriptor.name {
            return false;
        }
        if let (Some(a), Some(b)) = (self.shared_handle(), other.shared_handle()) {
            if a.same_resource(&b) { return true; }
        }
        match (&self.descriptor.eq, &other.descriptor.eq) {
            (Some(eq), Some(_)) => eq(self.state_any(), other.state_any()),
            _ => false,
        }
    }
    fn closed_error(&self) -> HostError {
        HostError::host(format!("host value of type '{}' is closed", self.descriptor.name))
    }
    pub fn transfer_payload(&self) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
        if self.descriptor.transfer_policy != TransferPolicy::Transfer {
            return Err(HostError::host(format!("host type '{}' does not declare Transfer policy", self.descriptor.name)));
        }
        self.descriptor.transfer_state(self.state_any())
    }
    pub fn call_method(&self, ctx: &mut dyn HostContext, method: &str, args: &[Value]) -> NativeResult {
        let desc = &self.descriptor;
        if method == "close" && desc.has_close() {
            Arity::Exact(0).check("close", args.len())?;
            if self.is_closed() { return Ok(Value::None); }
            let result = match &desc.close {
                Some(f) => f(self.state_any()),
                None => unreachable!("has_close checked above"),
            };
            self.closed_flag().store(true, Ordering::SeqCst);
            return result.map(|_| Value::None);
        }
        if method == "next" && desc.is_iterator() {
            Arity::Exact(0).check("next", args.len())?;
            return match self.step()? {
                Some(v) => Ok(Value::list(vec![Value::Bool(true), v])),
                None => Ok(Value::list(vec![Value::Bool(false), Value::None])),
            };
        }
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, args.len())?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if m.kind.is_async() {
            return Err(HostError::host(format!(
                "async host method '{}' on '{}' cannot be called synchronously: the executor bridge starts it as a lazy task (use start_async_method)",
                method, desc.name
            )));
        }
        match &m.func {
            Some(f) => f(ctx, self.state_any(), args),
            None => Err(HostError::host(format!(
                "host method '{}' on '{}' has no synchronous producer",
                method, desc.name
            ))),
        }
    }
    /// True when `method` is declared async on this value's descriptor.
    pub fn is_async_method(&self, method: &str) -> bool {
        self.descriptor.is_async_method(method)
    }
    /// Call-site validation for an async host method (SPEC 10.6): the
    /// method must exist, be declared async, match the declared arity,
    /// and the handle must not be closed. The executor bridge runs this
    /// immediately when the method is called, before returning the
    /// unstarted lazy task; the producer is NOT invoked here.
    pub fn check_async_method_call(&self, method: &str, arg_count: usize) -> Result<(), HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, arg_count)?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if !m.kind.is_async() {
            return Err(HostError::host(format!(
                "host method '{}' on '{}' is not async; use call_method",
                method, desc.name
            )));
        }
        Ok(())
    }
    /// Single-lookup async classification + validation for executor
    /// bridges (SPEC 10.6): returns Ok(true) only when the method is
    /// declared async and passes the same arity-then-closed checks as
    /// check_async_method_call. Returns Ok(false) for missing or
    /// non-async methods without arity/closed errors, so synchronous
    /// dispatch (call_method) remains authoritative for those cases:
    /// overall error kind/message and validation order at the call
    /// site are unchanged, while an async call site now does one
    /// indexed lookup instead of is_async_method plus
    /// check_async_method_call.
    pub fn check_async_method_call_if_async(
        &self,
        method: &str,
        arg_count: usize,
    ) -> Result<bool, HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Ok(false);
        };
        if !m.kind.is_async() {
            return Ok(false);
        }
        m.arity.check(method, arg_count)?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        Ok(true)
    }
    /// Start an async host method (SPEC 10.6): the executor bridge
    /// entry point, invoked at task start. Arity is checked here (the
    /// bridge contract), closed handles are rejected, and the
    /// producer runs now — at task start — so it can extract owned
    /// arguments before returning `Pending`. Calling this on a
    /// synchronous or unknown method is a host error, never a fake
    /// synchronous result.
    pub fn start_async_method(
        &self,
        ctx: &mut dyn HostContext,
        method: &str,
        args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        let desc = &self.descriptor;
        let Some(m) = desc.method_entry(method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, args.len())?;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if !m.kind.is_async() {
            return Err(HostError::host(format!(
                "host method '{}' on '{}' is not async; use call_method",
                method, desc.name
            )));
        }
        match &m.async_func {
            Some(f) => f(ctx, self.state_any(), args),
            None => Err(HostError::host(format!(
                "async host method '{}' on '{}' has no producer",
                method, desc.name
            ))),
        }
    }
    pub fn property(&self, ctx: &mut dyn HostContext, name: &str) -> NativeResult {
        if self.is_closed() { return Err(self.closed_error()); }
        match self.descriptor.property_entry(name) {
            Some(p) => (p.func)(ctx, self.state_any()),
            None => Err(HostError::type_error(format!("host has no attribute '{}' (methods must be called)", name))),
        }
    }
    pub fn has_property(&self, name: &str) -> bool {
        self.descriptor.property_entry(name).is_some()
    }
    pub fn step(&self) -> Result<Option<Value>, HostError> {
        if self.is_closed() { return Err(self.closed_error()); }
        if self.is_exhausted() { return Ok(None); }
        let step = match &self.descriptor.step {
            Some(s) => s,
            None => return Err(HostError::type_error("host value is not an iterator")),
        };
        let result = step(self.state_any())?;
        if result.is_none() { self.exhausted_flag().store(true, Ordering::SeqCst); }
        Ok(result)
    }
}

type DisplayClosure<T> = Arc<dyn Fn(&T) -> String + Send + Sync>;
type MethodClosure<T> =
    Arc<dyn Fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult + Send + Sync>;
type AsyncMethodClosure<T> =
    Arc<dyn Fn(&mut dyn HostContext, &T, &[Value]) -> Result<AsyncNativeStart, HostError> + Send + Sync>;
type PropertyClosure<T> =
    Arc<dyn Fn(&mut dyn HostContext, &T) -> NativeResult + Send + Sync>;
type EqClosure<T> = Arc<dyn Fn(&T, &T) -> bool + Send + Sync>;
type HashClosure<T> = Arc<dyn Fn(&T) -> u64 + Send + Sync>;
type StepClosure<T> = Arc<dyn Fn(&T) -> Result<Option<Value>, HostError> + Send + Sync>;
type CloseClosure<T> = Arc<dyn Fn(&T) -> Result<(), HostError> + Send + Sync>;
type TransferClosure<T> =
    Arc<dyn Fn(&T) -> Result<Arc<dyn Any + Send + Sync>, HostError> + Send + Sync>;
type RestoreClosure<T> = Arc<dyn Fn(&dyn Any) -> Result<T, HostError> + Send + Sync>;

pub struct HostType<T> {
    name: String,
    display: Option<DisplayClosure<T>>,
    methods: Vec<(String, Arity, MethodKind, MethodClosure<T>)>,
    async_methods: Vec<(String, Arity, AsyncMethodClosure<T>)>,
    properties: Vec<(String, PropertyClosure<T>)>,
    eq: Option<EqClosure<T>>,
    hash: Option<HashClosure<T>>,
    step: Option<StepClosure<T>>,
    close: Option<CloseClosure<T>>,
    transfer_policy_field: TransferPolicy,
    transfer: Option<TransferClosure<T>>,
    restore: Option<RestoreClosure<T>>,
    shared_declared: bool,
}

impl<T: 'static> HostType<T> {
    pub fn new(name: impl Into<String>) -> Self {
        HostType {
            name: name.into(),
            display: None,
            methods: Vec::new(),
            async_methods: Vec::new(),
            properties: Vec::new(),
            eq: None,
            hash: None,
            step: None,
            close: None,
            transfer_policy_field: TransferPolicy::Local,
            transfer: None,
            restore: None,
            shared_declared: false,
        }
    }
    pub fn display<F>(mut self, f: F) -> Self
    where
        F: Fn(&T) -> String + Send + Sync + 'static,
    {
        self.display = Some(Arc::new(f));
        self
    }
    pub fn method<F>(mut self, name: impl Into<String>, arity: Arity, kind: MethodKind, f: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult + Send + Sync + 'static,
    {
        self.methods.push((name.into(), arity, kind, Arc::new(f)));
        self
    }
    pub fn read_only_method<F>(self, name: impl Into<String>, arity: Arity, f: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult + Send + Sync + 'static,
    {
        self.method(name, arity, MethodKind::ReadOnly, f)
    }
    pub fn mutating_method<F>(self, name: impl Into<String>, arity: Arity, f: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult + Send + Sync + 'static,
    {
        self.method(name, arity, MethodKind::Mutating, f)
    }
    pub fn async_method<F>(mut self, name: impl Into<String>, arity: Arity, f: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &T, &[Value]) -> Result<AsyncNativeStart, HostError>
            + Send
            + Sync
            + 'static,
    {
        self.async_methods.push((name.into(), arity, Arc::new(f)));
        self
    }
    pub fn property<F>(mut self, name: impl Into<String>, f: F) -> Self
    where
        F: Fn(&mut dyn HostContext, &T) -> NativeResult + Send + Sync + 'static,
    {
        self.properties.push((name.into(), Arc::new(f)));
        self
    }
    pub fn value_equality<F, G>(mut self, eq: F, hash: G) -> Self
    where
        F: Fn(&T, &T) -> bool + Send + Sync + 'static,
        G: Fn(&T) -> u64 + Send + Sync + 'static,
    {
        self.eq = Some(Arc::new(eq));
        self.hash = Some(Arc::new(hash));
        self
    }
    pub fn equality<F>(mut self, eq: F) -> Self
    where
        F: Fn(&T, &T) -> bool + Send + Sync + 'static,
    {
        self.eq = Some(Arc::new(eq));
        self
    }
    pub fn hash<F>(mut self, hash: F) -> Self
    where
        F: Fn(&T) -> u64 + Send + Sync + 'static,
    {
        self.hash = Some(Arc::new(hash));
        self
    }
    pub fn identity_equality(mut self) -> Self {
        self.eq = None;
        self.hash = None;
        self
    }
    pub fn iterator<F>(mut self, step: F) -> Self
    where
        F: Fn(&T) -> Result<Option<Value>, HostError> + Send + Sync + 'static,
    {
        self.step = Some(Arc::new(step));
        self
    }
    pub fn close<F>(mut self, f: F) -> Self
    where
        F: Fn(&T) -> Result<(), HostError> + Send + Sync + 'static,
    {
        self.close = Some(Arc::new(f));
        self
    }
    pub fn local(mut self) -> Self {
        self.transfer_policy_field = TransferPolicy::Local;
        self.transfer = None;
        self.restore = None;
        self.shared_declared = false;
        self
    }
    pub fn transfer_policy(mut self, policy: TransferPolicy) -> Self {
        self.transfer_policy_field = policy;
        if policy == TransferPolicy::Local {
            self.transfer = None;
            self.restore = None;
            self.shared_declared = false;
        }
        self
    }
    pub fn transfer<F, G>(mut self, transfer: F, restore: G) -> Self
    where
        F: Fn(&T) -> Result<Arc<dyn Any + Send + Sync>, HostError> + Send + Sync + 'static,
        G: Fn(&dyn Any) -> Result<T, HostError> + Send + Sync + 'static,
    {
        self.transfer_policy_field = TransferPolicy::Transfer;
        self.transfer = Some(Arc::new(transfer));
        self.restore = Some(Arc::new(restore));
        self.shared_declared = false;
        self
    }
    pub fn build(self) -> Result<Rc<HostDescriptor>, HostError> {
        if self.name.is_empty() {
            return Err(HostError::host("host type name must not be empty"));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let declared: Vec<(&String, &Arity)> = self
            .methods
            .iter()
            .map(|(name, arity, _, _)| (name, arity))
            .chain(self.async_methods.iter().map(|(name, arity, _)| (name, arity)))
            .collect();
        for (name, arity) in declared {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!(
                    "invalid method name '{}' in host type '{}'",
                    name, self.name
                )));
            }
            if name == "copy" {
                return Err(HostError::host(format!(
                    "host type '{}' cannot declare method 'copy' (copy() is the any-value method)",
                    self.name
                )));
            }
            if !seen.insert(name.as_str()) {
                return Err(HostError::host(format!(
                    "host type '{}' declares duplicate method '{}'",
                    self.name, name
                )));
            }
            arity.validate().map_err(|e| {
                HostError::host(format!(
                    "invalid arity for method '{}' in host type '{}': {}",
                    name,
                    self.name,
                    e.message()
                ))
            })?;
        }
        let mut seen_props: HashSet<&str> = HashSet::new();
        for (name, _) in &self.properties {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!(
                    "invalid property name '{}' in host type '{}'",
                    name, self.name
                )));
            }
            if !seen_props.insert(name.as_str()) {
                return Err(HostError::host(format!(
                    "host type '{}' declares duplicate property '{}'",
                    self.name, name
                )));
            }
        }
        if self.eq.is_some() != self.hash.is_some() {
            return Err(HostError::host(format!(
                "host type '{}' declares value equality without a hash function",
                self.name
            )));
        }
        if self.transfer_policy_field == TransferPolicy::Transfer
            && (self.transfer.is_none() || self.restore.is_none())
        {
            return Err(HostError::host(format!(
                "host type '{}' declares Transfer policy without transfer and restore functions",
                self.name
            )));
        }
        if self.transfer_policy_field == TransferPolicy::Shared && !self.shared_declared {
            return Err(HostError::host(format!(
                "host type '{}' cannot declare Shared policy without Send + Sync state; use shared() on a HostType<T> where T: Send + Sync",
                self.name
            )));
        }
        if self.transfer_policy_field != TransferPolicy::Transfer
            && (self.transfer.is_some() || self.restore.is_some())
        {
            return Err(HostError::host(format!(
                "host type '{}' declares transfer functions without Transfer policy",
                self.name
            )));
        }
        let display = self.display.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => "<host>".to_string(),
            }) as ErasedDisplayFn
        });
        let mut methods: Vec<ErasedMethod> = self
            .methods
            .into_iter()
            .map(|(name, arity, kind, f)| ErasedMethod {
                name,
                arity,
                kind,
                func: Some(Arc::new(
                    move |ctx: &mut dyn HostContext, state: &dyn Any, args: &[Value]| {
                        match state.downcast_ref::<T>() {
                            Some(t) => f(ctx, t, args),
                            None => Err(HostError::host("host value has unexpected type")),
                        }
                    },
                )),
                async_func: None,
            })
            .collect();
        methods.extend(self.async_methods.into_iter().map(|(name, arity, f)| ErasedMethod {
            name,
            arity,
            kind: MethodKind::Async,
            func: None,
            async_func: Some(Arc::new(
                move |ctx: &mut dyn HostContext, state: &dyn Any, args: &[Value]| {
                    match state.downcast_ref::<T>() {
                        Some(t) => f(ctx, t, args),
                        None => Err(HostError::host("host value has unexpected type")),
                    }
                },
            )),
        }));
        let properties: Vec<ErasedProperty> = self
            .properties
            .into_iter()
            .map(|(name, f)| ErasedProperty {
                name,
                func: Arc::new(
                    move |ctx: &mut dyn HostContext, state: &dyn Any| match state.downcast_ref::<T>() {
                        Some(t) => f(ctx, t),
                        None => Err(HostError::host("host value has unexpected type")),
                    },
                ),
            })
            .collect();
        let eq = self.eq.map(|f| {
            Arc::new(move |a: &dyn Any, b: &dyn Any| {
                match (a.downcast_ref::<T>(), b.downcast_ref::<T>()) {
                    (Some(x), Some(y)) => f(x, y),
                    _ => false,
                }
            }) as ErasedEqFn
        });
        let hash = self.hash.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => 0,
            }) as ErasedHashFn
        });
        let step = self.step.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedStepFn
        });
        let close = self.close.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedCloseFn
        });
        let transfer = self.transfer.map(|f| {
            Arc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedTransferFn
        });
        let restore = self.restore.map(|f| {
            Arc::new(move |payload: &dyn Any| {
                f(payload).map(|t| Box::new(t) as Box<dyn Any>)
            }) as ErasedRestoreFn
        });
        let method_index: Arc<HashMap<String, usize>> = Arc::new(
            methods
                .iter()
                .enumerate()
                .map(|(i, m)| (m.name.clone(), i))
                .collect(),
        );
        let property_index: Arc<HashMap<String, usize>> = Arc::new(
            properties
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.clone(), i))
                .collect(),
        );
        Ok(Rc::new(HostDescriptor {
            name: self.name,
            type_id: TypeId::of::<T>(),
            display,
            methods,
            properties,
            method_index,
            property_index,
            eq,
            hash,
            step,
            close,
            transfer_policy: self.transfer_policy_field,
            transfer,
            restore,
        }))
    }
    pub fn wrap(self, value: T) -> Result<Value, HostError> {
        self.build()?.wrap(value)
    }
}

pub(crate) fn async_native_not_wired(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Err(HostError::host(
        "async native function called synchronously: use the async host-operation bridge (NativeFnVal::start_async)",
    ))
}

impl<T: 'static + Send + Sync> HostType<T> {
    pub fn shared(mut self) -> Self {
        self.transfer_policy_field = TransferPolicy::Shared;
        self.transfer = None; self.restore = None; self.shared_declared = true;
        self
    }
    pub fn wrap_shared(self, value: Arc<T>) -> Result<Value, HostError> {
        self.build()?.wrap_shared_arc(value)
    }
    pub fn wrap_shared_value(self, value: T) -> Result<Value, HostError> {
        self.build()?.wrap_shared(value)
    }
    pub fn shared_handle(self, value: T) -> Result<SharedHostHandle, HostError> {
        self.build()?.make_shared_handle(value)
    }
}
