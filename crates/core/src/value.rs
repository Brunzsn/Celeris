use crate::channel::ChannelInner;
use crate::host::{HostError, HostValue, NativeFnVal};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

/// A compile-time bytecode closure (SPEC §13.4): compact snapshot of only
/// the free variables the function references. `None` entries are
/// uninitialized-capture markers (reading them raises the uninitialized-local
/// error). `proto_id` indexes the owning interpreter's immutable proto table;
/// the defining-interpreter identity enforces host-boundary ownership.
#[derive(Debug, Clone)]
pub struct VmFunctionVal {
    pub name: Option<String>,
    pub proto_id: usize,
    pub captures: Rc<[Option<Value>]>,
    pub module_id: usize,
    /// Stable identity of the defining module environment (for example
    /// its canonical path or `repl:root`). Transfer snapshots carry it
    /// so a function sent across isolates/channels can be rebound to
    /// the destination's copy of the same module without a per-spawn
    /// interpreter-id alias registry (SPEC 10.7 module environment
    /// transfer / symbolic import rebinding).
    pub module_identity: Option<String>,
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

// The number model lives with the syntax layer's literal representation and is
// re-exported here for the runtime value model.
pub use levitas_syntax::number::{float_to_i64, format_number, numbers_cmp, numbers_eq, Number};

/// Immutable first-class error payload: a stable kind category plus a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorVal {
    pub kind: String,
    pub message: String,
}

/// One declared variant of an enum type (name plus declared field names
/// in declaration order; empty fields means a zero-field variant).
#[derive(Debug, Clone)]
pub struct EnumVariantVal {
    pub name: String,
    pub fields: Vec<String>,
}

/// An enum declaration. Identity is the Rc allocation itself: two
/// declarations are different enum types even with the same name and
/// variants (Rc::ptr_eq, spec section 4.11).
#[derive(Debug, Clone)]
pub struct EnumTypeVal {
    pub name: String,
    pub variants: Vec<EnumVariantVal>,
}

impl EnumTypeVal {
    pub fn variant(&self, name: &str) -> Option<&EnumVariantVal> {
        self.variants.iter().find(|v| v.name == name)
    }
}

/// An enum value: its declaration, variant name, and field values in
/// declaration order. Immutable pure data (spec section 4.11).
#[derive(Debug, Clone)]
pub struct EnumVal {
    pub enum_type: Rc<EnumTypeVal>,
    pub variant: String,
    pub fields: Vec<(String, Value)>,
}

impl EnumVal {
    pub fn field_value(&self, name: &str) -> Option<&Value> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// Display/repr form: Name.Variant for a zero-field variant, else
    /// Name.Variant { field: repr, ... } in declaration order.
    pub fn render(&self) -> String {
        if self.fields.is_empty() {
            format!("{}.{}", self.enum_type.name, self.variant)
        } else {
            let parts: Vec<String> = self.fields.iter().map(|(n, v)| format!("{}: {}", n, v.repr())).collect();
            format!("{}.{} {{ {} }}", self.enum_type.name, self.variant, parts.join(", "))
        }
    }
}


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

#[derive(Debug, Clone)]
pub enum Value {
    None,
    Bool(bool),
    Number(Number),
    Str(Rc<String>),
    Bytes(Rc<Vec<u8>>),
    List(Rc<Vec<Value>>),
    /// Insertion-ordered map: pairs stay in first-insertion order, and that
    /// order is what `keys()`/`values()`/`items()` and iteration expose.
    /// (Replacing an existing key keeps its original position.)
    Map(Rc<Vec<(Value, Value)>>),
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

impl Value {
    pub fn number(n: Number) -> Value { Value::Number(n) }
    pub fn int(n: i64) -> Value { Value::Number(Number::Int(n)) }
    pub fn float(n: f64) -> Value { Value::Number(Number::Float(n)) }
    pub fn str(s: impl Into<String>) -> Value { Value::Str(Rc::new(s.into())) }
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
    /// contain NaN and folds duplicate equal keys (first position, last value).
    /// The only public map constructor; never panics.
    pub fn map(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
        let mut built: Vec<(Value, Value)> = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            if contains_nan(&key) {
                return Err(HostError::value(NAN_MAP_KEY_MESSAGE));
            }
            map_insert(&mut built, key, value);
        }
        Ok(Value::Map(Rc::new(built)))
    }

