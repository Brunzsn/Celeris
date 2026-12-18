/// Unary operator vocabulary shared by the parser, compiler, and runtime.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp { Neg, Not, BitNot, Await }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add, Sub, Mul, Div, Rem, Pow,
    BitAnd, BitOr, BitXor, Shl, Shr,
    Eq, NotEq, Lt, LtEq, Gt, GtEq, In,
    And, Or,
}

use crate::error::{err_kind, IResult};
use crate::value::{numbers_cmp, validate_map_key, Number, StrVal, Value};
use std::cmp::Ordering;


pub fn arity(what: &str, args: &[Value], allowed: &[usize], line: usize) -> IResult<()> {
    if allowed.contains(&args.len()) { return Ok(()); }
    let expected = allowed.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" or ");
    Err(err_kind(line, "arity", format!("{} expects {} argument(s), got {}", what, expected, args.len())))
}

/// Arity check for a method whose display name is just "<method>()":
/// the caller passes the bare method name, so no `format!("{}()", method)`
/// label is built on a call whose count is valid. The formatted label
/// (and the expected-counts text) is produced only once the count is
/// known to be invalid, by delegating to [`arity`] -- the failure kind,
/// message and line are therefore byte-identical to
/// `arity(&format!("{}()", method), args, allowed, line)`.
pub fn arity_method(method: &str, args: &[Value], allowed: &[usize], line: usize) -> IResult<()> {
    if allowed.contains(&args.len()) { return Ok(()); }
    arity(&format!("{}()", method), args, allowed, line)
}

/// Interned identity of a method name, resolved once at compile time
/// (#144) so dispatch never repeats string comparisons per call.
/// Aliases (`append`/`push`, `strip`/`trim`, `contains`/`has`, map
/// `pop`/`remove`) keep distinct ids: arity and other diagnostics must
/// name the alias actually written, which callers pass separately.
/// `Unknown` covers module-export and host method names and any other
/// name, which dispatch by the preserved original string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MethodId {
    Unknown,
    Copy,
    Sort,
    Length,
    Append,
    Push,
    Extend,
    Pop,
    Insert,
    Remove,
    Clear,
    Set,
    Reverse,
    Keys,
    Values,
    Items,
    Get,
    Contains,
    Has,
    Index,
    Count,
    Find,
    Hex,
    Decode,
    ToList,
    Upper,
    Lower,
    Strip,
    Trim,
    Lstrip,
    Rstrip,
    Split,
    Join,
    Replace,
    StartsWith,
    EndsWith,
    Send,
    Receive,
    Close,
}

impl MethodId {
    /// Resolve a method name to its interned id (once, at compile time
    /// for script calls; once per direct stdlib call otherwise).
    pub fn from_name(name: &str) -> Self {
        match name {
            "copy" => MethodId::Copy,
            "sort" => MethodId::Sort,
            "length" => MethodId::Length,
            "append" => MethodId::Append,
            "push" => MethodId::Push,
            "extend" => MethodId::Extend,
            "pop" => MethodId::Pop,
            "insert" => MethodId::Insert,
            "remove" => MethodId::Remove,
            "clear" => MethodId::Clear,
            "set" => MethodId::Set,
            "reverse" => MethodId::Reverse,
            "keys" => MethodId::Keys,
            "values" => MethodId::Values,
            "items" => MethodId::Items,
            "get" => MethodId::Get,
            "contains" => MethodId::Contains,
            "has" => MethodId::Has,
            "index" => MethodId::Index,
            "count" => MethodId::Count,
            "find" => MethodId::Find,
            "hex" => MethodId::Hex,
            "decode" => MethodId::Decode,
            "to_list" => MethodId::ToList,
            "upper" => MethodId::Upper,
            "lower" => MethodId::Lower,
            "strip" => MethodId::Strip,
            "trim" => MethodId::Trim,
            "lstrip" => MethodId::Lstrip,
            "rstrip" => MethodId::Rstrip,
            "split" => MethodId::Split,
            "join" => MethodId::Join,
            "replace" => MethodId::Replace,
            "starts_with" => MethodId::StartsWith,
            "ends_with" => MethodId::EndsWith,
            "send" => MethodId::Send,
            "receive" => MethodId::Receive,
            "close" => MethodId::Close,
            _ => MethodId::Unknown,
        }
    }

    /// Precomputed dispatch flags for this id (receiver-independent).
    pub const fn flags(self) -> MethodFlags {
        match self {
            MethodId::Copy => MethodFlags::COPY.union(MethodFlags::READ_ONLY),
            MethodId::Sort => MethodFlags::SORT.union(MethodFlags::MUTATING_NAME),
            MethodId::Append
            | MethodId::Push
            | MethodId::Extend
            | MethodId::Pop
            | MethodId::Insert
            | MethodId::Remove
            | MethodId::Clear
            | MethodId::Set
            | MethodId::Reverse => MethodFlags::MUTATING_NAME,
            MethodId::Send | MethodId::Receive | MethodId::Close => MethodFlags::CHANNEL,
            MethodId::Length
            | MethodId::Keys
            | MethodId::Values
            | MethodId::Items
            | MethodId::Get
            | MethodId::Contains
            | MethodId::Has
            | MethodId::Index
            | MethodId::Count
            | MethodId::Find
            | MethodId::Hex
            | MethodId::Decode
            | MethodId::ToList
            | MethodId::Upper
            | MethodId::Lower
            | MethodId::Strip
            | MethodId::Trim
            | MethodId::Lstrip
            | MethodId::Rstrip
            | MethodId::Split
            | MethodId::Join
            | MethodId::Replace
            | MethodId::StartsWith
            | MethodId::EndsWith => MethodFlags::READ_ONLY,
            MethodId::Unknown => MethodFlags::empty(),
        }
    }

    /// Whether this method mutates a receiver of this value kind
    /// (mutating calls require a mutable place). This is
    /// the single receiver-dependent mutating table shared by the VM
    /// place dispatch and the stdlib borrowing entry point; cell and
    /// channel handles mutate through the shared handle, never a
    /// place, so they are never place-mutating here.
    pub fn is_receiver_mutating(self, receiver: &Value) -> bool {
        match receiver {
            Value::List(_) => matches!(
                self,
                MethodId::Append
                    | MethodId::Push
                    | MethodId::Extend
                    | MethodId::Pop
                    | MethodId::Insert
                    | MethodId::Remove
                    | MethodId::Clear
            ),
            Value::Map(_) => matches!(
                self,
                MethodId::Pop | MethodId::Remove | MethodId::Set | MethodId::Clear
            ),
            Value::Bytes(_) => matches!(
                self,
                MethodId::Append
                    | MethodId::Push
                    | MethodId::Extend
                    | MethodId::Pop
                    | MethodId::Clear
                    | MethodId::Reverse
            ),
            _ => false,
        }
    }
}

/// Receiver-independent dispatch flags precomputed from a
/// [`MethodId`] at compile time and stored in method metadata
/// (#144), so per-call dispatch reads tags instead of re-matching
/// the method name string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MethodFlags(u16);

