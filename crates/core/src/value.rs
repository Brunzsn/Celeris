use crate::ast::{Param, Stmt};
use std::collections::{HashMap, HashSet};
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
    pub params: Vec<Param>,
    pub body: Rc<Vec<Stmt>>,
    pub captured: HashMap<String, Value>,
    /// Names whose captured value was suppressed because an outer local was
    /// still uninitialized at definition time (SPEC 6.4). Reading such a name
    /// in the closure raises the uninitialized-local error instead of falling
    /// back to a module global or builtin. Disjoint from captured.
    pub captured_uninitialized: HashSet<String>,
}

/// Immutable first-class error payload: a stable kind category plus a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorVal {
    pub kind: String,
    pub message: String,
}

/// One declared variant of an enum type (name plus declared field names
/// in declaration order; empty fields means a zero-field variant).
#[derive(Debug, Clone)]
pub struct EnumVariantVal {
    pub name: String,
    pub fields: Vec<String>,
}

/// An enum declaration. Identity is the Rc allocation itself: two
/// declarations are different enum types even with the same name and
/// variants (Rc::ptr_eq, spec section 4.11).
#[derive(Debug, Clone)]
pub struct EnumTypeVal {
    pub name: String,
    pub variants: Vec<EnumVariantVal>,
}

impl EnumTypeVal {
    pub fn variant(&self, name: &str) -> Option<&EnumVariantVal> {
        self.variants.iter().find(|v| v.name == name)
    }
}

/// An enum value: its declaration, variant name, and field values in
/// declaration order. Immutable pure data (spec section 4.11).
#[derive(Debug, Clone)]
pub struct EnumVal {
    pub enum_type: Rc<EnumTypeVal>,
    pub variant: String,
    pub fields: Vec<(String, Value)>,
}

impl EnumVal {
    pub fn field_value(&self, name: &str) -> Option<&Value> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// Display/repr form: Name.Variant for a zero-field variant, else
    /// Name.Variant { field: repr, ... } in declaration order.
    pub fn render(&self) -> String {
        if self.fields.is_empty() {
            format!("{}.{}", self.enum_type.name, self.variant)
        } else {
            let parts: Vec<String> = self.fields.iter().map(|(n, v)| format!("{}: {}", n, v.repr())).collect();
            format!("{}.{} {{ {} }}", self.enum_type.name, self.variant, parts.join(", "))
        }
    }
}

/// A record type declaration (spec section 4.10). Only the declaration
/// identity is represented here so enum construction head resolution can
/// report the record-prefix error (spec section 3.3); record values and
/// record construction are a separate feature.
#[derive(Debug, Clone)]
pub struct RecordTypeVal {
    pub name: String,
    pub fields: Vec<String>,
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
    EnumType(Rc<EnumTypeVal>),
    EnumValue(Rc<EnumVal>),
    RecordType(Rc<RecordTypeVal>),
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

    pub fn type_name(&self) -> &str {
        match self {
            Value::None => "none",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::Str(_) => "string",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "list",
            Value::Map(_) => "map",
            Value::Function(_) | Value::Builtin(_) => "function",
            Value::EnumType(_) | Value::RecordType(_) => "type",
            Value::EnumValue(v) => &v.enum_type.name,
            Value::Error(_) => "error",
        }
    }

    /// Whether this value is, or recursively contains, a NaN number
    /// (the map-key rejection rule of spec section 4.8).
    pub fn contains_nan(&self) -> bool {
        contains_nan(self)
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
            Value::EnumValue(v) => v.render(),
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
            Value::EnumType(d) => write!(f, "<enum {}>", d.name),
            Value::RecordType(d) => write!(f, "<record {}>", d.name),
            Value::EnumValue(v) => write!(f, "{}", v.render()),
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
            (Value::EnumType(a), Value::EnumType(b)) => Rc::ptr_eq(a, b),
            (Value::RecordType(a), Value::RecordType(b)) => Rc::ptr_eq(a, b),
            (Value::EnumValue(a), Value::EnumValue(b)) => {
                Rc::ptr_eq(&a.enum_type, &b.enum_type)
                    && a.variant == b.variant
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().zip(b.fields.iter()).all(|((an, av), (bn, bv))| an == bn && av == bv)
            }
            (Value::Error(a), Value::Error(b)) => a.kind == b.kind && a.message == b.message,
            _ => false,
        }
    }
}

