//! Record and enum type descriptors, instances, field-position indexes, and
//! field iteration.

use super::*;

fn first_positions(names: &[String]) -> HashMap<String, usize> {
    // First declaration of a name wins, matching the former linear
    // position/find scans for degenerate repeated names (#48).
    let mut positions = HashMap::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        positions.entry(name.clone()).or_insert(index);
    }
    positions
}

/// Records with at most this many declared fields resolve field
/// names by a direct linear scan of the fields list instead of a
/// hash lookup (#149). The bound is the probe crossover on this
/// host (standalone rustc -O microprobe, median of 7 runs, short
/// f0.. and common-prefix field_name_0.. names): linear wins on
/// average at 1/2/4 fields, is already losing on last-field access
/// at 8 fields with common-prefix names, and loses clearly at
/// 16/64. Records above the bound use the cheap deterministic
/// hasher below, which beat SipHash at 8/16/64 in the same probe,
/// so no record size regresses versus the former SipHash map.
const RECORD_LINEAR_FIELD_LIMIT: usize = 4;

/// Cheap deterministic hasher for the (large-record) field-name
/// index: the FxHash-style rotate/xor/multiply mixing used by
/// rustc-hash, implemented in-crate with safe code only (#149).
/// Field names come from record declarations (program/host API
/// surface, not untrusted remote input) and the index is built
/// once per type; the previous RandomState SipHash cost dominated
/// every field read/write on tiny records. Keys are strings: the
/// Hash impl for str feeds the bytes plus a 0xff sentinel, which
/// write/write_u8 below mix in 8/4/1-byte chunks.
#[derive(Debug, Default, Clone)]
pub(super) struct CheapFieldHasher {
    pub(super) hash: u64,
}

const CHEAP_FIELD_HASH_MULTIPLIER: u64 = 0x517c_c1b7_2722_0a95;

impl CheapFieldHasher {
    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(CHEAP_FIELD_HASH_MULTIPLIER);
    }
}

impl Hasher for CheapFieldHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let word = u64::from_le_bytes(bytes[..8].try_into().expect("at least 8 bytes"));
            self.add_word(word);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_le_bytes(bytes[..4].try_into().expect("at least 4 bytes")) as u64;
            self.add_word(word);
            bytes = &bytes[4..];
        }
        for &byte in bytes {
            self.add_word(u64::from(byte));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add_word(u64::from(n));
    }

    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.add_word(u64::from(n));
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.add_word(u64::from(n));
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.add_word(n);
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.add_word(n as u64);
    }
}

type CheapFieldPositions = HashMap<String, usize, BuildHasherDefault<CheapFieldHasher>>;

fn first_positions_cheap(names: &[String]) -> CheapFieldPositions {
    // First declaration of a name wins, matching first_positions.
    let mut positions = CheapFieldPositions::with_capacity_and_hasher(
        names.len(),
        BuildHasherDefault::default(),
    );
    for (index, name) in names.iter().enumerate() {
        positions.entry(name.clone()).or_insert(index);
    }
    positions
}

/// A record declaration: nominal identity is this allocation (Rc identity),
/// not the name, so two declarations with the same name/fields differ.
/// Storage is private and descriptors are immutable after construction,
/// so the field-name index built by new stays in sync with fields (#48).
#[derive(Debug, Clone)]
pub struct RecordTypeVal {
    pub(super) name: String,
    pub(super) fields: Vec<String>,
    // Empty for small records (linear scan in field_position);
    // populated with the cheap hasher only above the linear limit.
    pub(super) field_positions: CheapFieldPositions,
}

impl RecordTypeVal {
    pub fn new(name: impl Into<String>, fields: Vec<String>) -> Self {
        let field_positions = if fields.len() <= RECORD_LINEAR_FIELD_LIMIT {
            CheapFieldPositions::default()
        } else {
            first_positions_cheap(&fields)
        };
        Self { name: name.into(), fields, field_positions }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// Declaration-order index of name, if declared. Small
    /// records scan the declared names directly (first match wins,
    /// preserving repeated-declaration semantics); larger records
    /// use the cheap-hash index built by new (#149).
    pub fn field_position(&self, name: &str) -> Option<usize> {
        if self.fields.len() <= RECORD_LINEAR_FIELD_LIMIT {
            self.fields.iter().position(|f| f.as_str() == name)
        } else {
            self.field_positions.get(name).copied()
        }
    }
}

/// A record value: `fields` are stored in declaration order.
#[derive(Debug, Clone)]
pub struct RecordVal {
    pub typ: Rc<RecordTypeVal>,
    pub fields: Vec<Value>,
}

// The number model lives with the syntax layer's literal representation and is
// re-exported here for the runtime value model.
pub use crate::number::{float_to_i64, format_number, numbers_cmp, numbers_eq, write_number, Number};

/// Immutable first-class error payload: a stable kind category plus a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorVal {
    pub kind: String,
    pub message: String,
}

