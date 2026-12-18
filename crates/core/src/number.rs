//! Numeric literal/value representation shared by the syntax tree and the
//! runtime value model (SPEC 4.1, 4.4, 4.5): exact i64 integers and IEEE-754
//! f64 floats under one `number` type.

use std::fmt;

#[derive(Debug, Clone, Copy)]
pub enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    pub fn int(n: i64) -> Number { Number::Int(n) }
    pub fn float(n: f64) -> Number { Number::Float(n) }
    /// Convert to f64 (rounding an Int), for float arithmetic/conversion only.
    /// Never used for equality or ordering comparisons (SPEC 4.4/4.5).
    pub fn as_f64(self) -> f64 {
        match self { Number::Int(i) => i as f64, Number::Float(f) => f }
    }
    pub fn is_nan(self) -> bool { matches!(self, Number::Float(f) if f.is_nan()) }
    /// The 5.7 integer rule: exact integers, or finite integral floats in
    /// [-2^63, 2^63), convert to the exact i64 they represent.
    pub fn to_i64(self) -> Option<i64> {
        match self {
            Number::Int(i) => Some(i),
            Number::Float(f) => float_to_i64(f),
        }
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Number) -> bool { numbers_eq(*self, *other) }
}

/// Exact float-to-integer conversion under the 5.7 integer rule.
pub fn float_to_i64(f: f64) -> Option<i64> {
    if f.is_finite() && f.fract() == 0.0 && f >= -9223372036854775808.0 && f < 9223372036854775808.0 {
        Some(f as i64)
    } else {
        None
    }
}

/// Exact mixed integer/float equality (SPEC 4.4). Never casts i64 to f64.
pub fn numbers_eq(a: Number, b: Number) -> bool {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x == y,
        (Number::Float(x), Number::Float(y)) => x == y,
        (Number::Int(i), Number::Float(f)) | (Number::Float(f), Number::Int(i)) => float_to_i64(f) == Some(i),
    }
}

/// Compare an exact integer against a float without rounding the integer (SPEC 4.5).
fn int_float_cmp(i: i64, f: f64) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    if f.is_nan() { return None; }
    if f == f64::INFINITY { return Some(Ordering::Less); }
    if f == f64::NEG_INFINITY { return Some(Ordering::Greater); }
    if f >= 9223372036854775808.0 { return Some(Ordering::Less); }
    if f < -9223372036854775808.0 { return Some(Ordering::Greater); }
    let trunc = f.trunc();
    let fj = trunc as i64;
    match i.cmp(&fj) {
        Ordering::Less => Some(Ordering::Less),
        Ordering::Greater => Some(Ordering::Greater),
        Ordering::Equal => {
            if f == trunc { Some(Ordering::Equal) }
            else if f > trunc { Some(Ordering::Less) }
            else { Some(Ordering::Greater) }
        }
    }
}

/// Exact mixed integer/float ordering (SPEC 4.5); None iff a NaN is involved.
pub fn numbers_cmp(a: Number, b: Number) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => Some(x.cmp(&y)),
        (Number::Float(x), Number::Float(y)) => x.partial_cmp(&y),
        (Number::Int(i), Number::Float(f)) => int_float_cmp(i, f),
        (Number::Float(f), Number::Int(i)) => int_float_cmp(i, f).map(|o| o.reverse()),
    }
}

/// Write `n` directly into `out` without allocating (#90). Ints go through
/// `write!` of the i64 and floats through `write!` of the f64 with the
/// identical specifier the former `format_number` body used, so the
/// output bytes are exactly the former `format_number` bytes (SPEC 4.6):
/// exact integers as decimal; float 0.0/-0.0 as "0"; finite integral
/// floats without a trailing .0 (Rust Display already does this, e.g.
/// 1.0 -> "1" and 1e20 -> the full decimal digits, never exponent form);
/// other floats via Rust Display (inf, -inf, NaN). Writing through
/// `fmt::Write` allocates nothing in the sink itself.
pub fn write_number<W: fmt::Write>(out: &mut W, n: Number) -> fmt::Result {
    match n {
        Number::Int(i) => write!(out, "{}", i),
        Number::Float(f) => {
            if f == 0.0 { out.write_str("0") } else { write!(out, "{}", f) }
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_number(f, *self)
    }
}

/// Owned-string form of [`write_number`], preserved for existing callers
/// (lexer diagnostics, benches). It builds its one String through the same
/// writer, so its output is byte-for-byte `write_number`/`Display`.
pub fn format_number(n: Number) -> String {
    // Capacity is only an estimate (20 covers every i64 spelling; 32 covers
    // typical floats): longer float spellings simply grow the buffer, which
    // never affects the output bytes.
    let capacity = match n { Number::Int(_) => 20, Number::Float(_) => 32 };
    let mut out = String::with_capacity(capacity);
    // Writing to a String is infallible.
    let _ = write_number(&mut out, n);
    out
}
