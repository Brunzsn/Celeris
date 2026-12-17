//! Isolate-neutral value transfer snapshots (SPEC 10.7).
//!
//! Every isolate/channel boundary crossing first builds an owned
//! snapshot of the reachable value graph, then materializes that graph
//! in the destination heap. Two phases:
//!
//! 1. Build (`TransferSnapshot::from_value` / `from_roots`): walk source
//!    values and copy them into an index-arena graph. Nodes hold only
//!    owned plain data (strings, bytes, numbers, descriptors, node
//!    indices) plus strong thread-safe channel handles
//!    (`Arc<ChannelShared>`) and — only through a resolver hook — opaque
//!    host-transfer payloads. No local Rc/RefCell heap reference and no
//!    local host handle is stored, so the snapshot is Send, its Rust
//!    ownership graph is acyclic (cycles are node indices), and dropping
//!    an unmaterialized snapshot deterministically releases its nodes
//!    and channel strong references.
//! 2. Materialize (`materialize` / `materialize_roots`): rebuild an
//!    independent destination graph from the arena — fresh cells (same
//!    source cell maps to one new cell within one materialization),
//!    fresh record/enum types memoized per type node, freshly rebound
//!    functions, and channel handles wrapping the same Arc cores.
//!    Materializing the same snapshot again yields fresh ordinary/cell/
//!    function/type identities but the same channels.
//!
//! Failure is atomic in both phases: build discards its arena on any
//! error (no snapshot, no source mutation), and materialize constructs
//! only detached destination values that are all dropped on error (no
//! partial result is returned). Resolvers must likewise stage any
//! destination-side registration themselves and not publish partial
//! state before materialization succeeds.
//!
//! Cycles: by the language invariant every source cycle passes through
//! a cell (tasks, the other shared handle, are rejected; channels are
//! leaves). The builder memoizes a cell (or function/container) node
//! before walking its interior, and the materializer memoizes a fresh
//! destination cell before resolving its interior, so cycles through
//! cells/closures/records/enums/containers round-trip.

use crate::host::{HostDescriptor, HostError, HostValue, NativeFn, NativeFnVal, SharedHostHandle, TransferPolicy};
use crate::value::{
    CellVal, ChannelShared, EnumTypeVal, EnumVal, EnumVariantVal, Number, RecordTypeVal,
    RecordVal, Value, Captures, VmFunctionVal,
};
use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

/// Exact rejection for a task anywhere in a transfer graph (SPEC 10.7).
pub const CANNOT_TRANSFER_TASK_MESSAGE: &str = "cannot transfer task across isolate boundary";
/// Exact rejection for a module namespace used as data (SPEC 10.7).
pub const CANNOT_TRANSFER_MODULE_MESSAGE: &str =
    "cannot transfer module namespace across isolate boundary";
/// Exact rejection for a Local host value (SPEC 10.6/10.7): kind
/// "value", this message, atomic build failure. Transfer host
/// values instead store their transfer payload, Shared host values
/// store a strong shared handle (see HostTransferSnapshot).
pub const CANNOT_TRANSFER_HOST_MESSAGE: &str = "cannot transfer host value across isolate boundary";

/// Index of a node in a snapshot arena. Roots and edges are NodeIds, so
/// the owned Rust graph stays acyclic even when the represented value
/// graph has cycles through cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub usize);

impl NodeId {
    pub fn index(self) -> usize {
        self.0
    }
}

/// Nominal descriptor of a record declaration (SPEC 4.10). Two distinct
/// source declarations with equal descriptors still materialize to
/// distinct destination types: the builder memoizes by source type
/// allocation and the materializer memoizes by snapshot type node, so
/// descriptor equality never merges declarations. An executor resolver
/// may map a descriptor to a destination declaration identity instead.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordTypeKey {
    pub name: String,
    pub fields: Vec<String>,
}

impl RecordTypeKey {
    pub fn from_type(typ: &RecordTypeVal) -> Self {
        RecordTypeKey { name: typ.name().to_string(), fields: typ.fields().to_vec() }
    }
    pub fn to_type(&self) -> Rc<RecordTypeVal> {
        Rc::new(RecordTypeVal::new(self.name.clone(), self.fields.clone()))
    }
}

/// Nominal descriptor of an enum declaration (SPEC 4.11); see
/// RecordTypeKey for how declaration identity is preserved. Derived
/// equality/hash are the canonical nominal-match rule: the type name
/// plus the variant list in declaration order, each variant's name
/// and its field-name list in declaration order (exactly the former
/// `variants_match` scan: same length, pairwise name and fields).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnumTypeKey {
    pub name: String,
    pub variants: Vec<EnumVariantVal>,
}

impl EnumTypeKey {
    pub fn from_type(typ: &EnumTypeVal) -> Self {
        EnumTypeKey {
            name: typ.name().to_string(),
            variants: typ.variants().iter().map(|v| EnumVariantVal::new(v.name(), v.fields().to_vec())).collect(),
        }
    }
    pub fn to_type(&self) -> Rc<EnumTypeVal> {
        Rc::new(EnumTypeVal::new(
            self.name.clone(),
            self.variants.iter().map(|v| EnumVariantVal::new(v.name(), v.fields().to_vec())).collect(),
        ))
    }
}

/// Code identity of a user (VM) function, captured at build time: which
/// prototype, in which defining module, of which source interpreter,
/// under which name. The destination resolver rebinds this identity to
/// destination code / a copied module environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFunctionIdentity {
    pub name: Option<String>,
    pub proto_id: usize,
    pub module_id: usize,
    /// Defining module's stable identity string carried from the
    /// source function value (SPEC 10.7).
    pub module_identity: Option<String>,
    pub source_interpreter_id: u64,
}

