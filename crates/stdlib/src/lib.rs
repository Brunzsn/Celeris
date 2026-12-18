#![forbid(unsafe_code)]

mod builtins;
mod bundled;
mod methods;

pub use builtins::{builtin_static, call_builtin, call_builtin_with_stdio, is_builtin, range_spec, RangeSpec};
pub use bundled::{bundled_module_names, bundled_modules};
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
