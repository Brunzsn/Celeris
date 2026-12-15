#![forbid(unsafe_code)]

mod interpreter;

pub use levitas_core::error::{IResult, RuntimeError};
pub use interpreter::{Engine, Interpreter};
pub use interpreter::vm;
