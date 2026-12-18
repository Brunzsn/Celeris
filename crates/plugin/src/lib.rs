//! Safe Rust SDK for authoring dynamically loaded Levitas native plugins
//! (SPEC 10.8).
//!
//! A plugin crate depends only on this SDK and builds as a cdylib. It
//! declares one module, its exports (sync functions, async functions,
//! constants), and optional host types using export_module!:
//!
//! use levitas_plugin::{arity, export_module, Context, NativeResult, Value};
//!
//! fn add(_ctx: &mut Context, args: &[Value]) -> NativeResult {
//!     Ok(Value::int(args[0].as_int()? + args[1].as_int()?))
//! }
//! fn later(_ctx: &mut Context, args: &[Value]) -> AsyncNativeResult {
//!     Ok(AsyncNativeStart::ready(Value::int(args[0].as_int()? + 1)))
//! }
//! fn counter_type() -> HostType<Counter> {
//!     HostType::new("counter")
//!         .read_only_method("get", arity::exact(0), get)
//!         .mutating_method("add", arity::exact(1), add_one)
//! }
//!
//! export_module! {
//!     name = "mytest",
//!     functions = { "add" => arity::exact(2) => add },
//!     async_functions = { "later" => arity::exact(1) => later },
//!     host_types = [counter_type],
//! }
//!
//! The macro generates the single C ABI entry symbol lv_plugin_entry_v1
//! and per-export shims. Values are owned reference-counted handles; cloning
//! retains, and returning transfers ownership to the host. Host types are
//! built with HostType<T> and listed under host_types; their state lives in
//! the plugin and is exposed through methods, properties, display, equality,
//! iterators, close, and isolate transfer policies exactly like native types.

use levitas_abi::*;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

pub use levitas_abi as abi;
pub use levitas_abi::LvArity as Arity;
pub use levitas_abi::LV_ABI_VERSION;

/// Const constructors for export arity metadata in export_module!.
pub mod arity {
    use super::Arity;
    pub const fn exact(n: usize) -> Arity {
        Arity::exact(n)
    }
    pub const fn range(min: usize, max: Option<usize>) -> Arity {
        Arity::range(min, max)
    }
    pub const fn any() -> Arity {
        Arity::any()
    }
}

static HOST_API: AtomicPtr<LvHostApi> = AtomicPtr::new(std::ptr::null_mut());

#[inline]
fn host_api_raw() -> *const LvHostApi {
    HOST_API.load(Ordering::Acquire)
}

#[inline]
fn host_api() -> &'static LvHostApi {
    let ptr = host_api_raw();
    assert!(!ptr.is_null(), "Levitas plugin host API used before entry point");
    // SAFETY: host provides a static process-lifetime API table at entry.
    unsafe { &*ptr }
}

/// Error returned from a plugin operation: stable Levitas error kind plus
/// human-readable message. Returning it raises a catchable script error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: String,
    message: String,
}

impl Error {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Error { kind: kind.into(), message: message.into() }
    }
    pub fn host(message: impl Into<String>) -> Self {
        Self::new("host", message)
    }
    pub fn io(message: impl Into<String>) -> Self {
        Self::new("io", message)
    }
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new("type", message)
    }
    pub fn value(message: impl Into<String>) -> Self {
        Self::new("value", message)
    }
    pub fn arity(message: impl Into<String>) -> Self {
        Self::new("arity", message)
    }
    pub fn parse(message: impl Into<String>) -> Self {
        Self::new("parse", message)
    }
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new("cancelled", message)
    }
    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}
impl std::error::Error for Error {}

/// Result alias used across the SDK; defaults success type to Value.
pub type Result<T = Value> = std::result::Result<T, Error>;

/// Return type of a synchronous plugin export function or host method.
pub type NativeResult = Result<Value>;

/// Result type of an async plugin export producer or async host method.
pub type AsyncNativeResult = std::result::Result<AsyncNativeStart, Error>;

fn type_error(expected: &str, got: &str) -> Error {
    Error::type_error(format!("expected {}, got {}", expected, got))
}