/// Exact error message for a NaN-containing map key (SPEC 4.8).
pub const NAN_MAP_KEY_MESSAGE: &str = "cannot use NaN as a map key";

/// Deep scan applied only to map key operations (SPEC 4.8): true iff the
/// value is NaN, or is a list/map containing NaN recursively in any
/// element, key, or value. Strings, bools, none, functions, and builtins
/// are always safe. NaN stored as a map value is fine on its own; it is
/// rejected here only when the whole value is used as a key. Shared
/// containers are visited once, so a shared key cannot blow up.
pub fn contains_nan(value: &Value) -> bool {
    fn scan(value: &Value, seen: &mut HashSet<usize>) -> bool {
        match value {
            Value::Number(n) => n.is_nan(),
            Value::List(items) => {
                if !seen.insert(Rc::as_ptr(items) as usize) { return false; }
                items.iter().any(|item| scan(item, seen))
            }
            Value::Map(pairs) => {
                if !seen.insert(Rc::as_ptr(pairs) as usize) { return false; }
                pairs.iter().any(|(k, v)| scan(k, seen) || scan(v, seen))
            }
            Value::EnumValue(ev) => {
                if !seen.insert(Rc::as_ptr(ev) as usize) { return false; }
                ev.fields.iter().any(|(_, f)| scan(f, seen))
            }
            _ => false,
        }
    }
    scan(value, &mut HashSet::new())
}

/// Reject a NaN-containing map key with the exact SPEC 4.8 message (kind "value").
pub fn validate_map_key(key: &Value, line: usize) -> crate::error::IResult<()> {
    if contains_nan(key) {
        Err(crate::error::err_kind(line, "value", NAN_MAP_KEY_MESSAGE))
    } else {
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn nan() -> Value { Value::Number(f64::NAN) }

    #[test]
    fn contains_nan_scans_lists_and_maps_deeply() {
        assert!(contains_nan(&nan()));
        assert!(contains_nan(&Value::list(vec![Value::Number(1.0), Value::list(vec![nan()])])));
        // NaN as a map value inside the key, and as a map key inside the key.
        assert!(contains_nan(&Value::map(vec![(Value::str("a"), nan())])));
        assert!(contains_nan(&Value::map(vec![(nan(), Value::Number(1.0))])));
        assert!(contains_nan(&Value::list(vec![Value::map(vec![(Value::str("a"), Value::list(vec![nan()]))])])));
        // Safe values.
        assert!(!contains_nan(&Value::None));
        assert!(!contains_nan(&Value::Bool(true)));
        assert!(!contains_nan(&Value::str("NaN")));
        assert!(!contains_nan(&Value::Number(1.5)));
        assert!(!contains_nan(&Value::list(vec![Value::Number(1.0), Value::map(vec![(Value::str("a"), Value::Number(2.0))])])));
        assert!(!contains_nan(&Value::Builtin("print".to_string())));
        assert!(!contains_nan(&Value::error("value", "x")));
        // Functions are safe keys even if a captured value is NaN.
        let func = Value::Function(Rc::new(FunctionVal {
            name: None,
            params: Vec::new(),
            body: Rc::new(Vec::new()),
            captured: HashMap::from([("x".to_string(), nan())]),
            captured_uninitialized: HashSet::new(),
        }));
        assert!(!contains_nan(&func));
    }

    #[test]
    fn contains_nan_shared_container_terminates() {
        let shared = Value::list(vec![Value::Number(1.0)]);
        let key = Value::list(vec![shared.clone(), shared]);
        assert!(!contains_nan(&key));
    }

    #[test]
    fn validate_map_key_error_message_and_line() {
        let err = validate_map_key(&Value::list(vec![nan()]), 7).unwrap_err();
        assert_eq!(err.msg, "cannot use NaN as a map key");
        assert_eq!(err.kind, "value");
        assert_eq!(err.line, 7);
        assert!(validate_map_key(&Value::str("a"), 7).is_ok());
        assert!(validate_map_key(&Value::map(vec![(Value::str("a"), nan())]), 1).is_err());
    }
}