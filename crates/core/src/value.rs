use crate::channel::ChannelInner;
use crate::host::{HostError, HostValue, NativeFnVal};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::fmt;
use std::ops::{Deref, Index};
use std::rc::Rc;
use std::sync::Arc;

/// A compile-time bytecode closure (SPEC §13.4): compact snapshot of only
/// the free variables the function references. `None` entries are
/// uninitialized-capture markers (reading them raises the uninitialized-local
/// error). `proto_id` indexes the owning interpreter's immutable proto table;
/// the defining-interpreter identity enforces host-boundary ownership.
/// Inline capture storage for a VM function value (#99).
///
/// Zero captures are Empty and a single capture is One, so creating
/// a capture-free or one-capture closure allocates only the
/// Rc<VmFunctionVal> box itself -- no captures slice allocation.
/// Two or more captures use Many (one Rc<[Option<Value>]> box).
/// Cloning is allocation-free in every variant: Empty is trivial,
/// One clones the single Option<Value> handle (refcount bump or
/// scalar copy, never a heap allocation), Many bumps the Rc.
///
/// Slice-like access preserves the former Rc<[Option<Value>]> read
/// semantics exactly: get/iter/len/is_empty delegate to the slot
/// slice (One is a one-element slice, Empty an empty slice), and
/// Index panics out of range exactly like slice indexing. Note
/// is_empty is slot-count based: One(None) (an uninitialized
/// one-capture closure) has len 1 and is not empty, matching a
/// one-element slice holding None.
#[derive(Debug, Clone)]
pub enum Captures {
    Empty,
    One(Option<Value>),
    Many(Rc<[Option<Value>]>),
}

impl Captures {
    pub fn as_slice(&self) -> &[Option<Value>] {
        match self {
            Captures::Empty => &[],
            Captures::One(slot) => std::slice::from_ref(slot),
            Captures::Many(slots) => slots,
        }
    }

    pub fn get(&self, index: usize) -> Option<&Option<Value>> {
        self.as_slice().get(index)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Option<Value>> {
        self.as_slice().iter()
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl Default for Captures {
    fn default() -> Self {
        Captures::Empty
    }
}

impl From<Vec<Option<Value>>> for Captures {
    fn from(mut captures: Vec<Option<Value>>) -> Self {
        match captures.len() {
            0 => Captures::Empty,
            1 => Captures::One(std::mem::take(&mut captures[0])),
            _ => Captures::Many(Rc::from(captures)),
        }
    }
}

impl Index<usize> for Captures {
    type Output = Option<Value>;

    fn index(&self, index: usize) -> &Self::Output {
        &self.as_slice()[index]
    }
}
#[derive(Debug, Clone)]
pub struct VmFunctionVal {
    /// Function name shared with the defining proto (Rc<str> interned
    /// once per proto at compile time): cloning a closure bumps this
    /// refcount instead of allocating a fresh String per closure
    /// (#99). Transfer snapshots still carry plain String copies.
    pub name: Option<Rc<str>>,
    pub proto_id: usize,
    /// Capture slots in proto capture-source order (plus any
    /// host-compat appends), inline for zero/one captures (#99).
    pub captures: Captures,
    pub module_id: usize,
    /// Stable identity of the defining module environment (for example
    /// its canonical path or `repl:root`). Transfer snapshots carry it
    /// so a function sent across isolates/channels can be rebound to
    /// the destination's copy of the same module without a per-spawn
    /// interpreter-id alias registry (SPEC 10.7 module environment
    /// transfer / symbolic import rebinding).
    /// Shared with the defining ModuleEnv (Rc<str> interned once per
    /// module environment): cloning a closure bumps this refcount
    /// instead of allocating a fresh String per closure (#99).
    pub module_identity: Option<Rc<str>>,
    pub interpreter_id: u64,
}

#[derive(Debug, Clone)]
pub struct ModuleVal {
    pub id: usize,
    pub display: String,
    pub identity: String,
    /// Identity of the interpreter that owns module arena slot `id` (SPEC 10.6).
    /// Values remember their defining interpreter so namespaces cannot resolve
    /// against another interpreter's module arena even when ids/identities match.
    pub interpreter_id: u64,
}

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
struct CheapFieldHasher {
    hash: u64,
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
    name: String,
    fields: Vec<String>,
    // Empty for small records (linear scan in field_position);
    // populated with the cheap hasher only above the linear limit.
    field_positions: CheapFieldPositions,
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
pub use levitas_syntax::number::{float_to_i64, format_number, numbers_cmp, numbers_eq, write_number, Number};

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
    name: String,
    fields: Vec<String>,
    field_positions: HashMap<String, usize>,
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
    name: String,
    variants: Vec<EnumVariantVal>,
    variant_positions: HashMap<String, usize>,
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
enum EnumStorage {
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
    enum_type: Rc<EnumTypeVal>,
    storage: EnumStorage,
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
    inner: EnumFieldIterInner<'a>,
}

enum EnumFieldIterInner<'a> {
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


/// A std.cell shared box (SPEC 10.5): a shared-handle cell whose interior can be mutated through any alias. Identity is the Rc allocation. The interior is an Option so the scoped cycle collector can clear unreachable cells to break Cell-rooted cycles (SPEC 10.5); cleared cells are unreachable garbage and read as none.
pub struct CellVal {
    interior: RefCell<Option<Value>>,
}

thread_local! {
    // Monotonic per-thread count of cells ever constructed. The interpreter
    // uses it to know when a native/host boundary first needs to deep-scan a
    // container for cells (SPEC 10.5/10.6), while cell-free threads pay zero
    // scan cost.
    static CELL_CREATION_EPOCH: StdCell<u64> = const { StdCell::new(0) };
}

/// Monotonic count of cells constructed on the current thread.
pub fn cell_creation_epoch() -> u64 {
    CELL_CREATION_EPOCH.with(|epoch| epoch.get())
}

thread_local! {
    // Monotonic per-thread count of channel cores constructed and of
    // channel wrappers materialized from existing cores on this
    // thread. The executor uses it like the cell epoch above to know
    // when a native/host boundary first needs to deep-scan a
    // container for channel handles (SPEC 10.5/10.7), while
    // channel-free threads pay zero scan cost.
    static CHANNEL_CREATION_EPOCH: StdCell<u64> = const { StdCell::new(0) };
}

/// Monotonic count of channel constructions/wrapper materializations
/// on the current thread.
pub fn channel_creation_epoch() -> u64 {
    CHANNEL_CREATION_EPOCH.with(|epoch| epoch.get())
}

fn bump_channel_creation_epoch() {
    CHANNEL_CREATION_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

impl CellVal {
    pub fn new(initial: Value) -> Self {
        CELL_CREATION_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
        CellVal { interior: RefCell::new(Some(initial)) }
    }
    pub fn get(&self) -> Value {
        self.interior.borrow().clone().unwrap_or(Value::None)
    }
    pub fn set(&self, value: Value) {
        *self.interior.borrow_mut() = Some(value);
    }
    /// Break cycles through this cell by dropping its interior (collector use).
    pub fn clear(&self) {
        *self.interior.borrow_mut() = None;
    }
    pub fn is_cleared(&self) -> bool {
        self.interior.borrow().is_none()
    }
    pub fn with_interior<R>(&self, f: impl FnOnce(Option<&Value>) -> R) -> R {
        let borrowed = self.interior.borrow();
        f(borrowed.as_ref())
    }
}

impl fmt::Debug for CellVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into the interior, so cyclic cells are safe to debug.
        write!(f, "<cell>")
    }
}

/// A cooperative task shared handle (SPEC 4.1/4.3/4.4/4.7, 6.7): one-shot
/// task state shared by every alias. This is a lightweight shell for the
/// value-model slice: it carries only the opaque `id` label later runtime
/// slices can use to index scheduler state. Identity is the Rc allocation
/// itself (`Rc::ptr_eq`), never `id` — two handles built with the same
/// `id` are different tasks. Later slices extend this struct with
/// state/frame/awaiter fields; the constructor signature stays stable.
pub struct TaskVal {
    pub id: u64,
}

impl TaskVal {
    pub fn new(id: u64) -> Self {
        TaskVal { id }
    }
}

impl fmt::Debug for TaskVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into task state/results (SPEC 4.7).
        write!(f, "<task>")
    }
}

/// Thread-safe shared core of a channel (SPEC 4.1/4.3/4.4/4.7, 10.7):
/// every handle alias, in any isolate, refers to the same channel through
/// one `Arc` allocation, so identity is `Arc::ptr_eq`, never the opaque
/// `id` label — two channels built with the same `id` are different
/// channels. The thread-safe queue/waiter/closed state and the
/// channel-graph reference counts live in `crate::channel::ChannelInner`
/// behind `std::sync` synchronization (see that module for the state
/// machine, the atomic multi-endpoint registration primitive, and the
/// fixed lock ordering); this struct only adds the immutable `id` label
/// and `capacity`. The type is `Send + Sync`: it holds no
/// local-isolate (`Rc`/`RefCell`) state.
pub struct ChannelShared {
    pub id: u64,
    /// Exact capacity: `0` is a rendezvous channel, a positive value is
    /// the maximum number of buffered messages. There is no unbounded
    /// channel (SPEC 10.7).
    pub capacity: usize,
    pub(crate) inner: Arc<ChannelInner>,
}

impl ChannelShared {
    /// New rendezvous channel (capacity `0`, as when `std.channel`
    /// omits the capacity argument). Signature preserved from the
    /// foundation slice.
    pub fn new(id: u64) -> Self {
        ChannelShared::new_with_capacity(id, 0)
    }

    /// New channel with an exact capacity: `0` is rendezvous, a
    /// positive value bounds the FIFO buffer at that many messages.
    pub fn new_with_capacity(id: u64, capacity: usize) -> Self {
        bump_channel_creation_epoch();
        ChannelShared { id, capacity, inner: Arc::new(ChannelInner::new(capacity)) }
    }

    /// Validated construction from the script-level capacity shape
    /// (SPEC 10.7): `None` (omitted) is rendezvous; `Some(n)` with
    /// `n < 0` is rejected with the exact `channel()` construction
    /// error. The `std.channel` surface performs its own type checks
    /// and delegates the range validation here.
    pub fn try_new(id: u64, capacity: Option<i64>) -> Result<Self, HostError> {
        match capacity {
            None => Ok(ChannelShared::new_with_capacity(id, 0)),
            Some(n) if n < 0 => Err(HostError::value("channel() capacity must not be negative")),
            Some(n) => Ok(ChannelShared::new_with_capacity(id, n as usize)),
        }
    }
}

impl fmt::Debug for ChannelShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into channel/queue state (SPEC 4.7).
        write!(f, "<channel>")
    }
}

/// A bounded channel shared handle (SPEC 4.1/4.3/4.4/4.7, 10.7): every
/// alias refers to the same thread-safe channel. Identity is the shared
/// core allocation (`Arc::ptr_eq` on `shared`), never `id` — two
/// handles built with the same `id` are different channels, while two
/// independently materialized `Value::Channel` handles wrapping the same
/// `Arc<ChannelShared>` are the same channel. The local `Rc` wrapper
/// keeps the isolate-local value representation (and `copy()`
/// semantics) unchanged; the cross-isolate identity lives in the `Arc`.
/// Capacity/queue/waiter state lives in `ChannelShared`'s inner
/// (`crate::channel`); the original `new(id)` constructor signature
/// stays stable and means rendezvous.
#[derive(Clone)]
pub struct ChannelVal {
    pub id: u64,
    shared: Arc<ChannelShared>,
}

impl ChannelVal {
    /// New rendezvous channel with a fresh shared identity (SPEC 10.7).
    pub fn new(id: u64) -> Self {
        ChannelVal::new_with_capacity(id, 0)
    }

    /// New channel with an exact capacity and a fresh shared identity:
    /// `0` is rendezvous, positive bounds the FIFO buffer (SPEC 10.7).
    pub fn new_with_capacity(id: u64, capacity: usize) -> Self {
        let shared = Arc::new(ChannelShared::new_with_capacity(id, capacity));
        ChannelVal { id, shared }
    }

    /// Validated construction (see `ChannelShared::try_new`): `None`
    /// is rendezvous, `Some(n < 0)` raises the exact construction
    /// error (kind `"value"`).
    pub fn try_new(id: u64, capacity: Option<i64>) -> Result<Self, HostError> {
        let shared = Arc::new(ChannelShared::try_new(id, capacity)?);
        Ok(ChannelVal { id, shared })
    }

    /// Handle to an existing shared channel core (transfer snapshot
    /// materialization, channel runtime). `id` mirrors `shared.id`.
    pub fn from_shared(shared: Arc<ChannelShared>) -> Self {
        bump_channel_creation_epoch();
        let id = shared.id;
        ChannelVal { id, shared }
    }

    /// Strong shared-handle reference to the channel core. Cloning it
    /// keeps the same channel alive and compares by `Arc::ptr_eq`;
    /// snapshots store exactly this strong reference.
    pub fn shared_handle(&self) -> Arc<ChannelShared> {
        self.shared.clone()
    }

    /// Borrowed view of the shared core (identity via `Arc::ptr_eq`).
    pub fn shared(&self) -> &Arc<ChannelShared> {
        &self.shared
    }

    /// Whether two handles refer to the same shared channel.
    pub fn same_channel(&self, other: &ChannelVal) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

impl fmt::Debug for ChannelVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Atomic: never descend into queued values (SPEC 4.7).
        write!(f, "<channel>")
    }
}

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
enum StrText {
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
    text: StrText,
    meta: StdCell<usize>,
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

/// Hash side-index state for a map larger than the linear threshold
/// (#148). Ready maps a key hash (from value_equality_hash, the
/// same contract map construction/equality already use) to entry
/// positions in ascending (insertion) order: the first position for
/// a hash is stored inline and only hashes shared by distinct keys
/// (true hash collisions, or duplicate keys in a raw pair list) get
/// an extra side list. Unsupported records that the index was
/// built and some key is not indexable (value_equality_hash is
/// None: host values, NaN-bearing or duplicate-key composite keys),
/// so lookups on this map permanently fall back to the linear
/// scan until the next mutation invalidates the state.
#[derive(Debug)]
enum MapIndexState {
    Ready(MapIndex),
    Unsupported,
}

#[derive(Debug)]
struct MapIndex {
    first: HashMap<u64, usize>,
    extra: HashMap<u64, Vec<usize>>,
}

impl MapIndex {
    fn insert_position(&mut self, hash: u64, pos: usize) {
        match self.first.entry(hash) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(pos);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                self.extra.entry(hash).or_default().push(pos);
            }
        }
    }
}

/// Candidate positions for one hash in a Ready index, copied out
/// of the RefCell so no index borrow is held while candidate keys
/// are compared with real Value equality. The common case (one
/// candidate, no collisions) copies no Vec at all.
enum MapCandidates {
    Empty,
    One(usize, Option<Vec<usize>>),
    Unsupported,
}

/// Insertion-ordered map payload (#148): the ordered pair Vec stays
/// the single source of truth (iteration, keys/values/items,
/// repr, equality, transfer snapshots and the contiguous
/// map_pairs/as_map_slice views all read it unchanged), and a
/// lazily built hash side-index makes lookups/inserts on large maps
/// expected O(1) instead of a linear scan with deep equality per
/// entry. The index is interior (RefCell) because lookups take
/// &Value; it stores only hashes and positions -- no Values -- so
/// it adds no cycle-collector edges and retains no removed keys.
///
/// Lifecycle (every transition is in this module):
/// - Maps with at most MAP_INDEX_THRESHOLD pairs never build an
///   index and retain no index memory.
/// - The first indexed lookup/insert-position search above the
///   threshold builds the index; a map with any non-indexable key
///   records Unsupported (O(1) retained) and stays linear.
/// - Maintained mutations (Value::map_insert/map_insert_str/
///   map_remove/map_clear) keep a Ready index current on
///   insert/replace and discard it on remove/clear (positions after
///   a removal shift; the next indexed search rebuilds, which is
///   the same O(N) the Vec::remove shift already paid).
/// - The raw mutable-Vec escape hatch (make_map_mut*) discards the
///   index before handing out the slice, so direct push/remove/
///   clear/assignment through it can never leave a stale index.
/// - COW clones (the copies in make_map_mut* and the maintained
///   mutators) start with no index and rebuild lazily;
///   the shared original keeps its index untouched (alias isolation).
///
/// Retained-memory bound for a Ready map of N entries: one
/// HashMap entry per distinct key hash in first (plus one
/// extra entry per colliding hash, each holding its overflow
/// positions). Measured in the map_index unit tests: a 1024-entry
/// all-distinct-key map retains a 1024-entry first table
/// (HashMap::capacity 1792) and no extra table -- 64 entries
/// measure capacity 112 and 256 entries capacity 448; small maps
/// retain nothing.
#[derive(Debug)]
pub struct MapVal {
    pairs: Vec<(Value, Value)>,
    index: RefCell<Option<MapIndexState>>,
}

impl Clone for MapVal {
    /// Cloning a map payload (the COW copy) clones the pairs and
    /// drops the side-index; the clone rebuilds it lazily on its
    /// first indexed search above the threshold.
    fn clone(&self) -> Self {
        MapVal {
            pairs: self.pairs.clone(),
            index: RefCell::new(None),
        }
    }
}

impl MapVal {
    /// Raw pair-list constructor with no index and no validation --
    /// the former Rc::new(pairs) construction. Checked map
    /// construction (NaN rejection, duplicate folding) is
    /// Value::map.
    pub fn new(pairs: Vec<(Value, Value)>) -> Self {
        MapVal {
            pairs,
            index: RefCell::new(None),
        }
    }

    /// The ordered pair list (source of truth; see the type docs).
    pub fn pairs(&self) -> &Vec<(Value, Value)> {
        &self.pairs
    }

    /// Build the side-index from the current pairs and store it,
    /// recording Unsupported when any key is not indexable. Runs
    /// with no index borrow held (hashing a composite key may run
    /// equality checks); the result is stored afterwards. Pairs
    /// cannot change during the build (mutation needs exclusive
    /// access to a Value or the make_map_mut escape hatch, both of
    /// which discard/rebuild), and a reentrant build triggered from
    /// host equality code would store an equivalent index first.
    fn build_index(&self) {
        let mut index = MapIndex {
            first: HashMap::with_capacity(self.pairs.len()),
            extra: HashMap::new(),
        };
        for (pos, (key, _)) in self.pairs.iter().enumerate() {
            match value_equality_hash(key) {
                Some(hash) => index.insert_position(hash, pos),
                None => {
                    *self.index.borrow_mut() = Some(MapIndexState::Unsupported);
                    return;
                }
            }
        }
        *self.index.borrow_mut() = Some(MapIndexState::Ready(index));
    }

    fn ensure_index(&self) {
        if self.index.borrow().is_none() {
            self.build_index();
        }
    }

    /// Candidate positions for hash, or Unsupported when this
    /// map has a non-indexable key (caller falls back to linear).
    fn candidates(&self, hash: u64) -> MapCandidates {
        self.ensure_index();
        let state = self.index.borrow();
        match &*state {
            Some(MapIndexState::Ready(index)) => match index.first.get(&hash) {
                Some(&first) => {
                    MapCandidates::One(first, index.extra.get(&hash).cloned())
                }
                None => MapCandidates::Empty,
            },
            _ => MapCandidates::Unsupported,
        }
    }

    /// First position whose key satisfies matches, in pair order.
    /// hash is the search key hash (None when the search key is not
    /// indexable); matches is the exact first-match predicate of
    /// the linear scan (existing key on the left of ==, as in
    /// map_position), so hash collisions are skipped by real
    /// equality and duplicate keys resolve to the first entry
    /// exactly as before.
    fn position_with(
        &self,
        hash: Option<u64>,
        matches: impl FnMut(&Value) -> bool,
    ) -> Option<usize> {
        self.position_with_build(hash, true, matches)
    }

    /// position_with with an explicit build policy: with
    /// build=false a missing index stays missing (linear scan)
    /// instead of being built -- used when a COW mutation follows
    /// immediately, since the clone would drop a just-built index
    /// (and building on a shared payload would charge the
    /// allocation to a mutation that clones anyway; see
    /// cow_capacity_allocations).
    fn position_with_build(
        &self,
        hash: Option<u64>,
        build: bool,
        mut matches: impl FnMut(&Value) -> bool,
    ) -> Option<usize> {
        let hash = match hash {
            Some(hash) if self.pairs.len() > MAP_INDEX_THRESHOLD => hash,
            _ => {
                return self.pairs.iter().position(|(key, _)| matches(key));
            }
        };
        if !build && self.index.borrow().is_none() {
            return self.pairs.iter().position(|(key, _)| matches(key));
        }
        match self.candidates(hash) {
            MapCandidates::Empty => None,
            MapCandidates::Unsupported => {
                self.pairs.iter().position(|(key, _)| matches(key))
            }
            MapCandidates::One(first, extra) => {
                if matches(&self.pairs[first].0) {
                    return Some(first);
                }
                extra?.into_iter().find(|&pos| matches(&self.pairs[pos].0))
            }
        }
    }

    /// Insert-or-replace at a position already found by
    /// position_with (positions are unchanged by the COW copy that
    /// precedes this call). Replacement touches only the value: the
    /// first key object and its position -- and therefore the index
    /// -- stay. A genuine append maintains a Ready index, or
    /// demotes it to Unsupported when the new key is not indexable
    /// (a later indexable search could equal it in the
    /// existing-key-first direction even though its hash is None,
    /// e.g. asymmetric duplicate-key map keys). With no index yet,
    /// none is built here: the next indexed search builds lazily.
    /// The key is made lazily so a string-key replace allocates no
    /// key (as map_insert_str guarantees).
    fn insert_at(
        &mut self,
        pos: Option<usize>,
        key_hash: Option<u64>,
        make_key: impl FnOnce() -> Value,
        value: Value,
    ) {
        match pos {
            Some(pos) => {
                self.pairs[pos].1 = value;
            }
            None => {
                let pos = self.pairs.len();
                self.pairs.push((make_key(), value));
                match self.index.get_mut() {
                    Some(MapIndexState::Ready(index)) => match key_hash {
                        Some(hash) => index.insert_position(hash, pos),
                        None => {
                            *self.index.get_mut() = Some(MapIndexState::Unsupported);
                        }
                    },
                    _ => {}
                }
            }
        }
    }

    /// Remove the entry at pos and discard the index (later
    /// positions shift; the next indexed search rebuilds).
    fn remove_at(&mut self, pos: usize) -> Value {
        let (_, value) = self.pairs.remove(pos);
        *self.index.get_mut() = None;
        value
    }

    fn clear(&mut self) {
        self.pairs.clear();
        *self.index.get_mut() = None;
    }

    /// Discard the side-index (see the make_map_mut escape hatch).
    fn invalidate_index(&mut self) {
        *self.index.get_mut() = None;
    }
}

impl Deref for MapVal {
    type Target = Vec<(Value, Value)>;

    /// Read-only view of the ordered pairs, so existing pair-slice
    /// consumers (iter/len/get/as_slice on the Rc payload) keep
    /// working unchanged. There is deliberately no DerefMut:
    /// mutable access goes through the maintained mutators or the
    /// index-invalidating make_map_mut hatch in this module.
    fn deref(&self) -> &Self::Target {
        &self.pairs
    }
}

