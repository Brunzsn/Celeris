//! Numeric literal/value representation shared by the syntax tree and the
//! runtime value model (SPEC 4.1, 4.4, 4.5): exact i64 integers and IEEE-754
//! f64 floats under one `number` type.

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

/// SPEC 4.6: exact integers as decimal; float 0.0/-0.0 as "0"; finite
/// integral floats without a trailing .0 (Rust Display already does this);
/// other floats via Rust Display (inf, -inf, NaN).
pub fn format_number(n: Number) -> String {
    match n {
        Number::Int(i) => format!("{}", i),
        Number::Float(f) => {
            if f == 0.0 { "0".to_string() } else { format!("{}", f) }
        }
    }
}
