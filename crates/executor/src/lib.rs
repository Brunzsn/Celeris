#![forbid(unsafe_code)]

mod interpreter;

pub use levitas_core::error::{IResult, RuntimeError};
pub use interpreter::Interpreter;
pub use interpreter::vm;
pub use interpreter::module_transfer::{
    FreshInterpreterTransfer, MaterializedModuleTransfer, PreparedModuleTransfer,
};
pub use interpreter::isolates::{
    DedicatedThreadIsolateSpawner, IsolateJoinHandle, IsolateSpawner,
};
