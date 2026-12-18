//! Safe Rust SDK for authoring dynamically loaded Levitas native plugins
//! (SPEC 10.8).
//!
//! A plugin crate depends only on this SDK and builds as a `cdylib`. It
//! declares one module and its exports with [`export_module!`]:
//!
//! ```ignore
//! use levitas_plugin::{arity, export_module, Context, NativeResult, Value};
//!
//! fn add(_ctx: &mut Context, args: &[Value]) -> NativeResult {
//!     Ok(Value::int(args[0].as_int()? + args[1].as_int()?))
//! }
//!
//! export_module! {
//!     name = "mytest",
//!     functions = {
//!         "add" => arity::exact(2) => add,
//!     },
//! }
//! ```
//!
//! The macro generates the single C ABI entry symbol
//! `lv_plugin_entry_v1` and catches panics at the boundary, turning them
//! into catchable `"host"` errors. Values are owned reference-counted
//! handles mirroring the language's value model; arguments are borrowed as
//! `&[Value]`, clones retain, and returns transfer ownership to the host.
//! The SDK's surface mirrors the core host API (`Context`, `Value`,
//! `NativeResult`) without depending on `levitas-core` or the engine.

use levitas_abi::*;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};

pub use levitas_abi as abi;
pub use levitas_abi::LvArity as Arity;
pub use levitas_abi::LV_ABI_VERSION;

/// Const constructors for export arity metadata in [`export_module!`].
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
fn host_api() -> &'static LvHostApi {
    let ptr = HOST_API.load(Ordering::Acquire);
    assert!(!ptr.is_null(), "Levitas plugin host API used before entry point");
    // SAFETY: the host passes a static function table to the entry point and
    // keeps it valid for the process lifetime (SPEC 10.8 ABI).
    unsafe { &*ptr }
}

#[inline]
fn host_api_raw() -> *const LvHostApi {
    HOST_API.load(Ordering::Acquire)
}

/// Error returned from a plugin export: a stable Levitas error kind plus a
/// human-readable message. Returning an error raises a catchable error value
/// at the script call site with the same kind and message.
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

/// Result alias used across the SDK. Defaults the success type to [`Value`]
/// so export functions can simply write `-> NativeResult`.
pub type Result<T = Value> = std::result::Result<T, Error>;

/// Return type of a plugin export function.
pub type NativeResult = Result<Value>;

fn type_error(expected: &str, got: &str) -> Error {
    Error::type_error(format!("expected {}, got {}", expected, got))
}

/// Owned, reference-counted Levitas value handle.
///
/// `Value` is the plugin-side mirror of `levitas_core::Value`. Cloning
/// retains the underlying handle; dropping releases one reference; returning a
/// value from an export transfers its reference to the host.
pub struct Value {
    ptr: LvHandle,
}

impl Value {
    /// Take ownership of an owned handle returned by the host.
    fn own(ptr: LvHandle) -> Self {
        assert!(!ptr.is_null(), "host returned a null value handle");
        Value { ptr }
    }

    /// Borrow a handle whose ownership was transferred to us (argument shim).
    ///
    /// # Safety
    /// `ptr` must be a non-null owned handle whose reference count is being
    /// transferred to the returned `Value`.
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
    /// Create a list by cloning each value into the host list value.
    pub fn list(items: Vec<Value>) -> Self {
        let handles: Vec<LvHandle> = items.iter().map(|item| item.ptr).collect();
        Self::own((host_api().value_new_list)(handles.as_ptr(), handles.len()))
    }
    /// Construct a checked map value through the active context (rejects
    /// NaN-containing keys and folds duplicate equal keys).
    pub fn map(ctx: &mut Context, pairs: Vec<(Value, Value)>) -> Result<Value> {
        ctx.map(pairs)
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
        // SAFETY: host reports a valid UTF-8 type name borrowing storage that
        // lives at least as long as this value handle (&self borrow).
        let bytes = unsafe { std::slice::from_raw_parts(if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr }, len) };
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
    /// Alias matching the core host API conversion name.
    pub fn as_i64(&self) -> Result<i64> {
        self.as_int()
    }
    /// Alias matching the core host API conversion name.
    pub fn as_f64(&self) -> Result<f64> {
        self.as_float()
    }
    pub fn as_str(&self) -> Result<&str> {
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: usize = 0;
        if (host_api().value_as_str)(self.ptr, &mut ptr, &mut len) == LV_OK {
            let bytes = unsafe { std::slice::from_raw_parts(if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr }, len) };
            std::str::from_utf8(bytes).map_err(|_| Error::host("host returned non-UTF-8 string value"))
        } else {
            Err(type_error("string", self.type_name()))
        }
    }
    pub fn as_bytes(&self) -> Result<&[u8]> {
        let mut ptr: *const u8 = std::ptr::null();
        let mut len: usize = 0;
        if (host_api().value_as_bytes)(self.ptr, &mut ptr, &mut len) == LV_OK {
            Ok(unsafe { std::slice::from_raw_parts(if len == 0 { std::ptr::NonNull::dangling().as_ptr() } else { ptr }, len) })
        } else {
            Err(type_error("bytes", self.type_name()))
        }
    }
    /// Alias matching the core host API conversion name.
    pub fn as_string(&self) -> Result<String> {
        self.as_str().map(str::to_string)
    }
    /// Alias matching the core host API conversion name.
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
            // SAFETY: api points to the host's static table for process
            // lifetime; value_release only touches the host-owned box.
            (unsafe { &*api }.value_release)(self.ptr);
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

