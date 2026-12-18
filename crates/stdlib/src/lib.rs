#![forbid(unsafe_code)]

mod builtins;
mod methods;

pub use builtins::{builtin_static, call_builtin, call_builtin_with_stdio, is_builtin, range_spec, RangeSpec};
pub use levitas_std_cell::std_cell_module;
pub use levitas_std_channel::std_channel_module;
pub use levitas_std_env::std_env_module;
pub use levitas_std_fs::std_fs_module;
pub use levitas_std_isolate::std_isolate_module;
pub use levitas_std_json::{
    MAX_DEPTH as JSON_MAX_DEPTH, json_module, parse_json, stringify_json,
};
pub use levitas_std_math::math_module;
pub use levitas_std_process::std_process_module;
pub use levitas_std_task::std_task_module;
pub use levitas_std_time::{LazyTimerDriver, std_time_module};
pub use methods::{call_method_on_value, call_method_on_value_id, call_method_on_value_readonly};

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
        std_env_module(),
        std_process_module(),
    ]
}

/// Names of the bundled modules in 'bundled_modules()', in registry order.
pub fn bundled_module_names() -> Vec<String> {
    bundled_modules().iter().map(|m| m.name().to_string()).collect()
}