#[derive(Debug, Clone)]
pub enum Value {
    None,
    Bool(bool),
    Number(Number),
    Str(Rc<StrVal>),
    Bytes(Rc<Vec<u8>>),
    List(Rc<Vec<Value>>),
    /// Insertion-ordered map: pairs stay in first-insertion order, and that
    /// order is what `keys()`/`values()`/`items()` and iteration expose.
    /// (Replacing an existing key keeps its original position.)
    Map(Rc<MapVal>),
    VmFunction(Rc<VmFunctionVal>),
    NativeFunction(Rc<NativeFnVal>),
    Host(Rc<HostValue>),
    Builtin(String),
    /// Interned builtin reference used by compiled code (SPEC §13.4); compares
    /// equal to the corresponding owned `Builtin` name.
    BuiltinRef(&'static str),
    EnumType(Rc<EnumTypeVal>),
    EnumValue(Rc<EnumVal>),
    Module(Rc<ModuleVal>),
    RecordType(Rc<RecordTypeVal>),
    Record(Rc<RecordVal>),
    Error(Rc<ErrorVal>),
    /// std.cell shared box (SPEC 10.5): copies share the same cell.
    Cell(Rc<CellVal>),
    /// Cooperative task shared handle (SPEC 6.7): copies share the same task.
    Task(Rc<TaskVal>),
    /// Channel shared handle (SPEC 10.7): copies share the same channel.
    Channel(Rc<ChannelVal>),
}

/// Borrowed classification behind Value::type_name and type_name_value:
/// one match is the single source of the exact label strings, so the
/// borrowed view and the materialized type() result cannot diverge.
enum TypeName<'a> {
    /// One of the fifteen fixed labels (none, bool, number, string,
    /// bytes, list, map, function, host, cell, task, channel, module,
    /// error, type); eligible for the intern cache below.
    Static(&'static str),
    /// A record/enum declaration name borrowed from the descriptor Rc
    /// held by the value; unbounded, never interned.
    Dynamic(&'a str),
}

thread_local! {
    // Interned Value::Str payloads for the fixed static type labels.
    // Bounded by construction: interned_static_type_name is called
    // only with TypeName::Static payloads (the fifteen literals in
    // type_name_parts), so dynamic record/enum names are never
    // inserted and the map holds at most fifteen entries per thread.
    // Thread-local because the cached Rc<StrVal> payloads are not
    // Send and Value itself is Rc-based (not Send/Sync): a cached
    // clone is only ever produced and consumed on the thread that
    // built it, each thread lazily builds (and at thread exit drops)
    // its own copies, and thread_local! gives that lazy per-thread
    // initialization with no unsafe and no Sync bound.
    static STATIC_TYPE_NAME_STRINGS: RefCell<HashMap<&'static str, Rc<StrVal>>> =
        RefCell::new(HashMap::new());
}

thread_local! {
    // Bounded per-thread cache of single-character string payloads
    // for ASCII scalars (#146, adapted to Rc<StrVal> under #147):
    // one lazily built Rc<StrVal> per ASCII byte value 0x00..=0x7F
    // (each a 1-byte inline StrVal built once via
    // StrVal::from_borrowed), so at most 128 payloads are ever
    // retained per thread and the cache never grows beyond that no
    // matter how many distinct strings a thread processes --
    // retained memory is therefore bounded by construction, with
    // no eviction policy needed. Thread-local for the same reason
    // as STATIC_TYPE_NAME_STRINGS above: the cached Rc<StrVal>
    // payloads are not Send, Value itself is Rc-based, each thread
    // lazily builds (and at thread exit drops) its own copies, and
    // thread_local! gives that per-thread initialization with no
    // unsafe and no Sync bound. Non-ASCII scalars are never
    // inserted, so they cannot grow this cache.
    static ASCII_CHAR_STRINGS: RefCell<[Option<Rc<StrVal>>; 128]> =
        RefCell::new(std::array::from_fn(|_| None));
}

/// The interned Value::Str for a static type label: the first call for
/// a label builds its Rc<StrVal> payload, later calls clone that Rc
/// (a refcount bump, no allocation).
fn interned_static_type_name(label: &'static str) -> Value {
    let payload = STATIC_TYPE_NAME_STRINGS.with(|cache| {
        cache
            .borrow_mut()
            .entry(label)
            .or_insert_with(|| Rc::new(StrVal::from_borrowed(label)))
            .clone()
    });
    Value::Str(payload)
}

/// Upper bound on the spare slots a COW clone carries (#96).
///
/// The bound caps the retained-capacity waste a clone can leave
/// behind (capacity above length is otherwise unobservable: no
/// language operation exposes it, only allocation/retained-byte
/// accounting does). 64 slots retain at most 64 spare elements --
/// 1,536 bytes for a list (24-byte `Value` elements), 3,072 bytes
/// for a map (48-byte pairs), 64 bytes for bytes -- per cloned
/// container, while still covering the append bursts that follow a
/// typical shared mutation of a small-to-medium container.
const COW_SPARE_CAP: usize = 64;

/// Spare slots allocated beyond `len` when a shared container is
/// cloned for mutation (#96): `clamp(len / 2, 1, COW_SPARE_CAP)` for
/// non-empty containers, and 0 for an empty one. The `len / 2`
/// growth amortizes a burst of appends on the copy (the first
/// appends after the clone need no realloc, and Vec's own doubling
/// takes over afterwards); the minimum of 1 guarantees a single
/// append/insert after cloning a 1-element container does not
/// immediately reallocate. An empty shared clone stays exact: it
/// allocates no buffer at all, and the following push grows from
/// empty by Vec's normal amortized policy -- reserving one slot
/// there would trade the push allocation for an equal clone
/// allocation and churn retained capacity on every empty clone.
fn cow_spare_capacity(len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (len / 2).clamp(1, COW_SPARE_CAP)
    }
}

/// Custom `Rc::make_mut` for the growable containers (#96): a
/// uniquely owned `Rc` (no other strong or weak pointers, exactly
/// `Rc::get_mut`'s condition) is returned untouched; otherwise the
/// elements are cloned into a fresh `Vec` with `spare` extra slots,
/// the `Rc` is repointed at it, and the fresh allocation (strong
/// count 1, no weaks) is returned. The source buffer is cloned
/// fully before the `Rc` is replaced, so existing aliases keep
/// observing the untouched original -- identical COW isolation to
/// `Rc::make_mut`, whose `Clone`-based copy cannot reserve the
/// spare capacity.
fn cow_make_mut<T: Clone>(rc: &mut Rc<Vec<T>>, spare: usize) -> &mut Vec<T> {
    // `strong_count == 1 && weak_count == 0` is exactly the condition
    // under which `Rc::get_mut` returns `Some` (it fails when any
    // other strong OR weak pointer exists); testing the counts first
    // keeps the clone branch free of the `get_mut` borrow.
    if Rc::strong_count(rc) == 1 && Rc::weak_count(rc) == 0 {
        return Rc::get_mut(rc).expect("strong=1 and weak=0 means uniquely owned");
    }
    let capacity = rc
        .len()
        .checked_add(spare)
        .expect("capacity overflow");
    let mut cloned = Vec::with_capacity(capacity);
    cloned.extend_from_slice(rc);
    *rc = Rc::new(cloned);
    Rc::get_mut(rc).expect("a freshly allocated Rc is uniquely owned")
}


/// COW-unique access to a map payload with the same spare-capacity
/// clone policy as cow_make_mut (#96), except the result is the
/// MapVal itself: a shared payload is cloned into a fresh MapVal
/// (pairs cloned with len+spare capacity, side-index dropped -- the
/// clone rebuilds lazily), while a uniquely owned payload is
/// returned with its side-index state intact. Callers that hand the
/// pairs out as a raw mutable Vec must invalidate the index
/// themselves (make_map_mut_reserve does); maintained mutators keep
/// or update it via MapVal methods.
fn cow_make_map_unique(rc: &mut Rc<MapVal>, spare: usize) -> &mut MapVal {
    if Rc::strong_count(rc) == 1 && Rc::weak_count(rc) == 0 {
        return Rc::get_mut(rc).expect("strong=1 and weak=0 means uniquely owned");
    }
    let capacity = rc
        .pairs
        .len()
        .checked_add(spare)
        .expect("capacity overflow");
    let mut cloned = Vec::with_capacity(capacity);
    cloned.extend_from_slice(&rc.pairs);
    *rc = Rc::new(MapVal {
        pairs: cloned,
        index: RefCell::new(None),
    });
    Rc::get_mut(rc).expect("a freshly allocated Rc is uniquely owned")
}

impl Value {
    pub fn number(n: Number) -> Value { Value::Number(n) }
    pub fn int(n: i64) -> Value { Value::Number(Number::Int(n)) }
    pub fn float(n: f64) -> Value { Value::Number(Number::Float(n)) }
    /// String value from a borrowed slice (#91, #147): short slices
    /// (<= 16 bytes, the common case) cost exactly one allocation
    /// (the `Rc<StrVal>` box with its bytes inline, as under
    /// `Rc<str>`); longer slices cost two (a heap `String` copy plus
    /// the box) -- the measured trade-off for carrying cached
    /// `is_ascii`/char-count metadata in the payload. `is_ascii` is
    /// computed once here so later indexing/length are O(1).
    pub fn str(s: &str) -> Value { Value::Str(Rc::new(StrVal::from_borrowed(s))) }
    /// String value from an already-owned `String` (#91, #147): the
    /// caller's buffer (already built, e.g. `format!`/`to_lowercase`)
    /// plus the `Rc<StrVal>` box -- two allocations in total when the
    /// buffer is built in the measured window, exactly as under
    /// `Rc<str>`, with no extra copy for long strings (the buffer
    /// moves into the payload) and no shrink realloc. Short buffers
    /// are copied inline into the box and then freed.
    pub fn str_owned(s: String) -> Value { Value::Str(Rc::new(StrVal::from_owned(s))) }
    /// Single-character string value for `ch` (#146, on the #147
    /// payload). ASCII chars (0x00..=0x7F) return a clone of the
    /// bounded thread-local cached Rc<StrVal> for that byte (built
    /// once per thread on first use via the inline
    /// StrVal::from_borrowed path), so repeated indexing/iteration
    /// over the same ASCII characters allocates nothing per
    /// character. Non-ASCII scalars are not cached (they cannot
    /// grow the bounded cache) and fall back to a fresh Value::str,
    /// exactly one (inline, <= 4-byte) Rc<StrVal> box per char as
    /// `Value::str` would. Either way the result is an ordinary
    /// immutable `Value::Str` holding exactly the one scalar `ch`,
    /// so equality, hashing, repr and transfer snapshots (all
    /// content-based) are unchanged.
    pub fn char_str(ch: char) -> Value {
        if ch.is_ascii() {
            // `is_ascii` guarantees the code point is 0x00..=0x7F, so
            // the cast is a valid index into the 128-entry cache.
            let payload = ASCII_CHAR_STRINGS.with(|cache| {
                let mut cache = cache.borrow_mut();
                let slot = &mut cache[ch as usize];
                if slot.is_none() {
                    // Building the entry allocates the one inline
                    // Rc<StrVal> box while the cache is borrowed;
                    // allocation cannot re-enter this cache, so the
                    // borrow stays sound.
                    let mut buf = [0u8; 4];
                    *slot = Some(Rc::new(StrVal::from_borrowed(ch.encode_utf8(&mut buf))));
                }
                slot.as_ref().expect("ASCII char cache slot just filled").clone()
            });
            Value::Str(payload)
        } else {
            let mut buf = [0u8; 4];
            Value::str(ch.encode_utf8(&mut buf))
        }
    }
    pub fn bytes(data: Vec<u8>) -> Value { Value::Bytes(Rc::new(data)) }
    pub fn error(kind: impl Into<String>, message: impl Into<String>) -> Value {
        Value::Error(Rc::new(ErrorVal { kind: kind.into(), message: message.into() }))
    }
    pub fn cell(initial: Value) -> Value { Value::Cell(Rc::new(CellVal::new(initial))) }
    /// New task shared handle with the given opaque runtime id (SPEC 6.7).
    /// Identity is the allocation, not `id`.
    pub fn task(id: u64) -> Value { Value::Task(Rc::new(TaskVal::new(id))) }
    /// New channel shared handle with the given opaque runtime id (SPEC 10.7).
    /// Identity is the shared-core allocation, not `id`.
    pub fn channel(id: u64) -> Value { Value::Channel(Rc::new(ChannelVal::new(id))) }
    /// New channel value with an exact capacity (0 = rendezvous) and a
    /// fresh shared identity (SPEC 10.7).
    pub fn channel_with_capacity(id: u64, capacity: usize) -> Value { Value::Channel(Rc::new(ChannelVal::new_with_capacity(id, capacity))) }
    /// Channel handle to an existing shared channel core (SPEC 10.7
    /// transfer materialization): the result compares equal to every other
    /// handle wrapping the same `Arc<ChannelShared>`, even though each
    /// materialization gets its own local `Rc` wrapper.
    pub fn channel_with_shared(shared: Arc<ChannelShared>) -> Value {
        Value::Channel(Rc::new(ChannelVal::from_shared(shared)))
    }
    /// Strong shared-handle reference to this value's channel core, for
    /// transfer snapshots and the channel runtime/graph collector.
    /// `None` unless this value is a channel.
    pub fn as_channel_shared(&self) -> Option<Arc<ChannelShared>> {
        match self {
            Value::Channel(ch) => Some(ch.shared_handle()),
            _ => None,
        }
    }
    pub fn list(items: Vec<Value>) -> Value { Value::List(Rc::new(items)) }
    /// Checked map construction (SPEC 4.8/10.6): rejects keys that are or
    /// contain NaN and folds duplicate equal keys (first position, last value;
    /// the first key object is retained, exactly as `map_insert` leaves it).
    /// The only public map constructor; never panics.
    ///
    /// Small inputs, and inputs with any non-indexable key (see
    /// `value_equality_hash`: host values, duplicate-key inner maps, ...),
    /// use the original linear fold (`map_checked_linear`). Large
    /// all-indexable inputs use one temporary hash index
    /// (`map_fold_indexed`), which makes construction expected-linear
    /// instead of the former O(N^2) scan-per-insert while producing
    /// byte-identical pair lists.
    ///
    /// Every path folds in place on the owned input Vec (#84): no
    /// second pair-buffer Vec is allocated on any path (linear,
    /// indexed, or indexed-to-linear fallback), so construction costs
    /// the caller's buffer plus, for large inputs, the indexed fold's
    /// temporary hash index, plus the `Rc` box. The input buffer's
    /// capacity is retained after duplicate compaction (no
    /// `shrink_to_fit` realloc); see `map_checked_linear`.
    pub fn map(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
        if pairs.len() <= MAP_CONSTRUCTION_LINEAR_THRESHOLD {
            return map_checked_linear(pairs);
        }
        // NaN validation first, in input order: the first bad key wins,
        // with the same kind and message as the linear fold. (This is the
        // only error construction can return and it carries no position,
        // so validating up front cannot change the observable error.)
        // The indexed fold is only entered for NaN-free keys; the linear
        // fallback re-checks standalone.
        for (key, _) in &pairs {
            if contains_nan(key) {
                return Err(HostError::value(NAN_MAP_KEY_MESSAGE));
            }
        }
        match map_fold_indexed(pairs) {
            Ok(built) => Ok(Value::Map(Rc::new(MapVal::new(built)))),
            Err(pairs) => map_checked_linear(pairs),
        }
    }

    fn type_name_parts(&self) -> TypeName<'_> {
        match self {
            Value::None => TypeName::Static("none"),
            Value::Bool(_) => TypeName::Static("bool"),
            Value::Number(_) => TypeName::Static("number"),
            Value::Str(_) => TypeName::Static("string"),
            Value::Bytes(_) => TypeName::Static("bytes"),
            Value::List(_) => TypeName::Static("list"),
            Value::Map(_) => TypeName::Static("map"),
            Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_) => TypeName::Static("function"),
            Value::Host(_) => TypeName::Static("host"),
            Value::Cell(_) => TypeName::Static("cell"),
            Value::Task(_) => TypeName::Static("task"),
            Value::Channel(_) => TypeName::Static("channel"),
            Value::Module(_) => TypeName::Static("module"),
            Value::Error(_) => TypeName::Static("error"),
            Value::EnumType(_) | Value::RecordType(_) => TypeName::Static("type"),
            Value::EnumValue(v) => TypeName::Dynamic(v.enum_type().name()),
            Value::Record(rec) => TypeName::Dynamic(rec.typ.name()),
        }
    }

    /// Borrowed type name (#89): static labels are &'static str;
    /// enum/record names borrow the declaration name from the
    /// descriptor Rc held by self, so no allocation is made.
    /// Callers that format immediately can use the &str directly;
    /// callers that store the name must copy it (to_owned()).
    pub fn type_name(&self) -> &str {
        match self.type_name_parts() {
            TypeName::Static(label) => label,
            TypeName::Dynamic(name) => name,
        }
    }

    /// The type() builtin result for this value (#89): static labels
    /// return a clone of the interned Value::Str (no allocation after
    /// the per-label warm-up); dynamic enum/record names allocate only
    /// the result string (the single Rc<str> box from the borrowed
    /// name slice), with no temporary type-name String.
    pub fn type_name_value(&self) -> Value {
        match self.type_name_parts() {
            TypeName::Static(label) => interned_static_type_name(label),
            TypeName::Dynamic(name) => Value::str(name),
        }
    }

    /// Declaration-order index of a record field, if this is a record declaring it.
    pub fn record_field_position(&self, name: &str) -> Option<usize> {
        match self {
            Value::Record(rec) => rec.typ.field_position(name),
            _ => None,
        }
    }

    pub fn make_record_mut(&mut self) -> Result<&mut RecordVal, String> {
        match self {
            Value::Record(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected record, got {}", other.type_name())),
        }
    }

    /// Deep NaN scan for map-key validation (SPEC 4.8): delegates to
    /// the free contains_nan below, which covers records as well.
    pub fn contains_nan(&self) -> bool { contains_nan(self) }
    /// Only `false` and `none` are falsy (Lua-like); `0`, `""`, `[]` are truthy.
    pub fn truthy(&self) -> bool {
        !matches!(self, Value::None | Value::Bool(false))
    }

    pub fn list_items(&self) -> Result<&Vec<Value>, String> {
        match self { Value::List(v) => Ok(v), other => Err(format!("expected list, got {}", other.type_name())) }
    }
    pub fn map_pairs(&self) -> Result<&Vec<(Value, Value)>, String> {
        match self { Value::Map(v) => Ok(&v.pairs), other => Err(format!("expected map, got {}", other.type_name())) }
    }
    pub fn bytes_items(&self) -> Result<&Vec<u8>, String> {
        match self { Value::Bytes(v) => Ok(v), other => Err(format!("expected bytes, got {}", other.type_name())) }
    }

    /// Copy-on-write access to a list (#96): when the `Rc` is shared the
    /// vector is cloned into a buffer with spare capacity (see
    /// `cow_spare_capacity`) instead of `Vec::clone`'s exact-length
    /// capacity, so the append/insert that typically follows the clone
    /// does not immediately reallocate and copy the whole vector a
    /// second time. When the `Rc` is uniquely owned the existing
    /// buffer is returned as-is with its retained capacity.
    pub fn make_list_mut(&mut self) -> Result<&mut Vec<Value>, String> {
        self.make_list_mut_reserve(0)
    }
    /// Copy-on-write list access guaranteeing at least `extra` spare
    /// slots after a shared clone (#96): the clone capacity is
    /// `len + max(cow_spare_capacity(len), extra)`, so growth callers
    /// (append/insert `extra = 1`, extend `extra = source.len()`) never
    /// reallocate on the immediately following growth. A uniquely owned
    /// list is returned untouched, as in `make_list_mut`.
    pub fn make_list_mut_reserve(&mut self, extra: usize) -> Result<&mut Vec<Value>, String> {
        match self {
            Value::List(rc) => Ok(cow_make_mut(rc, cow_spare_capacity(rc.len()).max(extra))),
            other => Err(format!("expected list, got {}", other.type_name())),
        }
    }
    /// Copy-on-write access to bytes (#96): spare-capacity clone iff
    /// shared, untouched buffer iff unique; see `make_list_mut`.
    pub fn make_bytes_mut(&mut self) -> Result<&mut Vec<u8>, String> {
        self.make_bytes_mut_reserve(0)
    }
    /// Copy-on-write bytes access guaranteeing at least `extra` spare
    /// slots after a shared clone (#96); see `make_list_mut_reserve`.
    pub fn make_bytes_mut_reserve(&mut self, extra: usize) -> Result<&mut Vec<u8>, String> {
        match self {
            Value::Bytes(rc) => Ok(cow_make_mut(rc, cow_spare_capacity(rc.len()).max(extra))),
            other => Err(format!("expected bytes, got {}", other.type_name())),
        }
    }
    /// Copy-on-write access to a map (#96): spare-capacity clone iff
    /// shared, untouched buffer iff unique; see `make_list_mut`. The
    /// spare slot makes the common insert-a-new-key-after-COW pattern
    /// realloc-free; replacing an existing key needs none of it.
    pub fn make_map_mut(&mut self) -> Result<&mut Vec<(Value, Value)>, String> {
        self.make_map_mut_reserve(0)
    }
    /// Copy-on-write map access guaranteeing at least `extra` spare
    /// slots after a shared clone (#96); see `make_list_mut_reserve`.
    pub fn make_map_mut_reserve(&mut self, extra: usize) -> Result<&mut Vec<(Value, Value)>, String> {
        match self {
            Value::Map(rc) => {
                let map = cow_make_map_unique(rc, cow_spare_capacity(rc.pairs.len()).max(extra));
                // Raw-Vec escape hatch (#148): the caller may push,
                // remove, clear or assign through this slice with no
                // index bookkeeping, so any side-index is discarded
                // up front and rebuilt lazily by the next indexed
                // search. A shared original keeps its index (the
                // clone starts with none).
                map.invalidate_index();
                Ok(&mut map.pairs)
            }
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }


    /// First-entry map lookup (#148): the indexed analogue of the
    /// free map_get over map_pairs -- returns the first entry whose
    /// key equals `key` (existing key on the left of ==), expected
    /// O(1) for a large indexable map, and the identical linear scan
    /// for small maps, non-indexable search keys, and maps containing
    /// a non-indexable key. None for a non-map value, as with
    /// record_field_position.
    pub fn map_get(&self, key: &Value) -> Option<&Value> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    value_equality_hash(key)
                } else {
                    None
                };
                let pos = rc.position_with(hash, |existing| existing == key)?;
                Some(&rc.pairs[pos].1)
            }
            _ => None,
        }
    }

    /// First-entry map position: see map_get. Used by place
    /// descent (descend_mut) to resolve a segment before COW, so the
    /// position is the indexed one and stays valid across the clone.
    pub fn map_position(&self, key: &Value) -> Option<usize> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    value_equality_hash(key)
                } else {
                    None
                };
                rc.position_with(hash, |existing| existing == key)
            }
            _ => None,
        }
    }


    /// Position search preceding a COW mutation (place descent in
    /// the executor): uses an already-built Ready index if one is
    /// present, otherwise the linear scan -- it never builds an
    /// index, because the make_map_mut that follows discards the
    /// index anyway (building would allocate only to throw away).
    /// The result is identical to map_position; only the index
    /// side effect (and its allocation) differs.
    pub fn map_position_for_mutation(&self, key: &Value) -> Option<usize> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    value_equality_hash(key)
                } else {
                    None
                };
                rc.position_with_build(hash, false, |existing| existing == key)
            }
            _ => None,
        }
    }

    /// Borrowed-string-key variant of map_position_for_mutation.
    pub fn map_position_str_for_mutation(&self, key: &str) -> Option<usize> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    Some(str_equality_hash(key))
                } else {
                    None
                };
                rc.position_with_build(hash, false, |existing| {
                    matches!(existing, Value::Str(s) if s.eq_str(key))
                })
            }
            _ => None,
        }
    }

    /// Borrowed string-key lookup: see map_get_str (free fn) for the
    /// semantics; the hash is computed from the borrowed slice, so a
    /// large-map dot read allocates no temporary string key.
    pub fn map_get_str(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    Some(str_equality_hash(key))
                } else {
                    None
                };
                let pos = rc.position_with(hash, |existing| {
                    matches!(existing, Value::Str(s) if s.eq_str(key))
                })?;
                Some(&rc.pairs[pos].1)
            }
            _ => None,
        }
    }

    /// Borrowed string-key position: see map_get_str.
    pub fn map_position_str(&self, key: &str) -> Option<usize> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    Some(str_equality_hash(key))
                } else {
                    None
                };
                rc.position_with(hash, |existing| {
                    matches!(existing, Value::Str(s) if s.eq_str(key))
                })
            }
            _ => None,
        }
    }

    /// Maintained insert-or-replace (#148): the Value analogue of the
    /// free map_insert over map_pairs (first equal key keeps its
    /// position and key object; only its value is replaced), through
    /// the COW-unique payload so aliases are isolated. A Ready
    /// side-index is maintained across an append; after a COW clone
    /// the fresh payload simply rebuilds lazily. Err (type name)
    /// when self is not a map, matching make_map_mut*.
    pub fn map_insert(&mut self, key: Value, value: Value) -> Result<(), String> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    value_equality_hash(&key)
                } else {
                    None
                };
                // Build a missing index only on a uniquely owned
                // payload (insert_at maintains it); on a shared one
                // the COW clone would drop it, so search linearly
                // (or reuse an existing index) instead.
                let pos = rc.position_with_build(hash, Rc::strong_count(rc) == 1, |existing| {
                    existing == &key
                });
                let spare = cow_spare_capacity(rc.pairs.len()).max(1);
                cow_make_map_unique(rc, spare).insert_at(pos, hash, || key, value);
                Ok(())
            }
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }

    /// Maintained borrowed-string-key insert-or-replace: see
    /// map_insert_str (free fn); allocates a string key only when
    /// appending a genuinely new key.
    pub fn map_insert_str(&mut self, key: &str, value: Value) -> Result<(), String> {
        match self {
            Value::Map(rc) => {
                let hash = if rc.pairs.len() > MAP_INDEX_THRESHOLD {
                    Some(str_equality_hash(key))
                } else {
                    None
                };
                let pos = rc.position_with_build(hash, Rc::strong_count(rc) == 1, |existing| {
                    matches!(existing, Value::Str(s) if s.eq_str(key))
                });
                let spare = cow_spare_capacity(rc.pairs.len()).max(1);
                cow_make_map_unique(rc, spare).insert_at(pos, hash, || Value::str(key), value);
                Ok(())
            }
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }

    /// Maintained removal by key (#148; the map pop/remove methods):
    /// removes the first equal entry and returns its value, COWing a
    /// shared payload first. The side-index is discarded (later
    /// positions shift). Ok(None) when the key is absent -- in which
    /// case no COW clone is made, unlike the former
    /// make_map_mut-first sequence (unobservable: values are equal).
    pub fn map_remove(&mut self, key: &Value) -> Result<Option<Value>, String> {
        // Removal discards the index, so never build one here.
        let pos = self.map_position_for_mutation(key);
        match self {
            Value::Map(rc) => match pos {
                Some(pos) => {
                    let spare = cow_spare_capacity(rc.pairs.len());
                    Ok(Some(cow_make_map_unique(rc, spare).remove_at(pos)))
                }
                None => Ok(None),
            },
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }

    /// Maintained clear (#148): empties the map through its
    /// COW-unique payload and discards the side-index.
    pub fn map_clear(&mut self) -> Result<(), String> {
        match self {
            Value::Map(rc) => {
                let spare = cow_spare_capacity(rc.pairs.len());
                cow_make_map_unique(rc, spare).clear();
                Ok(())
            }
            other => Err(format!("expected map, got {}", other.type_name())),
        }
    }

    /// Nested (repr) rendering used inside containers and by the REPL: strings are quoted.
    /// Single pass through write_repr into one String: each output byte is
    /// written exactly once, however deeply the value is nested.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        // Writing to a String is infallible.
        let _ = write_repr(self, &mut out);
        out
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::None => write!(f, "none"),
            Value::Bool(b) => write!(f, "{}", b),
            Value::Number(n) => write_number(f, *n),
            Value::Str(s) => write!(f, "{}", &**s),
            Value::Bytes(data) => write_bytes_repr(data, f),
            Value::List(_) | Value::Map(_) | Value::Record(_) => write_repr(self, f),
            Value::RecordType(typ) => write!(f, "<record {}>", typ.name),
            Value::VmFunction(func) => match &func.name {
                Some(name) => write!(f, "<fn {}>", name),
                None => write!(f, "<function>"),
            },
            Value::NativeFunction(nf) => write!(f, "{}", nf.display()),
            Value::Host(h) => write!(f, "{}", h.display_string()),
            Value::Builtin(name) => write!(f, "<builtin {}>", name),
            Value::BuiltinRef(name) => write!(f, "<builtin {}>", name),
            Value::EnumType(d) => write!(f, "<enum {}>", d.name),
            Value::EnumValue(v) => write_enum_repr(v, f),
            Value::Module(m) => write!(f, "<module {}>", m.display),
            Value::Cell(_) => write!(f, "<cell>"),
            Value::Task(_) => write!(f, "<task>"),
            Value::Channel(_) => write!(f, "<channel>"),
            Value::Error(payload) => write!(f, "{}", payload.message),
        }
    }
}

