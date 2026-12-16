//! Register-based bytecode VM (SPEC §13.4).
//!
//! The compiler lives in `bytecode`/`compiler`; runtime execution and host
//! integration live in `runtime`. Both share the interpreter's module loading,
//! host-callback bridge, and Cell-rooted cycle collector.

pub mod bytecode;
pub mod compiler;
pub mod disasm;
mod runtime;

pub use bytecode::{Proto, SharedProto};
use crate::interpreter::isolates::IsolateShared;
use levitas_core::error::RuntimeError;
use levitas_core::channel::{WaitOutcome, WaitToken};
use levitas_core::host::{BoxedHostOp, HostWaker, NativeFnVal};
use levitas_core::value::{ChannelShared, EnumTypeVal, RecordTypeVal, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

/// Deterministic VM work counters (`vm-counters` feature).
///
/// `steps` counts logical instructions executed (a `WIDE` prefix and its
/// operand count as one instruction, matching `decode_instruction`), `opcodes`
/// is the per-opcode histogram, and the remaining fields count selected
/// instruction classes at dispatch time.
#[derive(Debug, Clone)]
pub struct ExecCounters {
    pub steps: u64,
    pub opcodes: [u64; 256],
    pub calls: u64,
    pub method_calls: u64,
    pub awaits: u64,
}

impl Default for ExecCounters {
    fn default() -> Self {
        Self {
            steps: 0,
            opcodes: [0; 256],
            calls: 0,
            method_calls: 0,
            awaits: 0,
        }
    }
}

impl ExecCounters {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    #[inline]
    pub fn record_step(&mut self, op: u8) {
        self.steps += 1;
        self.opcodes[op as usize] += 1;
    }
}

/// Per-type field-order indexes for record/enum construction (#43),
/// cached on the interpreter so repeated constructions do not rescan
/// the declared fields (or, for enums, the declared variants) on
/// every execution.
///
/// Keys are allocation addresses of the type values (nominal identity
/// is the Rc allocation, as in the collector registries); the stored
/// Weak keeps no type alive and is checked with Rc::ptr_eq on every
/// hit, so a descriptor is only reused for the exact allocation it was
/// built from, and a dead entry is rebuilt (and replaced) instead of
/// ever being trusted for a different allocation.
#[derive(Debug, Default)]
pub(crate) struct ConstructIndexCache {
    records: HashMap<usize, (Weak<RecordTypeVal>, Rc<RecordConstructIndex>)>,
    enums: HashMap<usize, (Weak<EnumTypeVal>, Rc<EnumConstructIndex>)>,
}

/// Declared-field lookup for one record type: each field name maps to
/// every declared slot carrying that name (exactly one for ordinary
/// declarations; parser-built types cannot repeat a name, but filling
/// every matching slot reproduces the previous per-declared find
/// behavior for that degenerate case too).
#[derive(Debug)]
pub(crate) struct RecordConstructIndex {
    slots_by_field: HashMap<String, Rc<[usize]>>,
}

impl RecordConstructIndex {
    pub(crate) fn declared_slots(&self, name: &str) -> Option<&[usize]> {
        self.slots_by_field.get(name).map(|slots| &**slots)
    }
}

/// Declared variant/field lookup for one enum type. The variant map
/// keeps the first variant of a given name, matching
/// EnumTypeVal::variant linear find; field maps are parallel to
/// EnumTypeVal::variants and follow the same multi-slot rule as
/// records.
#[derive(Debug)]
pub(crate) struct EnumConstructIndex {
    variant_by_name: HashMap<String, usize>,
    slots_by_variant_field: Vec<HashMap<String, Rc<[usize]>>>,
}

impl EnumConstructIndex {
    pub(crate) fn variant_index(&self, name: &str) -> Option<usize> {
        self.variant_by_name.get(name).copied()
    }

    pub(crate) fn declared_slots(&self, variant: usize, name: &str) -> Option<&[usize]> {
        self.slots_by_variant_field[variant].get(name).map(|slots| &**slots)
    }
}

fn construct_field_slots(fields: &[String]) -> HashMap<String, Rc<[usize]>> {
    let mut slots_by_field: HashMap<String, Vec<usize>> = HashMap::new();
    for (slot, name) in fields.iter().enumerate() {
        slots_by_field.entry(name.clone()).or_default().push(slot);
    }
    slots_by_field
        .into_iter()
        .map(|(name, slots)| (name, Rc::from(slots)))
        .collect()
}

impl ConstructIndexCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_index(&mut self, typ: &Rc<RecordTypeVal>) -> Rc<RecordConstructIndex> {
        let key = Rc::as_ptr(typ) as usize;
        if let Some((live, index)) = self.records.get(&key) {
            if live.upgrade().is_some_and(|current| Rc::ptr_eq(&current, typ)) {
                return index.clone();
            }
        }
        let index = Rc::new(RecordConstructIndex {
            slots_by_field: construct_field_slots(&typ.fields),
        });
        self.records.insert(key, (Rc::downgrade(typ), index.clone()));
        index
    }

    pub(crate) fn enum_index(&mut self, decl: &Rc<EnumTypeVal>) -> Rc<EnumConstructIndex> {
        let key = Rc::as_ptr(decl) as usize;
        if let Some((live, index)) = self.enums.get(&key) {
            if live.upgrade().is_some_and(|current| Rc::ptr_eq(&current, decl)) {
                return index.clone();
            }
        }
        let mut variant_by_name: HashMap<String, usize> = HashMap::new();
        let mut slots_by_variant_field = Vec::with_capacity(decl.variants.len());
        for (variant, vdecl) in decl.variants.iter().enumerate() {
            variant_by_name.entry(vdecl.name.clone()).or_insert(variant);
            slots_by_variant_field.push(construct_field_slots(&vdecl.fields));
        }
        let index = Rc::new(EnumConstructIndex {
            variant_by_name,
            slots_by_variant_field,
        });
        self.enums.insert(key, (Rc::downgrade(decl), index.clone()));
        index
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    Normal,
    Return,
    Break,
    Continue,
    Error,
}

#[derive(Debug, Clone)]
pub struct TryState {
    pub completion: Completion,
    pub value: Option<Value>,
    pub error: Option<RuntimeError>,
    pub line: usize,
    /// True only for a `continue` lexically inside a `finally` body
    /// crossing an outer `finally` (SPEC 6.7): such a continue
    /// overrides pending cancellation, so the final finally dispatch
    /// must not safepoint it (unlike a try/catch-body continue, which
    /// resumes at the loop header as a loop back-edge safepoint).
    pub from_finally: bool,
}

impl Default for TryState {
    fn default() -> Self {
        TryState {
            completion: Completion::Normal,
            value: None,
            error: None,
            line: 0,
            from_finally: false,
        }
    }
}

/// Lifecycle state of one task in its isolate (SPEC 6.7): unstarted,
/// running (including suspended/ready), or completed with a cached
/// outcome (value or error value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskState {
    Unstarted,
    Running,
    Completed,
}

