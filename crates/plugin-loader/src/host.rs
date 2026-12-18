//! Host-side C ABI implementation: value handle boxes, call contexts,
//! callbacks/wakers, plugin host types, async ops, and the static LvHostApi.

use crate::module::{HostTypeDef, HostTypeRuntime, PluginModuleInner};
use levitas_abi::*;
use levitas_core::host::{
    AsyncNativeStart, Callback, HostContext, HostError, HostOp, HostOpContext, HostType,
    NativeResult, Poll, TransferPolicy,
};
use levitas_core::{Number, Value};
use std::any::Any;
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Value boxes and call context
// ---------------------------------------------------------------------------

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

pub(crate) fn clone_handle_value(handle: LvHandle) -> Value {
    if handle.is_null() {
        Value::None
    } else {
        unsafe { handle_box(handle).value.clone() }
    }
}

pub(crate) fn take_handle_value(handle: LvHandle) -> Value {
    let value = clone_handle_value(handle);
    value_release(handle);
    value
}

/// Concrete layout behind the opaque LvContext pointer.
pub(crate) struct HostCallContext {
    /// Active engine context, absent during host-operation poll and
    /// engine-neutral host-type callbacks (display/hash/step/close/...).
    host: Option<*mut dyn HostContext>,
    /// Defining plugin module, valid for the duration of the call.
    module: *const PluginModuleInner,
    /// Active host-operation poll context, when polling a plugin op.
    op_ctx: Option<*const HostOpContext>,
    /// Owned waker handle handed to the plugin during one poll call.
    op_waker: Option<*mut c_void>,
    last_error: Option<(String, String)>,
}

