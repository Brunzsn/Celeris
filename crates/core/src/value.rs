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

/// A record declaration: nominal identity is this allocation (Rc identity),
/// not the name, so two declarations with the same name/fields differ.
#[derive(Debug, Clone)]
pub struct RecordTypeVal {
    pub name: String,
    pub fields: Vec<String>,
}

/// A record value: `fields` are stored in declaration order.
#[derive(Debug, Clone)]
pub struct RecordVal {
    pub typ: Rc<RecordTypeVal>,
    pub fields: Vec<Value>,
}

#[derive(Debug, Clone)]
pub enum Value {
    None,
    Bool(bool),
    Number(f64),
    Str(Rc<String>),
    List(Rc<Vec<Value>>),
    /// Insertion-ordered map: pairs stay in first-insertion order, and that
    /// order is what `keys()`/`values()`/`items()` and iteration expose.
    /// (Replacing an existing key keeps its original position.)
    Map(Rc<Vec<(Value, Value)>>),
    Function(Rc<FunctionVal>),
    Builtin(String),
    RecordType(Rc<RecordTypeVal>),
    Record(Rc<RecordVal>),
}

impl Value {
    pub fn str(s: impl Into<String>) -> Value { Value::Str(Rc::new(s.into())) }
    pub fn list(items: Vec<Value>) -> Value { Value::List(Rc::new(items)) }
    pub fn map(pairs: Vec<(Value, Value)>) -> Value { Value::Map(Rc::new(pairs)) }

    pub fn type_name(&self) -> String {
        match self {
            Value::None => "none".to_string(),
            Value::Bool(_) => "bool".to_string(),
            Value::Number(_) => "number".to_string(),
            Value::Str(_) => "string".to_string(),
            Value::List(_) => "list".to_string(),
            Value::Map(_) => "map".to_string(),
            Value::Function(_) | Value::Builtin(_) => "function".to_string(),
            Value::RecordType(_) => "type".to_string(),
            Value::Record(rec) => rec.typ.name.clone(),
        }
    }

    /// Declaration-order index of a record field, if this is a record declaring it.
    pub fn record_field_position(&self, name: &str) -> Option<usize> {
        match self {
            Value::Record(rec) => rec.typ.fields.iter().position(|f| f == name),
            _ => None,
        }
    }

    pub fn make_record_mut(&mut self) -> Result<&mut RecordVal, String> {
        match self {
            Value::Record(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected record, got {}", other.type_name())),
        }
    }

    /// Deep NaN scan for map-key validation (§4.8): true if this value is
    /// NaN or contains NaN anywhere inside lists/maps/records.
    pub fn contains_nan(&self) -> bool {
        match self {
            Value::Number(n) => n.is_nan(),
            Value::List(items) => items.iter().any(|v| v.contains_nan()),
            Value::Map(pairs) => pairs.iter().any(|(k, v)| k.contains_nan() || v.contains_nan()),
            Value::Record(rec) => rec.fields.iter().any(|v| v.contains_nan()),
            _ => false,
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

    /// Copy-on-write access to a list: `Rc::make_mut` clones the vector iff it is shared.
    pub fn make_list_mut(&mut self) -> Result<&mut Vec<Value>, String> {
        match self {
            Value::List(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected list, got {}", other.type_name())),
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
            Value::List(items) => {
                let parts: Vec<String> = items.iter().map(|v| v.repr()).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Map(pairs) => {
                let parts: Vec<String> = pairs.iter().map(|(k, v)| format!("{}: {}", k.repr(), v.repr())).collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Record(rec) => {
                if rec.fields.is_empty() {
                    format!("{} {{}}", rec.typ.name)
                } else {
                    let parts: Vec<String> = rec.typ.fields.iter().zip(rec.fields.iter()).map(|(name, v)| format!("{}: {}", name, v.repr())).collect();
                    format!("{} {{ {} }}", rec.typ.name, parts.join(", "))
                }
            }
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
            Value::List(_) | Value::Map(_) | Value::Record(_) => write!(f, "{}", self.repr()),
            Value::RecordType(typ) => write!(f, "<record {}>", typ.name),
            Value::Function(func) => match &func.name {
                Some(name) => write!(f, "<fn {}>", name),
                None => write!(f, "<function>"),
            },
            Value::Builtin(name) => write!(f, "<builtin {}>", name),
        }
    }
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
            (Value::List(a), Value::List(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
            }
            (Value::Map(a), Value::Map(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| matches!(map_get(b, k), Some(w) if w == v))
            }
            (Value::Function(a), Value::Function(b)) => Rc::ptr_eq(a, b),
            (Value::Builtin(a), Value::Builtin(b)) => a == b,
            (Value::RecordType(a), Value::RecordType(b)) => Rc::ptr_eq(a, b),
            (Value::Record(a), Value::Record(b)) => {
                Rc::ptr_eq(&a.typ, &b.typ)
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().zip(b.fields.iter()).all(|(x, y)| x == y)
            }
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