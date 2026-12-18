//! Registry of bundled native module descriptors.

use super::*;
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

