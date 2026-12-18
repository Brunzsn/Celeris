#![forbid(unsafe_code)]
//! Versioned C ABI contract for dynamically loaded Levitas native plugins
//! (SPEC 10.8).
//!
//! This crate is intentionally dependency-free and contains only
//! `#[repr(C)]` data layouts, constants, and function-pointer signatures.
//! The host-side loader/marshalling implementation lives in
//! `levitas-plugin-loader`; plugin authors normally use the safe SDK in
//! `levitas-plugin`. The matching C header is `include/levitas_plugin.h`
//! in this crate.
//!
//! Layout rules:
//! - A plugin exports one symbol: [`LV_PLUGIN_ENTRY_SYMBOL`], with shape
//!   [`LvEntryFn`].
//! - The host passes a pointer to a static [`LvHostApi`] table and an
//!   out-pointer to [`LvModuleDesc`]. The plugin checks the host table's
//!   `abi_version` and `size`, stores the table pointer for later calls,
//!   and fills the descriptor. All strings are UTF-8 byte slices with
//!   explicit length (not NUL-terminated) and point to plugin-static or
//!   host-owned memory that outlives the object being described.
//! - A [`LvModuleDesc`] lists a static array of [`LvExportDesc`] entries.
//!   Function exports point at an [`LvNativeFn`]; constant exports point at
//!   an [`LvConstFn`] called once per interpreter (or per isolate) to create
//!   the constant value through host API constructors.
//! - Values cross the boundary as owned reference-counted opaque handles
//!   ([`LvHandle`]) allocated by the host. Every handle returned by a host
//!   constructor or getter carries one reference; [`LvHostApi::value_retain`]
//!   adds one and [`LvHostApi::value_release`] drops one. Argument handles
//!   passed to an export are transferred to the callee (the callee releases
//!   them, usually through the SDK's RAII `Value`). The out handle set by a
//!   successful export is transferred back to the host.
//! - Panics must never unwind across an `extern "C"` export; the Rust SDK
//!   catches unwinds and reports a `"host"` error. Errors carry a kind and
//!   message: the SDK sets them through [`LvHostApi::error_set`] before
//!   returning [`LV_ERR_PLUGIN`]; host-returned errors (for example from
//!   `ctx_call`) are stored in the call context and copied with
//!   [`LvHostApi::error_get`].
//! - The ABI version is [`LV_ABI_VERSION`]. Host and plugin must agree on
//!   the exact version; incompatible layouts/sizes are rejected at load time
//!   before any script code runs.

/// ABI layout/version number. Bumped on incompatible changes.
pub const LV_ABI_VERSION: u32 = 1;

/// NUL-terminated symbol name a dynamic plugin library exports.
pub const LV_PLUGIN_ENTRY_SYMBOL: &[u8] = b"lv_plugin_entry_v1\0";

/// Status code returned by ABI entry points and host API helpers.
pub type LvStatus = u32;

pub const LV_OK: LvStatus = 0;
/// The plugin reported an error; the call context holds the error.
pub const LV_ERR_PLUGIN: LvStatus = 1;
/// A checked value conversion/type test failed.
pub const LV_ERR_TYPE: LvStatus = 2;
/// A list/map index was out of range.
pub const LV_ERR_RANGE: LvStatus = 3;
/// A null or otherwise invalid argument was supplied.
pub const LV_ERR_INVALID: LvStatus = 4;
/// Host/plugin ABI versions or table sizes are incompatible.
pub const LV_ERR_ABI: LvStatus = 5;
/// No error has been recorded in the call context.
pub const LV_ERR_NOT_FOUND: LvStatus = 6;

/// Opaque, host-owned, reference-counted value handle.
pub type LvHandle = *mut core::ffi::c_void;

/// Opaque call context created by the host for one invocation. Plugins only
/// pass it back to host API functions; its layout is private to the host.
#[repr(C)]
pub struct LvContext {
    _private: [u8; 0],
}

/// Stable value type tags returned by [`LvHostApi::value_tag`].
pub const LV_TAG_NONE: u32 = 0;
pub const LV_TAG_BOOL: u32 = 1;
pub const LV_TAG_INT: u32 = 2;
pub const LV_TAG_FLOAT: u32 = 3;
pub const LV_TAG_STRING: u32 = 4;
pub const LV_TAG_BYTES: u32 = 5;
pub const LV_TAG_LIST: u32 = 6;
pub const LV_TAG_MAP: u32 = 7;
pub const LV_TAG_HOST: u32 = 8;
pub const LV_TAG_FUNCTION: u32 = 9;
pub const LV_TAG_MODULE: u32 = 10;
pub const LV_TAG_ERROR: u32 = 11;
/// Any other value category (records, enums, cells, tasks, channels, ...).
pub const LV_TAG_OTHER: u32 = 255;