/// One declared variant of an enum type (name plus declared field names
/// in declaration order; empty fields means a zero-field variant).
/// Immutable after construction; new builds the field-name index (#48).
/// Storage is private so the index cannot desync (#48 review).
#[derive(Debug, Clone)]
pub struct EnumVariantVal {
    pub(super) name: String,
    pub(super) fields: Vec<String>,
    pub(super) field_positions: HashMap<String, usize>,
}

impl EnumVariantVal {
    pub fn new(name: impl Into<String>, fields: Vec<String>) -> Self {
        let field_positions = first_positions(&fields);
        Self { name: name.into(), fields, field_positions }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    /// Declaration-order index of name, if this variant declares it.
    pub fn field_position(&self, name: &str) -> Option<usize> {
        self.field_positions.get(name).copied()
    }
}

// Equality/hash cover name and declared fields only: the index is a
// derived function of fields, and EnumTypeKey hashing (#62) must not
// depend on map iteration or rebuild history.
impl PartialEq for EnumVariantVal {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.fields == other.fields
    }
}

impl Eq for EnumVariantVal {}

impl Hash for EnumVariantVal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.fields.hash(state);
    }
}

/// An enum declaration. Identity is the Rc allocation itself: two
/// declarations are different enum types even with the same name and
/// variants (Rc::ptr_eq, spec section 4.11).
#[derive(Debug, Clone)]
pub struct EnumTypeVal {
    pub(super) name: String,
    pub(super) variants: Vec<EnumVariantVal>,
    pub(super) variant_positions: HashMap<String, usize>,
}

impl EnumTypeVal {
    pub fn new(name: impl Into<String>, variants: Vec<EnumVariantVal>) -> Self {
        let mut variant_positions = HashMap::with_capacity(variants.len());
        for (index, variant) in variants.iter().enumerate() {
            variant_positions.entry(variant.name.clone()).or_insert(index);
        }
        Self { name: name.into(), variants, variant_positions }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn variants(&self) -> &[EnumVariantVal] {
        &self.variants
    }

    pub fn variant(&self, name: &str) -> Option<&EnumVariantVal> {
        self.variant_positions
            .get(name)
            .and_then(|&index| self.variants.get(index))
    }

    /// Declaration-order index of variant name, if declared.
    pub fn variant_position(&self, name: &str) -> Option<usize> {
        self.variant_positions.get(name).copied()
    }
}

/// Storage for an enum value (#100): review issues #48/#100.
///
/// `Declared` is the well-formed representation: the variant is an
/// index into the shared declaration and field values are stored in
/// declaration order with no name Strings (the `RecordVal` shape).
/// `Custom` preserves every deviating host-constructed sequence
/// exactly as supplied (variant name plus (name, value) pairs,
/// out-of-order, duplicated, short/long, or undeclared names), with
/// the supplied names moved in — never cloned from the declaration.
/// Equality, hashing, repr and transfer all operate on the normalized
/// (variant name, (field name, value) sequence) view, so a Declared
/// and a Custom value with identical normalized sequences compare
/// and hash equal regardless of representation.
///
/// Descriptor choice (#100): EnumTypeVal/EnumVariantVal keep
/// their String names (shared once per declaration; converting
/// them to Rc<str> would churn the String-based transfer-key and
/// bytecode shared-constant boundaries for no per-value gain, since
/// values now store an index and never copy descriptor names).
#[derive(Debug, Clone)]
pub(super) enum EnumStorage {
    Declared { variant_index: usize, values: Vec<Value> },
    Custom { variant: Rc<str>, fields: Vec<(String, Value)> },
}

/// An enum value: its declaration plus storage. Immutable pure data
/// (spec section 4.11). Storage is private; `new` classifies the
/// supplied sequence once at construction (declared-matching becomes
/// `Declared`, anything else stays `Custom`), which is what makes
/// the declared-index fast path in `field_value` exact (#48 review,
/// premise of the #100 storage change).
#[derive(Debug, Clone)]
pub struct EnumVal {
    pub(super) enum_type: Rc<EnumTypeVal>,
    pub(super) storage: EnumStorage,
}

impl EnumVal {
    /// Host/API constructor (signature unchanged from before #100):
    /// accepts any (variant, (name, value)...) sequence. A sequence
    /// exactly matching the declared variant (first declaration of
    /// that variant name, same length, same names in order) becomes
    /// `Declared` and drops the supplied name Strings; any other
    /// sequence is preserved verbatim as `Custom`.
    pub fn new(
        enum_type: Rc<EnumTypeVal>,
        variant: impl Into<String>,
        fields: Vec<(String, Value)>,
    ) -> Self {
        let variant = variant.into();
        if let Some(variant_index) = enum_type.variant_position(&variant) {
            let declared = &enum_type.variants()[variant_index];
            if declared.fields().len() == fields.len()
                && declared
                    .fields()
                    .iter()
                    .zip(fields.iter())
                    .all(|(name, (stored, _))| name == stored)
            {
                let values = fields.into_iter().map(|(_, value)| value).collect();
                return Self { enum_type, storage: EnumStorage::Declared { variant_index, values } };
            }
        }
        Self {
            enum_type,
            storage: EnumStorage::Custom { variant: Rc::from(variant.as_str()), fields },
        }
    }