impl VmFunctionIdentity {
    pub fn from_function(func: &VmFunctionVal) -> Self {
        VmFunctionIdentity {
            // Snapshot identities stay plain owned Strings (Send);
            // the shared Rc<str> function fields convert here, at
            // transfer-build time only, never per closure creation.
            name: func.name.as_ref().map(|name| (**name).to_string()),
            proto_id: func.proto_id,
            module_id: func.module_id,
            module_identity: func.module_identity.as_ref().map(|identity| (**identity).to_string()),
            source_interpreter_id: func.interpreter_id,
        }
    }
}

/// Identity of a native function by module/export (SPEC 10.6/10.7).
/// `func` is the source code pointer kept only so the default
/// same-process resolver can rebuild an equivalent value; executor
/// resolvers rebind by module/name to the destination isolate's fresh
/// native instance and ignore the source pointer/interpreter.
#[derive(Debug, Clone)]
pub struct NativeFunctionIdentity {
    pub module: String,
    pub name: String,
    pub arity: crate::host::Arity,
    pub func: NativeFn,
    /// Async producer for async native values (SPEC 10.6); `None`
    /// for synchronous functions. Carried like `func` so the default
    /// same-process resolver can rebuild an equivalent value.
    pub async_func: Option<crate::host::AsyncNativeFn>,
    pub source_interpreter_id: u64,
}

/// Native identity equality is by module/export (and recorded arity/
/// source interpreter), never by code-pointer address.
impl PartialEq for NativeFunctionIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.module == other.module
            && self.name == other.name
            && self.arity == other.arity
            && self.source_interpreter_id == other.source_interpreter_id
    }
}

impl Eq for NativeFunctionIdentity {}

impl NativeFunctionIdentity {
    pub fn from_function(func: &NativeFnVal) -> Self {
        NativeFunctionIdentity {
            module: func.module.clone(),
            name: func.name.clone(),
            arity: func.arity,
            func: func.func,
            async_func: func.async_func,
            source_interpreter_id: func.interpreter_id,
        }
    }
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.module, self.name)
    }
}

/// Payload a host value contributes to a snapshot, by descriptor policy
/// (SPEC 10.6/10.7). Shared is a strong thread-safe handle clone:
/// materialization yields another handle to the same resource and the
/// handle is an opaque leaf (its interior is never traversed).
/// Transferred is the independent Send+Sync payload the descriptor
/// transfer function produced at build time, plus the descriptor
/// identity needed to restore it; restoring clones payload data into
/// a fresh destination value, so one snapshot materializes repeatedly
/// into independent copies.
#[derive(Clone)]
pub enum HostTransferSnapshot {
    Shared(SharedHostHandle),
    Transferred(TransferredHostPayload),
}

/// Independent payload produced by a Transfer descriptor at build time.
/// Carries the destination descriptor (as an Arc snapshot of its
/// Send+Sync erased tables) so the default resolver can restore it;
/// a destination resolver with a registry should prefer its own
/// destination descriptor via resolve_transferred_host.
#[derive(Clone)]
pub struct TransferredHostPayload {
    type_name: String,
    type_id: TypeId,
    descriptor: Arc<HostDescriptor>,
    payload: Arc<dyn Any + Send + Sync>,
}

impl TransferredHostPayload {
    pub fn new(type_name: String, type_id: TypeId, descriptor: Arc<HostDescriptor>, payload: Arc<dyn Any + Send + Sync>) -> Self {
        TransferredHostPayload { type_name, type_id, descriptor, payload }
    }
    pub fn type_name(&self) -> &str { &self.type_name }
    pub fn type_id(&self) -> TypeId { self.type_id }
    pub fn payload(&self) -> &(dyn Any + Send + Sync) { &*self.payload }
    pub fn descriptor(&self) -> &Arc<HostDescriptor> { &self.descriptor }
}

impl fmt::Debug for TransferredHostPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TransferredHostPayload {{ type: {:?}, .. }}", self.type_name)
    }
}

impl fmt::Debug for HostTransferSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostTransferSnapshot::Shared(_) => write!(f, "Shared(<shared host>)"),
            HostTransferSnapshot::Transferred(_) => write!(f, "Transferred(<transferred host>)"),
        }
    }
}

/// One node of a transfer snapshot arena. All payloads are owned plain
/// data or node indices; channel nodes hold the strong Arc shared core.
#[derive(Clone)]
pub enum TransferNode {
    None,
    Bool(bool),
    Number(Number),
    Str(String),
    Bytes(Vec<u8>),
    List(Vec<NodeId>),
    Map(Vec<(NodeId, NodeId)>),
    /// `typ` is a RecordType node id; fields are in declaration order.
    Record { typ: NodeId, fields: Vec<NodeId> },
    /// `typ` is an EnumType node id; fields are (name, node) in declaration order.
    Enum { typ: NodeId, variant: String, fields: Vec<(String, NodeId)> },
    RecordType(RecordTypeKey),
    EnumType(EnumTypeKey),
    Error { kind: String, message: String },
    /// Fresh destination cell per materialization. `None` occurs only
    /// transiently while building a cyclic graph; a finished snapshot
    /// always holds Some (a cleared source cell snapshots as a cell
    /// holding none).
    Cell { value: Option<NodeId> },
    VmFunction { identity: VmFunctionIdentity, captures: Vec<Option<NodeId>> },
    NativeFunction(NativeFunctionIdentity),
    Builtin(String),
    Channel(Arc<ChannelShared>),
    Host(HostTransferSnapshot),
}

