#![forbid(unsafe_code)]

//! Bundled native module std.json (SPEC 10.5): strict RFC 8259 JSON
//! parsing (parse) and compact serialization (stringify) over core
//! Levitas values. Hand-written; no external dependencies.

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::value::{Number, Value};
use std::fmt::Write as _;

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
    Ok(Value::str_owned(stringify_json(arg)?))
}

/// Parse strict RFC 8259 JSON text into core values only (SPEC 10.5).
/// Every failure is a HostError of kind "parse" whose message reports
/// the line and column where the problem was found.
pub fn parse_json(text: &str) -> Result<Value, HostError> {
    let mut parser = Parser { text, pos: 0 };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.text.len() {
        return Err(parser.err_at(parser.pos, "trailing characters after JSON value"));
    }
    Ok(value)
}

/// Serialize a core value to compact JSON text (SPEC 10.5). Unrepresentable
/// values raise kind "value"; cells/host handles are never traversed.
pub fn stringify_json(value: &Value) -> Result<String, HostError> {
    // Pre-sized from an allocation-free estimate walk (see
    // estimated_len): the estimate is an upper bound on the exact
    // output length for every successfully serialized value, so the
    // writer below never grows the buffer (0 reallocations) and
    // allocates no per-number or per-escape temporaries.
    let mut out = String::with_capacity(estimated_len(value, 0));
    write_value(value, 0, &mut out)?;
    Ok(out)
}

