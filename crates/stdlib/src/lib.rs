#![forbid(unsafe_code)]

mod builtins;
mod json;
mod methods;

pub use builtins::{call_builtin, is_builtin};
pub use json::{json_module, parse_json, stringify_json, MAX_DEPTH as JSON_MAX_DEPTH};
pub use methods::call_method_on_value;

/// All bundled standard-library native modules (SPEC 10.5/10.6), as
/// descriptors only: registering them allocates no namespace and runs no
/// module code; a module materializes lazily on first import.
pub fn bundled_modules() -> Vec<celeris_core::NativeModule> {
    vec![json_module()]
}