impl fmt::Debug for TransferNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransferNode::None => write!(f, "None"),
            TransferNode::Bool(b) => write!(f, "Bool({:?})", b),
            TransferNode::Number(n) => write!(f, "Number({:?})", n),
            TransferNode::Str(s) => write!(f, "Str({:?})", s),
            TransferNode::Bytes(b) => write!(f, "Bytes({:?})", b),
            TransferNode::List(items) => write!(f, "List({:?})", items),
            TransferNode::Map(pairs) => write!(f, "Map({:?})", pairs),
            TransferNode::Record { typ, fields } => write!(f, "Record {{ typ: {:?}, fields: {:?} }}", typ, fields),
            TransferNode::Enum { typ, variant, fields } => {
                write!(f, "Enum {{ typ: {:?}, variant: {:?}, fields: {:?} }}", typ, variant, fields)
            }
            TransferNode::RecordType(key) => write!(f, "RecordType({:?})", key),
            TransferNode::EnumType(key) => write!(f, "EnumType({:?})", key),
            TransferNode::Error { kind, message } => write!(f, "Error {{ kind: {:?}, message: {:?} }}", kind, message),
            TransferNode::Cell { value } => write!(f, "Cell {{ value: {:?} }}", value),
            TransferNode::VmFunction { identity, captures } => {
                write!(f, "VmFunction {{ identity: {:?}, captures: {:?} }}", identity, captures)
            }
            TransferNode::NativeFunction(identity) => write!(f, "NativeFunction({:?})", identity),
            TransferNode::Builtin(name) => write!(f, "Builtin({:?})", name),
            TransferNode::Channel(_) => write!(f, "Channel(<channel>)"),
            TransferNode::Host(payload) => write!(f, "Host({:?})", payload),
        }
    }
}

/// Build/materialize hooks bridging core snapshots to an executor's
/// isolates, module environments, and native instances (SPEC 10.7).
///
/// Build-side methods identify source values; materialize-side methods
/// rebind snapshot identities to destination values. Every method has a
/// default so an executor overrides only what its runtime needs; the
/// defaults are a same-interpreter resolver suitable for core tests and
/// fake code identities. Implementations must not mutate source values
/// or publish destination state speculatively: errors abort the whole
/// transfer atomically.
///
/// Resolver objects are used through `&dyn TransferResolver`; a resolver
/// needing to record calls should use interior mutability.
pub trait TransferResolver {
    /// Identify a user function's code/module identity at build time.
    fn vm_function_identity(&self, func: &VmFunctionVal) -> Result<VmFunctionIdentity, HostError> {
        Ok(VmFunctionIdentity::from_function(func))
    }

    /// Identify a native function's module/export at build time.
    fn native_function_identity(&self, func: &NativeFnVal) -> Result<NativeFunctionIdentity, HostError> {
        Ok(NativeFunctionIdentity::from_function(func))
    }

    /// Nominal descriptor of a record declaration at build time.
    fn record_type_key(&self, typ: &RecordTypeVal) -> Result<RecordTypeKey, HostError> {
        Ok(RecordTypeKey::from_type(typ))
    }

    /// Nominal descriptor of an enum declaration at build time.
    fn enum_type_key(&self, typ: &EnumTypeVal) -> Result<EnumTypeKey, HostError> {
        Ok(EnumTypeKey::from_type(typ))
    }

    /// Host extension point (SPEC 10.6): classify a host value for
    /// transfer, by descriptor policy. The default implements the
    /// policy directly: Local returns None (the builder rejects it
    /// with `cannot transfer host value across isolate boundary`,
    /// kind "value"), Shared stores a strong shared-handle clone,
    /// and Transfer runs the descriptor transfer function and stores
    /// its payload. Executors may override per descriptor policy.
    fn host_snapshot(&self, host: &HostValue) -> Result<Option<HostTransferSnapshot>, HostError> {
        match host.transfer_policy() {
            TransferPolicy::Local => Ok(None),
            TransferPolicy::Shared => match host.shared_handle() {
                Some(handle) => Ok(Some(HostTransferSnapshot::Shared(handle))),
                None => Err(HostError::host(format!("shared host value of type '{}' has no shared handle", host.type_name()))),
            },
            TransferPolicy::Transfer => {
                let payload = host.transfer_payload()?;
                Ok(Some(HostTransferSnapshot::Transferred(TransferredHostPayload::new(
                    host.type_name().to_string(),
                    host.descriptor_type_id(),
                    Arc::new((**host.descriptor()).clone()),
                    payload,
                ))))
            }
        }
    }

    /// Rebind a user function to the destination isolate after its
    /// captures have been materialized. Captures already preserve
    /// destination identity/cycles (a capturing cycle passes through a
    /// memoized fresh cell), so implementations simply construct or
    /// look up the destination function value.
    fn resolve_vm_function(
        &self,
        identity: &VmFunctionIdentity,
        captures: Vec<Option<Value>>,
    ) -> Result<Value, HostError> {
        Ok(Value::VmFunction(Rc::new(VmFunctionVal {
            name: identity.name.as_ref().map(|name| Rc::from(name.as_str())),
            proto_id: identity.proto_id,
            captures: Captures::from(captures),
            module_id: identity.module_id,
            module_identity: identity.module_identity.as_ref().map(|identity| Rc::from(identity.as_str())),
            interpreter_id: identity.source_interpreter_id,
        })))
    }

    /// Named-module-function hook (SPEC 10.7 Module environment
    /// transfer): consulted before `resolve_vm_function` when the
    /// identity has a name. Return Some(destination value) to bind the
    /// function through the destination's copied module environment
    /// (the materializer memoizes it, preserving aliasing); return None
    /// to fall through to ordinary closure rebinding. `captures` are
    /// the already-materialized captures, available for validation.
    fn resolve_named_module_function(
        &self,
        _identity: &VmFunctionIdentity,
        _captures: &[Option<Value>],
    ) -> Result<Option<Value>, HostError> {
        Ok(None)
    }

    /// Rebind a native function by module/export to the destination's
    /// fresh native instance.
    fn resolve_native_function(&self, identity: &NativeFunctionIdentity) -> Result<Value, HostError> {
        let val = match identity.async_func {
            Some(f) => NativeFnVal::new_async(
                identity.module.clone(),
                identity.name.clone(),
                identity.arity,
                f,
                identity.source_interpreter_id,
            ),
            None => NativeFnVal::new_sync(
                identity.module.clone(),
                identity.name.clone(),
                identity.arity,
                identity.func,
                identity.source_interpreter_id,
            ),
        };
        Ok(Value::NativeFunction(Rc::new(val)))
    }

