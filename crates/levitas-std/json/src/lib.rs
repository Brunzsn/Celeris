#![forbid(unsafe_code)]

//! Bundled native module std.json (SPEC 10.5): strict RFC 8259 JSON
//! parsing (parse) and compact serialization (stringify) over core
//! Levitas values. Hand-written; no external dependencies.

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::value::{Number, Value};

/// Maximum nesting of arrays/objects (SPEC 10.5).
pub const MAX_DEPTH: usize = 256;

/// The std.json native module descriptor (exports parse, stringify).
/// Registration only records this descriptor; the module materializes
/// lazily on first import (SPEC 10.6).
pub fn json_module() -> NativeModule {
    NativeModule::new("std.json")
        .function("parse", Arity::exact(1), parse_native)
        .function("stringify", Arity::exact(1), stringify_native)
}

fn parse_native(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let Some(arg) = args.first() else {
        return Err(HostError::arity("parse() expects 1 argument(s), got 0"));
    };
    let Value::Str(text) = arg else {
        return Err(HostError::type_error(format!(
            "parse() argument must be a string, got {}",
            arg.type_name()
        )));
    };
    parse_json(text)
}

fn stringify_native(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let Some(arg) = args.first() else {
        return Err(HostError::arity("stringify() expects 1 argument(s), got 0"));
    };
    Ok(Value::str(stringify_json(arg)?))
}