    pub fn type_name(&self) -> String {
        match self {
            Value::None => "none".to_string(),
            Value::Bool(_) => "bool".to_string(),
            Value::Number(_) => "number".to_string(),
            Value::Str(_) => "string".to_string(),
            Value::Bytes(_) => "bytes".to_string(),
            Value::List(_) => "list".to_string(),
            Value::Map(_) => "map".to_string(),
            Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_) => "function".to_string(),
            Value::Host(_) => "host".to_string(),
            Value::Cell(_) => "cell".to_string(),
            Value::Task(_) => "task".to_string(),
            Value::Channel(_) => "channel".to_string(),
            Value::Module(_) => "module".to_string(),
            Value::Error(_) => "error".to_string(),
            Value::EnumType(_) | Value::RecordType(_) => "type".to_string(),
            Value::EnumValue(v) => v.enum_type.name.clone(),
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
        match self { Value::Map(v) => Ok(v), other => Err(format!("expected map, got {}", other.type_name())) }
    }
    pub fn bytes_items(&self) -> Result<&Vec<u8>, String> {
        match self { Value::Bytes(v) => Ok(v), other => Err(format!("expected bytes, got {}", other.type_name())) }
    }

    /// Copy-on-write access to a list: `Rc::make_mut` clones the vector iff it is shared.
    pub fn make_list_mut(&mut self) -> Result<&mut Vec<Value>, String> {
        match self {
            Value::List(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected list, got {}", other.type_name())),
        }
    }
    /// Copy-on-write access to bytes: `Rc::make_mut` clones the buffer iff shared.
    pub fn make_bytes_mut(&mut self) -> Result<&mut Vec<u8>, String> {
        match self {
            Value::Bytes(rc) => Ok(Rc::make_mut(rc)),
            other => Err(format!("expected bytes, got {}", other.type_name())),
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
            Value::Bytes(data) => bytes_repr(data),
            Value::List(items) => {
                let parts: Vec<String> = items.iter().map(|v| v.repr()).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Map(pairs) => {
                let parts: Vec<String> = pairs.iter().map(|(k, v)| format!("{}: {}", k.repr(), v.repr())).collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::EnumValue(v) => v.render(),
            Value::Record(rec) => {
                if rec.fields.is_empty() {
                    format!("{} {{}}", rec.typ.name)
                } else {
                    let parts: Vec<String> = rec.typ.fields.iter().zip(rec.fields.iter()).map(|(name, v)| format!("{}: {}", name, v.repr())).collect();
                    format!("{} {{ {} }}", rec.typ.name, parts.join(", "))
                }
            }
            Value::Error(payload) => format!("error({:?}, {:?})", payload.kind, payload.message),
            // Cells are atomic: never descend into the interior (SPEC 4.7/10.5).
            Value::Cell(_) => "<cell>".to_string(),
            // Tasks/channels are atomic: never descend into state/queues (SPEC 4.7).
            Value::Task(_) => "<task>".to_string(),
            Value::Channel(_) => "<channel>".to_string(),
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
            Value::Bytes(data) => write!(f, "{}", bytes_repr(data)),
            Value::List(_) | Value::Map(_) | Value::Record(_) => write!(f, "{}", self.repr()),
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
            Value::EnumValue(v) => write!(f, "{}", v.render()),
            Value::Module(m) => write!(f, "<module {}>", m.display),
            Value::Cell(_) => write!(f, "<cell>"),
            Value::Task(_) => write!(f, "<task>"),
            Value::Channel(_) => write!(f, "<channel>"),
            Value::Error(payload) => write!(f, "{}", payload.message),
        }
    }
}

/// Bytes display/repr text (SPEC 4.7): both forms are identical.
pub fn bytes_repr(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() + 3);
    out.push_str("b\"");
    for &b in data {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            92 => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7E => out.push(b as char),
            _ => out.push_str(&format!("\\x{:02x}", b)),
        }
    }
    out.push('"');
    out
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
                a.len() == b.len() && a.iter().all(|(k, v)| matches!(map_get(b, k), Some(w) if w == v))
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
                Rc::ptr_eq(&a.enum_type, &b.enum_type)
                    && a.variant == b.variant
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().zip(b.fields.iter()).all(|((an, av), (bn, bv))| an == bn && av == bv)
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
                ev.fields.iter().any(|(_, f)| scan(f, seen))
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

/// Insert or replace in an (already uniquely-owned, via `Rc::make_mut`) pair list.
pub fn map_insert(pairs: &mut Vec<(Value, Value)>, key: Value, value: Value) {
    if let Some(pos) = map_position(pairs, &key) {
        pairs[pos].1 = value;
    } else {
        pairs.push((key, value));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn raw_map(pairs: Vec<(Value, Value)>) -> Value { Value::Map(Rc::new(pairs)) }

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
    fn validate_map_key_error_message_and_line() {
        let err = validate_map_key(&Value::list(vec![nan()]), 7).unwrap_err();
        assert_eq!(err.msg, "cannot use NaN as a map key");
        assert_eq!(err.kind, "value");
        assert_eq!(err.line, 7);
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
}