/// Byte-offset parser over the input text (no char copy): `pos` is a
/// byte offset in `text`, always on a UTF-8 char boundary at every
/// observable point (byte-wise advances only cross ASCII bytes or
/// pass through multi-byte sequences inside string segment copies).
/// JSON syntax characters are ASCII, so dispatch and scanning work
/// on bytes; multi-byte decoding happens only in `peek` (escape
/// chars, error messages) and `line_col` (error path only). Columns
/// count chars since the last '\n', exactly as the former
/// `Vec<char>` parser counted from a char index, so error
/// positions — including inputs with multi-byte characters before
/// the error — are byte-for-byte identical.
struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn line_col(&self, pos: usize) -> (usize, usize) {
        let mut line = 1usize;
        let mut col = 1usize;
        for c in self.text[..pos.min(self.text.len())].chars() {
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
        self.text[self.pos..].chars().next()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek_byte(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, HostError> {
        match self.peek_byte() {
            None => Err(self.err("unexpected end of input")),
            Some(b'n') => self.parse_literal("null", Value::None),
            Some(b't') => self.parse_literal("true", Value::Bool(true)),
            Some(b'f') => self.parse_literal("false", Value::Bool(false)),
            Some(b'"') => self.parse_string_value(),
            Some(b'[') => {
                if depth + 1 > MAX_DEPTH {
                    return Err(self.nesting_err(self.pos));
                }
                self.pos += 1;
                self.parse_array(depth + 1)
            }
            Some(b'{') => {
                if depth + 1 > MAX_DEPTH {
                    return Err(self.nesting_err(self.pos));
                }
                self.pos += 1;
                self.parse_object(depth + 1)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(self.err(&format!(
                "unexpected character '{}'",
                self.peek().expect("a present byte implies a present char")
            ))),
        }
    }

    fn parse_literal(&mut self, word: &str, value: Value) -> Result<Value, HostError> {
        let start = self.pos;
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.err_at(start, &format!("invalid literal, expected '{}'", word)))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, HostError> {
        // The items buffer grows amortized (4, 8, ...): counting
        // entries first would cost an extra scan of the array, so an
        // array longer than 4 pays amortized reallocs (one for the
        // 8-element root array in parse_medium; pinned honestly in
        // tests/parse_alloc.rs).
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek_byte() == Some(b']') {
            self.pos += 1;
            return Ok(Value::list(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek_byte() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::list(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, HostError> {
        // Same amortized-growth tradeoff as parse_array: the pairs
        // buffer is the single buffer Value::map folds in place
        // (#84), so only its initial growth reallocs remain.
        let mut pairs: Vec<(Value, Value)> = Vec::new();
        self.skip_ws();
        if self.peek_byte() == Some(b'}') {
            self.pos += 1;
            return Value::map(pairs);
        }
        loop {
            self.skip_ws();
            if self.peek_byte() != Some(b'"') {
                return Err(self.err("expected string key in object"));
            }
            let key = self.parse_string_value()?;
            self.skip_ws();
            if self.peek_byte() != Some(b':') {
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
            pairs.push((key, value));
            self.skip_ws();
            match self.peek_byte() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Value::map(pairs);
                }
                _ => return Err(self.err("expected ',' or '}' in object")),
            }
        }
    }

    /// Parse a string starting at the opening quote and return the
    /// finished `Value::Str` directly (no intermediate owned String
    /// in the common no-escape case).
    ///
    /// Pass 1 scans bytes once to locate the closing quote, note
    /// whether any escape is present, and record the first unescaped
    /// control character. This is safe on bytes: quote, backslash and
    /// bytes < 0x20 can never appear inside a multi-byte UTF-8
    /// sequence (lead/continuation bytes are >= 0x80). Pass 1 never
    /// reports errors, so error precedence stays exactly the former
    /// loop's: the first error in input order, at the same position.
    ///
    /// No escapes and no controls: the content is a `&str` slice of
    /// the input, copied exactly once by `Value::str` (the single
    /// exact-fit `Rc<str>` allocation of #91, and no growth reallocs
    /// for long strings). With escapes, `decode_string` walks the same bytes
    /// copying plain ranges between escapes with `push_str` (memcpy)
    /// into a buffer pre-sized to the raw content span, an upper
    /// bound on the decoded length (every escape occupies at least 2
    /// input bytes and produces at most 4 output bytes; `\uXXXX` is
    /// 6 input bytes for at most 3 output bytes), so escaped strings
    /// allocate once with no growth reallocs — the buffer's spare
    /// capacity (up to the span) is dropped when it is copied into
    /// the exact-fit resulting `Rc<str>` by `Value::str_owned` (#91).
    fn parse_string_value(&mut self) -> Result<Value, HostError> {
        let bytes = self.text.as_bytes();
        let total_len = bytes.len();
        let content_start = self.pos + 1;
        let mut i = content_start;
        let mut has_escape = false;
        let mut first_control: Option<usize> = None;
        let mut end: Option<usize> = None;
        while i < total_len {
            match bytes[i] {
                b'"' => {
                    end = Some(i);
                    break;
                }
                b'\\' => {
                    has_escape = true;
                    i += 2;
                }
                b if b < 0x20 => {
                    if first_control.is_none() {
                        first_control = Some(i);
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        match end {
            Some(end) if !has_escape => {
                if let Some(control_pos) = first_control {
                    return Err(
                        self.err_at(control_pos, "unescaped control character in string")
                    );
                }
                self.pos = end + 1;
                Ok(Value::str(&self.text[content_start..end]))
            }
            Some(end) => {
                self.pos = content_start;
                Ok(Value::str_owned(self.decode_string(end - content_start)?))
            }
            None => {
                // No closing quote: run the decode pass over the rest
                // of the input so the first error in input order wins,
                // exactly as the former loop did (invalid escape, bad
                // hex digit, lone surrogate, unescaped control, then
                // unterminated escape/string at EOF). The capacity is
                // the remaining span; the buffer is discarded on error.
                self.pos = content_start;
                match self.decode_string(total_len - content_start) {
                    Ok(_) => Err(self.err("unterminated string")),
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Decode a string whose content starts at `self.pos`, copying
    /// plain ranges between escapes as slices. `capacity`
    /// upper-bounds the decoded length (see `parse_string_value`).
    /// Escape and surrogate handling — kinds, messages and positions
    /// — is identical to the former char-by-char loop.
    fn decode_string(&mut self, capacity: usize) -> Result<String, HostError> {
        let mut out = String::with_capacity(capacity);
        let mut seg_start = self.pos;
        loop {
            match self.peek_byte() {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    out.push_str(&self.text[seg_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    out.push_str(&self.text[seg_start..self.pos]);
                    let escape_start = self.pos;
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(self.err_at(escape_start, "unterminated escape in string"));
                    };
                    self.pos += esc.len_utf8();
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
                                if self.peek_byte() == Some(b'\\')
                                    && self.text.as_bytes().get(self.pos + 1) == Some(&b'u')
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
                    seg_start = self.pos;
                }
                Some(b) if b < 0x20 => {
                    return Err(self.err("unescaped control character in string"));
                }
                Some(_) => {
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
        if self.peek_byte() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek_byte() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                    return Err(self.err_at(start, "leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err_at(start, "invalid number")),
        }
        let mut is_float_token = false;
        if self.peek_byte() == Some(b'.') {
            is_float_token = true;
            self.pos += 1;
            if !matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit after decimal point in number"));
            }
            while matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek_byte(), Some(b'e' | b'E')) {
            is_float_token = true;
            self.pos += 1;
            if matches!(self.peek_byte(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit in number exponent"));
            }
            while matches!(self.peek_byte(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        // The token is a pure-ASCII slice of the input: parse it in
        // place (no token String allocation). Range behavior is the
        // base behavior: integer tokens that overflow i64 are an
        // "integer number out of range" error, not a float fallback.
        let token = &self.text[start..self.pos];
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

// Exact serialized length of a JSON string literal for s, quotes
// included: 2 + one output byte per input byte, plus 1 extra byte
// for each '"' or backslash (2-byte escapes), plus 1 for each
// short-escape control (\b \f \n \r \t, 2 bytes) and 5 for
// each remaining control < 0x20 (\u00XX, 6 bytes). All other
// bytes — including DEL (0x7F) and every byte of a multi-byte
// UTF-8 sequence — are copied verbatim by the writer, so this is
// exact, not an estimate.
fn estimated_string_len(s: &str) -> usize {
    let mut extra = 0usize;
    for &b in s.as_bytes() {
        match b {
            b'"' | b'\\' => extra = extra.saturating_add(1),
            0x08 | 0x0C | b'\n' | b'\r' | b'\t' => extra = extra.saturating_add(1),
            0x00..=0x1F => extra = extra.saturating_add(5),
            _ => {}
        }
    }
    2usize.saturating_add(s.len()).saturating_add(extra)
}

// Upper bound on the JSON output length of value at writer depth,
// computed by an allocation-free walk that mirrors write_value
// node for node (same containers, same separators, same record
// zip, same depth cut-off) so a successful serialization always
// fits the pre-sized buffer with no growth reallocations:
//
// - strings: exact (see estimated_string_len);
// - ints: 20 (the length of i64::MIN's decimal form, the longest);
// - floats: 26 — a finite f64's {:?} shortest form is at most
//   24 chars (sign + 17 significant digits with decimal point +
//   'e' + exponent sign + 3 exponent digits; the fixed form is
//   shorter), plus 2 for the possible ".0" suffix;
// - bool/null: exact ("true" 4, "false" 5, "null" 4);
// - list/map/record: exact punctuation — 2 brackets, one ',' per
//   entry past the first, one ':' per map/record entry — plus the
//   recursive bounds of the entries the writer visits (map keys
//   only when they are strings, record field names from the same
//   typ.fields() zip).
//
// The walk never fails or panics: at the writer's nesting cut-off
// (depth + 1 > MAX_DEPTH, where write_value errors) it stops
// instead of recursing, and for values the writer rejects
// (unsupported kinds, non-string map keys — which the writer never
// recurses into — NaN/infinity reals) it returns an arbitrary
// bound (0 here, or the fixed number allowance above). That is
// sound because on every error path the output buffer is
// discarded unreturned, so its capacity is irrelevant; only
// successful serializations must fit, and for those this bound
// is provable. All arithmetic saturates so absurd shapes cannot
// panic the walk.
fn estimated_len(value: &Value, depth: usize) -> usize {
    match value {
        Value::None => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(Number::Int(_)) => 20,
        Value::Number(Number::Float(_)) => 26,
        Value::Str(s) => estimated_string_len(s),
        Value::List(items) => {
            if depth + 1 > MAX_DEPTH {
                return 0;
            }
            let mut total = 2usize.saturating_add(items.len().saturating_sub(1));
            for item in items.iter() {
                total = total.saturating_add(estimated_len(item, depth + 1));
            }
            total
        }
        Value::Map(pairs) => {
            if depth + 1 > MAX_DEPTH {
                return 0;
            }
            let mut total = 2usize.saturating_add(pairs.len().saturating_sub(1));
            for (key, val) in pairs.iter() {
                // ':' separator; a non-string key contributes 0 (the
                // writer errors on it before writing this entry).
                total = total.saturating_add(1);
                if let Value::Str(key) = key {
                    total = total.saturating_add(estimated_string_len(key));
                }
                total = total.saturating_add(estimated_len(val, depth + 1));
            }
            total
        }
        Value::Record(rec) => {
            if depth + 1 > MAX_DEPTH {
                return 0;
            }
            // Same zip as the writer: pairs are the shorter of the
            // declared fields and the stored values.
            let pair_count = rec.typ.fields().len().min(rec.fields.len());
            let mut total = 2usize.saturating_add(pair_count.saturating_sub(1));
            for (field, val) in rec.typ.fields().iter().zip(rec.fields.iter()) {
                total = total.saturating_add(1);
                total = total.saturating_add(estimated_string_len(field));
                total = total.saturating_add(estimated_len(val, depth + 1));
            }
            total
        }
        _ => 0,
    }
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
        Value::Number(Number::Int(i)) => {
            // fmt::Write for String appends the integer via core's
            // stack-buffered Display: no temporary String per number.
            write!(out, "{i}").expect("writing a number into a String cannot fail");
        }
        Value::Number(Number::Float(f)) => {
            if f.is_nan() {
                return Err(HostError::value("cannot serialize NaN as JSON"));
            }
            if f.is_infinite() {
                return Err(HostError::value("cannot serialize infinity as JSON"));
            }
            // Former format_float appended ".0" iff the {:?} text
            // contained none of '.', 'e', 'E'. Writing Debug
            // straight into out and scanning only the just-written
            // segment reproduces that byte-for-byte (including the
            // check's exact byte set) with no temporary String.
            let start = out.len();
            write!(out, "{:?}", f).expect("writing a number into a String cannot fail");
            if !out[start..]
                .bytes()
                .any(|b| matches!(b, b'.' | b'e' | b'E'))
            {
                out.push_str(".0");
            }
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
            for (i, (field, val)) in rec.typ.fields().iter().zip(rec.fields.iter()).enumerate() {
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

// Segment-based JSON string writer: plain ranges between special
// bytes are copied verbatim with one push_str (memcpy), so
// multi-byte UTF-8 needs no decoding (special bytes are ASCII
// and can never occur inside a multi-byte sequence, keeping every
// slice on a char boundary). Escapes match the former char loop
// byte-for-byte: quote/backslash and the short forms \b \f \n
// \r \t are 2 bytes written directly; any other control < 0x20
// becomes \u00XX via two lowercase hex nibble pushes — no
// format! temporary String. DEL (0x7F) and all other bytes pass
// through verbatim inside the plain segments.
fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\\"");
                i += 1;
                seg_start = i;
            }
            b'\\' => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\\\");
                i += 1;
                seg_start = i;
            }
            0x08 => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\b");
                i += 1;
                seg_start = i;
            }
            0x0C => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\f");
                i += 1;
                seg_start = i;
            }
            b'\n' => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\n");
                i += 1;
                seg_start = i;
            }
            b'\r' => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\r");
                i += 1;
                seg_start = i;
            }
            b'\t' => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\t");
                i += 1;
                seg_start = i;
            }
            b if b < 0x20 => {
                out.push_str(&s[seg_start..i]);
                out.push_str("\\u00");
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
                i += 1;
                seg_start = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&s[seg_start..]);
    out.push('"');
}
#[cfg(test)]
mod tests {
    use super::*;
    use levitas_core::value::{
        Captures, EnumTypeVal, EnumVal, EnumVariantVal, ModuleVal, RecordTypeVal, RecordVal,
        VmFunctionVal,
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

    #[test]
    fn parse_error_positions_count_chars_not_bytes() {
        // Columns count CHARS since the last newline (the former
        // Vec<char> index semantics), never bytes: every multi-byte
        // character below occupies exactly one column.
        // ["éé", @] — '@' is char index 7 (bytes would give col 10).
        let e = parse_err("[\"éé\", @]");
        assert!(
            e.message().contains("unexpected character '@' at line 1, column 8"),
            "{}",
            e.message()
        );
        // Second line: '"' é é '"' ' ' '@' — '@' is the 6th char on
        // line 2 (bytes would give column 8).
        let e = parse_err("[\"a\",\n\"éé\" @]");
        assert!(e.message().contains("line 2, column 6"), "{}", e.message());
        // Invalid hex reports the backslash of the escape: char
        // index 3 in "\"éé\\u12G4\"".
        let e = parse_err(r#""éé\u12G4""#);
        assert!(
            e.message()
                .contains(r#"invalid hex digit in \u escape at line 1, column 4"#),
            "{}",
            e.message()
        );
        // Lone high surrogate reports its backslash: char index 2.
        let e = parse_err(r#""é\uD83D""#);
        assert!(
            e.message()
                .contains("lone high surrogate in string escape at line 1, column 3"),
            "{}",
            e.message()
        );
        // Unterminated string reports EOF: 3 chars consumed.
        let e = parse_err("\"éé");
        assert!(
            e.message().contains("unterminated string at line 1, column 4"),
            "{}",
            e.message()
        );
        // Tab counts as one char: '"' é '"' TAB '@' — '@' index 4.
        let e = parse_err("\"é\"\t@");
        assert!(
            e.message()
                .contains("trailing characters after JSON value at line 1, column 5"),
            "{}",
            e.message()
        );
        // Unescaped control after multi-byte content (no escapes):
        // the control char is char index 3.
        let e = parse_err("\"éé\u{1}\"");
        assert!(
            e.message().contains(
                "unescaped control character in string at line 1, column 4"
            ),
            "{}",
            e.message()
        );
        // Unescaped control after a decoded escape and multi-byte
        // content: '"' '\\' 'n' 'é' ctrl — ctrl is char index 4.
        let e = parse_err("\"\\né\u{1}\"");
        assert!(
            e.message().contains(
                "unescaped control character in string at line 1, column 5"
            ),
            "{}",
            e.message()
        );
        // Error precedence with no closing quote: the invalid escape
        // (backslash at char index 1) beats unterminated string.
        let e = parse_err(r#""\x"#);
        assert!(
            e.message()
                .contains("invalid escape '\\x' at line 1, column 2"),
            "{}",
            e.message()
        );
        // Unterminated escape after multi-byte content: backslash at
        // char index 2.
        let e = parse_err("\"é\\");
        assert!(
            e.message()
                .contains("unterminated escape in string at line 1, column 3"),
            "{}",
            e.message()
        );
        // Multi-byte content inside an escape error's own argument:
        // surrogate pair check happens after plain multi-byte text,
        // backslash of the pair's first escape at char index 2.
        let e = parse_err(r#""é\uD83D\u0041""#);
        assert!(
            e.message()
                .contains("lone high surrogate in string escape at line 1, column 3"),
            "{}",
            e.message()
        );
    }

    #[test]
    fn parse_long_strings_and_large_arrays() {
        // Long no-escape string: the slice path copies it exactly
        // once into the exact-fit Rc<str> box (#91; no growth-doubling
        // slack, no reallocs while parsing) — length equals content.
        let plain = "a".repeat(512);
        let text = format!("\"{plain}\"");
        let v = parse_ok(&text);
        assert_eq!(v, Value::str(plain.as_str()));
        let Value::Str(s) = &v else { panic!("expected string") };
        assert_eq!(s.len(), 512);
        // Long escaped string: decoded length is half the raw span
        // here; the decode buffer is pre-sized to the span (the
        // documented upper bound) and never grows; its spare
        // capacity is dropped in the exact-fit Rc<str> box (#91).
        let raw = "\\n".repeat(256);
        let text = format!("\"{raw}\"");
        let v = parse_ok(&text);
        let expected = "\n".repeat(256);
        assert_eq!(v, Value::str(expected.as_str()));
        let Value::Str(s) = &v else { panic!("expected string") };
        assert_eq!(s.len(), 256);
        // Mixed plain/escaped segments decode identically to the
        // former char-by-char loop.
        assert_eq!(
            parse_ok(r#""ab\ncd\u00e9\uD83D\uDE00xyz""#),
            Value::str("ab\ncdé\u{1F600}xyz")
        );
        // Long object keys take the same slice path.
        let key = "k".repeat(200);
        let text = format!("{{\"{key}\":1}}");
        let v = parse_ok(&text);
        let pairs = v.map_pairs().expect("object");
        assert_eq!(pairs[0].0, Value::str(key.as_str()));
        // Large flat array parses completely and in order.
        let mut text = String::from("[");
        for i in 0..1000 {
            if i > 0 {
                text.push(',');
            }
            text.push_str(&i.to_string());
        }
        text.push(']');
        let v = parse_ok(&text);
        let Value::List(items) = &v else { panic!("expected list") };
        assert_eq!(items.len(), 1000);
        assert_eq!(items[0], Value::int(0));
        assert_eq!(items[999], Value::int(999));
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
            let text = stringify_ok(&Value::str_owned(c.to_string()));
            let expected = match c {
                '\u{0008}' => "\"\\b\"".to_string(),
                '\u{000C}' => "\"\\f\"".to_string(),
                '\n' => "\"\\n\"".to_string(),
                '\r' => "\"\\r\"".to_string(),
                '\t' => "\"\\t\"".to_string(),
                _ => format!("\"\\u{:04x}\"", cp),
            };
            assert_eq!(text, expected, "U+{:04X}", cp);
            assert_eq!(parse_ok(&text), Value::str_owned(c.to_string()));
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
        let typ = Rc::new(RecordTypeVal::new("Box", vec!["v".to_string()]));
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
            closure: None,
            async_func: None,
            async_closure: None,
            interpreter_id: 0,
        }));
        assert_stringify_err(&native, "cannot serialize function as JSON");
        let rec_type = Value::RecordType(Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()])));
        assert_stringify_err(&rec_type, "cannot serialize record type as JSON");
        let enum_type = Rc::new(EnumTypeVal::new("Color", vec![EnumVariantVal::new("Red", vec![])]));
        assert_stringify_err(
            &Value::EnumType(enum_type.clone()),
            "cannot serialize enum type as JSON",
        );
        let enum_value = Value::EnumValue(Rc::new(EnumVal::new(enum_type, "Red", vec![])));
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
    fn stringify_float_segment_and_int_boundaries() {
        assert_eq!(stringify_ok(&Value::int(-1)), "-1");
        assert_eq!(stringify_ok(&Value::float(1.0)), "1.0");
        assert_eq!(stringify_ok(&Value::float(1e20)), "1e20");
        assert_eq!(
            stringify_ok(&Value::float(f64::MAX)),
            "1.7976931348623157e308"
        );
        assert_eq!(
            stringify_ok(&Value::float(f64::MIN)),
            "-1.7976931348623157e308"
        );
        // The ".0" decision scans only the just-written float
        // segment: '.'/'e' in preceding strings must not leak in.
        let v = Value::list(vec![
            Value::str("e.x"),
            Value::float(1.0),
            Value::float(1e20),
            Value::float(2.0),
            Value::str("y"),
        ]);
        assert_eq!(stringify_ok(&v), r#"["e.x",1.0,1e20,2.0,"y"]"#);
    }

    #[test]
    fn stringify_mixed_escapes_and_unicode() {
        // Quote, backslash, a non-short control, DEL, 2-byte and
        // 4-byte UTF-8, and a short escape in one string: plain
        // segments (including multi-byte sequences) pass through.
        let input = "a\"b\\\u{0001}\u{007F}\u{00E9}\u{1F600}\n";
        let mut expected = String::from("\"a\\\"b\\\\");
        expected.push_str("\\u0001");
        expected.push('\u{007F}');
        expected.push('\u{00E9}');
        expected.push('\u{1F600}');
        expected.push_str("\\n\"");
        assert_eq!(stringify_ok(&Value::str(input)), expected);
    }

    #[test]
    fn stringify_unrepresentable_vm_function_builtin_ref_and_cell() {
        // These kinds fall through write_value's explicit arms to
        // the generic arm, which names them via type_name().
        let vm_fn = Value::VmFunction(Rc::new(VmFunctionVal {
            name: Some(Rc::from("f")),
            proto_id: 0,
            captures: Captures::Empty,
            module_id: 0,
            module_identity: None,
            interpreter_id: 0,
        }));
        assert_stringify_err(&vm_fn, "cannot serialize function as JSON");
        assert_stringify_err(
            &Value::BuiltinRef("print"),
            "cannot serialize function as JSON",
        );
        assert_stringify_err(&Value::cell(Value::int(1)), "cannot serialize cell as JSON");
        assert_stringify_err(
            &Value::list(vec![Value::cell(Value::int(1))]),
            "cannot serialize cell as JSON",
        );
    }

    #[test]
    fn stringify_record_as_object_in_declaration_order() {
        let typ = Rc::new(RecordTypeVal::new("Point", vec!["y".to_string(), "x".to_string()]));
        let point = Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![Value::int(2), Value::int(1)],
        }));
        assert_eq!(stringify_ok(&point), r#"{"y":2,"x":1}"#);
        let back = parse_ok(&stringify_ok(&point));
        assert_eq!(back.type_name(), "map");
        assert_eq!(back.repr(), "{\"y\": 2, \"x\": 1}");
        let empty = Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal::new("Empty", vec![])),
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
    fn stringify_record_zip_truncates_to_shorter_side() {
        // write_value zips declared fields with stored values; the
        // size estimator mirrors that zip, so a mismatched record
        // serializes exactly the truncated pairs (base behavior).
        let typ = Rc::new(RecordTypeVal::new(
            "Pair",
            vec!["x".to_string(), "y".to_string()],
        ));
        let short = Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![Value::int(1)],
        }));
        assert_eq!(stringify_ok(&short), r#"{"x":1}"#);
        let long = Value::Record(Rc::new(RecordVal {
            typ,
            fields: vec![Value::int(1), Value::int(2), Value::int(3)],
        }));
        assert_eq!(stringify_ok(&long), r#"{"x":1,"y":2}"#);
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
