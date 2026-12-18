//! Cooperative task scheduler: task registry/creation, cancellation and
//! safepoints, owned-child bookkeeping, task completion, run slices, await,
//! and std.task engine hooks.

use super::*;
use crate::interpreter::isolates::IsolateShared;
use std::collections::BTreeMap;

/// Outcome of one scheduler slice of a task (SPEC 6.7).
pub(in crate::interpreter) enum SliceResult {
    Suspended,
    Finished(Value),
    Failed(RuntimeError),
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

/// Indexed owned-children bookkeeping for one owner (issue #38,
/// SPEC 6.7 structured scope closing): the owner's children in
/// attachment order, with O(1) attach / complete / observe / remove
/// by child key instead of rescanning or shifting a Vec per child.
///
/// Attachment order is the linked-list order (head = first attached).
/// A hash index from child key to its link makes duplicate-attach
/// suppression, completion updates, and observation O(1); unlinking
/// preserves the order of every survivor. Successful or cancelled
/// children are removed at completion; a non-cancellation error
/// child stays as a completed entry retaining only the standalone
/// kind/message/line `RuntimeError` until the owner's own await
/// observes it or the owner's scope closes — exactly the former
/// Vec semantics. `unobserved_errors` indexes those retained
/// errors by their per-owner attachment sequence number, so the
/// first unobserved error in attachment order (scope-close
/// selection) is found without scanning the live children, and
/// `incomplete_count` answers "any live children?" in O(1) for
/// scope closing instead of re-collecting the live list on every
/// child completion. Iterating the present entries (cancellation
/// traversal, collector key edges, teardown) visits each present
/// child once.
pub(crate) struct OwnedChildren {
    links: HashMap<usize, ChildLink>,
    head: Option<usize>,
    tail: Option<usize>,
    incomplete_count: usize,
    unobserved_errors: BTreeMap<u64, usize>,
    next_seq: u64,
}

struct ChildLink {
    prev: Option<usize>,
    next: Option<usize>,
    seq: u64,
    completed: bool,
    unobserved_error: Option<RuntimeError>,
}

impl OwnedChildren {
    pub(crate) fn new() -> Self {
        Self {
            links: HashMap::new(),
            head: None,
            tail: None,
            incomplete_count: 0,
            unobserved_errors: BTreeMap::new(),
            next_seq: 0,
        }
    }

    /// Number of present entries (incomplete children plus retained
    /// completed unobserved-error children). Used by the bookkeeping
    /// boundedness unit tests.
    #[allow(dead_code)]
    pub(crate) fn present_count(&self) -> usize {
        self.links.len()
    }

    pub(crate) fn contains(&self, key: usize) -> bool {
        self.links.contains_key(&key)
    }

    pub(crate) fn has_incomplete(&self) -> bool {
        self.incomplete_count > 0
    }

    /// Attach `key` at the tail in attachment order; returns false
    /// without changing anything when `key` is already present
    /// (duplicate-attach suppression).
    pub(crate) fn attach(&mut self, key: usize) -> bool {
        if self.contains(key) {
            return false;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let prev = self.tail;
        self.links.insert(key, ChildLink { prev, next: None, seq, completed: false, unobserved_error: None });
        match prev {
            Some(p) => {
                if let Some(link) = self.links.get_mut(&p) {
                    link.next = Some(key);
                }
            }
            None => self.head = Some(key),
        }
        self.tail = Some(key);
        self.incomplete_count += 1;
        true
    }

    /// Unlink and drop the entry for `key` if present, keeping the
    /// attachment order of the survivors and both indexes in step.
    fn remove_entry(&mut self, key: usize) -> Option<ChildLink> {
        let link = self.links.remove(&key)?;
        if !link.completed {
            self.incomplete_count -= 1;
        }
        if link.unobserved_error.is_some() {
            self.unobserved_errors.remove(&link.seq);
        }
        match link.prev {
            Some(p) => {
                if let Some(prev) = self.links.get_mut(&p) {
                    prev.next = link.next;
                }
            }
            None => self.head = link.next,
        }
        match link.next {
            Some(n) => {
                if let Some(next) = self.links.get_mut(&n) {
                    next.prev = link.prev;
                }
            }
            None => self.tail = link.prev,
        }
        Some(link)
    }

    /// Record `key`'s completion in the owner's bookkeeping:
    /// `Some(error)` retains the entry as a completed unobserved
    /// error (indexed by attachment sequence); `None` (success or
    /// cancellation) releases the entry now. Returns false when the
    /// owner has no entry for `key` (already pruned).
    pub(crate) fn complete_child(&mut self, key: usize, unobserved_error: Option<RuntimeError>) -> bool {
        match unobserved_error {
            Some(err) => {
                let Some(link) = self.links.get_mut(&key) else { return false };
                if !link.completed {
                    link.completed = true;
                    self.incomplete_count -= 1;
                }
                link.unobserved_error = Some(err);
                let seq = link.seq;
                self.unobserved_errors.insert(seq, key);
                true
            }
            None => self.remove_entry(key).is_some(),
        }
    }

    /// Mark `key`'s error observed for this owner: clears the
    /// unobserved error (and its index entry) and, when the entry
    /// is already completed, releases it. An incomplete entry stays
    /// (it carries no error). Returns true when a completed entry
    /// was removed.
    pub(crate) fn mark_observed(&mut self, key: usize) -> bool {
        let Some(link) = self.links.get_mut(&key) else { return false };
        if link.unobserved_error.take().is_some() {
            self.unobserved_errors.remove(&link.seq);
        }
        if link.completed {
            self.remove_entry(key);
            true
        } else {
            false
        }
    }

    /// The earliest unobserved child error in attachment order, if
    /// any — the scope-close selection (SPEC 6.7). Pure lookup on
    /// the sequence index; never rescans live children.
    pub(crate) fn first_unobserved_error(&self) -> Option<RuntimeError> {
        let (_, key) = self.unobserved_errors.iter().next()?;
        self.links.get(key).and_then(|link| link.unobserved_error.clone())
    }

    /// Every incomplete child key in attachment order.
    pub(crate) fn incomplete_keys(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.incomplete_count);
        self.for_each_incomplete(&mut |key| out.push(key));
        out
    }

    pub(crate) fn for_each_incomplete(&self, f: &mut dyn FnMut(usize)) {
        let mut cur = self.head;
        while let Some(key) = cur {
            let link = self.links.get(&key);
            cur = link.and_then(|link| link.next);
            if let Some(link) = link {
                if !link.completed {
                    f(key);
                }
            }
        }
    }

    /// Bookkeeping prune at a full sweep (SPEC 6.7): drop entries
    /// whose child is gone with no unobserved error, and completed
    /// entries with no unobserved error; retain incomplete entries
    /// for registered children and every unobserved-error entry
    /// (the standalone error outlives an evicted child runtime).
    /// Returns the dropped incomplete keys so the caller can keep
    /// the per-owner incomplete-child set (#51) in step without
    /// rebuilding it by rescanning.
    pub(crate) fn prune_bookkeeping(&mut self, live: &HashSet<usize>) -> Vec<usize> {
        let mut dropped: Vec<usize> = Vec::new();
        let mut dropped_incomplete: Vec<usize> = Vec::new();
        let mut cur = self.head;
        while let Some(key) = cur {
            let Some(link) = self.links.get(&key) else { break };
            cur = link.next;
            let keep = link.unobserved_error.is_some()
                || (live.contains(&key) && !(link.completed && link.unobserved_error.is_none()));
            if !keep {
                dropped.push(key);
                if !link.completed {
                    dropped_incomplete.push(key);
                }
            }
        }
        for key in dropped {
            self.remove_entry(key);
        }
        dropped_incomplete
    }

