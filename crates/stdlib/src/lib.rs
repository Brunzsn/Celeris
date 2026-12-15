#![forbid(unsafe_code)]

mod builtins;
mod cell;
mod json;
mod math;
mod methods;

pub use builtins::{call_builtin, is_builtin};
pub use cell::std_cell_module;
pub use json::{json_module, parse_json, stringify_json, MAX_DEPTH as JSON_MAX_DEPTH};
pub use math::math_module;
pub use methods::call_method_on_value;

use celeris_core::NativeModule;

/// Every bundled native module (SPEC 10.5/10.6), as descriptors only:
/// building this list allocates no namespaces and runs no module code, so
/// an embedder that never imports a module pays nothing for it. The CLI
/// enables all bundled modules; embedders may register a subset.
pub fn bundled_modules() -> Vec<NativeModule> {
    vec![math_module(), json_module(), std_cell_module()]
}
