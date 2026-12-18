//! Checked Value conversions, identifier validation, and host error helpers.

use super::*;

fn expected_err(expected: &str, value: &Value) -> HostError {
    HostError::type_error(format!("expected {}, got {}", expected, value.type_name()))
}

impl Value {
    pub fn as_i64(&self) -> Result<i64, HostError> {
        match self {
            Value::Number(Number::Int(i)) => Ok(*i),
            other => Err(expected_err("integer", other)),
        }
    }
    pub fn as_f64(&self) -> Result<f64, HostError> {
        match self {
            Value::Number(n) => Ok(n.as_f64()),
            other => Err(expected_err("number", other)),
        }
    }
    pub fn as_bool(&self) -> Result<bool, HostError> {
        match self {
            Value::Bool(b) => Ok(*b),
            other => Err(expected_err("bool", other)),
        }
    }
    pub fn as_str(&self) -> Result<&str, HostError> {
        match self {
            Value::Str(s) => Ok(s.as_str()),
            other => Err(expected_err("string", other)),
        }
    }
    pub fn as_string(&self) -> Result<String, HostError> { Ok(self.as_str()?.to_string()) }
    pub fn as_bytes(&self) -> Result<&[u8], HostError> {
        match self {
            Value::Bytes(data) => Ok(data.as_slice()),
            other => Err(expected_err("bytes", other)),
        }
    }
    pub fn as_bytes_vec(&self) -> Result<Vec<u8>, HostError> { Ok(self.as_bytes()?.to_vec()) }
    pub fn as_list_slice(&self) -> Result<&[Value], HostError> {
        match self {
            Value::List(items) => Ok(items.as_slice()),
            other => Err(expected_err("list", other)),
        }
    }
    pub fn as_list(&self) -> Result<Vec<Value>, HostError> { Ok(self.as_list_slice()?.to_vec()) }
    pub fn as_map_slice(&self) -> Result<&[(Value, Value)], HostError> {
        match self {
            Value::Map(pairs) => Ok(pairs.as_slice()),
            other => Err(expected_err("map", other)),
        }
    }
    pub fn as_map(&self) -> Result<Vec<(Value, Value)>, HostError> { Ok(self.as_map_slice()?.to_vec()) }
    pub fn checked_map(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
        Value::map(pairs)
    }
}

pub fn to_i64(value: &Value) -> Result<i64, HostError> { value.as_i64() }

pub fn to_f64(value: &Value) -> Result<f64, HostError> { value.as_f64() }

pub fn to_bool(value: &Value) -> Result<bool, HostError> { value.as_bool() }

pub fn to_string(value: &Value) -> Result<String, HostError> { value.as_string() }

pub fn to_bytes(value: &Value) -> Result<Vec<u8>, HostError> { value.as_bytes_vec() }

pub fn to_list(value: &Value) -> Result<Vec<Value>, HostError> { value.as_list() }

pub fn to_map(value: &Value) -> Result<Vec<(Value, Value)>, HostError> { value.as_map() }

pub fn map_value(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> { Value::checked_map(pairs) }

const KEYWORDS: &[&str] = &[
    "function", "if", "else", "while", "for", "in", "return", "break", "continue",
    "true", "false", "none", "and", "or", "not", "record", "try", "catch",
    "finally", "throw", "enum", "match", "elif", "import", "from", "as",
];

pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn is_valid_export_name(name: &str) -> bool {
    is_valid_identifier(name) && !KEYWORDS.contains(&name)
}

pub(crate) fn is_valid_dotted_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_valid_export_name)
}