fn bytes_to_string(ptr: *const u8, len: usize) -> String {
    if len == 0 || ptr.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Hidden helper used by generated shims and host dispatchers to copy an
/// error into the call context.
#[doc(hidden)]
pub fn report_error(ctx: *mut LvContext, error: &Error) {
    let api_ptr = host_api_raw();
    if api_ptr.is_null() || ctx.is_null() {
        return;
    }
    let api = unsafe { &*api_ptr };
    (api.error_set)(
        ctx,
        error.kind.as_ptr(),
        error.kind.len(),
        error.message.as_ptr(),
        error.message.len(),
    );
}

#[doc(hidden)]
pub fn report_panic(ctx: *mut LvContext) {
    let api_ptr = host_api_raw();
    if api_ptr.is_null() || ctx.is_null() {
        return;
    }
    let kind = "host";
    let message = "native plugin panicked";
    let api = unsafe { &*api_ptr };
    (api.error_set)(
        ctx,
        kind.as_ptr(),
        kind.len(),
        message.as_ptr(),
        message.len(),
    );
}

fn error_from_ctx(ctx: *mut LvContext, status: LvStatus, fallback: &str) -> Error {
    if status != LV_ERR_PLUGIN {
        return Error::host(format!("{} (status {})", fallback, status));
    }
    let api_ptr = host_api_raw();
    if api_ptr.is_null() || ctx.is_null() {
        return Error::host(fallback);
    }
    let api = unsafe { &*api_ptr };
    let mut kind_ptr: *const u8 = std::ptr::null();
    let mut kind_len: usize = 0;
    let mut message_ptr: *const u8 = std::ptr::null();
    let mut message_len: usize = 0;
    let got = (api.error_get)(
        ctx,
        &mut kind_ptr,
        &mut kind_len,
        &mut message_ptr,
        &mut message_len,
    );
    if got == LV_OK {
        Error::new(
            bytes_to_string(kind_ptr, kind_len),
            bytes_to_string(message_ptr, message_len),
        )
    } else {
        Error::host(fallback)
    }
}

/// Owned, reference-counted Levitas value handle.
pub struct Value {
    ptr: LvHandle,
}

impl Value {
    fn own(ptr: LvHandle) -> Self {
        assert!(!ptr.is_null(), "host returned a null value handle");
        Value { ptr }
    }

    /// SAFETY: ptr is a non-null owned handle transferred to the caller.
    unsafe fn from_raw(ptr: LvHandle) -> Self {
        assert!(!ptr.is_null(), "null plugin argument value handle");
        Value { ptr }
    }

    fn into_raw(self) -> LvHandle {
        let ptr = self.ptr;
        std::mem::forget(self);
        ptr
    }

    pub fn none() -> Self {
        Self::own((host_api().value_new_none)())
    }
    pub fn bool(value: bool) -> Self {
        Self::own((host_api().value_new_bool)(u8::from(value)))
    }
    pub fn boolean(value: bool) -> Self {
        Self::bool(value)
    }
    pub fn int(value: i64) -> Self {
        Self::own((host_api().value_new_int)(value))
    }
    pub fn float(value: f64) -> Self {
        Self::own((host_api().value_new_float)(value))
    }
    pub fn str(value: &str) -> Self {
        Self::own((host_api().value_new_str)(value.as_ptr(), value.len()))
    }
    pub fn string(value: &str) -> Self {
        Self::str(value)
    }
    pub fn bytes(data: &[u8]) -> Self {
        Self::own((host_api().value_new_bytes)(data.as_ptr(), data.len()))
    }
    pub fn error(kind: &str, message: &str) -> Self {
        Self::own((host_api().value_new_error)(
            kind.as_ptr(),
            kind.len(),
            message.as_ptr(),
            message.len(),
        ))
    }
    pub fn list(items: Vec<Value>) -> Self {
        let handles: Vec<LvHandle> = items.iter().map(|item| item.ptr).collect();
        Self::own((host_api().value_new_list)(handles.as_ptr(), handles.len()))
    }

    pub fn tag(&self) -> u32 {
        (host_api().value_tag)(self.ptr)
    }
    pub fn is_none(&self) -> bool {
        self.tag() == LV_TAG_NONE
    }
    pub fn type_name(&self) -> &str {
        let api = host_api();
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: usize = 0;
        let status = (api.value_type_name)(self.ptr, &mut ptr, &mut len);
        if status != LV_OK || (len > 0 && ptr.is_null()) {
            return "value";
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr },
                len,
            )
        };
        std::str::from_utf8(bytes).unwrap_or("value")
    }

    pub fn as_bool(&self) -> Result<bool> {
        let mut out: u8 = 0;
        if (host_api().value_as_bool)(self.ptr, &mut out) == LV_OK {
            Ok(out != 0)
        } else {
            Err(type_error("bool", self.type_name()))
        }
    }
    pub fn as_int(&self) -> Result<i64> {
        let mut out: i64 = 0;
        if (host_api().value_as_int)(self.ptr, &mut out) == LV_OK {
            Ok(out)
        } else {
            Err(type_error("integer", self.type_name()))
        }
    }
    pub fn as_float(&self) -> Result<f64> {
        let mut out: f64 = 0.0;
        if (host_api().value_as_float)(self.ptr, &mut out) == LV_OK {
            Ok(out)
        } else {
            Err(type_error("number", self.type_name()))
        }
    }
    pub fn as_i64(&self) -> Result<i64> {
        self.as_int()
    }
    pub fn as_f64(&self) -> Result<f64> {
        self.as_float()
    }
    pub fn as_str(&self) -> Result<&str> {
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: usize = 0;
        if (host_api().value_as_str)(self.ptr, &mut ptr, &mut len) == LV_OK {
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr },
                    len,
                )
            };
            std::str::from_utf8(bytes).map_err(|_| Error::host("host returned non-UTF-8 string value"))
        } else {
            Err(type_error("string", self.type_name()))
        }
    }
    pub fn as_string(&self) -> Result<String> {
        self.as_str().map(str::to_string)
    }
    pub fn as_bytes(&self) -> Result<&[u8]> {
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: usize = 0;
        if (host_api().value_as_bytes)(self.ptr, &mut ptr, &mut len) == LV_OK {
            Ok(unsafe {
                std::slice::from_raw_parts(
                    if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr },
                    len,
                )
            })
        } else {
            Err(type_error("bytes", self.type_name()))
        }
    }
    pub fn as_bytes_vec(&self) -> Result<Vec<u8>> {
        self.as_bytes().map(<[u8]>::to_vec)
    }
    pub fn as_list(&self) -> Result<Vec<Value>> {
        let mut len: usize = 0;
        if (host_api().value_list_len)(self.ptr, &mut len) != LV_OK {
            return Err(type_error("list", self.type_name()));
        }
        let mut items = Vec::with_capacity(len);
        for index in 0..len {
            let mut out: LvHandle = null_mut();
            if (host_api().value_list_get)(self.ptr, index, &mut out) != LV_OK || out.is_null() {
                return Err(Error::host("failed to read list element"));
            }
            items.push(Self::own(out));
        }
        Ok(items)
    }
    pub fn as_map(&self) -> Result<Vec<(Value, Value)>> {
        let mut len: usize = 0;
        if (host_api().value_map_len)(self.ptr, &mut len) != LV_OK {
            return Err(type_error("map", self.type_name()));
        }
        let mut pairs = Vec::with_capacity(len);
        for index in 0..len {
            let mut key: LvHandle = null_mut();
            let mut value: LvHandle = null_mut();
            if (host_api().value_map_get)(self.ptr, index, &mut key, &mut value) != LV_OK
                || key.is_null()
                || value.is_null()
            {
                return Err(Error::host("failed to read map entry"));
            }
            pairs.push((Self::own(key), Self::own(value)));
        }
        Ok(pairs)
    }
    pub fn map(ctx: &mut Context, pairs: Vec<(Value, Value)>) -> Result<Value> {
        ctx.map(pairs)
    }
    /// Borrow the plugin state of a host value of type T. The value handle
    /// keeps the state alive for the returned borrow.
    pub fn host_ref<T: 'static>(&self, ctx: &Context) -> Result<&T> {
        ctx.host_ref(self)
    }
}

impl Clone for Value {
    fn clone(&self) -> Self {
        let ptr = (host_api().value_retain)(self.ptr);
        Value { ptr }
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        let api = host_api_raw();
        if !api.is_null() {
            unsafe { ((*(api as *const LvHostApi)).value_release)(self.ptr) };
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if host_api_raw().is_null() {
            f.write_str("Value(?)")
        } else {
            write!(f, "Value({})", self.type_name())
        }
    }
}

// ---------------------------------------------------------------------------
// Callbacks, wakers, async operations
// ---------------------------------------------------------------------------

/// Owned cloneable waker handle. Sent to external completion sources and
/// woken from any thread; dropping releases the host reference.
pub struct Waker {
    raw: *mut c_void,
}

impl Clone for Waker {
    fn clone(&self) -> Self {
        let api = host_api_raw();
        let raw = if api.is_null() || self.raw.is_null() {
            self.raw
        } else {
            unsafe { ((*(api as *const LvHostApi)).waker_retain)(self.raw) }
        };
        Waker { raw }
    }
}
impl Drop for Waker {
    fn drop(&mut self) {
        let api = host_api_raw();
        if !api.is_null() && !self.raw.is_null() {
            unsafe { ((*(api as *const LvHostApi)).waker_release)(self.raw) };
        }
    }
}
// SAFETY: host wakers are Arc-backed Send + Sync handles; the raw pointer is
// only passed to thread-safe host retain/release/wake table functions.
unsafe impl Send for Waker {}
unsafe impl Sync for Waker {}

impl Waker {
    pub fn wake(&self) {
        if !self.raw.is_null() {
            (host_api().waker_wake)(self.raw);
        }
    }
    pub fn same(&self, other: &Waker) -> bool {
        if self.raw.is_null() || other.raw.is_null() {
            return false;
        }
        (host_api().waker_same)(self.raw, other.raw) != 0
    }
}

/// Weak, scope-bound script callback token. Cloneable and storable in host
/// state; invocation requires an active Context.
pub struct Callback {
    raw: *mut c_void,
}

impl Clone for Callback {
    fn clone(&self) -> Self {
        let raw = (host_api().callback_retain)(self.raw);
        Callback { raw }
    }
}
impl Drop for Callback {
    fn drop(&mut self) {
        let api = host_api_raw();
        if !api.is_null() && !self.raw.is_null() {
            unsafe { ((*(api as *const LvHostApi)).callback_release)(self.raw) };
        }
    }
}
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

/// Result of polling a plugin host operation.
pub enum Poll<T> {
    Ready(T),
    Pending,
}

impl<T> Poll<T> {
    pub fn is_ready(&self) -> bool {
        matches!(self, Poll::Ready(_))
    }
    pub fn is_pending(&self) -> bool {
        matches!(self, Poll::Pending)
    }
}

/// Plugin-side async operation trait (mirrors the core HostOp contract).
/// poll must not call back into the engine or block; external work may keep
/// a cloned Waker and wake it from any thread.
pub trait HostOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult>;
    fn cancel(&mut self) {}
}