    /// Rebind a builtin by name.
    fn resolve_builtin(&self, name: &str) -> Result<Value, HostError> {
        Ok(Value::Builtin(name.to_string()))
    }

    /// Create the destination record declaration for a snapshot type node.
    fn resolve_record_type(&self, key: &RecordTypeKey) -> Result<Rc<RecordTypeVal>, HostError> {
        Ok(key.to_type())
    }

    /// Create the destination enum declaration for a snapshot type node.
    fn resolve_enum_type(&self, key: &EnumTypeKey) -> Result<Rc<EnumTypeVal>, HostError> {
        Ok(key.to_type())
    }

    /// Materialize a host payload captured by host_snapshot. The
    /// default handles both policies: Shared yields another handle
    /// to the same resource; Transferred restores an independent
    /// destination value from the snapshot payload. Destination
    /// resolvers with a host-type registry override the
    /// resolve_shared_host / resolve_transferred_host hooks below
    /// (keyed by type name / descriptor identity) instead.
    fn resolve_host(&self, host: &HostTransferSnapshot) -> Result<Value, HostError> {
        match host {
            HostTransferSnapshot::Shared(handle) => Ok(match self.resolve_shared_host(handle)? {
                Some(value) => value,
                None => handle.to_value(),
            }),
            HostTransferSnapshot::Transferred(payload) => Ok(match self.resolve_transferred_host(payload.type_name(), payload.payload())? {
                Some(value) => value,
                None => {
                    let descriptor = Rc::new((**payload.descriptor()).clone());
                    descriptor.restore_wrapped(payload.payload())?
                }
            }),
        }
    }

    /// Destination-registry hook for Shared handles: return Some to
    /// bind the handle through the destination isolate's descriptor
    /// for its type, or None for the default same-resource handle.
    fn resolve_shared_host(&self, _handle: &SharedHostHandle) -> Result<Option<Value>, HostError> {
        Ok(None)
    }

    /// Destination-registry hook for Transferred payloads, keyed by
    /// host type name: return Some to restore through the destination
    /// descriptor, or None to restore through the snapshot descriptor.
    fn resolve_transferred_host(&self, _type_name: &str, _payload: &(dyn Any + Send + Sync)) -> Result<Option<Value>, HostError> {
        Ok(None)
    }
}

/// Same-interpreter resolver: rebuilds equivalent destination values
/// from snapshot identities (fresh cells/types/functions, rebound
/// builtins/native functions by their stored pointers). Executors
/// override the identity/resolve hooks to rebind across isolates,
/// copied module environments, and fresh native instances.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultTransferResolver;

impl TransferResolver for DefaultTransferResolver {}

/// An owned, isolate-neutral transfer snapshot: an arena of nodes plus
/// an ordered root set. Send and deterministically droppable; see the
/// module documentation. Cloning a snapshot preserves its logical
/// identity (`id`): clones share the arena contents (host payloads
/// are Arc-shared opaque data) and materialize independently, which
/// lets a receiver peek-materialize a head message before committing
/// to consume it (SPEC 10.7 atomic transfer) and still recognize
/// the popped original by id.
#[derive(Clone)]
pub struct TransferSnapshot {
    id: u64,
    nodes: Vec<TransferNode>,
    roots: Vec<NodeId>,
    // Cached handle indexes derived from `nodes` once at build
    // (nodes are immutable afterwards): first-encountered node ids
    // per distinct channel / shared host, plus identity-pointer sets
    // for O(1) membership. They hold no `Arc` clones of their own,
    // so snapshot strong-reference counts are exactly as before.
    channel_node_ids: Vec<NodeId>,
    channel_ptrs: HashSet<usize>,
    shared_host_node_ids: Vec<NodeId>,
    shared_host_ptrs: HashSet<usize>,
}

impl fmt::Debug for TransferSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Derived handle indexes are omitted: they are a pure
        // function of `nodes`, so the debug output is unchanged.
        f.debug_struct("TransferSnapshot")
            .field("id", &self.id)
            .field("nodes", &self.nodes)
            .field("roots", &self.roots)
            .finish()
    }
}

/// First-encounter handle indexes over a finished arena, in one
/// linear pass: node ids of the first node holding each distinct
/// channel (`Arc` core identity) or shared host resource, in arena
/// order, plus the identity-pointer set for membership tests.
fn index_snapshot_handles(
    nodes: &[TransferNode],
) -> (Vec<NodeId>, HashSet<usize>, Vec<NodeId>, HashSet<usize>) {
    let mut channel_node_ids = Vec::new();
    let mut channel_ptrs = HashSet::new();
    let mut shared_host_node_ids = Vec::new();
    let mut shared_host_ptrs = HashSet::new();
    for (index, node) in nodes.iter().enumerate() {
        match node {
            TransferNode::Channel(shared) => {
                if channel_ptrs.insert(Arc::as_ptr(shared) as usize) {
                    channel_node_ids.push(NodeId(index));
                }
            }
            TransferNode::Host(HostTransferSnapshot::Shared(handle)) => {
                if shared_host_ptrs.insert(handle.identity_ptr()) {
                    shared_host_node_ids.push(NodeId(index));
                }
            }
            _ => {}
        }
    }
    (channel_node_ids, channel_ptrs, shared_host_node_ids, shared_host_ptrs)
}