    pub(crate) fn clear(&mut self) {
        self.links.clear();
        self.head = None;
        self.tail = None;
        self.incomplete_count = 0;
        self.unobserved_errors.clear();
    }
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

/// Ordered waiter set for one task (issue #53): the keys of tasks
/// suspended at `await` on this target, in registration order.
/// Membership is a hash lookup, registration appends at the tail,
/// and removal unlinks in O(1) without disturbing the remaining
/// order, so registering, cancelling, or completing W waiters is
/// linear overall instead of rescanning a `Vec` per operation. A
/// doubly-linked list keyed by task key provides both the set and
/// the FIFO wake order.
#[derive(Debug, Default)]
pub(crate) struct TaskWaiters {
    links: HashMap<usize, WaiterLink>,
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct WaiterLink {
    prev: Option<usize>,
    next: Option<usize>,
}

impl TaskWaiters {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register `key` at the tail; returns false without changing
    /// anything when `key` is already waiting (duplicate suppression).
    pub(crate) fn register(&mut self, key: usize) -> bool {
        if self.links.contains_key(&key) {
            return false;
        }
        let prev = self.tail;
        self.links.insert(key, WaiterLink { prev, next: None });
        match prev {
            Some(p) => {
                if let Some(link) = self.links.get_mut(&p) {
                    link.next = Some(key);
                }
            }
            None => self.head = Some(key),
        }
        self.tail = Some(key);
        true
    }

    /// Unlink `key` if present (cancellation / eviction), preserving
    /// the registration order of every remaining waiter.
    pub(crate) fn remove(&mut self, key: usize) -> bool {
        let Some(link) = self.links.remove(&key) else {
            return false;
        };
        match link.prev {
            Some(p) => {
                if let Some(prev) = self.links.get_mut(&p) {
                    prev.next = link.next;
                }
            }
            None => self.head = link.next,
        }
        match link.next {
            Some(n) => {
                if let Some(next) = self.links.get_mut(&n) {
                    next.prev = link.prev;
                }
            }
            None => self.tail = link.prev,
        }
        true
    }

    pub(crate) fn clear(&mut self) {
        self.links.clear();
        self.head = None;
        self.tail = None;
    }

    /// Drop every waiter not in `live` (bookkeeping prune after task
    /// eviction), preserving the survivor order.
    pub(crate) fn retain_alive(&mut self, live: &HashSet<usize>) {
        let mut dead = Vec::new();
        let mut cur = self.head;
        while let Some(key) = cur {
            cur = self.links.get(&key).and_then(|link| link.next);
            if !live.contains(&key) {
                dead.push(key);
            }
        }
        for key in dead {
            self.remove(key);
        }
    }

    pub(crate) fn for_each(&self, f: &mut dyn FnMut(usize)) {
        let mut cur = self.head;
        while let Some(key) = cur {
            f(key);
            cur = self.links.get(&key).and_then(|link| link.next);
        }
    }

    /// Whether any waiter satisfies `pred`, examined in
    /// registration order; stops at the first match (the nursery
    /// evictable check relies on this early exit for its O(1) cost).
    pub(crate) fn any(&self, pred: &mut dyn FnMut(usize) -> bool) -> bool {
        let mut cur = self.head;
        while let Some(key) = cur {
            if pred(key) {
                return true;
            }
            cur = self.links.get(&key).and_then(|link| link.next);
        }
        false
    }

    /// Every waiter key in registration (wake) order.
    pub(crate) fn into_ordered_vec(self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.links.len());
        let mut cur = self.head;
        while let Some(key) = cur {
            cur = self.links.get(&key).and_then(|link| link.next);
            out.push(key);
        }
        out
    }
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
    /// Ready-queue membership (#157): true exactly while this task's
    /// key sits in the interpreter's `ready_queue`. Replaces the
    /// former parallel `HashSet<usize>` so enqueue/pop dedup is one
    /// flag read on the already-fetched runtime instead of a second
    /// hash lookup. Cleared when the scheduler pops the key (before
    /// the slice runs, so a slice may requeue itself); a completed
    /// task's stale queue entry keeps the flag until that pop, and
    /// enqueue rejects completed tasks regardless.
    pub queued: bool,
    pub frames: Vec<Frame>,
    pub owner: Option<usize>,
    pub children: OwnedChildren,
    pub waiters: TaskWaiters,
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
    pub(in crate::interpreter) init: Option<ModuleInitProgress>,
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

impl Interpreter {
    pub(in crate::interpreter) fn vm_task_key_of(handle: &Value) -> usize {
        match handle {
            Value::Task(rc) => Rc::as_ptr(rc) as usize,
            _ => 0,
        }
    }

    pub(in crate::interpreter) fn vm_task_runtime(&self, key: usize) -> Rc<RefCell<TaskRuntime>> {
        self.vm_task_runtime_opt(key).expect("registered task runtime")
    }

    /// Fetch a task's runtime handle by key: one hash lookup plus
    /// one `Rc` clone. Hot scheduler paths fetch once per key per
    /// operation and reuse the handle (#157) instead of repeating
    /// `vm_task_runtime` lookups for every field they touch; the
    /// `RefCell` borrow itself is still taken per phase (never held
    /// across slice execution or reentrant calls).
    pub(in crate::interpreter) fn vm_task_runtime_opt(&self, key: usize) -> Option<Rc<RefCell<TaskRuntime>>> {
        self.tasks.get(&key).cloned()
    }

    pub(in crate::interpreter) fn vm_register_task(&mut self, handle: Value, kind: TaskKind, internal: bool) -> usize {
        let key = Self::vm_task_key_of(&handle);
        let runtime = TaskRuntime {
            key,
            handle,
            state: TaskState::Unstarted,
            kind,
            queued: false,
            frames: Vec::new(),
            owner: None,
            children: OwnedChildren::new(),
            waiters: TaskWaiters::new(),
            outcome: None,
            pending_await: None,
            channel_wait: None,
            channel_delivery: None,
            host_op: None,
            body_outcome: None,
            pending_cancelled: false,
            shielded: false,
            cancel_at_start: false,
            close_started: false,
            cancelled_during_close: false,
            close_final: None,
            init: None,
            internal,
            external: None,
        };
        self.tasks.insert(key, Rc::new(RefCell::new(runtime)));
        if !internal {
            // Sole user-task registration chokepoint (#85): updates the
            // collector's nursery/pacing bookkeeping.
            self.collector.note_task_registered(key);
        }
        key
    }

    pub(in crate::interpreter) fn vm_make_task(&mut self, kind: TaskKind, internal: bool) -> Value {
        let id = self.next_task_id;
        self.next_task_id += 1;
        let handle = Value::task(id);
        self.vm_register_task(handle.clone(), kind, internal);
        handle
    }

    /// Look up a task handle, registering a bare orphan shell on first
    /// sight (host-made `Value::task` handles carry no callable).
    pub(in crate::interpreter) fn vm_ensure_task(&mut self, handle: &Value) -> usize {
        let key = Self::vm_task_key_of(handle);
        if key != 0 && !self.tasks.contains_key(&key) {
            self.vm_register_task(handle.clone(), TaskKind::Orphan, false);
        }
        key
    }

    /// Register a task handle seen at a host/native boundary if it has
    /// no runtime yet (used by the deep boundary scan; await/spawn go
    /// through ``vm_ensure_task`` directly).
    pub(in crate::interpreter) fn ensure_task_registered(&mut self, handle: &Value) {
        self.vm_ensure_task(handle);
    }

    pub(in crate::interpreter) fn vm_enqueue_task(&mut self, key: usize) {
        if key == 0 {
            return;
        }
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_enqueue_runtime(key, &runtime);
    }

    /// Enqueue `key` at the ready tail using an already-fetched
    /// runtime handle (#157): ready-queue membership is the
    /// runtime's `queued` flag, so dedup, the completed check, and
    /// the flag set happen under one borrow with no registry lookup
    /// and no parallel `HashSet`. Semantics are exactly the former
    /// set-based gate: a task is pushed at most once while queued,
    /// and missing/completed tasks are never queued. Callers must
    /// not hold a borrow of this runtime across the call.
    pub(in crate::interpreter) fn vm_enqueue_runtime(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) {
        if key == 0 {
            return;
        }
        {
            let mut t = runtime.borrow_mut();
            if t.queued || matches!(t.state, TaskState::Completed) {
                return;
            }
            t.queued = true;
        }
        self.ready_queue.push_back(key);
    }

    /// The cooperative-cancellation error value (SPEC 6.7): kind
    /// `"cancelled"`, message `task cancelled`.
    pub(in crate::interpreter) fn vm_cancelled_error(line: usize) -> RuntimeError {
        err_kind(line, "cancelled", "task cancelled")
    }