/// Parse strict RFC 8259 JSON text into core values only (SPEC 10.5).
/// Every failure is a HostError of kind "parse" whose message reports
/// the line and column where the problem was found.
pub fn parse_json(text: &str) -> Result<Value, HostError> {
    let mut parser = Parser {
        chars: text.chars().collect(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.chars.len() {
        return Err(parser.err_at(parser.pos, "trailing characters after JSON value"));
    }
    Ok(value)
}

/// Serialize a core value to compact JSON text (SPEC 10.5). Unrepresentable
/// values raise kind "value"; cells/host handles are never traversed.
pub fn stringify_json(value: &Value) -> Result<String, HostError> {
    let mut out = String::new();
    write_value(value, 0, &mut out)?;
    Ok(out)
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn line_col(&self, pos: usize) -> (usize, usize) {
        let mut line = 1usize;
        let mut col = 1usize;
        for &c in &self.chars[..pos.min(self.chars.len())] {
            if c == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        (line, col)
    }

    fn err_at(&self, pos: usize, msg: &str) -> HostError {
        let (line, col) = self.line_col(pos);
        HostError::parse(format!("{} at line {}, column {}", msg, line, col))
    }

    fn err(&self, msg: &str) -> HostError {
        self.err_at(self.pos, msg)
    }

    fn nesting_err(&self, pos: usize) -> HostError {
        let (line, col) = self.line_col(pos);
        HostError::parse(format!(
            "JSON nesting is too deep (limit {}) at line {}, column {}",
            MAX_DEPTH, line, col
        ))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, HostError> {
        match self.peek() {
            None => Err(self.err("unexpected end of input")),
            Some('n') => self.parse_literal("null", Value::None),
            Some('t') => self.parse_literal("true", Value::Bool(true)),
            Some('f') => self.parse_literal("false", Value::Bool(false)),
            Some('"') => Ok(Value::str(self.parse_string()?)),
            Some('[') => {
                if depth + 1 > MAX_DEPTH {
                    return Err(self.nesting_err(self.pos));
                }
                self.pos += 1;
                self.parse_array(depth + 1)
            }
            Some('{') => {
                if depth + 1 > MAX_DEPTH {
                    return Err(self.nesting_err(self.pos));
                }
                self.pos += 1;
                self.parse_object(depth + 1)
            }
            Some('-' | '0'..='9') => self.parse_number(),
            Some(c) => Err(self.err(&format!("unexpected character '{}'", c))),
        }
    }

    fn parse_literal(&mut self, word: &str, value: Value) -> Result<Value, HostError> {
        let start = self.pos;
        for expected in word.chars() {
            if self.peek() != Some(expected) {
                return Err(self.err_at(start, &format!("invalid literal, expected '{}'", word)));
            }
            self.pos += 1;
        }
        Ok(value)
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, HostError> {
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Ok(Value::list(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some(']') => {
                    self.pos += 1;
                    return Ok(Value::list(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, HostError> {
        let mut pairs: Vec<(Value, Value)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Value::map(pairs);
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(self.err("expected string key in object"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(self.err("expected ':' after object key"));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value(depth)?;
            // Collect raw pairs; the single Value::map fold at '}'
            // (below) handles duplicate keys (last value, first
            // position). No per-entry validation happens here (the
            // former map_insert could not fail either, and string keys
            // can never be NaN keys), so deferring the fold cannot
            // reorder anything: syntax errors later in the input are
            // still reported first, in input order, and the collected
            // pairs are simply discarded on error, as before.
            pairs.push((Value::str(key), value));
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some('}') => {
                    self.pos += 1;
                    return Value::map(pairs);
                }
                _ => return Err(self.err("expected ',' or '}' in object")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, HostError> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err("unterminated string"));
            };
            match c {
                '"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                '\\' => {
                    let escape_start = self.pos;
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(self.err_at(escape_start, "unterminated escape in string"));
                    };
                    self.pos += 1;
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let cp = self.parse_hex4(escape_start)?;
                            if (0xD800..=0xDBFF).contains(&cp) {
                                if self.peek() == Some('\\')
                                    && self.chars.get(self.pos + 1) == Some(&'u')
                                {
                                    let pair_start = self.pos;
                                    self.pos += 2;
                                    let lo = self.parse_hex4(pair_start)?;
                                    if !(0xDC00..=0xDFFF).contains(&lo) {
                                        return Err(self.err_at(
                                            escape_start,
                                            "lone high surrogate in string escape",
                                        ));
                                    }
                                    let scalar = 0x1_0000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                    out.push(
                                        char::from_u32(scalar).expect("surrogate pair is a scalar"),
                                    );
                                } else {
                                    return Err(self.err_at(
                                        escape_start,
                                        "lone high surrogate in string escape",
                                    ));
                                }
                            } else if (0xDC00..=0xDFFF).contains(&cp) {
                                return Err(self
                                    .err_at(escape_start, "lone low surrogate in string escape"));
                            } else {
                                out.push(
                                    char::from_u32(cp)
                                        .expect("non-surrogate BMP value is a scalar"),
                                );
                            }
                        }
                        _ => {
                            return Err(
                                self.err_at(escape_start, &format!("invalid escape '\\{}'", esc))
                            );
                        }
                    }
                }
                c if (c as u32) < 0x20 => {
                    return Err(self.err("unescaped control character in string"));
                }
                c => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn parse_hex4(&mut self, escape_start: usize) -> Result<u32, HostError> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let Some(c) = self.peek() else {
                return Err(self.err_at(escape_start, "unterminated \\u escape in string"));
            };
            let Some(digit) = c.to_digit(16) else {
                return Err(self.err_at(escape_start, "invalid hex digit in \\u escape"));
            };
            value = value * 16 + digit;
            self.pos += 1;
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<Value, HostError> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        match self.peek() {
            Some('0') => {
                self.pos += 1;
                if matches!(self.peek(), Some('0'..='9')) {
                    return Err(self.err_at(start, "leading zero in number"));
                }
            }
            Some('1'..='9') => {
                while matches!(self.peek(), Some('0'..='9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err_at(start, "invalid number")),
        }
        let mut is_float_token = false;
        if self.peek() == Some('.') {
            is_float_token = true;
            self.pos += 1;
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(self.err("expected digit after decimal point in number"));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float_token = true;
            self.pos += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(self.err("expected digit in number exponent"));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
            }
        }
        let token: String = self.chars[start..self.pos].iter().collect();
        if !is_float_token {
            match token.parse::<i64>() {
                Ok(i) => Ok(Value::int(i)),
                Err(_) => Err(self.err_at(start, "integer number out of range")),
            }
        } else {
            match token.parse::<f64>() {
                Ok(f) if f.is_finite() => Ok(Value::float(f)),
                Ok(_) => Err(self.err_at(start, "number out of range")),
                Err(_) => Err(self.err_at(start, "invalid number")),
            }
        }
    }
}

fn nesting_value_err() -> HostError {
    HostError::value(format!("JSON nesting is too deep (limit {})", MAX_DEPTH))
}

// The fallback arm is currently unreachable (every variant above is
// explicit); it keeps any future value kind (e.g. a cell handle, which
// per SPEC 10.5 also has no JSON form and is never traversed) an error
// by construction instead of a compile-time surprise.
#[allow(unreachable_patterns)]
fn write_value(value: &Value, depth: usize, out: &mut String) -> Result<(), HostError> {
    match value {
        Value::None => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(Number::Int(i)) => out.push_str(&i.to_string()),
        Value::Number(Number::Float(f)) => {
            if f.is_nan() {
                return Err(HostError::value("cannot serialize NaN as JSON"));
            }
            if f.is_infinite() {
                return Err(HostError::value("cannot serialize infinity as JSON"));
            }
            out.push_str(&format_float(*f));
        }
        Value::Str(s) => write_json_string(s, out),
        Value::List(items) => {
            if depth + 1 > MAX_DEPTH {
                return Err(nesting_value_err());
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, depth + 1, out)?;
            }
            out.push(']');
        }
        Value::Map(pairs) => {
            if depth + 1 > MAX_DEPTH {
                return Err(nesting_value_err());
            }
            out.push('{');
            for (i, (key, val)) in pairs.iter().enumerate() {
                let Value::Str(key) = key else {
                    return Err(HostError::value(
                        "cannot serialize map with non-string key as JSON",
                    ));
                };
                if i > 0 {
                    out.push(',');
                }
                write_json_string(key, out);
                out.push(':');
                write_value(val, depth + 1, out)?;
            }
            out.push('}');
        }
        Value::Record(rec) => {
            if depth + 1 > MAX_DEPTH {
                return Err(nesting_value_err());
            }
            out.push('{');
            for (i, (field, val)) in rec.typ.fields.iter().zip(rec.fields.iter()).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(field, out);
                out.push(':');
                write_value(val, depth + 1, out)?;
            }
            out.push('}');
        }
        Value::Error(_) => return Err(HostError::value("cannot serialize error as JSON")),
        Value::NativeFunction(_) | Value::Builtin(_) => {
            return Err(HostError::value("cannot serialize function as JSON"));
        }
        Value::RecordType(_) => {
            return Err(HostError::value("cannot serialize record type as JSON"));
        }
        Value::EnumValue(_) => return Err(HostError::value("cannot serialize enum as JSON")),
        Value::EnumType(_) => return Err(HostError::value("cannot serialize enum type as JSON")),
        Value::Bytes(_) => return Err(HostError::value("cannot serialize bytes as JSON")),
        Value::Host(_) => return Err(HostError::value("cannot serialize host as JSON")),
        Value::Task(_) => return Err(HostError::value("cannot serialize task as JSON")),
        Value::Channel(_) => return Err(HostError::value("cannot serialize channel as JSON")),
        Value::Module(_) => return Err(HostError::value("cannot serialize module as JSON")),
        other => {
            return Err(HostError::value(format!(
                "cannot serialize {} as JSON",
                other.type_name()
            )));
        }
    }
    Ok(())
}

fn format_float(f: f64) -> String {
    let text = format!("{:?}", f);
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text
    } else {
        format!("{}.0", text)
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
#[cfg(test)]
mod tests {
    use super::*;
    use levitas_core::value::{
        EnumTypeVal, EnumVal, EnumVariantVal, ModuleVal, RecordTypeVal, RecordVal,
    };
    use levitas_core::{HostType, NativeFnVal};
    use std::rc::Rc;

    fn map_of(pairs: Vec<(Value, Value)>) -> Value { Value::map(pairs).expect("valid map") }

    fn parse_ok(text: &str) -> Value {
        parse_json(text).expect("parse should succeed")
    }
    fn parse_err(text: &str) -> HostError {
        parse_json(text).expect_err("parse should fail")
    }
    fn assert_parse_err(text: &str) {
        let e = parse_err(text);
        assert_eq!(e.kind(), "parse", "input {:?}: {}", text, e);
        assert!(
            e.message().contains("line "),
            "input {:?}: {}",
            text,
            e.message()
        );
        assert!(
            e.message().contains("column "),
            "input {:?}: {}",
            text,
            e.message()
        );
    }
    fn stringify_ok(value: &Value) -> String {
        stringify_json(value).expect("stringify should succeed")
    }
    fn assert_stringify_err(value: &Value, expected: &str) {
        let e = stringify_json(value).expect_err("stringify should fail");
        assert_eq!(e.kind(), "value", "{}", e);
        assert_eq!(e.message(), expected);
    }

    #[test]
    fn parse_scalars_and_top_level_values() {
        assert_eq!(parse_ok("null"), Value::None);
        assert_eq!(parse_ok("true"), Value::Bool(true));
        assert_eq!(parse_ok("false"), Value::Bool(false));
        assert_eq!(parse_ok("\"hi\""), Value::str("hi"));
        assert_eq!(parse_ok("42"), Value::int(42));
        assert_eq!(parse_ok("-12"), Value::int(-12));
        assert_eq!(parse_ok("0"), Value::int(0));
        assert_eq!(parse_ok("-0"), Value::int(0));
        assert_eq!(stringify_ok(&parse_ok("2.0")), "2.0");
        assert_eq!(stringify_ok(&parse_ok("-0.0")), "-0.0");
        assert_eq!(stringify_ok(&parse_ok("1e2")), "100.0");
        assert_eq!(parse_ok("2.5"), Value::float(2.5));
        assert_eq!(parse_ok("[]"), Value::list(vec![]));
        assert_eq!(parse_ok("{}"), map_of(vec![]));
        assert_eq!(
            parse_ok("[1, 2.5, null, true, \"x\"]").repr(),
            "[1, 2.5, none, true, \"x\"]"
        );
    }

    #[test]
    fn parse_objects_order_and_duplicate_keys() {
        let v = parse_ok(r#"{"b": 1, "a": [true, null], "c": {"d": 2.5}}"#);
        assert_eq!(
            v.repr(),
            "{\"b\": 1, \"a\": [true, none], \"c\": {\"d\": 2.5}}"
        );
        let dup = parse_ok(r#"{"a": 1, "b": 2, "a": 3}"#);
        assert_eq!(dup.repr(), "{\"a\": 3, \"b\": 2}");
        assert_eq!(stringify_ok(&dup), r#"{"a":3,"b":2}"#);
        // Keys that decode to the same string fold together too.
        assert_eq!(parse_ok(r#"{"a": 1, "\u0061": 2}"#).repr(), "{\"a\": 2}");
    }

    #[test]
    fn parse_large_object_is_linear_and_folds_once() {
        use std::time::{Duration, Instant};
        let object_text = |n: usize, dup_tail: bool| {
            let mut text = String::from("{");
            for i in 0..n {
                if i > 0 {
                    text.push(',');
                }
                text.push_str(&format!("\"k{i}\":{i}"));
            }
            if dup_tail {
                text.push_str(",\"k0\":9999,\"\\u006b1\":8888");
            }
            text.push('}');
            text
        };
        // Deterministic structural checks at scale: 4096 distinct
        // keys, then duplicates of k0 and k1 (the latter via a
        // decoded escape) -- last value wins, first position kept,
        // by the single final fold.
        let text = object_text(4096, true);
        let v = parse_ok(&text);
        let pairs = v.map_pairs().expect("object");
        assert_eq!(pairs.len(), 4096);
        assert_eq!(pairs[0], (Value::str("k0"), Value::int(9999)));
        assert_eq!(pairs[1], (Value::str("k1"), Value::int(8888)));
        assert_eq!(pairs[2], (Value::str("k2"), Value::int(2)));
        assert_eq!(pairs[4095], (Value::str("k4095"), Value::int(4095)));
        // Empty object still constructs through the same final fold.
        assert_eq!(parse_ok("{}").map_pairs().expect("empty object").len(), 0);
        // Stringify round-trip preserves order and content exactly.
        let mut expected = String::from("{");
        for i in 0..4096usize {
            if i > 0 {
                expected.push(',');
            }
            let value = if i == 0 { 9999 } else if i == 1 { 8888 } else { i as i64 };
            expected.push_str(&format!("\"k{i}\":{value}"));
        }
        expected.push('}');
        assert_eq!(stringify_ok(&v), expected);

        // Timing: octupling N must not multiply per-entry cost the
        // way the former double quadratic fold did (best-of-many,
        // minimum is robust to scheduler pauses).
        let best = |n: usize, reps: usize| {
            let text = object_text(n, false);
            let mut best = Duration::MAX;
            for _ in 0..reps {
                let started = Instant::now();
                let parsed = parse_ok(&text);
                let elapsed = started.elapsed();
                assert_eq!(parsed.map_pairs().expect("object").len(), n);
                best = best.min(elapsed);
            }
            best
        };
        let _ = best(512, 3);
        let _ = best(4096, 3);
        let small_best = best(512, 21);
        let large_best = best(4096, 21);
        let small_per_entry = small_best / 512u32;
        let large_per_entry = large_best / 4096u32;
        eprintln!(
            "json object parse: N=512 best={small_best:?} ({small_per_entry:?}/entry), N=4096 best={large_best:?} ({large_per_entry:?}/entry)"
        );
        assert!(
            large_per_entry <= small_per_entry * 4,
            "per-entry JSON object parse cost grew superlinearly: {small_per_entry:?}/entry vs {large_per_entry:?}/entry (expected ~linear)"
        );
        assert!(
            large_best < Duration::from_secs(2),
            "large JSON object parse must stay fast, took {large_best:?}"
        );
    }

    #[test]
    fn parse_object_syntax_errors_after_duplicate_still_win() {
        // Duplicate keys are only folded by the final Value::map
        // after the closing brace; a syntax error anywhere later in
        // the object is still a parse error (never swallowed or
        // replaced by construction), exactly as before.
        for (text, needle) in [
            (r#"{"a":1,"b":2,"a":3,}"#, "expected string key in object"),
            (r#"{"a":1,"a":tru}"#, "invalid literal, expected 'true'"),
            (r#"{"a":1,"a" 2}"#, "expected ':' after object key"),
            (r#"{"a":1,"a":2"#, "expected ',' or '}' in object"),
        ] {
            let e = parse_err(text);
            assert_eq!(e.kind(), "parse", "input {text}: {e}");
            assert!(
                e.message().contains(needle),
                "input {text}: expected {needle:?} in {e}"
            );
        }
        // The same duplicate without the trailing error folds normally.
        assert_eq!(
            parse_ok(r#"{"a":1,"b":2,"a":3}"#).repr(),
            "{\"a\": 3, \"b\": 2}"
        );
    }

    #[test]
    fn parse_whitespace_and_trailing_data() {
        assert_eq!(
            parse_ok(" \t\r\n [1 , 2] \t\n"),
            Value::list(vec![Value::int(1), Value::int(2)])
        );
        assert_eq!(parse_ok("\n{\"a\" : 1 }\r\n").repr(), "{\"a\": 1}");
        assert_parse_err("1 2");
        assert_parse_err("{} x");
        assert_parse_err("[1,]extra");
        assert_parse_err("");
        assert_parse_err("  \t\n ");
        assert_parse_err("[1, 2");
        assert_parse_err("{\"a\": 1");
        assert_parse_err("{\"a\" 1}");
        assert_parse_err("{a: 1}");
        assert_parse_err("{'a': 1}");
        assert_parse_err("[1 2]");
        assert_parse_err("[,]");
        assert_parse_err("[1,]");
        assert_parse_err("{\"a\":1,}");
        assert_parse_err("tru");
        assert_parse_err("nulll");
        assert_parse_err("fals");
        assert_parse_err("True");
        assert_parse_err("\u{000B}1");
        assert_parse_err("\u{000C}1");
    }

    #[test]
    fn parse_string_escapes() {
        assert_eq!(
            parse_ok(r#""\"\\\/\b\f\n\r\t""#),
            Value::str("\"\\/\u{0008}\u{000C}\n\r\t")
        );
        assert_eq!(parse_ok(r#""é""#), Value::str("é"));
        assert_eq!(parse_ok(r#""\u00e9\u4e2d""#), Value::str("é中"));
        let pair = parse_ok(r#""\uD83D\uDE00""#);
        assert_eq!(pair, Value::str("\u{1F600}"));
        assert_eq!(stringify_ok(&pair), "\"\u{1F600}\"");
        assert_eq!(
            parse_ok("\"héllo \u{1F600}\""),
            Value::str("héllo \u{1F600}")
        );
        assert_eq!(parse_ok("\"\u{007F}\""), Value::str("\u{007F}"));
    }

    #[test]
    fn parse_string_errors() {
        assert_parse_err(r#""\x""#);
        assert_parse_err(r#""\u12G4""#);
        assert_parse_err(r#""\u12""#);
        assert_parse_err(r#""\uD83D""#);
        assert_parse_err(r#""\uDE00""#);
        assert_parse_err(r#""\uD83D\u0041""#);
        assert_parse_err(r#""\uD83Dx""#);
        assert_parse_err(r#""\uD83D\n""#);
        assert_parse_err("\"unterminated");
        assert_parse_err("\"line1\nline2\"");
        assert_parse_err("\"\u{0001}\u{001F}\"");
        assert_parse_err("\"\t\"");
    }

    #[test]
    fn parse_number_grammar_and_range() {
        assert_eq!(parse_ok("9223372036854775807"), Value::int(i64::MAX));
        assert_eq!(parse_ok("-9223372036854775808"), Value::int(i64::MIN));
        assert_parse_err("9223372036854775808");
        assert_parse_err("-9223372036854775809");
        assert_parse_err("99999999999999999999999999");
        assert_parse_err("01");
        assert_parse_err("-01");
        assert_parse_err("+1");
        assert_parse_err(".5");
        assert_parse_err("1.");
        assert_parse_err("1e");
        assert_parse_err("1e+");
        assert_parse_err("1E-");
        assert_parse_err("-");
        assert_parse_err("--1");
        assert_parse_err("NaN");
        assert_parse_err("Infinity");
        assert_parse_err("-Infinity");
        assert_parse_err("1e999");
        assert_parse_err("-1e999");
        assert_parse_err("2e308");
        assert_eq!(parse_ok("1.7976931348623157e308"), Value::float(f64::MAX));
        assert_eq!(parse_ok("-0.0"), Value::float(-0.0));
        assert_eq!(parse_ok("1e-9999"), Value::float(0.0));
        assert_eq!(parse_ok("0.1"), Value::float(0.1));
        assert_eq!(parse_ok("-12.5e2"), Value::float(-1250.0));
        assert_eq!(parse_ok("9007199254740993"), Value::int(9007199254740993));
        assert!(parse_ok("9007199254740993") != Value::float(9007199254740992.0));
    }

    #[test]
    fn parse_error_positions_multiline() {
        let e = parse_err("[1,\n2,\n@]");
        assert_eq!(e.kind(), "parse");
        assert!(e.message().contains("line 3, column 1"), "{}", e.message());
        let e = parse_err("{\n  \"a\": tru\n}");
        assert!(e.message().contains("line 2"), "{}", e.message());
        let e = parse_err("1\n\n2");
        assert!(e.message().contains("line 3, column 1"), "{}", e.message());
    }

    fn deep_array_text(depth: usize) -> String {
        format!("{}{}{}", "[".repeat(depth), "0", "]".repeat(depth))
    }
    fn deep_object_text(depth: usize) -> String {
        let mut s = String::new();
        for _ in 0..depth {
            s.push_str("{\"a\":");
        }
        s.push('0');
        for _ in 0..depth {
            s.push('}');
        }
        s
    }
    fn deep_mixed_text(depth: usize) -> String {
        let mut s = String::new();
        for i in 0..depth {
            if i % 2 == 0 {
                s.push('[');
            } else {
                s.push_str("{\"a\":");
            }
        }
        s.push('0');
        for i in (0..depth).rev() {
            if i % 2 == 0 {
                s.push(']');
            } else {
                s.push('}');
            }
        }
        s
    }

    #[test]
    fn parse_nesting_limit_256() {
        assert!(parse_json(&deep_array_text(256)).is_ok());
        assert!(parse_json(&deep_object_text(256)).is_ok());
        assert!(parse_json(&deep_mixed_text(256)).is_ok());
        for text in [
            deep_array_text(257),
            deep_object_text(257),
            deep_mixed_text(257),
        ] {
            let e = parse_json(&text).expect_err("too deep must fail");
            assert_eq!(e.kind(), "parse");
            assert!(
                e.message()
                    .starts_with("JSON nesting is too deep (limit 256)"),
                "{}",
                e.message()
            );
            assert!(e.message().contains("line 1, column "), "{}", e.message());
        }
        // For a pure array text the 257th '[' sits at line 1, column 257.
        let e = parse_json(&deep_array_text(257)).expect_err("too deep must fail");
        assert!(
            e.message().contains("line 1, column 257"),
            "{}",
            e.message()
        );
        let e = parse_json(&"[".repeat(100_000)).expect_err("very deep must fail");
        assert_eq!(e.kind(), "parse");
        assert!(e.message().contains("JSON nesting is too deep (limit 256)"));
    }

    #[test]
    fn stringify_scalars_and_float_formatting() {
        assert_eq!(stringify_ok(&Value::None), "null");
        assert_eq!(stringify_ok(&Value::Bool(true)), "true");
        assert_eq!(stringify_ok(&Value::Bool(false)), "false");
        assert_eq!(stringify_ok(&Value::int(0)), "0");
        assert_eq!(stringify_ok(&Value::int(i64::MIN)), "-9223372036854775808");
        assert_eq!(stringify_ok(&Value::int(i64::MAX)), "9223372036854775807");
        assert_eq!(stringify_ok(&Value::float(2.0)), "2.0");
        assert_eq!(stringify_ok(&Value::float(0.0)), "0.0");
        assert_eq!(stringify_ok(&Value::float(-0.0)), "-0.0");
        assert_eq!(stringify_ok(&Value::float(1.5)), "1.5");
        assert_eq!(stringify_ok(&Value::float(-1250.0)), "-1250.0");
        assert_eq!(stringify_ok(&Value::float(0.1)), "0.1");
        for f in [
            1e300,
            1e-300,
            5e-324,
            f64::MAX,
            f64::MIN_POSITIVE,
            1e16,
            1e21,
            123456789.25,
        ] {
            let text = stringify_ok(&Value::float(f));
            assert!(
                text.contains('.') || text.contains('e'),
                "{} -> {}",
                f,
                text
            );
            assert_eq!(parse_ok(&text), Value::float(f), "{} -> {}", f, text);
        }
        assert_stringify_err(&Value::float(f64::NAN), "cannot serialize NaN as JSON");
        assert_stringify_err(
            &Value::float(f64::INFINITY),
            "cannot serialize infinity as JSON",
        );
        assert_stringify_err(
            &Value::float(f64::NEG_INFINITY),
            "cannot serialize infinity as JSON",
        );
        assert_stringify_err(
            &Value::list(vec![Value::int(1), Value::float(f64::NAN)]),
            "cannot serialize NaN as JSON",
        );
    }

    #[test]
    fn stringify_float_round_trip_bit_exact() {
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut checked = 0;
        for _ in 0..20_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let f = f64::from_bits(state);
            if !f.is_finite() {
                continue;
            }
            let text = stringify_ok(&Value::float(f));
            let back = parse_ok(&text);
            match back {
                Value::Number(Number::Float(g)) => {
                    assert_eq!(g.to_bits(), f.to_bits(), "{} -> {}", f, text)
                }
                other => panic!(
                    "expected float back, got {} for {} -> {}",
                    other.repr(),
                    f,
                    text
                ),
            }
            checked += 1;
        }
        assert!(checked > 10_000);
    }

    #[test]
    fn stringify_string_escapes_all_controls() {
        assert_eq!(stringify_ok(&Value::str("plain")), "\"plain\"");
        assert_eq!(stringify_ok(&Value::str("")), "\"\"");
        assert_eq!(stringify_ok(&Value::str("a\"b\\c/d")), r#""a\"b\\c/d""#);
        assert_eq!(
            stringify_ok(&Value::str("\u{0008}\u{000C}\n\r\t")),
            r#""\b\f\n\r\t""#
        );
        for cp in 0x00u32..=0x1Fu32 {
            let c = char::from_u32(cp).expect("control is a scalar");
            let text = stringify_ok(&Value::str(c.to_string()));
            let expected = match c {
                '\u{0008}' => "\"\\b\"".to_string(),
                '\u{000C}' => "\"\\f\"".to_string(),
                '\n' => "\"\\n\"".to_string(),
                '\r' => "\"\\r\"".to_string(),
                '\t' => "\"\\t\"".to_string(),
                _ => format!("\"\\u{:04x}\"", cp),
            };
            assert_eq!(text, expected, "U+{:04X}", cp);
            assert_eq!(parse_ok(&text), Value::str(c.to_string()));
        }
        assert_eq!(
            stringify_ok(&Value::str("\u{007F}é\u{1F600}")),
            "\"\u{007F}é\u{1F600}\""
        );
    }

    #[test]
    fn stringify_containers_order_and_round_trip() {
        let v = map_of(vec![
            (
                Value::str("b"),
                Value::list(vec![Value::int(1), Value::float(2.5), Value::None]),
            ),
            (Value::str("a"), Value::Bool(true)),
        ]);
        assert_eq!(stringify_ok(&v), r#"{"b":[1,2.5,null],"a":true}"#);
        // Map keys are escaped exactly like string values.
        assert_eq!(
            stringify_ok(&map_of(vec![(Value::str("a\"b\\c"), Value::int(1))])),
            r#"{"a\"b\\c":1}"#
        );
        assert_eq!(stringify_ok(&Value::list(vec![])), "[]");
        assert_eq!(stringify_ok(&map_of(vec![])), "{}");
        for value in [
            Value::None,
            Value::Bool(false),
            Value::int(-9223372036854775808),
            Value::float(-0.0),
            Value::str("héllo \"x\""),
            Value::list(vec![Value::int(1), Value::str("two"), Value::list(vec![])]),
            map_of(vec![(Value::str("k"), map_of(vec![]))]),
        ] {
            let text = stringify_ok(&value);
            assert_eq!(parse_ok(&text), value, "round trip {}", text);
        }
        assert_eq!(stringify_ok(&parse_ok("-0.0")), "-0.0");
    }

    fn deep_value(depth: usize, leaf: Value, objects: bool) -> Value {
        let mut v = leaf;
        for _ in 0..depth {
            v = if objects {
                map_of(vec![(Value::str("a"), v)])
            } else {
                Value::list(vec![v])
            };
        }
        v
    }

    #[test]
    fn stringify_nesting_limit_256() {
        assert!(stringify_json(&deep_value(256, Value::int(0), false)).is_ok());
        assert!(stringify_json(&deep_value(256, Value::int(0), true)).is_ok());
        for objects in [false, true] {
            let e = stringify_json(&deep_value(257, Value::int(0), objects))
                .expect_err("too deep must fail");
            assert_eq!(e.kind(), "value");
            assert_eq!(e.message(), "JSON nesting is too deep (limit 256)");
        }
    }

    #[test]
    fn stringify_record_nesting_counts_toward_limit() {
        // Records serialize as objects, so each record level counts.
        let typ = Rc::new(RecordTypeVal {
            name: "Box".to_string(),
            fields: vec!["v".to_string()],
        });
        let mut v = Value::int(0);
        for _ in 0..256 {
            v = Value::Record(Rc::new(RecordVal {
                typ: typ.clone(),
                fields: vec![v],
            }));
        }
        assert!(stringify_json(&v).is_ok());
        let v = Value::Record(Rc::new(RecordVal {
            typ,
            fields: vec![v],
        }));
        let e = stringify_json(&v).expect_err("257 record levels must fail");
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "JSON nesting is too deep (limit 256)");
    }

    #[test]
    fn stringify_map_keys_must_be_strings() {
        let msg = "cannot serialize map with non-string key as JSON";
        assert_stringify_err(&map_of(vec![(Value::int(1), Value::str("x"))]), msg);
        assert_stringify_err(&map_of(vec![(Value::Bool(true), Value::int(1))]), msg);
        assert_stringify_err(&map_of(vec![(Value::None, Value::int(1))]), msg);
        assert_stringify_err(&map_of(vec![(Value::float(1.0), Value::int(1))]), msg);
        assert_stringify_err(&map_of(vec![(Value::list(vec![]), Value::int(1))]), msg);
        assert!(Value::map(vec![(Value::float(f64::NAN), Value::int(1))]).is_err());
        assert_stringify_err(
            &Value::list(vec![map_of(vec![(Value::int(1), Value::int(2))])]),
            msg,
        );
    }

    fn dummy_native(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
        Ok(Value::None)
    }

    #[test]
    fn stringify_unrepresentable_values() {
        assert_stringify_err(
            &Value::error("boom", "bad"),
            "cannot serialize error as JSON",
        );
        assert_stringify_err(
            &Value::Builtin("print".to_string()),
            "cannot serialize function as JSON",
        );
        let native = Value::NativeFunction(Rc::new(NativeFnVal {
            module: "std.json".to_string(),
            name: "parse".to_string(),
            arity: Arity::exact(1),
            func: dummy_native,
            async_func: None,
            interpreter_id: 0,
        }));
        assert_stringify_err(&native, "cannot serialize function as JSON");
        let rec_type = Value::RecordType(Rc::new(RecordTypeVal {
            name: "Point".to_string(),
            fields: vec!["x".to_string()],
        }));
        assert_stringify_err(&rec_type, "cannot serialize record type as JSON");
        let enum_type = Rc::new(EnumTypeVal {
            name: "Color".to_string(),
            variants: vec![EnumVariantVal {
                name: "Red".to_string(),
                fields: vec![],
            }],
        });
        assert_stringify_err(
            &Value::EnumType(enum_type.clone()),
            "cannot serialize enum type as JSON",
        );
        let enum_value = Value::EnumValue(Rc::new(EnumVal {
            enum_type,
            variant: "Red".to_string(),
            fields: vec![],
        }));
        assert_stringify_err(&enum_value, "cannot serialize enum as JSON");
        assert_stringify_err(&Value::bytes(vec![1, 2]), "cannot serialize bytes as JSON");
        let host = HostType::<i64>::new("thing").wrap(7).expect("host value");
        assert_eq!(host.type_name(), "host");
        assert_stringify_err(&host, "cannot serialize host as JSON");
        let module = Value::Module(Rc::new(ModuleVal {
            id: 0,
            display: "std.json".to_string(),
            identity: "native:std.json".to_string(),
            interpreter_id: 0,
        }));
        assert_stringify_err(&module, "cannot serialize module as JSON");
        assert_stringify_err(
            &Value::list(vec![Value::bytes(vec![])]),
            "cannot serialize bytes as JSON",
        );
        assert_stringify_err(&Value::task(1), "cannot serialize task as JSON");
        assert_stringify_err(&Value::channel(1), "cannot serialize channel as JSON");
        assert_stringify_err(
            &Value::list(vec![Value::task(1)]),
            "cannot serialize task as JSON",
        );
        assert_stringify_err(
            &map_of(vec![(Value::str("k"), Value::channel(1))]),
            "cannot serialize channel as JSON",
        );
        assert_stringify_err(
            &map_of(vec![(Value::str("k"), Value::Builtin("print".to_string()))]),
            "cannot serialize function as JSON",
        );
    }

    #[test]
    fn stringify_record_as_object_in_declaration_order() {
        let typ = Rc::new(RecordTypeVal {
            name: "Point".to_string(),
            fields: vec!["y".to_string(), "x".to_string()],
        });
        let point = Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![Value::int(2), Value::int(1)],
        }));
        assert_eq!(stringify_ok(&point), r#"{"y":2,"x":1}"#);
        let back = parse_ok(&stringify_ok(&point));
        assert_eq!(back.type_name(), "map");
        assert_eq!(back.repr(), "{\"y\": 2, \"x\": 1}");
        let empty = Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal {
                name: "Empty".to_string(),
                fields: vec![],
            }),
            fields: vec![],
        }));
        assert_eq!(stringify_ok(&empty), "{}");
        assert_eq!(
            stringify_ok(&Value::list(vec![point.clone()])),
            r#"[{"y":2,"x":1}]"#
        );
        let bad = Value::Record(Rc::new(RecordVal {
            typ,
            fields: vec![Value::bytes(vec![1]), Value::int(1)],
        }));
        assert_stringify_err(&bad, "cannot serialize bytes as JSON");
    }

    #[test]
    fn parse_never_produces_records_enums_or_bytes() {
        for text in [
            "{}",
            "[]",
            "\"\"",
            "1",
            "1.5",
            "true",
            "null",
            "{\"a\":[1]}",
        ] {
            let v = parse_ok(text);
            assert!(
                matches!(
                    v,
                    Value::None
                        | Value::Bool(_)
                        | Value::Number(_)
                        | Value::Str(_)
                        | Value::List(_)
                        | Value::Map(_)
                ),
                "{} produced {}",
                text,
                v.type_name()
            );
        }
    }

    struct NoopContext;
    impl HostContext for NoopContext {
        fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
            Err(HostError::host("no calls in tests"))
        }
        fn callback(&mut self, _callee: &Value) -> levitas_core::Callback {
            panic!("no callbacks in tests")
        }
        fn invoke(&mut self, _callback: &levitas_core::Callback, _args: &[Value]) -> NativeResult {
            Err(HostError::host("no invocations in tests"))
        }
        fn interpreter_id(&self) -> u64 {
            0
        }
    }

    #[test]
    fn native_wrappers_check_argument_types() {
        let mut ctx = NoopContext;
        let e = parse_native(&mut ctx, &[Value::int(1)]).expect_err("non-string must fail");
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "parse() argument must be a string, got number");
        let e = parse_native(&mut ctx, &[Value::list(vec![])]).expect_err("non-string must fail");
        assert_eq!(e.message(), "parse() argument must be a string, got list");
        let e = parse_native(&mut ctx, &[]).expect_err("arity guard must stay safe");
        assert_eq!(e.kind(), "arity");
        assert!(parse_native(&mut ctx, &[Value::str("[1]")]).is_ok());
        assert_eq!(
            stringify_native(&mut ctx, &[Value::int(1)]).expect("stringify int"),
            Value::str("1")
        );
        let module = json_module();
        assert_eq!(module.name(), "std.json");
        let names: Vec<&str> = module.exports().iter().map(|e| e.name()).collect();
        assert_eq!(names, ["parse", "stringify"]);
        for export in module.exports() {
            match export {
                levitas_core::NativeExport::Function { arity, .. } => {
                    assert_eq!(*arity, Arity::exact(1))
                }
                other => panic!("expected function export, got {:?}", other),
            }
        }
        assert!(module.validate().is_ok());
    }
}