/// Start result of an async plugin export producer or async host method.
pub enum AsyncNativeStart {
    Ready(NativeResult),
    Pending(Box<dyn HostOp>),
}

impl AsyncNativeStart {
    pub fn ready(value: Value) -> Self {
        AsyncNativeStart::Ready(Ok(value))
    }
    pub fn ready_result(result: NativeResult) -> Self {
        AsyncNativeStart::Ready(result)
    }
    pub fn pending(op: impl HostOp + 'static) -> Self {
        AsyncNativeStart::Pending(Box::new(op))
    }
    pub fn is_ready(&self) -> bool {
        matches!(self, AsyncNativeStart::Ready(_))
    }
    pub fn is_pending(&self) -> bool {
        matches!(self, AsyncNativeStart::Pending(_))
    }
}

/// Engine-neutral context passed to HostOp::poll.
pub struct HostOpContext {
    raw: *mut LvContext,
}

impl HostOpContext {
    pub fn waker(&self) -> Waker {
        let raw = if self.raw.is_null() {
            null_mut()
        } else {
            (host_api().op_ctx_waker)(self.raw)
        };
        Waker { raw }
    }
    pub fn wake(&self) {
        if !self.raw.is_null() {
            (host_api().op_ctx_wake)(self.raw);
        }
    }
    pub fn register_pending(&self) -> std::result::Result<(), Error> {
        let status = if self.raw.is_null() {
            LV_ERR_INVALID
        } else {
            (host_api().op_ctx_register_pending)(self.raw)
        };
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "host operation registration failed"))
        }
    }
    pub fn schedule_wake_after(&self, delay: Duration) -> std::result::Result<(), Error> {
        if delay.subsec_nanos() >= 1_000_000_000 {
            return Err(Error::host("invalid waker delay"));
        }
        let status = if self.raw.is_null() {
            LV_ERR_INVALID
        } else {
            (host_api().op_ctx_schedule_wake_after)(self.raw, delay.as_secs(), delay.subsec_nanos())
        };
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "host wake scheduling failed"))
        }
    }
    pub fn unregister_pending(&self) {
        if !self.raw.is_null() {
            (host_api().op_ctx_unregister_pending)(self.raw);
        }
    }
    /// Construct a checked map without an active host Context (poll has no
    /// engine back-call window, but value construction is allowed).
    pub fn map(&self, pairs: Vec<(Value, Value)>) -> Result<Value> {
        let abi_pairs: Vec<LvPair> = pairs
            .iter()
            .map(|(key, value)| LvPair { key: key.ptr, value: value.ptr })
            .collect();
        let mut out: LvHandle = null_mut();
        let status = (host_api().value_new_map)(self.raw, abi_pairs.as_ptr(), abi_pairs.len(), &mut out);
        if status == LV_OK && !out.is_null() {
            Ok(Value::own(out))
        } else if status == LV_OK {
            Err(Error::host("map construction returned no value"))
        } else {
            Err(error_from_ctx(self.raw, status, "map construction failed"))
        }
    }
}

struct ErasedOp {
    op: Box<dyn HostOp>,
}

static SDK_OP_VTABLE: LvHostOpVtable = LvHostOpVtable {
    poll: sdk_op_poll,
    cancel: sdk_op_cancel,
    drop: sdk_op_drop,
};

extern "C" fn sdk_op_poll(
    op: *mut LvHostOp,
    ctx: *mut LvContext,
    out: *mut LvHostOpPollOut,
) -> LvStatus {
    if op.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    unsafe {
        (*out).kind = LV_POLL_PENDING;
        (*out)._reserved = 0;
        (*out).value = null_mut();
    }
    let state = unsafe { (*op).state };
    if state.is_null() {
        report_error(ctx, &Error::host("plugin host operation has no state"));
        return LV_ERR_PLUGIN;
    }
    let holder = unsafe { &mut *(state as *mut ErasedOp) };
    let op_ctx = HostOpContext { raw: ctx };
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| holder.op.poll(&op_ctx)));
    match outcome {
        Ok(Poll::Pending) => LV_OK,
        Ok(Poll::Ready(Ok(value))) => {
            unsafe {
                (*out).kind = LV_POLL_READY;
                (*out).value = value.into_raw();
            }
            LV_OK
        }
        Ok(Poll::Ready(Err(error))) => {
            report_error(ctx, &error);
            LV_ERR_PLUGIN
        }
        Err(_) => {
            report_panic(ctx);
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn sdk_op_cancel(op: *mut LvHostOp) {
    if op.is_null() {
        return;
    }
    unsafe {
        let state = (*op).state;
        if !state.is_null() {
            let holder = &mut *(state as *mut ErasedOp);
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| holder.op.cancel()));
        }
    }
}

extern "C" fn sdk_op_drop(op: *mut LvHostOp) {
    if op.is_null() {
        return;
    }
    unsafe {
        let state = (*op).state;
        if !state.is_null() {
            drop(Box::from_raw(state as *mut ErasedOp));
        }
        drop(Box::from_raw(op));
    }
}

fn box_sdk_op(op: Box<dyn HostOp>) -> *mut LvHostOp {
    let state = Box::into_raw(Box::new(ErasedOp { op })) as *mut c_void;
    Box::into_raw(Box::new(LvHostOp {
        state,
        vtable: &SDK_OP_VTABLE as *const LvHostOpVtable,
    }))
}

fn write_async_start(
    ctx: *mut LvContext,
    out: *mut LvAsyncStartOut,
    start: AsyncNativeStart,
) -> LvStatus {
    match start {
        AsyncNativeStart::Ready(Ok(value)) => {
            unsafe {
                (*out).kind = LV_ASYNC_READY;
                (*out)._reserved = 0;
                (*out).value = value.into_raw();
                (*out).op = null_mut();
            }
            LV_OK
        }
        AsyncNativeStart::Ready(Err(error)) => {
            unsafe {
                (*out).kind = LV_ASYNC_READY;
                (*out)._reserved = 0;
                (*out).value = null_mut();
                (*out).op = null_mut();
            }
            report_error(ctx, &error);
            LV_ERR_PLUGIN
        }
        AsyncNativeStart::Pending(op) => {
            let raw_op = box_sdk_op(op);
            unsafe {
                (*out).kind = LV_ASYNC_PENDING;
                (*out)._reserved = 0;
                (*out).value = null_mut();
                (*out).op = raw_op;
            }
            LV_OK
        }
    }
}

