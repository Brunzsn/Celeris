//! Host-side C ABI implementation: reference-counted value handle boxes,
//! call-context/error state, and the static [`LvHostApi`] function table.

use levitas_abi::*;
use levitas_core::host::{HostContext, HostError, NativeClosure, NativeResult};
use levitas_core::{Number, Value};
use std::cell::Cell;
use std::ffi::c_void;

/// Heap box behind one opaque [`LvHandle`]. The host exclusively allocates
/// and frees these boxes; plugin code only manipulates reference counts via
/// the host API.
pub(crate) struct ValueBox {
    pub(crate) value: Value,
    refs: Cell<usize>,
}

pub(crate) fn box_value(value: Value) -> LvHandle {
    let boxed = Box::new(ValueBox { value, refs: Cell::new(1) });
    Box::into_raw(boxed) as LvHandle
}

#[inline]
unsafe fn handle_box<'a>(handle: LvHandle) -> &'a ValueBox {
    unsafe { &*(handle as *const ValueBox) }
}

/// Clone the value behind a non-null handle without changing its refcount.
pub(crate) fn clone_handle_value(handle: LvHandle) -> Value {
    if handle.is_null() {
        Value::None
    } else {
        unsafe { handle_box(handle).value.clone() }
    }
}

/// Consume one owned reference from `handle` and return its value.
pub(crate) fn take_handle_value(handle: LvHandle) -> Value {
    let value = clone_handle_value(handle);
    value_release(handle);
    value
}

/// Concrete layout behind the ABI's opaque [`LvContext`] pointer. Created on
/// the stack for exactly one plugin invocation (or constant factory call).
pub(crate) struct HostCallContext<'a> {
    /// Borrowed engine context for the active invocation; valid only for the
    /// duration of the call that owns this [`HostCallContext`].
    host: *mut (dyn HostContext + 'a),
    /// Last error recorded by a host helper or by plugin error reporting.
    pub(crate) last_error: Option<(String, String)>,
}

fn store_error(cctx: &mut HostCallContext<'_>, kind: &str, message: &str) {
    cctx.last_error = Some((kind.to_string(), message.to_string()));
}

fn bytes_from_raw<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        // SAFETY: callers are the host/plugin ABI with a (ptr, len) slice
        // valid for the duration of this call; null cases are handled above.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

fn text_from_raw<'a>(ptr: *const u8, len: usize) -> &'a str {
    match std::str::from_utf8(bytes_from_raw(ptr, len)) {
        Ok(text) => text,
        Err(_) => "",
    }
}

fn lossy_from_raw(ptr: *const u8, len: usize) -> String {
    String::from_utf8_lossy(bytes_from_raw(ptr, len)).into_owned()
}

// ---------------------------------------------------------------------------
// Value constructors
// ---------------------------------------------------------------------------

extern "C" fn value_new_none() -> LvHandle {
    box_value(Value::None)
}

extern "C" fn value_new_bool(value: u8) -> LvHandle {
    box_value(Value::Bool(value != 0))
}

extern "C" fn value_new_int(value: i64) -> LvHandle {
    box_value(Value::int(value))
}

extern "C" fn value_new_float(value: f64) -> LvHandle {
    box_value(Value::float(value))
}

extern "C" fn value_new_str(ptr: *const u8, len: usize) -> LvHandle {
    let bytes = bytes_from_raw(ptr, len);
    let value = match std::str::from_utf8(bytes) {
        Ok(text) => Value::str(text),
        Err(_) => Value::str_owned(String::from_utf8_lossy(bytes).into_owned()),
    };
    box_value(value)
}

extern "C" fn value_new_bytes(ptr: *const u8, len: usize) -> LvHandle {
    box_value(Value::bytes(bytes_from_raw(ptr, len).to_vec()))
}

extern "C" fn value_new_error(
    kind_ptr: *const u8,
    kind_len: usize,
    message_ptr: *const u8,
    message_len: usize,
) -> LvHandle {
    box_value(Value::error(
        lossy_from_raw(kind_ptr, kind_len),
        lossy_from_raw(message_ptr, message_len),
    ))
}

extern "C" fn value_new_list(items: *const LvHandle, len: usize) -> LvHandle {
    let mut values = Vec::with_capacity(len);
    if len > 0 && !items.is_null() {
        // SAFETY: the plugin passes an array of `len` handles valid for the
        // duration of this call. Null item handles defensively become none.
        let handles = unsafe { std::slice::from_raw_parts(items, len) };
        for handle in handles {
            values.push(clone_handle_value(*handle));
        }
    }
    box_value(Value::list(values))
}