/// Arity metadata for a plugin export. `kind` is one of the
/// `LV_ARITY_*` constants; exact/range/any validation is repeated by the
/// host loader.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LvArity {
    pub kind: u32,
    /// Non-zero for an unbounded range (`range(min, None)`).
    pub unbounded: u32,
    pub min: usize,
    pub max: usize,
}

pub const LV_ARITY_EXACT: u32 = 0;
pub const LV_ARITY_RANGE: u32 = 1;
pub const LV_ARITY_ANY: u32 = 2;

impl LvArity {
    pub const fn exact(n: usize) -> Self {
        LvArity { kind: LV_ARITY_EXACT, unbounded: 0, min: n, max: n }
    }
    pub const fn range(min: usize, max: Option<usize>) -> Self {
        match max {
            Some(max) => LvArity { kind: LV_ARITY_RANGE, unbounded: 0, min, max },
            None => LvArity { kind: LV_ARITY_RANGE, unbounded: 1, min, max: 0 },
        }
    }
    pub const fn any() -> Self {
        LvArity { kind: LV_ARITY_ANY, unbounded: 1, min: 0, max: 0 }
    }
    pub const fn is_valid(&self) -> bool {
        match self.kind {
            LV_ARITY_EXACT => self.unbounded == 0 && self.min == self.max,
            LV_ARITY_RANGE => self.unbounded != 0 || self.max >= self.min,
            LV_ARITY_ANY => true,
            _ => false,
        }
    }
}

/// Export kind: synchronous native function.
pub const LV_EXPORT_FUNCTION: u32 = 0;
/// Export kind: per-interpreter constant factory.
pub const LV_EXPORT_CONSTANT: u32 = 1;

/// One key/value pair passed to [`LvHostApi::value_new_map`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LvPair {
    pub key: LvHandle,
    pub value: LvHandle,
}

/// Synchronous plugin export entry point.
pub type LvNativeFn = extern "C" fn(
    ctx: *mut LvContext,
    args: *const LvHandle,
    argc: usize,
    out: *mut LvHandle,
) -> LvStatus;

/// Per-interpreter constant factory. Called with the host context active;
/// writes one owned [`LvHandle`] to `out`.
pub type LvConstFn = extern "C" fn(
    ctx: *mut LvContext,
    out: *mut LvHandle,
) -> LvStatus;

/// Static descriptor for one module export.
#[repr(C)]
pub struct LvExportDesc {
    pub name_ptr: *const u8,
    pub name_len: usize,
    pub kind: u32,
    pub arity: LvArity,
    /// Present when `kind == LV_EXPORT_FUNCTION`.
    pub func: Option<LvNativeFn>,
    /// Present when `kind == LV_EXPORT_CONSTANT`.
    pub make_constant: Option<LvConstFn>,
}

/// Static description of a plugin module returned by the entry symbol.
#[repr(C)]
pub struct LvModuleDesc {
    pub struct_size: usize,
    pub abi_version: u32,
    pub _reserved: u32,
    pub name_ptr: *const u8,
    pub name_len: usize,
    pub exports_ptr: *const LvExportDesc,
    pub exports_len: usize,
}

/// Plugin entry point type. The host calls this once when loading the
/// library; `out` points to zeroed host-owned memory that the entry fills.
pub type LvEntryFn = extern "C" fn(
    host: *const LvHostApi,
    out: *mut LvModuleDesc,
) -> LvStatus;

/// Versioned host API function table passed to the plugin entry point.
///
/// The table is static and valid for the whole process lifetime. Fields are
/// only ever appended for additive compatible changes; any layout-changing or
/// semantic break increments [`LV_ABI_VERSION`]. The order and types of this
/// struct are mirrored in `include/levitas_plugin.h`.
#[repr(C)]
pub struct LvHostApi {
    pub abi_version: u32,
    pub _reserved: u32,
    /// Size of this table in bytes (`size_of::<LvHostApi>()`).
    pub size: usize,