#[doc(hidden)]
pub fn __shim_async_call<F>(
    ctx: *mut LvContext,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvAsyncStartOut,
    func: F,
) -> LvStatus
where
    F: FnOnce(&mut Context, &[Value]) -> AsyncNativeResult,
{
    if ctx.is_null() || out.is_null() || (argc > 0 && args.is_null()) {
        return LV_ERR_INVALID;
    }
    unsafe {
        (*out).kind = LV_ASYNC_READY;
        (*out)._reserved = 0;
        (*out).value = null_mut();
        (*out).op = null_mut();
    }
    let mut values = Vec::with_capacity(argc);
    if argc > 0 {
        let handles = unsafe { std::slice::from_raw_parts(args, argc) };
        for &handle in handles {
            if handle.is_null() {
                drop(values);
                return LV_ERR_INVALID;
            }
            values.push(unsafe { Value::from_raw(handle) });
        }
    }
    let mut context = Context { raw: ctx };
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| func(&mut context, &values)));
    match outcome {
        Ok(Ok(start)) => write_async_start(ctx, out, start),
        Ok(Err(error)) => {
            report_error(ctx, &error);
            LV_ERR_PLUGIN
        }
        Err(_) => {
            report_panic(ctx);
            LV_ERR_PLUGIN
        }
    }
}

/// Hidden helper called by macro-generated synchronous export shims.
#[doc(hidden)]
pub fn __shim_call<F>(
    ctx: *mut LvContext,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
    func: F,
) -> LvStatus
where
    F: FnOnce(&mut Context, &[Value]) -> NativeResult,
{
    if ctx.is_null() || out.is_null() || (argc > 0 && args.is_null()) {
        return LV_ERR_INVALID;
    }
    unsafe { *out = null_mut() };
    let mut values = Vec::with_capacity(argc);
    if argc > 0 {
        let handles = unsafe { std::slice::from_raw_parts(args, argc) };
        for &handle in handles {
            if handle.is_null() {
                drop(values);
                return LV_ERR_INVALID;
            }
            values.push(unsafe { Value::from_raw(handle) });
        }
    }
    let mut context = Context { raw: ctx };
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| func(&mut context, &values)));
    match outcome {
        Ok(Ok(value)) => {
            let raw = value.into_raw();
            unsafe { *out = raw };
            LV_OK
        }
        Ok(Err(error)) => {
            report_error(ctx, &error);
            LV_ERR_PLUGIN
        }
        Err(_) => {
            report_panic(ctx);
            LV_ERR_PLUGIN
        }
    }
}

#[doc(hidden)]
pub fn __shim_const<F>(ctx: *mut LvContext, out: *mut LvHandle, func: F) -> LvStatus
where
    F: FnOnce(&mut Context) -> NativeResult,
{
    if ctx.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    unsafe { *out = null_mut() };
    let mut context = Context { raw: ctx };
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| func(&mut context)));
    match outcome {
        Ok(Ok(value)) => {
            let raw = value.into_raw();
            unsafe { *out = raw };
            LV_OK
        }
        Ok(Err(error)) => {
            report_error(ctx, &error);
            LV_ERR_PLUGIN
        }
        Err(_) => {
            report_panic(ctx);
            LV_ERR_PLUGIN
        }
    }
}

// ---------------------------------------------------------------------------
// Host context and value utilities
// ---------------------------------------------------------------------------

/// Plugin-side view of the active host call context.
pub struct Context {
    raw: *mut LvContext,
}

/// Alias matching the core host API naming.
pub type HostContext = Context;

impl Context {
    fn value_result(&mut self, status: LvStatus, out: LvHandle, fallback: &str) -> Result<Value> {
        if status == LV_OK {
            if out.is_null() {
                Err(Error::host(format!("{} returned no value", fallback)))
            } else {
                Ok(Value::own(out))
            }
        } else {
            Err(error_from_ctx(self.raw, status, fallback))
        }
    }

    fn call_raw(
        &mut self,
        callee: LvHandle,
        args: &[Value],
        fallback: &str,
        invoker: impl FnOnce(*mut LvContext, LvHandle, *const LvHandle, usize, *mut LvHandle) -> LvStatus,
    ) -> Result<Value> {
        let handles: Vec<LvHandle> = args.iter().map(|arg| arg.ptr).collect();
        let mut out: LvHandle = null_mut();
        let status = invoker(self.raw, callee, handles.as_ptr(), handles.len(), &mut out);
        self.value_result(status, out, fallback)
    }

    pub fn call(&mut self, callee: &Value, args: &[Value]) -> Result<Value> {
        let api = host_api();
        self.call_raw(callee.ptr, args, "host call failed", |ctx, callee, args, argc, out| {
            (api.ctx_call)(ctx, callee, args, argc, out)
        })
    }

    pub fn callback(&mut self, callee: &Value) -> Result<Callback> {
        let api = host_api();
        let mut out: *mut c_void = null_mut();
        let status = (api.ctx_callback)(self.raw, callee.ptr, &mut out);
        if status == LV_OK && !out.is_null() {
            Ok(Callback { raw: out })
        } else if status == LV_OK {
            Err(Error::host("host callback creation returned no handle"))
        } else {
            Err(error_from_ctx(self.raw, status, "callback creation failed"))
        }
    }

    pub fn invoke(&mut self, callback: &Callback, args: &[Value]) -> Result<Value> {
        let api = host_api();
        self.call_raw(callback.raw, args, "callback invocation failed", |ctx, cb, args, argc, out| {
            (api.ctx_invoke)(ctx, cb, args, argc, out)
        })
    }