static NEXT_SNAPSHOT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl TransferSnapshot {
    /// Snapshot one source value with the default resolver.
    pub fn from_value(value: &Value) -> Result<Self, HostError> {
        Self::from_value_with(value, &DefaultTransferResolver)
    }

    /// Snapshot one source value with build hooks.
    pub fn from_value_with(value: &Value, resolver: &dyn TransferResolver) -> Result<Self, HostError> {
        Self::from_roots_with(std::slice::from_ref(value), resolver)
    }

    /// Snapshot several roots (e.g. callable + arguments), preserving
    /// root order and cross-root aliasing/identity.
    pub fn from_roots(values: &[Value]) -> Result<Self, HostError> {
        Self::from_roots_with(values, &DefaultTransferResolver)
    }

    /// Snapshot several roots with build hooks.
    pub fn from_roots_with(values: &[Value], resolver: &dyn TransferResolver) -> Result<Self, HostError> {
        let mut builder = Builder::new(resolver);
        let mut roots = Vec::with_capacity(values.len());
        for value in values {
            roots.push(builder.build(value)?);
        }
        let (channel_node_ids, channel_ptrs, shared_host_node_ids, shared_host_ptrs) =
            index_snapshot_handles(&builder.nodes);
        Ok(TransferSnapshot {
            id: NEXT_SNAPSHOT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            nodes: builder.nodes,
            roots,
            channel_node_ids,
            channel_ptrs,
            shared_host_node_ids,
            shared_host_ptrs,
        })
    }

    /// Logical identity of this snapshot build: clones share the
    /// id, distinct builds never do. A receiver that materialized
    /// a peeked clone recognizes the subsequently popped original
    /// snapshot by this id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Snapshot arena nodes (index = NodeId).
    pub fn nodes(&self) -> &[TransferNode] {
        &self.nodes
    }

    /// Ordered root node ids.
    pub fn roots(&self) -> &[NodeId] {
        &self.roots
    }

    pub fn root_count(&self) -> usize {
        self.roots.len()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// Strong channel handles stored in this snapshot, deduplicated by
    /// shared identity (Arc::ptr_eq) in first-encountered arena order.
    /// These are the snapshot's internal edges for the channel-graph
    /// collector (SPEC 10.7 Collector and leak-freedom integration):
    /// each is an external-matching strong reference — creating the
    /// snapshot added that reference, materializing converts it to a
    /// destination-isolate alias of the same channel, and dropping the
    /// snapshot releases it. Handles nested anywhere in the graph
    /// (containers, cells, captures, records, map keys/values) are
    /// included because the arena is a flat enumeration of every node.
    pub fn channel_handles(&self) -> Vec<Arc<ChannelShared>> {
        let mut out = Vec::with_capacity(self.channel_node_ids.len());
        for node_id in &self.channel_node_ids {
            if let TransferNode::Channel(shared) = &self.nodes[node_id.0] {
                out.push(shared.clone());
            }
        }
        out
    }

    /// Iterator form of `channel_handles` (same deduplicated strong refs).
    pub fn channels(&self) -> impl Iterator<Item = Arc<ChannelShared>> + '_ {
        self.channel_handles().into_iter()
    }

    /// Borrowed form of `channel_handles`: references to the same
    /// deduplicated strong handles, in first-encountered arena order,
    /// without cloning any `Arc`. Crate-internal collector paths
    /// (marking and sweep edge counting) enumerate distinct edges
    /// through this so duplicate (snapshot, target) incidences cost
    /// no atomic strong-count churn for discarded clones.
    pub(crate) fn channel_handle_refs(&self) -> impl Iterator<Item = &Arc<ChannelShared>> + '_ {
        self.channel_node_ids.iter().filter_map(|node_id| {
            if let TransferNode::Channel(shared) = &self.nodes[node_id.0] {
                Some(shared)
            } else {
                None
            }
        })
    }

    /// Whether this snapshot holds a strong reference to `shared`
    /// (O(1) membership in the build-time handle index).
    pub fn contains_channel(&self, shared: &Arc<ChannelShared>) -> bool {
        self.channel_ptrs.contains(&(Arc::as_ptr(shared) as usize))
    }

    /// Strong shared host handles stored in this snapshot, deduplicated
    /// by shared identity in first-encountered arena order. Like
    /// channel_handles, each is a strong reference: creating the
    /// snapshot added it, materializing converts it to a destination
    /// alias of the same resource, dropping releases it. Shared host
    /// handles are opaque leaves, never traversed beyond this list.
    pub fn shared_host_handles(&self) -> Vec<SharedHostHandle> {
        let mut out = Vec::with_capacity(self.shared_host_node_ids.len());
        for node_id in &self.shared_host_node_ids {
            if let TransferNode::Host(HostTransferSnapshot::Shared(handle)) = &self.nodes[node_id.0] {
                out.push(handle.clone());
            }
        }
        out
    }

    /// Whether this snapshot holds a strong reference to `handle`
    /// (O(1) membership in the build-time handle index).
    pub fn contains_shared_host(&self, handle: &SharedHostHandle) -> bool {
        self.shared_host_ptrs.contains(&handle.identity_ptr())
    }

    /// Materialize all roots in order with one shared memoization
    /// universe: aliasing and cycles (including cross-root sharing of
    /// cells, functions, types, and channels) are preserved within the
    /// result set. On error no partial Vec is returned.
    pub fn materialize_roots(&self, resolver: &dyn TransferResolver) -> Result<Vec<Value>, HostError> {
        let mut materializer = Materializer::new(resolver, &self.nodes);
        let mut out = Vec::with_capacity(self.roots.len());
        for root in &self.roots {
            out.push(materializer.materialize_node(*root)?);
        }
        Ok(out)
    }

    /// Materialize a single-root snapshot (the common callable/message
    /// case). Errors if the snapshot does not have exactly one root.
    pub fn materialize(&self, resolver: &dyn TransferResolver) -> Result<Value, HostError> {
        if self.roots.len() != 1 {
            return Err(HostError::value(format!(
                "transfer snapshot must have exactly one root to materialize as a value, got {} roots",
                self.roots.len()
            )));
        }
        let mut materializer = Materializer::new(resolver, &self.nodes);
        materializer.materialize_node(self.roots[0])
    }

    /// Materialize a single-root snapshot with the default resolver.
    pub fn materialize_default(&self) -> Result<Value, HostError> {
        self.materialize(&DefaultTransferResolver)
    }
}