    /// Whether `key` has a pending cancellation request that is not
    /// masked by shielding (SPEC 6.7 delivery rule).
    pub(in crate::interpreter) fn vm_task_unmasked_pending(&self, key: usize) -> bool {
        match self.vm_task_runtime_opt(key) {
            Some(runtime) => Self::vm_runtime_unmasked_pending(&runtime),
            None => false,
        }
    }

    /// Unmasked-pending test on an already-fetched runtime handle
    /// (#157): same predicate as `vm_task_unmasked_pending` without
    /// a registry lookup, for slice/await/channel paths that
    /// already hold the task's `Rc`.
    pub(in crate::interpreter) fn vm_runtime_unmasked_pending(runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        let t = runtime.borrow();
        t.pending_cancelled && !t.shielded
    }

    /// Cancellation-point check for a task (SPEC 6.7): raises the
    /// cancellation error when `key` has a pending request that is not
    /// shielded. This is the clean engine hook the future async
    /// channel operations (before committing a send or registering a
    /// receive waiter) and async host operations (before starting or
    /// while pending) call; the current slice uses it at await points,
    /// `yield_now`, scope/shield adoption, and VM safepoints.
    pub(in crate::interpreter) fn vm_check_task_cancelled(&self, key: usize, line: usize) -> IResult<()> {
        if self.vm_task_unmasked_pending(key) {
            Err(Self::vm_cancelled_error(line))
        } else {
            Ok(())
        }
    }

    /// VM cancellation safepoint for the current task (SPEC 6.7):
    /// delivery only — it never schedules, yields, or reorders the
    /// ready queue. Called at loop back-edges (plain `OP_LOOP_JUMP`,
    /// direct `continue`, and the final finally-dispatch `continue`
    /// resume) and synchronous VM-function call boundaries.
    #[inline]
    pub(in crate::interpreter) fn vm_check_safepoint(&mut self, line: usize) -> IResult<()> {
        // Fast path (#152): the single `safepoint_checks_active` bool is
        // true iff a parent signal is installed or any sticky request
        // was recorded, so while it is false no safepoint can deliver
        // and the task map is never touched. Once active, keep the
        // exact existing delivery check below.
        if !self.safepoint_checks_active {
            return Ok(());
        }
        self.apply_external_cancel();
        match self.current_task {
            Some(key) => self.vm_check_task_cancelled(key, line),
            None => Ok(()),
        }
    }

    /// Record a sticky cancellation request on `root_key` and every
    /// live owned descendant, recursively (SPEC 6.7 `std.task.cancel`
    /// and scope-closing teardown). Idempotent: a task that already
    /// has the request keeps it. Shielded tasks record the request
    /// (masked) and propagation continues to their descendants.
    /// A task suspended at an await on a non-shielded incomplete
    /// target is woken to raise at that await; an unstarted task
    /// completes cancelled immediately without running. A request
    /// landing on a task already waiting in scope closing is flagged
    /// (`cancelled_during_close`) so closing switches to the abnormal
    /// cancellation path.
    pub(in crate::interpreter) fn vm_cancel_task_tree(&mut self, root_key: usize) {
        let mut stack = vec![root_key];
        let mut seen: HashSet<usize> = HashSet::new();
        while let Some(key) = stack.pop() {
            if !seen.insert(key) {
                continue;
            }
            // Fetch this node's runtime once (#157): the stamp
            // below, the unstarted completion, and the waiter/
            // channel wake helpers all reuse this handle.
            let Some(runtime) = self.vm_task_runtime_opt(key) else { continue };
            let (child_keys, unstarted, shielded, external_signal) = {
                let mut t = runtime.borrow_mut();
                if matches!(t.state, TaskState::Completed) {
                    continue;
                }
                let unstarted = matches!(t.state, TaskState::Unstarted);
                t.pending_cancelled = true;
                self.safepoint_checks_active = true;
                if t.body_outcome.is_some()
                    && t.close_started
                    && !t.shielded
                    && t.children.has_incomplete()
                {
                    t.cancelled_during_close = true;
                }
                // Inherent traversal work: every live child is about
                // to be visited by this cancel walk.
                let child_keys: Vec<usize> = t.children.incomplete_keys();
                let shielded = t.shielded;
                let external_signal = t.external.as_ref().map(|e| e.signal.clone());
                (child_keys, unstarted, shielded, external_signal)
            };
            // Cross-isolate cancellation (SPEC 10.7): forward the
            // sticky request to the child isolate thread (and, in the
            // child, recursively to its descendants / nested isolates).
            if let Some(signal) = &external_signal {
                signal.request_cancel();
            }
            if unstarted && !shielded {
                // Directly cancelled before ever starting (or a
                // defensive unstarted descendant): complete cancelled
                // without running defaults or body. Completion also
                // drives the owner's scope closing re-entrantly.
                self.vm_complete_task_rc(key, &runtime, Err(Self::vm_cancelled_error(0)));
                continue;
            }
            if unstarted && shielded {
                // Shielded tasks record the sticky request but delivery
                // is masked for their lifetime: an unstarted shield task
                // still runs and reports its normal result or ordinary
                // error (SPEC 6.7 Shielding). Propagate to any children
                // defensively, though an unstarted task normally has none.
                for child in child_keys.iter().rev() {
                    stack.push(*child);
                }
                continue;
            }
            self.vm_wake_cancelled_waiter_rc(key, &runtime);
            self.vm_cancel_channel_waiter_rc(key, &runtime);
            for child in child_keys.iter().rev() {
                stack.push(*child);
            }
        }
    }

    /// Engine side of `HostContext::check_cancelled` (SPEC 10.6).
    pub(in crate::interpreter) fn engine_check_cancelled(&mut self) -> Result<(), HostError> {
        self.apply_external_cancel();
        match self.current_task {
            Some(key) if self.vm_task_unmasked_pending(key) => Err(HostError::task_cancelled()),
            _ => Ok(()),
        }
    }

    pub(in crate::interpreter) fn vm_attach_child(&mut self, owner_key: usize, target_key: usize) {
        if owner_key == target_key {
            return;
        }
        // Fetch each runtime once (#157); both keys are registered
        // by every caller (current/owner task plus an ensured or
        // freshly made target), as the former repeated
        // `vm_task_runtime` calls required.
        let owner = self.vm_task_runtime(owner_key);
        let target = self.vm_task_runtime(target_key);
        self.vm_attach_child_rc(owner_key, &owner, target_key, &target);
    }

    /// `vm_attach_child` on already-fetched runtime handles (#157):
    /// await/adopt/spawn paths that hold both tasks' `Rc`s attach
    /// without repeating the registry lookups. Borrows of owner and
    /// target are scoped per phase exactly as in the key-based
    /// entry point.
    pub(in crate::interpreter) fn vm_attach_child_rc(&mut self, owner_key: usize, owner: &Rc<RefCell<TaskRuntime>>, target_key: usize, target: &Rc<RefCell<TaskRuntime>>) {
        if owner_key == target_key {
            return;
        }
        // Attachment inheritance (SPEC 6.7): a child attached to a
        // shielded owner inherits the shielded state; a child attached
        // to an owner with a pending request records that request and,
        // unless shielded, completes cancelled at its first start
        // without running defaults or body (`cancel_at_start`).
        let (owner_pending, owner_shielded) = {
            let o = owner.borrow();
            (o.pending_cancelled, o.shielded)
        };
        {
            let mut t = target.borrow_mut();
            if t.owner.is_some() {
                return;
            }
            t.owner = Some(owner_key);
            if owner_shielded {
                t.shielded = true;
            }
            if owner_pending {
                t.pending_cancelled = true;
                self.safepoint_checks_active = true;
                if !t.shielded {
                    t.cancel_at_start = true;
                }
            }
        }
        // Maintain the per-owner incomplete-child set (#51 F1) in
        // step with the owned-children attach below; the nursery
        // evictable check consults it instead of scanning the
        // owner's children. The indexed attach itself suppresses
        // a duplicate entry for an already-present child in O(1)
        // (#38; the `t.owner.is_some()` guard above already refuses
        // re-attaching an owned target to any owner).
        self.collector.mark_incomplete_child(owner_key, target_key);
        let mut o = owner.borrow_mut();
        o.children.attach(target_key);
    }

