//! Inline/ASCII/COW string value representation and invariants.

use super::*;

/// Inline byte capacity of a short `StrVal` (#147): strings up to
/// this many bytes live inside the `Rc<StrVal>` allocation itself,
/// so constructing them (the common case: literals, identifiers,
/// map keys, single indexed chars, split pieces, short slices)
/// stays exactly one allocation, as it was under `Rc<str>` (#91).
/// Longer strings keep their bytes in one heap `String` buffer.
const STR_INLINE_CAP: usize = 16;

/// Text storage of a `StrVal` (#147): inline bytes for short strings,
/// one heap `String` for longer ones. The heap buffer is moved, never
/// copied or shrunk, when an owned `String` becomes a string value,
/// so `Value::str_owned` construction counts do not regress.
pub(super) enum StrText {
    Inline { buf: [u8; STR_INLINE_CAP], len: u8 },
    Heap(String),
}

/// Packed-metadata flag (#147): the top bit of `StrVal::meta` is set
/// iff the text is ASCII. Byte and scalar lengths can never reach
/// the top bit (each scalar is at least one byte of a real
/// allocation), so the remaining bits safely hold a cached scalar
/// count for non-ASCII text.
const STR_ASCII_BIT: usize = 1 << (usize::BITS - 1);

/// String payload with cached metadata (#147): `is_ascii` is computed
/// once at construction and the Unicode scalar count is cached
/// lazily on first use, so ASCII indexing is O(1) per access,
/// `length` is O(1) for ASCII strings and amortized O(1) (one
/// counting pass, then cached in the shared payload) for non-ASCII
/// strings, and ASCII slicing/`find` never rescan a prefix to
/// convert byte offsets to scalar offsets. The payload is immutable
/// text plus this interior cache; every clone shares one cache.
///
/// `Deref<Target = str>` keeps the former `Rc<str>` access patterns
/// (`&**s`, `s.len()` = byte length, `s.as_bytes()`, ...) working
/// unchanged at call sites. For #146 (per-char caching): a cached
/// character is a cloned `Rc<StrVal>` built once via
/// `StrVal::from_borrowed` -- `Value::Str(cached.clone())` then
/// allocates nothing per indexed char.
pub struct StrVal {
    pub(super) text: StrText,
    pub(super) meta: StdCell<usize>,
}

impl StrVal {
    /// String payload from a borrowed slice: one allocation when the
    /// slice fits inline (<= 16 bytes), otherwise a heap copy plus
    /// the payload box (2 allocations; see `Value::str`).
    pub fn from_borrowed(s: &str) -> StrVal {
        let meta = if s.is_ascii() { STR_ASCII_BIT } else { 0 };
        let text = if s.len() <= STR_INLINE_CAP {
            let mut buf = [0u8; STR_INLINE_CAP];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            StrText::Inline { buf, len: s.len() as u8 }
        } else {
            StrText::Heap(String::from(s))
        };
        StrVal { text, meta: StdCell::new(meta) }
    }

    /// String payload from an owned `String`: no copy and no shrink
    /// realloc -- short buffers are copied inline (<= 16 bytes) and
    /// dropped, long buffers move into the heap variant as-is.
    pub fn from_owned(s: String) -> StrVal {
        let meta = if s.is_ascii() { STR_ASCII_BIT } else { 0 };
        let text = if s.len() <= STR_INLINE_CAP {
            let mut buf = [0u8; STR_INLINE_CAP];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            StrText::Inline { buf, len: s.len() as u8 }
        } else {
            StrText::Heap(s)
        };
        StrVal { text, meta: StdCell::new(meta) }
    }

    /// The full text.
    pub fn as_str(&self) -> &str {
        match &self.text {
            StrText::Inline { buf, len } => std::str::from_utf8(&buf[..*len as usize])
                .expect("inline StrVal bytes are valid UTF-8 by construction"),
            StrText::Heap(s) => s.as_str(),
        }
    }

    /// Raw bytes of the text without revalidating inline UTF-8.
    pub fn as_bytes(&self) -> &[u8] {
        match &self.text {
            StrText::Inline { buf, len } => &buf[..*len as usize],
            StrText::Heap(s) => s.as_bytes(),
        }
    }

    /// Byte-wise equality against a borrowed string slice.
    pub fn eq_str(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }

    /// Byte length of the text.
    pub fn byte_len(&self) -> usize {
        match &self.text {
            StrText::Inline { len, .. } => *len as usize,
            StrText::Heap(s) => s.len(),
        }
    }

    /// Whether every byte is ASCII, cached at construction (#147).
    pub fn is_ascii(&self) -> bool {
        self.meta.get() & STR_ASCII_BIT != 0
    }

    /// Unicode scalar count: the byte length for ASCII text (O(1)),
    /// otherwise counted once and cached in this shared payload.
    pub fn char_len(&self) -> usize {
        let meta = self.meta.get();
        if meta & STR_ASCII_BIT != 0 {
            return self.byte_len();
        }
        if meta != 0 {
            return meta;
        }
        let count = self.as_str().chars().count();
        // Non-ASCII text is non-empty, so count >= 1 and the packed
        // slot (top bit clear) can hold it; 0 would read back as
        // "unknown", so never store it.
        if count != 0 {
            self.meta.set(count);
        }
        count
    }
}

impl std::ops::Deref for StrVal {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for StrVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl fmt::Display for StrVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for StrVal {
    fn eq(&self, other: &StrVal) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

/// Lets the former `Rc<str>` comparison patterns (`&**s == "x"`,
/// `&**s == key`) keep compiling against the new payload type.
impl PartialEq<str> for StrVal {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for StrVal {}

impl PartialOrd for StrVal {
    fn partial_cmp(&self, other: &StrVal) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StrVal {
    fn cmp(&self, other: &StrVal) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for StrVal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

