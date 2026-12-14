mod builtins;
mod methods;

pub use builtins::{call_builtin, is_builtin};
pub use methods::{call_method_on_value, is_mutating_method_name};