    /// Mark an owned child's error observed for its owner (SPEC 6.7):
    /// called when the owner's own await actually delivers the child's
    /// outcome (inline for a completed target, at resumption for a
    /// suspended one). The bookkeeping entry is then released; the
    /// child's cached outcome stays available through its handle.
    /// A non-owner waiter has no entry here, so its await never clears
    /// the owner's obligation.
    pub(in crate::interpreter) fn vm_mark_observed(&mut self, owner_key: usize, target_key: usize) {
        match self.vm_task_runtime_opt(owner_key) {
            Some(runtime) => self.vm_mark_observed_rc(owner_key, &runtime, target_key),
            None => {}
        }
    }

    /// `vm_mark_observed` on the owner's already-fetched runtime
    /// handle (#157): await/adopt/resumption paths hold the
    /// awaiting task's `Rc` and observe through it directly.
    pub(in crate::interpreter) fn vm_mark_observed_rc(&mut self, owner_key: usize, owner_runtime: &Rc<RefCell<TaskRuntime>>, target_key: usize) {
        // Indexed observe (#38): clearing the error and releasing a
        // completed entry is O(1). No whole-list retain is needed:
        // completed entries are only ever created with an error
        // attached (vm_complete_task) and are released here when
        // observed, while successful/cancelled completions were
        // released at completion, so a completed entry with no
        // unobserved error never persists. The full-sweep prune
        // (prune_task_bookkeeping) remains the defensive guard.
        let removed_completed = owner_runtime.borrow_mut().children.mark_observed(target_key);
        if removed_completed {
            // Keep the per-owner incomplete-child set (#51 F1) in step
            // with the entry removal above (completed entries were
            // already removed at completion; this is defensive).
            self.collector.remove_incomplete_child(owner_key, target_key);
        }
    }

    /// Finalize a task whose scope has closed: cache the outcome, drop
    /// its frames/kind, wake waiters FIFO at the ready tail, record the
    /// outcome in the owner's bookkeeping, and let the owner close.
    pub(in crate::interpreter) fn vm_complete_task(&mut self, key: usize, outcome: Result<Value, RuntimeError>) {
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_complete_task_rc(key, &runtime, outcome);
    }

    /// `vm_complete_task` on an already-fetched runtime handle
    /// (#157): the yield-now adoption paths in await/adopt already
    /// hold the target's `Rc` and complete it without a second
    /// registry lookup. The completing task's `queued` flag is
    /// deliberately left as-is: a stale ready-queue entry for a
    /// completed task is skipped at pop time (its flag is cleared
    /// there), exactly as the former queued-set entry behaved.
    pub(in crate::interpreter) fn vm_complete_task_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>, outcome: Result<Value, RuntimeError>) {
        let (owner, waiters, frames, pending_host_op) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            t.state = TaskState::Completed;
            t.outcome = Some(outcome.clone());
            t.kind = TaskKind::Orphan;
            t.init = None;
            t.pending_await = None;
            let pending_host_op = t.host_op.take();
            // Completed operations keep no waiter: dropping a still-
            // pending token here cancels its core entry (defensive;
            // normal completion already consumed the outcome).
            t.channel_wait = None;
            t.channel_delivery = None;
            t.body_outcome = None;
            // Release this task's own scope bookkeeping; its cached
            // outcome stays in `t.outcome` for reachable handles.
            // (The outcome already incorporates any unobserved child
            // error via vm_progress_close.)
            t.children.clear();
            t.external = None;
            t.close_final = None;
            t.cancel_at_start = false;
            t.pending_cancelled = false;
            let frames = std::mem::take(&mut t.frames);
            (t.owner, std::mem::take(&mut t.waiters), frames, pending_host_op)
        };
        // This task no longer tracks any children as an owner (#51 F1):
        // its owned-children bookkeeping was cleared above.
        self.collector.remove_owner_children(key);
        for frame in frames {
            self.vm_recycle_frame(frame);
        }
        if let Some(mut pending) = pending_host_op {
            // Deterministic release (SPEC 10.6): a task completing with
            // an operation still attached cancels and drops it after
            // detaching its driver registration; stale wakes are then
            // ignored by generation.
            pending.op.cancel();
            self.vm_unregister_host_waker(&pending.waker);
            drop(pending);
        }
        // Retained for the progress-close below (#157): the
        // owner's handle is fetched once for the completion record
        // and reused for its scope-close progression.
        let mut owner_runtime: Option<Rc<RefCell<TaskRuntime>>> = None;
        if let Some(owner_key) = owner {
            // The completed child is no longer incomplete for its
            // owner (#51 F1), whether the entry below is removed or
            // retained as a completed unobserved-error entry.
            self.collector.remove_incomplete_child(owner_key, key);
            owner_runtime = self.vm_task_runtime_opt(owner_key);
            if let Some(runtime) = &owner_runtime {
                let mut o = runtime.borrow_mut();
                // Indexed completion (#38): O(1) by child key, no
                // position scan or Vec removal shift. The owner
                // tracks only live children plus unobserved
                // non-cancellation errors (SPEC 6.7): a successful
                // or cancelled child is released now, while a
                // non-cancellation error is retained (in attachment
                // order) until the owner's own await observes it
                // or the owner's scope closes.
                match &outcome {
                    Err(err) if err.kind() != "cancelled" => {
                        o.children.complete_child(key, Some(err.clone()));
                    }
                    _ => {
                        o.children.complete_child(key, None);
                    }
                }
            }
        }
        let waiters = waiters.into_ordered_vec();
        for waiter in &waiters {
            let mut wake = false;
            let waiter_runtime = self.vm_task_runtime_opt(*waiter);
            if let Some(runtime) = &waiter_runtime {
                let mut t = runtime.borrow_mut();
                if let Some(p) = &mut t.pending_await {
                    if p.target == key && p.delivery.is_none() {
                        p.delivery = Some(outcome.clone());
                        wake = true;
                    }
                }
            }
            if wake {
                // Reuse the waiter's already-fetched handle for the
                // requeue (#157): no second lookup per woken waiter.
                if let Some(runtime) = &waiter_runtime {
                    self.vm_enqueue_runtime(*waiter, runtime);
                }
            }
        }
        if let Some(owner_key) = owner {
            // Observation is recorded when the owner's await actually
            // delivers this outcome at resumption (vm_run_slice), not
            // here at completion time, so a delivery trumped by a
            // pending cancellation does not falsely observe it.
            match &owner_runtime {
                Some(runtime) => self.vm_progress_close_rc(owner_key, runtime),
                None => self.vm_progress_close(owner_key),
            }
        }
        // Safepoint (SPEC 10.7): task completion may have made cycles
        // unreachable (frames/outcomes released above).
        self.scoped_cycle_safepoint();
    }

    /// Structured scope closing (SPEC 6.7): runs once the body outcome
    /// exists, before the task reports completion.
    ///
    /// - Normal completion waits for live children; an unobserved
    ///   non-cancellation child error (already present, or arriving
    ///   while closing) freezes the final outcome as the earliest such
    ///   error in child-ownership order, cancels all live children and
    ///   descendants, waits for them, and completes with it — teardown
    ///   errors/cancellations never replace the frozen outcome.
    /// - Abnormal completion (uncaught error or cancellation) freezes
    ///   the original error the same way.
    /// - Cancellation requested while a normally-completing task is
    ///   already waiting (`cancelled_during_close`) switches to the
    ///   abnormal cancellation path. A request that was already
    ///   pending before waiting began does not retroactively fail a
    ///   body that reached normal completion without another point.
    /// - Unawaited child cancellations and successful results never
    ///   fail the owner (their bookkeeping was released at completion).
    pub(in crate::interpreter) fn vm_progress_close(&mut self, key: usize) {
        let Some(runtime) = self.vm_task_runtime_opt(key) else { return };
        self.vm_progress_close_rc(key, &runtime);
    }