struct Builder<'a> {
    resolver: &'a dyn TransferResolver,
    nodes: Vec<TransferNode>,
    lists: HashMap<usize, NodeId>,
    maps: HashMap<usize, NodeId>,
    records: HashMap<usize, NodeId>,
    enums: HashMap<usize, NodeId>,
    cells: HashMap<usize, NodeId>,
    vm_functions: HashMap<usize, NodeId>,
    native_functions: HashMap<usize, NodeId>,
    builtins: HashMap<String, NodeId>,
    channels: HashMap<usize, NodeId>,
    hosts: HashMap<usize, NodeId>,
    record_types: HashMap<usize, NodeId>,
    enum_types: HashMap<usize, NodeId>,
}

impl<'a> Builder<'a> {
    fn new(resolver: &'a dyn TransferResolver) -> Self {
        Builder {
            resolver,
            nodes: Vec::new(),
            lists: HashMap::new(),
            maps: HashMap::new(),
            records: HashMap::new(),
            enums: HashMap::new(),
            cells: HashMap::new(),
            vm_functions: HashMap::new(),
            native_functions: HashMap::new(),
            builtins: HashMap::new(),
            channels: HashMap::new(),
            hosts: HashMap::new(),
            record_types: HashMap::new(),
            enum_types: HashMap::new(),
        }
    }

    fn alloc(&mut self, node: TransferNode) -> NodeId {
        let id = NodeId(self.nodes.len());
        self.nodes.push(node);
        id
    }

    fn replace(&mut self, id: NodeId, node: TransferNode) {
        self.nodes[id.0] = node;
    }

    fn record_type_node(&mut self, typ: &Rc<RecordTypeVal>) -> Result<NodeId, HostError> {
        let ptr = Rc::as_ptr(typ) as usize;
        if let Some(id) = self.record_types.get(&ptr) {
            return Ok(*id);
        }
        let key = self.resolver.record_type_key(typ)?;
        let id = self.alloc(TransferNode::RecordType(key));
        self.record_types.insert(ptr, id);
        Ok(id)
    }

    fn enum_type_node(&mut self, typ: &Rc<EnumTypeVal>) -> Result<NodeId, HostError> {
        let ptr = Rc::as_ptr(typ) as usize;
        if let Some(id) = self.enum_types.get(&ptr) {
            return Ok(*id);
        }
        let key = self.resolver.enum_type_key(typ)?;
        let id = self.alloc(TransferNode::EnumType(key));
        self.enum_types.insert(ptr, id);
        Ok(id)
    }

    fn builtin_node(&mut self, name: &str) -> NodeId {
        if let Some(id) = self.builtins.get(name) {
            return *id;
        }
        let id = self.alloc(TransferNode::Builtin(name.to_string()));
        self.builtins.insert(name.to_string(), id);
        id
    }

