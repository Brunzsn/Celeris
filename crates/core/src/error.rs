use std::fmt;

#[derive(Debug, Clone)]
pub struct RuntimeError {
    pub msg: String,
    pub line: usize,
}

impl RuntimeError {
    pub fn new(line: usize, msg: impl Into<String>) -> Self {
        RuntimeError { msg: msg.into(), line }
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