    // Value constructors (return an owned handle, never null).
    pub value_new_none: extern "C" fn() -> LvHandle,
    pub value_new_bool: extern "C" fn(u8) -> LvHandle,
    pub value_new_int: extern "C" fn(i64) -> LvHandle,
    pub value_new_float: extern "C" fn(f64) -> LvHandle,
    /// Copies `len` UTF-8 bytes from `ptr` into a new string value.
    pub value_new_str: extern "C" fn(*const u8, usize) -> LvHandle,
    /// Copies `len` bytes from `ptr` into a new bytes value.
    pub value_new_bytes: extern "C" fn(*const u8, usize) -> LvHandle,
    /// Creates an error value from kind/message UTF-8 slices.
    pub value_new_error: extern "C" fn(*const u8, usize, *const u8, usize) -> LvHandle,
    /// Creates a list by cloning `len` value handles (handles remain owned
    /// by the caller).
    pub value_new_list: extern "C" fn(*const LvHandle, usize) -> LvHandle,
    /// Creates a checked map by cloning `len` key/value pairs. On failure
    /// writes the host error into `ctx` and returns a non-`LV_OK` status.
    pub value_new_map: extern "C" fn(
        ctx: *mut LvContext,
        pairs: *const LvPair,
        len: usize,
        out: *mut LvHandle,
    ) -> LvStatus,

    // Handle lifetime.
    pub value_retain: extern "C" fn(LvHandle) -> LvHandle,
    pub value_release: extern "C" fn(LvHandle),

    // Introspection.
    pub value_tag: extern "C" fn(LvHandle) -> u32,
    /// Borrows the value's type name; valid while the handle is alive.
    pub value_type_name: extern "C" fn(
        LvHandle,
        *mut *const u8,
        *mut usize,
    ) -> LvStatus,

    // Checked scalar conversions: LV_OK or LV_ERR_TYPE.
    pub value_as_bool: extern "C" fn(LvHandle, *mut u8) -> LvStatus,
    pub value_as_int: extern "C" fn(LvHandle, *mut i64) -> LvStatus,
    pub value_as_float: extern "C" fn(LvHandle, *mut f64) -> LvStatus,
    /// Borrows UTF-8 string bytes; valid while the handle is alive.
    pub value_as_str: extern "C" fn(
        LvHandle,
        *mut *const u8,
        *mut usize,
    ) -> LvStatus,
    /// Borrows byte slice; valid while the handle is alive.
    pub value_as_bytes: extern "C" fn(
        LvHandle,
        *mut *const u8,
        *mut usize,
    ) -> LvStatus,

    // List/map access. Getter outputs are new owned handles.
    pub value_list_len: extern "C" fn(LvHandle, *mut usize) -> LvStatus,
    pub value_list_get: extern "C" fn(LvHandle, usize, *mut LvHandle) -> LvStatus,
    pub value_map_len: extern "C" fn(LvHandle, *mut usize) -> LvStatus,
    pub value_map_get: extern "C" fn(
        LvHandle,
        usize,
        *mut LvHandle,
        *mut LvHandle,
    ) -> LvStatus,

    // Host context bridge.
    pub ctx_call: extern "C" fn(
        ctx: *mut LvContext,
        callee: LvHandle,
        args: *const LvHandle,
        argc: usize,
        out: *mut LvHandle,
    ) -> LvStatus,
    pub ctx_check_cancelled: extern "C" fn(ctx: *mut LvContext) -> LvStatus,
    pub ctx_interpreter_id: extern "C" fn(ctx: *mut LvContext) -> u64,
    pub ctx_write_stdout: extern "C" fn(
        ctx: *mut LvContext,
        ptr: *const u8,
        len: usize,
    ) -> LvStatus,
    pub ctx_flush_stdout: extern "C" fn(ctx: *mut LvContext) -> LvStatus,
    pub ctx_write_stderr: extern "C" fn(
        ctx: *mut LvContext,
        ptr: *const u8,
        len: usize,
    ) -> LvStatus,
    pub ctx_flush_stderr: extern "C" fn(ctx: *mut LvContext) -> LvStatus,

    // Call-context error slot.
    /// Sets the call context's error (used by plugin shims on failure).
    pub error_set: extern "C" fn(
        ctx: *mut LvContext,
        kind_ptr: *const u8,
        kind_len: usize,
        message_ptr: *const u8,
        message_len: usize,
    ),
    /// Borrows the call context's current error strings (valid until the
    /// context error is replaced or the call returns); LV_ERR_NOT_FOUND if
    /// none is set.
    pub error_get: extern "C" fn(
        ctx: *mut LvContext,
        kind_ptr: *mut *const u8,
        kind_len: *mut usize,
        message_ptr: *mut *const u8,
        message_len: *mut usize,
    ) -> LvStatus,
}