    pub fn check_cancelled(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_check_cancelled)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "cancellation check failed"))
        }
    }

    pub fn interpreter_id(&self) -> u64 {
        (host_api().ctx_interpreter_id)(self.raw)
    }

    pub fn write_stdout(&mut self, text: &str) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_write_stdout)(self.raw, text.as_ptr(), text.len());
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "write_stdout failed"))
        }
    }
    pub fn flush_stdout(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_flush_stdout)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "flush_stdout failed"))
        }
    }
    pub fn write_stderr(&mut self, text: &str) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_write_stderr)(self.raw, text.as_ptr(), text.len());
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "write_stderr failed"))
        }
    }
    pub fn flush_stderr(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_flush_stderr)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(error_from_ctx(self.raw, status, "flush_stderr failed"))
        }
    }
    pub fn read_line(&mut self) -> Result<String> {
        let api = host_api();
        let mut out = LvBuffer { ptr: null_mut(), len: 0, free: None };
        let status = (api.ctx_read_line)(self.raw, &mut out);
        if status != LV_OK {
            return Err(error_from_ctx(self.raw, status, "read_line failed"));
        }
        let text = if out.ptr.is_null() || out.len == 0 {
            String::new()
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(out.ptr, out.len) };
            String::from_utf8_lossy(bytes).into_owned()
        };
        if let Some(free) = out.free {
            if !out.ptr.is_null() {
                free(out.ptr, out.len);
            }
        }
        Ok(text)
    }

    pub fn task_spawn(&mut self, task: &Value) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_task_spawn)(self.raw, task.ptr, &mut out);
        self.value_result(status, out, "task spawn failed")
    }
    pub fn task_yield_now(&mut self) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_task_yield_now)(self.raw, &mut out);
        self.value_result(status, out, "task yield failed")
    }
    pub fn task_cancel(&mut self, task: &Value) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_task_cancel)(self.raw, task.ptr, &mut out);
        self.value_result(status, out, "task cancel failed")
    }
    pub fn task_scope(
        &mut self,
        callable: &Value,
        args: &[Value],
        shielded: bool,
    ) -> Result<Value> {
        let api = host_api();
        let handles: Vec<LvHandle> = args.iter().map(|arg| arg.ptr).collect();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_task_scope)(
            self.raw,
            callable.ptr,
            handles.as_ptr(),
            handles.len(),
            u8::from(shielded),
            &mut out,
        );
        self.value_result(status, out, "task scope failed")
    }
    pub fn channel_new(&mut self, capacity: usize) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_channel_new)(self.raw, capacity, &mut out);
        self.value_result(status, out, "channel creation failed")
    }
    pub fn isolate_spawn(&mut self, callable: &Value, args: &[Value]) -> Result<Value> {
        let api = host_api();
        let handles: Vec<LvHandle> = args.iter().map(|arg| arg.ptr).collect();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_isolate_spawn)(
            self.raw,
            callable.ptr,
            handles.as_ptr(),
            handles.len(),
            &mut out,
        );
        self.value_result(status, out, "isolate spawn failed")
    }
    pub fn cell(&mut self, initial: Value) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.ctx_new_cell)(self.raw, initial.ptr, &mut out);
        self.value_result(status, out, "cell creation failed")
    }
    pub fn cell_get(&mut self, cell: &Value) -> Result<Value> {
        let api = host_api();
        let mut out: LvHandle = null_mut();
        let status = (api.cell_get)(cell.ptr, &mut out);
        if status == LV_OK {
            self.value_result(status, out, "cell read failed")
        } else if status == LV_ERR_TYPE {
            Err(type_error("cell", cell.type_name()))
        } else {
            Err(error_from_ctx(self.raw, status, "cell read failed"))
        }
    }
    pub fn cell_set(&mut self, cell: &Value, value: Value) -> std::result::Result<(), Error> {
        let api = host_api();
        let status = (api.cell_set)(cell.ptr, value.ptr);
        if status == LV_OK {
            Ok(())
        } else if status == LV_ERR_TYPE {
            Err(type_error("cell", cell.type_name()))
        } else {
            Err(error_from_ctx(self.raw, status, "cell write failed"))
        }
    }

    pub fn map(&mut self, pairs: Vec<(Value, Value)>) -> Result<Value> {
        let abi_pairs: Vec<LvPair> = pairs
            .iter()
            .map(|(key, value)| LvPair { key: key.ptr, value: value.ptr })
            .collect();
        let mut out: LvHandle = null_mut();
        let status = (host_api().value_new_map)(
            self.raw,
            abi_pairs.as_ptr(),
            abi_pairs.len(),
            &mut out,
        );
        self.value_result(status, out, "map construction failed")
    }

    /// Wrap a plugin state value as a host value of the host type T that
    /// was registered in the module entry.
    pub fn wrap_host<T: 'static>(&mut self, value: T) -> Result<Value> {
        let entry = {
            let reg = registry().read().unwrap_or_else(|e| e.into_inner());
            reg.by_rust.get(&TypeId::of::<T>()).cloned()
        };
        let Some(entry) = entry else {
            return Err(Error::host(format!(
                "host type '{}' was not registered by this plugin",
                std::any::type_name::<T>()
            )));
        };
        let state_ptr = Box::into_raw(Box::new(value)) as *mut c_void;
        let mut out: LvHandle = null_mut();
        // Host takes ownership of state_ptr once ctx is valid (it drops the
        // state on failure), so no cleanup here after the call.
        let status = (host_api().host_value_new)(self.raw, entry.id, state_ptr, entry.state_drop, &mut out);
        self.value_result(status, out, "host value creation failed")
    }

    /// Borrow the plugin state of a host value of type T (registered by
    /// this plugin module). Works for local host values and shared handles;
    /// values belonging to other plugin modules/types are rejected.
    pub fn host_ref<'a, T: 'static>(&self, value: &'a Value) -> Result<&'a T> {
        let entry = {
            let reg = registry().read().unwrap_or_else(|e| e.into_inner());
            reg.by_rust.get(&TypeId::of::<T>()).cloned()
        };
        let Some(entry) = entry else {
            return Err(Error::host(format!(
                "host type '{}' was not registered by this plugin",
                std::any::type_name::<T>()
            )));
        };
        let mut state: *mut c_void = null_mut();
        let status = (host_api().value_host_state)(self.raw, value.ptr, entry.id, &mut state);
        if status == LV_OK && !state.is_null() {
            Ok(unsafe { &*(state as *const T) })
        } else if status == LV_ERR_TYPE && entry.id != 0 {
            Err(type_error(
                &format!("host value of type '{}'", entry.name),
                value.type_name(),
            ))
        } else {
            Err(error_from_ctx(self.raw, status, "host value state access failed"))
        }
    }
}


// ---------------------------------------------------------------------------
// Plugin-defined host types
// ---------------------------------------------------------------------------

/// Synchronous host method handler: receives the plugin host Context, the
/// receiver state, and positional arguments.
pub type HostMethodFn<T> = fn(&mut Context, &T, &[Value]) -> NativeResult;
/// Async host method producer: runs at lazy-task start.
pub type AsyncHostMethodFn<T> = fn(&mut Context, &T, &[Value]) -> AsyncNativeResult;
/// Host property read handler.
pub type HostPropertyFn<T> = fn(&mut Context, &T) -> NativeResult;
/// Display formatter for a host value state.
pub type HostDisplayFn<T> = fn(&T) -> String;
/// Value-equality predicate.
pub type HostEqFn<T> = fn(&T, &T) -> bool;
/// Hash consistent with value-equality.
pub type HostHashFn<T> = fn(&T) -> u64;
/// Iterator step: Some(value) yields next item, None is sticky exhaustion.
pub type HostStepFn<T> = fn(&T) -> std::result::Result<Option<Value>, Error>;
/// Optional close handler.
pub type HostCloseFn<T> = fn(&T) -> std::result::Result<(), Error>;
/// Transfer half: copy an independent Send + Sync payload out of state.
pub type HostTransferFn<T> =
    fn(&T) -> std::result::Result<Arc<dyn Any + Send + Sync>, Error>;
/// Restore half: build an independent destination state from a payload.
pub type HostRestoreFn<T> = fn(&dyn Any) -> Result<T>;

/// Builder for a plugin-defined host value type, mirroring the core HostType
/// API. Registered by listing a function returning HostType<T> in the
/// host_types section of export_module!.
pub struct HostType<T> {
    name: String,
    policy: u32,
    display: Option<HostDisplayFn<T>>,
    methods: Vec<(String, Arity, u32, HostMethodFn<T>)>,
    async_methods: Vec<(String, Arity, AsyncHostMethodFn<T>)>,
    properties: Vec<(String, HostPropertyFn<T>)>,
    eq: Option<HostEqFn<T>>,
    hash: Option<HostHashFn<T>>,
    step: Option<HostStepFn<T>>,
    close: Option<HostCloseFn<T>>,
    transfer: Option<HostTransferFn<T>>,
    restore: Option<HostRestoreFn<T>>,
}