/// One unit of pending repr output on the explicit worklist used by
/// `write_repr`/`write_enum_repr`: a value (or enum) still to expand,
/// or literal text (a separator, bracket, or field name) to emit in
/// member order. Pending work sits on an explicit worklist (inline,
/// spilling to the heap when deep; see `ReprWorklist`), so the call
/// stack does not grow with nesting depth.
#[derive(Clone, Copy)]
enum ReprTask<'a> {
    Value(&'a Value),
    Enum(&'a EnumVal),
    Text(&'a str),
}

/// Bounded inline stack for repr worklists (#90): shallow containers
/// (the overwhelmingly common case) render with no heap allocation at
/// all, so `string(container)`/f-string container interpolations cost
/// only their output buffer. Once more than the inline capacity of
/// tasks is pending, the inline segment spills into a heap Vec and the
/// stack continues there, preserving the exact LIFO task order and the
/// unbounded depth of the former heap-only worklist.
const REPR_INLINE_CAPACITY: usize = 16;

struct ReprWorklist<'a> {
    inline: [Option<ReprTask<'a>>; REPR_INLINE_CAPACITY],
    inline_len: usize,
    heap: Vec<ReprTask<'a>>,
}

impl<'a> ReprWorklist<'a> {
    fn new(first: ReprTask<'a>) -> Self {
        let mut inline = [None; REPR_INLINE_CAPACITY];
        inline[0] = Some(first);
        ReprWorklist { inline, inline_len: 1, heap: Vec::new() }
    }

    fn push(&mut self, task: ReprTask<'a>) {
        if !self.heap.is_empty() {
            self.heap.push(task);
        } else if self.inline_len < REPR_INLINE_CAPACITY {
            self.inline[self.inline_len] = Some(task);
            self.inline_len += 1;
        } else {
            // Spill: the whole inline segment becomes the bottom of the
            // heap segment; later pushes/pops operate on the heap while
            // it is non-empty, which is exactly the former stack order.
            for slot in self.inline[..self.inline_len].iter_mut() {
                self.heap.push(slot.take().expect("inline slot below len"));
            }
            self.inline_len = 0;
            self.heap.push(task);
        }
    }

    fn pop(&mut self) -> Option<ReprTask<'a>> {
        if let Some(task) = self.heap.pop() {
            Some(task)
        } else if self.inline_len > 0 {
            self.inline_len -= 1;
            self.inline[self.inline_len].take()
        } else {
            None
        }
    }
}

/// Drive a repr worklist into a sink, emitting each output byte
/// exactly once and never materializing a child String. Containers
/// write their opening punctuation (and any field-name prefix)
/// immediately, then push their remaining members, separators, and
/// closing punctuation in reverse so the stack pops them in output
/// order. A sink error (for example a capped sink that stops early)
/// aborts the walk through the `?` propagation below, abandoning the
/// unemitted worklist.
fn write_repr_tasks<W: fmt::Write>(first: ReprTask<'_>, out: &mut W) -> fmt::Result {
    let mut work = ReprWorklist::new(first);
    while let Some(task) = work.pop() {
        match task {
            ReprTask::Text(text) => out.write_str(text)?,
            ReprTask::Enum(ev) => {
                let field_count = ev.field_count();
                if field_count == 0 {
                    write!(out, "{}.{}", ev.enum_type().name(), ev.variant())?;
                } else {
                    write!(out, "{}.{} {{ ", ev.enum_type().name(), ev.variant())?;
                    work.push(ReprTask::Text(" }"));
                    for i in (0..field_count).rev() {
                        let (name, v) = ev.field_at(i).expect("field_count bounds field_at");
                        work.push(ReprTask::Value(v));
                        work.push(ReprTask::Text(": "));
                        work.push(ReprTask::Text(name));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
            }
            ReprTask::Value(value) => match value {
                Value::Str(s) => write!(out, "{:?}", &**s)?,
                Value::Bytes(data) => write_bytes_repr(data, out)?,
                Value::List(items) => {
                    out.write_str("[")?;
                    work.push(ReprTask::Text("]"));
                    for (i, item) in items.iter().enumerate().rev() {
                        work.push(ReprTask::Value(item));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
                Value::Map(pairs) => {
                    out.write_str("{")?;
                    work.push(ReprTask::Text("}"));
                    for (i, (k, v)) in pairs.iter().enumerate().rev() {
                        work.push(ReprTask::Value(v));
                        work.push(ReprTask::Text(": "));
                        work.push(ReprTask::Value(k));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
                Value::EnumValue(v) => work.push(ReprTask::Enum(v)),
                Value::Record(rec) => {
                    if rec.fields.is_empty() {
                        write!(out, "{} {{}}", rec.typ.name())?;
                    } else {
                        write!(out, "{} {{ ", rec.typ.name())?;
                        work.push(ReprTask::Text(" }"));
                        // Declaration order over the zip of declared field
                        // names with stored values, as the former join did:
                        // zipped length is the shorter of the two.
                        let zipped = rec.typ.fields().len().min(rec.fields.len());
                        for i in (0..zipped).rev() {
                            work.push(ReprTask::Value(&rec.fields[i]));
                            work.push(ReprTask::Text(": "));
                            work.push(ReprTask::Text(&rec.typ.fields()[i]));
                            if i > 0 {
                                work.push(ReprTask::Text(", "));
                            }
                        }
                    }
                }
                Value::Error(payload) => write!(out, "error({:?}, {:?})", payload.kind, payload.message)?,
                // Cells are atomic: never descend into the interior (SPEC 4.7/10.5).
                Value::Cell(_) => out.write_str("<cell>")?,
                // Tasks/channels are atomic: never descend into state/queues (SPEC 4.7).
                Value::Task(_) => out.write_str("<task>")?,
                Value::Channel(_) => out.write_str("<channel>")?,
                other => write!(out, "{}", other)?,
            },
        }
    }
    Ok(())
}

/// Write the nested (repr) form of a value directly into a sink
/// (#64): leaf values are formatted in place and containers expand
/// onto an explicit worklist feeding the same sink, so no per-level
/// child Strings are built or joined, total work is linear in the
/// output size, and the call stack does not grow with nesting depth
/// (dropping a deeply nested `Value` itself remains recursive in the
/// value representation, unchanged by this rendering). Output is
/// byte-for-byte the former `Value::repr`: strings quoted and
/// escaped exactly as `{:?}`, separators ", " / ": ", record and
/// enum fields in declaration order, error payloads as
/// `error(kind, message)` with `{:?}` quoting, and cells, tasks, and
/// channels atomic (never descended into, SPEC 4.7/10.5). Leaf values
/// without a container form render through `Display`, exactly as the
/// former catch-all arm (`other => format!("{}", other)`) did.
pub fn write_repr<W: fmt::Write>(value: &Value, out: &mut W) -> fmt::Result {
    write_repr_tasks(ReprTask::Value(value), out)
}

/// Write an enum value's display/repr form directly into a sink (see
/// `write_repr`): `Name.Variant` for a zero-field variant, else
/// `Name.Variant { field: repr, ... }` in declaration order, with no
/// per-field intermediate Strings. Byte-for-byte `EnumVal::render`.
pub fn write_enum_repr<W: fmt::Write>(value: &EnumVal, out: &mut W) -> fmt::Result {
    write_repr_tasks(ReprTask::Enum(value), out)
}

/// Write bytes display/repr text (SPEC 4.7) directly into a sink:
/// `b"..."` with `\n`/`\r`/`\t`/`\\`/`\"` escapes, printable ASCII
/// (0x20..=0x7E) verbatim, everything else as `\xNN` (lowercase hex).
/// Byte-for-byte `bytes_repr`.
pub fn write_bytes_repr<W: fmt::Write>(data: &[u8], out: &mut W) -> fmt::Result {
    out.write_str("b\"")?;
    for &b in data {
        match b {
            b'\n' => out.write_str("\\n")?,
            b'\r' => out.write_str("\\r")?,
            b'\t' => out.write_str("\\t")?,
            92 => out.write_str("\\\\")?,
            b'"' => out.write_str("\\\"")?,
            0x20..=0x7E => write!(out, "{}", b as char)?,
            _ => write!(out, "\\x{:02x}", b)?,
        }
    }
    out.write_str("\"")
}

/// Bytes display/repr text (SPEC 4.7): both forms are identical.
pub fn bytes_repr(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() + 3);
    // Writing to a String is infallible.
    let _ = write_bytes_repr(data, &mut out);
    out
}

/// Map sizes at or below this keep the original linear `map_get` scan:
/// at most 256 key comparisons, cheaper than hashing every key on both
/// sides and sorting an index. Larger maps use `maps_equal_indexed`
/// (falling back to the same linear scan when a key is not indexable).
const MAP_EQ_LINEAR_THRESHOLD: usize = 16;

/// Like `MAP_EQ_LINEAR_THRESHOLD`, but for construction: `Value::map`
/// keeps the original linear checked fold at or below this many pairs
/// (cheaper than building a temporary hash index for tiny maps) and
/// uses the indexed fold above it when every key is indexable.
const MAP_CONSTRUCTION_LINEAR_THRESHOLD: usize = 16;

/// Like the thresholds above, but for the lookup side-index
/// (#148): maps with at most this many pairs always use the linear
/// scan (cheaper than hashing, and no index allocation is retained
/// for the small maps that dominate most programs); above it, the
/// first indexed search builds a hash side-index (see MapVal).
const MAP_INDEX_THRESHOLD: usize = 16;

fn eq_hash_add(seed: &mut u64, word: u64) {
    // boost::hash_combine-style mixing of one word into the seed.
    *seed ^= word
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(*seed << 6)
        .wrapping_add(*seed >> 2);
}

fn eq_hash_finish(mut seed: u64) -> u64 {
    // MurmurHash3 fmix64 finalizer: spreads sequential seeds (small
    // integer keys, raw pointers) across the full u64 range so distinct
    // keys do not pile into one index bucket.
    seed ^= seed >> 33;
    seed = seed.wrapping_mul(0xff51_afd7_ed55_8ccd);
    seed ^= seed >> 33;
    seed = seed.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    seed ^= seed >> 33;
    seed
}

fn eq_hash_bytes(bytes: &[u8]) -> u64 {
    // FNV-1a over the content, length folded in by the caller-visible mix.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// String-content equality hash: the Str arm of
/// value_equality_hash factored out so borrowed-&str map searches
/// (dot access, map_insert_str) hash identically without allocating
/// a temporary Rc<str> key.
fn str_equality_hash(key: &str) -> u64 {
    str_bytes_equality_hash(key.as_bytes())
}

fn str_bytes_equality_hash(bytes: &[u8]) -> u64 {
    const TAG_STR: u64 = 0x04;
    let mut seed = TAG_STR;
    eq_hash_add(&mut seed, eq_hash_bytes(bytes));
    eq_hash_finish(seed)
}

fn number_equality_hash(number: Number) -> Option<u64> {
    // Canonical numeric hash compatible with `numbers_eq`: an integral
    // float in i64 range (including -0.0, which converts to 0) hashes
    // exactly like the equal `Int`; every other non-NaN float hashes by
    // its bits, and equal floats (`a == b` on f64, -0.0/0.0 already
    // handled above) have identical bits. NaN is unequal to everything,
    // including itself, so it is not indexable.
    const TAG_INT: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    const TAG_FLOAT: u64 = 0x27_22_0a_95_51_7c_c1_b7;
    match number {
        Number::Int(i) => {
            let mut seed = TAG_INT;
            eq_hash_add(&mut seed, i as u64);
            Some(eq_hash_finish(seed))
        }
        Number::Float(f) => {
            if f.is_nan() {
                None
            } else if let Some(i) = float_to_i64(f) {
                let mut seed = TAG_INT;
                eq_hash_add(&mut seed, i as u64);
                Some(eq_hash_finish(seed))
            } else {
                let mut seed = TAG_FLOAT;
                eq_hash_add(&mut seed, f.to_bits());
                Some(eq_hash_finish(seed))
            }
        }
    }
}

/// Hash compatible with `Value` equality, or `None` when no such hash is
/// provable for this value. Contract for `Some`: whenever two values
/// compare equal under `PartialEq` *in either direction*, their hashes
/// are equal. Callers still verify candidates with the real `==`, so
/// hash collisions (including deliberate int/float canonicalization)
/// can only cost time, never change the result. `None` propagates out
/// of containers, so any key containing a non-indexable part is
/// non-indexable as a whole — except inside identity leaves (cell,
/// task, channel, functions), whose equality never descends into the
/// interior, exactly as `contains_nan` treats cells/tasks/channels.
///
/// Non-indexable cases, and why:
/// - Host values: equality is `Rc::ptr_eq` or the descriptor's
///   `values_equal_to`, which also fires for distinct handles wrapping
///   the same shared resource and otherwise runs author-supplied eq
///   code paired with (but not proven consistent by) a hash function.
///   No hash provably agrees with every host descriptor.
/// - NaN numbers (above), hence any list/record/enum/map key
///   containing one in a compared position.
/// - Maps with duplicate keys: raw-map equality is asymmetric there
///   (`[(1, a), (1, a)]` equals `[(1, a), (2, b)]` but not vice versa,
///   because later entries only ever match the *first* entry for their
///   key while the length still counts shadowed entries), so no
///   order-insensitive hash of the entries is consistent for all
///   equal pairs. A map hashes only when it is *normalized* — no two
///   entries have equal keys (checked in either direction among
///   same-hash entries) — in which case equal normalized maps are
///   permutations of the same key/value pairs and the wrapping sum of
///   per-entry hashes is order-insensitive and consistent.
///
/// Identity leaves hash by allocation identity, which is live for the
/// whole comparison (both operands are borrowed): `Rc` pointer for
/// functions/types/cells/tasks, the shared `Arc` pointer for channels
/// (rematerialized handles of one channel must hash alike), record /
/// enum type `Rc` pointers for records/enums. Modules hash by exactly
/// their equality fields (`interpreter_id`, `identity`), errors by
/// kind+message, and `Builtin`/`BuiltinRef` share one tag so the
/// cross-variant equality hashes alike.
fn value_equality_hash(value: &Value) -> Option<u64> {
    const TAG_NONE: u64 = 0x01;
    const TAG_BOOL: u64 = 0x02;
    const TAG_NUMBER: u64 = 0x03;
    const TAG_BYTES: u64 = 0x05;
    const TAG_LIST: u64 = 0x06;
    const TAG_MAP: u64 = 0x07;
    const TAG_MAP_ENTRY: u64 = 0x08;
    const TAG_VM_FUNCTION: u64 = 0x09;
    const TAG_NATIVE_FUNCTION: u64 = 0x0a;
    const TAG_BUILTIN: u64 = 0x0b;
    const TAG_ENUM_TYPE: u64 = 0x0c;
    const TAG_MODULE: u64 = 0x0d;
    const TAG_RECORD_TYPE: u64 = 0x0e;
    const TAG_RECORD: u64 = 0x0f;
    const TAG_ENUM_VALUE: u64 = 0x10;
    const TAG_ERROR: u64 = 0x11;
    const TAG_CELL: u64 = 0x12;
    const TAG_TASK: u64 = 0x13;
    const TAG_CHANNEL: u64 = 0x14;
    match value {
        Value::None => {
            let mut seed = TAG_NONE;
            eq_hash_add(&mut seed, 0);
            Some(eq_hash_finish(seed))
        }
        Value::Bool(b) => {
            let mut seed = TAG_BOOL;
            eq_hash_add(&mut seed, u64::from(*b));
            Some(eq_hash_finish(seed))
        }
        Value::Number(n) => {
            let mut seed = TAG_NUMBER;
            eq_hash_add(&mut seed, number_equality_hash(*n)?);
            Some(eq_hash_finish(seed))
        }
        Value::Str(s) => Some(str_bytes_equality_hash(s.as_bytes())),
        Value::Bytes(data) => {
            let mut seed = TAG_BYTES;
            eq_hash_add(&mut seed, eq_hash_bytes(data));
            Some(eq_hash_finish(seed))
        }
        Value::List(items) => {
            let mut seed = TAG_LIST;
            eq_hash_add(&mut seed, items.len() as u64);
            for item in items.iter() {
                eq_hash_add(&mut seed, value_equality_hash(item)?);
            }
            Some(eq_hash_finish(seed))
        }
        Value::Map(pairs) => {
            let mut entry_hashes: Vec<u64> = Vec::with_capacity(pairs.len());
            let mut key_hashes: Vec<(u64, usize)> = Vec::with_capacity(pairs.len());
            for (index, (k, v)) in pairs.iter().enumerate() {
                let key_hash = value_equality_hash(k)?;
                let value_hash = value_equality_hash(v)?;
                let mut entry_seed = TAG_MAP_ENTRY;
                eq_hash_add(&mut entry_seed, key_hash);
                eq_hash_add(&mut entry_seed, value_hash);
                entry_hashes.push(eq_hash_finish(entry_seed));
                key_hashes.push((key_hash, index));
            }
            // Normalized check: equal keys hash alike, so duplicates are
            // adjacent after sorting by key hash; verify with real ==
            // (both directions, conservatively) inside each hash group.
            key_hashes.sort_unstable();
            let mut group_start = 0;
            while group_start < key_hashes.len() {
                let mut group_end = group_start + 1;
                while group_end < key_hashes.len()
                    && key_hashes[group_end].0 == key_hashes[group_start].0
                {
                    group_end += 1;
                }
                for earlier_index in group_start..group_end {
                    for later_index in (earlier_index + 1)..group_end {
                        let earlier = &pairs[key_hashes[earlier_index].1].0;
                        let later = &pairs[key_hashes[later_index].1].0;
                        if earlier == later || later == earlier {
                            return None;
                        }
                    }
                }
                group_start = group_end;
            }
            let entry_sum = entry_hashes
                .iter()
                .fold(0u64, |sum, &hash| sum.wrapping_add(hash));
            let mut seed = TAG_MAP;
            eq_hash_add(&mut seed, pairs.len() as u64);
            eq_hash_add(&mut seed, entry_sum);
            Some(eq_hash_finish(seed))
        }
        Value::VmFunction(func) => {
            let mut seed = TAG_VM_FUNCTION;
            eq_hash_add(&mut seed, Rc::as_ptr(func) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::NativeFunction(func) => {
            let mut seed = TAG_NATIVE_FUNCTION;
            eq_hash_add(&mut seed, Rc::as_ptr(func) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::Host(_) => None,
        Value::Builtin(name) => {
            let mut seed = TAG_BUILTIN;
            eq_hash_add(&mut seed, eq_hash_bytes(name.as_bytes()));
            Some(eq_hash_finish(seed))
        }
        Value::BuiltinRef(name) => {
            let mut seed = TAG_BUILTIN;
            eq_hash_add(&mut seed, eq_hash_bytes(name.as_bytes()));
            Some(eq_hash_finish(seed))
        }
        Value::EnumType(typ) => {
            let mut seed = TAG_ENUM_TYPE;
            eq_hash_add(&mut seed, Rc::as_ptr(typ) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::Module(module) => {
            let mut seed = TAG_MODULE;
            eq_hash_add(&mut seed, module.interpreter_id);
            eq_hash_add(&mut seed, eq_hash_bytes(module.identity.as_bytes()));
            Some(eq_hash_finish(seed))
        }
        Value::RecordType(typ) => {
            let mut seed = TAG_RECORD_TYPE;
            eq_hash_add(&mut seed, Rc::as_ptr(typ) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::Record(record) => {
            let mut seed = TAG_RECORD;
            eq_hash_add(&mut seed, Rc::as_ptr(&record.typ) as usize as u64);
            eq_hash_add(&mut seed, record.fields.len() as u64);
            for field in record.fields.iter() {
                eq_hash_add(&mut seed, value_equality_hash(field)?);
            }
            Some(eq_hash_finish(seed))
        }
        Value::EnumValue(enum_value) => {
            // Hash over the normalized sequence (#100): variant name
            // plus (field name, value) pairs in stored order, so a
            // Declared and a Custom value with identical normalized
            // sequences hash equal (and a formerly stored-names value
            // hashes exactly as before).
            let mut seed = TAG_ENUM_VALUE;
            eq_hash_add(&mut seed, Rc::as_ptr(enum_value.enum_type()) as usize as u64);
            eq_hash_add(&mut seed, eq_hash_bytes(enum_value.variant().as_bytes()));
            eq_hash_add(&mut seed, enum_value.field_count() as u64);
            for (name, field) in enum_value.iter_fields() {
                eq_hash_add(&mut seed, eq_hash_bytes(name.as_bytes()));
                eq_hash_add(&mut seed, value_equality_hash(field)?);
            }
            Some(eq_hash_finish(seed))
        }
        Value::Error(payload) => {
            let mut seed = TAG_ERROR;
            eq_hash_add(&mut seed, eq_hash_bytes(payload.kind.as_bytes()));
            eq_hash_add(&mut seed, eq_hash_bytes(payload.message.as_bytes()));
            Some(eq_hash_finish(seed))
        }
        Value::Cell(cell) => {
            let mut seed = TAG_CELL;
            eq_hash_add(&mut seed, Rc::as_ptr(cell) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::Task(task) => {
            let mut seed = TAG_TASK;
            eq_hash_add(&mut seed, Rc::as_ptr(task) as usize as u64);
            Some(eq_hash_finish(seed))
        }
        Value::Channel(channel) => {
            let mut seed = TAG_CHANNEL;
            eq_hash_add(&mut seed, Arc::as_ptr(channel.shared()) as usize as u64);
            Some(eq_hash_finish(seed))
        }
    }
}

/// The original map equality, kept verbatim for small maps and as the
/// fallback whenever any key is not indexable. This is the semantic
/// reference: equal lengths, and every entry of `a` matching the value
/// of the *first* entry of `b` whose key equals it (`b_key == a_key`,
/// the direction `map_get` tests).
fn maps_equal_linear(a: &[(Value, Value)], b: &[(Value, Value)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| matches!(map_get(b, k), Some(w) if w == v))
}

/// Indexed map equality: sort one temporary `(key_hash, b_index)` index
/// for `b` (O(N log N)), then each entry of `a` binary-searches its
/// hash range instead of scanning all of `b`. Returns `None` — caller
/// falls back to `maps_equal_linear` — when any key on either side is
/// not indexable per `value_equality_hash`, so the fast path only ever
/// runs when hash-consistency makes it exact:
/// - any `b` entry whose key equals an `a` key (in the `map_get`
///   direction) lies in that key's hash range, in ascending `b` order;
/// - the first entry in the range with `b_key == a_key` is therefore
///   exactly `map_get(b, a_key)` (hash-collision non-matches are
///   skipped by the real `==`, later duplicates never consulted);
/// - only that first match's value is compared, mirroring the linear
///   scan, including for duplicate keys in `b` or `a`.
fn maps_equal_indexed(a: &[(Value, Value)], b: &[(Value, Value)]) -> Option<bool> {
    if a.len() != b.len() {
        return Some(false);
    }
    let mut a_hashes: Vec<u64> = Vec::with_capacity(a.len());
    for (key, _) in a.iter() {
        a_hashes.push(value_equality_hash(key)?);
    }
    let mut indexed: Vec<(u64, usize)> = Vec::with_capacity(b.len());
    for (index, (key, _)) in b.iter().enumerate() {
        indexed.push((value_equality_hash(key)?, index));
    }
    indexed.sort_unstable();
    for ((key, value), hash) in a.iter().zip(a_hashes.iter()) {
        let lo = indexed.partition_point(|&(entry_hash, _)| entry_hash < *hash);
        let hi = indexed.partition_point(|&(entry_hash, _)| entry_hash <= *hash);
        let mut first_match: Option<&Value> = None;
        for &(_, index) in &indexed[lo..hi] {
            let (b_key, b_value) = &b[index];
            if b_key == key {
                first_match = Some(b_value);
                break;
            }
        }
        match first_match {
            Some(matched) if matched == value => {}
            _ => return Some(false),
        }
    }
    Some(true)
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::None, Value::None) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Number(a), Value::Number(b)) => numbers_eq(*a, *b),
            (Value::Str(a), Value::Str(b)) => **a == **b,
            (Value::Bytes(a), Value::Bytes(b)) => **a == **b,
            (Value::List(a), Value::List(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
            }
(Value::Map(a), Value::Map(b)) => {
                if a.len() != b.len() {
                    false
                } else if a.len() <= MAP_EQ_LINEAR_THRESHOLD {
                    maps_equal_linear(a, b)
                } else {
                    maps_equal_indexed(a, b).unwrap_or_else(|| maps_equal_linear(a, b))
                }
            }
            (Value::VmFunction(a), Value::VmFunction(b)) => Rc::ptr_eq(a, b),
            (Value::NativeFunction(a), Value::NativeFunction(b)) => Rc::ptr_eq(a, b),
            (Value::Host(a), Value::Host(b)) => Rc::ptr_eq(a, b) || a.values_equal_to(b),
            (Value::Builtin(a), Value::Builtin(b)) => a == b,
            (Value::BuiltinRef(a), Value::BuiltinRef(b)) => a == b,
            (Value::Builtin(a), Value::BuiltinRef(b)) | (Value::BuiltinRef(b), Value::Builtin(a)) => a.as_str() == *b,
            (Value::EnumType(a), Value::EnumType(b)) => Rc::ptr_eq(a, b),
            (Value::Module(a), Value::Module(b)) => {
                a.interpreter_id == b.interpreter_id && a.identity == b.identity
            }
            (Value::RecordType(a), Value::RecordType(b)) => Rc::ptr_eq(a, b),
            (Value::Record(a), Value::Record(b)) => {
                Rc::ptr_eq(&a.typ, &b.typ)
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().zip(b.fields.iter()).all(|(x, y)| x == y)
            }
            (Value::EnumValue(a), Value::EnumValue(b)) => {
                // Normalized equality (#100): same declaration, same
                // variant name, and identical (name, value) sequences
                // — a Declared and a Custom value with the same
                // normalized sequence are equal, exactly as their
                // former stored (name, value) pairs were.
                Rc::ptr_eq(a.enum_type(), b.enum_type())
                    && a.variant() == b.variant()
                    && a.field_count() == b.field_count()
                    && a.iter_fields().zip(b.iter_fields()).all(|((an, av), (bn, bv))| an == bn && av == bv)
            }
            (Value::Error(a), Value::Error(b)) => a.kind == b.kind && a.message == b.message,
            (Value::Cell(a), Value::Cell(b)) => Rc::ptr_eq(a, b),
            (Value::Task(a), Value::Task(b)) => Rc::ptr_eq(a, b),
            // Channel identity is the thread-safe shared core, so handles
            // materialized independently in different isolates compare equal.
            (Value::Channel(a), Value::Channel(b)) => a.same_channel(b),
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
                ev.iter_fields().any(|(_, f)| scan(f, seen))
            }
            Value::Record(rec) => {
                if !seen.insert(Rc::as_ptr(rec) as usize) { return false; }
                rec.fields.iter().any(|v| scan(v, seen))
            }
            // Cells are safe map keys by identity: their interior (even NaN) is never scanned (SPEC 4.8/10.5).
            Value::Cell(_) => false,
            // Tasks/channels are opaque safe leaves: state/queues are never scanned (SPEC 4.8, 6.7/10.7).
            Value::Task(_) | Value::Channel(_) => false,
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

/// Insert or replace in an (already uniquely-owned, via the COW
/// `make_*_mut` helpers) pair list.
pub fn map_insert(pairs: &mut Vec<(Value, Value)>, key: Value, value: Value) {
    if let Some(pos) = map_position(pairs, &key) {
        pairs[pos].1 = value;
    } else {
        pairs.push((key, value));
    }
}

/// Borrowed-string-key lookup (#88): the `&str` analogue of
/// `map_get(pairs, &Value::str(key))` without allocating the temporary
/// `Rc<str>` key.
///
/// Semantics are identical: `Value` equality matches `Str` only against
/// `Str` (by content — see `PartialEq for Value`); every cross-variant
/// comparison is false (`numbers_eq` applies only to `Number`/`Number`),
/// so a non-string map key (number, bool, bytes, ...) can never equal a
/// string name, and only `Value::Str` keys can match. The scan keeps
/// `map_get`'s first-match rule, so duplicate string keys resolve to the
/// first entry exactly as `map_get(pairs, &Value::str(key))` does.
pub fn map_get_str<'a>(pairs: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    pairs
        .iter()
        .find(|(k, _)| matches!(k, Value::Str(s) if s.as_str() == key))
        .map(|(_, v)| v)
}

/// Borrowed-string-key position: see `map_get_str`.
pub fn map_position_str(pairs: &[(Value, Value)], key: &str) -> Option<usize> {
    pairs
        .iter()
        .position(|(k, _)| matches!(k, Value::Str(s) if s.as_str() == key))
}

/// Insert or replace by borrowed string key (#88): the `&str` analogue
/// of `map_insert(pairs, Value::str(key), value)`. On a hit only the
/// value is replaced — the existing key `Value` stays in place, exactly
/// as `map_insert` leaves it (string keys compare by content, so
/// retaining the old `Rc<str>` is unobservable) — and no key
/// allocation happens. A fresh `Value::str(key)` is allocated only when
/// appending a genuinely new key, preserving insertion order.
pub fn map_insert_str(pairs: &mut Vec<(Value, Value)>, key: &str, value: Value) {
    if let Some(pos) = map_position_str(pairs, key) {
        pairs[pos].1 = value;
    } else {
        pairs.push((Value::str(key), value));
    }
}

/// The original checked construction fold (#66 reference semantics),
/// in place on the owned input buffer (#84): per pair, deep-NaN-check
/// the key, then fold it into the compacted prefix. Small maps and
/// every fallback in `Value::map` run exactly this, so their behaviour
/// — error kind/message and first-bad-key order, duplicate folding,
/// key retention, ordering — is unchanged by construction, and no
/// second pair-buffer Vec is allocated.
///
/// In-place mechanics: iteration reads each input pair by index,
/// taking ownership with `mem::replace` (leaving a `Value::None`
/// placeholder), and `w` is the compacted length. A miss writes the
/// taken pair at `pairs[w]` (overwriting the placeholder of an
/// earlier duplicate, or the placeholder just taken when `w == i`);
/// a hit searches the compacted prefix `pairs[..w]` with the same
/// first-match `map_position` rule as `map_insert`, replaces only
/// the value at that position, and drops the taken duplicate pair,
/// retaining the first key object. Slots at or after `w` hold
/// placeholders, so the final `truncate(w)` drops no live pair and
/// nothing leaks or double-drops. The buffer's capacity is retained
/// as-is (no `shrink_to_fit`, which would realloc): after duplicate
/// compaction the `Rc` Vec's capacity may exceed its length by the
/// number of folded duplicates — at most the input length, since
/// callers such as `OP_MAKE_MAP` reserve the exact pair count.
fn map_checked_linear(mut pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
    let mut w = 0usize;
    for i in 0..pairs.len() {
        let (key, value) =
            std::mem::replace(&mut pairs[i], (Value::None, Value::None));
        if contains_nan(&key) {
            return Err(HostError::value(NAN_MAP_KEY_MESSAGE));
        }
        match map_position(&pairs[..w], &key) {
            Some(pos) => {
                pairs[pos].1 = value;
            }
            None => {
                pairs[w] = (key, value);
                w += 1;
            }
        }
    }
    pairs.truncate(w);
    Ok(Value::Map(Rc::new(MapVal::new(pairs))))
}

/// Indexed construction fold (#66) for large, NaN-free inputs (the
/// caller, `Value::map`, performs the NaN check in input order first),
/// in place on the owned input buffer (#84). Indexability is validated
/// for every key on `&pairs` before any mutation, so the `Err` path
/// returns the input pairs untouched and the caller's linear fallback
/// re-reads them exactly as with the former two-buffer fold. Returns
/// `Err` when any key is not indexable per `value_equality_hash` —
/// host values (descriptor equality / shared-resource identity cannot
/// be hashed provably), maps with duplicate keys (their equality is
/// asymmetric, so no order-insensitive hash is consistent), and
/// anything containing those parts — so the caller falls back to
/// `map_checked_linear` on the same Vec (no second buffer either way).
///
/// When it returns `Ok`, the compacted pairs are exactly the linear
/// fold's:
/// - equal keys hash alike (`value_equality_hash` contract, in either
///   equality direction — numeric 1 / 1.0 included via the canonical
///   numeric hash), so every true match sits in the new key's bucket;
/// - candidates for a hash are its compacted indices in insertion
///   order (first index inline, later colliding indices in a side
///   list) and are scanned with the same `existing_key == new_key`
///   test and first-match rule as `map_position`/`map_insert` (hash
///   collisions are skipped by the real `==`, never trusted);
/// - a match replaces only the value: the first key object stays in
///   place (observable for e.g. an `Int(1)` key later duplicated by
///   `Float(1.0)`), and a non-match writes at the compacted cursor
///   `w`, preserving first-occurrence order.
///
/// In-place mechanics mirror `map_checked_linear`: each pair is taken
/// by index with `mem::replace` (a `Value::None` placeholder is left
/// behind), the hash index maps to compacted positions in
/// `pairs[..w]`, a hit drops the taken duplicate after replacing the
/// value at its compacted position, and a miss writes the taken pair
/// at `pairs[w]`. The final `truncate(w)` drops only placeholders;
/// capacity is retained exactly as in the linear fold.
fn map_fold_indexed(mut pairs: Vec<(Value, Value)>) -> Result<Vec<(Value, Value)>, Vec<(Value, Value)>> {
    let mut hashes: Vec<u64> = Vec::with_capacity(pairs.len());
    for (key, _) in &pairs {
        match value_equality_hash(key) {
            Some(hash) => hashes.push(hash),
            None => return Err(pairs),
        }
    }
    // Temporary index: first compacted index per key hash inline, with
    // a collision side-list only for hashes shared by distinct keys
    // (equal keys share a hash but fold onto the first index, so the
    // side list stays empty in the overwhelmingly common case).
    // Scanning [first, ...collisions] visits candidates in compacted
    // (insertion) order, matching map_position's first-match rule.
    let mut first_index: HashMap<u64, usize> = HashMap::with_capacity(pairs.len());
    let mut collision_index: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut w = 0usize;
    for i in 0..pairs.len() {
        let hash = hashes[i];
        let (key, value) =
            std::mem::replace(&mut pairs[i], (Value::None, Value::None));
        let mut matched: Option<usize> = None;
        if let Some(&first) = first_index.get(&hash) {
            if pairs[first].0 == key {
                matched = Some(first);
            } else if let Some(candidates) = collision_index.get(&hash) {
                for &pos in candidates {
                    if pairs[pos].0 == key {
                        matched = Some(pos);
                        break;
                    }
                }
            }
        }
        match matched {
            Some(pos) => {
                pairs[pos].1 = value;
            }
            None => {
                let pos = w;
                match first_index.entry(hash) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(pos);
                    }
                    std::collections::hash_map::Entry::Occupied(_) => {
                        collision_index.entry(hash).or_default().push(pos);
                    }
                }
                pairs[w] = (key, value);
                w += 1;
            }
        }
    }
    pairs.truncate(w);
    Ok(pairs)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn raw_map(pairs: Vec<(Value, Value)>) -> Value { Value::Map(Rc::new(MapVal::new(pairs))) }

    /// Append 24 distinct pad entries so the resulting map exceeds
    /// `MAP_EQ_LINEAR_THRESHOLD` and exercises the indexed equality
    /// path; both sides of a comparison get identical pads.
    fn padded_pairs(mut pairs: Vec<(Value, Value)>) -> Vec<(Value, Value)> {
        for i in 0..24 {
            pairs.push((Value::str_owned(format!("pad{i}")), Value::int(i)));
        }
        pairs
    }

    fn padded_map(pairs: Vec<(Value, Value)>) -> Value {
        raw_map(padded_pairs(pairs))
    }

    #[test]
    fn format_number_exact_and_float_cases() {
        assert_eq!(format_number(Number::Int(i64::MAX)), "9223372036854775807");
        assert_eq!(format_number(Number::Int(i64::MIN)), "-9223372036854775808");
        assert_eq!(format_number(Number::Int(0)), "0");
        assert_eq!(format_number(Number::Float(0.0)), "0");
        assert_eq!(format_number(Number::Float(-0.0)), "0");
        assert_eq!(format_number(Number::Float(2.0)), "2");
        assert_eq!(format_number(Number::Float(-3.0)), "-3");
        assert_eq!(format_number(Number::Float(1.5)), "1.5");
        assert_eq!(format_number(Number::Float(1e20)), "100000000000000000000");
        assert_eq!(format_number(Number::Float(f64::INFINITY)), "inf");
        assert_eq!(format_number(Number::Float(f64::NEG_INFINITY)), "-inf");
        assert_eq!(format_number(Number::Float(f64::NAN)), "NaN");
    }

    #[test]
    fn number_writers_match_format_number_byte_for_byte() {
        // #90 equivalence corpus: every entry pins the exact bytes the
        // former format_number body produced (Rust Display spellings:
        // integral floats carry no trailing .0, large/small magnitudes
        // are full decimal digits, never exponent form), and asserts the
        // direct writers -- Number Display, Value Display, and
        // write_number into an existing String -- produce the identical
        // bytes with no intermediate String.
        let cases: [(Number, &str); 22] = [
            (Number::Int(i64::MAX), "9223372036854775807"),
            (Number::Int(i64::MIN), "-9223372036854775808"),
            (Number::Int(0), "0"),
            (Number::Int(-1), "-1"),
            (Number::Int(1), "1"),
            (Number::Int(1234567), "1234567"),
            (Number::Float(0.0), "0"),
            (Number::Float(-0.0), "0"),
            (Number::Float(1.0), "1"),
            (Number::Float(2.0), "2"),
            (Number::Float(-3.0), "-3"),
            (Number::Float(1.5), "1.5"),
            (Number::Float(-1.5), "-1.5"),
            (Number::Float(0.1), "0.1"),
            (Number::Float(1e-6), "0.000001"),
            (Number::Float(1e-7), "0.0000001"),
            (Number::Float(1e20), "100000000000000000000"),
            (Number::Float(-1e20), "-100000000000000000000"),
            (Number::Float(1234567.0), "1234567"),
            (Number::Float(f64::INFINITY), "inf"),
            (Number::Float(f64::NEG_INFINITY), "-inf"),
            (Number::Float(f64::NAN), "NaN"),
        ];
        for (n, expected) in cases {
            assert_eq!(format_number(n), expected, "format_number({n:?})");
            assert_eq!(n.to_string(), expected, "Display for Number ({n:?})");
            assert_eq!(format!("{}", n), expected, "format! Number ({n:?})");
            assert_eq!(
                Value::Number(n).to_string(),
                expected,
                "Display for Value::Number ({n:?})"
            );
            let mut direct = String::from("x=");
            write_number(&mut direct, n).unwrap();
            direct.push(';');
            assert_eq!(direct, format!("x={expected};"), "write_number ({n:?})");
        }
    }

    #[test]
    fn exact_mixed_equality() {
        let big = Number::Int(9007199254740993);
        let big_f = Number::Float(9007199254740992.0);
        assert!(!numbers_eq(big, big_f));
        assert!(numbers_eq(big, big));
        assert!(numbers_eq(Number::Int(1), Number::Float(1.0)));
        assert!(numbers_eq(Number::Float(1.0), Number::Int(1)));
        assert!(numbers_eq(Number::Float(-0.0), Number::Int(0)));
        assert!(numbers_eq(Number::Float(-0.0), Number::Float(0.0)));
        assert!(!numbers_eq(Number::Float(f64::NAN), Number::Float(f64::NAN)));
        assert!(!numbers_eq(Number::Int(i64::MAX), Number::Float(9223372036854775808.0)));
        assert!(numbers_eq(Number::Int(i64::MIN), Number::Float(-9223372036854775808.0)));
        assert!(!numbers_eq(Number::Int(1), Number::Float(1.5)));
        assert!(!numbers_eq(Number::Int(1), Number::Float(f64::INFINITY)));
    }

    #[test]
    fn exact_mixed_ordering() {
        let big = Number::Int(9007199254740993);
        let big_f = Number::Float(9007199254740992.0);
        assert_eq!(numbers_cmp(big, big_f), Some(Ordering::Greater));
        assert_eq!(numbers_cmp(big_f, big), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Int(1), Number::Float(1.5)), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Int(-1), Number::Float(-1.5)), Some(Ordering::Greater));
        assert_eq!(numbers_cmp(Number::Float(-1.5), Number::Int(-1)), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Int(1), Number::Float(1.0)), Some(Ordering::Equal));
        assert_eq!(numbers_cmp(Number::Int(i64::MAX), Number::Float(9223372036854775808.0)), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Int(i64::MIN), Number::Float(-9223372036854775808.0)), Some(Ordering::Equal));
        assert_eq!(numbers_cmp(Number::Int(i64::MAX), Number::Float(f64::INFINITY)), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Float(f64::NEG_INFINITY), Number::Int(i64::MIN)), Some(Ordering::Less));
        assert_eq!(numbers_cmp(Number::Int(0), Number::Float(f64::NAN)), None);
        assert_eq!(numbers_cmp(Number::Float(f64::NAN), Number::Float(1.0)), None);
    }

    #[test]
    fn float_to_i64_bounds() {
        assert_eq!(float_to_i64(-9223372036854775808.0), Some(i64::MIN));
        assert_eq!(float_to_i64(9223372036854775808.0), None);
        assert_eq!(float_to_i64(1.5), None);
        assert_eq!(float_to_i64(f64::INFINITY), None);
        assert_eq!(float_to_i64(f64::NAN), None);
        assert_eq!(float_to_i64(-0.0), Some(0));
        assert_eq!(Number::Int(i64::MIN).to_i64(), Some(i64::MIN));
    }

    #[test]
    fn contains_nan_deep() {
        assert!(contains_nan(&Value::float(f64::NAN)));
        assert!(contains_nan(&Value::list(vec![Value::int(1), Value::float(f64::NAN)])));
        assert!(contains_nan(&raw_map(vec![(Value::str("k"), Value::list(vec![Value::float(f64::NAN)]))])));
        assert!(!contains_nan(&Value::list(vec![Value::int(1), Value::float(1.5)])));
    }

    #[test]
    fn map_keys_match_exactly_across_subtypes() {
        let mut pairs: Vec<(Value, Value)> = Vec::new();
        map_insert(&mut pairs, Value::int(1), Value::str("a"));
        map_insert(&mut pairs, Value::float(1.0), Value::str("b"));
        assert_eq!(pairs.len(), 1);
        assert_eq!(map_get(&pairs, &Value::float(1.0)), Some(&Value::str("b")));
        let mut big: Vec<(Value, Value)> = Vec::new();
        map_insert(&mut big, Value::int(9007199254740993), Value::str("a"));
        assert_eq!(map_get(&big, &Value::float(9007199254740992.0)), None);
    }

    #[test]
    fn borrowed_str_keys_match_only_string_keys_by_content() {
        // Raw pairs (not `Value::map`): duplicate string keys and
        // non-string keys coexist, so first-match and cross-variant
        // rules are exercised exactly as `map_get` sees them.
        let pairs: Vec<(Value, Value)> = vec![
            (Value::int(1), Value::str("one")),
            (Value::str("x"), Value::int(10)),
            (Value::Bool(true), Value::str("yes")),
            (Value::bytes(b"x".to_vec()), Value::str("bytes-x")),
            (Value::str("1"), Value::int(11)),
            (Value::str("x"), Value::int(99)), // duplicate: first match wins
            (Value::None, Value::str("nil")),
        ];
        // Borrowed lookup is identical to allocating a temporary
        // `Value::str(name)` key for every candidate name.
        for name in ["x", "1", "true", "", "y", "one"] {
            let temp = Value::str(name);
            assert_eq!(map_get_str(&pairs, name), map_get(&pairs, &temp), "get {name:?}");
            assert_eq!(map_position_str(&pairs, name), map_position(&pairs, &temp), "pos {name:?}");
        }
        // Numeric/bool/bytes keys whose text looks like a name never match it.
        assert_eq!(map_get_str(&pairs, "x"), Some(&Value::int(10)));
        assert_eq!(map_position_str(&pairs, "x"), Some(1));
        assert_eq!(map_get_str(&pairs, "true"), None);
        assert_eq!(map_get_str(&pairs, "one"), None);
    }

    #[test]
    fn map_insert_str_updates_in_place_and_appends_new_keys() {
        let mut pairs: Vec<(Value, Value)> = vec![
            (Value::int(1), Value::str("one")),
            (Value::str("x"), Value::int(10)),
            (Value::Bool(true), Value::str("yes")),
        ];
        let key_ptr = |pairs: &[(Value, Value)], pos: usize| -> usize {
            match &pairs[pos].0 {
                Value::Str(s) => Rc::as_ptr(s) as *const u8 as usize,
                other => panic!("expected string key at {pos}, got {}", other.repr()),
            }
        };
        // Existing string key: only the value is replaced — the key
        // object, length, order, and non-string keys are untouched.
        let before = key_ptr(&pairs, 1);
        map_insert_str(&mut pairs, "x", Value::int(20));
        assert_eq!(pairs.len(), 3);
        assert_eq!(key_ptr(&pairs, 1), before);
        assert_eq!(pairs[1].1, Value::int(20));
        assert_eq!(pairs[0], (Value::int(1), Value::str("one")));
        assert_eq!(pairs[2], (Value::Bool(true), Value::str("yes")));
        // "1" is a new string key even though int 1 exists: appended last.
        map_insert_str(&mut pairs, "1", Value::int(11));
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[3], (Value::str("1"), Value::int(11)));
        // Duplicate string keys: first entry updated (map_insert's
        // first-match rule), later duplicate untouched.
        let mut dup: Vec<(Value, Value)> = vec![
            (Value::str("x"), Value::int(1)),
            (Value::str("x"), Value::int(99)),
        ];
        map_insert_str(&mut dup, "x", Value::int(7));
        assert_eq!(
            dup,
            vec![(Value::str("x"), Value::int(7)), (Value::str("x"), Value::int(99))]
        );
    }

    fn nan() -> Value { Value::float(f64::NAN) }

    #[test]
    fn contains_nan_scans_lists_and_maps_deeply() {
        assert!(contains_nan(&nan()));
        assert!(contains_nan(&Value::list(vec![Value::float(1.0), Value::list(vec![nan()])])));
        // NaN as a map value inside the key, and as a map key inside the key.
        assert!(contains_nan(&raw_map(vec![(Value::str("a"), nan())])));
        assert!(contains_nan(&raw_map(vec![(nan(), Value::float(1.0))])));
        assert!(contains_nan(&Value::list(vec![raw_map(vec![(Value::str("a"), Value::list(vec![nan()]))])])));
        // Safe values.
        assert!(!contains_nan(&Value::None));
        assert!(!contains_nan(&Value::Bool(true)));
        assert!(!contains_nan(&Value::str("NaN")));
        assert!(!contains_nan(&Value::float(1.5)));
        assert!(!contains_nan(&Value::list(vec![Value::float(1.0), raw_map(vec![(Value::str("a"), Value::float(2.0))])])));
        assert!(!contains_nan(&Value::Builtin("print".to_string())));
        assert!(!contains_nan(&Value::error("value", "x")));
    }

    #[test]
    fn contains_nan_shared_container_terminates() {
        let shared = Value::list(vec![Value::float(1.0)]);
        let key = Value::list(vec![shared.clone(), shared]);
        assert!(!contains_nan(&key));
    }

    #[test]
    fn map_constructor_is_checked_and_folds_keys() {
        let e = Value::map(vec![(Value::float(f64::NAN), Value::int(1))]).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), NAN_MAP_KEY_MESSAGE);
        let e = Value::map(vec![(Value::list(vec![Value::float(f64::NAN)]), Value::int(1))])
            .unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), NAN_MAP_KEY_MESSAGE);
        let m = Value::map(vec![
            (Value::int(1), Value::str("a")),
            (Value::float(1.0), Value::str("b")),
        ])
        .expect("valid map");
        assert_eq!(m.repr(), "{1: \"b\"}");
        assert_eq!(m.map_pairs().expect("map").len(), 1);
    }

    #[test]
    fn map_construction_large_indexed_fold_matches_linear_semantics() {
        // More than MAP_CONSTRUCTION_LINEAR_THRESHOLD pairs, with
        // duplicates spanning numeric subtypes and composite keys:
        // the indexed fold must match map_insert exactly (first key
        // object retained, last value wins, first-occurrence order).
        let first_list = Value::list(vec![Value::int(1)]);
        let mut pairs: Vec<(Value, Value)> = vec![
            (Value::int(1), Value::str("a")),
            (Value::str("x"), Value::int(10)),
            (Value::float(1.0), Value::str("b")),
            (first_list.clone(), Value::str("l1")),
            (Value::str("y"), Value::int(20)),
            (Value::list(vec![Value::float(1.0)]), Value::str("l2")),
        ];
        for i in 0..24 {
            pairs.push((Value::str_owned(format!("pad{i}")), Value::int(i)));
        }
        let indexed = map_fold_indexed(pairs.clone()).expect("all keys indexable above threshold");
        let m = Value::map(pairs).expect("valid map");
        assert_eq!(m.map_pairs().expect("map"), &indexed);
        let built = m.map_pairs().expect("map");
        assert_eq!(built.len(), 28);
        // First numeric key object retained as Int(1), value from the
        // later Float(1.0) duplicate.
        assert!(
            matches!(&built[0].0, Value::Number(Number::Int(1))),
            "first key object retained, got {:?}",
            built[0].0
        );
        assert_eq!(built[0].1, Value::str("b"));
        assert_eq!(built[1].0, Value::str("x"));
        // First list key object retained (same Rc allocation), even
        // though the duplicate arrived as [1.0].
        assert!(
            matches!(&built[2].0, Value::List(rc) if matches!(&first_list, Value::List(first_rc) if Rc::ptr_eq(rc, first_rc))),
            "first list key object retained"
        );
        assert_eq!(built[2].1, Value::str("l2"));
        assert_eq!(built[3].0, Value::str("y"));
        assert_eq!(built[4].0, Value::str("pad0"));
        assert_eq!(built[27].0, Value::str("pad23"));
        assert_eq!(built[27].1, Value::int(23));

        // Reversed numeric order retains the Float variant instead.
        let mut rev: Vec<(Value, Value)> = vec![(Value::float(2.0), Value::str("first"))];
        rev.push((Value::int(2), Value::str("second")));
        for i in 0..24 {
            rev.push((Value::str_owned(format!("pad{i}")), Value::int(i)));
        }
        let m2 = Value::map(rev).expect("valid map");
        let built2 = m2.map_pairs().expect("map");
        assert!(matches!(&built2[0].0, Value::Number(Number::Float(f)) if *f == 2.0));
        assert_eq!(built2[0].1, Value::str("second"));
        assert_eq!(built2.len(), 25);

        // The exact-integer near miss (9007199254740993 vs the float
        // 9007199254740992.0) stays distinct at scale.
        let mut big_pairs: Vec<(Value, Value)> = (0..20)
            .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
            .collect();
        big_pairs.push((Value::int(9007199254740993), Value::str("a")));
        big_pairs.push((Value::float(9007199254740992.0), Value::str("b")));
        let m3 = Value::map(big_pairs).expect("valid map");
        let built3 = m3.map_pairs().expect("map");
        assert_eq!(built3.len(), 22);
        assert_eq!(map_get(built3, &Value::int(9007199254740993)), Some(&Value::str("a")));
        assert_eq!(map_get(built3, &Value::float(9007199254740992.0)), Some(&Value::str("b")));
    }

    #[test]
    fn map_construction_large_nan_keys_rejected() {
        let pads = |n: i64| {
            (0..n)
                .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
                .collect::<Vec<(Value, Value)>>()
        };
        // Every bad key sits above the linear threshold, so the
        // indexed path's up-front NaN validation is what runs.
        for bad in [
            nan(),
            Value::list(vec![Value::int(1), nan()]),
            Value::list(vec![Value::list(vec![nan()])]),
            raw_map(vec![(Value::str("a"), nan())]),
            raw_map(vec![(nan(), Value::int(1))]),
            Value::list(vec![raw_map(vec![(Value::str("a"), Value::list(vec![nan()]))])]),
        ] {
            let mut pairs = pads(20);
            pairs.push((bad, Value::int(1)));
            let e = Value::map(pairs).unwrap_err();
            assert_eq!(e.kind(), "value");
            assert_eq!(e.message(), NAN_MAP_KEY_MESSAGE);
        }
        // A valid duplicate before the bad key changes nothing.
        let mut pairs = pads(20);
        pairs.insert(0, (Value::str("pad0"), Value::int(999)));
        pairs.push((nan(), Value::int(1)));
        let e = Value::map(pairs).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), NAN_MAP_KEY_MESSAGE);

        // NaN as a value (not a key) is fine at scale.
        let mut pairs = pads(20);
        pairs.push((Value::str("k"), nan()));
        let m = Value::map(pairs).expect("NaN as a value is fine");
        assert_eq!(m.map_pairs().expect("map").len(), 21);

        // A cell holding NaN is a safe opaque key at scale, folds by
        // identity, and a distinct cell holding NaN is a distinct key.
        let nan_cell = Value::cell(nan());
        let mut pairs = pads(20);
        pairs.push((nan_cell.clone(), Value::str("a")));
        pairs.push((nan_cell.clone(), Value::str("b")));
        pairs.push((Value::cell(nan()), Value::str("c")));
        let m = Value::map(pairs).expect("cell keys are opaque");
        let built = m.map_pairs().expect("map");
        assert_eq!(built.len(), 22);
        assert_eq!(map_get(built, &nan_cell), Some(&Value::str("b")));
    }

    #[test]
    fn map_construction_large_nonindexable_keys_fall_back_to_linear() {
        use crate::host::HostType;

        struct EqBox {
            v: i64,
        }
        fn eq_box_eq(a: &EqBox, b: &EqBox) -> bool {
            a.v == b.v
        }
        fn eq_box_hash(b: &EqBox) -> u64 {
            b.v as u64
        }
        let descriptor = HostType::<EqBox>::new("eqbox")
            .value_equality(eq_box_eq, eq_box_hash)
            .build()
            .expect("eqbox descriptor");
        let a_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap a");
        let b_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap b");
        let c_host = descriptor.wrap(EqBox { v: 4 }).expect("wrap c");

        let mut pairs: Vec<(Value, Value)> = (0..20)
            .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
            .collect();
        pairs.push((a_host.clone(), Value::str("x")));
        pairs.push((b_host.clone(), Value::str("y")));
        pairs.push((c_host.clone(), Value::str("z")));
        // Deterministic fallback trigger: host keys never index, so
        // Value::map runs the original linear fold over the untouched
        // input (descriptor equality still folds a_host/b_host).
        assert!(matches!(map_fold_indexed(pairs.clone()), Err(_)));
        let m = Value::map(pairs).expect("host keys via linear fold");
        let built = m.map_pairs().expect("map");
        assert_eq!(built.len(), 22);
        assert_eq!(map_get(built, &a_host), Some(&Value::str("y")));
        assert_eq!(map_get(built, &b_host), Some(&Value::str("y")));
        assert_eq!(map_get(built, &c_host), Some(&Value::str("z")));
        assert!(matches!(&built[20].0, Value::Host(rc) if matches!(&a_host, Value::Host(a_rc) if Rc::ptr_eq(rc, a_rc))));

        // Duplicate-key inner maps: raw equality is asymmetric
        // (dup_a == wide_b but wide_b != dup_a, first-match semantics),
        // their hash is None, and the linear fallback must preserve
        // the direction-sensitive fold in both orders.
        let dup_a = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(1), Value::str("a")),
        ]);
        let wide_b = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(2), Value::str("b")),
        ]);
        assert_eq!(dup_a, wide_b);
        assert_ne!(wide_b, dup_a);
        assert_eq!(value_equality_hash(&dup_a), None);
        let build = |first: Value, second: Value| {
            let mut pairs: Vec<(Value, Value)> = (0..20)
                .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
                .collect();
            pairs.push((first, Value::int(1)));
            pairs.push((second, Value::int(2)));
            pairs
        };
        assert!(matches!(map_fold_indexed(build(dup_a.clone(), wide_b.clone())), Err(_)));
        let m = Value::map(build(dup_a.clone(), wide_b.clone())).expect("valid map");
        assert_eq!(m.map_pairs().expect("map").len(), 21);
        assert_eq!(m.map_pairs().expect("map")[20].1, Value::int(2));
        let m = Value::map(build(wide_b, dup_a)).expect("valid map");
        assert_eq!(m.map_pairs().expect("map").len(), 22);
        assert_eq!(m.map_pairs().expect("map")[20].1, Value::int(1));
        assert_eq!(m.map_pairs().expect("map")[21].1, Value::int(2));
    }

    #[test]
    fn map_construction_scaling_is_not_quadratic() {
        use std::time::{Duration, Instant};
        const SMALL: usize = 512;
        const LARGE: usize = 4096;
        let build_pairs = |n: usize| {
            (0..n)
                .map(|i| (Value::str_owned(format!("key{i}")), Value::int(i as i64)))
                .collect::<Vec<(Value, Value)>>()
        };
        // Structural checks at scale, and deterministic evidence that
        // the indexed fold (not the fallback) handles distinct
        // string keys: map_fold_indexed consumes the same pairs
        // Value::map would and returns the identical built list.
        let large_pairs = build_pairs(LARGE);
        let indexed = map_fold_indexed(large_pairs.clone()).expect("distinct string keys are indexable");
        assert_eq!(indexed.len(), LARGE);
        let m = Value::map(large_pairs.clone()).expect("build large map");
        assert_eq!(m.map_pairs().expect("map"), &indexed);
        assert_eq!(indexed.first().expect("first").0, Value::str("key0"));
        assert_eq!(indexed.last().expect("last").0, Value::str_owned(format!("key{}", LARGE - 1)));
        assert_eq!(indexed.last().expect("last").1, Value::int((LARGE - 1) as i64));

        let best = |template: &Vec<(Value, Value)>, reps: usize| {
            let mut best = Duration::MAX;
            for _ in 0..reps {
                let pairs = template.clone();
                let started = Instant::now();
                let built = Value::map(pairs).expect("build map");
                let elapsed = started.elapsed();
                assert_eq!(built.map_pairs().expect("map").len(), template.len());
                best = best.min(elapsed);
            }
            best
        };
        let small_template = build_pairs(SMALL);
        let _ = best(&small_template, 3);
        let _ = best(&large_pairs, 3);
        let small_best = best(&small_template, 21);
        let large_best = best(&large_pairs, 21);
        let small_per_entry = small_best / SMALL as u32;
        let large_per_entry = large_best / LARGE as u32;
        eprintln!(
            "map construction: N={SMALL} best={small_best:?} ({small_per_entry:?}/entry), N={LARGE} best={large_best:?} ({large_per_entry:?}/entry)"
        );
        assert!(
            large_per_entry <= small_per_entry * 4,
            "per-entry map construction cost grew superlinearly: N={SMALL} {small_per_entry:?}/entry vs N={LARGE} {large_per_entry:?}/entry (expected ~linear)"
        );
        assert!(
            large_best < Duration::from_secs(2),
            "large map construction must stay fast, took {large_best:?}"
        );
    }

    // -- #148 hash side-index -------------------------------------
    // These tests inspect the private index state directly: the
    // observable contract is that indexed results always equal the
    // linear free-function scans, while the state transitions
    // (lazy build above the threshold, maintained insert, discard
    // on remove/clear/COW/make_map_mut, Unsupported fallback) keep
    // the retained-memory bound the MapVal docs promise.

    fn int_map(n: i64) -> Value {
        Value::map((0..n).map(|i| (Value::int(i), Value::int(i * 10))).collect())
            .expect("distinct int keys")
    }

    /// (first.len(), first.capacity(), extra.len()) for a Ready
    /// index, None for no index yet; panics on Unsupported (tests
    /// that expect it use map_index_unsupported).
    fn ready_stats(m: &Value) -> Option<(usize, usize, usize)> {
        match m {
            Value::Map(rc) => match &*rc.index.borrow() {
                Some(MapIndexState::Ready(idx)) => {
                    Some((idx.first.len(), idx.first.capacity(), idx.extra.len()))
                }
                Some(MapIndexState::Unsupported) => {
                    panic!("expected Ready, got Unsupported")
                }
                None => None,
            },
            other => panic!("expected map, got {}", other.type_name()),
        }
    }

    fn map_index_unsupported(m: &Value) -> bool {
        match m {
            Value::Map(rc) => {
                matches!(&*rc.index.borrow(), Some(MapIndexState::Unsupported))
            }
            _ => false,
        }
    }

    #[test]
    fn map_index_builds_lazily_above_threshold_only() {
        // At the threshold the linear scan always wins and no index
        // is ever retained.
        let at = int_map(MAP_INDEX_THRESHOLD as i64);
        assert_eq!(at.map_get(&Value::int(3)), Some(&Value::int(30)));
        assert_eq!(ready_stats(&at), None, "threshold-size map must not build");
        // One past it, the first indexed search builds exactly one
        // entry per distinct key hash and no side list.
        let over = int_map(MAP_INDEX_THRESHOLD as i64 + 1);
        assert_eq!(ready_stats(&over), None, "no search yet, no index");
        assert_eq!(over.map_get(&Value::int(16)), Some(&Value::int(160)));
        let (entries, _capacity, extra) = ready_stats(&over).expect("built");
        assert_eq!(entries, MAP_INDEX_THRESHOLD + 1);
        assert_eq!(extra, 0);
        // Absent keys and repeat searches reuse the same index.
        assert_eq!(over.map_get(&Value::int(999)), None);
        assert_eq!(over.map_position(&Value::int(0)), Some(0));
        assert_eq!(ready_stats(&over).expect("ready").0, entries);
    }

    #[test]
    fn map_index_retained_counts_at_scale() {
        // Measured retained-memory evidence for the MapVal docs:
        // distinct keys produce one first-table entry each and no
        // overflow side list; the table capacity stays within a
        // small constant factor of the entry count.
        for n in [64i64, 256, 1024] {
            let m = int_map(n);
            assert_eq!(m.map_get(&Value::int(n - 1)), Some(&Value::int((n - 1) * 10)));
            let (entries, capacity, extra) = ready_stats(&m).expect("ready");
            eprintln!("map_index n={n} entries={entries} capacity={capacity} extra={extra}");
            assert_eq!(entries as i64, n);
            assert_eq!(extra, 0, "distinct int keys must not collide into extra");
            assert!(capacity >= entries && capacity <= entries * 4, "capacity {capacity} for {entries} entries");
        }
        // String keys at scale (dot-access shape): same bound.
        let m = Value::map(
            (0..256)
                .map(|i| (Value::str_owned(format!("key{i}")), Value::int(i)))
                .collect(),
        )
        .expect("string keys");
        assert_eq!(m.map_get_str("key255"), Some(&Value::int(255)));
        let (entries, capacity, extra) = ready_stats(&m).expect("ready");
        eprintln!("map_index strings n=256 entries={entries} capacity={capacity} extra={extra}");
        assert_eq!((entries, extra), (256, 0));
    }

    #[test]
    fn map_index_duplicates_first_match_and_first_key_retained() {
        // Raw map (bypassing the folding constructor) with duplicate
        // keys spanning int/float subtypes, above the threshold.
        let mut pairs: Vec<(Value, Value)> = (0..20)
            .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
            .collect();
        pairs.push((Value::int(1), Value::str("first")));
        pairs.push((Value::str("mid"), Value::int(0)));
        pairs.push((Value::float(1.0), Value::str("second")));
        let mut m = raw_map(pairs);
        // First entry wins for both get and position, from either
        // numeric subtype spelling of the search key.
        assert_eq!(m.map_get(&Value::int(1)), Some(&Value::str("first")));
        assert_eq!(m.map_get(&Value::float(1.0)), Some(&Value::str("first")));
        assert_eq!(m.map_position(&Value::float(1.0)), Some(20));
        assert_eq!(m.map_position_str("mid"), Some(21));
        // Replace: value at the first position, first key object
        // (the Int) retained, length and order unchanged.
        m.map_insert(Value::float(1.0), Value::str("replaced")).unwrap();
        let built = m.map_pairs().expect("map");
        assert_eq!(built.len(), 23);
        assert!(matches!(built[20].0, Value::Number(Number::Int(1))));
        assert_eq!(built[20].1, Value::str("replaced"));
        assert_eq!(built[22].1, Value::str("second"), "shadowed duplicate untouched");
        assert_eq!(m.map_get(&Value::int(1)), Some(&Value::str("replaced")));
    }

    #[test]
    fn map_index_mixed_key_types_match_linear_scan() {
        let mut pairs: Vec<(Value, Value)> = vec![
            (Value::int(1), Value::str("int-one")),
            (Value::Bool(true), Value::str("bool-true")),
            (Value::str("1"), Value::str("str-one")),
            (Value::float(-0.0), Value::str("neg-zero")),
            (Value::list(vec![Value::int(1), Value::str("x")]), Value::str("list")),
            (Value::None, Value::str("none")),
            (Value::bytes(b"1".to_vec()), Value::str("bytes")),
        ];
        for i in 0..30 {
            pairs.push((Value::str_owned(format!("pad{i}")), Value::int(i)));
        }
        let m = raw_map(pairs);
        let linear = m.map_pairs().expect("map").clone();
        // int 1 and float 1.0 are the same key; bool true, "1" and
        // b"1" are different keys from it and from each other.
        for (key, expected) in [
            (Value::int(1), Some("int-one")),
            (Value::float(1.0), Some("int-one")),
            (Value::Bool(true), Some("bool-true")),
            (Value::str("1"), Some("str-one")),
            (Value::int(0), Some("neg-zero")),
            (Value::float(0.0), Some("neg-zero")),
            (Value::list(vec![Value::float(1.0), Value::str("x")]), Some("list")),
            (Value::None, Some("none")),
            (Value::bytes(b"1".to_vec()), Some("bytes")),
        ] {
            assert_eq!(m.map_get(&key).map(|v| v.clone()), expected.map(Value::str), "key {}", key.repr());
            assert_eq!(m.map_get(&key), map_get(&linear, &key), "linear parity for {}", key.repr());
            assert_eq!(m.map_position(&key), map_position(&linear, &key), "position parity for {}", key.repr());
        }
        assert_eq!(m.map_get(&Value::int(2)), None);
        assert_eq!(m.map_get(&Value::str("true")), None);
    }

    #[test]
    fn map_index_maintained_insert_remove_clear() {
        let mut m = int_map(64);
        assert!(m.map_get(&Value::int(63)).is_some());
        let (entries, _, _) = ready_stats(&m).expect("ready");
        assert_eq!(entries, 64);
        // Append maintains the Ready index in place (no rebuild:
        // the entry count grows by exactly one).
        m.map_insert(Value::int(1000), Value::str("new")).unwrap();
        assert_eq!(ready_stats(&m).expect("ready").0, entries + 1);
        assert_eq!(m.map_get(&Value::int(1000)), Some(&Value::str("new")));
        assert_eq!(m.map_position(&Value::int(1000)), Some(64));
        // Replace keeps the entry count and the position.
        m.map_insert(Value::int(1000), Value::str("newer")).unwrap();
        assert_eq!(ready_stats(&m).expect("ready").0, entries + 1);
        assert_eq!(m.map_get(&Value::int(1000)), Some(&Value::str("newer")));
        // Remove returns the value, discards the index, and the
        // next search rebuilds over the shifted positions.
        assert_eq!(m.map_remove(&Value::int(0)).unwrap(), Some(Value::int(0)));
        assert_eq!(ready_stats(&m), None);
        assert_eq!(m.map_get(&Value::int(1)), Some(&Value::int(10)));
        assert_eq!(m.map_position(&Value::int(1)), Some(0), "shifted after removal");
        assert_eq!(ready_stats(&m).expect("rebuilt").0, 64);
        assert_eq!(m.map_remove(&Value::int(424242)).unwrap(), None);
        // Clear discards everything; the map stays usable.
        m.map_clear().unwrap();
        assert_eq!(m.map_pairs().expect("map").len(), 0);
        assert_eq!(ready_stats(&m), None);
        m.map_insert(Value::str("again"), Value::int(1)).unwrap();
        assert_eq!(m.map_get_str("again"), Some(&Value::int(1)));
    }

    #[test]
    fn map_index_cow_alias_isolation_and_escape_hatch() {
        let mut base = int_map(64);
        assert!(base.map_get(&Value::int(63)).is_some(), "build base index");
        let mut alias = base.clone();
        // Mutating the alias (COW) must not disturb the base pairs,
        // order, or values -- and the alias stays correct through
        // its own lazy rebuild.
        alias.map_insert(Value::int(63), Value::str("alias")).unwrap();
        alias.map_insert(Value::int(5000), Value::int(1)).unwrap();
        assert_eq!(alias.map_remove(&Value::int(0)).unwrap(), Some(Value::int(0)));
        assert_eq!(base.map_get(&Value::int(63)), Some(&Value::int(630)));
        assert_eq!(base.map_get(&Value::int(5000)), None);
        assert_eq!(base.map_position(&Value::int(0)), Some(0));
        assert_eq!(base.map_pairs().expect("map").len(), 64);
        assert_eq!(alias.map_get(&Value::int(63)), Some(&Value::str("alias")));
        assert_eq!(alias.map_get(&Value::int(0)), None);
        assert_eq!(alias.map_position(&Value::int(1)), Some(0));
        // The raw make_map_mut escape hatch discards the index
        // before handing out the Vec, so direct mutation through it
        // (push/remove/assign) can never stale the index.
        {
            let pairs = base.make_map_mut().unwrap();
            pairs.push((Value::int(777), Value::str("raw")));
            pairs.remove(0);
            pairs[0].1 = Value::str("raw-assigned");
        }
        assert_eq!(ready_stats(&base), None, "escape hatch must discard");
        assert_eq!(base.map_get(&Value::int(777)), Some(&Value::str("raw")));
        assert_eq!(base.map_get(&Value::int(1)), Some(&Value::str("raw-assigned")));
        assert_eq!(base.map_get(&Value::int(0)), None);
    }

    #[test]
    fn map_index_nonindexable_keys_fall_back_to_linear() {
        use crate::host::HostType;

        struct EqBox {
            v: i64,
        }
        let descriptor = HostType::<EqBox>::new("eqbox")
            .value_equality(|a: &EqBox, b: &EqBox| a.v == b.v, |b: &EqBox| b.v as u64)
            .build()
            .expect("eqbox descriptor");
        let a_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap a");
        let b_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap b");
        let mut pairs: Vec<(Value, Value)> = (0..20)
            .map(|i| (Value::int(i), Value::int(i * 2)))
            .collect();
        pairs.push((a_host.clone(), Value::str("x")));
        let m = raw_map(pairs);
        // Host keys are not indexable: the map records Unsupported
        // and every search (host or int) takes the linear path with
        // descriptor equality intact.
        assert_eq!(m.map_get(&a_host), Some(&Value::str("x")));
        // A host search key is itself non-indexable, so it takes
        // the linear path without building; an int-key search
        // builds and records Unsupported.
        assert_eq!(m.map_get(&Value::int(0)), Some(&Value::int(0)));
        assert!(map_index_unsupported(&m));
        assert_eq!(m.map_get(&b_host), Some(&Value::str("x")), "descriptor-equal distinct handle");
        assert_eq!(m.map_get(&Value::int(19)), Some(&Value::int(38)));
        assert_eq!(m.map_get(&Value::int(99)), None);
        // Appending a host key to a Ready map demotes it, and the
        // host entry stays findable linearly.
        let mut m2 = int_map(64);
        assert!(m2.map_get(&Value::int(1)).is_some());
        assert!(!map_index_unsupported(&m2));
        m2.map_insert(a_host.clone(), Value::str("hosted")).unwrap();
        assert!(map_index_unsupported(&m2));
        assert_eq!(m2.map_get(&a_host), Some(&Value::str("hosted")));
        assert_eq!(m2.map_get(&Value::int(63)), Some(&Value::int(630)));
        // NaN keys in a raw map: hash is None, search never matches
        // (NaN != NaN) and other entries still resolve linearly.
        let mut pairs: Vec<(Value, Value)> = (0..20)
            .map(|i| (Value::int(i), Value::int(i)))
            .collect();
        pairs.push((Value::float(f64::NAN), Value::int(1)));
        let raw_nan = raw_map(pairs);
        assert_eq!(raw_nan.map_get(&Value::float(f64::NAN)), None);
        assert_eq!(raw_nan.map_get(&Value::int(20)), None);
        assert_eq!(raw_nan.map_get(&Value::int(5)), Some(&Value::int(5)));
        assert!(map_index_unsupported(&raw_nan));
    }

    #[test]
    fn map_index_shared_mutation_search_does_not_build() {
        // A maintained mutation on a shared payload must not build
        // an index on the shared original: the COW clone would drop
        // it, and the allocation would be charged to the clone
        // (cow_capacity_allocations counts shared set-new-key as
        // exactly buffer + Rc box). The search falls back to linear
        // (or an existing index); a later read builds lazily.
        let base = int_map(64);
        let mut alias = base.clone();
        alias.map_insert(Value::int(999), Value::int(1)).unwrap();
        assert_eq!(ready_stats(&base), None, "shared set must not build on the base");
        assert_eq!(ready_stats(&alias), None, "clone starts with no index");
        assert_eq!(alias.map_get(&Value::int(999)), Some(&Value::int(1)));
        assert!(ready_stats(&alias).is_some(), "read on the unique clone builds");
        assert_eq!(ready_stats(&base), None, "base still untouched");
        assert_eq!(alias.map_remove(&Value::int(999)).unwrap(), Some(Value::int(1)));
        assert_eq!(ready_stats(&alias), None, "remove discards without rebuilding");
        assert_eq!(ready_stats(&base), None);
    }

    #[test]
    fn map_index_large_equality_unchanged() {
        // Permuted large maps are equal; a changed value or key is
        // not; the side-index build on lookup must not perturb
        // equality (it is not consulted by PartialEq).
        let a = int_map(300);
        let mut reversed: Vec<(Value, Value)> =
            a.map_pairs().expect("map").iter().rev().cloned().collect();
        let b = Value::map(reversed.clone()).expect("valid");
        assert_eq!(a, b);
        assert!(a.map_get(&Value::int(299)).is_some());
        assert_eq!(a, b, "equality after index build");
        reversed[0].1 = Value::str("changed");
        let c = Value::map(reversed).expect("valid");
        assert_ne!(a, c);
    }

    #[test]
    fn validate_map_key_error_message_and_line() {
        let err = validate_map_key(&Value::list(vec![nan()]), 7).unwrap_err();
        assert_eq!(err.msg(), "cannot use NaN as a map key");
        assert_eq!(err.kind(), "value");
        assert_eq!(err.line(), 7);
        assert!(validate_map_key(&Value::str("a"), 7).is_ok());
        assert!(validate_map_key(&raw_map(vec![(Value::str("a"), nan())]), 1).is_err());
    }

    #[test]
    fn cell_identity_display_and_nan_safety() {
        let c = Value::cell(Value::int(1));
        let same = c.clone();
        let other = Value::cell(Value::int(1));
        assert_eq!(c.type_name(), "cell");
        assert!(c.truthy());
        assert_eq!(format!("{}", c), "<cell>");
        assert_eq!(c.repr(), "<cell>");
        assert_eq!(c, same);
        assert_ne!(c, other);
        // Self-referential cells: display, Debug, equality, and NaN scans
        // must terminate without descending into the interior.
        if let Value::Cell(cell) = &c {
            cell.set(Value::list(vec![c.clone()]));
        }
        assert_eq!(format!("{}", c), "<cell>");
        assert!(format!("{:?}", c).contains("<cell>"));
        assert_eq!(c, same);
        assert!(validate_map_key(&c, 1).is_ok());
        // A cell holding NaN is still a safe key by identity.
        let nan_cell = Value::cell(nan());
        assert!(!contains_nan(&nan_cell));
        assert!(validate_map_key(&nan_cell, 1).is_ok());
        assert!(!contains_nan(&Value::list(vec![nan_cell])));
    }

    #[test]
    fn task_handle_semantics() {
        let t = Value::task(7);
        let same = t.clone();
        let other = Value::task(7);
        assert_eq!(t.type_name(), "task");
        assert!(t.truthy());
        assert_eq!(format!("{}", t), "<task>");
        assert_eq!(t.repr(), "<task>");
        assert_eq!(format!("{:?}", TaskVal::new(7)), "<task>");
        assert!(format!("{:?}", t).contains("<task>"));
        assert_eq!(t, same);
        assert_ne!(t, other);
        assert_ne!(t, Value::channel(7));
        assert_eq!(Value::list(vec![t.clone()]).repr(), "[<task>]");
        let xs = Value::list(vec![t.clone()]);
        let ys = xs.clone();
        if let (Value::List(a), Value::List(b)) = (&xs, &ys) {
            assert!(matches!(&a[0], Value::Task(rc) if matches!(&b[0], Value::Task(rc2) if Rc::ptr_eq(rc, rc2))));
        } else {
            panic!("expected lists");
        }
        assert!(!contains_nan(&t));
        assert!(!contains_nan(&Value::list(vec![t.clone(), Value::channel(1)])));
        assert!(contains_nan(&Value::list(vec![t.clone(), nan()])));
        assert!(validate_map_key(&t, 1).is_ok());
        let m = Value::map(vec![(t.clone(), Value::int(1)), (Value::channel(7), Value::int(2))])
            .expect("task/channel are valid map keys");
        assert_eq!(m.repr(), "{<task>: 1, <channel>: 2}");
        let pairs = m.map_pairs().expect("map");
        assert_eq!(map_get(pairs, &same), Some(&Value::int(1)));
        assert_eq!(map_get(pairs, &other), None);
        assert_eq!(map_get(pairs, &Value::channel(7)), None);
        if let Value::Task(rc) = &t {
            assert_eq!(rc.id, 7);
        } else {
            panic!("expected task");
        }
    }

    #[test]
    fn channel_handle_semantics() {
        let ch = Value::channel(3);
        let same = ch.clone();
        let other = Value::channel(3);
        assert_eq!(ch.type_name(), "channel");
        assert!(ch.truthy());
        assert_eq!(format!("{}", ch), "<channel>");
        assert_eq!(ch.repr(), "<channel>");
        assert_eq!(format!("{:?}", ChannelVal::new(3)), "<channel>");
        assert!(format!("{:?}", ch).contains("<channel>"));
        assert_eq!(ch, same);
        assert_ne!(ch, other);
        // Independently materialized handles wrapping the same shared core
        // are the same channel (identity is the Arc, not the Rc wrapper or id).
        let rematerialized = Value::channel_with_shared(ch.as_channel_shared().expect("channel shared core"));
        assert_eq!(ch, rematerialized);
        assert_ne!(rematerialized, other);
        if let (Value::Channel(a), Value::Channel(b)) = (&ch, &rematerialized) {
            assert!(std::sync::Arc::ptr_eq(a.shared(), b.shared()));
            assert!(!Rc::ptr_eq(a, b));
        } else { panic!("expected channels"); }
        assert_ne!(ch, Value::task(3));
        assert_eq!(Value::list(vec![ch.clone()]).repr(), "[<channel>]");
        assert!(!contains_nan(&ch));
        assert!(validate_map_key(&ch, 1).is_ok());
        let m = Value::map(vec![(ch.clone(), Value::str("q"))]).expect("channel is a valid map key");
        let pairs = m.map_pairs().expect("map");
        assert_eq!(map_get(pairs, &same), Some(&Value::str("q")));
        assert_eq!(map_get(pairs, &other), None);
        if let Value::Channel(rc) = &ch {
            assert_eq!(rc.id, 3);
        } else {
            panic!("expected channel");
        }
    }

    #[test]
    fn strval_metadata_inline_heap_cache_and_equality() {
        // #147: is_ascii is cached at construction and char_len is
        // cached on first use, across the inline/heap boundary
        // (16 bytes) and for both storage forms.
        let inline_non_ascii = StrVal::from_borrowed("é".repeat(8).as_str()); // 16 bytes
        assert!(!inline_non_ascii.is_ascii());
        assert_eq!(inline_non_ascii.byte_len(), 16);
        assert_eq!(inline_non_ascii.char_len(), 8);
        assert_eq!(inline_non_ascii.char_len(), 8, "cached scalar count must be stable");
        let heap_non_ascii = StrVal::from_borrowed("é".repeat(9).as_str()); // 18 bytes
        assert!(!heap_non_ascii.is_ascii());
        assert_eq!(heap_non_ascii.char_len(), 9);
        assert_eq!(heap_non_ascii.char_len(), 9);
        let heap_ascii = StrVal::from_owned("a".repeat(100));
        assert!(heap_ascii.is_ascii());
        assert_eq!(heap_ascii.char_len(), 100);
        let empty = StrVal::from_borrowed("");
        assert!(empty.is_ascii());
        assert_eq!(empty.char_len(), 0);
        // Inline and heap forms of identical content compare/hash
        // equal, and Values built either way are equal with equal
        // value_equality_hash (map-key contract).
        let text = "héllo wörld, thïs is a longer string";
        let borrowed = Value::str(text);
        let owned = Value::str_owned(String::from(text));
        assert_eq!(borrowed, owned);
        assert_eq!(value_equality_hash(&borrowed), value_equality_hash(&owned));
        assert_eq!(StrVal::from_borrowed(text), StrVal::from_owned(String::from(text)));
        assert_eq!(format!("{}", borrowed), text);
        assert_eq!(borrowed.repr(), format!("{text:?}"));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Value>(), 24, "Value size must stay 24 bytes under Rc<StrVal> (#147)");
        println!("size_of::<Value>()={} size_of::<StrVal>()={}", std::mem::size_of::<Value>(), std::mem::size_of::<StrVal>());
    }

    #[test]
    fn type_name_borrowed_and_interned_value_for_every_variant() {
        use crate::host::{Arity, HostContext, HostType, NativeResult};

        fn dummy_native(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
            Ok(Value::None)
        }

        let vm_function = Value::VmFunction(Rc::new(VmFunctionVal {
            name: None,
            proto_id: 0,
            captures: Captures::Empty,
            module_id: 0,
            module_identity: None,
            interpreter_id: 0,
        }));
        let native_function = Value::NativeFunction(Rc::new(NativeFnVal::new_sync(
            "m",
            "f",
            Arity::exact(0),
            dummy_native,
            0,
        )));
        let host = HostType::<i64>::new("thing").wrap(7).expect("host value");
        let record_type = Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()]));
        let enum_type = Rc::new(EnumTypeVal::new(
            "Color",
            vec![EnumVariantVal::new("Red", vec![])],
        ));

        let cases: Vec<(Value, &str)> = vec![
            (Value::None, "none"),
            (Value::Bool(true), "bool"),
            (Value::int(1), "number"),
            (Value::float(1.5), "number"),
            (Value::str("x"), "string"),
            (Value::bytes(vec![1, 2]), "bytes"),
            (Value::list(vec![Value::int(1)]), "list"),
            (raw_map(vec![(Value::int(1), Value::int(2))]), "map"),
            (vm_function, "function"),
            (native_function, "function"),
            (Value::Builtin("print".to_string()), "function"),
            (Value::BuiltinRef("print"), "function"),
            (host, "host"),
            (Value::cell(Value::int(1)), "cell"),
            (Value::task(1), "task"),
            (Value::channel(1), "channel"),
            (
                Value::Module(Rc::new(ModuleVal {
                    id: 0,
                    display: "m".to_string(),
                    identity: "file:m".to_string(),
                    interpreter_id: 0,
                })),
                "module",
            ),
            (Value::error("kind", "msg"), "error"),
            (Value::EnumType(enum_type.clone()), "type"),
            (Value::RecordType(record_type.clone()), "type"),
            (record_value("Point", &["x"], vec![Value::int(1)]), "Point"),
            (
                Value::EnumValue(Rc::new(EnumVal::new(enum_type, "Red", vec![]))),
                "Color",
            ),
        ];
        for (value, expected) in &cases {
            assert_eq!(value.type_name(), *expected, "type_name for {value:?}");
            assert_eq!(
                value.type_name_value(),
                Value::str(*expected),
                "type_name_value for {value:?}"
            );
        }

        // Static labels share one interned payload per label: two
        // distinct values with the same static type name return the
        // identical Rc<str> allocation, while a dynamic name equal
        // to a static label (a record type named "number") is not
        // interned and returns a fresh payload.
        let number_a = Value::int(1).type_name_value();
        let number_b = Value::float(2.5).type_name_value();
        match (&number_a, &number_b) {
            (Value::Str(a), Value::Str(b)) => assert!(Rc::ptr_eq(a, b)),
            other => panic!("expected interned strings, got {other:?}"),
        }
        let dynamic_number = record_value("number", &[], vec![]).type_name_value();
        match (&dynamic_number, &number_a) {
            (Value::Str(a), Value::Str(b)) => assert!(!Rc::ptr_eq(a, b)),
            other => panic!("expected distinct payloads, got {other:?}"),
        }
    }
    #[test]
    fn char_str_caches_ascii_and_falls_back_for_non_ascii() {
        // Every ASCII scalar (including NUL and DEL) round-trips to
        // exactly that one-char string, and two calls for the same
        // ASCII char on this thread share the one cached payload
        // (Rc::ptr_eq), which is what makes warmed indexing /
        // iteration allocation-free per char (#146). This test runs
        // on a single harness thread, so the thread-local cache it
        // observes is its own.
        for code in 0u8..=0x7f {
            let ch = code as char;
            let first = Value::char_str(ch);
            let second = Value::char_str(ch);
            assert_eq!(first, Value::str(&ch.to_string()), "char_str({code:?})");
            match (&first, &second) {
                (Value::Str(a), Value::Str(b)) => {
                    assert!(Rc::ptr_eq(a, b), "ASCII char {code} must share its cached payload")
                }
                other => panic!("expected strings, got {other:?}"),
            }
        }
        // Distinct ASCII chars never share a payload (no aliasing of
        // different contents), and non-ASCII scalars are exact but
        // uncached: each call returns a fresh payload, so the cache
        // stays bounded at the 128 ASCII entries per thread.
        let a = Value::char_str('a');
        let b = Value::char_str('b');
        match (&a, &b) {
            (Value::Str(x), Value::Str(y)) => assert!(!Rc::ptr_eq(x, y)),
            other => panic!("expected strings, got {other:?}"),
        }
        for ch in ['\u{e9}', '\u{20ac}', '\u{1f600}', '\u{301}'] {
            let first = Value::char_str(ch);
            let second = Value::char_str(ch);
            assert_eq!(first, second);
            assert_eq!(first, Value::str(&ch.to_string()));
            match (&first, &second) {
                (Value::Str(x), Value::Str(y)) => {
                    assert!(!Rc::ptr_eq(x, y), "non-ASCII {ch:?} must not be cached")
                }
                other => panic!("expected strings, got {other:?}"),
            }
        }
    }

    fn record_value(name: &str, field_names: &[&str], values: Vec<Value>) -> Value {
        Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal::new(name, field_names.iter().map(|f| f.to_string()).collect())),
            fields: values,
        }))
    }

    fn enum_value(name: &str, variant: &str, fields: Vec<(&str, Value)>) -> Value {
        Value::EnumValue(Rc::new(EnumVal::new(
            Rc::new(EnumTypeVal::new(
                name,
                vec![EnumVariantVal::new(variant, fields.iter().map(|(n, _)| n.to_string()).collect())],
            )),
            variant,
            fields.into_iter().map(|(n, v)| (n.to_string(), v)).collect(),
        )))
    }

    #[test]
    fn record_field_lookup_linear_and_hashed_paths_149() {
        // Sizes straddling RECORD_LINEAR_FIELD_LIMIT (4): 0..=4 take
        // the linear scan, 5+ take the cheap-hash index. Every
        // declared name resolves to its declaration index and
        // undeclared names (incl. empty and near-miss) miss.
        for n in [0usize, 1, 2, 4, 5, 8, 16, 64] {
            let fields: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
            let typ = RecordTypeVal::new("T", fields.clone());
            for (i, f) in fields.iter().enumerate() {
                assert_eq!(typ.field_position(f), Some(i), "n={n} field={f}");
            }
            assert_eq!(typ.field_position("nope"), None, "n={n}");
            assert_eq!(typ.field_position(""), None, "n={n}");
            assert_eq!(typ.field_position("f"), None, "n={n}");
            assert_eq!(typ.field_position("f9999"), None, "n={n}");
        }
        // Repeated declarations: first wins on BOTH paths.
        let dup_small = RecordTypeVal::new("D", vec!["x".into(), "x".into(), "y".into()]);
        assert_eq!(dup_small.field_position("x"), Some(0));
        assert_eq!(dup_small.field_position("y"), Some(2));
        let dup_large = RecordTypeVal::new(
            "D",
            vec!["x".into(), "a".into(), "b".into(), "c".into(), "x".into(), "y".into()],
        );
        assert_eq!(dup_large.field_position("x"), Some(0));
        assert_eq!(dup_large.field_position("y"), Some(5));
        assert_eq!(dup_large.field_position("z"), None);
        // Unicode and empty declared names resolve on both paths
        // (script identifiers are ASCII; host-built types may carry
        // any name, and the hasher mixes raw UTF-8 bytes).
        let uni_small = RecordTypeVal::new("U", vec!["café".into(), "π".into(), "".into()]);
        assert_eq!(uni_small.field_position("café"), Some(0));
        assert_eq!(uni_small.field_position("π"), Some(1));
        assert_eq!(uni_small.field_position(""), Some(2));
        let uni_large = RecordTypeVal::new(
            "U",
            vec![
                "a".into(),
                "café".into(),
                "naïve_α".into(),
                "フィールド".into(),
                "tail".into(),
                "".into(),
            ],
        );
        assert_eq!(uni_large.field_position("café"), Some(1));
        assert_eq!(uni_large.field_position("naïve_α"), Some(2));
        assert_eq!(uni_large.field_position("フィールド"), Some(3));
        assert_eq!(uni_large.field_position(""), Some(5));
        assert_eq!(uni_large.field_position("cafe"), None);
        // Nominal identity: two allocations with the same name and
        // fields are distinct types whose lookups agree.
        let a = Rc::new(RecordTypeVal::new("P", vec!["x".into()]));
        let b = Rc::new(RecordTypeVal::new("P", vec!["x".into()]));
        assert!(!Rc::ptr_eq(&a, &b));
        assert_eq!(a.field_position("x"), b.field_position("x"));
        let rec = Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal::new(
                "W",
                (0..8).map(|i| format!("f{i}")).collect(),
            )),
            fields: (0..8).map(|i| Value::int(i)).collect(),
        }));
        assert_eq!(rec.record_field_position("f7"), Some(7));
        assert_eq!(rec.record_field_position("f8"), None);
    }

    #[test]
    fn descriptor_indexes_first_wins_and_enum_field_fallback_48() {
        // Record descriptor: first declaration wins for a repeated
        // name, matching the former position scan (#48).
        let typ = RecordTypeVal::new("R", vec!["x".to_string(), "x".to_string(), "y".to_string()]);
        assert_eq!(typ.field_position("x"), Some(0));
        assert_eq!(typ.field_position("y"), Some(2));
        assert_eq!(typ.field_position("z"), None);
        let wide_fields: Vec<String> = (0..64).map(|i| format!("f{i}")).collect();
        let wide_typ = RecordTypeVal::new("W", wide_fields.clone());
        for (index, name) in wide_fields.iter().enumerate() {
            assert_eq!(wide_typ.field_position(name), Some(index));
        }
        let rec = Value::Record(Rc::new(RecordVal {
            typ: Rc::new(RecordTypeVal::new("R", vec!["x".to_string(), "x".to_string(), "y".to_string()])),
            fields: vec![Value::int(1), Value::int(2), Value::int(3)],
        }));
        assert_eq!(rec.record_field_position("y"), Some(2));
        assert_eq!(rec.record_field_position("z"), None);
        assert_eq!(Value::int(1).record_field_position("x"), None);

        // Enum descriptors: first variant/field declaration wins,
        // matching the former find scans.
        let decl = EnumTypeVal::new("E", vec![
            EnumVariantVal::new("V", vec!["x".to_string()]),
            EnumVariantVal::new("V", vec!["y".to_string()]),
        ]);
        assert_eq!(decl.variant_position("V"), Some(0));
        assert_eq!(decl.variant("V").map(|v| v.field_position("x")), Some(Some(0)));
        assert_eq!(decl.variant("V").map(|v| v.field_position("y")), Some(None));
        assert!(decl.variant("missing").is_none());

        // Enum values stored in declaration order (every in-workspace
        // construction path) resolve each field through the declared
        // index; a host-constructed out-of-order value falls back to
        // the by-name find.
        let fields: Vec<String> = (0..64).map(|i| format!("f{i}")).collect();
        let enum_type = Rc::new(EnumTypeVal::new("W", vec![EnumVariantVal::new("V", fields.clone())]));
        let ev = EnumVal::new(enum_type.clone(), "V", fields.iter().enumerate().map(|(i, name)| (name.clone(), Value::int(i as i64))).collect());
        for (index, name) in fields.iter().enumerate() {
            assert_eq!(ev.field_value(name), Some(&Value::int(index as i64)));
        }
        assert_eq!(ev.field_value("nope"), None);
        let reversed_pairs: Vec<(String, Value)> = ev.iter_fields().map(|(n, v)| (n.to_string(), v.clone())).collect();
        let reversed = EnumVal::new(enum_type.clone(), "V", reversed_pairs.into_iter().rev().collect());
        assert_eq!(reversed.field_value("f0"), Some(&Value::int(0)));
        assert_eq!(reversed.field_value("f63"), Some(&Value::int(63)));
        assert_eq!(reversed.field_value("nope"), None);
        let undeclared_pairs: Vec<(String, Value)> = ev.iter_fields().map(|(n, v)| (n.to_string(), v.clone())).collect();
        let undeclared = EnumVal::new(enum_type, "Nope", undeclared_pairs);
        assert_eq!(undeclared.field_value("f1"), Some(&Value::int(1)));
        // F1 regression (#48 review): deviating duplicate stored names
        // keep exact first-match semantics; the declared index alone
        // would pick the second b.
        let ab_type = Rc::new(EnumTypeVal::new("AB", vec![EnumVariantVal::new("V", vec!["a".to_string(), "b".to_string()])]));
        let dup_stored = EnumVal::new(ab_type.clone(), "V", vec![("b".to_string(), Value::int(3)), ("b".to_string(), Value::int(4))]);
        assert_eq!(dup_stored.field_value("b"), Some(&Value::int(3)));
        assert_eq!(dup_stored.field_value("a"), None);
        // Shorter and longer stored lists, and an undeclared stored name.
        let short = EnumVal::new(ab_type.clone(), "V", vec![("a".to_string(), Value::int(1))]);
        assert_eq!(short.field_value("a"), Some(&Value::int(1)));
        assert_eq!(short.field_value("b"), None);
        let long = EnumVal::new(ab_type.clone(), "V", vec![("a".to_string(), Value::int(1)), ("b".to_string(), Value::int(2)), ("z".to_string(), Value::int(9))]);
        assert_eq!(long.field_value("b"), Some(&Value::int(2)));
        assert_eq!(long.field_value("z"), Some(&Value::int(9)));
        let undeclared_name = EnumVal::new(ab_type, "V", vec![("a".to_string(), Value::int(1)), ("z".to_string(), Value::int(9))]);
        assert_eq!(undeclared_name.field_value("z"), Some(&Value::int(9)));
        assert_eq!(undeclared_name.field_value("b"), None);
        // Degenerate declared duplicates: stored sequence equals the
        // declared sequence, so the indexed path returns the first.
        let dup_decl_type = Rc::new(EnumTypeVal::new("DD", vec![EnumVariantVal::new("V", vec!["x".to_string(), "x".to_string()])]));
        let dup_decl = EnumVal::new(dup_decl_type, "V", vec![("x".to_string(), Value::int(1)), ("x".to_string(), Value::int(2))]);
        assert_eq!(dup_decl.field_value("x"), Some(&Value::int(1)));    }
    #[test]
    fn enum_cross_representation_eq_hash_repr_and_map_key_100() {
        let enum_type = Rc::new(EnumTypeVal::new("AB", vec![
            EnumVariantVal::new("V", vec!["a".to_string(), "b".to_string()]),
            EnumVariantVal::new("U", vec![]),
        ]));
        // Declared via the hot-path constructor and via host ::new
        // with a declared-matching sequence (both classify Declared).
        let declared = EnumVal::new_declared(enum_type.clone(), 0, vec![Value::int(1), Value::int(2)]);
        let host_declared = EnumVal::new(enum_type.clone(), "V", vec![("a".to_string(), Value::int(1)), ("b".to_string(), Value::int(2))]);
        assert!(declared.is_declared() && host_declared.is_declared());
        assert_eq!(declared.variant_index(), Some(0));
        assert_eq!(host_declared.variant_index(), Some(0));
        // Custom storage with the identical normalized sequence.
        // Public ::new classifies matching sequences as Declared, so
        // this representation is built directly here; normalization
        // must still make it equal/hash-equal to Declared (#100).
        let custom = EnumVal {
            enum_type: enum_type.clone(),
            storage: EnumStorage::Custom {
                variant: Rc::from("V"),
                fields: vec![("a".to_string(), Value::int(1)), ("b".to_string(), Value::int(2))],
            },
        };
        assert!(!custom.is_declared());
        assert_eq!(custom.variant_index(), None);
        assert_eq!(custom.variant(), "V");
        let dv = Value::EnumValue(Rc::new(declared));
        let hv = Value::EnumValue(Rc::new(host_declared));
        let cv = Value::EnumValue(Rc::new(custom));
        assert_eq!(dv, cv);
        assert_eq!(cv, dv);
        assert_eq!(dv, hv);
        assert_eq!(value_equality_hash(&dv), value_equality_hash(&cv));
        assert_eq!(value_equality_hash(&dv), value_equality_hash(&hv));
        // Map-key interchangeability across representations.
        let map = Value::map(vec![(dv.clone(), Value::str("hit"))]).expect("map");
        match &map {
            Value::Map(pairs) => {
                assert_eq!(map_get(pairs, &cv), Some(&Value::str("hit")));
                assert_eq!(map_get(pairs, &hv), Some(&Value::str("hit")));
            }
            other => panic!("expected map, got {}", other.repr()),
        }
        // Repr/Display/render byte-identical across representations.
        assert_eq!(dv.repr(), "AB.V { a: 1, b: 2 }");
        assert_eq!(cv.repr(), dv.repr());
        assert_eq!(hv.repr(), dv.repr());
        assert_eq!(format!("{}", cv), dv.repr());
        if let Value::EnumValue(ev) = &cv {
            assert_eq!(ev.render(), dv.repr());
            assert_eq!(ev.field_value("a"), Some(&Value::int(1)));
            assert_eq!(ev.field_value("b"), Some(&Value::int(2)));
            assert_eq!(ev.field_count(), 2);
            assert_eq!(ev.field_at(1), Some(("b", &Value::int(2))));
            let names: Vec<&str> = ev.iter_fields().map(|(n, _)| n).collect();
            assert_eq!(names, vec!["a", "b"]);
        } else { panic!("expected enum value"); }
        // A deviating Custom order is a different normalized sequence.
        let reordered = EnumVal::new(enum_type.clone(), "V", vec![("b".to_string(), Value::int(2)), ("a".to_string(), Value::int(1))]);
        assert!(!reordered.is_declared());
        assert_ne!(Value::EnumValue(Rc::new(reordered)), dv);
        // Nullary Declared vs Custom with an empty normalized sequence.
        let null_declared = Value::EnumValue(Rc::new(EnumVal::new_declared(enum_type.clone(), 1, Vec::new())));
        let null_custom = Value::EnumValue(Rc::new(EnumVal {
            enum_type: enum_type.clone(),
            storage: EnumStorage::Custom { variant: Rc::from("U"), fields: vec![] },
        }));
        assert_eq!(null_declared, null_custom);
        assert_eq!(value_equality_hash(&null_declared), value_equality_hash(&null_custom));
        assert_eq!(null_declared.repr(), "AB.U");
        assert_eq!(null_custom.repr(), "AB.U");
        // Duplicate variant slots with the same name/fields normalize
        // equal (former variant-string semantics), unlike raw indices.
        let dup_type = Rc::new(EnumTypeVal::new("D", vec![
            EnumVariantVal::new("V", vec!["x".to_string()]),
            EnumVariantVal::new("V", vec!["x".to_string()]),
        ]));
        let slot0 = Value::EnumValue(Rc::new(EnumVal::new_declared(dup_type.clone(), 0, vec![Value::int(7)])));
        let slot1 = Value::EnumValue(Rc::new(EnumVal::new_declared(dup_type, 1, vec![Value::int(7)])));
        assert_eq!(slot0, slot1);
        assert_eq!(value_equality_hash(&slot0), value_equality_hash(&slot1));
        assert_eq!(slot0.repr(), slot1.repr());
        // Storage shrank from the pre-#100 64 bytes.
        assert!(std::mem::size_of::<EnumVal>() < 64, "EnumVal size {} must be < pre-#100 64", std::mem::size_of::<EnumVal>());
    }
    struct CountingWriter {
        bytes: usize,
        calls: usize,
    }

    impl fmt::Write for CountingWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.calls += 1;
            self.bytes += s.len();
            Ok(())
        }
    }

    struct CappedWriter {
        out: String,
        chars: usize,
        limit: usize,
    }

    impl fmt::Write for CappedWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for ch in s.chars() {
                if self.chars >= self.limit {
                    return Err(fmt::Error);
                }
                self.out.push(ch);
                self.chars += 1;
            }
            Ok(())
        }
    }

    #[test]
    fn repr_and_display_byte_for_byte_containers_and_leaves() {
        // Leaves: repr and Display agree except strings and errors,
        // whose nested (quoted) and top-level (raw) forms differ.
        assert_eq!(Value::None.repr(), "none");
        assert_eq!(format!("{}", Value::None), "none");
        assert_eq!(Value::Bool(true).repr(), "true");
        assert_eq!(Value::int(-3).repr(), "-3");
        assert_eq!(Value::float(1.5).repr(), "1.5");
        assert_eq!(Value::Builtin("print".to_string()).repr(), "<builtin print>");
        assert_eq!(format!("{}", Value::BuiltinRef("print")), "<builtin print>");
        let record_type = Value::RecordType(Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()])));
        assert_eq!(record_type.repr(), "<record Point>");
        assert_eq!(format!("{}", record_type), "<record Point>");
        let enum_type = Value::EnumType(Rc::new(EnumTypeVal::new("Shape", vec![])));
        assert_eq!(format!("{}", enum_type), "<enum Shape>");
        let module = Value::Module(Rc::new(ModuleVal {
            id: 0,
            display: "foo".to_string(),
            identity: "foo".to_string(),
            interpreter_id: 0,
        }));
        assert_eq!(module.repr(), "<module foo>");

        // Strings: Display is raw; repr (and any nested rendering) is
        // the {:?}-quoted, escaped form.
        let text = "a\"b\\c\nd\te\u{1}€";
        let string = Value::str(text);
        assert_eq!(format!("{}", string), text);
        assert_eq!(string.repr(), "\"a\\\"b\\\\c\\nd\\te\\u{1}€\"");
        assert_eq!(
            Value::list(vec![string.clone()]).repr(),
            "[\"a\\\"b\\\\c\\nd\\te\\u{1}€\"]"
        );
        assert_eq!(format!("{}", Value::list(vec![string])), "[\"a\\\"b\\\\c\\nd\\te\\u{1}€\"]");

        // Empty containers.
        assert_eq!(Value::list(vec![]).repr(), "[]");
        assert_eq!(raw_map(vec![]).repr(), "{}");
        assert_eq!(record_value("Empty", &[], vec![]).repr(), "Empty {}");
        assert_eq!(enum_value("Shape", "None", vec![]).repr(), "Shape.None");
        assert_eq!(format!("{}", enum_value("Shape", "None", vec![])), "Shape.None");

        // Lists and maps: ", " between members, ": " in pairs, members
        // (map keys included) rendered in repr form, in stored order.
        let list = Value::list(vec![
            Value::int(1),
            Value::str("x"),
            Value::list(vec![Value::Bool(true), Value::None]),
            Value::cell(Value::int(9)),
        ]);
        assert_eq!(list.repr(), "[1, \"x\", [true, none], <cell>]");
        assert_eq!(format!("{}", list), "[1, \"x\", [true, none], <cell>]");
        let map = Value::map(vec![
            (Value::int(1), Value::str("b")),
            (Value::str("k"), Value::list(vec![Value::int(2)])),
            (Value::task(4), Value::channel(5)),
        ])
        .expect("valid map");
        assert_eq!(map.repr(), "{1: \"b\", \"k\": [2], <task>: <channel>}");
        assert_eq!(format!("{}", map), "{1: \"b\", \"k\": [2], <task>: <channel>}");

        // Records and enums: declaration field order, never sorted.
        let record = record_value("Point", &["y", "x"], vec![Value::int(2), Value::int(1)]);
        assert_eq!(record.repr(), "Point { y: 2, x: 1 }");
        assert_eq!(format!("{}", record), "Point { y: 2, x: 1 }");
        // Zip semantics pinned: the shorter of declared names and stored
        // values bounds the rendered fields.
        assert_eq!(record_value("R", &["a", "b", "c"], vec![Value::int(1)]).repr(), "R { a: 1 }");
        assert_eq!(
            record_value("R", &["a"], vec![Value::int(1), Value::int(2)]).repr(),
            "R { a: 1 }"
        );
        let enum_val = enum_value(
            "Shape",
            "Rect",
            vec![("h", Value::int(3)), ("w", Value::str("wide"))],
        );
        assert_eq!(enum_val.repr(), "Shape.Rect { h: 3, w: \"wide\" }");
        assert_eq!(format!("{}", enum_val), "Shape.Rect { h: 3, w: \"wide\" }");
        if let Value::EnumValue(ev) = &enum_val {
            assert_eq!(ev.render(), "Shape.Rect { h: 3, w: \"wide\" }");
        }
        let nested = Value::list(vec![enum_val, record_value("P", &["p"], vec![Value::task(1)])]);
        assert_eq!(nested.repr(), "[Shape.Rect { h: 3, w: \"wide\" }, P { p: <task> }]");
        assert_eq!(format!("{}", nested), "[Shape.Rect { h: 3, w: \"wide\" }, P { p: <task> }]");

        // Errors: repr quotes kind and message with {:?}; Display is
        // the raw message. Nested errors use the repr form.
        let error = Value::error("va\"l", "mes\nsage");
        assert_eq!(error.repr(), "error(\"va\\\"l\", \"mes\\nsage\")");
        assert_eq!(format!("{}", error), "mes\nsage");
        assert_eq!(
            Value::list(vec![error]).repr(),
            "[error(\"va\\\"l\", \"mes\\nsage\")]"
        );

        // Atomic cells/tasks/channels stay opaque in every container.
        let opaque = record_value(
            "Box",
            &["cell", "task", "channel"],
            vec![Value::cell(Value::int(1)), Value::task(2), Value::channel(3)],
        );
        assert_eq!(opaque.repr(), "Box { cell: <cell>, task: <task>, channel: <channel> }");
        assert_eq!(format!("{}", opaque), "Box { cell: <cell>, task: <task>, channel: <channel> }");
    }

    #[test]
    fn bytes_repr_and_display_escape_exactly() {
        assert_eq!(bytes_repr(&[]), "b\"\"");
        assert_eq!(bytes_repr(b"hi ~"), "b\"hi ~\"");
        assert_eq!(bytes_repr(&[b'\n', b'\r', b'\t', 92, b'"']), "b\"\\n\\r\\t\\\\\\\"\"");
        assert_eq!(
            bytes_repr(&[0x00, 0x1f, 0x7f, 0x80, 0xff, 0x0b]),
            "b\"\\x00\\x1f\\x7f\\x80\\xff\\x0b\""
        );
        // Every byte: 5 two-char escapes, the other 93 printable bytes
        // verbatim, and the remaining 158 bytes as four-char \xNN
        // (lowercase hex).
        let all: Vec<u8> = (0u8..=255).collect();
        let text = bytes_repr(&all);
        assert_eq!(text.len(), 3 + 5 * 2 + 93 + 158 * 4);
        assert!(text.starts_with("b\"\\x00\\x01"));
        assert!(text.ends_with("\\xfe\\xff\""));
        // Value repr and Display are the identical bytes text, nested too.
        let value = Value::bytes(vec![0x00, b'a', b'\n']);
        assert_eq!(value.repr(), "b\"\\x00a\\n\"");
        assert_eq!(format!("{}", value), "b\"\\x00a\\n\"");
        assert_eq!(Value::list(vec![value]).repr(), "[b\"\\x00a\\n\"]");
        let mut sink = String::new();
        write_bytes_repr(&[0x00, b'a'], &mut sink).unwrap();
        assert_eq!(sink, "b\"\\x00a\"");
    }

    #[test]
    fn deep_mixed_containers_repr_exact() {
        const DEPTH: usize = 600;
        let mut v = Value::int(7);
        let mut expected = "7".to_string();
        for i in 0..DEPTH {
            match i % 4 {
                0 => {
                    v = Value::list(vec![v]);
                    expected = format!("[{}]", expected);
                }
                1 => {
                    v = raw_map(vec![(Value::str("k"), v)]);
                    expected = format!("{{\"k\": {}}}", expected);
                }
                2 => {
                    v = record_value("R", &["f"], vec![v]);
                    expected = format!("R {{ f: {} }}", expected);
                }
                _ => {
                    v = enum_value("E", "V", vec![("f", v)]);
                    expected = format!("E.V {{ f: {} }}", expected);
                }
            }
        }
        assert_eq!(v.repr(), expected);
        assert_eq!(format!("{}", v), expected);
    }

    #[test]
    fn map_equality_order_insensitive_length_and_value_mismatch() {
        // Small (linear-path) maps: equality ignores pair order, but each
        // map keeps its own stored order for repr and iteration.
        let a = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::str("k"), Value::int(2)),
        ]);
        let b = raw_map(vec![
            (Value::str("k"), Value::int(2)),
            (Value::int(1), Value::str("a")),
        ]);
        assert_eq!(a, b);
        assert_eq!(b, a);
        assert_eq!(a.repr(), "{1: \"a\", \"k\": 2}");
        assert_eq!(b.repr(), "{\"k\": 2, 1: \"a\"}");
        let a_keys: Vec<Value> = a
            .map_pairs()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(a_keys, vec![Value::int(1), Value::str("k")]);

        // Indexed-path maps, permuted on one side.
        let forward: Vec<(Value, Value)> = (0..32)
            .map(|i| (Value::int(i), Value::int(i * 10)))
            .collect();
        let mut reversed = forward.clone();
        reversed.reverse();
        let (fa, fb) = (raw_map(forward), raw_map(reversed));
        assert_eq!(fa, fb);
        assert_eq!(fb, fa);
        assert_eq!(
            maps_equal_indexed(fa.map_pairs().unwrap(), fb.map_pairs().unwrap()),
            Some(true)
        );

        // Length mismatch, differing value, and missing key all fail in
        // both directions.
        let shorter = raw_map((0..24).map(|i| (Value::int(i), Value::int(i))).collect());
        let longer = raw_map((0..25).map(|i| (Value::int(i), Value::int(i))).collect());
        assert_ne!(shorter, longer);
        assert_ne!(longer, shorter);

        let mut differing = padded_pairs(vec![(Value::str("special"), Value::int(1))]);
        differing[3].1 = Value::int(-1);
        let differing = raw_map(differing);
        let plain = padded_map(vec![(Value::str("special"), Value::int(1))]);
        assert_ne!(plain, differing);
        assert_ne!(differing, plain);

        let mut missing = padded_pairs(vec![(Value::str("special"), Value::int(1))]);
        missing[3].0 = Value::str("absent-instead");
        let missing = raw_map(missing);
        assert_ne!(plain, missing);
        assert_ne!(missing, plain);
    }

    #[test]
    fn map_equality_mixed_numeric_keys_and_values() {
        let a = padded_map(vec![
            (Value::int(1), Value::str("one")),
            (Value::int(2), Value::float(2.0)),
            (Value::float(-0.0), Value::str("zero")),
            (Value::int(i64::MIN), Value::str("min")),
            (Value::float(1.5), Value::str("half")),
            (Value::float(f64::INFINITY), Value::str("inf")),
            (Value::float(f64::NEG_INFINITY), Value::str("-inf")),
        ]);
        let b = padded_map(vec![
            (Value::float(1.0), Value::str("one")),
            (Value::float(2.0), Value::int(2)),
            (Value::int(0), Value::str("zero")),
            (Value::float(-9223372036854775808.0), Value::str("min")),
            (Value::float(1.5), Value::str("half")),
            (Value::float(f64::INFINITY), Value::str("inf")),
            (Value::float(f64::NEG_INFINITY), Value::str("-inf")),
        ]);
        assert_eq!(a, b);
        assert_eq!(b, a);
        assert_eq!(
            maps_equal_indexed(a.map_pairs().unwrap(), b.map_pairs().unwrap()),
            Some(true)
        );

        // Exact mixed comparison: 9007199254740993 (int) is not
        // 9007199254740992.0 (float), i64::MAX is not 9223372036854775808.0,
        // and 1 is not 1.5 — as keys and as values.
        for (x, y) in [
            (
                Value::int(9007199254740993),
                Value::float(9007199254740992.0),
            ),
            (Value::int(i64::MAX), Value::float(9223372036854775808.0)),
            (Value::int(1), Value::float(1.5)),
        ] {
            let ka = padded_map(vec![(x.clone(), Value::str("v"))]);
            let kb = padded_map(vec![(y.clone(), Value::str("v"))]);
            assert_ne!(ka, kb, "keys must differ");
            assert_ne!(kb, ka);
            let va = padded_map(vec![(Value::str("k"), x)]);
            let vb = padded_map(vec![(Value::str("k"), y)]);
            assert_ne!(va, vb, "values must differ");
            assert_ne!(vb, va);
        }
    }

    #[test]
    fn map_equality_nan_never_matches_but_cell_interior_is_opaque() {
        // NaN keys (raw maps; checked construction rejects them) match
        // nothing, not even an identical NaN key or the map itself.
        let a = padded_map(vec![(nan(), Value::str("v"))]);
        let b = padded_map(vec![(nan(), Value::str("v"))]);
        assert_ne!(a, b);
        assert_ne!(b, a);
        assert_ne!(a, a.clone());
        assert_eq!(
            maps_equal_indexed(a.map_pairs().unwrap(), b.map_pairs().unwrap()),
            None
        );

        // NaN values are unequal to NaN and to numbers alike.
        let a = padded_map(vec![(Value::str("k"), nan())]);
        let b = padded_map(vec![(Value::str("k"), nan())]);
        let c = padded_map(vec![(Value::str("k"), Value::float(1.0))]);
        assert_ne!(a, b);
        assert_ne!(a, c);

        // A list key containing NaN never matches, even itself cloned.
        let key_a = Value::list(vec![Value::int(1), nan()]);
        let key_b = Value::list(vec![Value::int(1), nan()]);
        let a = padded_map(vec![(key_a.clone(), Value::str("v"))]);
        let b = padded_map(vec![(key_b, Value::str("v"))]);
        assert_ne!(a, b);
        assert_ne!(a, padded_map(vec![(key_a, Value::str("v"))]));

        // A cell holding NaN is safe by identity (never descended into):
        // the same cell matches, a fresh cell does not.
        let cell = Value::cell(nan());
        let a = padded_map(vec![(cell.clone(), Value::str("v"))]);
        let b = padded_map(vec![(cell.clone(), Value::str("v"))]);
        let other = padded_map(vec![(Value::cell(nan()), Value::str("v"))]);
        assert_eq!(a, b);
        assert_ne!(a, other);
    }

    #[test]
    fn map_equality_duplicate_keys_use_first_match_only() {
        // Both maps have 20 entries (> threshold, indexed path), with a
        // duplicated key 1 whose second values differ. In a == b every
        // a-entry matches b's FIRST entry for key 1, so the differing
        // shadowed b-entry is never consulted; b == a instead compares
        // b's (1, "second") against a's first (1, "first") and fails.
        let fillers: Vec<(Value, Value)> = (0..18)
            .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
            .collect();
        let mut a_pairs = vec![
            (Value::int(1), Value::str("first")),
            (Value::int(1), Value::str("first")),
        ];
        a_pairs.extend(fillers.clone());
        let mut b_pairs = vec![
            (Value::int(1), Value::str("first")),
            (Value::int(1), Value::str("second")),
        ];
        b_pairs.extend(fillers.clone());
        let a = raw_map(a_pairs);
        let b = raw_map(b_pairs);
        assert_eq!(
            map_get(b.map_pairs().unwrap(), &Value::int(1)),
            Some(&Value::str("first"))
        );
        assert_eq!(a, b, "a entries only ever see b's first entry for key 1");
        assert_ne!(
            b, a,
            "b's second entry must compare against a's first entry for key 1"
        );
        assert_eq!(
            maps_equal_indexed(a.map_pairs().unwrap(), b.map_pairs().unwrap()),
            Some(true)
        );
        assert_eq!(
            maps_equal_indexed(b.map_pairs().unwrap(), a.map_pairs().unwrap()),
            Some(false)
        );

        // When the first entry itself differs, both directions fail.
        let mut c_pairs = vec![
            (Value::int(1), Value::str("second")),
            (Value::int(1), Value::str("first")),
        ];
        c_pairs.extend(fillers);
        let c = raw_map(c_pairs);
        assert_ne!(b, c);
        assert_ne!(c, b);
    }

    #[test]
    fn map_equality_record_enum_list_bytes_and_scalar_keys() {
        // Records: equality needs the same type allocation (Rc identity),
        // then field-wise equality (mixed numeric fields included).
        let point_typ = Rc::new(RecordTypeVal::new("Point", vec!["x".to_string(), "y".to_string()]));
        let record = |typ: &Rc<RecordTypeVal>, x: Value, y: Value| {
            Value::Record(Rc::new(RecordVal {
                typ: typ.clone(),
                fields: vec![x, y],
            }))
        };
        let r1 = record(&point_typ, Value::int(1), Value::float(2.0));
        let r2 = record(&point_typ, Value::float(1.0), Value::int(2));
        assert_eq!(
            padded_map(vec![(r1.clone(), Value::str("p"))]),
            padded_map(vec![(r2, Value::str("p"))])
        );
        let other_typ = Rc::new(RecordTypeVal::new("Point", vec!["x".to_string(), "y".to_string()]));
        let r_other = record(&other_typ, Value::int(1), Value::float(2.0));
        assert_ne!(
            padded_map(vec![(r1.clone(), Value::str("p"))]),
            padded_map(vec![(r_other, Value::str("p"))]),
            "same name/fields but a different type allocation must differ"
        );
        let r_diff = record(&point_typ, Value::int(1), Value::float(3.0));
        assert_ne!(
            padded_map(vec![(r1.clone(), Value::str("p"))]),
            padded_map(vec![(r_diff, Value::str("p"))])
        );

        // Enums: same enum-type allocation, variant, and named fields.
        let shape_typ = Rc::new(EnumTypeVal::new("Shape", vec![EnumVariantVal::new("Rect", vec!["w".to_string(), "h".to_string()])]));
        let enum_val = |typ: &Rc<EnumTypeVal>, variant: &str, w: Value, h: Value| {
            Value::EnumValue(Rc::new(EnumVal::new(typ.clone(), variant, vec![("w".to_string(), w), ("h".to_string(), h)])))
        };
        let e1 = enum_val(&shape_typ, "Rect", Value::int(1), Value::float(2.0));
        let e2 = enum_val(&shape_typ, "Rect", Value::float(1.0), Value::int(2));
        assert_eq!(
            padded_map(vec![(e1.clone(), Value::int(9))]),
            padded_map(vec![(e2, Value::int(9))])
        );
        let e_variant = enum_val(&shape_typ, "Circle", Value::int(1), Value::float(2.0));
        assert_ne!(
            padded_map(vec![(e1.clone(), Value::int(9))]),
            padded_map(vec![(e_variant, Value::int(9))])
        );
        let shape_typ2 = Rc::new(EnumTypeVal::new("Shape", vec![EnumVariantVal::new("Rect", vec!["w".to_string(), "h".to_string()])]));
        let e_other_typ = enum_val(&shape_typ2, "Rect", Value::int(1), Value::float(2.0));
        assert_ne!(
            padded_map(vec![(e1, Value::int(9))]),
            padded_map(vec![(e_other_typ, Value::int(9))])
        );

        // Lists as keys: element-wise, mixed numeric elements included.
        let list_key = |second: Value| {
            Value::list(vec![
                Value::int(1),
                second,
                Value::list(vec![Value::int(3)]),
            ])
        };
        assert_eq!(
            padded_map(vec![(list_key(Value::str("a")), Value::None)]),
            padded_map(vec![(
                Value::list(vec![
                    Value::float(1.0),
                    Value::str("a"),
                    Value::list(vec![Value::float(3.0)])
                ]),
                Value::None
            )])
        );
        assert_ne!(
            padded_map(vec![(list_key(Value::str("a")), Value::None)]),
            padded_map(vec![(list_key(Value::str("b")), Value::None)])
        );
        assert_ne!(
            padded_map(vec![(list_key(Value::str("a")), Value::None)]),
            padded_map(vec![(
                Value::list(vec![Value::int(1), Value::str("a")]),
                Value::None
            )])
        );

        // Bytes by content; bytes never equal the same bytes as a string.
        assert_eq!(
            padded_map(vec![(Value::bytes(vec![1, 2, 255]), Value::int(1))]),
            padded_map(vec![(Value::bytes(vec![1, 2, 255]), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::bytes(vec![1, 2, 255]), Value::int(1))]),
            padded_map(vec![(Value::bytes(vec![1, 2, 254]), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::bytes(vec![97]), Value::int(1))]),
            padded_map(vec![(Value::str("a"), Value::int(1))])
        );

        // Bool/none keys are their own variants: true != 1, none != false.
        assert_eq!(
            padded_map(vec![
                (Value::Bool(true), Value::int(1)),
                (Value::None, Value::int(2))
            ]),
            padded_map(vec![
                (Value::None, Value::int(2)),
                (Value::Bool(true), Value::int(1))
            ])
        );
        assert_ne!(
            padded_map(vec![(Value::Bool(true), Value::int(1))]),
            padded_map(vec![(Value::int(1), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::None, Value::int(1))]),
            padded_map(vec![(Value::Bool(false), Value::int(1))])
        );
    }

    #[test]
    fn map_equality_identity_cross_variant_and_module_keys() {
        // Builtin vs BuiltinRef compare by name across variants.
        assert_eq!(
            padded_map(vec![(Value::Builtin("print".to_string()), Value::int(1))]),
            padded_map(vec![(Value::BuiltinRef("print"), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::BuiltinRef("print"), Value::int(1))]),
            padded_map(vec![(Value::BuiltinRef("println"), Value::int(1))])
        );

        // Errors by kind+message content.
        assert_eq!(
            padded_map(vec![(Value::error("value", "boom"), Value::int(1))]),
            padded_map(vec![(Value::error("value", "boom"), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::error("value", "boom"), Value::int(1))]),
            padded_map(vec![(Value::error("value", "other"), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::error("value", "boom"), Value::int(1))]),
            padded_map(vec![(Value::error("io", "boom"), Value::int(1))])
        );

        // Modules by (interpreter_id, identity) only: id/display differ freely.
        let module = |id: usize, display: &str, identity: &str, interp: u64| {
            Value::Module(Rc::new(ModuleVal {
                id,
                display: display.to_string(),
                identity: identity.to_string(),
                interpreter_id: interp,
            }))
        };
        assert_eq!(
            padded_map(vec![(module(1, "alpha", "mod.alpha", 7), Value::int(1))]),
            padded_map(vec![(module(99, "renamed", "mod.alpha", 7), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(module(1, "alpha", "mod.alpha", 7), Value::int(1))]),
            padded_map(vec![(module(1, "alpha", "mod.alpha", 8), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(module(1, "alpha", "mod.alpha", 7), Value::int(1))]),
            padded_map(vec![(module(1, "alpha", "mod.beta", 7), Value::int(1))])
        );

        // Type values by allocation identity, not by name.
        let record_type = || {
            Value::RecordType(Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()])))
        };
        let shared_type = record_type();
        assert_eq!(
            padded_map(vec![(shared_type.clone(), Value::int(1))]),
            padded_map(vec![(shared_type, Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(record_type(), Value::int(1))]),
            padded_map(vec![(record_type(), Value::int(1))])
        );

        // Functions by allocation identity, even with identical contents.
        let vm_function = || {
            Value::VmFunction(Rc::new(VmFunctionVal {
                name: Some(Rc::from("f")),
                proto_id: 0,
                captures: Captures::Empty,
                module_id: 0,
                module_identity: None,
                interpreter_id: 0,
            }))
        };
        let shared_fn = vm_function();
        assert_eq!(
            padded_map(vec![(shared_fn.clone(), Value::int(1))]),
            padded_map(vec![(shared_fn, Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(vm_function(), Value::int(1))]),
            padded_map(vec![(vm_function(), Value::int(1))])
        );

        // Cells and tasks by allocation, never by interior or id label.
        let cell = Value::cell(Value::int(1));
        assert_eq!(
            padded_map(vec![(cell.clone(), Value::int(1))]),
            padded_map(vec![(cell, Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::cell(Value::int(1)), Value::int(1))]),
            padded_map(vec![(Value::cell(Value::int(1)), Value::int(1))])
        );
        let task = Value::task(7);
        assert_eq!(
            padded_map(vec![(task.clone(), Value::int(1))]),
            padded_map(vec![(task, Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::task(7), Value::int(1))]),
            padded_map(vec![(Value::task(7), Value::int(1))])
        );
        assert_ne!(
            padded_map(vec![(Value::task(7), Value::int(1))]),
            padded_map(vec![(Value::channel(7), Value::int(1))])
        );

        // Channels by shared-core identity: a rematerialized handle (new
        // Rc wrapper, same Arc) matches; a fresh channel with the same
        // id does not.
        let channel = Value::channel(7);
        let rematerialized =
            Value::channel_with_shared(channel.as_channel_shared().expect("channel core"));
        assert_eq!(
            padded_map(vec![(channel.clone(), Value::str("q"))]),
            padded_map(vec![(rematerialized, Value::str("q"))])
        );
        assert_eq!(
            value_equality_hash(&channel),
            value_equality_hash(&Value::channel_with_shared(
                channel.as_channel_shared().unwrap()
            ))
        );
        assert_ne!(
            padded_map(vec![(channel, Value::str("q"))]),
            padded_map(vec![(Value::channel(7), Value::str("q"))])
        );
    }

    #[test]
    fn map_equality_nested_maps_and_duplicate_inner_maps() {
        let inner_a = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::str("k"), Value::float(2.0)),
        ]);
        let inner_b = raw_map(vec![
            (Value::str("k"), Value::int(2)),
            (Value::float(1.0), Value::str("a")),
        ]);
        assert_eq!(inner_a, inner_b);

        // Normalized nested maps as keys hash order-insensitively.
        let outer_a = padded_map(vec![(inner_a.clone(), Value::int(1))]);
        let outer_b = padded_map(vec![(inner_b.clone(), Value::int(1))]);
        assert_eq!(outer_a, outer_b);
        assert_eq!(
            maps_equal_indexed(outer_a.map_pairs().unwrap(), outer_b.map_pairs().unwrap()),
            Some(true)
        );

        // Nested maps inside list/record values compare by the same rules.
        assert_eq!(
            padded_map(vec![(Value::str("k"), Value::list(vec![inner_a.clone()]))]),
            padded_map(vec![(Value::str("k"), Value::list(vec![inner_b.clone()]))])
        );
        let box_typ = Rc::new(RecordTypeVal::new("Box", vec!["m".to_string()]));
        let record_with = |inner: Value| {
            Value::Record(Rc::new(RecordVal {
                typ: box_typ.clone(),
                fields: vec![inner],
            }))
        };
        assert_eq!(
            padded_map(vec![(Value::str("k"), record_with(inner_a.clone()))]),
            padded_map(vec![(Value::str("k"), record_with(inner_b.clone()))])
        );

        // Duplicate-key inner maps: equality is asymmetric (see the
        // hash contract). [(1,a),(1,a)] == [(1,a),(2,b)] because every
        // left entry matches the right map's first entry for key 1, but
        // the converse fails on the unmatched key 2. As outer KEYS the
        // lookup direction is b_key == a_key, preserving the asymmetry;
        // these keys are not indexable, so the exact linear scan decides.
        let inner_dup = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(1), Value::str("a")),
        ]);
        let inner_wide = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(2), Value::str("b")),
        ]);
        assert_eq!(inner_dup, inner_wide);
        assert_ne!(inner_wide, inner_dup);
        let outer_wide_key = padded_map(vec![(inner_wide.clone(), Value::int(1))]);
        let outer_dup_key = padded_map(vec![(inner_dup.clone(), Value::int(1))]);
        assert_eq!(outer_wide_key, outer_dup_key);
        assert_ne!(outer_dup_key, outer_wide_key);
        assert_eq!(
            maps_equal_indexed(
                outer_wide_key.map_pairs().unwrap(),
                outer_dup_key.map_pairs().unwrap()
            ),
            None,
            "duplicate inner map keys must fall back to the linear scan"
        );

        // A shadowed NaN entry: the clean map equals the shadow map, not
        // vice versa, again preserved through outer-key lookup direction.
        let inner_shadow_nan = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(1), nan()),
        ]);
        let inner_clean = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::int(1), Value::str("a")),
        ]);
        assert_eq!(inner_clean, inner_shadow_nan);
        assert_ne!(inner_shadow_nan, inner_clean);
        let outer_shadow = padded_map(vec![(inner_shadow_nan, Value::int(1))]);
        let outer_clean = padded_map(vec![(inner_clean, Value::int(1))]);
        assert_eq!(outer_shadow, outer_clean);
        assert_ne!(outer_clean, outer_shadow);

        // As map VALUES the comparison is also right == left: the
        // matched other-side value must equal this side's value.
        assert_eq!(
            padded_map(vec![(Value::str("k"), inner_wide.clone())]),
            padded_map(vec![(Value::str("k"), inner_dup.clone())])
        );
        assert_ne!(
            padded_map(vec![(Value::str("k"), inner_dup)]),
            padded_map(vec![(Value::str("k"), inner_wide)])
        );
    }

    #[test]
    fn map_equality_host_keys_use_descriptor_equality() {
        use crate::host::HostType;

        struct EqBox {
            v: i64,
        }
        fn eq_box_eq(a: &EqBox, b: &EqBox) -> bool {
            a.v == b.v
        }
        fn eq_box_hash(b: &EqBox) -> u64 {
            b.v as u64
        }

        let descriptor = HostType::<EqBox>::new("eqbox")
            .value_equality(eq_box_eq, eq_box_hash)
            .build()
            .expect("eqbox descriptor");
        let a_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap a");
        let b_host = descriptor.wrap(EqBox { v: 3 }).expect("wrap b");
        let c_host = descriptor.wrap(EqBox { v: 4 }).expect("wrap c");
        assert_eq!(a_host, b_host);
        assert_ne!(a_host, c_host);
        // Host keys are never indexed (descriptor eq / shared-resource
        // identity cannot be hashed provably); padded maps above the
        // threshold still compare exactly via the linear fallback.
        assert_eq!(value_equality_hash(&a_host), None);
        let map_a = padded_map(vec![(a_host.clone(), Value::str("x"))]);
        let map_b = padded_map(vec![(b_host, Value::str("x"))]);
        let map_c = padded_map(vec![(c_host, Value::str("x"))]);
        assert_eq!(map_a, map_b);
        assert_eq!(map_b, map_a);
        assert_ne!(map_a, map_c);
        assert_eq!(
            maps_equal_indexed(map_a.map_pairs().unwrap(), map_b.map_pairs().unwrap()),
            None
        );
        assert_ne!(map_a, padded_map(vec![(Value::str("x"), Value::str("x"))]));

        // Shared-resource identity without any declared value equality:
        // two handles to the same shared resource are equal keys, a
        // distinct resource is not.
        struct SharedBox {
            _v: i64,
        }
        let shared_descriptor = HostType::<SharedBox>::new("sharedbox")
            .shared()
            .build()
            .expect("shared descriptor");
        let handle = shared_descriptor
            .make_shared_handle(SharedBox { _v: 1 })
            .expect("shared handle");
        let h1 = handle.to_value();
        let h2 = handle.clone().to_value();
        assert_eq!(h1, h2);
        let other_handle = shared_descriptor
            .make_shared_handle(SharedBox { _v: 1 })
            .expect("other shared handle");
        let map_h1 = padded_map(vec![(h1, Value::int(5))]);
        let map_h2 = padded_map(vec![(h2, Value::int(5))]);
        let map_other = padded_map(vec![(other_handle.to_value(), Value::int(5))]);
        assert_eq!(map_h1, map_h2);
        assert_ne!(map_h1, map_other);
    }

    #[test]
    fn value_equality_hash_contract_per_variant() {
        // Equal values (including cross-subtype and cross-variant equal
        // pairs) hash alike; provably unhashable values return None.
        assert_eq!(
            value_equality_hash(&Value::int(1)),
            value_equality_hash(&Value::float(1.0))
        );
        assert_eq!(
            value_equality_hash(&Value::float(-0.0)),
            value_equality_hash(&Value::int(0))
        );
        assert_eq!(
            value_equality_hash(&Value::float(-0.0)),
            value_equality_hash(&Value::float(0.0))
        );
        assert_eq!(
            value_equality_hash(&Value::int(i64::MIN)),
            value_equality_hash(&Value::float(-9223372036854775808.0))
        );
        assert_eq!(value_equality_hash(&nan()), None);
        assert_eq!(value_equality_hash(&Value::list(vec![nan()])), None);
        assert_eq!(
            value_equality_hash(&Value::Builtin("print".to_string())),
            value_equality_hash(&Value::BuiltinRef("print"))
        );
        assert_eq!(
            value_equality_hash(&Value::None),
            value_equality_hash(&Value::None)
        );
        assert_ne!(
            value_equality_hash(&Value::Bool(true)),
            value_equality_hash(&Value::int(1))
        );

        // A cell is hashed by identity: interior NaN does not matter and
        // clones agree.
        let cell = Value::cell(nan());
        assert_eq!(
            value_equality_hash(&cell),
            value_equality_hash(&cell.clone())
        );

        // Normalized maps hash order-insensitively; duplicate-key maps
        // and maps containing host/NaN parts do not hash.
        let m1 = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::str("k"), Value::int(2)),
        ]);
        let m2 = raw_map(vec![
            (Value::str("k"), Value::float(2.0)),
            (Value::float(1.0), Value::str("a")),
        ]);
        assert_eq!(value_equality_hash(&m1), value_equality_hash(&m2));
        let dup = raw_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::float(1.0), Value::str("a")),
        ]);
        assert_eq!(value_equality_hash(&dup), None);
        let with_nan_value = raw_map(vec![(Value::str("k"), nan())]);
        assert_eq!(value_equality_hash(&with_nan_value), None);
    }

    #[test]
    fn map_equality_scaling_is_not_quadratic() {
        use std::time::{Duration, Instant};
        const SMALL: usize = 512;
        const LARGE: usize = 4096;
        // Distinct string keys, reversed on one side: the former linear
        // map_get per entry scanned ~N keys per lookup (O(N^2)).
        let build = |n: usize| {
            let a = raw_map(
                (0..n)
                    .map(|i| (Value::str_owned(format!("key{i}")), Value::int(i as i64)))
                    .collect(),
            );
            let mut b_pairs: Vec<(Value, Value)> = (0..n)
                .map(|i| (Value::str_owned(format!("key{i}")), Value::int(i as i64)))
                .collect();
            b_pairs.reverse();
            (a, raw_map(b_pairs))
        };
        let (small_a, small_b) = build(SMALL);
        let (large_a, large_b) = build(LARGE);
        assert_eq!(small_a, small_b);
        assert_eq!(large_a, large_b);
        // The indexed path is what runs here (not the linear fallback).
        assert_eq!(
            maps_equal_indexed(large_a.map_pairs().unwrap(), large_b.map_pairs().unwrap()),
            Some(true)
        );
        let best = |a: &Value, b: &Value, reps: usize| {
            let mut best = Duration::MAX;
            for _ in 0..reps {
                let started = Instant::now();
                assert_eq!(a, b);
                best = best.min(started.elapsed());
            }
            best
        };
        // Warm up, then best-of-many timings (minimum is robust to
        // scheduler pauses). Octupling N must not multiply per-entry
        // cost the way a quadratic scan does (~8x); sort-based indexing
        // predicts roughly the log-factor growth only (~1.3x), and the
        // bound leaves generous slack over that.
        let _ = best(&small_a, &small_b, 3);
        let _ = best(&large_a, &large_b, 3);
        let small_best = best(&small_a, &small_b, 21);
        let large_best = best(&large_a, &large_b, 21);
        let small_per_entry = small_best / SMALL as u32;
        let large_per_entry = large_best / LARGE as u32;
        eprintln!(
            "map equality: N={SMALL} best={small_best:?} ({small_per_entry:?}/entry), N={LARGE} best={large_best:?} ({large_per_entry:?}/entry)"
        );
        assert!(
            large_per_entry <= small_per_entry * 4,
            "per-entry map equality cost grew superlinearly: N={SMALL} {small_per_entry:?}/entry vs N={LARGE} {large_per_entry:?}/entry (expected ~linear/log-linear)"
        );
        assert!(
            large_best < Duration::from_secs(2),
            "large map equality must stay fast, took {large_best:?}"
        );
    }

    #[test]
    fn deep_unary_nesting_repr_is_linear_exact_and_streaming() {
        use std::time::{Duration, Instant};
        const DEPTH: usize = 100_000;
        // The writer itself uses a heap worklist, so this thread's large
        // stack only serves the pre-existing recursive drop of the deeply
        // nested Value at the end of the closure (unchanged by #64).
        let elapsed = std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let mut v = Value::int(1);
                for _ in 0..DEPTH {
                    v = Value::list(vec![v]);
                }
                let expected = format!("{}1{}", "[".repeat(DEPTH), "]".repeat(DEPTH));
                let started = Instant::now();
                let out = v.repr();
                let elapsed = started.elapsed();
                assert_eq!(out, expected);
                assert_eq!(format!("{}", v), expected);
                // Deterministic linear-work evidence: a counting sink
                // receives each output byte exactly once, in O(DEPTH)
                // write calls, however deep the nesting.
                let mut counting = CountingWriter { bytes: 0, calls: 0 };
                write_repr(&v, &mut counting).unwrap();
                assert_eq!(counting.bytes, expected.len());
                assert!(
                    counting.calls <= 4 * DEPTH + 16,
                    "sink calls must be linear in depth, got {} for depth {DEPTH}",
                    counting.calls
                );
                // Streaming: a capped sink aborts the walk after its
                // limit instead of receiving a fully materialized repr.
                let mut capped = CappedWriter { out: String::new(), chars: 0, limit: 41 };
                assert!(write_repr(&v, &mut capped).is_err());
                assert_eq!(capped.out, "[".repeat(41));
                elapsed
            })
            .expect("spawn deep-nesting thread")
            .join()
            .expect("deep-nesting thread panicked");
        // The former per-level String/join rendering copied O(DEPTH^2)
        // bytes (depth 16,000 alone took ~0.1s in debug); the single
        // sink pass is milliseconds at this depth.
        assert!(
            elapsed < Duration::from_secs(2),
            "unary depth {DEPTH} repr must stay linear, took {elapsed:?}"
        );
    }
}