    /// Hot-path constructor for already-validated VM construction
    /// (#100): takes the declaration-order values directly, stores no
    /// name Strings, and allocates nothing beyond the caller's values
    /// buffer. Precondition: `variant_index` names a declared variant
    /// and `values` holds exactly its declared fields in order (the
    /// VM and nullary paths guarantee both). A violating call falls
    /// back to `Custom` built from the declared names (zipped, hence
    /// truncated like the record repr) instead of panicking; that
    /// fallback never runs on a validated path.
    pub fn new_declared(enum_type: Rc<EnumTypeVal>, variant_index: usize, values: Vec<Value>) -> Self {
        let declared_len = enum_type.variants().get(variant_index).map(|v| v.fields().len());
        if declared_len == Some(values.len()) {
            return Self { enum_type, storage: EnumStorage::Declared { variant_index, values } };
        }
        let (variant, fields) = match enum_type.variants().get(variant_index) {
            Some(declared) => (
                Rc::from(declared.name()),
                declared.fields().iter().cloned().zip(values).collect(),
            ),
            None => (
                Rc::from(""),
                values.into_iter().map(|value| (String::new(), value)).collect(),
            ),
        };
        Self { enum_type, storage: EnumStorage::Custom { variant, fields } }
    }

    pub fn enum_type(&self) -> &Rc<EnumTypeVal> {
        &self.enum_type
    }

    /// Variant name: resolved through the shared declaration for
    /// `Declared` values, the stored name for `Custom` values.
    pub fn variant(&self) -> &str {
        match &self.storage {
            EnumStorage::Declared { variant_index, .. } => self
                .enum_type
                .variants()
                .get(*variant_index)
                .map(|variant| variant.name())
                .unwrap_or(""),
            EnumStorage::Custom { variant, .. } => variant,
        }
    }

    /// Declaration-order variant index for `Declared` values; None
    /// for `Custom` values (whose variant is a stored name).
    pub fn variant_index(&self) -> Option<usize> {
        match &self.storage {
            EnumStorage::Declared { variant_index, .. } => Some(*variant_index),
            EnumStorage::Custom { .. } => None,
        }
    }

    /// True for `Declared` storage (variant index + values in
    /// declaration order); false for verbatim `Custom` sequences.
    pub fn is_declared(&self) -> bool {
        matches!(self.storage, EnumStorage::Declared { .. })
    }

    /// Number of fields in the normalized (name, value) sequence.
    /// For `Declared` values this is the zipped length of declared
    /// names and stored values (equal by construction invariant).
    pub fn field_count(&self) -> usize {
        match &self.storage {
            EnumStorage::Declared { variant_index, values } => self
                .enum_type
                .variants()
                .get(*variant_index)
                .map_or(0, |declared| declared.fields().len().min(values.len())),
            EnumStorage::Custom { fields, .. } => fields.len(),
        }
    }

