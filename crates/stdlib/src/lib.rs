#![forbid(unsafe_code)]

mod builtins;
mod isolate;
mod cell;
mod channel;
mod fs;
mod json;
mod math;
mod methods;
mod task;
mod time;

pub use builtins::{builtin_static, call_builtin, call_builtin_with_stdio, is_builtin};
pub use cell::std_cell_module;
pub use channel::std_channel_module;
pub use fs::std_fs_module;
pub use json::{json_module, parse_json, stringify_json, MAX_DEPTH as JSON_MAX_DEPTH};
pub use math::math_module;
pub use methods::call_method_on_value;
pub use isolate::std_isolate_module;
pub use task::std_task_module;
pub use time::{std_time_module, LazyTimerDriver};

use levitas_core::NativeModule;

/// Every bundled native module (SPEC 10.5/10.6), as descriptors only:
/// building this list allocates no namespaces and runs no module code, so
/// an embedder that never imports a module pays nothing for it. The CLI
/// enables all bundled modules; embedders may register a subset. Future
/// bundled modules register themselves here, and the embedding
/// builder's enable-all/subset selection picks them up.
pub fn bundled_modules() -> Vec<NativeModule> {
    vec![
        math_module(),
        json_module(),
        std_cell_module(),
        std_task_module(),
        std_isolate_module(),
        std_time_module(),
        std_channel_module(),
        std_fs_module(),
    ]
}

/// Names of the bundled modules in 'bundled_modules()', in registry order.
pub fn bundled_module_names() -> Vec<String> {
    bundled_modules().iter().map(|m| m.name().to_string()).collect()
}