/// What a task executes when it starts. `VmFrame` is the pre-built call
/// frame of an async-function call: argument-binding checks already ran
/// at the call site, while default expressions and the body (the proto
/// prologue/code) run only once the frame starts executing.
pub(crate) enum TaskKind {
    VmFrame(Frame),
    /// A `std.task.scope`/`std.task.shield` task (SPEC 6.7): when the
    /// task starts it invokes `callable(args...)` as its body in its own
    /// fresh structured scope. If the invocation returns a task value,
    /// the invoking task awaits and adopts that task as its result.
    Invoke { callable: Value, args: Vec<Value> },
    /// Internal embedder wrapper (`Interpreter::await_task`): awaits
    /// and adopts one target task as its body result. Never exposed to
    /// script code.
    AwaitTask(Value),
    /// An async host operation (SPEC 10.6): calling an async native
    /// module function or an async host method returns a new unstarted
    /// lazy task of this kind. Nothing (no producer) runs until the task
    /// starts; at that point the bridge invokes the producer once and
    /// either completes with its ready result or suspends on the
    /// returned pending HostOp (stored in TaskRuntime::host_op).
    HostOp(HostOpStart),
    /// The lazy task behind `std.task.yield_now()` (SPEC 6.7).
    YieldNow,
    /// A lazy std.channel send operation (SPEC 10.7): `ch.send(value)`
    /// evaluated receiver+argument at the call site and bound both
    /// here; the transfer snapshot is built and the send executes
    /// only when this task starts.
    ChannelSend { channel: Arc<ChannelShared>, value: Value, line: usize },
    /// A lazy std.channel receive operation (SPEC 10.7):
    /// `ch.receive()` bound the receiver handle at the call site.
    ChannelReceive { channel: Arc<ChannelShared>, line: usize },
    /// A bare `Value::task` shell with no bound callable (host-made
    /// handles): starting it completes with `none`.
    Orphan,
    /// Root-task module initialization: the resumable step machine in
    /// `TaskRuntime::init` drives dependency-first module bodies.
    ModuleInit,
    /// A `std.isolate.spawn` parent handle (SPEC 10.7): the task runs
    /// on a child OS thread; this runtime only records the shared
    /// cancellation/join state until the thread-safe insertion queue
    /// delivers the transferred outcome and the scheduler completes it.
    External,
}