fn host_raw(host: &mut dyn HostContext) -> *mut dyn HostContext {
    let raw: *mut (dyn HostContext + '_) = host;
    // SAFETY: the raw pointer is only dereferenced for the duration of the
    // host API call while the original mutable borrow is live; the object
    // lifetime is erased from the raw pointer representation only.
    unsafe { std::mem::transmute::<*mut (dyn HostContext + '_), *mut dyn HostContext>(raw) }
}

fn module_raw(module: &PluginModuleInner) -> *const PluginModuleInner {
    module as *const PluginModuleInner
}

fn module_ref<'a>(cctx: &HostCallContext) -> &'a PluginModuleInner {
    // SAFETY: HostCallContext is stack-scoped to calls whose caller keeps the
    // module Arc alive for the entire call.
    unsafe { &*cctx.module }
}

fn store_error(cctx: &mut HostCallContext, kind: &str, message: &str) {
    cctx.last_error = Some((kind.to_string(), message.to_string()));
}

fn context_error(cctx: &mut HostCallContext, fallback: String) -> HostError {
    match cctx.last_error.take() {
        Some((kind, message)) => HostError::new(kind, message),
        None => HostError::host(fallback),
    }
}

fn context_error_take(cctx: &mut HostCallContext, fallback: String) -> HostError {
    context_error(cctx, fallback)
}

fn bytes_from_raw<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        // SAFETY: callers pass a (ptr, len) slice valid for this call.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

fn lossy_from_raw(ptr: *const u8, len: usize) -> String {
    String::from_utf8_lossy(bytes_from_raw(ptr, len)).into_owned()
}

fn args_values(args: *const LvHandle, argc: usize) -> Option<Vec<Value>> {
    if argc == 0 {
        return Some(Vec::new());
    }
    if args.is_null() {
        return None;
    }
    // SAFETY: plugin passes argc valid handles transferred/cloned for this call.
    let handles = unsafe { std::slice::from_raw_parts(args, argc) };
    let mut out = Vec::with_capacity(argc);
    for handle in handles {
        if handle.is_null() {
            return None;
        }
        out.push(clone_handle_value(*handle));
    }
    Some(out)
}

fn ctx_handle<'a>(ctx: *mut LvContext) -> Option<&'a mut HostCallContext> {
    if ctx.is_null() {
        None
    } else {
        // SAFETY: ctx points to a live HostCallContext on the driver stack.
        Some(unsafe { &mut *(ctx as *mut HostCallContext) })
    }
}

fn call_host<F>(cctx: &mut HostCallContext, f: F) -> NativeResult
where
    F: FnOnce(&mut dyn HostContext) -> NativeResult,
{
    match cctx.host {
        Some(ptr) => f(unsafe { &mut *ptr }),
        None => Err(HostError::host(
            "host context is not available in this plugin callback",
        )),
    }
}

fn finish_value_result(
    cctx: &mut HostCallContext,
    out: *mut LvHandle,
    result: NativeResult,
    fallback: &str,
) -> LvStatus {
    if out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    match result {
        Ok(value) => {
            unsafe { *out = box_value(value) };
            LV_OK
        }
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            let _ = fallback;
            LV_ERR_PLUGIN
        }
    }
}

fn host_value_call(
    ctx: *mut LvContext,
    out: *mut LvHandle,
    fallback: &str,
    op: impl FnOnce(&mut dyn HostContext) -> NativeResult,
) -> LvStatus {
    if ctx.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    let cctx = ctx_handle(ctx).expect("checked ctx non-null");
    let result = call_host(cctx, op);
    finish_value_result(cctx, out, result, fallback)
}

// ---------------------------------------------------------------------------
// Value constructors/getters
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
        // SAFETY: array of len handles valid for this call.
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
    // SAFETY: out checked non-null.
    unsafe { *out = null_mut() };
    let mut values = Vec::with_capacity(len);
    if len > 0 && !pairs.is_null() {
        // SAFETY: pair array valid for this call.
        let pairs = unsafe { std::slice::from_raw_parts(pairs, len) };
        for pair in pairs {
            values.push((clone_handle_value(pair.key), clone_handle_value(pair.value)));
        }
    }
    let cctx = ctx_handle(ctx).expect("checked ctx non-null");
    match Value::map(values) {
        Ok(value) => {
            // SAFETY: out checked non-null above.
            unsafe { *out = box_value(value) };
            LV_OK
        }
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn value_retain(handle: LvHandle) -> LvHandle {
    if !handle.is_null() {
        // SAFETY: non-null handles are host-allocated boxes.
        let boxed = unsafe { handle_box(handle) };
        boxed.refs.set(boxed.refs.get().saturating_add(1));
    }
    handle
}

extern "C" fn value_release(handle: LvHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: non-null handle carries a live owned reference.
    unsafe {
        let raw = handle as *mut ValueBox;
        let remaining = (*raw).refs.get();
        if remaining <= 1 {
            drop(Box::from_raw(raw));
        } else {
            (*raw).refs.set(remaining - 1);
        }
    }
}

extern "C" fn value_tag(handle: LvHandle) -> u32 {
    if handle.is_null() {
        return LV_TAG_OTHER;
    }
    // SAFETY: non-null handles are host-allocated boxes.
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

extern "C" fn value_type_name(
    handle: LvHandle,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: pointers checked above.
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
    let value = unsafe { &handle_box(handle).value };
    match value.as_f64() {
        Ok(v) => {
            unsafe { *out = v };
            LV_OK
        }
        Err(_) => LV_ERR_TYPE,
    }
}
extern "C" fn value_as_str(
    handle: LvHandle,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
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
extern "C" fn value_as_bytes(
    handle: LvHandle,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
) -> LvStatus {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return LV_ERR_INVALID;
    }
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
// HostContext bridge
// ---------------------------------------------------------------------------

extern "C" fn ctx_call(
    ctx: *mut LvContext,
    callee: LvHandle,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
) -> LvStatus {
    if callee.is_null() {
        return LV_ERR_INVALID;
    }
    let Some(arg_values) = args_values(args, argc) else {
        return LV_ERR_INVALID;
    };
    let callee_value = clone_handle_value(callee);
    host_value_call(ctx, out, "host call failed", |host| {
        host.call(&callee_value, &arg_values)
    })
}

extern "C" fn ctx_check_cancelled(ctx: *mut LvContext) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    match call_host(cctx, |host| host.check_cancelled().map(|_| Value::None)) {
        Ok(_) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_interpreter_id(ctx: *mut LvContext) -> u64 {
    let Some(cctx) = ctx_handle(ctx) else {
        return 0;
    };
    match cctx.host {
        Some(ptr) => unsafe { (&*ptr).interpreter_id() },
        None => 0,
    }
}

extern "C" fn ctx_write_stdout(ctx: *mut LvContext, ptr: *const u8, len: usize) -> LvStatus {
    if len > 0 && ptr.is_null() {
        return LV_ERR_INVALID;
    }
    let text = String::from_utf8_lossy(bytes_from_raw(ptr, len)).into_owned();
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    match call_host(cctx, |host| host.write_stdout(&text).map(|_| Value::None)) {
        Ok(_) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_flush_stdout(ctx: *mut LvContext) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    match call_host(cctx, |host| host.flush_stdout().map(|_| Value::None)) {
        Ok(_) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_write_stderr(ctx: *mut LvContext, ptr: *const u8, len: usize) -> LvStatus {
    if len > 0 && ptr.is_null() {
        return LV_ERR_INVALID;
    }
    let text = String::from_utf8_lossy(bytes_from_raw(ptr, len)).into_owned();
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    match call_host(cctx, |host| host.write_stderr(&text).map(|_| Value::None)) {
        Ok(_) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_flush_stderr(ctx: *mut LvContext) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    match call_host(cctx, |host| host.flush_stderr().map(|_| Value::None)) {
        Ok(_) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn ctx_read_line(ctx: *mut LvContext, out: *mut LvBuffer) -> LvStatus {
    if out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: out checked non-null; initialize to empty buffer.
    unsafe {
        *out = LvBuffer { ptr: null_mut(), len: 0, free: None };
    }
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    let mut buf = String::new();
    let result = call_host(cctx, |host| host.read_line(&mut buf).map(|_| Value::None));
    match result {
        Ok(_) => {
            let mut bytes = buf.into_bytes();
            bytes.shrink_to_fit();
            let boxed = bytes.into_boxed_slice();
            let len = boxed.len();
            let ptr = Box::into_raw(boxed) as *mut u8;
            unsafe {
                *out = LvBuffer { ptr, len, free: Some(host_free_buffer) };
            }
            LV_OK
        }
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn host_free_buffer(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: buffers returned to plugins with this free function were
    // created by Box<[u8]>::into_raw in host code.
    unsafe {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
    }
}

extern "C" fn ctx_task_spawn(
    ctx: *mut LvContext,
    task: LvHandle,
    out: *mut LvHandle,
) -> LvStatus {
    if task.is_null() {
        return LV_ERR_INVALID;
    }
    let task_value = clone_handle_value(task);
    host_value_call(ctx, out, "task spawn failed", |host| host.task_spawn(&task_value))
}
extern "C" fn ctx_task_yield_now(ctx: *mut LvContext, out: *mut LvHandle) -> LvStatus {
    host_value_call(ctx, out, "yield failed", |host| host.task_yield_now())
}
extern "C" fn ctx_task_cancel(
    ctx: *mut LvContext,
    task: LvHandle,
    out: *mut LvHandle,
) -> LvStatus {
    if task.is_null() {
        return LV_ERR_INVALID;
    }
    let task_value = clone_handle_value(task);
    host_value_call(ctx, out, "task cancel failed", |host| host.task_cancel(&task_value))
}
extern "C" fn ctx_task_scope(
    ctx: *mut LvContext,
    callable: LvHandle,
    args: *const LvHandle,
    argc: usize,
    shielded: u8,
    out: *mut LvHandle,
) -> LvStatus {
    if callable.is_null() {
        return LV_ERR_INVALID;
    }
    let Some(arg_values) = args_values(args, argc) else {
        return LV_ERR_INVALID;
    };
    let callable_value = clone_handle_value(callable);
    host_value_call(ctx, out, "task scope failed", |host| {
        host.task_scope(&callable_value, &arg_values, shielded != 0)
    })
}
extern "C" fn ctx_channel_new(
    ctx: *mut LvContext,
    capacity: usize,
    out: *mut LvHandle,
) -> LvStatus {
    host_value_call(ctx, out, "channel creation failed", |host| {
        host.channel_new(capacity)
    })
}
extern "C" fn ctx_isolate_spawn(
    ctx: *mut LvContext,
    callable: LvHandle,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
) -> LvStatus {
    if callable.is_null() {
        return LV_ERR_INVALID;
    }
    let Some(arg_values) = args_values(args, argc) else {
        return LV_ERR_INVALID;
    };
    let callable_value = clone_handle_value(callable);
    host_value_call(ctx, out, "isolate spawn failed", |host| {
        host.isolate_spawn(&callable_value, &arg_values)
    })
}

extern "C" fn ctx_new_cell(
    ctx: *mut LvContext,
    initial: LvHandle,
    out: *mut LvHandle,
) -> LvStatus {
    if initial.is_null() {
        return LV_ERR_INVALID;
    }
    let initial_value = clone_handle_value(initial);
    let cell = Value::cell(initial_value);
    host_value_call(ctx, out, "cell creation failed", move |host| {
        host.register_cell(&cell);
        Ok(cell)
    })
}

extern "C" fn cell_get(handle: LvHandle, out: *mut LvHandle) -> LvStatus {
    if handle.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: handle/out checked above.
    let value = unsafe { &handle_box(handle).value };
    match value {
        Value::Cell(cell) => {
            unsafe { *out = box_value(cell.get()) };
            LV_OK
        }
        _ => LV_ERR_TYPE,
    }
}

extern "C" fn cell_set(handle: LvHandle, value: LvHandle) -> LvStatus {
    if handle.is_null() || value.is_null() {
        return LV_ERR_INVALID;
    }
    // SAFETY: handle/value checked above.
    let target = unsafe { &handle_box(handle).value };
    match target {
        Value::Cell(cell) => {
            cell.set(clone_handle_value(value));
            LV_OK
        }
        _ => LV_ERR_TYPE,
    }
}

// Callbacks -----------------------------------------------------------------

struct CallbackBox {
    refs: AtomicUsize,
    callback: Callback,
}

unsafe impl Send for CallbackBox {}
unsafe impl Sync for CallbackBox {}

extern "C" fn ctx_callback(
    ctx: *mut LvContext,
    callee: LvHandle,
    out: *mut *mut c_void,
) -> LvStatus {
    if callee.is_null() || out.is_null() {
        return LV_ERR_INVALID;
    }
    unsafe { *out = null_mut() };
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    let callee_value = clone_handle_value(callee);
    match cctx.host {
        Some(ptr) => {
            let callback = unsafe { (&mut *ptr).callback(&callee_value) };
            let boxed = Box::new(CallbackBox { refs: AtomicUsize::new(1), callback });
            unsafe { *out = Box::into_raw(boxed) as *mut c_void };
            LV_OK
        }
        None => {
            store_error(cctx, "host", "host context is not available in this plugin callback");
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn callback_retain(cb: *mut c_void) -> *mut c_void {
    if !cb.is_null() {
        unsafe { &*(cb as *const CallbackBox) }
            .refs
            .fetch_add(1, Ordering::SeqCst);
    }
    cb
}

extern "C" fn callback_release(cb: *mut c_void) {
    if cb.is_null() {
        return;
    }
    unsafe {
        let raw = cb as *mut CallbackBox;
        if (*raw).refs.fetch_sub(1, Ordering::SeqCst) == 1 {
            drop(Box::from_raw(raw));
        }
    }
}

extern "C" fn ctx_invoke(
    ctx: *mut LvContext,
    cb: *mut c_void,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
) -> LvStatus {
    if cb.is_null() {
        return LV_ERR_INVALID;
    }
    let Some(arg_values) = args_values(args, argc) else {
        return LV_ERR_INVALID;
    };
    // Clone the callback handle value so the box cannot be released while
    // invoked even if the plugin drops its handle reentrantly.
    let callback = unsafe { (*(cb as *const CallbackBox)).callback.clone() };
    host_value_call(ctx, out, "callback invocation failed", |host| {
        host.invoke(&callback, &arg_values)
    })
}

// Async op context and wakers ------------------------------------------------

struct WakerBox {
    refs: AtomicUsize,
    waker: levitas_core::HostWaker,
}

extern "C" fn op_ctx_waker(ctx: *mut LvContext) -> *mut c_void {
    let Some(cctx) = ctx_handle(ctx) else {
        return null_mut();
    };
    let Some(waker_ptr) = cctx.op_waker else {
        return null_mut();
    };
    let boxed = unsafe { &*(waker_ptr as *const WakerBox) };
    boxed.refs.fetch_add(1, Ordering::SeqCst);
    waker_ptr
}

extern "C" fn waker_retain(waker: *mut c_void) -> *mut c_void {
    if !waker.is_null() {
        unsafe { &*(waker as *const WakerBox) }
            .refs
            .fetch_add(1, Ordering::SeqCst);
    }
    waker
}

extern "C" fn waker_release(waker: *mut c_void) {
    if waker.is_null() {
        return;
    }
    unsafe {
        let raw = waker as *mut WakerBox;
        if (*raw).refs.fetch_sub(1, Ordering::SeqCst) == 1 {
            drop(Box::from_raw(raw));
        }
    }
}

extern "C" fn waker_wake(waker: *mut c_void) {
    if waker.is_null() {
        return;
    }
    unsafe { &*(waker as *const WakerBox) }.waker.wake();
}

extern "C" fn waker_same(a: *mut c_void, b: *mut c_void) -> u8 {
    if a == b {
        return u8::from(!a.is_null());
    }
    if a.is_null() || b.is_null() {
        return 0;
    }
    let a = unsafe { &*(a as *const WakerBox) };
    let b = unsafe { &*(b as *const WakerBox) };
    u8::from(a.waker.same_handler(&b.waker))
}

extern "C" fn op_ctx_register_pending(ctx: *mut LvContext) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    let Some(op_ctx) = cctx.op_ctx else {
        store_error(cctx, "host", "no active host-operation poll context");
        return LV_ERR_PLUGIN;
    };
    match unsafe { &*op_ctx }.register_pending() {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn op_ctx_schedule_wake_after(
    ctx: *mut LvContext,
    delay_secs: u64,
    delay_nanos: u32,
) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    let Some(op_ctx) = cctx.op_ctx else {
        store_error(cctx, "host", "no active host-operation poll context");
        return LV_ERR_PLUGIN;
    };
    if delay_nanos >= 1_000_000_000 {
        store_error(cctx, "host", "invalid delay nanoseconds");
        return LV_ERR_PLUGIN;
    }
    let delay = Duration::new(delay_secs, delay_nanos);
    match unsafe { &*op_ctx }.schedule_wake_after(delay) {
        Ok(()) => LV_OK,
        Err(error) => {
            store_error(cctx, error.kind(), error.message());
            LV_ERR_PLUGIN
        }
    }
}

extern "C" fn op_ctx_unregister_pending(ctx: *mut LvContext) {
    let Some(cctx) = ctx_handle(ctx) else {
        return;
    };
    if let Some(op_ctx) = cctx.op_ctx {
        unsafe { &*op_ctx }.unregister_pending();
    }
}

extern "C" fn op_ctx_wake(ctx: *mut LvContext) {
    let Some(cctx) = ctx_handle(ctx) else {
        return;
    };
    if let Some(op_ctx) = cctx.op_ctx {
        unsafe { &*op_ctx }.wake();
    }
}

// Error context -------------------------------------------------------------

extern "C" fn error_set(
    ctx: *mut LvContext,
    kind_ptr: *const u8,
    kind_len: usize,
    message_ptr: *const u8,
    message_len: usize,
) {
    let Some(cctx) = ctx_handle(ctx) else {
        return;
    };
    cctx.last_error = Some((
        lossy_from_raw(kind_ptr, kind_len),
        lossy_from_raw(message_ptr, message_len),
    ));
}

extern "C" fn error_get(
    ctx: *mut LvContext,
    kind_ptr: *mut *const u8,
    kind_len: *mut usize,
    message_ptr: *mut *const u8,
    message_len: *mut usize,
) -> LvStatus {
    if ctx.is_null()
        || kind_ptr.is_null()
        || kind_len.is_null()
        || message_ptr.is_null()
        || message_len.is_null()
    {
        return LV_ERR_INVALID;
    }
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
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

// Host values ---------------------------------------------------------------

pub(crate) struct PluginHostState {
    pub(crate) ptr: *mut c_void,
    pub(crate) drop: LvStateDropFn,
    pub(crate) type_id: u64,
    pub(crate) module_id: u64,
}

impl PluginHostState {
    fn new(ptr: *mut c_void, drop: LvStateDropFn, type_id: u64, module_id: u64) -> Self {
        PluginHostState { ptr, drop, type_id, module_id }
    }
}

impl Drop for PluginHostState {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            let drop_fn = self.drop;
            let ptr = self.ptr;
            self.ptr = null_mut();
            drop_fn(ptr);
        }
    }
}

// SAFETY: the SDK only registers Shared policy for Send + Sync state types;
// PluginHostState is an opaque ownership wrapper around such state.
unsafe impl Send for PluginHostState {}
unsafe impl Sync for PluginHostState {}

extern "C" fn host_value_new(
    ctx: *mut LvContext,
    type_id: u64,
    state_ptr: *mut c_void,
    state_drop: LvStateDropFn,
    out: *mut LvHandle,
) -> LvStatus {
    let Some(cctx) = ctx_handle(ctx) else {
        // No valid context to report through; ownership cannot be taken.
        return LV_ERR_INVALID;
    };
    if out.is_null() {
        let state = PluginHostState::new(state_ptr, state_drop, type_id, 0);
        drop(state);
        return LV_ERR_INVALID;
    }
    unsafe { *out = null_mut() };
    let module = module_ref(cctx);
    let state = PluginHostState::new(state_ptr, state_drop, type_id, module.module_id);
    let Some(runtime) = module.host_type(type_id) else {
        drop(state);
        store_error(cctx, "host", &format!("host type {} is not declared by this plugin", type_id));
        return LV_ERR_PLUGIN;
    };
    let descriptor = Rc::new((*runtime.template).clone());
    let value = if runtime.template.transfer_policy() == TransferPolicy::Shared {
        descriptor.wrap_shared(state)
    } else {
        descriptor.wrap(state)
    };
    match value {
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

extern "C" fn value_host_state(
    ctx: *mut LvContext,
    handle: LvHandle,
    type_id: u64,
    out_state: *mut *mut c_void,
) -> LvStatus {
    if handle.is_null() || out_state.is_null() {
        return LV_ERR_INVALID;
    }
    let Some(cctx) = ctx_handle(ctx) else {
        return LV_ERR_INVALID;
    };
    unsafe { *out_state = null_mut() };
    let value = unsafe { &handle_box(handle).value };
    match value {
        Value::Host(host) => {
            let Some(state) = host.downcast_ref::<PluginHostState>() else {
                return LV_ERR_TYPE;
            };
            if state.type_id != type_id || state.module_id != module_ref(cctx).module_id {
                return LV_ERR_TYPE;
            }
            unsafe { *out_state = state.ptr };
            LV_OK
        }
        _ => LV_ERR_TYPE,
    }
}

// ---------------------------------------------------------------------------
// Export invocation and async operations
// ---------------------------------------------------------------------------

fn context_for_export(
    host_ctx: &mut dyn HostContext,
    module: &PluginModuleInner,
) -> HostCallContext {
    HostCallContext {
        host: Some(host_raw(host_ctx)),
        module: module_raw(module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    }
}

pub(crate) fn invoke_native_export(
    func: LvNativeFn,
    qualified_name: &str,
    module: Arc<PluginModuleInner>,
    host_ctx: &mut dyn HostContext,
    args: &[Value],
) -> NativeResult {
    let arg_handles: Vec<LvHandle> = args.iter().map(|value| box_value(value.clone())).collect();
    let mut out: LvHandle = null_mut();
    let mut cctx = context_for_export(host_ctx, &module);
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    // SAFETY: ctx_ptr is live for the call; args ownership transfers to shim.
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
            value_release(out);
        }
        Err(context_error(
            &mut cctx,
            format!("native plugin function '{}' failed without reporting an error", qualified_name),
        ))
    }
}

pub(crate) fn invoke_const_export(
    maker: LvConstFn,
    qualified_name: &str,
    module: Arc<PluginModuleInner>,
    host_ctx: &mut dyn HostContext,
) -> NativeResult {
    let mut out: LvHandle = null_mut();
    let mut cctx = context_for_export(host_ctx, &module);
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    // SAFETY: ctx_ptr is live for the call.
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

fn async_start_from_out(
    status: LvStatus,
    out: &LvAsyncStartOut,
    cctx: &mut HostCallContext,
    module: Arc<PluginModuleInner>,
    qualified_name: &str,
) -> Result<AsyncNativeStart, HostError> {
    if status != LV_OK {
        if !out.value.is_null() {
            value_release(out.value);
        }
        if !out.op.is_null() {
            // Defensive cleanup of an unexpected pending op on an error.
            unsafe {
                let vtable = &*(*out.op).vtable;
                (vtable.drop)(out.op);
            }
        }
        return Err(context_error(
            cctx,
            format!("native plugin async function '{}' failed without reporting an error", qualified_name),
        ));
    }
    match out.kind {
        LV_ASYNC_READY => {
            if out.value.is_null() {
                Err(HostError::host(format!(
                    "native plugin async function '{}' returned no value",
                    qualified_name
                )))
            } else {
                Ok(AsyncNativeStart::Ready(Ok(take_handle_value(out.value))))
            }
        }
        LV_ASYNC_PENDING => {
            if out.op.is_null() {
                Err(HostError::host(format!(
                    "native plugin async function '{}' returned no pending operation",
                    qualified_name
                )))
            } else {
                Ok(AsyncNativeStart::Pending(Box::new(PluginHostOp {
                    op: out.op,
                    module,
                    qualified: qualified_name.to_string(),
                })))
            }
        }
        other => Err(HostError::host(format!(
            "native plugin async function '{}' returned invalid start kind {}",
            qualified_name, other
        ))),
    }
}

pub(crate) fn invoke_async_export(
    func: LvAsyncNativeFn,
    qualified_name: &str,
    module: Arc<PluginModuleInner>,
    host_ctx: &mut dyn HostContext,
    args: &[Value],
) -> Result<AsyncNativeStart, HostError> {
    let arg_handles: Vec<LvHandle> = args.iter().map(|value| box_value(value.clone())).collect();
    let mut out = LvAsyncStartOut {
        kind: 0,
        _reserved: 0,
        value: null_mut(),
        op: null_mut(),
    };
    let mut cctx = context_for_export(host_ctx, &module);
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    // SAFETY: ctx_ptr is live for the call; args ownership transfers to shim.
    let status = func(ctx_ptr, arg_handles.as_ptr(), arg_handles.len(), &mut out);
    async_start_from_out(status, &out, &mut cctx, module, qualified_name)
}

pub(crate) struct PluginHostOp {
    pub(crate) op: *mut LvHostOp,
    pub(crate) module: Arc<PluginModuleInner>,
    pub(crate) qualified: String,
}

impl HostOp for PluginHostOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if self.op.is_null() {
            return Poll::Ready(Err(HostError::host(format!(
                "native plugin operation '{}' has no operation pointer",
                self.qualified
            ))));
        }
        let waker_ptr = Box::into_raw(Box::new(WakerBox {
            refs: AtomicUsize::new(1),
            waker: context.waker().clone(),
        }));
        let mut cctx = HostCallContext {
            host: None,
            module: module_raw(&self.module),
            op_ctx: Some(context as *const HostOpContext),
            op_waker: Some(waker_ptr as *mut c_void),
            last_error: None,
        };
        let mut out = LvHostOpPollOut { kind: 0, _reserved: 0, value: null_mut() };
        // SAFETY: op pointer owned by this PluginHostOp; vtable valid for
        // library process lifetime.
        let vtable = unsafe { &*(*self.op).vtable };
        let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
        let status = (vtable.poll)(self.op, ctx_ptr, &mut out);
        waker_release(waker_ptr as *mut c_void);
        if status == LV_OK {
            match out.kind {
                LV_POLL_READY => {
                    if out.value.is_null() {
                        Poll::Ready(Err(HostError::host(format!(
                            "native plugin operation '{}' returned no value",
                            self.qualified
                        ))))
                    } else {
                        Poll::Ready(Ok(take_handle_value(out.value)))
                    }
                }
                LV_POLL_PENDING => Poll::Pending,
                other => Poll::Ready(Err(HostError::host(format!(
                    "native plugin operation '{}' returned invalid poll kind {}",
                    self.qualified, other
                )))),
            }
        } else {
            if !out.value.is_null() {
                value_release(out.value);
            }
            Poll::Ready(Err(context_error(
                &mut cctx,
                format!("native plugin operation '{}' failed", self.qualified),
            )))
        }
    }
    fn cancel(&mut self) {
        if !self.op.is_null() {
            // SAFETY: op owned by this PluginHostOp.
            unsafe {
                let vtable = &*(*self.op).vtable;
                (vtable.cancel)(self.op);
            }
        }
    }
}

impl Drop for PluginHostOp {
    fn drop(&mut self) {
        if !self.op.is_null() {
            let op = self.op;
            self.op = null_mut();
            // SAFETY: ownership of op is released exactly once here.
            unsafe {
                let vtable = &*(*op).vtable;
                (vtable.drop)(op);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Host type descriptor template construction and dispatch
// ---------------------------------------------------------------------------

pub(crate) struct PluginHostPayload {
    pub(crate) ptr: *mut c_void,
    pub(crate) drop: extern "C" fn(*mut c_void),
}

impl Drop for PluginHostPayload {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            let drop_fn = self.drop;
            let ptr = self.ptr;
            self.ptr = null_mut();
            drop_fn(ptr);
        }
    }
}

unsafe impl Send for PluginHostPayload {}
unsafe impl Sync for PluginHostPayload {}

pub(crate) fn build_host_type_template(
    inner: &Arc<PluginModuleInner>,
    def: &HostTypeDef,
) -> Result<HostTypeRuntime, HostError> {
    let weak: Weak<PluginModuleInner> = Arc::downgrade(inner);
    let mut builder: HostType<PluginHostState> = HostType::new(def.name.clone());

    if def.display_op != LV_OP_NONE {
        let weak = weak.clone();
        let type_id = def.type_id;
        let op_id = def.display_op;
        let fallback_name = def.name.clone();
        builder = builder.display(move |state: &PluginHostState| {
            dispatch_display(&weak, type_id, op_id, state, &fallback_name)
        });
    }

    for method in &def.methods {
        let op_id = method.op_id;
        let type_id = def.type_id;
        let qualified = format!("{}.{}", def.name, method.name);
        match method.kind {
            LV_HOST_METHOD_READ_ONLY => {
                let weak = weak.clone();
                builder = builder.read_only_method(
                    method.name.clone(),
                    method.arity,
                    move |ctx, state, args| {
                        dispatch_method(&weak, type_id, op_id, &qualified, ctx, state, args)
                    },
                );
            }
            LV_HOST_METHOD_MUTATING => {
                let weak = weak.clone();
                builder = builder.mutating_method(
                    method.name.clone(),
                    method.arity,
                    move |ctx, state, args| {
                        dispatch_method(&weak, type_id, op_id, &qualified, ctx, state, args)
                    },
                );
            }
            LV_HOST_METHOD_ASYNC => {
                let weak = weak.clone();
                builder = builder.async_method(
                    method.name.clone(),
                    method.arity,
                    move |ctx, state, args| {
                        dispatch_async_method(&weak, type_id, op_id, &qualified, ctx, state, args)
                    },
                );
            }
            other => {
                return Err(HostError::host(format!(
                    "host type '{}' method '{}' has invalid kind {}",
                    def.name, method.name, other
                )));
            }
        }
    }

    for property in &def.properties {
        let weak = weak.clone();
        let type_id = def.type_id;
        let op_id = property.op_id;
        let qualified = format!("{}.{}", def.name, property.name);
        builder = builder.property(property.name.clone(), move |ctx, state| {
            dispatch_property(&weak, type_id, op_id, &qualified, ctx, state)
        });
    }

    if def.eq_op != LV_OP_NONE {
        let weak_eq = weak.clone();
        let eq_type = def.type_id;
        let eq_op = def.eq_op;
        let weak_hash = weak.clone();
        let hash_type = def.type_id;
        let hash_op = def.hash_op;
        builder = builder.value_equality(
            move |a: &PluginHostState, b: &PluginHostState| {
                dispatch_eq(&weak_eq, eq_type, eq_op, a, b)
            },
            move |state: &PluginHostState| dispatch_hash(&weak_hash, hash_type, hash_op, state),
        );
    }

    if def.step_op != LV_OP_NONE {
        let weak = weak.clone();
        let type_id = def.type_id;
        let op_id = def.step_op;
        builder = builder.iterator(move |state: &PluginHostState| {
            dispatch_step(&weak, type_id, op_id, state)
        });
    }
    if def.close_op != LV_OP_NONE {
        let weak = weak.clone();
        let type_id = def.type_id;
        let op_id = def.close_op;
        builder = builder.close(move |state: &PluginHostState| {
            dispatch_close(&weak, type_id, op_id, state)
        });
    }

    match def.policy {
        LV_HOST_POLICY_LOCAL => {
            builder = builder.local();
        }
        LV_HOST_POLICY_TRANSFER => {
            let weak_t = weak.clone();
            let t_type = def.type_id;
            let t_op = def.transfer_op;
            let weak_r = weak.clone();
            let r_type = def.type_id;
            let r_op = def.restore_op;
            let state_drop = def.state_drop;
            builder = builder.transfer(
                move |state: &PluginHostState| {
                    dispatch_transfer(&weak_t, t_type, t_op, state)
                },
                move |payload: &dyn Any| {
                    dispatch_restore(&weak_r, r_type, r_op, state_drop, payload)
                },
            );
        }
        LV_HOST_POLICY_SHARED => {
            builder = builder.shared();
        }
        other => {
            return Err(HostError::host(format!(
                "host type '{}' has invalid transfer policy {}",
                def.name, other
            )));
        }
    }

    let descriptor = builder.build()?;
    let template = Arc::new((*descriptor).clone());
    Ok(HostTypeRuntime {
        type_id: def.type_id,
        name: def.name.clone(),
        dispatch: def.dispatch,
        template,
    })
}

fn upgrade_module(weak: &Weak<PluginModuleInner>) -> Result<Arc<PluginModuleInner>, HostError> {
    weak.upgrade()
        .ok_or_else(|| HostError::host("plugin module is no longer loaded"))
}

fn dispatch_method(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    qualified: &str,
    host: &mut dyn HostContext,
    state: &PluginHostState,
    args: &[Value],
) -> NativeResult {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let arg_handles: Vec<LvHandle> = args.iter().map(|value| box_value(value.clone())).collect();
    let mut out: LvHandle = null_mut();
    let mut cctx = HostCallContext {
        host: Some(host_raw(host)),
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    // SAFETY: dispatch pointer and state pointer belong to the loaded plugin.
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_METHOD,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        arg_handles.as_ptr(),
        arg_handles.len(),
        &mut out as *mut LvHandle as *mut c_void,
    );
    if status == LV_OK {
        if out.is_null() {
            Err(HostError::host(format!("plugin method '{}' returned no value", qualified)))
        } else {
            Ok(take_handle_value(out))
        }
    } else {
        if !out.is_null() {
            value_release(out);
        }
        Err(context_error_take(
            &mut cctx,
            format!("plugin method '{}' failed", qualified),
        ))
    }
}

fn dispatch_property(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    qualified: &str,
    host: &mut dyn HostContext,
    state: &PluginHostState,
) -> NativeResult {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let mut out: LvHandle = null_mut();
    let mut cctx = HostCallContext {
        host: Some(host_raw(host)),
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_PROPERTY,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvHandle as *mut c_void,
    );
    if status == LV_OK {
        if out.is_null() {
            Err(HostError::host(format!("plugin property '{}' returned no value", qualified)))
        } else {
            Ok(take_handle_value(out))
        }
    } else {
        if !out.is_null() {
            value_release(out);
        }
        Err(context_error_take(
            &mut cctx,
            format!("plugin property '{}' failed", qualified),
        ))
    }
}

fn dispatch_async_method(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    qualified: &str,
    host: &mut dyn HostContext,
    state: &PluginHostState,
    args: &[Value],
) -> Result<AsyncNativeStart, HostError> {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let arg_handles: Vec<LvHandle> = args.iter().map(|value| box_value(value.clone())).collect();
    let mut out = LvAsyncStartOut { kind: 0, _reserved: 0, value: null_mut(), op: null_mut() };
    let mut cctx = HostCallContext {
        host: Some(host_raw(host)),
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_ASYNC_METHOD,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        arg_handles.as_ptr(),
        arg_handles.len(),
        &mut out as *mut LvAsyncStartOut as *mut c_void,
    );
    async_start_from_out(status, &out, &mut cctx, module, qualified)
}

fn dispatch_display(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state: &PluginHostState,
    fallback_name: &str,
) -> String {
    let Ok(module) = upgrade_module(weak) else {
        return format!("<host {}>", fallback_name);
    };
    let Some(runtime) = module.host_type(type_id) else {
        return format!("<host {}>", fallback_name);
    };
    let mut out = LvBuffer { ptr: null_mut(), len: 0, free: None };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_DISPLAY,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvBuffer as *mut c_void,
    );
    if status != LV_OK {
        cleanup_buffer(&mut out);
        return format!("<host {}>", fallback_name);
    }
    let text = if out.ptr.is_null() || out.len == 0 {
        String::new()
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(out.ptr, out.len) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    cleanup_buffer(&mut out);
    text
}

fn cleanup_buffer(buffer: &mut LvBuffer) {
    if let Some(free) = buffer.free {
        if !buffer.ptr.is_null() {
            free(buffer.ptr, buffer.len);
        }
        buffer.ptr = null_mut();
        buffer.len = 0;
        buffer.free = None;
    }
}

fn dispatch_eq(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    a: &PluginHostState,
    b: &PluginHostState,
) -> bool {
    let Ok(module) = upgrade_module(weak) else {
        return false;
    };
    if a.type_id != type_id
        || b.type_id != type_id
        || a.module_id != module.module_id
        || b.module_id != module.module_id
    {
        return false;
    }
    let Some(runtime) = module.host_type(type_id) else {
        return false;
    };
    let mut out = LvBoolOut { value: 0 };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_EQ,
        type_id,
        op_id,
        a.ptr,
        b.ptr,
        std::ptr::null(),
        0,
        &mut out as *mut LvBoolOut as *mut c_void,
    );
    status == LV_OK && out.value != 0
}

fn dispatch_hash(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state: &PluginHostState,
) -> u64 {
    let Ok(module) = upgrade_module(weak) else {
        return 0;
    };
    if state.type_id != type_id || state.module_id != module.module_id {
        return 0;
    }
    let Some(runtime) = module.host_type(type_id) else {
        return 0;
    };
    let mut out = LvU64Out { value: 0 };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_HASH,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvU64Out as *mut c_void,
    );
    if status == LV_OK { out.value } else { 0 }
}

fn dispatch_step(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state: &PluginHostState,
) -> Result<Option<Value>, HostError> {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let mut out = LvOptValueOut { kind: LV_OPT_NONE, _reserved: 0, value: null_mut() };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_STEP,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvOptValueOut as *mut c_void,
    );
    if status != LV_OK {
        if !out.value.is_null() {
            value_release(out.value);
        }
        return Err(context_error_take(&mut cctx, "plugin iterator step failed".to_string()));
    }
    match out.kind {
        LV_OPT_NONE => Ok(None),
        LV_OPT_VALUE => {
            if out.value.is_null() {
                Err(HostError::host("plugin iterator step returned no value"))
            } else {
                Ok(Some(take_handle_value(out.value)))
            }
        }
        other => {
            if !out.value.is_null() {
                value_release(out.value);
            }
            Err(HostError::host(format!("plugin iterator step returned invalid kind {}", other)))
        }
    }
}

fn dispatch_close(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state: &PluginHostState,
) -> Result<(), HostError> {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_CLOSE,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        null_mut(),
    );
    if status == LV_OK {
        Ok(())
    } else {
        Err(context_error_take(&mut cctx, "plugin close failed".to_string()))
    }
}

fn dispatch_transfer(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state: &PluginHostState,
) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let mut out = LvOpaqueOut { ptr: null_mut(), drop: None };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_TRANSFER,
        type_id,
        op_id,
        state.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvOpaqueOut as *mut c_void,
    );
    if status != LV_OK {
        if let Some(drop_fn) = out.drop {
            if !out.ptr.is_null() {
                drop_fn(out.ptr);
            }
        }
        return Err(context_error_take(&mut cctx, "plugin transfer failed".to_string()));
    }
    let Some(drop_fn) = out.drop else {
        if !out.ptr.is_null() {
            return Err(HostError::host("plugin transfer returned payload without drop callback"));
        }
        return Err(HostError::host("plugin transfer returned no payload"));
    };
    if out.ptr.is_null() {
        return Err(HostError::host("plugin transfer returned a null payload"));
    }
    Ok(Arc::new(PluginHostPayload { ptr: out.ptr, drop: drop_fn }))
}

fn dispatch_restore(
    weak: &Weak<PluginModuleInner>,
    type_id: u64,
    op_id: u64,
    state_drop: LvStateDropFn,
    payload: &dyn Any,
) -> Result<PluginHostState, HostError> {
    let module = upgrade_module(weak)?;
    let runtime = module
        .host_type(type_id)
        .ok_or_else(|| HostError::host(format!("host type id {} is not available", type_id)))?;
    let Some(payload) = payload.downcast_ref::<PluginHostPayload>() else {
        return Err(HostError::host("host transfer payload has an unexpected type"));
    };
    let mut out = LvStateOut { ptr: null_mut() };
    let mut cctx = HostCallContext {
        host: None,
        module: module_raw(&module),
        op_ctx: None,
        op_waker: None,
        last_error: None,
    };
    let ctx_ptr = &mut cctx as *mut HostCallContext as *mut LvContext;
    let status = (runtime.dispatch)(
        ctx_ptr,
        LV_HOST_OP_RESTORE,
        type_id,
        op_id,
        payload.ptr,
        null_mut(),
        std::ptr::null(),
        0,
        &mut out as *mut LvStateOut as *mut c_void,
    );
    if status != LV_OK {
        return Err(context_error_take(&mut cctx, "plugin restore failed".to_string()));
    }
    if out.ptr.is_null() {
        return Err(HostError::host("plugin restore returned a null state"));
    }
    Ok(PluginHostState::new(out.ptr, state_drop, type_id, module.module_id))
}

// ---------------------------------------------------------------------------
// Static host API table
// ---------------------------------------------------------------------------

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
    host_value_new,
    value_host_state,
    ctx_new_cell,
    cell_get,
    cell_set,
    ctx_callback,
    callback_retain,
    callback_release,
    ctx_invoke,
    ctx_task_spawn,
    ctx_task_yield_now,
    ctx_task_cancel,
    ctx_task_scope,
    ctx_channel_new,
    ctx_isolate_spawn,
    ctx_read_line,
    op_ctx_waker,
    waker_retain,
    waker_release,
    waker_wake,
    waker_same,
    op_ctx_register_pending,
    op_ctx_schedule_wake_after,
    op_ctx_unregister_pending,
    op_ctx_wake,
};