impl MethodFlags {
    pub const COPY: Self = Self(1 << 0);
    pub const SORT: Self = Self(1 << 1);
    /// The name mutates at least one container kind (or is `sort`):
    /// the former `is_mutating_method_name` set, preserved exactly.
    pub const MUTATING_NAME: Self = Self(1 << 2);
    /// Every receiver kind this name is valid on treats it as
    /// read-only (receiver-specific checks still decide place
    /// mutation for the remaining names).
    pub const READ_ONLY: Self = Self(1 << 3);
    /// A std.channel shared-handle method (`send`/`receive`/`close`).
    pub const CHANNEL: Self = Self(1 << 4);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Byte offset of the char_pos-th Unicode scalar in s. CharIndices walks
/// scalars from the start tracking byte offsets (the same byte-offset
/// logic OP_ITER_NEXT uses with get(byte_idx..) to iterate a string) and
/// allocates nothing. Returns None when char_pos is past the end
/// (char_pos == scalar count yields Some(s.len())).
fn str_byte_offset(s: &str, char_pos: usize) -> Option<usize> {
    match s.char_indices().nth(char_pos) {
        Some((byte_idx, _)) => Some(byte_idx),
        None if char_pos == s.chars().count() => Some(s.len()),
        None => None,
    }
}

/// The scalar at `char_pos` as a one-character string value (#146):
/// ASCII scalars come from the bounded cached payload (no fresh
/// Rc<StrVal> per index), non-ASCII scalars allocate their one
/// inline box exactly as before. Returns None when `char_pos` is
/// past the end.
fn str_char_value_at(s: &str, char_pos: usize) -> Option<Value> {
    let byte_idx = str_byte_offset(s, char_pos)?;
    let rest = s.get(byte_idx..)?;
    let ch = rest.chars().next()?;
    Some(Value::char_str(ch))
}

/// Start byte of the scalar ending at a char boundary end (end > 0):
/// scan back over its UTF-8 continuation bytes to the leading byte.
fn prev_char_start(s: &str, end: usize) -> usize {
    let bytes = s.as_bytes();
    let mut start = end - 1;
    while bytes[start] & 0b1100_0000 == 0b1000_0000 {
        start -= 1;
    }
    start
}

/// The scalar `back` positions from the end of s (0 is the last scalar)
/// as a one-character string value (#146; see `str_char_value_at`),
/// walking byte offsets backwards. Returns None when back is past the start.
fn str_char_value_from_end(s: &str, back: usize) -> Option<Value> {
    let mut end = s.len();
    for _ in 0..=back {
        if end == 0 { return None; }
        end = prev_char_start(s, end);
    }
    let rest = s.get(end..)?;
    let ch = rest.chars().next()?;
    Some(Value::char_str(ch))
}

/// Slice bound resolution shared by strings, lists and bytes: negative
/// bounds count from the end, then clamp exactly as before.
fn slice_bounds(len: i64, start: Option<&Value>, stop: Option<&Value>, step: i64, line: usize) -> IResult<(i64, i64)> {
    let bound = |value: Option<&Value>, default: i64, line: usize| -> IResult<i64> {
        match value {
            None => Ok(default),
            Some(v) => {
                let i = to_i64(v, line, "slice index")?;
                Ok(if i < 0 { i + len } else { i })
            }
        }
    };
    if step > 0 {
        Ok((bound(start, 0, line)?.clamp(0, len), bound(stop, len, line)?.clamp(0, len)))
    } else {
        // Negative step walks backwards; an omitted stop means "before index 0" (-1).
        let lo = bound(start, len - 1, line)?.clamp(-1, len - 1);
        let hi = match stop {
            None => -1,
            Some(_) => bound(stop, 0, line)?.clamp(-1, len - 1),
        };
        Ok((lo, hi))
    }
}

/// Exact number of elements the slice walk visits for resolved
/// bounds `(lo, hi)` and `step`, computed arithmetically so output
/// buffers can be pre-sized with no growth reallocations. Matches
/// the push loops in `slice_str`/`index_slice`: for step > 0 the
/// visited indices are lo, lo+step, ... while < hi; for step < 0
/// they are lo, lo+step, ... while > hi. Empty ranges give 0.
/// All arithmetic is i128 so `step == i64::MIN` cannot overflow
/// (its negation is taken in i128). Callers guarantee step != 0;
/// a zero step defensively yields 0.
fn slice_output_count(lo: i64, hi: i64, step: i64) -> usize {
    if step > 0 {
        if lo >= hi { return 0; }
        ((hi as i128 - lo as i128 - 1) / step as i128 + 1) as usize
    } else if step < 0 {
        if lo <= hi { return 0; }
        ((lo as i128 - hi as i128 - 1) / (-(step as i128)) + 1) as usize
    } else {
        0
    }
}

/// String slicing without collecting every char first (#45): ASCII strings
/// slice by byte (bytes and scalars coincide); other strings walk scalar
/// byte offsets forwards (step > 0) or backwards (step < 0), allocating
/// only the output string. Bounds, clamping and errors match lists/bytes.
fn slice_str(sval: &StrVal, start: Option<&Value>, stop: Option<&Value>, step: i64, line: usize) -> IResult<Value> {
    let s = sval.as_str();
    // Cached metadata (#147): ASCII flag and scalar count are O(1)
    // here instead of a fresh is_ascii/count scan per slice.
    let ascii = sval.is_ascii();
    let len: i64 = sval.char_len() as i64;
    let (lo, hi) = slice_bounds(len, start, stop, step, line)?;
    if (step > 0 && lo >= hi) || (step < 0 && lo <= hi) {
        return Ok(Value::str(""));
    }
    if ascii {
        let bytes = s.as_bytes();
        if step == 1 {
            let out = s.get(lo as usize..hi as usize).expect("validated ASCII slice bounds");
            return Ok(Value::str(out));
        }
        // ASCII: each selected char is exactly 1 byte, so the exact
        // selected count is the output byte length -- one allocation.
        let mut out = String::with_capacity(slice_output_count(lo, hi, step));
        let mut i = lo;
        loop {
            let cont = if step > 0 { i < hi } else { i > hi };
            if !cont { break; }
            out.push(bytes[i as usize] as char);
            match i.checked_add(step) { Some(next) => i = next, None => break }
        }
        return Ok(Value::str_owned(out));
    }
    if step == 1 {
        let byte_lo = str_byte_offset(s, lo as usize).expect("validated slice bounds");
        let byte_hi = str_byte_offset(s, hi as usize).expect("validated slice bounds");
        let out = s.get(byte_lo..byte_hi).expect("validated char boundaries");
        return Ok(Value::str(out));
    }
    if step > 0 {
        let byte_lo = str_byte_offset(s, lo as usize).expect("validated slice bounds");
        let byte_hi = str_byte_offset(s, hi as usize).expect("validated slice bounds");
        // Capacity upper bound: each selected scalar is at most 4
        // bytes, and all selected scalars lie inside [byte_lo,
        // byte_hi), so output bytes <= min(count * 4, span) and the
        // buffer never grows. Spare capacity (1-byte scalars picked
        // sparsely) is retained by the heap StrVal buffer for long
        // results (#147); semantics are unaffected (only len/text
        // are observable).
        let capacity = slice_output_count(lo, hi, step).saturating_mul(4).min(byte_hi - byte_lo);
        let mut out = String::with_capacity(capacity);
        let mut byte_idx = byte_lo;
        let mut i = lo;
        loop {
            if i >= hi { break; }
            let ch = s.get(byte_idx..).and_then(|rest| rest.chars().next()).expect("validated slice bounds");
            out.push(ch);
            byte_idx += ch.len_utf8();
            let next = match i.checked_add(step) { Some(next) => next, None => break };
            i = next;
            if i < hi {
                // next < hi <= len here, so step - 1 fits inside the scalar range.
                for _ in 0..(step - 1) as usize {
                    let skipped = s.get(byte_idx..).and_then(|rest| rest.chars().next()).expect("validated slice bounds");
                    byte_idx += skipped.len_utf8();
                }
            }
        }
        return Ok(Value::str_owned(out));
    }
    // step < 0: walk backwards by byte offset (end is the exclusive end of scalar i).
    let mut end = str_byte_offset(s, (lo + 1) as usize).expect("validated slice bounds");
    // Same capacity bound as the forward walk: selected scalars lie
    // in [range_lo, end) and each is at most 4 bytes, so output bytes
    // <= min(count * 4, span); any spare capacity is retained by the
    // heap StrVal buffer for long results (#147).
    let range_lo = str_byte_offset(s, (hi + 1) as usize).expect("validated slice bounds");
    let capacity = slice_output_count(lo, hi, step).saturating_mul(4).min(end - range_lo);
    let mut out = String::with_capacity(capacity);
    let mut i = lo;
    loop {
        if i <= hi { break; }
        let start = prev_char_start(s, end);
        let ch = s.get(start..end).expect("validated char boundaries").chars().next().expect("validated slice bounds");
        out.push(ch);
        let next = match i.checked_add(step) { Some(next) => next, None => break };
        if next <= hi { break; }
        // next > hi >= -1 and i is clamped in range, so this cannot overflow.
        let stepped = i - next;
        i = next;
        end = start;
        for _ in 0..(stepped - 1) as usize {
            end = prev_char_start(s, end);
        }
    }
    Ok(Value::str_owned(out))
}

/// Python-style slicing for lists and strings: [start:stop:step], all parts optional.
pub fn index_slice(base: &Value, start: Option<&Value>, stop: Option<&Value>, step: Option<&Value>, line: usize) -> IResult<Value> {
    let step: i64 = match step { Some(v) => to_i64(v, line, "slice step")?, None => 1 };
    if step == 0 { return Err(err_kind(line, "value", "slice step cannot be zero")); }

    if let Value::Str(s) = base {
        return slice_str(s, start, stop, step, line);
    }

    // Collect the elements to be sliced (strings are handled above).
    enum Elems<'a> { List(&'a Vec<Value>), Bytes(&'a Vec<u8>) }
    let elems = match base {
        Value::List(items) => Elems::List(items),
        Value::Bytes(data) => Elems::Bytes(data),
        other => return Err(err_kind(line, "type", format!("cannot slice {} (type {})", other.repr(), other.type_name()))),
    };
    let len = match &elems { Elems::List(items) => items.len(), Elems::Bytes(data) => data.len() } as i64;
    let (lo, hi) = slice_bounds(len, start, stop, step, line)?;

    if let Elems::Bytes(data) = &elems {
        let mut out: Vec<u8> = Vec::with_capacity(slice_output_count(lo, hi, step));
        if step > 0 {
            let mut i = lo;
            while i < hi {
                out.push(data[i as usize]);
                match i.checked_add(step) {
                    Some(next) => i = next,
                    None => break,
                }
            }
        } else {
            let mut i = lo;
            while i > hi {
                out.push(data[i as usize]);
                match i.checked_add(step) {
                    Some(next) => i = next,
                    None => break,
                }
            }
        }
        return Ok(Value::bytes(out));
    }
    let mut out = Vec::with_capacity(slice_output_count(lo, hi, step));
    let mut i = lo;
    loop {
        let cont = if step > 0 { i < hi } else { i > hi };
        if !cont { break; }
        if let Elems::List(items) = &elems { out.push(items[i as usize].clone()); }
        match i.checked_add(step) { Some(next) => i = next, None => break }
    }
    Ok(Value::list(out))
}

pub fn index_value(base: &Value, key: &Value, line: usize) -> IResult<Value> {
    match base {
        Value::List(items) => {
            let pos = resolve_index(key, items.len(), line)?;
            Ok(items[pos].clone())
        }
        Value::Str(s) => {
            let i = to_i64(key, line, "index")?;
            let text = s.as_str();
            if s.is_ascii() {
                // ASCII fast path (#147): the cached flag makes byte
                // and scalar indices coincide for the whole string, so
                // indexing is O(1) with no prefix scan. resolve_index
                // (byte length == scalar length here) gives the exact
                // bounds/error semantics, negatives included.
                let pos = resolve_index(key, text.len(), line)?;
                // #146: the cached ASCII payload, no fresh box per index.
                return Ok(Value::char_str(text.as_bytes()[pos] as char));
            }
            if i >= 0 {
                // Non-ASCII: walk scalars to the wanted position. The
                // walk itself is expected without a scalar index, and
                // it preserves the former semantics for strings like
                // "éa"[2] (byte 2 is an ASCII 'a', but scalar 2 does
                // not exist): the walk finds nothing and the cached
                // scalar length below reports the exact error.
                if let Ok(pos) = usize::try_from(i) {
                    if let Some(value) = str_char_value_at(text, pos) {
                        return Ok(value);
                    }
                }
            } else if let Some(back) = i.checked_neg().and_then(|n| n.checked_sub(1)) {
                if let Ok(back) = usize::try_from(back) {
                    if let Some(value) = str_char_value_from_end(text, back) {
                        return Ok(value);
                    }
                }
            }
            // Out of bounds: only now is the scalar length needed, for
            // the exact resolve_index message. It comes from the
            // payload cache (#147): counted once per string payload,
            // never rescanned per failed index.
            let pos = resolve_index(key, s.char_len(), line)?;
            Ok(str_char_value_at(text, pos).expect("resolve_index validated the position"))
        }
        Value::Bytes(data) => {
            let pos = resolve_index(key, data.len(), line)?;
            Ok(Value::int(i64::from(data[pos])))
        }
        Value::Map(_) => {
            validate_map_key(key, line)?;
            match base.map_get(key) {
                Some(v) => Ok(v.clone()),
                None => Err(err_kind(line, "key", format!("key not found: {}", key.repr()))),
            }
        }
        other => Err(err_kind(line, "type", format!("cannot index {} (type {})", other.repr(), other.type_name()))),
    }
}

pub fn resolve_index(key: &Value, len: usize, line: usize) -> IResult<usize> {
    let i = to_i64(key, line, "index")?;
    let idx = if i < 0 { i + len as i64 } else { i };
    if idx < 0 || idx as usize >= len {
        return Err(err_kind(line, "index", format!("index out of bounds: {} (length {})", i, len)));
    }
    Ok(idx as usize)
}

pub fn to_i64(value: &Value, line: usize, what: &str) -> IResult<i64> {
    match value {
        Value::Number(n) => n.to_i64().ok_or_else(|| err_kind(line, "value", format!("{} must be an integer", what))),
        other => Err(err_kind(line, "type", format!("{} must be a number, got {}", what, other.type_name()))),
    }
}

/// Byte rule (SPEC 4.12): a number satisfying the integer rule (label `byte`)
/// and lying in 0..=255. Never truncates or wraps.
pub fn to_byte(value: &Value, line: usize) -> IResult<u8> {
    let n = to_i64(value, line, "byte")?;
    if !(0..=255).contains(&n) {
        return Err(err_kind(line, "value", "byte value must be in 0..255"));
    }
    Ok(n as u8)
}

/// 0-based index of the first occurrence of `needle` in `haystack`.
///
/// Knuth-Morris-Pratt search (std only, SPEC 13.3): building the prefix
/// function is O(needle) and the scan is O(haystack) -- on a mismatch the
/// matched length falls back through the prefix function instead of
/// rescanning, so repetitive partial matches (for example a long run of
/// one byte against the same run plus a different byte) stay linear
/// overall rather than O(haystack * needle). The first match is returned,
/// preserving the previous semantics exactly (empty needle gives Some(0),
/// needle longer than haystack gives None). Tiny needles use a stack
/// prefix table and no allocation; only larger needles allocate
/// O(needle) for the table.
pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() { return Some(0); }
    if needle.len() > haystack.len() { return None; }
    if needle.len() == 1 {
        return haystack.iter().position(|&b| b == needle[0]);
    }
    const SMALL_NEEDLE: usize = 32;
    if needle.len() <= SMALL_NEEDLE {
        let mut pi = [0usize; SMALL_NEEDLE];
        return kmp_find(haystack, needle, &mut pi[..needle.len()]);
    }
    let mut pi = vec![0usize; needle.len()];
    kmp_find(haystack, needle, &mut pi)
}