/// What an async host-operation task invokes when it starts (SPEC 10.6).
/// Arguments/receiver are ordinary evaluated values captured at the call
/// site (ordinary evaluation order already ran); the producer converts
/// them to owned host data before returning a pending operation, so no
/// strong Value is retained by the operation after the producer returns.
pub(crate) enum HostOpStart {
    Native { func: Rc<NativeFnVal>, args: Vec<Value>, line: usize },
    HostMethod { receiver: Value, method: String, args: Vec<Value>, line: usize },
}

/// A pending host operation attached to a suspended task (SPEC 10.6):
/// the owned operation plus the waker/generation used to wake its task
/// exactly once per generation. Stale wakes (generation mismatch, op
/// already gone) are ignored by the scheduler.
pub(crate) struct PendingHostOp {
    pub op: BoxedHostOp,
    pub waker: HostWaker,
    pub generation: u64,
    pub line: usize,
}

/// Thread-safe insertion queue for host-operation wakes (SPEC 10.6):
/// HostWaker handlers fired from any thread push (task key, generation)
/// here (deduplicated per generation) and also notify the isolate's
/// `ExternalWakeQueue` (see `vm_run_host_op_start`), so the scheduler
/// has exactly one blocked-wait discipline for host wakes, isolate
/// completions, and cancellation signals: it drains this queue into
/// its FIFO ready queue and blocks on the external queue's condvar.
pub(crate) struct HostWakeQueue {
    inner: Mutex<HostWakeInner>,
}

struct HostWakeInner {
    queue: VecDeque<(usize, u64)>,
    queued: HashSet<(usize, u64)>,
}

impl HostWakeQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(HostWakeQueue {
            inner: Mutex::new(HostWakeInner { queue: VecDeque::new(), queued: HashSet::new() }),
        })
    }

    pub(crate) fn push(&self, key: usize, generation: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.queued.insert((key, generation)) {
            inner.queue.push_back((key, generation));
        }
    }

    pub(crate) fn take_all(&self) -> Vec<(usize, u64)> {
        let mut inner = self.inner.lock().unwrap();
        inner.queued.clear();
        inner.queue.drain(..).collect()
    }

}

/// A task suspended on a std.channel operation (SPEC 10.7): the core
/// `WaitToken` for the registered single-endpoint wait. Holding the
/// token keeps the core waiter entry live (and its external channel
/// reference); dropping the last token cancels the wait without
/// consuming a message. `line` is the method-call line, used for
/// cancellation and send-on-closed errors at resumption.
pub(crate) struct ChannelWait {
    pub token: WaitToken,
    pub line: usize,
    /// True for a send wait (completes with none), false for receive.
    pub send: bool,
    /// The waited-on channel core: held so a wake resumption that
    /// fails to materialize a received snapshot can front-requeue
    /// it with exact edge rollback (SPEC 10.7 atomic transfer)
    /// instead of losing the message.
    pub channel: Arc<ChannelShared>,
}