/// Plugin-side view of the active host call context.
///
/// Each export invocation receives `&mut Context`; the borrow guarantees the
/// context cannot escape the call. It exposes the supported slice of the
/// core `HostContext` window (calling script callables, cancellation
/// checks, interpreter id, standard-stream writes) plus checked map
/// construction.
pub struct Context {
    raw: *mut LvContext,
}

/// Alias matching the core host API naming.
pub type HostContext = Context;

impl Context {
    fn error_from_status(&mut self, status: LvStatus, fallback: &str) -> Error {
        if status != LV_ERR_PLUGIN {
            return Error::host(format!("{} (status {})", fallback, status));
        }
        let api = host_api();
        let mut kind_ptr: *const u8 = std::ptr::null();
        let mut kind_len: usize = 0;
        let mut message_ptr: *const u8 = std::ptr::null();
        let mut message_len: usize = 0;
        let got = (api.error_get)(
            self.raw,
            &mut kind_ptr,
            &mut kind_len,
            &mut message_ptr,
            &mut message_len,
        );
        if got == LV_OK {
            let kind = bytes_to_string(kind_ptr, kind_len);
            let message = bytes_to_string(message_ptr, message_len);
            Error::new(kind, message)
        } else {
            Error::host(fallback)
        }
    }

    /// Call a Levitas callable value with positional arguments (SPEC 10.6
    /// `HostContext::call`). A runtime error from the callee is returned as
    /// an [`Error`] with the same kind and message; returning it unchanged
    /// re-raises an equal error value in the script.
    pub fn call(&mut self, callee: &Value, args: &[Value]) -> Result<Value> {
        let handles: Vec<LvHandle> = args.iter().map(|arg| arg.ptr).collect();
        let mut out: LvHandle = null_mut();
        let status = (host_api().ctx_call)(
            self.raw,
            callee.ptr,
            handles.as_ptr(),
            handles.len(),
            &mut out,
        );
        if status == LV_OK && !out.is_null() {
            Ok(Value::own(out))
        } else if status == LV_OK {
            Err(Error::host("host call returned no value"))
        } else {
            Err(self.error_from_status(status, "host call failed"))
        }
    }

    /// Report whether cooperative cancellation is currently deliverable;
    /// returns the catchable `"cancelled"` error when an unmasked request is
    /// pending.
    pub fn check_cancelled(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_check_cancelled)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(self.error_from_status(status, "cancellation check failed"))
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
            Err(self.error_from_status(status, "write_stdout failed"))
        }
    }

    pub fn flush_stdout(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_flush_stdout)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(self.error_from_status(status, "flush_stdout failed"))
        }
    }

    pub fn write_stderr(&mut self, text: &str) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_write_stderr)(self.raw, text.as_ptr(), text.len());
        if status == LV_OK {
            Ok(())
        } else {
            Err(self.error_from_status(status, "write_stderr failed"))
        }
    }

    pub fn flush_stderr(&mut self) -> std::result::Result<(), Error> {
        let status = (host_api().ctx_flush_stderr)(self.raw);
        if status == LV_OK {
            Ok(())
        } else {
            Err(self.error_from_status(status, "flush_stderr failed"))
        }
    }

    /// Construct a checked map value (rejects NaN-containing keys, folds
    /// duplicate equal keys) with exact host error reporting.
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
        if status == LV_OK && !out.is_null() {
            Ok(Value::own(out))
        } else if status == LV_OK {
            Err(Error::host("map construction returned no value"))
        } else {
            Err(self.error_from_status(status, "map construction failed"))
        }
    }
}

