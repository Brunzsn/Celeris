use crate::value::Value;
use std::fmt;

/// A runtime failure carrying an error kind, a human-readable
/// message, and the source line that produced it.
///
/// The payload lives behind a Box so this type is a single
/// pointer wide. That keeps IResult<T> = Result<T, RuntimeError>
/// compact on the success path (it fits in registers instead of a
/// 56-byte sret slot) for every hot helper that returns it, while
/// the kind/msg/line values -- and their Display rendering -- are
/// unchanged. Construction happens only on the cold error path;
/// moving/cloning a success result never touches the box.
#[derive(Clone)]
pub struct RuntimeError {
    inner: Box<RuntimeErrorInner>,
}

#[derive(Clone)]
struct RuntimeErrorInner {
    msg: String,
    line: usize,
    kind: String,
}

impl RuntimeError {
    pub fn new(line: usize, msg: impl Into<String>) -> Self {
        RuntimeError {
            inner: Box::new(RuntimeErrorInner { msg: msg.into(), line, kind: "value".to_string() }),
        }
    }

    pub fn with_kind(line: usize, kind: impl Into<String>, msg: impl Into<String>) -> Self {
        RuntimeError {
            inner: Box::new(RuntimeErrorInner { msg: msg.into(), line, kind: kind.into() }),
        }
    }

    /// The error kind (e.g. "type", "arity", "value").
    pub fn kind(&self) -> &str {
        &self.inner.kind
    }

    /// The human-readable error message, without the line prefix
    /// that Display adds.
    pub fn msg(&self) -> &str {
        &self.inner.msg
    }

    /// The 1-based source line that raised the error, or 0 when no
    /// line is known.
    pub fn line(&self) -> usize {
        self.inner.line
    }

    /// Consume the error, returning (kind, msg, line) and moving
    /// the owned strings out instead of cloning them.
    pub fn into_parts(self) -> (String, String, usize) {
        let inner = *self.inner;
        (inner.kind, inner.msg, inner.line)
    }

    /// The first-class error value carried by this failure (kind + message).
    pub fn to_value(&self) -> Value {
        Value::error(self.inner.kind.clone(), self.inner.msg.clone())
    }

    /// Raise a first-class error value at the given line, unchanged (kind + message).
    pub fn from_value(value: &Value, line: usize) -> Option<RuntimeError> {
        match value {
            Value::Error(payload) => Some(RuntimeError::with_kind(line, payload.kind.clone(), payload.message.clone())),
            _ => None,
        }
    }
}

impl fmt::Debug for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Preserve the pre-boxing derived-Debug rendering exactly.
        f.debug_struct("RuntimeError")
            .field("msg", &self.inner.msg)
            .field("line", &self.inner.line)
            .field("kind", &self.inner.kind)
            .finish()
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.inner.line > 0 {
            write!(f, "line {}: {}", self.inner.line, self.inner.msg)
        } else {
            write!(f, "{}", self.inner.msg)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn iresult_stays_compact() {
        // Regression guard for #140: the boxed payload is one pointer,
        // so success results fit in registers instead of forcing a
        // 56-byte sret return on every fallible helper.
        assert_eq!(size_of::<RuntimeError>(), size_of::<usize>());
        assert_eq!(size_of::<IResult<()>>(), size_of::<usize>());
        assert_eq!(size_of::<IResult<usize>>(), 2 * size_of::<usize>());
        // Measured on x86_64: IResult<Value> is exactly Value-sized
        // (24 bytes), not Value + a discriminant word (32).
        assert_eq!(size_of::<IResult<Value>>(), size_of::<Value>());
        assert_eq!(size_of::<IResult<Value>>(), 24);
    }

    #[test]
    fn kind_msg_line_and_display_are_preserved() {
        let e = err_kind(7, "type", "bad thing");
        assert_eq!(e.kind(), "type");
        assert_eq!(e.msg(), "bad thing");
        assert_eq!(e.line(), 7);
        assert_eq!(format!("{e}"), "line 7: bad thing");
        assert_eq!(format!("{e:?}"), "RuntimeError { msg: \"bad thing\", line: 7, kind: \"type\" }");

        // new/err default the kind to "value", as before.
        let e = err(0, "oops");
        assert_eq!((e.kind(), e.msg(), e.line()), ("value", "oops", 0));
        assert_eq!(format!("{e}"), "oops");
    }

    #[test]
    fn value_round_trip_and_into_parts_preserve_payload() {
        let e = RuntimeError::with_kind(3, "user", "boom");
        let value = e.to_value();
        let raised = RuntimeError::from_value(&value, 9).expect("error value round-trips");
        assert_eq!((raised.kind(), raised.msg(), raised.line()), ("user", "boom", 9));

        let cloned = e.clone();
        assert_eq!((cloned.kind(), cloned.msg(), cloned.line()), ("user", "boom", 3));
        let (kind, msg, line) = e.into_parts();
        assert_eq!((kind.as_str(), msg.as_str(), line), ("user", "boom", 3));
    }
}