    /// Normalized field at `index`: declared name (for `Declared`)
    /// or stored name (for `Custom`), paired with its value.
    pub fn field_at(&self, index: usize) -> Option<(&str, &Value)> {
        match &self.storage {
            EnumStorage::Declared { variant_index, values } => {
                let declared = self.enum_type.variants().get(*variant_index)?;
                let name = declared.fields().get(index)?;
                let value = values.get(index)?;
                Some((name.as_str(), value))
            }
            EnumStorage::Custom { fields, .. } => {
                fields.get(index).map(|(name, value)| (name.as_str(), value))
            }
        }
    }

    /// Normalized (field name, value) iteration in stored order:
    /// declaration order for `Declared`, supplied order for
    /// `Custom`. This is the single normalized view equality,
    /// hashing, repr and transfer snapshot building share.
    pub fn iter_fields(&self) -> EnumFieldIter<'_> {
        EnumFieldIter::new(self)
    }

    pub fn field_value(&self, name: &str) -> Option<&Value> {
        // Declared values store values exactly in declared order
        // (checked once at construction), so the declared field
        // position indexes the value directly — the former
        // first-match scan result for well-formed values. Custom
        // (deviating host) values keep that scan, preserving old
        // semantics for every constructible value (#48 review).
        match &self.storage {
            EnumStorage::Declared { variant_index, values } => {
                let declared = self.enum_type.variants().get(*variant_index)?;
                let position = declared.field_position(name)?;
                values.get(position)
            }
            EnumStorage::Custom { fields, .. } => {
                fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
            }
        }
    }

    /// Display/repr form: Name.Variant for a zero-field variant, else
    /// Name.Variant { field: repr, ... } in declaration order.
    /// Written through write_enum_repr: one sink, no per-field Strings.
    pub fn render(&self) -> String {
        let mut out = String::new();
        // Writing to a String is infallible.
        let _ = write_enum_repr(self, &mut out);
        out
    }
}

/// Normalized field iterator for `EnumVal::iter_fields` (#100):
/// zips declared names with values for `Declared` storage, walks
/// the stored pairs for `Custom`. Borrows only; allocates nothing.
pub struct EnumFieldIter<'a> {
    pub(super) inner: EnumFieldIterInner<'a>,
}

pub(super) enum EnumFieldIterInner<'a> {
    Declared { names: std::slice::Iter<'a, String>, values: std::slice::Iter<'a, Value> },
    Custom { fields: std::slice::Iter<'a, (String, Value)> },
}

impl<'a> EnumFieldIter<'a> {
    fn new(value: &'a EnumVal) -> Self {
        let inner = match &value.storage {
            EnumStorage::Declared { variant_index, values } => {
                let empty: &'a [String] = &[];
                let names = value
                    .enum_type
                    .variants()
                    .get(*variant_index)
                    .map_or(empty, |declared| declared.fields())
                    .iter();
                EnumFieldIterInner::Declared { names, values: values.iter() }
            }
            EnumStorage::Custom { fields, .. } => {
                EnumFieldIterInner::Custom { fields: fields.iter() }
            }
        };
        EnumFieldIter { inner }
    }
}

impl<'a> Iterator for EnumFieldIter<'a> {
    type Item = (&'a str, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            EnumFieldIterInner::Declared { names, values } => {
                let name = names.next()?;
                let value = values.next()?;
                Some((name.as_str(), value))
            }
            EnumFieldIterInner::Custom { fields } => {
                fields.next().map(|(name, value)| (name.as_str(), value))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match &self.inner {
            EnumFieldIterInner::Declared { names, values } => names.len().min(values.len()),
            EnumFieldIterInner::Custom { fields } => fields.len(),
        };
        (len, Some(len))
    }
}

impl DoubleEndedIterator for EnumFieldIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            EnumFieldIterInner::Declared { names, values } => {
                let name = names.next_back()?;
                let value = values.next_back()?;
                Some((name.as_str(), value))
            }
            EnumFieldIterInner::Custom { fields } => {
                fields.next_back().map(|(name, value)| (name.as_str(), value))
            }
        }
    }
}

impl ExactSizeIterator for EnumFieldIter<'_> {}