    fn build(&mut self, value: &Value) -> Result<NodeId, HostError> {
        match value {
            Value::None => Ok(self.alloc(TransferNode::None)),
            Value::Bool(b) => Ok(self.alloc(TransferNode::Bool(*b))),
            Value::Number(n) => Ok(self.alloc(TransferNode::Number(*n))),
            Value::Str(s) => Ok(self.alloc(TransferNode::Str(s.as_str().to_owned()))),
            Value::Bytes(data) => Ok(self.alloc(TransferNode::Bytes((**data).clone()))),
            Value::List(items) => {
                let ptr = Rc::as_ptr(items) as usize;
                if let Some(id) = self.lists.get(&ptr) {
                    return Ok(*id);
                }
                let id = self.alloc(TransferNode::List(Vec::new()));
                self.lists.insert(ptr, id);
                let mut children = Vec::with_capacity(items.len());
                for item in items.iter() {
                    children.push(self.build(item)?);
                }
                self.replace(id, TransferNode::List(children));
                Ok(id)
            }
            Value::Map(pairs) => {
                let ptr = Rc::as_ptr(pairs) as usize;
                if let Some(id) = self.maps.get(&ptr) {
                    return Ok(*id);
                }
                let id = self.alloc(TransferNode::Map(Vec::new()));
                self.maps.insert(ptr, id);
                let mut built = Vec::with_capacity(pairs.len());
                for (key, val) in pairs.iter() {
                    let key_id = self.build(key)?;
                    let val_id = self.build(val)?;
                    built.push((key_id, val_id));
                }
                self.replace(id, TransferNode::Map(built));
                Ok(id)
            }
            Value::Record(rec) => {
                let ptr = Rc::as_ptr(rec) as usize;
                if let Some(id) = self.records.get(&ptr) {
                    return Ok(*id);
                }
                let typ_id = self.record_type_node(&rec.typ)?;
                let id = self.alloc(TransferNode::Record { typ: typ_id, fields: Vec::new() });
                self.records.insert(ptr, id);
                let mut fields = Vec::with_capacity(rec.fields.len());
                for field in &rec.fields {
                    fields.push(self.build(field)?);
                }
                self.replace(id, TransferNode::Record { typ: typ_id, fields });
                Ok(id)
            }
            Value::EnumValue(ev) => {
                let ptr = Rc::as_ptr(ev) as usize;
                if let Some(id) = self.enums.get(&ptr) {
                    return Ok(*id);
                }
                let typ_id = self.enum_type_node(ev.enum_type())?;
                // Snapshot boundary (#100): names are materialized as
                // Strings here (and only here) from the normalized
                // iteration; the snapshot format is unchanged.
                let id = self.alloc(TransferNode::Enum { typ: typ_id, variant: String::new(), fields: Vec::new() });
                self.enums.insert(ptr, id);
                let mut fields = Vec::with_capacity(ev.field_count());
                for (name, field) in ev.iter_fields() {
                    fields.push((name.to_string(), self.build(field)?));
                }
                self.replace(id, TransferNode::Enum { typ: typ_id, variant: ev.variant().to_string(), fields });
                Ok(id)
            }
            Value::EnumType(typ) => self.enum_type_node(typ),
            Value::RecordType(typ) => self.record_type_node(typ),
            Value::Error(payload) => Ok(self.alloc(TransferNode::Error {
                kind: payload.kind.clone(),
                message: payload.message.clone(),
            })),
            Value::Cell(cell) => {
                let ptr = Rc::as_ptr(cell) as usize;
                if let Some(id) = self.cells.get(&ptr) {
                    return Ok(*id);
                }
                let id = self.alloc(TransferNode::Cell { value: None });
                self.cells.insert(ptr, id);
                // Clone the interior handle first so no RefCell borrow is
                // held across the recursive walk (which may revisit this cell).
                let interior = cell.get();
                let child = self.build(&interior)?;
                self.replace(id, TransferNode::Cell { value: Some(child) });
                Ok(id)
            }
            Value::VmFunction(func) => {
                let ptr = Rc::as_ptr(func) as usize;
                if let Some(id) = self.vm_functions.get(&ptr) {
                    return Ok(*id);
                }
                let identity = self.resolver.vm_function_identity(func)?;
                let id = self.alloc(TransferNode::VmFunction { identity: identity.clone(), captures: Vec::new() });
                self.vm_functions.insert(ptr, id);
                let mut captures = Vec::with_capacity(func.captures.len());
                for capture in func.captures.iter() {
                    match capture {
                        Some(v) => captures.push(Some(self.build(v)?)),
                        None => captures.push(None),
                    }
                }
                self.replace(id, TransferNode::VmFunction { identity, captures });
                Ok(id)
            }
            Value::NativeFunction(func) => {
                let ptr = Rc::as_ptr(func) as usize;
                if let Some(id) = self.native_functions.get(&ptr) {
                    return Ok(*id);
                }
                let identity = self.resolver.native_function_identity(func)?;
                let id = self.alloc(TransferNode::NativeFunction(identity));
                self.native_functions.insert(ptr, id);
                Ok(id)
            }
            Value::Builtin(name) => Ok(self.builtin_node(name)),
            Value::BuiltinRef(name) => Ok(self.builtin_node(name)),
            Value::Channel(ch) => {
                let shared = ch.shared_handle();
                let ptr = Arc::as_ptr(&shared) as usize;
                if let Some(id) = self.channels.get(&ptr) {
                    return Ok(*id);
                }
                let id = self.alloc(TransferNode::Channel(shared));
                self.channels.insert(ptr, id);
                Ok(id)
            }
            Value::Task(_) => Err(HostError::value(CANNOT_TRANSFER_TASK_MESSAGE)),
            Value::Module(_) => Err(HostError::value(CANNOT_TRANSFER_MODULE_MESSAGE)),
            Value::Host(host) => {
                let key = match host.shared_handle() {
                    Some(handle) => handle.identity_ptr(),
                    None => Rc::as_ptr(host) as usize,
                };
                if let Some(id) = self.hosts.get(&key) { return Ok(*id); }
                match self.resolver.host_snapshot(host)? {
                    Some(payload) => {
                        let id = self.alloc(TransferNode::Host(payload));
                        self.hosts.insert(key, id);
                        Ok(id)
                    }
                    None => Err(HostError::value(CANNOT_TRANSFER_HOST_MESSAGE)),
                }
            }
        }
    }
}

struct Materializer<'a> {
    resolver: &'a dyn TransferResolver,
    nodes: &'a [TransferNode],
    values: HashMap<NodeId, Value>,
    record_types: HashMap<NodeId, Rc<RecordTypeVal>>,
    enum_types: HashMap<NodeId, Rc<EnumTypeVal>>,
}

impl<'a> Materializer<'a> {
    fn new(resolver: &'a dyn TransferResolver, nodes: &'a [TransferNode]) -> Self {
        Materializer {
            resolver,
            nodes,
            values: HashMap::new(),
            record_types: HashMap::new(),
            enum_types: HashMap::new(),
        }
    }

    fn remember(&mut self, id: NodeId, value: Value) -> Value {
        self.values.insert(id, value.clone());
        value
    }

    fn record_type(&mut self, id: NodeId) -> Result<Rc<RecordTypeVal>, HostError> {
        if let Some(typ) = self.record_types.get(&id) {
            return Ok(typ.clone());
        }
        let nodes = self.nodes;
        let key = match nodes.get(id.0) {
            Some(TransferNode::RecordType(key)) => key,
            _ => {
                return Err(HostError::value(
                    "transfer snapshot record node does not reference a record type node",
                ))
            }
        };
        let typ = self.resolver.resolve_record_type(key)?;
        self.record_types.insert(id, typ.clone());
        self.values.insert(id, Value::RecordType(typ.clone()));
        Ok(typ)
    }

    fn enum_type(&mut self, id: NodeId) -> Result<Rc<EnumTypeVal>, HostError> {
        if let Some(typ) = self.enum_types.get(&id) {
            return Ok(typ.clone());
        }
        let nodes = self.nodes;
        let key = match nodes.get(id.0) {
            Some(TransferNode::EnumType(key)) => key,
            _ => {
                return Err(HostError::value(
                    "transfer snapshot enum node does not reference an enum type node",
                ))
            }
        };
        let typ = self.resolver.resolve_enum_type(key)?;
        self.enum_types.insert(id, typ.clone());
        self.values.insert(id, Value::EnumType(typ.clone()));
        Ok(typ)
    }

