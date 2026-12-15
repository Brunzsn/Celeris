//! Register-based bytecode VM (SPEC §13.4).
//!
//! The compiler lives in `bytecode`/`compiler`; runtime execution and host
//! integration live in `runtime`. Both share the interpreter's module loading,
//! host-callback bridge, and Cell-rooted cycle collector.

pub mod bytecode;
pub mod compiler;
mod runtime;

pub use bytecode::Proto;
use celeris_core::error::RuntimeError;
use celeris_core::value::Value;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    Normal,
    Return,
    Break,
    Continue,
    Error,
}

#[derive(Debug, Clone)]
pub struct TryState {
    pub completion: Completion,
    pub value: Option<Value>,
    pub error: Option<RuntimeError>,
    pub line: usize,
}

impl Default for TryState {
    fn default() -> Self {
        TryState {
            completion: Completion::Normal,
            value: None,
            error: None,
            line: 0,
        }
    }
}

pub struct Frame {
    pub proto_id: usize,
    pub module_id: usize,
    pub ip: usize,
    pub last_ip: usize,
    pub registers: Vec<Option<Value>>,
    pub captures: Rc<[Option<Value>]>,
    pub bound_params: Vec<bool>,
    pub try_states: Vec<TryState>,
    pub caught_error: Option<Value>,
    pub return_reg: Option<u16>,
    pub call_line: usize,
    pub is_external_root: bool,
    pub exit_line: usize,
}