/// KMP scan with a caller-supplied prefix-function table (its length is
/// the needle length, and the needle is non-empty). `pi[i]` is the length
/// of the longest proper prefix of `needle[..=i]` that is also a suffix.
fn kmp_find(haystack: &[u8], needle: &[u8], pi: &mut [usize]) -> Option<usize> {
    for i in 1..needle.len() {
        let mut j = pi[i - 1];
        while j > 0 && needle[i] != needle[j] {
            j = pi[j - 1];
        }
        if needle[i] == needle[j] {
            j += 1;
        }
        pi[i] = j;
    }
    let mut matched = 0usize;
    for (i, &b) in haystack.iter().enumerate() {
        while matched > 0 && b != needle[matched] {
            matched = pi[matched - 1];
        }
        if b == needle[matched] {
            matched += 1;
        }
        if matched == needle.len() {
            return Some(i + 1 - needle.len());
        }
    }
    None
}

/// Shared `in`/`contains`/`find` operand handling for bytes targets:
/// a number must satisfy the byte rule, bytes is a subsequence search, and
/// any other type yields `wrong_type_msg()`.
///
/// The wrong-type message is lazy: `wrong_type_msg` is invoked only on
/// the wrong-type arm, so valid `Bytes`/`Number` calls (and byte-range
/// errors from `to_byte`) build neither the message nor `type_name()`.
pub fn bytes_find_arg(haystack: &[u8], arg: &Value, line: usize, wrong_type_msg: impl FnOnce() -> String) -> IResult<Option<usize>> {
    match arg {
        Value::Bytes(needle) => Ok(find_bytes(haystack, needle)),
        Value::Number(_) => {
            let byte = to_byte(arg, line)?;
            Ok(haystack.iter().position(|&b| b == byte))
        }
        _ => Err(err_kind(line, "type", wrong_type_msg())),
    }
}

pub fn expect_number(value: &Value, line: usize, what: &str) -> IResult<Number> {
    match value { Value::Number(n) => Ok(*n), other => Err(err_kind(line, "type", format!("{} must be a number, got {}", what, other.type_name()))) }
}

pub fn compare_values(a: &Value, b: &Value, line: usize) -> IResult<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => numbers_cmp(*x, *y).ok_or_else(|| err_kind(line, "value", "cannot compare NaN")),
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        (Value::Bytes(x), Value::Bytes(y)) => Ok(x.cmp(y)),
        _ => Err(err_kind(line, "type", format!("cannot compare {} and {}", a.type_name(), b.type_name()))),
    }
}

fn integer_overflow(line: usize) -> crate::error::RuntimeError {
    err_kind(line, "value", "integer overflow")
}

pub fn apply_unary(op: UnaryOp, v: &Value, line: usize) -> IResult<Value> {
    match op {
        UnaryOp::Neg => match expect_number(v, line, "operand of '-'")? {
            Number::Int(i) => i.checked_neg().map(Value::int).ok_or_else(|| integer_overflow(line)),
            Number::Float(f) => Ok(Value::float(-f)),
        },
        UnaryOp::BitNot => Ok(Value::int(!to_i64(v, line, "bitwise operand")?)),
        UnaryOp::Not => Ok(Value::Bool(!v.truthy())),
        // 'await' is a VM suspension (SPEC 6.7), never a plain unary
        // operation: the compiler emits OP_AWAIT, handled by the task
        // scheduler. Reaching this arm is an internal error.
        UnaryOp::Await => Err(err_kind(line, "value", "internal error: 'await' outside the async VM")), 
    }
}