/// Thread-safe sink for channel-operation wakeups (SPEC 10.7): a
/// completed core wait wakes the registered std::task::Waker, which
/// pushes only the task key here -- never interp state -- so it is
/// safe to call from any thread (another isolate committing a
/// rendezvous send, a cross-thread close). The owning isolate
/// drains this queue into its FIFO ready queue on its own thread:
/// at channel-operation points in a slice and at the scheduler loop.
///
/// Unified with the isolate ExternalWakeQueue discipline (SPEC
/// 10.7): every push also notifies that queue (generation bump +
/// condvar), exactly like host-operation wakers, so the scheduler
/// has one blocked-wait discipline for isolate completions,
/// cancellation signals, host wakes, and channel wakes. The
/// scheduler snapshots the external generation before checking
/// state and waits on that condvar when a channel wait is pending;
/// a wake landing anywhere in that window flips the generation
/// (push precedes notify) and the wait returns immediately -- no
/// missed wake, no busy spin.
pub(crate) struct ChannelWakeQueue {
    keys: Mutex<VecDeque<usize>>,
    external: Arc<crate::interpreter::isolates::ExternalWakeQueue>,
}

impl ChannelWakeQueue {
    pub fn new(external: Arc<crate::interpreter::isolates::ExternalWakeQueue>) -> Self {
        ChannelWakeQueue { keys: Mutex::new(VecDeque::new()), external }
    }
    pub fn push(&self, key: usize) {
        self.keys.lock().unwrap_or_else(|p| p.into_inner()).push_back(key);
        self.external.notify_all();
    }
    pub fn drain_into(&self, out: &mut VecDeque<usize>) {
        let mut keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        out.append(&mut keys);
    }
    pub fn is_empty(&self) -> bool {
        self.keys.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
    }
}

/// The std::task::Wake handler registered on a channel WaitToken:
/// wakes carry only the task key into the thread-safe queue above.
struct ChannelTaskWake {
    queue: Arc<ChannelWakeQueue>,
    key: usize,
}

impl std::task::Wake for ChannelTaskWake {
    fn wake(self: Arc<Self>) {
        self.queue.push(self.key);
    }
}

/// Build the waker for a channel-waiting task key.
pub(crate) fn channel_task_waker(queue: &Arc<ChannelWakeQueue>, key: usize) -> std::task::Waker {
    std::task::Waker::from(Arc::new(ChannelTaskWake { queue: queue.clone(), key }))
}

/// One owned-child record in an owner's attachment order (SPEC 6.7
/// structured scope closing): live children stay listed until they
/// complete; `unobserved_error` retains only the kind/message/line
/// needed to fail the owner at scope close.
pub(crate) struct ChildEntry {
    pub key: usize,
    pub completed: bool,
    pub unobserved_error: Option<RuntimeError>,
}

/// A task suspended at `await`: where the result lands on resumption.
/// `delivery` is filled when the target completes (or preset for the
/// `yield_now` requeue), and consumed at the head of the next slice.
pub(crate) struct PendingAwait {
    pub target: usize,
    /// Whether the awaited target was shielded when the await began;
    /// used at resumption so a completed target runtime can be evicted
    /// as soon as no handle remains reachable.
    pub target_shielded: bool,
    pub frame_pos: usize,
    pub dest: u16,
    pub delivery: Option<Result<Value, RuntimeError>>,
    /// True when this suspension is a scope/shield task adopting the
    /// task its callable returned (`frame_pos`/`dest` are dummies; the
    /// delivery becomes the invoking task's body outcome on resumption).
    pub adopt: bool,
    /// Source line of the `await` (for cancellation delivery errors).
    /// This slot is also the engine hook for the parallel channel/host
    /// slices: async channel and host operations suspend through this
    /// same pending-operation slot, check `vm_check_task_cancelled`
    /// before committing or registering a waiter, and a suspended
    /// waiter is cancelled via `vm_wake_cancelled_waiter` without
    /// consuming a message or corrupting the target's cached outcome.
    pub line: usize,
}

