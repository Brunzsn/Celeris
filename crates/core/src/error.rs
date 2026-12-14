use crate::value::Value;
use std::fmt;

#[derive(Debug, Clone)]
pub struct RuntimeError {
    pub msg: String,
    pub line: usize,
    pub kind: String,
}

impl RuntimeError {
    pub fn new(line: usize, msg: impl Into<String>) -> Self {
        RuntimeError { msg: msg.into(), line, kind: "value".to_string() }
    }

    pub fn with_kind(line: usize, kind: impl Into<String>, msg: impl Into<String>) -> Self {
        RuntimeError { msg: msg.into(), line, kind: kind.into() }
    }

    /// The first-class error value carried by this failure (kind + message).
    pub fn to_value(&self) -> Value {
        Value::error(self.kind.clone(), self.msg.clone())
    }

    /// Raise a first-class error value at the given line, unchanged (kind + message).
    pub fn from_value(value: &Value, line: usize) -> Option<RuntimeError> {
        match value {
            Value::Error(payload) => Some(RuntimeError::with_kind(line, payload.kind.clone(), payload.message.clone())),
            _ => None,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: {}", self.line, self.msg)
        } else {
            write!(f, "{}", self.msg)
        }
    }
}

impl std::error::Error for RuntimeError {}

pub type IResult<T> = Result<T, RuntimeError>;

pub fn err(line: usize, msg: impl Into<String>) -> RuntimeError {
    RuntimeError::new(line, msg)
}

pub fn err_kind(line: usize, kind: &str, msg: impl Into<String>) -> RuntimeError {
    RuntimeError::with_kind(line, kind, msg)
}