    /// `vm_progress_close` on an already-fetched runtime handle
    /// (#157): the drive loop (popped task) and task completion
    /// (owner) already hold the closing task's `Rc`.
    pub(in crate::interpreter) fn vm_progress_close_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) {
        // Snapshot the closing state, and record that closing has begun.
        // This runs on every child completion, so it must not scan or
        // collect the children list (#38): "any live children?" is
        // the maintained incomplete count, and the live-key list is
        // collected only on the teardown path below, the one place
        // that needs to visit every live child. No task runs between
        // this snapshot and that collection (only the close_final
        // freeze write), so the deferred list is the same list the
        // former upfront snapshot produced.
        // The whole close progression reuses the one handle above
        // (#157): snapshot, freeze write, teardown list, and the
        // post-teardown recheck (still borrowing per phase, never
        // across a cancel walk).
        let (body, has_live, frozen, cancelled_during_close) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            let Some(body) = t.body_outcome.clone() else { return };
            t.close_started = true;
            let has_live = t.children.has_incomplete();
            let frozen = t.close_final.clone();
            let cancelled_during_close = t.cancelled_during_close;
            (body, has_live, frozen, cancelled_during_close)
        };
        // Decide the frozen teardown outcome on first entry to a
        // teardown path; an already-frozen outcome always stands.
        // The first unobserved error is the indexed attachment-order
        // selection (#38), consulted only where it can decide the
        // outcome (a normally-completing body that was not cancelled
        // during close); a body error or a during-close cancellation
        // freezes its own error regardless, as before.
        let final_err: Option<RuntimeError> = match frozen {
            Some(err) => Some(err),
            None => {
                let decided = match &body {
                    Err(err) => Some(err.clone()),
                    Ok(_) if cancelled_during_close => Some(Self::vm_cancelled_error(0)),
                    Ok(_) => runtime.borrow().children.first_unobserved_error()
                };
                if let Some(err) = &decided {
                    let mut t = runtime.borrow_mut();
                    if matches!(t.state, TaskState::Completed) {
                        return;
                    }
                    if t.close_final.is_none() {
                        t.close_final = Some(err.clone());
                    }
                }
                decided
            }
        };
        if let Some(err) = final_err {
            // Teardown: cancel every live child and its descendants
            // (idempotent), then wait for all of them to finish.
            // Collecting the live list is this path's inherent work:
            // each listed child is visited by the cancel walk.
            let live = runtime.borrow().children.incomplete_keys();
            for child in &live {
                self.vm_cancel_task_tree(*child);
            }
            // A synchronous unstarted-child completion above may have
            // re-entered and already completed this task.
            let (completed, still_live) = {
                let t = runtime.borrow();
                (
                    matches!(t.state, TaskState::Completed),
                    t.children.has_incomplete(),
                )
            };
            if completed || still_live {
                return;
            }
            self.vm_complete_task_rc(key, runtime, Err(err));
            return;
        }
        // Normal waiting: live children keep the scope open.
        if has_live {
            return;
        }
        match body {
            Ok(value) => self.vm_complete_task_rc(key, runtime, Ok(value)),
            Err(err) => self.vm_complete_task_rc(key, runtime, Err(err)),
        }
    }

    /// Run the restored frame segment until it finishes, fails, or
    /// suspends at an await. Errors already delivered by the scheduler
    /// (an awaited task's cached error) go through the same handler
    /// machinery as ordinary runtime errors.
    pub(in crate::interpreter) fn vm_run_segment(&mut self, base: usize) -> SliceResult {
        match self.vm_dispatch_loop(base) {
            DispatchEnd::Finished(value) => SliceResult::Finished(value),
            DispatchEnd::Suspended => SliceResult::Suspended,
            DispatchEnd::Failed(err) => SliceResult::Failed(err),
        }
    }

    pub(in crate::interpreter) fn vm_run_slice(&mut self, key: usize, task_runtime: &Rc<RefCell<TaskRuntime>>) {
        enum Start {
            Frames,
            Init(ModuleInitProgress),
            Instant(Result<Value, RuntimeError>),
            Invoke { callable: Value, args: Vec<Value> },
            AwaitTask(Value),
            HostOp(HostOpStart),
            HostOpResume,
            Adopt,
            External,
            ChannelSend { channel: Arc<ChannelShared>, value: Value, line: usize },
            ChannelReceive { channel: Arc<ChannelShared>, line: usize },
            ChannelWait,
        }
        // The drive loop fetched this handle once for the popped
        // key (#157); clone the Rc (no registry lookup) and reuse
        // it for every phase of this slice.
        let runtime = task_runtime.clone();
        let (start, mut saved_frames, pending, cancel_at_start) = {
            let mut t = runtime.borrow_mut();
            if matches!(t.state, TaskState::Completed) {
                return;
            }
            t.state = TaskState::Running;
            let pending = t.pending_await.take();
            let adopt_pending = pending.as_ref().map(|p| p.adopt).unwrap_or(false);
            if t.init.is_some() {
                let progress = t.init.take().expect("module init progress");
                let frames = std::mem::take(&mut t.frames);
                (Start::Init(progress), frames, pending, false)
            } else if t.host_op.is_some() {
                // Resuming a task suspended on a pending host operation:
                // the slice polls the operation (or cancels it when an
                // unmasked cancellation request is pending).
                (Start::HostOpResume, Vec::new(), pending, false)
            } else if t.channel_wait.is_some() {
                (Start::ChannelWait, Vec::new(), pending, false)
            } else if adopt_pending {
                // A scope/shield task resuming from adopting its
                // callable's returned task: no frames run; the delivery
                // becomes the body outcome below.
                (Start::Adopt, Vec::new(), pending, false)
            } else if !t.frames.is_empty() {
                (Start::Frames, std::mem::take(&mut t.frames), pending, false)
            } else {
                // First start from the bound kind. `cancel_at_start` is
                // only the inherited-at-attachment request (SPEC 6.7);
                // it is consumed here so later slices never re-trigger.
                let cancel_at_start = t.cancel_at_start && !t.shielded && pending.is_none();
                t.cancel_at_start = false;
                match std::mem::replace(&mut t.kind, TaskKind::Orphan) {
                    TaskKind::VmFrame(frame) => {
                        // `t.frames` is known empty in this branch, so
                        // the bound frame moves straight into the
                        // saved-frames buffer (formerly stored into
                        // `t.frames` and immediately taken back out).
                        (Start::Frames, vec![frame], pending, cancel_at_start)
                    }
                    TaskKind::HostOp(start) => (Start::HostOp(start), Vec::new(), pending, cancel_at_start),
                    TaskKind::Invoke { callable, args } => {
                        (Start::Invoke { callable, args }, Vec::new(), pending, cancel_at_start)
                    }
                    TaskKind::AwaitTask(target) => {
                        (Start::AwaitTask(target), Vec::new(), pending, cancel_at_start)
                    }
                    TaskKind::ModuleInit => (Start::Instant(Err(err_kind(0, "task", "internal error: module init task without progress"))), Vec::new(), pending, cancel_at_start),
                    TaskKind::YieldNow | TaskKind::Orphan => (Start::Instant(Ok(Value::None)), Vec::new(), pending, cancel_at_start),
                    TaskKind::ChannelSend { channel, value, line } => (Start::ChannelSend { channel, value, line }, Vec::new(), pending, false),
                    TaskKind::ChannelReceive { channel, line } => (Start::ChannelReceive { channel, line }, Vec::new(), pending, false),
                    TaskKind::External => (Start::External, Vec::new(), pending, cancel_at_start),
                }
            }
        };
        if matches!(start, Start::External) {
            // Parent handle for a child isolate: no local slice runs;
            // completion arrives through the insertion queue and
            // `vm_complete_task` finalizes this runtime there (after
            // joining the child thread). Checked before
            // `cancel_at_start` so an external task can never
            // complete locally without that join.
            runtime.borrow_mut().kind = TaskKind::External;
            return;
        }
        if matches!(start, Start::ChannelWait) {
            // Resumption of a suspended channel operation (SPEC
            // 10.7): consume the delivered outcome (a detached
            // committed delivery wins; otherwise the token's) and
            // settle it as this task's body outcome. Cancellation
            // reaches here as a Cancelled outcome (its waiter was
            // already removed by the cancellation path). A failed
            // materialization front-requeues the snapshot (see
            // vm_channel_outcome_result) so no message is lost.
            let (wait, delivery) = {
                let mut t = runtime.borrow_mut();
                (t.channel_wait.take(), t.channel_delivery.take())
            };
            let line = wait.as_ref().map(|w| w.line).unwrap_or(0);
            let send = wait.as_ref().map(|w| w.send).unwrap_or(false);
            let channel = wait.as_ref().map(|w| w.channel.clone());
            let outcome = delivery.or_else(|| wait.as_ref().and_then(|w| w.token.take_completion()));
            let result = self.vm_channel_outcome_result(send, channel.as_ref(), outcome, line);
            runtime.borrow_mut().body_outcome = Some(result);
            drop(wait);
            self.vm_drain_channel_wakes();
            return;
        }
        if let Start::ChannelSend { channel, value, line } = start {
            match self.vm_execute_channel_send(&runtime, &channel, value, line) {
                ChannelStart::Immediate(result) => {
                    runtime.borrow_mut().body_outcome = Some(result);
                }
                ChannelStart::Waiting(token) => {
                    token.set_waker(&channel_task_waker(&self.channel_wakes_handle(), key));
                    let completed = token.is_completed();
                    runtime.borrow_mut().channel_wait = Some(ChannelWait { token, line, send: true, channel });
                    if completed {
                        self.vm_enqueue_runtime(key, &runtime);
                    }
                }
            }
            self.vm_drain_channel_wakes();
            return;
        }
        if let Start::ChannelReceive { channel, line } = start {
            match self.vm_execute_channel_receive(&runtime, &channel, line) {
                ChannelStart::Immediate(result) => {
                    runtime.borrow_mut().body_outcome = Some(result);
                }
                ChannelStart::Waiting(token) => {
                    token.set_waker(&channel_task_waker(&self.channel_wakes_handle(), key));
                    let completed = token.is_completed();
                    runtime.borrow_mut().channel_wait = Some(ChannelWait { token, line, send: false, channel });
                    if completed {
                        self.vm_enqueue_runtime(key, &runtime);
                    }
                }
            }
            self.vm_drain_channel_wakes();
            return;
        }
        if cancel_at_start {
            // Inherited pending request at attachment: complete with
            // the cancellation error without running defaults or body
            // (the bound frame/callable is simply dropped).
            let line = saved_frames.first().map(|f| f.call_line).unwrap_or(0);
            for frame in saved_frames {
                self.vm_recycle_frame(frame);
            }
            drop(start);
            let mut t = runtime.borrow_mut();
            t.body_outcome = Some(Err(Self::vm_cancelled_error(line)));
            return;
        }
        if matches!(start, Start::External) {
            // Parent handle for a child isolate: no local slice runs;
            // completion arrives through the insertion queue and
            // `vm_complete_task` finalizes this runtime there.
            runtime.borrow_mut().kind = TaskKind::External;
            return;
        }
        if let Start::Instant(outcome) = start {
            let mut t = runtime.borrow_mut();
            t.body_outcome = Some(outcome);
            return;
        }
        let prev_current = self.current_task.replace(key);
        let base = self.vm_frames.len();
        let prev_base = self.active_slice_base.replace(base);
        // Drain (not consume) so the saved-frames buffer survives
        // empty below and can be reused for the move back (#157).
        for frame in saved_frames.drain(..) {
            self.vm_frames.push(frame);
        }
        let mut delivery_error: Option<RuntimeError> = None;
        let mut adopt_result: Option<SliceResult> = None;
        if let Some(p) = &pending {
            // A cross-isolate cancellation request may have arrived after
            // the scheduler's loop-top application; apply it before
            // deciding whether this await resumption is a cancellation
            // point (SPEC 6.7).
            self.apply_external_cancel();
            let target_shielded = p.target_shielded;
            // A suspended await is a cancellation point on resumption
            // when the waiter has an unmasked pending request and the
            // target is not shielded (SPEC 6.7): the pending operation
            // is cancelled instead of consuming the target's outcome
            // (which stays cached on the target handle). Awaiting a
            // shielded target is not interrupting; the waiter's pending
            // request applies at its next point after that await.
            // The running task is this slice's task, whose handle
            // is already in hand (#157); read its pending state
            // directly instead of a registry lookup by current key.
            let trumped = Self::vm_runtime_unmasked_pending(&runtime) && !target_shielded;
            if p.adopt {
                adopt_result = Some(match &p.delivery {
                    _ if trumped => SliceResult::Failed(Self::vm_cancelled_error(p.line)),
                    Some(Ok(value)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        SliceResult::Finished(value.clone())
                    }
                    Some(Err(err)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        SliceResult::Failed(err.clone())
                    }
                    None => SliceResult::Failed(err_kind(0, "task", "internal error: adoption resumed without delivery")),
                });
            } else if trumped {
                delivery_error = Some(Self::vm_cancelled_error(p.line));
            } else {
                match &p.delivery {
                    Some(Ok(value)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        let fi = base + p.frame_pos;
                        self.reg_set(fi, p.dest as u32, value.clone());
                    }
                    Some(Err(err)) => {
                        self.vm_mark_observed_rc(key, &runtime, p.target);
                        delivery_error = Some(err.clone());
                    }
                    None => {}
                }
            }
        }
        // Safepoint (SPEC 10.7): await resumption. Frames are back on
        // the VM stack, so their registers count as external roots.
        self.scoped_cycle_safepoint();
        let result = if let Some(adopted) = adopt_result {
            adopted
        } else {
            match start {
            Start::Frames => match delivery_error {
                Some(err) => match self.vm_handle_error(err, base) {
                    Ok(()) => self.vm_run_segment(base),
                    Err(err) => SliceResult::Failed(err),
                },
                None => self.vm_run_segment(base),
            },
            Start::Init(mut progress) => {
                let init_result = match delivery_error {
                    Some(err) => match self.vm_handle_error(err, base) {
                        Ok(()) => self.vm_run_init_progress(&mut progress, base),
                        Err(err) => SliceResult::Failed(err),
                    },
                    None => self.vm_run_init_progress(&mut progress, base),
                };
                {
                    let mut t = runtime.borrow_mut();
                    t.init = Some(progress);
                }
                init_result
            }
            Start::Invoke { callable, args } => {
                // Scope/shield body: invoke `callable(args...)` inside
                // this task (its fresh structured scope). A returned
                // task value is adopted; any other value is the result.
                let invoked = self.call_value_with_args(
                    &callable,
                    EvaluatedArgs { positional: args, keywords: Vec::new() },
                    0,
                );
                match invoked {
                    Err(err) => SliceResult::Failed(err),
                    Ok(value) => {
                        if matches!(value, Value::Task(_)) {
                            self.vm_adopt_invocation_result(key, &value)
                        } else {
                            SliceResult::Finished(value)
                        }
                    }
                }
            }
            Start::AwaitTask(target) => self.vm_adopt_invocation_result(key, &target),
            Start::HostOp(start) => self.vm_run_host_op_start(key, &runtime, start),
            Start::HostOpResume => self.vm_poll_host_op(&runtime),
            Start::Adopt => unreachable!("adoption resumption handled above"),
            Start::Instant(_) => unreachable!("instant starts returned above"),
            Start::External => unreachable!("external starts returned above"),
            Start::ChannelSend { .. } | Start::ChannelReceive { .. } | Start::ChannelWait => unreachable!("channel starts handled above"),
            }
        };
        // Move the slice segment back out of the VM stack (#157):
        // extend the drained saved-frames buffer (whose capacity
        // came from the task's own frames Vec) instead of collecting
        // the segment into a fresh Vec each slice. When suspended,
        // that buffer becomes the task's frames again; otherwise the
        // body outcome is stored first and the frames are recycled
        // after, in exactly the former order.
        saved_frames.extend(self.vm_frames.drain(base..));
        self.current_task = prev_current;
        self.active_slice_base = prev_base;
        let body_outcome = match &result {
            SliceResult::Suspended => None,
            SliceResult::Finished(value) => Some(Ok(value.clone())),
            SliceResult::Failed(err) => Some(Err(err.clone())),
        };
        {
            let mut t = runtime.borrow_mut();
            if matches!(result, SliceResult::Suspended) {
                t.frames = std::mem::take(&mut saved_frames);
            } else if let Some(outcome) = body_outcome {
                t.body_outcome = Some(outcome);
            }
        }
        for frame in saved_frames {
            self.vm_recycle_frame(frame);
        }
        if matches!(&result, SliceResult::Suspended) {
            // Safepoint (SPEC 10.7): await suspension. The suspended
            // task's frames are saved in its runtime and it stays a
            // forced root; abandoned cycles elsewhere are reclaimed.
            self.scoped_cycle_safepoint();
        }
    }

    /// Adoption for scope/shield tasks (SPEC 6.7): the callable
    /// invocation returned `target`, so the invoking task awaits and
    /// adopts it as its result. A completed target delivers inline
    /// (never a cancellation point). An incomplete shielded target is
    /// awaited normally even when the invoking task is pending. Any
    /// other incomplete target raises the cancellation error before
    /// attaching/starting/waiting when the invoking task has an
    /// unmasked pending request. An unstarted target starts as an
    /// owned child when it has no owner yet. The `yield_now` lazy task
    /// takes the usual yield path, as an adoption suspension.
    pub(in crate::interpreter) fn vm_adopt_invocation_result(&mut self, key: usize, target: &Value) -> SliceResult {
        let target_key = Self::vm_task_key_of(target);
        if target_key == key {
            return SliceResult::Failed(err_kind(0, "task", "task cannot await itself"));
        }
        self.vm_ensure_task(target);
        self.apply_external_cancel();
        // Fetch each runtime once, after the external-cancel
        // application (#157), and snapshot every target field this
        // operation needs under a single borrow. No task runs
        // between this snapshot and the actions below (the pending
        // check is read-only), so the snapshot substitutes exactly
        // for the former repeated lookups.
        let target_runtime = self.vm_task_runtime(target_key);
        let invoker_runtime = self.vm_task_runtime(key);
        let (outcome, target_shielded, target_unstarted, is_yield, has_owner) = {
            let t = target_runtime.borrow();
            let unstarted = matches!(t.state, TaskState::Unstarted);
            (
                t.outcome.clone(),
                t.shielded,
                unstarted,
                unstarted && matches!(t.kind, TaskKind::YieldNow) && t.owner.is_none(),
                t.owner.is_some(),
            )
        };
        if let Some(outcome) = outcome {
            self.vm_mark_observed_rc(key, &invoker_runtime, target_key);
            return match outcome {
                Ok(value) => SliceResult::Finished(value),
                Err(err) => SliceResult::Failed(err),
            };
        }
        if !target_shielded && Self::vm_runtime_unmasked_pending(&invoker_runtime) {
            return SliceResult::Failed(Self::vm_cancelled_error(0));
        }
        if is_yield {
            self.vm_attach_child_rc(key, &invoker_runtime, target_key, &target_runtime);
            self.vm_complete_task_rc(target_key, &target_runtime, Ok(Value::None));
            {
                let mut t = invoker_runtime.borrow_mut();
                t.pending_await = Some(PendingAwait {
                    target: target_key,
                    target_shielded,
                    frame_pos: 0,
                    dest: 0,
                    delivery: Some(Ok(Value::None)),
                    adopt: true,
                    line: 0,
                });
            }
            self.vm_enqueue_runtime(key, &invoker_runtime);
            return SliceResult::Suspended;
        }
        if !has_owner {
            self.vm_attach_child_rc(key, &invoker_runtime, target_key, &target_runtime);
        }
        if target_unstarted {
            target_runtime.borrow_mut().state = TaskState::Running;
            self.vm_enqueue_runtime(target_key, &target_runtime);
        }
        target_runtime.borrow_mut().waiters.register(key);
        {
            let mut t = invoker_runtime.borrow_mut();
            t.pending_await = Some(PendingAwait {
                target: target_key,
                target_shielded,
                frame_pos: 0,
                dest: 0,
                delivery: None,
                adopt: true,
                line: 0,
            });
        }
        SliceResult::Suspended
    }

    /// FIFO drive loop: run ready tasks at the tail discipline (SPEC
    /// 6.7 scheduling) until the root task completes, scope drained.
    pub(in crate::interpreter) fn vm_drive_scheduler(&mut self, root_key: usize) -> IResult<Value> {
        if self.driving {
            return Err(err_kind(0, "task", "internal error: nested scheduler drive"));
        }
        self.driving = true;
        // Fetch the root runtime once for the whole drive (#157):
        // the per-iteration completion check borrows this handle
        // instead of re-looking the root key up in the registry on
        // every loop turn. The root cannot be evicted from the
        // registry while driving (every caller holds its handle and
        // the collector forces running/queued/current tasks live),
        // so a missing fetch here stays missing exactly as the
        // former per-iteration lookup behaved. The outcome itself
        // is still cloned only once, at completion.
        let root_runtime = self.vm_task_runtime_opt(root_key);
        let mut final_outcome: Option<Result<Value, RuntimeError>> = None;
        while final_outcome.is_none() {
            // Snapshot the insertion-queue generation *before*
            // checking the external cancellation flag: a request (or
            // event push) landing after this check would otherwise
            // bump the generation before a later wait captures it
            // and the scheduler would sleep through the wake.
            // Waiting since this snapshot makes that ordering safe.
            let external_generation = self.external_queue.generation();
            // Cross-thread cancellation of this isolate's root (when
            // running as a spawned child) applies before each slice.
            self.apply_external_cancel();
            let root_done = root_runtime.as_ref().map(|r| {
                let t = r.borrow();
                match (&t.state, &t.outcome) {
                    (TaskState::Completed, Some(outcome)) => Some(outcome.clone()),
                    (TaskState::Completed, None) => Some(Err(err_kind(0, "task", "internal error: completed task without outcome"))),
                    _ => None,
                }
            });
            if let Some(Some(outcome)) = root_done {
                final_outcome = Some(outcome);
                break;
            }
            // Cross-thread completions (SPEC 10.7) and host-operation
            // wakes (SPEC 10.6) share one blocked-wait discipline:
            // drain both insertion queues whenever they hold entries,
            // and block on the external queue's condvar when no local
            // task is ready but external isolate work is pending or a
            // host operation is pending. Host wakers also bump the
            // external generation (see vm_run_host_op_start), so a
            // host wake, isolate completion, or cancellation signal
            // landing in the wait window flips the generation snapshot
            // taken at the top of this iteration and the wait returns
            // immediately -- no missed wake, no busy spin.
            self.vm_drain_host_wakes();
            self.vm_drain_channel_wakes();
            if self.external_queue.has_events() {
                self.process_external_events();
                continue;
            }
            if self.ready_queue.is_empty() {
                if self.external_queue.pending_count() > 0 || self.vm_has_pending_host_ops() || self.vm_has_pending_channel_waits() {
                    self.external_queue.wait_for_change_since(external_generation);
                    continue;
                }
                final_outcome = Some(Err(err_kind(0, "task", "deadlock: no ready tasks")));
                break;
            }
            let key = self.ready_queue.pop_front().expect("ready queue checked non-empty");
            // One fetch for the popped key (#157): clear its queued
            // flag before running (the former queued-set removal, so
            // the slice may requeue itself), skip completed/missing
            // tasks, and hand the same handle to the slice and the
            // body-outcome check below.
            let Some(runtime) = self.vm_task_runtime_opt(key) else { continue };
            runtime.borrow_mut().queued = false;
            if matches!(runtime.borrow().state, TaskState::Completed) {
                continue;
            }
            self.vm_run_slice(key, &runtime);
            let has_body = runtime.borrow().body_outcome.is_some();
            if has_body {
                self.vm_progress_close_rc(key, &runtime);
            }
        }
        self.driving = false;
        match final_outcome {
            Some(Ok(value)) => Ok(value),
            Some(Err(err)) => Err(err),
            None => Err(err_kind(0, "task", "internal error: scheduler drive ended without an outcome")),
        }
    }

    /// `await` semantics (SPEC 6.7): completed targets deliver inline
    /// and are never a cancellation point; unstarted targets attach as
    /// owned children and start at the ready tail; running targets
    /// suspend the current task as a FIFO waiter. The `yield_now` task
    /// completes inline and requeues the current task at the tail with
    /// a preset `none` delivery. With an unmasked pending request the
    /// cancellation error is delivered before attaching, starting, or
    /// waiting on an incomplete non-shielded target (including
    /// `yield_now`); awaiting a shielded target is not an interrupting
    /// cancellation point and resumes normally.
    pub(in crate::interpreter) fn vm_op_await(&mut self, fi: usize, dest: u16, target: &Value, line: usize) -> IResult<Step> {
        let Value::Task(rc) = target else {
            return Err(err_kind(line, "type", format!("await expects a task, got {}", target.type_name())));
        };
        let target_key = Rc::as_ptr(rc) as usize;
        let frame_pos = fi.saturating_sub(self.active_slice_base.unwrap_or(0));
        let Some(current_key) = self.current_task else {
            self.vm_ensure_task(target);
            let outcome = self.vm_task_runtime(target_key).borrow().outcome.clone();
            return match outcome {
                Some(Ok(value)) => {
                    self.reg_set(fi, dest as u32, value);
                    Ok(Step::Continue)
                }
                Some(Err(err)) => Err(err),
                None => Err(err_kind(line, "task", "await outside a running task")),
            };
        };
        if target_key == current_key {
            return Err(err_kind(line, "task", "task cannot await itself"));
        }
        self.vm_ensure_task(target);
        self.apply_external_cancel();
        // Fetch target and current runtimes once, after ensure +
        // external-cancel application (#157), and snapshot every
        // target field under one borrow. No task runs between this
        // snapshot and the registration actions below (the current
        // task's pending check is read-only), so the snapshot
        // substitutes exactly for the former repeated lookups of
        // outcome/shielded/owner on the target and pending/shielded
        // on the current task.
        let target_runtime = self.vm_task_runtime(target_key);
        let current_runtime = self.vm_task_runtime_opt(current_key);
        enum Screen {
            Completed(Result<Value, RuntimeError>),
            YieldDirect,
            Incomplete { unstarted: bool },
        }
        let (screen, target_shielded, target_has_owner) = {
            let t = target_runtime.borrow();
            let unstarted = matches!(t.state, TaskState::Unstarted);
            let screen = if let Some(outcome) = &t.outcome {
                Screen::Completed(outcome.clone())
            } else if unstarted && matches!(t.kind, TaskKind::YieldNow) && t.owner.is_none() {
                Screen::YieldDirect
            } else {
                Screen::Incomplete { unstarted }
            };
            (screen, t.shielded, t.owner.is_some())
        };
        if !matches!(screen, Screen::Completed(_)) && !target_shielded {
            // The vm_check_task_cancelled test on the current task,
            // read from its already-fetched handle (a missing current
            // runtime -- unreachable for a running task -- reads as
            // not pending, as the key-based check did).
            if let Some(current) = &current_runtime {
                if Self::vm_runtime_unmasked_pending(current) {
                    return Err(Self::vm_cancelled_error(line));
                }
            }
        }
        match screen {
            Screen::Completed(outcome) => {
                match &current_runtime {
                    Some(current) => self.vm_mark_observed_rc(current_key, current, target_key),
                    None => self.vm_mark_observed(current_key, target_key),
                }
                match outcome {
                    Ok(value) => {
                        self.reg_set(fi, dest as u32, value);
                        Ok(Step::Continue)
                    }
                    Err(err) => Err(err),
                }
            }
            Screen::YieldDirect => {
                // Suspend paths require the current runtime (the
                // former code fetched it with vm_task_runtime here).
                let current_runtime = current_runtime.expect("registered task runtime");
                self.vm_attach_child_rc(current_key, &current_runtime, target_key, &target_runtime);
                self.vm_complete_task_rc(target_key, &target_runtime, Ok(Value::None));
                {
                    let mut t = current_runtime.borrow_mut();
                    t.pending_await = Some(PendingAwait { target: target_key, target_shielded, frame_pos, dest, delivery: Some(Ok(Value::None)), adopt: false, line });
                }
                self.vm_enqueue_runtime(current_key, &current_runtime);
                Ok(Step::Suspended)
            }
            Screen::Incomplete { unstarted } => {
                let current_runtime = current_runtime.expect("registered task runtime");
                if !target_has_owner {
                    self.vm_attach_child_rc(current_key, &current_runtime, target_key, &target_runtime);
                }
                if unstarted {
                    target_runtime.borrow_mut().state = TaskState::Running;
                    self.vm_enqueue_runtime(target_key, &target_runtime);
                }
                target_runtime.borrow_mut().waiters.register(current_key);
                {
                    let mut t = current_runtime.borrow_mut();
                    t.pending_await = Some(PendingAwait { target: target_key, target_shielded, frame_pos, dest, delivery: None, adopt: false, line });
                }
                Ok(Step::Suspended)
            }
        }
    }

    /// Engine side of `std.task.spawn` (SPEC 6.7): state checks, attach
    /// as an owned child of the current task, append to the ready tail.
    pub(in crate::interpreter) fn engine_task_spawn(&mut self, task: &Value) -> NativeResult {
        let Value::Task(_) = task else {
            return Err(HostError::type_error(format!("std.task.spawn() argument must be a task, got {}", task.type_name())));
        };
        self.apply_external_cancel();
        let key = self.vm_ensure_task(task);
        // One fetch for the spawned task (#157): state screen,
        // attach, Running stamp, and requeue share this handle.
        // The current task's handle is fetched once for the attach.
        let runtime = self.vm_task_runtime(key);
        let state = runtime.borrow().state;
        match state {
            TaskState::Completed => return Err(HostError::task("task has already completed")),
            TaskState::Running => return Err(HostError::task("task has already started")),
            TaskState::Unstarted => {}
        }
        let Some(current_key) = self.current_task else {
            return Err(HostError::task("std.task.spawn() called outside a running task"));
        };
        let current_runtime = self.vm_task_runtime(current_key);
        self.vm_attach_child_rc(current_key, &current_runtime, key, &runtime);
        runtime.borrow_mut().state = TaskState::Running;
        self.vm_enqueue_runtime(key, &runtime);
        Ok(task.clone())
    }

    /// Engine side of `std.task.yield_now` (SPEC 6.7): a fresh unstarted
    /// lazy task; awaiting it requeues the waiter at the ready tail.
    pub(in crate::interpreter) fn engine_task_yield_now(&mut self) -> Value {
        self.vm_make_task(TaskKind::YieldNow, false)
    }

    /// Engine side of `std.task.cancel` (SPEC 6.7): record a sticky
    /// pending request on the task and all owned descendants. An
    /// unstarted non-shielded task completes cancelled without running;
    /// an unstarted shielded task records the masked request and runs
    /// normally when started; a completed task is an idempotent no-op.
    /// Returns `none`.
    pub(in crate::interpreter) fn engine_task_cancel(&mut self, task: &Value) -> NativeResult {
        let Value::Task(_) = task else {
            return Err(HostError::type_error(format!(
                "std.task.cancel() argument must be a task, got {}",
                task.type_name()
            )));
        };
        let key = self.vm_ensure_task(task);
        if matches!(self.vm_task_runtime(key).borrow().state, TaskState::Completed) {
            return Ok(Value::None);
        }
        self.vm_cancel_task_tree(key);
        Ok(Value::None)
    }

    /// Engine side of `std.task.scope`/`std.task.shield` (SPEC 6.7):
    /// a new unstarted task bound to the callable and positional args;
    /// `shielded` stamps the shield for the task's lifetime (owned
    /// descendants inherit it at attachment).
    pub(in crate::interpreter) fn engine_task_scope(
        &mut self,
        callable: &Value,
        args: &[Value],
        shielded: bool,
    ) -> NativeResult {
        let is_callable = matches!(
            callable,
            Value::VmFunction(_) | Value::NativeFunction(_) | Value::Builtin(_) | Value::BuiltinRef(_)
        );
        if !is_callable {
            let name = if shielded { "shield" } else { "scope" };
            return Err(HostError::type_error(format!(
                "std.task.{}() first argument must be callable, got {}",
                name,
                callable.type_name()
            )));
        }
        let handle = self.vm_make_task(TaskKind::Invoke {
            callable: callable.clone(),
            args: args.to_vec(),
        }, false);
        if shielded {
            let key = Self::vm_task_key_of(&handle);
            self.vm_task_runtime(key).borrow_mut().shielded = true;
        }
        Ok(handle)
    }
}