extern "C" fn value_new_map(
    ctx: *mut LvContext,
    pairs: *const LvPair,
    len: usize,
    out: *mut LvHandle,
) -> LvStatus {
    if ctx.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out is a host-provided out-pointer checked non-null above.
    unsafe { *out = std::ptr::null_mut() };
    let mut values = Vec::with_capacity(len);
    if len > 0 && !pairs.is_null() {
        // SAFETY: the plugin passes an array of `len` pairs valid for the
        // duration of this call.
        let pairs = unsafe { std::slice::from_raw_parts(pairs, len) };
        for pair in pairs {
            values.push((clone_handle_value(pair.key), clone_handle_value(pair.value)));
        }
    }
    match Value::map(values) {
        Ok(value) => {
            // SAFETY: out checked non-null above.
            unsafe { *out = box_value(value) };
            LV_OK
        }
        Err(error) => {
            // SAFETY: ctx checked non-null above.
            let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

// ---------------------------------------------------------------------------
// Handle lifetime and introspection
// ---------------------------------------------------------------------------

extern "C" fn value_retain(handle: LvHandle) -> LvHandle {
    if !handle.is_null() {
        // SAFETY: non-null handles must be host-allocated boxes.
        let boxed = unsafe { handle_box(handle) };
        boxed.refs.set(boxed.refs.get().saturating_add(1));
    }
    handle
}

extern "C" fn value_release(handle: LvHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: non-null handles must be host-allocated boxes with a live
    // reference count owned by the caller.
    unsafe {
        let boxed = handle as *mut ValueBox;
        let remaining = (*boxed).refs.get();
        if remaining <= 1 {
            drop(Box::from_raw(boxed));
        } else {
            (*boxed).refs.set(remaining - 1);
        }
    }
}

extern "C" fn value_tag(handle: LvHandle) -> u32 {
    if handle.is_null() {
        return LV_TAG_OTHER;
    }
    // SAFETY: non-null handles must be host-allocated boxes.
    let value = unsafe { &handle_box(handle).value };
    match value {
        Value::None => LV_TAG_NONE,
        Value::Bool(_) => LV_TAG_BOOL,
        Value::Number(Number::Int(_)) => LV_TAG_INT,
        Value::Number(Number::Float(_)) => LV_TAG_FLOAT,
        Value::Str(_) => LV_TAG_STRING,
        Value::Bytes(_) => LV_TAG_BYTES,
        Value::List(_) => LV_TAG_LIST,
        Value::Map(_) => LV_TAG_MAP,
        Value::Host(_) => LV_TAG_HOST,
        Value::NativeFunction(_) | Value::VmFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_) => {
            LV_TAG_FUNCTION
        }
        Value::Module(_) => LV_TAG_MODULE,
        Value::Error(_) => LV_TAG_ERROR,
        _ => LV_TAG_OTHER,
    }
}

extern "C" fn value_type_name(handle: LvHandle, out_ptr: *mut *const u8, out_len: *mut usize) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null handles/out pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    let name = value.type_name();
    unsafe {
        *out_ptr = name.as_ptr();
        *out_len = name.len();
    }
    LV_OK
}

extern "C" fn value_as_bool(handle: LvHandle, out: *mut u8) -> LvStatus {
    if handle.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_bool() {
        Ok(v) => {
            unsafe { *out = u8::from(v) };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_as_int(handle: LvHandle, out: *mut i64) -> LvStatus {
    if handle.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_i64() {
        Ok(v) => {
            unsafe { *out = v };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_as_float(handle: LvHandle, out: *mut f64) -> LvStatus {
    if handle.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_f64() {
        Ok(v) => {
            unsafe { *out = v };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_as_str(handle: LvHandle, out_ptr: *mut *const u8, out_len: *mut usize) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_str() {
        Ok(text) => {
            unsafe {
                *out_ptr = text.as_ptr();
                *out_len = text.len();
            }
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_as_bytes(handle: LvHandle, out_ptr: *mut *const u8, out_len: *mut usize) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_bytes() {
        Ok(bytes) => {
            unsafe {
                *out_ptr = bytes.as_ptr();
                *out_len = bytes.len();
            }
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_list_len(handle: LvHandle, out_len: *mut usize) -> LvStatus {
    if handle.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_list_slice() {
        Ok(items) => {
            unsafe { *out_len = items.len() };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_list_get(handle: LvHandle, index: usize, out: *mut LvHandle) -> LvStatus {
    if handle.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_list_slice() {
        Ok(items) => match items.get(index) {
            Some(item) => {
                unsafe { *out = box_value(item.clone()) };
                LV_OK
            }
            None => LV_ERR_RANGE,
        },
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_map_len(handle: LvHandle, out_len: *mut usize) -> LvStatus {
    if handle.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_map_slice() {
        Ok(pairs) => {
            unsafe { *out_len = pairs.len() };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}

extern "C" fn value_map_get(
    handle: LvHandle,
    index: usize,
    key_out: *mut LvHandle,
    value_out: *mut LvHandle,
) -> LvStatus {
    if handle.is_null() || key_out.is_null() || value_out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: non-null pointers checked above.
    let value = unsafe { &handle_box(handle).value };
    match value.as_map_slice() {
        Ok(pairs) => match pairs.get(index) {
            Some((key, item)) => {
                unsafe {
                    *key_out = box_value(key.clone());
                    *value_out = box_value(item.clone());
                }
                LV_OK
            }
            None => LV_ERR_RANGE,
        },
        Err(_) => LV_ERR_TYPE,
    }
}

// ---------------------------------------------------------------------------
// Host context bridge
// ---------------------------------------------------------------------------

extern "C" fn ctx_call(
    ctx: *mut LvContext,
    callee: LvHandle,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
) -> LvStatus {
    if ctx.is_null() || callee.is_null() || out.is_null() || (argc > 0 && args.is_null()) {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx/out/handles come from the active host boundary.
    unsafe { *out = std::ptr::null_mut() };
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    let callee_value = clone_handle_value(callee);
    let mut arg_values = Vec::with_capacity(argc);
    if argc > 0 {
        let handles = unsafe { std::slice::from_raw_parts(args, argc) };
        for handle in handles {
            arg_values.push(clone_handle_value(*handle));
        }
    }
    let result = unsafe { (&mut *cctx.host).call(&callee_value, &arg_values) };
    match result {
        Ok(value) => {
            unsafe { *out = box_value(value) };
            LV_OK
        }
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_check_cancelled(ctx: *mut LvContext) -> LvStatus {
    if ctx.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx comes from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    match unsafe { (&mut *cctx.host).check_cancelled() } {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_interpreter_id(ctx: *mut LvContext) -> u64 {
    if ctx.is_null() {
        return 0;
    }
    // SAFETY: ctx comes from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    unsafe { (&*cctx.host).interpreter_id() }
}

extern "C" fn ctx_write_stdout(ctx: *mut LvContext, ptr: *const u8, len: usize) -> LvStatus {
    if ctx.is_null() || (len > 0 && ptr.is_null()) {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx/slice come from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    let text = text_from_raw(ptr, len);
    match unsafe { (&mut *cctx.host).write_stdout(text) } {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_flush_stdout(ctx: *mut LvContext) -> LvStatus {
    if ctx.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx comes from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    match unsafe { (&mut *cctx.host).flush_stdout() } {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_write_stderr(ctx: *mut LvContext, ptr: *const u8, len: usize) -> LvStatus {
    if ctx.is_null() || (len > 0 && ptr.is_null()) {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx/slice come from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    let text = text_from_raw(ptr, len);
    match unsafe { (&mut *cctx.host).write_stderr(text) } {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_flush_stderr(ctx: *mut LvContext) -> LvStatus {
    if ctx.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx comes from the active host boundary.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    match unsafe { (&mut *cctx.host).flush_stderr() } {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn error_set(
    ctx: *mut LvContext,
    kind_ptr: *const u8,
    kind_len: usize,
    message_ptr: *const u8,
    message_len: usize,
) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: ctx from the active host boundary; slices validated by helper.
    let cctx = unsafe { &mut *(ctx as *mut HostCallContext<'_>) };
    let kind = lossy_from_raw(kind_ptr, kind_len);
    let message = lossy_from_raw(message_ptr, message_len);
    cctx.last_error = Some((kind, message));
}

extern "C" fn error_get(
    ctx: *mut LvContext,
    kind_ptr: *mut *const u8,
    kind_len: *mut usize,
    message_ptr: *mut *const u8,
    message_len: *mut usize,
) -> LvStatus {
    if ctx.is_null() || kind_ptr.is_null() || kind_len.is_null() || message_ptr.is_null() || message_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: ctx/out pointers checked above.
    let cctx = unsafe { &*(ctx as *const HostCallContext<'_>) };
    let Some((kind, message)) = &cctx.last_error else {
        return LV_ERR_NOT_FOUND;
    };
    unsafe {
        *kind_ptr = kind.as_ptr();
        *kind_len = kind.len();
        *message_ptr = message.as_ptr();
        *message_len = message.len();
    }
    LV_OK
}

/// Static host API table passed to plugin entry points. Contains only
/// function pointers as fields, so the table is safe to share across threads.
pub(crate) static HOST_API: LvHostApi = LvHostApi {
    abi_version: LV_ABI_VERSION,
    _reserved: 0,
    size: std::mem::size_of::<LvHostApi>(),
    value_new_none,
    value_new_bool,
    value_new_int,
    value_new_float,
    value_new_str,
    value_new_bytes,
    value_new_error,
    value_new_list,
    value_new_map,
    value_retain,
    value_release,
    value_tag,
    value_type_name,
    value_as_bool,
    value_as_int,
    value_as_float,
    value_as_str,
    value_as_bytes,
    value_list_len,
    value_list_get,
    value_map_len,
    value_map_get,
    ctx_call,
    ctx_check_cancelled,
    ctx_interpreter_id,
    ctx_write_stdout,
    ctx_flush_stdout,
    ctx_write_stderr,
    ctx_flush_stderr,
    error_set,
    error_get,
};

fn context_error(cctx: &mut HostCallContext<'_>, fallback: String) -> HostError {
    match cctx.last_error.take() {
        Some((kind, message)) => HostError::new(kind, message),
        None => HostError::host(fallback),
    }
}

/// Invoke a plugin synchronous export with core values, converting arguments
/// to owned handles and consuming the returned handle.
pub(crate) fn invoke_native_export(
    func: LvNativeFn,
    qualified_name: &str,
    host_ctx: &mut dyn HostContext,
    args: &[Value],
) -> NativeResult {
    let arg_handles: Vec<LvHandle> = args.iter().map(|value| box_value(value.clone())).collect();
    let mut out: LvHandle = std::ptr::null_mut();
    let host_ptr: *mut (dyn HostContext + '_) = host_ctx;
    let mut cctx = HostCallContext {
        host: host_ptr,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext<'_> as *mut LvContext;
    // SAFETY: ctx_ptr points to the live stack context for this call; the
    // argument array is valid for the call. Argument handle ownership is
    // transferred to the callee per the ABI contract.
    let status = func(ctx_ptr, arg_handles.as_ptr(), arg_handles.len(), &mut out);
    if status == LV_OK {
        if out.is_null() {
            Err(HostError::host(format!(
                "native plugin function '{}' returned no value",
                qualified_name
            )))
        } else {
            Ok(take_handle_value(out))
        }
    } else {
        if !out.is_null() {
            // Defensive cleanup if a raw plugin wrote an out handle and then
            // returned a non-OK status; the SDK never does this.
            value_release(out);
        }
        Err(context_error(
            &mut cctx,
            format!("native plugin function '{}' failed without reporting an error", qualified_name),
        ))
    }
}

/// Invoke a plugin constant factory once for the active interpreter.
pub(crate) fn invoke_const_export(
    maker: LvConstFn,
    qualified_name: &str,
    host_ctx: &mut dyn HostContext,
) -> NativeResult {
    let mut out: LvHandle = std::ptr::null_mut();
    let host_ptr: *mut (dyn HostContext + '_) = host_ctx;
    let mut cctx = HostCallContext {
        host: host_ptr,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext<'_> as *mut LvContext;
    // SAFETY: ctx_ptr points to the live stack context for this call.
    let status = maker(ctx_ptr, &mut out);
    if status == LV_OK {
        if out.is_null() {
            Err(HostError::host(format!(
                "native plugin constant '{}' returned no value",
                qualified_name
            )))
        } else {
            Ok(take_handle_value(out))
        }
    } else {
        if !out.is_null() {
            value_release(out);
        }
        Err(context_error(
            &mut cctx,
            format!("native plugin constant '{}' failed without reporting an error", qualified_name),
        ))
    }
}

// Keep the closure type visible to module.rs without exposing internals.
pub(crate) fn make_native_closure<F>(func: F) -> NativeClosure
where
    F: Fn(&mut dyn HostContext, &[Value]) -> NativeResult + 'static,
{
    NativeClosure::new(func)
}

#[allow(dead_code)]
fn _assert_handle_layout(_: *mut c_void) {}
