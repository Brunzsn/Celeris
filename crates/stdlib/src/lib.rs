mod builtins;
mod methods;

pub use builtins::{call_builtin, call_builtin_with_stdio, is_builtin};
pub use methods::call_method_on_value;

/// Descriptors for every bundled 'std.*' module compiled into the
/// runtime (SPEC 10.5/10.6). Registration is lazy: this only records
/// descriptors, allocates no namespace, and runs no module code; a
/// module is materialized on first import. Bundled modules register
/// themselves here as they are implemented, so the embedding builder's
/// enable-all selection picks up every module in this registry.
pub fn bundled_modules() -> Vec<celeris_core::NativeModule> {
    Vec::new()
}

/// Names of the bundled modules in 'bundled_modules()', in registry order.
pub fn bundled_module_names() -> Vec<String> {
    bundled_modules().iter().map(|m| m.name().to_string()).collect()
}