/// One step of resumable module initialization in the root task
/// (SPEC 6.7/9.5): dependencies initialize and bind before the importer
/// body, dependency-first and sequentially.
#[derive(Clone)]
pub(crate) enum InitStep {
    Bind { importer: usize, decl: super::ImportDeclInfo },
    Run { module_id: usize, dynamic: bool, flow_line_zero: bool, repl_result: bool },
    Freeze { module_id: usize },
}

/// Resumable module-initialization state, taken out of the root task
/// runtime for the duration of each scheduler slice.
pub(crate) struct ModuleInitProgress {
    pub loaded: Vec<super::LoadedModule>,
    /// `id -> position in loaded`, built once when the drive starts so
    /// each Run step resolves its module in O(1) (first entry wins, as
    /// the former linear `find` did); `loaded` keeps load order.
    pub loaded_by_id: HashMap<usize, usize>,
    pub steps: Vec<InitStep>,
    pub pos: usize,
    pub frame_started: bool,
    /// Value of the most recently finished Run step (the REPL result).
    pub result: Value,
}

/// Scheduler-owned state for one task handle (SPEC 6.7). Frames are the
/// suspended segment while the task is not running; outcomes are cached
/// here so every alias of the handle observes the same one-shot result.
#[allow(dead_code)]
pub(crate) struct TaskRuntime {
    pub key: usize,
    pub handle: Value,
    pub state: TaskState,
    pub kind: TaskKind,
    pub frames: Vec<Frame>,
    pub owner: Option<usize>,
    pub children: Vec<ChildEntry>,
    pub waiters: Vec<usize>,
    pub outcome: Option<Result<Value, RuntimeError>>,
    pub pending_await: Option<PendingAwait>,
    /// Suspended std.channel operation (SPEC 10.7): present while the
    /// task is registered as a channel waiter, in place of frames.
    pub channel_wait: Option<ChannelWait>,
    /// A channel outcome already detached by the cancellation path
    /// (an already-committed result token.cancel() handed back):
    /// consumed instead of the token at resumption so a committed
    /// operation is never retroactively cancelled.
    pub channel_delivery: Option<WaitOutcome>,
    /// Pending async host operation this task is suspended on (SPEC 10.6).
    pub host_op: Option<PendingHostOp>,
    pub body_outcome: Option<Result<Value, RuntimeError>>,
    /// Sticky persistent cancellation request (SPEC 6.7): set by
    /// `std.task.cancel` (propagated recursively to owned descendants
    /// and inherited at attachment), never cleared by delivery or
    /// catching; discarded only when the task completes.
    pub pending_cancelled: bool,
    /// Sticky shielding (SPEC 6.7): true for tasks created by
    /// `std.task.shield` and inherited by owned descendants at
    /// attachment. Requests are still recorded but delivery is masked.
    pub shielded: bool,
    /// True only when this task inherited a pending request from its
    /// owner at attachment (and is not shielded): the task then
    /// completes with the cancellation error at its first start
    /// without running defaults or body (SPEC 6.7 spawn rule). A
    /// request recorded later, after attachment, is delivered at the
    /// task's next cancellation point instead.
    pub cancel_at_start: bool,
    /// Scope-closing state (SPEC 6.7): `close_started` flips when the
    /// body outcome is first observed by scope closing;
    /// `cancelled_during_close` records a request that arrived while
    /// the task was already waiting for live children (switching a
    /// normally-completing task to the abnormal cancellation path);
    /// `close_final` freezes the teardown outcome (original body
    /// error, first unobserved child error, or cancellation) so
    /// errors/cancellations produced during teardown never replace it.
    pub close_started: bool,
    pub cancelled_during_close: bool,
    pub close_final: Option<RuntimeError>,
    pub init: Option<ModuleInitProgress>,
    /// Internal scope roots created by the runtime itself (module-init
    /// root tasks and synchronous external-call wrappers): their
    /// handles never escape to scripts, so the scoped collector does
    /// not count them as user tasks for triggers or reclaimed counts
    /// and evicts completed ones silently instead of leaking them.
    pub internal: bool,
    /// Non-None only for `std.isolate.spawn` parent handles: the
    /// thread-safe cancellation signal and join state for the child
    /// isolate thread (SPEC 10.7 cross-thread wakeups).
    pub external: Option<std::sync::Arc<IsolateShared>>,
}