fn bytes_to_string(ptr: *const u8, len: usize) -> String {
    if len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Hidden helper used by the generated export shims: copies an error into
/// the host call context so the host can raise it.
#[doc(hidden)]
pub fn report_error(ctx: *mut LvContext, error: &Error) {
    let api_ptr = host_api_raw();
    if api_ptr.is_null() || ctx.is_null() {
        return;
    }
    // SAFETY: api_ptr is the host's static table; ctx is the active call's
    // opaque context pointer; slices live for this call.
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

/// Hidden helper called by macro-generated export shims.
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
    // SAFETY: out is the host-provided out-pointer checked above.
    unsafe { *out = null_mut() };
    let mut values = Vec::with_capacity(argc);
    if argc > 0 {
        // SAFETY: the host passes an owned handle array of argc entries for
        // this invocation; handle ownership transfers to the callee.
        let handles = unsafe { std::slice::from_raw_parts(args, argc) };
        for &handle in handles {
            if handle.is_null() {
                drop(values);
                return LV_ERR_INVALID;
            }
            // SAFETY: non-null handle ownership transferred by host; each
            // argument is moved into an owned Value and released on drop.
            values.push(unsafe { Value::from_raw(handle) });
        }
    }
    let mut context = Context { raw: ctx };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        func(&mut context, &values)
    }));
    match outcome {
        Ok(Ok(value)) => {
            let raw = value.into_raw();
            // SAFETY: out checked non-null above; returned handle owns one ref.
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

/// Hidden helper called by macro-generated constant factory shims.
#[doc(hidden)]
pub fn __shim_const<F>(ctx: *mut LvContext, out: *mut LvHandle, func: F) -> LvStatus
where
    F: FnOnce(&mut Context) -> NativeResult,
{
    if ctx.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out checked non-null above.
    unsafe { *out = null_mut() };
    let mut context = Context { raw: ctx };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(&mut context)));
    match outcome {
        Ok(Ok(value)) => {
            let raw = value.into_raw();
            // SAFETY: out checked non-null above.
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

/// Hidden static export wrapper: raw pointer-containing descriptors are not
/// `Sync`, but the array is immutable plugin-static metadata only read by the
/// host during entry validation.
#[doc(hidden)]
pub struct __PluginExports(pub &'static [LvExportDesc]);
// SAFETY: the wrapped descriptors are immutable static metadata; the host
// copies and validates them during the entry call, and plugin functions are
// never invoked through the table directly by the SDK.
unsafe impl Sync for __PluginExports {}
unsafe impl Send for __PluginExports {}

/// Hidden ABI entry implementation used by [`export_module!`].
#[doc(hidden)]
pub fn __plugin_entry(
    host: *const LvHostApi,
    out: *mut LvModuleDesc,
    name: &'static str,
    exports: &'static [LvExportDesc],
) -> LvStatus {
    if out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out checked non-null above; host owns the storage and passes a
    // zeroed descriptor.
    let desc = unsafe { &mut *out };
    desc.struct_size = std::mem::size_of::<LvModuleDesc>();
    desc.abi_version = LV_ABI_VERSION;
    desc._reserved = 0;
    desc.name_ptr = name.as_ptr();
    desc.name_len = name.len();
    desc.exports_ptr = exports.as_ptr();
    desc.exports_len = exports.len();
    if host.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: host is non-null and points to the host's static table; table
    // fields are checked before storing the pointer or reading more.
    let host_ref = unsafe { &*host };
    if host_ref.abi_version != LV_ABI_VERSION || host_ref.size < std::mem::size_of::<LvHostApi>() {
        return LV_ERR_ABI;
    }
    HOST_API.store(host as *mut LvHostApi, Ordering::Release);
    LV_OK
}

/// Declare a plugin module and its exports. Must be invoked once at module
/// scope in a `cdylib` crate; generates the exported `lv_plugin_entry_v1`
/// symbol plus per-export C ABI shims.
///
/// Syntax:
/// ```ignore
/// levitas_plugin::export_module! {
///     name = "mytest",
///     functions = {
///         "add" => levitas_plugin::arity::exact(2) => add,
///         "noargs" => levitas_plugin::arity::any() => noargs,
///     },
///     // optional constants: maker functions take (&mut Context) -> NativeResult
///     constants = {
///         "VERSION" => version,
///     },
/// }
/// ```
///
/// Each function identifier must name a function with signature
/// `fn(&mut Context, &[Value]) -> NativeResult`; each constant maker has
/// signature `fn(&mut Context) -> NativeResult`.
#[macro_export]
macro_rules! export_module {
    (
        name = $name:expr,
        functions = { $($fname:literal => $arity:expr => $func:ident),* $(,)? }
        $(, constants = { $($cname:literal => $cfn:ident),* $(,)? })?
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
                        make_constant: None,
                    },
                )*
                $($(
                    $crate::abi::LvExportDesc {
                        name_ptr: $cname.as_ptr(),
                        name_len: $cname.len(),
                        kind: $crate::abi::LV_EXPORT_CONSTANT,
                        arity: $crate::arity::any(),
                        func: None,
                        make_constant: Some($cfn::__lv_export_const),
                    },
                )*)?
            ]);
            #[unsafe(no_mangle)]
            pub extern "C" fn lv_plugin_entry_v1(
                host: *const $crate::abi::LvHostApi,
                out: *mut $crate::abi::LvModuleDesc,
            ) -> $crate::abi::LvStatus {
                $crate::__plugin_entry(host, out, $name, __LV_EXPORTS.0)
            }
        };
    };
}
