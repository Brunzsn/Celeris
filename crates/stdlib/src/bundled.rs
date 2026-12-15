use celeris_core::host::{Arity, HostContext, NativeModule, NativeResult};
use celeris_core::Value;

/// Construct a new std.cell box: cell(initial) -> cell (SPEC 10.5).
/// Registers the new handle with the engine (via HostContext) so the
/// scoped Cell-rooted cycle collector can later reclaim unreachable
/// cycles through it. Cell-free scripts never call this.
fn cell_ctor(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let value = Value::cell(args[0].clone());
    ctx.register_cell(&value);
    Ok(value)
}

/// The bundled std.cell native module (SPEC 10.5). Registration via
/// NativeModule is lazy: nothing is materialized until first import.
pub fn std_cell_module() -> NativeModule {
    NativeModule::new("std.cell").function("cell", Arity::Exact(1), cell_ctor)
}

/// All bundled native modules shipped in the binary. The CLI enables
/// every module returned here; unimported modules are never initialized.
pub fn bundled_modules() -> Vec<NativeModule> {
    vec![std_cell_module()]
}