impl<T> HostType<T> {
    pub fn new(name: impl Into<String>) -> Self {
        HostType {
            name: name.into(),
            policy: LV_HOST_POLICY_LOCAL,
            display: None,
            methods: Vec::new(),
            async_methods: Vec::new(),
            properties: Vec::new(),
            eq: None,
            hash: None,
            step: None,
            close: None,
            transfer: None,
            restore: None,
        }
    }
    pub fn display(mut self, f: HostDisplayFn<T>) -> Self {
        self.display = Some(f);
        self
    }
    pub fn read_only_method(mut self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.methods.push((name.into(), arity, LV_HOST_METHOD_READ_ONLY, f));
        self
    }
    pub fn mutating_method(mut self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.methods.push((name.into(), arity, LV_HOST_METHOD_MUTATING, f));
        self
    }
    pub fn method(mut self, name: impl Into<String>, arity: Arity, kind: u32, f: HostMethodFn<T>) -> Self {
        self.methods.push((name.into(), arity, kind, f));
        self
    }
    pub fn async_method(mut self, name: impl Into<String>, arity: Arity, f: AsyncHostMethodFn<T>) -> Self {
        self.async_methods.push((name.into(), arity, f));
        self
    }
    pub fn property(mut self, name: impl Into<String>, f: HostPropertyFn<T>) -> Self {
        self.properties.push((name.into(), f));
        self
    }
    pub fn value_equality(mut self, eq: HostEqFn<T>, hash: HostHashFn<T>) -> Self {
        self.eq = Some(eq);
        self.hash = Some(hash);
        self
    }
    pub fn equality(mut self, eq: HostEqFn<T>) -> Self {
        self.eq = Some(eq);
        self
    }
    pub fn hash(mut self, hash: HostHashFn<T>) -> Self {
        self.hash = Some(hash);
        self
    }
    pub fn identity_equality(mut self) -> Self {
        self.eq = None;
        self.hash = None;
        self
    }
    pub fn iterator(mut self, step: HostStepFn<T>) -> Self {
        self.step = Some(step);
        self
    }
    pub fn close(mut self, f: HostCloseFn<T>) -> Self {
        self.close = Some(f);
        self
    }
    pub fn local(mut self) -> Self {
        self.policy = LV_HOST_POLICY_LOCAL;
        self.transfer = None;
        self.restore = None;
        self
    }
    pub fn transfer(mut self, transfer: HostTransferFn<T>, restore: HostRestoreFn<T>) -> Self {
        self.policy = LV_HOST_POLICY_TRANSFER;
        self.transfer = Some(transfer);
        self.restore = Some(restore);
        self
    }
}

impl<T: Send + Sync> HostType<T> {
    /// Declare a Shared transfer policy; T must be Send + Sync so shared
    /// handles may cross isolate threads.
    pub fn shared(mut self) -> Self {
        self.policy = LV_HOST_POLICY_SHARED;
        self.transfer = None;
        self.restore = None;
        self
    }
}

trait ErasedHostType: Send + Sync {
    fn dispatch(
        &self,
        ctx: *mut LvContext,
        kind: u32,
        op_id: u64,
        state: *mut c_void,
        state2: *mut c_void,
        args: *const LvHandle,
        argc: usize,
        out: *mut c_void,
    ) -> LvStatus;
}

struct RegisteredHostType<T> {
    display: Option<HostDisplayFn<T>>,
    methods: Vec<(u64, HostMethodFn<T>)>,
    async_methods: Vec<(u64, AsyncHostMethodFn<T>)>,
    properties: Vec<(u64, HostPropertyFn<T>)>,
    eq: Option<HostEqFn<T>>,
    hash: Option<HostHashFn<T>>,
    step: Option<HostStepFn<T>>,
    close: Option<HostCloseFn<T>>,
    transfer: Option<HostTransferFn<T>>,
    restore: Option<HostRestoreFn<T>>,
}

struct HostTypeEntry {
    id: u64,
    name: String,
    state_drop: LvStateDropFn,
    erased: Arc<dyn ErasedHostType + Send + Sync>,
}

struct Registry {
    next_type_id: u64,
    by_id: HashMap<u64, Arc<HostTypeEntry>>,
    by_rust: HashMap<TypeId, Arc<HostTypeEntry>>,
}

fn registry() -> &'static RwLock<Registry> {
    static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        RwLock::new(Registry {
            next_type_id: 1,
            by_id: HashMap::new(),
            by_rust: HashMap::new(),
        })
    })
}

extern "C" fn __drop_state<T: 'static>(ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: ptr was produced by Box::into_raw(Box::new(T)) in this
        // plugin module and ownership is transferred through the ABI.
        unsafe {
            drop(Box::from_raw(ptr as *mut T));
        }
    }
}

extern "C" fn __sdk_drop_payload(ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: payload pointers are Box<Arc<dyn Any + Send + Sync>>
        // allocated in the transfer dispatch below.
        unsafe {
            drop(Box::from_raw(ptr as *mut Arc<dyn Any + Send + Sync>));
        }
    }
}

extern "C" fn __sdk_free_buffer(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: buffer pointers are Box<[u8]> allocations made in this crate.
    unsafe {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
    }
}