pub fn repeat(value: &Value, count: i64, line: usize) -> IResult<Value> {
    if count <= 0 {
        return Ok(match value { Value::Str(_) => Value::str(""), Value::Bytes(_) => Value::bytes(vec![]), _ => Value::list(vec![]) });
    }
    if count > 1_000_000 { return Err(err_kind(line, "value", "repeat count is too large")); }
    Ok(match value {
        Value::Str(s) => Value::str_owned(s.repeat(count as usize)),
        Value::Bytes(data) => {
            let mut out = Vec::with_capacity(data.len() * count as usize);
            for _ in 0..count { out.extend(data.iter().copied()); }
            Value::bytes(out)
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len() * count as usize);
            for _ in 0..count { out.extend(items.iter().cloned()); }
            Value::list(out)
        }
        other => return Err(err_kind(line, "type", format!("cannot repeat {} (type {})", other.repr(), other.type_name()))),
    })
}

pub fn apply_binary(op: BinaryOp, l: &Value, r: &Value, line: usize) -> IResult<Value> {
    match op {
        BinaryOp::Eq => Ok(Value::Bool(l == r)),
        BinaryOp::In => match r {
            Value::List(items) => Ok(Value::Bool(items.iter().any(|v| v == l))),
            Value::Map(_) => {
                validate_map_key(l, line)?;
                Ok(Value::Bool(r.map_get(l).is_some()))
            }
            Value::Str(haystack) => match l {
                Value::Str(needle) => Ok(Value::Bool(haystack.contains(needle.as_str()))),
                other => Err(err_kind(line, "type", format!("left side of 'in' for a string must be a string, got {}", other.type_name()))),
            },
            Value::Bytes(haystack) => {
                // Lazy: the closure (and its `type_name()`) runs only when
                // `l` is neither bytes nor a number; valid membership
                // checks allocate nothing beyond the `Bool` result.
                let found = bytes_find_arg(haystack, l, line, || format!("left side of 'in' for bytes must be a byte integer or bytes, got {}", l.type_name()))?;
                Ok(Value::Bool(found.is_some()))
            }
            other => Err(err_kind(line, "type", format!("right side of 'in' must be a list, map, string or bytes, got {}", other.type_name()))),
        },
        BinaryOp::NotEq => Ok(Value::Bool(l != r)),
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            let ord = compare_values(l, r, line)?;
            Ok(Value::Bool(match op {
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::LtEq => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            }))
        }
        BinaryOp::Add => match (l, r) {
            (Value::Number(a), Value::Number(b)) => add_numbers(*a, *b, line),
            (Value::Str(a), Value::Str(b)) => {
                // Each operand length already fits in a live allocation
                // (<= isize::MAX bytes), so a.len() + b.len() fits usize;
                // with_capacity panics only where the former growth path
                // would have failed allocation likewise.
                let mut out = String::with_capacity(a.len() + b.len());
                out.push_str(a);
                out.push_str(b);
                Ok(Value::str_owned(out))
            }
            (Value::List(a), Value::List(b)) => {
                let mut out: Vec<Value> = Vec::with_capacity(a.len() + b.len());
                out.extend(a.iter().cloned());
                out.extend(b.iter().cloned());
                Ok(Value::list(out))
            }
            (Value::Bytes(a), Value::Bytes(b)) => {
                let mut out: Vec<u8> = Vec::with_capacity(a.len() + b.len());
                out.extend_from_slice(a);
                out.extend_from_slice(b);
                Ok(Value::bytes(out))
            }
            _ => Err(err_kind(line, "type", format!("cannot add {} and {}", l.type_name(), r.type_name()))),
        },
        BinaryOp::Mul => {
            if let (Value::Number(a), Value::Number(b)) = (l, r) {
                return mul_numbers(*a, *b, line);
            }
            match (l, r) {
                (Value::Str(_), Value::Number(_)) | (Value::List(_), Value::Number(_)) | (Value::Bytes(_), Value::Number(_)) => repeat(l, to_i64(r, line, "repeat count")?, line),
                (Value::Number(_), Value::Str(_)) | (Value::Number(_), Value::List(_)) | (Value::Number(_), Value::Bytes(_)) => repeat(r, to_i64(l, line, "repeat count")?, line),
                _ => Err(err_kind(line, "type", format!("cannot multiply {} and {}", l.type_name(), r.type_name()))),
            }
        }
        BinaryOp::Sub | BinaryOp::Div | BinaryOp::Rem | BinaryOp::Pow => {
            let x = expect_number(l, line, "left operand")?;
            let y = expect_number(r, line, "right operand")?;
            numeric_binary(op, x, y, line)
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
            let x = to_i64(l, line, "bitwise operand")?;
            let y = to_i64(r, line, "bitwise operand")?;
            Ok(Value::int(match op {
                BinaryOp::BitAnd => x & y,
                BinaryOp::BitOr => x | y,
                _ => x ^ y,
            }))
        }
        BinaryOp::Shl | BinaryOp::Shr => {
            let x = to_i64(l, line, "bitwise operand")?;
            let n = to_i64(r, line, "bitwise operand")?;
            if !(0..64).contains(&n) { return Err(err_kind(line, "value", "shift count out of range")); }
            let n = n as u32;
            Ok(Value::int(if op == BinaryOp::Shl { x.wrapping_shl(n) } else { x.wrapping_shr(n) }))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuiting in eval"),
    }
}

fn add_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x.checked_add(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
        _ => Ok(Value::float(a.as_f64() + b.as_f64())),
    }
}

fn mul_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    match (a, b) {
        (Number::Int(x), Number::Int(y)) => x.checked_mul(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
        _ => Ok(Value::float(a.as_f64() * b.as_f64())),
    }
}

fn pow_numbers(a: Number, b: Number, line: usize) -> IResult<Value> {
    if let (Number::Int(base), Number::Int(exp)) = (a, b) {
        if exp >= 0 {
            if exp <= u32::MAX as i64 {
                return base.checked_pow(exp as u32).map(Value::int).ok_or_else(|| integer_overflow(line));
            }
            // Exponent does not fit u32: only bases -1, 0, 1 avoid overflow.
            return match base {
                0 => Ok(Value::int(0)),
                1 => Ok(Value::int(1)),
                -1 => Ok(Value::int(if exp % 2 == 0 { 1 } else { -1 })),
                _ => Err(integer_overflow(line)),
            };
        }
    }
    Ok(Value::float(a.as_f64().powf(b.as_f64())))
}

