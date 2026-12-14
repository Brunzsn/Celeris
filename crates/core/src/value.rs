use crate::ast::Stmt;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

/// A function value. `captured` is a by-value snapshot (plain `HashMap` clone) of the
/// variables visible at definition time: values inside are shared `Rc` handles, so a
/// later mutation goes through copy-on-write and can never disturb the defining scope.
/// There is deliberately no `RefCell` and no back-reference to the defining environment,
/// so a value graph can never contain a cycle (no GC needed; `Rc` reclaims on drop).
#[derive(Debug, Clone)]
pub struct FunctionVal {
    pub name: Option<String>,
    pub params: Vec<String>,
    pub body: Rc<Vec<Stmt>>,
    pub captured: HashMap<String, Value>,
}

/// Immutable first-class error payload: a stable kind category plus a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorVal {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum Value {
    None,
    Bool(bool),
    Number(f64),
    Str(Rc<String>),
    Bytes(Rc<Vec<u8>>),
    List(Rc<Vec<Value>>),
    /// Insertion-ordered map: pairs stay in first-insertion order, and that
    /// order is what `keys()`/`values()`/`items()` and iteration expose.
    /// (Replacing an existing key keeps its original position.)
    Map(Rc<Vec<(Value, Value)>>),
    Function(Rc<FunctionVal>),
    Builtin(String),
    Error(Rc<ErrorVal>),
}

impl Value {
    pub fn str(s: impl Into<String>) -> Value { Value::Str(Rc::new(s.into())) }
    pub fn bytes(data: Vec<u8>) -> Value { Value::Bytes(Rc::new(data)) }
    pub fn error(kind: impl Into<String>, message: impl Into<String>) -> Value {
        Value::Error(Rc::new(ErrorVal { kind: kind.into(), message: message.into() }))
    }
    pub fn list(items: Vec<Value>) -> Value { Value::List(Rc::new(items)) }
    pub fn map(pairs: Vec<(Value, Value)>) -> Value { Value::Map(Rc::new(pairs)) }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::None => "none",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::Str(_) => "string",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "list",
            Value::Map(_) => "map",
            Value::Function(_) | Value::Builtin(_) => "function",
            Value::Error(_) => "error",
        }
    }

    /// Only `false` and `none` are falsy (Lua-like); `0`, `""`, `[]` are truthy.
    pub fn truthy(&self) -> bool {
        !matches!(self, Value::None | Value::Bool(false))
    }

    pub fn list_items(&self) -> Result<&Vec<Value>, String> {
        match self { Value::List(v) => Ok(v), other => Err(format!("expected list, got {}", other.type_name())) }
    }
    pub fn map_pairs(&self) -> Result<&Vec<(Value, Value)>, String> {
        match self { Value::Map(v) => Ok(v), other => Err(format!("expected map, got {}", other.type_name())) }
    }
    pub fn bytes_items(&self) -> Result<&Vec<u8>, String> {
        match self { Value::Bytes(v) => Ok(v), other => Err(format!("expected bytes, got {}", other.type_name())) }
    }

    /// Copy-on-write access to a list: `Rc::make_mut` clones the vector iff it is shared.
    pub fn make_list_mut(&mut self) -> Result<&mut Vec<Value>, String> {
        match self {
            Value::List(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected list, got {}", other.type_name())),
        }
    }
    /// Copy-on-write access to bytes: `Rc::make_mut` clones the buffer iff shared.
    pub fn make_bytes_mut(&mut self) -> Result<&mut Vec<u8>, String> {
        match self {
            Value::Bytes(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected bytes, got {}", other.type_name())),
        }
    }
    /// Copy-on-write access to a map: `Rc::make_mut` clones the pairs iff shared.
    pub fn make_map_mut(&mut self) -> Result<&mut Vec<(Value, Value)>, String> {
        match self {
            Value::Map(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }

    /// Nested (repr) rendering used inside containers and by the REPL: strings are quoted.
    pub fn repr(&self) -> String {
        match self {
            Value::Str(s) => format!("{:?}", &**s),
            Value::Bytes(data) => bytes_repr(data),
            Value::List(items) => {
                let parts: Vec<String> = items.iter().map(|v| v.repr()).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Map(pairs) => {
                let parts: Vec<String> = pairs.iter().map(|(k, v)| format!("{}: {}", k.repr(), v.repr())).collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Error(payload) => format!("error({:?}, {:?})", payload.kind, payload.message),
            other => format!("{}", other),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::None => write!(f, "none"),
            Value::Bool(b) => write!(f, "{}", b),
            Value::Number(n) => write!(f, "{}", format_number(*n)),
            Value::Str(s) => write!(f, "{}", s),
            Value::Bytes(data) => write!(f, "{}", bytes_repr(data)),
            Value::List(_) | Value::Map(_) => write!(f, "{}", self.repr()),
            Value::Function(func) => match &func.name {
                Some(name) => write!(f, "<fn {}>", name),
                None => write!(f, "<function>"),
            },
            Value::Builtin(name) => write!(f, "<builtin {}>", name),
            Value::Error(payload) => write!(f, "{}", payload.message),
        }
    }
}

/// Bytes display/repr text (SPEC 4.7): both forms are identical.
pub fn bytes_repr(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() + 3);
    out.push_str("b\"");
    for &b in data {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            92 => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7E => out.push(b as char),
            _ => out.push_str(&format!("\\x{:02x}", b)),
        }
    }
    out.push('"');
    out
}

pub fn format_number(n: f64) -> String {
    if n == 0.0 { return "0".to_string(); }
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        return format!("{}", n as i64);
    }
    format!("{}", n)
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::None, Value::None) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => **a == **b,
            (Value::Bytes(a), Value::Bytes(b)) => **a == **b,
            (Value::List(a), Value::List(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
            }
            (Value::Map(a), Value::Map(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| matches!(map_get(b, k), Some(w) if w == v))
            }
            (Value::Function(a), Value::Function(b)) => Rc::ptr_eq(a, b),
            (Value::Builtin(a), Value::Builtin(b)) => a == b,
            (Value::Error(a), Value::Error(b)) => a.kind == b.kind && a.message == b.message,
            _ => false,
        }
    }
}

pub fn map_get<'a>(pairs: &'a [(Value, Value)], key: &Value) -> Option<&'a Value> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn map_position(pairs: &[(Value, Value)], key: &Value) -> Option<usize> {
    pairs.iter().position(|(k, _)| k == key)
}

/// Insert or replace in an (already uniquely-owned, via `Rc::make_mut`) pair list.
pub fn map_insert(pairs: &mut Vec<(Value, Value)>, key: Value, value: Value) {
    if let Some(pos) = map_position(pairs, &key) {
        pairs[pos].1 = value;
    } else {
        pairs.push((key, value));
    }
}