impl<T: 'static> ErasedHostType for RegisteredHostType<T> {
    fn dispatch(
        &self,
        ctx: *mut LvContext,
        kind: u32,
        op_id: u64,
        state: *mut c_void,
        state2: *mut c_void,
        args: *const LvHandle,
        argc: usize,
        out: *mut c_void,
    ) -> LvStatus {
        match kind {
            LV_HOST_OP_METHOD => {
                let Some((_, func)) = self.methods.iter().find(|(op, _)| *op == op_id) else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                __shim_call(ctx, args, argc, out as *mut LvHandle, move |context, values| {
                    func(context, receiver, values)
                })
            }
            LV_HOST_OP_ASYNC_METHOD => {
                let Some((_, func)) = self.async_methods.iter().find(|(op, _)| *op == op_id) else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                __shim_async_call(
                    ctx,
                    args,
                    argc,
                    out as *mut LvAsyncStartOut,
                    move |context, values| func(context, receiver, values),
                )
            }
            LV_HOST_OP_PROPERTY => {
                let Some((_, func)) = self.properties.iter().find(|(op, _)| *op == op_id) else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                __shim_call(ctx, std::ptr::null(), 0, out as *mut LvHandle, move |context, _| {
                    func(context, receiver)
                })
            }
            LV_HOST_OP_DISPLAY => {
                let Some(func) = self.display else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(receiver))) {
                    Ok(text) => {
                        let mut bytes = text.into_bytes();
                        bytes.shrink_to_fit();
                        let boxed = bytes.into_boxed_slice();
                        let len = boxed.len();
                        let ptr = Box::into_raw(boxed) as *mut u8;
                        unsafe {
                            *(out as *mut LvBuffer) = LvBuffer {
                                ptr,
                                len,
                                free: Some(__sdk_free_buffer),
                            };
                        }
                        LV_OK
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_EQ => {
                let Some(func) = self.eq else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || state2.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let a = unsafe { &*(state as *const T) };
                let b = unsafe { &*(state2 as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(a, b))) {
                    Ok(equal) => {
                        unsafe { (*(out as *mut LvBoolOut)).value = u8::from(equal) };
                        LV_OK
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_HASH => {
                let Some(func) = self.hash else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(receiver))) {
                    Ok(hash) => {
                        unsafe { (*(out as *mut LvU64Out)).value = hash };
                        LV_OK
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_STEP => {
                let Some(func) = self.step else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                unsafe {
                    (*(out as *mut LvOptValueOut)).kind = LV_OPT_NONE;
                    (*(out as *mut LvOptValueOut)).value = null_mut();
                }
                let receiver = unsafe { &*(state as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(receiver))) {
                    Ok(Ok(Some(value))) => {
                        unsafe {
                            (*(out as *mut LvOptValueOut)).kind = LV_OPT_VALUE;
                            (*(out as *mut LvOptValueOut)).value = value.into_raw();
                        }
                        LV_OK
                    }
                    Ok(Ok(None)) => LV_OK,
                    Ok(Err(error)) => {
                        report_error(ctx, &error);
                        LV_ERR_PLUGIN
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_CLOSE => {
                let Some(func) = self.close else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() {
                    return LV_ERR_INVALID;
                }
                let receiver = unsafe { &*(state as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(receiver))) {
                    Ok(Ok(())) => LV_OK,
                    Ok(Err(error)) => {
                        report_error(ctx, &error);
                        LV_ERR_PLUGIN
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_TRANSFER => {
                let Some(func) = self.transfer else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                unsafe {
                    (*(out as *mut LvOpaqueOut)).ptr = null_mut();
                    (*(out as *mut LvOpaqueOut)).drop = None;
                }
                let receiver = unsafe { &*(state as *const T) };
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(receiver))) {
                    Ok(Ok(payload)) => {
                        let boxed = Box::new(payload as Arc<dyn Any + Send + Sync>);
                        let ptr = Box::into_raw(boxed) as *mut c_void;
                        unsafe {
                            (*(out as *mut LvOpaqueOut)).ptr = ptr;
                            (*(out as *mut LvOpaqueOut)).drop = Some(__sdk_drop_payload);
                        }
                        LV_OK
                    }
                    Ok(Err(error)) => {
                        report_error(ctx, &error);
                        LV_ERR_PLUGIN
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            LV_HOST_OP_RESTORE => {
                let Some(func) = self.restore else {
                    return LV_ERR_INVALID;
                };
                if state.is_null() || out.is_null() {
                    return LV_ERR_INVALID;
                }
                let payload_ref = unsafe { &*(state as *const Arc<dyn Any + Send + Sync>) };
                let payload: &dyn Any = &**payload_ref;
                match std::panic::catch_unwind(AssertUnwindSafe(|| func(payload))) {
                    Ok(Ok(value)) => {
                        let ptr = Box::into_raw(Box::new(value)) as *mut c_void;
                        unsafe { (*(out as *mut LvStateOut)).ptr = ptr };
                        LV_OK
                    }
                    Ok(Err(error)) => {
                        report_error(ctx, &error);
                        LV_ERR_PLUGIN
                    }
                    Err(_) => {
                        report_panic(ctx);
                        LV_ERR_PLUGIN
                    }
                }
            }
            _ => LV_ERR_INVALID,
        }
    }
}

extern "C" fn __sdk_host_dispatch(
    ctx: *mut LvContext,
    kind: u32,
    type_id: u64,
    op_id: u64,
    state: *mut c_void,
    state2: *mut c_void,
    args: *const LvHandle,
    argc: usize,
    out: *mut c_void,
) -> LvStatus {
    let entry = {
        let reg = registry().read().unwrap_or_else(|e| e.into_inner());
        reg.by_id.get(&type_id).cloned()
    };
    match entry {
        Some(entry) => entry.erased.dispatch(ctx, kind, op_id, state, state2, args, argc, out),
        None => LV_ERR_INVALID,
    }
}

/// Hidden registry entry used by export_module! for each host type function.
#[doc(hidden)]
pub fn __register_host_type<T: 'static>(ht: HostType<T>) -> LvHostTypeDesc {
    let HostType {
        name,
        policy,
        display,
        methods: raw_methods,
        async_methods: raw_async_methods,
        properties: raw_properties,
        eq,
        hash,
        step,
        close,
        transfer,
        restore,
    } = ht;

    let name_len = name.len();
    let name_static: &'static [u8] = Box::leak(name.clone().into_bytes().into_boxed_slice());
    let name_ptr = name_static.as_ptr();

    let mut next_op: u64 = 0;
    let mut methods = Vec::new();
    let mut methods_meta = Vec::new();
    for (method_name, arity, method_kind, func) in raw_methods {
        let op_id = next_op;
        next_op += 1;
        let name_len = method_name.len();
        let name_static: &'static [u8] = Box::leak(method_name.into_bytes().into_boxed_slice());
        methods_meta.push(LvHostMethodDesc {
            name_ptr: name_static.as_ptr(),
            name_len,
            kind: method_kind,
            _reserved: 0,
            arity,
            op_id,
        });
        methods.push((op_id, func));
    }
    let mut async_methods = Vec::new();
    for (method_name, arity, func) in raw_async_methods {
        let op_id = next_op;
        next_op += 1;
        let name_len = method_name.len();
        let name_static: &'static [u8] = Box::leak(method_name.into_bytes().into_boxed_slice());
        methods_meta.push(LvHostMethodDesc {
            name_ptr: name_static.as_ptr(),
            name_len,
            kind: LV_HOST_METHOD_ASYNC,
            _reserved: 0,
            arity,
            op_id,
        });
        async_methods.push((op_id, func));
    }
    let mut prop_dispatch = Vec::new();
    let mut prop_meta = Vec::new();
    for (prop_name, func) in raw_properties {
        let op_id = next_op;
        next_op += 1;
        let name_len = prop_name.len();
        let name_static: &'static [u8] = Box::leak(prop_name.into_bytes().into_boxed_slice());
        prop_meta.push(LvHostPropertyDesc {
            name_ptr: name_static.as_ptr(),
            name_len,
            op_id,
        });
        prop_dispatch.push((op_id, func));
    }
    let mut alloc_op = || {
        let op = next_op;
        next_op += 1;
        op
    };
    let display_op = if display.is_some() { alloc_op() } else { LV_OP_NONE };
    let eq_op = if eq.is_some() { alloc_op() } else { LV_OP_NONE };
    let hash_op = if hash.is_some() { alloc_op() } else { LV_OP_NONE };
    let step_op = if step.is_some() { alloc_op() } else { LV_OP_NONE };
    let close_op = if close.is_some() { alloc_op() } else { LV_OP_NONE };
    let transfer_op = if transfer.is_some() { alloc_op() } else { LV_OP_NONE };
    let restore_op = if restore.is_some() { alloc_op() } else { LV_OP_NONE };

    let (methods_ptr, methods_len) = if methods_meta.is_empty() {
        (std::ptr::null(), 0)
    } else {
        let leaked = Box::leak(methods_meta.into_boxed_slice());
        (leaked.as_ptr(), leaked.len())
    };
    let (properties_ptr, properties_len) = if prop_meta.is_empty() {
        (std::ptr::null(), 0)
    } else {
        let leaked = Box::leak(prop_meta.into_boxed_slice());
        (leaked.as_ptr(), leaked.len())
    };

    let state_drop: LvStateDropFn = __drop_state::<T>;
    let erased: Arc<dyn ErasedHostType + Send + Sync> = Arc::new(RegisteredHostType {
        display,
        methods,
        async_methods,
        properties: prop_dispatch,
        eq,
        hash,
        step,
        close,
        transfer,
        restore,
    });
    let type_id = {
        let mut reg = registry().write().unwrap_or_else(|e| e.into_inner());
        let id = reg.next_type_id;
        reg.next_type_id += 1;
        let entry = Arc::new(HostTypeEntry {
            id,
            name: name.clone(),
            state_drop,
            erased,
        });
        reg.by_id.insert(id, entry.clone());
        reg.by_rust.insert(TypeId::of::<T>(), entry);
        id
    };

    LvHostTypeDesc {
        type_id,
        name_ptr,
        name_len,
        policy,
        _reserved: 0,
        state_drop,
        dispatch: __sdk_host_dispatch,
        methods_ptr,
        methods_len,
        properties_ptr,
        properties_len,
        display_op,
        eq_op,
        hash_op,
        step_op,
        close_op,
        transfer_op,
        restore_op,
    }
}

// ---------------------------------------------------------------------------
// Plugin entry and export_module! macro
// ---------------------------------------------------------------------------

/// Hidden static export wrapper: raw pointer descriptors are not Sync, but
/// the array is immutable plugin-static metadata read by the host at load.
#[doc(hidden)]
pub struct __PluginExports(pub &'static [LvExportDesc]);
// SAFETY: immutable static metadata; host copies/validates during entry.
unsafe impl Sync for __PluginExports {}
unsafe impl Send for __PluginExports {}

/// Hidden ABI entry implementation used by export_module!.
#[doc(hidden)]
pub fn __plugin_entry(
    host: *const LvHostApi,
    out: *mut LvModuleDesc,
    name: &'static str,
    exports: &'static [LvExportDesc],
    host_types: &'static [LvHostTypeDesc],
) -> LvStatus {
    if out.is_null() {
        return LV_ERR_INVALID;
    }
    let desc = unsafe { &mut *out };
    desc.struct_size = std::mem::size_of::<LvModuleDesc>();
    desc.abi_version = LV_ABI_VERSION;
    desc._reserved = 0;
    desc.name_ptr = name.as_ptr();
    desc.name_len = name.len();
    desc.exports_ptr = exports.as_ptr();
    desc.exports_len = exports.len();
    desc.host_types_ptr = if host_types.is_empty() {
        std::ptr::null()
    } else {
        host_types.as_ptr()
    };
    desc.host_types_len = host_types.len();
    if host.is_null() {
        return LV_ERR_INVALID;
    }
    let host_ref = unsafe { &*host };
    if host_ref.abi_version != LV_ABI_VERSION || host_ref.size < std::mem::size_of::<LvHostApi>() {
        return LV_ERR_ABI;
    }
    HOST_API.store(host as *mut LvHostApi, Ordering::Release);
    LV_OK
}

/// Declare a plugin module and its exports. Invoke once at module scope in a
/// cdylib crate; generates the exported lv_plugin_entry_v1 symbol plus
/// per-function C ABI shims.
///
/// Syntax (sections after functions are optional and ordered):
///
/// export_module! {
///     name = "mytest",
///     functions = {
///         "add" => arity::exact(2) => add,
///     },
///     async_functions = {
///         "later" => arity::exact(1) => later,
///     },
///     constants = {
///         "VERSION" => version,
///     },
///     host_types = [counter_type],
/// }
///
/// Sync function exports have signature
/// fn(&mut Context, &[Value]) -> NativeResult; async exports have signature
/// fn(&mut Context, &[Value]) -> AsyncNativeResult; constant makers take
/// &mut Context -> NativeResult; each host_types entry names a function
/// fn() -> HostType<T>.
#[macro_export]
macro_rules! export_module {
    (
        name = $name:expr,
        functions = { $($fname:literal => $arity:expr => $func:ident),* $(,)? }
        $(, async_functions = { $($aname:literal => $aarity:expr => $afunc:ident),* $(,)? })?
        $(, constants = { $($cname:literal => $cfn:ident),* $(,)? })?
        $(, host_types = [ $($ht:path),* $(,)? ])?
        $(,)?
    ) => {
        const _: () = {
            $(
                #[allow(non_snake_case)]
                mod $func {
                    pub extern "C" fn __lv_export(
                        ctx: *mut $crate::abi::LvContext,
                        args: *const $crate::abi::LvHandle,
                        argc: usize,
                        out: *mut $crate::abi::LvHandle,
                    ) -> $crate::abi::LvStatus {
                        $crate::__shim_call(ctx, args, argc, out, super::$func)
                    }
                }
            )*
            $($(
                #[allow(non_snake_case)]
                mod $afunc {
                    pub extern "C" fn __lv_export_async(
                        ctx: *mut $crate::abi::LvContext,
                        args: *const $crate::abi::LvHandle,
                        argc: usize,
                        out: *mut $crate::abi::LvAsyncStartOut,
                    ) -> $crate::abi::LvStatus {
                        $crate::__shim_async_call(ctx, args, argc, out, super::$afunc)
                    }
                }
            )*)?
            $($(
                #[allow(non_snake_case)]
                mod $cfn {
                    pub extern "C" fn __lv_export_const(
                        ctx: *mut $crate::abi::LvContext,
                        out: *mut $crate::abi::LvHandle,
                    ) -> $crate::abi::LvStatus {
                        $crate::__shim_const(ctx, out, super::$cfn)
                    }
                }
            )*)?
            static __LV_EXPORTS: $crate::__PluginExports = $crate::__PluginExports(&[
                $(
                    $crate::abi::LvExportDesc {
                        name_ptr: $fname.as_ptr(),
                        name_len: $fname.len(),
                        kind: $crate::abi::LV_EXPORT_FUNCTION,
                        arity: $arity,
                        func: Some($func::__lv_export),
                        async_func: None,
                        make_constant: None,
                    },
                )*
                $($(
                    $crate::abi::LvExportDesc {
                        name_ptr: $aname.as_ptr(),
                        name_len: $aname.len(),
                        kind: $crate::abi::LV_EXPORT_ASYNC_FUNCTION,
                        arity: $aarity,
                        func: None,
                        async_func: Some($afunc::__lv_export_async),
                        make_constant: None,
                    },
                )*)?
                $($(
                    $crate::abi::LvExportDesc {
                        name_ptr: $cname.as_ptr(),
                        name_len: $cname.len(),
                        kind: $crate::abi::LV_EXPORT_CONSTANT,
                        arity: $crate::arity::any(),
                        func: None,
                        async_func: None,
                        make_constant: Some($cfn::__lv_export_const),
                    },
                )*)?
            ]);
            #[unsafe(no_mangle)]
            pub extern "C" fn lv_plugin_entry_v1(
                host: *const $crate::abi::LvHostApi,
                out: *mut $crate::abi::LvModuleDesc,
            ) -> $crate::abi::LvStatus {
                let __lv_host_types: Vec<$crate::abi::LvHostTypeDesc> = vec![
                    $( $( $crate::__register_host_type($ht()), )* )?
                ];
                let __lv_host_types: &'static [$crate::abi::LvHostTypeDesc] =
                    Box::leak(__lv_host_types.into_boxed_slice());
                $crate::__plugin_entry(host, out, $name, __LV_EXPORTS.0, __lv_host_types)
            }
        };
    };
}