fn numeric_binary(op: BinaryOp, a: Number, b: Number, line: usize) -> IResult<Value> {
    match op {
        BinaryOp::Sub => match (a, b) {
            (Number::Int(x), Number::Int(y)) => x.checked_sub(y).map(Value::int).ok_or_else(|| integer_overflow(line)),
            _ => Ok(Value::float(a.as_f64() - b.as_f64())),
        },
        BinaryOp::Div => {
            if b.as_f64() == 0.0 { return Err(err_kind(line, "zero_division", "division by zero")); }
            Ok(Value::float(a.as_f64() / b.as_f64()))
        }
        BinaryOp::Rem => match (a, b) {
            (Number::Int(x), Number::Int(y)) => {
                if y == 0 { return Err(err_kind(line, "zero_division", "division by zero (in '%')")); }
                if x == i64::MIN && y == -1 { Ok(Value::int(0)) } else { Ok(Value::int(x % y)) }
            }
            _ => {
                if b.as_f64() == 0.0 { return Err(err_kind(line, "zero_division", "division by zero (in '%')")); }
                Ok(Value::float(a.as_f64() % b.as_f64()))
            }
        },
        BinaryOp::Pow => pow_numbers(a, b, line),
        _ => unreachable!("numeric_binary called only for Sub/Div/Rem/Pow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err<T: std::fmt::Debug>(result: IResult<T>) -> (String, String) {
        let e = result.expect_err("expected error");
        let (kind, msg, _line) = e.into_parts();
        (kind, msg)
    }

    fn str_index(s: &str, i: i64) -> Value {
        index_value(&Value::str(s), &Value::int(i), 1).expect("string index")
    }

    fn str_slice(s: &str, start: Option<i64>, stop: Option<i64>, step: Option<i64>) -> Value {
        let start = start.map(Value::int);
        let stop = stop.map(Value::int);
        let step = step.map(Value::int);
        index_slice(&Value::str(s), start.as_ref(), stop.as_ref(), step.as_ref(), 1).expect("string slice")
    }

    #[test]
    fn method_id_and_flags_are_interned_at_compile_time() {
        // #144: aliases keep distinct ids (diagnostics name the alias
        // written) but share the same dispatch flags; unknown names
        // (module/host methods) stay `Unknown` with no flags.
        for (append, push) in [("append", "push")] {
            assert_eq!(MethodId::from_name(append), MethodId::Append);
            assert_eq!(MethodId::from_name(push), MethodId::Push);
            assert_ne!(MethodId::from_name(append), MethodId::from_name(push));
            assert_eq!(MethodId::Append.flags(), MethodId::Push.flags());
            assert!(MethodId::Append.flags().contains(MethodFlags::MUTATING_NAME));
        }
        assert_ne!(MethodId::from_name("strip"), MethodId::from_name("trim"));
        assert_eq!(MethodId::Strip.flags(), MethodId::Trim.flags());
        assert_ne!(MethodId::from_name("contains"), MethodId::from_name("has"));
        assert_eq!(MethodId::from_name("copy").flags(), MethodFlags::COPY.union(MethodFlags::READ_ONLY));
        assert!(MethodId::from_name("sort").flags().contains(MethodFlags::SORT));
        assert!(MethodId::from_name("sort").flags().contains(MethodFlags::MUTATING_NAME));
        assert!(MethodId::from_name("length").flags().contains(MethodFlags::READ_ONLY));
        assert!(MethodId::from_name("send").flags().contains(MethodFlags::CHANNEL));
        assert_eq!(MethodId::from_name("some_export"), MethodId::Unknown);
        assert_eq!(MethodId::Unknown.flags(), MethodFlags::empty());
        assert!(MethodFlags::empty().contains(MethodFlags::empty()));
        assert!(!MethodFlags::empty().contains(MethodFlags::COPY));
    }

    #[test]
    fn method_id_receiver_mutating_table() {
        // The single receiver-dependent table (#144): containers mutate
        // through a place, shared handles and strings never do.
        let list = Value::list(vec![]);
        let map = Value::map(vec![]).unwrap();
        let bytes = Value::bytes(vec![]);
        let text = Value::str("x");
        for id in [MethodId::Append, MethodId::Push, MethodId::Extend, MethodId::Pop, MethodId::Insert, MethodId::Remove, MethodId::Clear] {
            assert!(id.is_receiver_mutating(&list), "{id:?} on list");
        }
        assert!(!MethodId::Set.is_receiver_mutating(&list));
        assert!(!MethodId::Length.is_receiver_mutating(&list));
        assert!(MethodId::Set.is_receiver_mutating(&map));
        assert!(MethodId::Pop.is_receiver_mutating(&map));
        assert!(!MethodId::Append.is_receiver_mutating(&map));
        assert!(MethodId::Reverse.is_receiver_mutating(&bytes));
        assert!(MethodId::Append.is_receiver_mutating(&bytes));
        assert!(!MethodId::Insert.is_receiver_mutating(&bytes));
        assert!(!MethodId::Append.is_receiver_mutating(&text));
        assert!(!MethodId::Set.is_receiver_mutating(&Value::int(1)));
        assert!(!MethodId::Set.is_receiver_mutating(&Value::task(1)));
    }

    #[test]
    fn arity_method_matches_arity_with_formatted_label_exactly() {
        // #87: arity_method(method) must be byte-identical to the old
        // arity(&format!("{}()", method), ...) on failure (kind, message,
        // line) and succeed for every allowed count -- the caller never
        // needs to format a label.
        for method in ["append", "push", "pop", "remove", "contains", "has", "strip", "trim"] {
            for allowed in [&[0usize][..], &[1][..], &[1, 2][..], &[0, 1][..], &[2][..], &[1, 2, 3][..]] {
                for got in 0..=4usize {
                    let args: Vec<Value> = vec![Value::None; got];
                    match (arity_method(method, &args, allowed, 17), arity(&format!("{}()", method), &args, allowed, 17)) {
                        (Ok(()), Ok(())) => assert!(allowed.contains(&got), "{method} got={got} allowed={allowed:?}"),
                        (Err(a), Err(b)) => {
                            assert!(!allowed.contains(&got), "{method} got={got} allowed={allowed:?}");
                            assert_eq!((a.kind(), a.msg(), a.line()), (b.kind(), b.msg(), b.line()), "{method} allowed={allowed:?} got={got}");
                        }
                        _ => panic!("arity_method and arity disagree: {method} allowed={allowed:?} got={got}"),
                    }
                }
            }
        }
        // Exact pinned messages, including the " or "-joined counts.
        let e = arity_method("remove", &[Value::None, Value::None, Value::None], &[1, 2], 5).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("arity", "remove() expects 1 or 2 argument(s), got 3", 5));
        let e = arity_method("append", &[], &[1], 6).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("arity", "append() expects 1 argument(s), got 0", 6));
        let e = arity_method("strip", &[Value::None], &[0], 7).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("arity", "strip() expects 0 argument(s), got 1", 7));
    }

    #[test]
    fn task_and_channel_operation_errors() {
        let t = Value::task(1);
        let ch = Value::channel(1);
        assert_eq!(apply_binary(BinaryOp::Eq, &t, &t.clone(), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::Eq, &t, &Value::task(1), 1).unwrap(), Value::Bool(false));
        assert_eq!(apply_binary(BinaryOp::NotEq, &ch, &t, 1).unwrap(), Value::Bool(true));
        assert_eq!(err(compare_values(&t, &t, 1)), ("type".into(), "cannot compare task and task".into()));
        assert_eq!(err(apply_binary(BinaryOp::Add, &t, &Value::int(1), 1)), ("type".into(), "cannot add task and number".into()));
        assert_eq!(err(apply_binary(BinaryOp::Add, &Value::int(1), &ch, 1)), ("type".into(), "cannot add number and channel".into()));
        assert_eq!(err(apply_binary(BinaryOp::Mul, &t, &Value::int(2), 1)), ("type".into(), "cannot multiply task and number".into()));
        assert_eq!(err(apply_binary(BinaryOp::Sub, &t, &Value::int(1), 1)), ("type".into(), "left operand must be a number, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::BitAnd, &ch, &Value::int(1), 1)), ("type".into(), "bitwise operand must be a number, got channel".into()));
        assert_eq!(err(apply_binary(BinaryOp::Shl, &Value::int(1), &t, 1)), ("type".into(), "bitwise operand must be a number, got task".into()));
        assert_eq!(err(apply_unary(UnaryOp::Neg, &t, 1)), ("type".into(), "operand of '-' must be a number, got task".into()));
        assert_eq!(err(apply_unary(UnaryOp::BitNot, &ch, 1)), ("type".into(), "bitwise operand must be a number, got channel".into()));
        assert_eq!(apply_unary(UnaryOp::Not, &t, 1).unwrap(), Value::Bool(false));
        assert_eq!(apply_unary(UnaryOp::Not, &ch, 1).unwrap(), Value::Bool(false));
        assert_eq!(err(index_value(&t, &Value::int(0), 1)), ("type".into(), "cannot index <task> (type task)".into()));
        assert_eq!(err(index_value(&ch, &Value::str("x"), 1)), ("type".into(), "cannot index <channel> (type channel)".into()));
        assert_eq!(err(index_slice(&t, None, None, None, 1)), ("type".into(), "cannot slice <task> (type task)".into()));
        assert_eq!(err(index_slice(&ch, None, None, None, 1)), ("type".into(), "cannot slice <channel> (type channel)".into()));
        assert_eq!(apply_binary(BinaryOp::In, &t, &Value::list(vec![t.clone()]), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::In, &t, &Value::list(vec![Value::task(1)]), 1).unwrap(), Value::Bool(false));
        let m = Value::map(vec![(t.clone(), Value::int(9))]).unwrap();
        assert_eq!(apply_binary(BinaryOp::In, &t, &m, 1).unwrap(), Value::Bool(true));
        assert_eq!(err(apply_binary(BinaryOp::In, &Value::int(1), &t, 1)), ("type".into(), "right side of 'in' must be a list, map, string or bytes, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::In, &t, &Value::str("x"), 1)), ("type".into(), "left side of 'in' for a string must be a string, got task".into()));
        assert_eq!(err(apply_binary(BinaryOp::In, &ch, &Value::bytes(vec![1]), 1)), ("type".into(), "left side of 'in' for bytes must be a byte integer or bytes, got channel".into()));
    }

    #[test]
    fn string_indexing_uses_unicode_scalars() {
        let s = "aé€\u{1f600}b";
        assert_eq!(str_index(s, 0), Value::str("a"));
        assert_eq!(str_index(s, 1), Value::str("é"));
        assert_eq!(str_index(s, 2), Value::str("€"));
        assert_eq!(str_index(s, 3), Value::str("\u{1f600}"));
        assert_eq!(str_index(s, 4), Value::str("b"));
        assert_eq!(str_index(s, -1), Value::str("b"));
        assert_eq!(str_index(s, -5), Value::str("a"));
        // Scalar (not byte or grapheme) semantics: a combining mark is its own scalar.
        let combining = "e\u{301}x";
        assert_eq!(str_index(combining, 1), Value::str("\u{301}"));
        assert_eq!(str_index(combining, -1), Value::str("x"));
        // ASCII prefix fast path still applies inside a non-ASCII string.
        assert_eq!(str_index("abcé", 2), Value::str("c"));
        assert_eq!(str_index("éabcd", 3), Value::str("c"));
        // Byte length is 3 here but scalar length is 2: index 2 must not read byte 2.
        assert_eq!(err(index_value(&Value::str("éa"), &Value::int(2), 1)), ("index".into(), "index out of bounds: 2 (length 2)".into()));
        assert_eq!(err(index_value(&Value::str(s), &Value::int(5), 1)), ("index".into(), "index out of bounds: 5 (length 5)".into()));
        assert_eq!(err(index_value(&Value::str(s), &Value::int(-6), 1)), ("index".into(), "index out of bounds: -6 (length 5)".into()));
        assert_eq!(err(index_value(&Value::str(""), &Value::int(0), 1)), ("index".into(), "index out of bounds: 0 (length 0)".into()));
        assert_eq!(err(index_value(&Value::str("ab"), &Value::int(i64::MIN), 1)), ("index".into(), format!("index out of bounds: {} (length 2)", i64::MIN)));
        assert_eq!(err(index_value(&Value::str("ab"), &Value::float(1.5), 1)), ("value".into(), "index must be an integer".into()));
        assert_eq!(err(index_value(&Value::str("ab"), &Value::str("x"), 1)), ("type".into(), "index must be a number, got string".into()));
    }

    #[test]
    fn string_slicing_uses_unicode_scalars() {
        let s = "aé€\u{1f600}b";
        assert_eq!(str_slice(s, Some(1), Some(4), None), Value::str("é€\u{1f600}"));
        assert_eq!(str_slice(s, None, Some(2), None), Value::str("aé"));
        assert_eq!(str_slice(s, Some(2), None, None), Value::str("€\u{1f600}b"));
        assert_eq!(str_slice(s, Some(-2), None, None), Value::str("\u{1f600}b"));
        assert_eq!(str_slice(s, None, Some(-1), None), Value::str("aé€\u{1f600}"));
        assert_eq!(str_slice(s, None, None, Some(2)), Value::str("a€b"));
        assert_eq!(str_slice(s, Some(1), Some(5), Some(2)), Value::str("é\u{1f600}"));
        assert_eq!(str_slice(s, None, None, Some(i64::MAX)), Value::str("a"));
        assert_eq!(str_slice(s, None, None, Some(-1)), Value::str("b\u{1f600}€éa"));
        assert_eq!(str_slice(s, Some(4), Some(0), Some(-1)), Value::str("b\u{1f600}€é"));
        assert_eq!(str_slice(s, Some(-2), None, Some(-1)), Value::str("\u{1f600}€éa"));
        assert_eq!(str_slice(s, Some(10), Some(20), None), Value::str(""));
        assert_eq!(str_slice(s, Some(-100), Some(100), None), Value::str(s));
        assert_eq!(str_slice(s, Some(3), Some(3), None), Value::str(""));
        // ASCII fast path, clamping, empty and huge steps keep prior semantics.
        assert_eq!(str_slice("abcdef", Some(4), Some(1), Some(-1)), Value::str("edc"));
        assert_eq!(str_slice("abcdef", None, None, Some(-1)), Value::str("fedcba"));
        assert_eq!(str_slice("abcdef", Some(100), None, Some(-1)), Value::str("fedcba"));
        assert_eq!(str_slice("abcdef", Some(-100), None, Some(-1)), Value::str(""));
        assert_eq!(str_slice("abcdef", None, Some(100), Some(-1)), Value::str(""));
        assert_eq!(str_slice("", None, None, Some(-1)), Value::str(""));
        assert_eq!(str_slice("", Some(5), Some(9), None), Value::str(""));
        assert_eq!(str_slice("abc", None, None, Some(i64::MAX)), Value::str("a"));
        assert_eq!(str_slice("abc", None, None, Some(i64::MIN)), Value::str("c"));
        assert_eq!(str_slice(s, None, None, Some(i64::MIN)), Value::str("b"));
        // A combining scalar stays separate in slices too (no grapheme merging).
        assert_eq!(str_slice("e\u{301}x", Some(0), Some(2), None), Value::str("e\u{301}"));
        assert_eq!(str_slice("e\u{301}x", None, None, Some(-1)), Value::str("x\u{301}e"));
        // Errors (kind + exact message) are unchanged.
        assert_eq!(err(index_slice(&Value::str("abc"), None, None, Some(&Value::int(0)), 1)), ("value".into(), "slice step cannot be zero".into()));
        assert_eq!(err(index_slice(&Value::str(""), None, None, Some(&Value::int(0)), 1)), ("value".into(), "slice step cannot be zero".into()));
        assert_eq!(err(index_slice(&Value::str("abc"), None, None, Some(&Value::float(1.5)), 1)), ("value".into(), "slice step must be an integer".into()));
        assert_eq!(err(index_slice(&Value::str("abc"), None, None, Some(&Value::str("x")), 1)), ("type".into(), "slice step must be a number, got string".into()));
        assert_eq!(err(index_slice(&Value::str("abc"), Some(&Value::str("a")), None, None, 1)), ("type".into(), "slice index must be a number, got string".into()));
        assert_eq!(err(index_slice(&Value::str("abc"), Some(&Value::float(1.5)), None, None, 1)), ("value".into(), "slice index must be an integer".into()));
        // List and bytes slicing/indexing are unchanged.
        let list = Value::list(vec![Value::int(1), Value::int(2), Value::int(3)]);
        assert_eq!(index_slice(&list, None, None, Some(&Value::int(-1)), 1).unwrap(), Value::list(vec![Value::int(3), Value::int(2), Value::int(1)]));
        assert_eq!(index_value(&list, &Value::int(-1), 1).unwrap(), Value::int(3));
        let bytes = Value::bytes(vec![1, 2, 3]);
        assert_eq!(index_slice(&bytes, Some(&Value::int(1)), None, None, 1).unwrap(), Value::bytes(vec![2, 3]));
        assert_eq!(index_value(&bytes, &Value::int(0), 1).unwrap(), Value::int(1));
    }

    #[test]
    fn string_metadata_paths_long_ascii_and_non_ascii() {
        // #147: heap-sized (>16 byte) strings take the cached-metadata
        // paths without changing semantics or error messages.
        let ascii = Value::str_owned("abcd".repeat(64));
        assert_eq!(str_index(ascii.as_str().unwrap(), 255), Value::str("d"));
        assert_eq!(str_index(ascii.as_str().unwrap(), -256), Value::str("a"));
        assert_eq!(err(index_value(&ascii, &Value::int(256), 1)), ("index".into(), "index out of bounds: 256 (length 256)".into()));
        assert_eq!(err(index_value(&ascii, &Value::int(-257), 1)), ("index".into(), "index out of bounds: -257 (length 256)".into()));
        assert_eq!(str_slice(ascii.as_str().unwrap(), Some(-1000), Some(1000), None), ascii);
        let uni = Value::str_owned(format!("{}a", "é".repeat(20)));
        assert_eq!(str_index(uni.as_str().unwrap(), 20), Value::str("a"));
        assert_eq!(str_index(uni.as_str().unwrap(), -1), Value::str("a"));
        assert_eq!(str_index(uni.as_str().unwrap(), 0), Value::str("é"));
        // Repeated out-of-bounds reads report the same cached scalar
        // length (21 scalars, 41 bytes) every time.
        for _ in 0..2 {
            assert_eq!(err(index_value(&uni, &Value::int(21), 1)), ("index".into(), "index out of bounds: 21 (length 21)".into()));
            assert_eq!(err(index_value(&uni, &Value::int(-22), 1)), ("index".into(), "index out of bounds: -22 (length 21)".into()));
        }
        assert_eq!(str_slice(uni.as_str().unwrap(), Some(-1000), Some(1000), None), uni);
        assert_eq!(str_slice(uni.as_str().unwrap(), None, None, Some(-1)), Value::str_owned(format!("a{}", "é".repeat(20))));
    }

    #[test]
    fn string_index_loop_over_ascii_and_utf8_at_scale() {
        // The #45 loop shape: index every position once. This drives the
        // allocation-free paths (no per-operation Vec<char> build) on both
        // ASCII and multi-byte scalars and checks every scalar/position,
        // including negative positions counted back from the end.
        let ascii = Value::str_owned("abcd".repeat(1024));
        let ascii_pat = ['a', 'b', 'c', 'd'];
        for i in 0..4096i64 {
            assert_eq!(index_value(&ascii, &Value::int(i), 1).unwrap(), Value::str_owned(ascii_pat[(i as usize) % 4].to_string()));
        }
        let utf8 = Value::str_owned("aé€\u{1f600}".repeat(512));
        let utf8_pat = ['a', 'é', '€', '\u{1f600}'];
        for i in 0..2048i64 {
            assert_eq!(index_value(&utf8, &Value::int(i), 1).unwrap(), Value::str_owned(utf8_pat[(i as usize) % 4].to_string()));
            assert_eq!(index_value(&utf8, &Value::int(-i - 1), 1).unwrap(), Value::str_owned(utf8_pat[(2047 - i as usize) % 4].to_string()));
        }
    }

    #[test]
    fn slice_output_count_matches_walk_and_edges() {
        // Pinned edge cases, including empty ranges, one element,
        // exact divisions, steps larger than the range, and i64 extremes.
        let pinned: &[(i64, i64, i64, usize)] = &[
            (0, 0, 1, 0),
            (3, 3, 1, 0),
            (5, 1, 1, 0),
            (0, 5, 1, 5),
            (1, 32, 1, 31),
            (0, 6, 2, 3),
            (0, 6, 3, 2),
            (0, 64, 2, 32),
            (0, 3, i64::MAX, 1),
            (2, -1, i64::MIN, 1),
            (0, 64, -1, 0),
            (63, -1, -1, 64),
            (63, -1, -64, 1),
            (5, 0, -2, 3),
            (-1, -1, -1, 0),
            (-1, 0, 1, 1),
            (0, 0, -1, 0),
        ];
        for &(lo, hi, step, expected) in pinned {
            assert_eq!(slice_output_count(lo, hi, step), expected, "lo={lo} hi={hi} step={step}");
        }
        // Cross-check the formula against an independent walk over the
        // full small bound/step grid (the same walk the push loops do,
        // including checked_add break on overflow for extreme steps).
        for len in 0..=8i64 {
            for lo in -1..=len {
                for hi in -1..=len {
                    for &step in &[1i64, 2, 3, 8, 100, i64::MAX, -1, -2, -3, -8, -100, i64::MIN] {
                        let mut expected = 0usize;
                        let mut i = lo;
                        loop {
                            let cont = if step > 0 { i < hi } else { i > hi };
                            if !cont { break; }
                            expected += 1;
                            match i.checked_add(step) { Some(next) => i = next, None => break }
                        }
                        assert_eq!(slice_output_count(lo, hi, step), expected, "len={len} lo={lo} hi={hi} step={step}");
                    }
                }
            }
        }
    }

    #[test]
    fn concat_and_repeat_results_match_former_semantics() {
        // List concat: contents, empty sides, and input independence
        // (mutating the fresh result buffer never touches the inputs).
        let a = Value::list(vec![Value::int(1), Value::int(2)]);
        let b = Value::list(vec![Value::int(3)]);
        let empty = Value::list(vec![]);
        let mut joined = apply_binary(BinaryOp::Add, &a, &b, 1).unwrap();
        assert_eq!(joined, Value::list(vec![Value::int(1), Value::int(2), Value::int(3)]));
        assert_eq!(apply_binary(BinaryOp::Add, &empty, &b, 1).unwrap(), b);
        assert_eq!(apply_binary(BinaryOp::Add, &a, &empty, 1).unwrap(), a);
        assert_eq!(apply_binary(BinaryOp::Add, &empty, &empty, 1).unwrap(), empty);
        joined.make_list_mut().unwrap().push(Value::int(99));
        assert_eq!(a.list_items().unwrap().len(), 2);
        assert_eq!(b.list_items().unwrap().len(), 1);

        // Bytes concat: same contents/independence, empty sides included.
        let ba = Value::bytes(vec![1, 2]);
        let bb = Value::bytes(vec![3, 4, 5]);
        let bempty = Value::bytes(vec![]);
        assert_eq!(apply_binary(BinaryOp::Add, &ba, &bb, 1).unwrap(), Value::bytes(vec![1, 2, 3, 4, 5]));
        assert_eq!(apply_binary(BinaryOp::Add, &bempty, &bb, 1).unwrap(), bb);
        assert_eq!(apply_binary(BinaryOp::Add, &ba, &bempty, 1).unwrap(), ba);
        assert_eq!(apply_binary(BinaryOp::Add, &bempty, &bempty, 1).unwrap(), bempty);

        // String concat: exact bytes (Unicode included), empty sides.
        assert_eq!(apply_binary(BinaryOp::Add, &Value::str("ab"), &Value::str("cd"), 1).unwrap(), Value::str("abcd"));
        assert_eq!(apply_binary(BinaryOp::Add, &Value::str("é"), &Value::str("€x"), 1).unwrap(), Value::str("é€x"));
        assert_eq!(apply_binary(BinaryOp::Add, &Value::str(""), &Value::str("x"), 1).unwrap(), Value::str("x"));
        assert_eq!(apply_binary(BinaryOp::Add, &Value::str(""), &Value::str(""), 1).unwrap(), Value::str(""));

        // Repeat: list/bytes/str contents, both operand orders via Mul,
        // zero/negative counts, and the oversized-count error.
        assert_eq!(repeat(&a, 3, 1).unwrap(), Value::list(vec![Value::int(1), Value::int(2), Value::int(1), Value::int(2), Value::int(1), Value::int(2)]));
        assert_eq!(repeat(&ba, 2, 1).unwrap(), Value::bytes(vec![1, 2, 1, 2]));
        assert_eq!(repeat(&Value::str("ab"), 3, 1).unwrap(), Value::str("ababab"));
        assert_eq!(apply_binary(BinaryOp::Mul, &Value::str("x"), &Value::int(3), 1).unwrap(), Value::str("xxx"));
        assert_eq!(apply_binary(BinaryOp::Mul, &Value::int(2), &ba, 1).unwrap(), Value::bytes(vec![1, 2, 1, 2]));
        assert_eq!(repeat(&a, 0, 1).unwrap(), Value::list(vec![]));
        assert_eq!(repeat(&a, -2, 1).unwrap(), Value::list(vec![]));
        assert_eq!(repeat(&ba, 0, 1).unwrap(), Value::bytes(vec![]));
        assert_eq!(repeat(&Value::str("ab"), 0, 1).unwrap(), Value::str(""));
        assert_eq!(err(repeat(&a, 1_000_001, 1)), ("value".into(), "repeat count is too large".into()));
    }

    #[test]
    fn find_bytes_semantics() {
        // Empty needle, equal, at start / middle / end, missing, longer.
        assert_eq!(find_bytes(b"", b""), Some(0));
        assert_eq!(find_bytes(b"abc", b""), Some(0));
        assert_eq!(find_bytes(b"", b"a"), None);
        assert_eq!(find_bytes(b"abc", b"abc"), Some(0));
        assert_eq!(find_bytes(b"abc", b"a"), Some(0));
        assert_eq!(find_bytes(b"abc", b"bc"), Some(1));
        assert_eq!(find_bytes(b"abc", b"c"), Some(2));
        assert_eq!(find_bytes(b"0123456789", b"789"), Some(7));
        assert_eq!(find_bytes(b"abc", b"abcd"), None);
        assert_eq!(find_bytes(b"abc", b"d"), None);
        assert_eq!(find_bytes(b"mississippi", b"xyz"), None);
        // Overlapping occurrences: the first match wins.
        assert_eq!(find_bytes(b"aaaaa", b"aaa"), Some(0));
        assert_eq!(find_bytes(b"ababab", b"abab"), Some(0));
        assert_eq!(find_bytes(b"mississippi", b"issi"), Some(1));
        // Partial prefix then a real match exercises the KMP fallback.
        assert_eq!(find_bytes(b"aabaaab", b"aaab"), Some(3));
        assert_eq!(find_bytes(b"aaaaab", b"aaab"), Some(2));
        // Single-byte needles, including 0x00 and 0xff.
        assert_eq!(find_bytes(&[0, 255, 0], &[255]), Some(1));
        assert_eq!(find_bytes(&[0, 255, 0], &[0]), Some(0));
        assert_eq!(find_bytes(&[0, 255, 0], &[1]), None);
        assert_eq!(find_bytes(&[], &[1]), None);
        // Needles straddling the stack/heap prefix-table threshold (32):
        // a 32-byte all-a needle, plus a 33-byte a-run+b needle whose only
        // match is at the very end of a 64 x a + b haystack.
        assert_eq!(find_bytes(&vec![b'a'; 64], &vec![b'a'; 32]), Some(0));
        let mut hay = vec![b'a'; 64];
        hay.push(b'b');
        let mut needle33 = vec![b'a'; 32];
        needle33.push(b'b');
        assert_eq!(find_bytes(&hay, &needle33), Some(32));
        let mut needle32b = vec![b'a'; 31];
        needle32b.push(b'b');
        assert_eq!(find_bytes(&hay, &needle32b), Some(33));
        // A long needle equal to the haystack, and one differing at the end.
        let long = vec![b'x'; 1000];
        assert_eq!(find_bytes(&long, &long.clone()), Some(0));
        let mut long_needle = long.clone();
        *long_needle.last_mut().unwrap() = b'y';
        assert_eq!(find_bytes(&long, &long_needle), None);
    }

    #[test]
    fn find_bytes_exhaustive_small_oracle() {
        // Every {a,b} haystack up to length 8 against every needle up to
        // length 6, checked against the naive windows() definition that
        // find_bytes replaced (first match, empty needle Some(0)).
        fn naive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            if needle.is_empty() { return Some(0); }
            if needle.len() > haystack.len() { return None; }
            haystack.windows(needle.len()).position(|w| w == needle)
        }
        for hlen in 0..=8usize {
            for hmask in 0..(1usize << hlen) {
                let haystack: Vec<u8> = (0..hlen)
                    .map(|i| if (hmask >> i) & 1 == 1 { b'b' } else { b'a' })
                    .collect();
                for nlen in 0..=6usize {
                    for nmask in 0..(1usize << nlen) {
                        let needle: Vec<u8> = (0..nlen)
                            .map(|i| if (nmask >> i) & 1 == 1 { b'b' } else { b'a' })
                            .collect();
                        assert_eq!(
                            find_bytes(&haystack, &needle),
                            naive(&haystack, &needle),
                            "haystack={haystack:?} needle={needle:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bytes_find_arg_and_in_preserve_byte_int_and_errors() {
        let haystack = [1u8, 2, 3, 2];
        // Bytes needle goes through find_bytes; a number uses the byte rule.
        assert_eq!(bytes_find_arg(&haystack, &Value::bytes(vec![2, 3]), 7, || "unused".to_string()).unwrap(), Some(1));
        assert_eq!(bytes_find_arg(&haystack, &Value::bytes(vec![]), 7, || "unused".to_string()).unwrap(), Some(0));
        assert_eq!(bytes_find_arg(&haystack, &Value::bytes(vec![9]), 7, || "unused".to_string()).unwrap(), None);
        assert_eq!(bytes_find_arg(&haystack, &Value::int(2), 7, || "unused".to_string()).unwrap(), Some(1));
        assert_eq!(bytes_find_arg(&haystack, &Value::int(0), 7, || "unused".to_string()).unwrap(), None);
        assert_eq!(bytes_find_arg(&haystack, &Value::int(255), 7, || "unused".to_string()).unwrap(), None);
        // Errors are unchanged (kind + exact message).
        assert_eq!(err(bytes_find_arg(&haystack, &Value::int(256), 7, || "unused".to_string())), ("value".into(), "byte value must be in 0..255".into()));
        assert_eq!(err(bytes_find_arg(&haystack, &Value::int(-1), 7, || "unused".to_string())), ("value".into(), "byte value must be in 0..255".into()));
        assert_eq!(err(bytes_find_arg(&haystack, &Value::float(1.5), 7, || "unused".to_string())), ("value".into(), "byte must be an integer".into()));
        assert_eq!(err(bytes_find_arg(&haystack, &Value::str("x"), 7, || "wrong type here".to_string())), ("type".into(), "wrong type here".into()));
        // The bytes `in` path (apply_binary) for both operand forms.
        assert_eq!(apply_binary(BinaryOp::In, &Value::bytes(vec![3, 2]), &Value::bytes(haystack.to_vec()), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::In, &Value::bytes(vec![2, 9]), &Value::bytes(haystack.to_vec()), 1).unwrap(), Value::Bool(false));
        assert_eq!(apply_binary(BinaryOp::In, &Value::int(2), &Value::bytes(haystack.to_vec()), 1).unwrap(), Value::Bool(true));
        assert_eq!(apply_binary(BinaryOp::In, &Value::int(9), &Value::bytes(haystack.to_vec()), 1).unwrap(), Value::Bool(false));
        assert_eq!(err(apply_binary(BinaryOp::In, &Value::str("x"), &Value::bytes(vec![1]), 1)), ("type".into(), "left side of 'in' for bytes must be a byte integer or bytes, got string".into()));
        assert_eq!(err(apply_binary(BinaryOp::In, &Value::int(300), &Value::bytes(vec![1]), 1)), ("value".into(), "byte value must be in 0..255".into()));
        // Exact kind/message/line through the lazy `in` path.
        let e = apply_binary(BinaryOp::In, &Value::str("x"), &Value::bytes(vec![1]), 9).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("type", "left side of 'in' for bytes must be a byte integer or bytes, got string", 9));
        let e = apply_binary(BinaryOp::In, &Value::channel(1), &Value::bytes(vec![1]), 11).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("type", "left side of 'in' for bytes must be a byte integer or bytes, got channel", 11));
        let e = apply_binary(BinaryOp::In, &Value::int(300), &Value::bytes(vec![1]), 13).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("value", "byte value must be in 0..255", 13));
        let e = apply_binary(BinaryOp::In, &Value::float(1.5), &Value::bytes(vec![1]), 17).unwrap_err();
        assert_eq!((e.kind(), e.msg(), e.line()), ("value", "byte must be an integer", 17));
    }

    #[test]
    fn bytes_find_arg_wrong_type_message_is_lazy() {
        // Structural allocation proof for #83: the wrong-type closure is
        // the only place the `in`/`contains`/`find` call sites format a
        // message or call `type_name()`. If it is never invoked on valid
        // (and byte-range-error) paths, those paths build no error string;
        // the remaining work (`find_bytes` stack-table KMP for a small
        // needle / `position` scan, `to_byte`, `Value::Bool`) allocates
        // nothing. A counting-allocator own binary measured the same
        // `apply_binary(In, ...)` calls at 0 allocs/iter after the fix
        // (was 2/iter), matching the bench `lang_bytes/in_membership` shape.
        use std::cell::Cell;
        let haystack = [1u8, 2, 3, 2];
        let built = Cell::new(false);
        // Valid bytes needle and valid byte integer: closure untouched.
        assert_eq!(bytes_find_arg(&haystack, &Value::bytes(vec![2, 3]), 7, || { built.set(true); "unused".to_string() }).unwrap(), Some(1));
        assert!(!built.get());
        assert_eq!(bytes_find_arg(&haystack, &Value::int(122), 7, || { built.set(true); "unused".to_string() }).unwrap(), None);
        assert!(!built.get());
        // Byte-range/integer errors come from `to_byte`, not the
        // wrong-type message: closure still untouched, exact errors.
        assert_eq!(err(bytes_find_arg(&haystack, &Value::int(256), 7, || { built.set(true); "unused".to_string() })), ("value".into(), "byte value must be in 0..255".into()));
        assert!(!built.get());
        assert_eq!(err(bytes_find_arg(&haystack, &Value::float(1.5), 7, || { built.set(true); "unused".to_string() })), ("value".into(), "byte must be an integer".into()));
        assert!(!built.get());
        // Wrong type: closure runs (exactly the error arm) and the
        // kind/message/line are exactly the supplied message at `line`.
        let e = bytes_find_arg(&haystack, &Value::str("x"), 7, || { built.set(true); "wrong type here".to_string() }).unwrap_err();
        assert!(built.get());
        assert_eq!((e.kind(), e.msg(), e.line()), ("type", "wrong type here", 7));
    }

    #[test]
    fn find_bytes_adversarial_repetitive_input_stays_linear() {
        // The classic quadratic trigger for naive windows(): a haystack of
        // one repeated byte against the same run plus a different byte, so
        // almost every position partially matches for the full needle
        // length. Under the old O(H * N) search these shapes need on the
        // order of 1e10 byte comparisons; KMP scans each input once. No
        // timing assertion -- the case simply completes (the test harness
        // would time out under a quadratic search) with the right answer.
        let haystack = vec![b'a'; 1_000_000];
        let mut needle = vec![b'a'; 100_000];
        needle.push(b'b');
        assert_eq!(find_bytes(&haystack, &needle), None);

        // Same shape with the only match at the very end.
        let mut haystack = vec![b'a'; 200_000];
        haystack.push(b'b');
        assert_eq!(find_bytes(&haystack, &needle), Some(100_000));

        // Periodic partial matches that never complete.
        let mut haystack = Vec::with_capacity(200_000);
        for _ in 0..100_000 {
            haystack.extend_from_slice(b"ab");
        }
        let mut needle = Vec::new();
        for _ in 0..50_000 {
            needle.extend_from_slice(b"ab");
        }
        needle.push(b'c');
        assert_eq!(find_bytes(&haystack, &needle), None);
        haystack.push(b'c');
        assert_eq!(find_bytes(&haystack, &needle), Some(100_000));
    }
}