pub struct Frame {
    pub proto_id: usize,
    pub module_id: usize,
    pub ip: usize,
    pub last_ip: usize,
    pub registers: Vec<Option<Value>>,
    pub captures: Rc<[Option<Value>]>,
    pub bound_params: Vec<bool>,
    pub try_states: Vec<TryState>,
    pub caught_error: Option<Value>,
    pub return_reg: Option<u16>,
    pub call_line: usize,
    pub is_external_root: bool,
    pub exit_line: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_waker_pushes_keys_from_any_thread_in_order() {
        let external = Arc::new(crate::interpreter::isolates::ExternalWakeQueue::new());
        let generation_before = external.generation();
        let queue = Arc::new(ChannelWakeQueue::new(external.clone()));
        let waker = channel_task_waker(&queue, 7);
        let sender = {
            let queue = queue.clone();
            std::thread::spawn(move || {
                let other = channel_task_waker(&queue, 9);
                other.wake_by_ref();
                waker.wake();
            })
        };
        sender.join().expect("wake thread");
        let mut drained: VecDeque<usize> = VecDeque::new();
        queue.drain_into(&mut drained);
        assert_eq!(drained.iter().copied().collect::<Vec<_>>(), vec![9, 7]);
        assert!(queue.is_empty());
        // Each channel wake also bumps the external generation, so a
        // scheduler blocked on the external condvar cannot miss it.
        assert!(external.generation() > generation_before);
    }

    #[test]
    fn construct_index_cache_keys_by_allocation_and_keeps_first_variant() {
        use levitas_core::value::EnumVariantVal;
        // Same allocation: same descriptor (built once, reused).
        let typ = Rc::new(RecordTypeVal {
            name: "P".to_string(),
            fields: vec!["x".to_string(), "x".to_string(), "y".to_string()],
        });
        let mut cache = ConstructIndexCache::new();
        let first = cache.record_index(&typ);
        let second = cache.record_index(&typ);
        assert!(Rc::ptr_eq(&first, &second));
        // Degenerate repeated declared name maps to every slot, matching
        // the previous per-declared-field find when filling slots.
        assert_eq!(first.declared_slots("x"), Some([0, 1].as_slice()));
        assert_eq!(first.declared_slots("y"), Some([2].as_slice()));
        assert_eq!(first.declared_slots("z"), None);

        // A distinct allocation with identical contents is a distinct
        // nominal type: it gets its own descriptor, not the cached one.
        let twin = Rc::new(RecordTypeVal {
            name: "P".to_string(),
            fields: vec!["x".to_string(), "x".to_string(), "y".to_string()],
        });
        let twin_index = cache.record_index(&twin);
        assert!(!Rc::ptr_eq(&first, &twin_index));
        assert_eq!(twin_index.declared_slots("x"), Some([0, 1].as_slice()));

        // Enum: first variant of a name wins (EnumTypeVal::variant find).
        let decl = Rc::new(EnumTypeVal {
            name: "E".to_string(),
            variants: vec![
                EnumVariantVal { name: "V".to_string(), fields: vec!["x".to_string()] },
                EnumVariantVal { name: "V".to_string(), fields: vec!["y".to_string()] },
            ],
        });
        let eindex = cache.enum_index(&decl);
        assert_eq!(eindex.variant_index("V"), Some(0));
        assert_eq!(eindex.variant_index("missing"), None);
        assert_eq!(eindex.declared_slots(0, "x"), Some([0].as_slice()));
        assert_eq!(eindex.declared_slots(0, "y"), None);
        assert!(Rc::ptr_eq(&eindex, &cache.enum_index(&decl)));

        // The cache holds types only weakly: dropping the last strong
        // reference must not be undone by the cached descriptor.
        let gone = Rc::new(RecordTypeVal {
            name: "G".to_string(),
            fields: vec!["a".to_string()],
        });
        let gone_key = Rc::as_ptr(&gone) as usize;
        let _ = cache.record_index(&gone);
        drop(gone);
        assert!(cache.records[&gone_key].0.upgrade().is_none());
    }
}