    fn materialize_node(&mut self, id: NodeId) -> Result<Value, HostError> {
        if let Some(value) = self.values.get(&id) {
            return Ok(value.clone());
        }
        let nodes = self.nodes;
        let node = match nodes.get(id.0) {
            Some(node) => node,
            None => return Err(HostError::value("transfer snapshot node index out of range")),
        };
        match node {
            TransferNode::None => Ok(self.remember(id, Value::None)),
            TransferNode::Bool(b) => {
                let b = *b;
                Ok(self.remember(id, Value::Bool(b)))
            }
            TransferNode::Number(n) => {
                let n = *n;
                Ok(self.remember(id, Value::Number(n)))
            }
            TransferNode::Str(s) => Ok(self.remember(id, Value::str(s))),
            TransferNode::Bytes(data) => Ok(self.remember(id, Value::bytes(data.clone()))),
            TransferNode::List(children) => {
                let children: Vec<NodeId> = children.clone();
                let mut items = Vec::with_capacity(children.len());
                for child in children {
                    items.push(self.materialize_node(child)?);
                }
                Ok(self.remember(id, Value::list(items)))
            }
            TransferNode::Map(pairs) => {
                let pairs: Vec<(NodeId, NodeId)> = pairs.clone();
                let mut built = Vec::with_capacity(pairs.len());
                for (key_id, val_id) in pairs {
                    let key = self.materialize_node(key_id)?;
                    let val = self.materialize_node(val_id)?;
                    built.push((key, val));
                }
                // Checked construction: rejects NaN-containing keys and
                // folds duplicate equal keys, exactly as a destination
                // map literal would (SPEC 4.8). Failure aborts atomically.
                let value = Value::map(built)?;
                Ok(self.remember(id, value))
            }
            TransferNode::Record { typ, fields } => {
                let typ_id = *typ;
                let field_ids: Vec<NodeId> = fields.clone();
                let rec_type = self.record_type(typ_id)?;
                if rec_type.fields().len() != field_ids.len() {
                    return Err(HostError::value(format!(
                        "transfer snapshot record '{}' has {} fields but the resolved record type declares {}",
                        rec_type.name(),
                        field_ids.len(),
                        rec_type.fields().len()
                    )));
                }
                let mut field_values = Vec::with_capacity(field_ids.len());
                for field_id in field_ids {
                    field_values.push(self.materialize_node(field_id)?);
                }
                Ok(self.remember(id, Value::Record(Rc::new(RecordVal { typ: rec_type, fields: field_values }))))
            }
            TransferNode::Enum { typ, variant, fields } => {
                let typ_id = *typ;
                let variant = variant.clone();
                let field_specs: Vec<(String, NodeId)> = fields.clone();
                let enum_type = self.enum_type(typ_id)?;
                let declared = enum_type.variant(&variant).ok_or_else(|| {
                    HostError::value(format!(
                        "transfer snapshot enum '{}' variant '{}' is not declared by the resolved enum type",
                        enum_type.name(), variant
                    ))
                })?;
                let declared_names: Vec<String> = declared.fields().to_vec();
                let snapshot_names: Vec<String> = field_specs.iter().map(|(name, _)| name.clone()).collect();
                if declared_names != snapshot_names {
                    return Err(HostError::value(format!(
                        "transfer snapshot enum '{}.{}' fields do not match the resolved enum type declaration",
                        enum_type.name(), variant
                    )));
                }
                let mut field_values = Vec::with_capacity(field_specs.len());
                for (name, field_id) in field_specs {
                    field_values.push((name, self.materialize_node(field_id)?));
                }
                Ok(self.remember(id, Value::EnumValue(Rc::new(EnumVal::new(enum_type, variant, field_values)))))
            }
            TransferNode::RecordType(_) => {
                let typ = self.record_type(id)?;
                Ok(Value::RecordType(typ))
            }
            TransferNode::EnumType(_) => {
                let typ = self.enum_type(id)?;
                Ok(Value::EnumType(typ))
            }
            TransferNode::Error { kind, message } => {
                Ok(self.remember(id, Value::error(kind.clone(), message.clone())))
            }
            TransferNode::Cell { value } => {
                let interior_id = *value;
                let dest_cell = Rc::new(CellVal::new(Value::None));
                let dest_value = Value::Cell(dest_cell.clone());
                // Memoize the fresh cell before resolving its interior so
                // cycles through this cell resolve to this same cell.
                self.values.insert(id, dest_value.clone());
                let interior = match interior_id {
                    Some(child) => self.materialize_node(child)?,
                    None => Value::None,
                };
                dest_cell.set(interior);
                Ok(dest_value)
            }
            TransferNode::VmFunction { identity, captures } => {
                let identity = identity.clone();
                let capture_ids: Vec<Option<NodeId>> = captures.clone();
                let mut capture_values: Vec<Option<Value>> = Vec::with_capacity(capture_ids.len());
                for capture_id in capture_ids {
                    match capture_id {
                        Some(child) => capture_values.push(Some(self.materialize_node(child)?)),
                        None => capture_values.push(None),
                    }
                }
                if identity.name.is_some() {
                    if let Some(value) = self.resolver.resolve_named_module_function(&identity, &capture_values)? {
                        return Ok(self.remember(id, value));
                    }
                }
                let value = self.resolver.resolve_vm_function(&identity, capture_values)?;
                Ok(self.remember(id, value))
            }
            TransferNode::NativeFunction(identity) => {
                let value = self.resolver.resolve_native_function(identity)?;
                Ok(self.remember(id, value))
            }
            TransferNode::Builtin(name) => {
                let value = self.resolver.resolve_builtin(name)?;
                Ok(self.remember(id, value))
            }
            TransferNode::Channel(shared) => {
                let value = Value::channel_with_shared(shared.clone());
                Ok(self.remember(id, value))
            }
            TransferNode::Host(payload) => {
                let value = self.resolver.resolve_host(payload)?;
                Ok(self.remember(id, value))
            }
        }
    }
}