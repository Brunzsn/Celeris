//! Wake-queue draining and waiter cancellation helpers for channel and host
//! wakeups consumed by the scheduler.

use super::*;
use std::sync::Mutex;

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

impl Interpreter {
    /// If `key` is suspended at an await (or adoption) on an incomplete,
    /// non-shielded target and now has an unmasked pending request,
    /// cancel that pending operation: remove the waiter from the
    /// target (its cached outcome is not consumed or corrupted),
    /// preset a cancellation delivery, and requeue `key` at the ready
    /// tail so it resumes to raise the cancellation error at that
    /// await. This is the hook a cancelled channel waiter or host
    /// operation uses to detach without consuming a message. Returns
    /// whether the task was woken.
    /// Wake a cancelled waiter using the cancel-tree walk's
    /// already-fetched handle (#157): the walk fetched this task's
    /// runtime to stamp the request and reuses it here. The host-op
    /// screen, the await screen, the delivery preset, and the
    /// requeue all share this handle (borrows still scoped per
    /// phase). (The former key-based entry point had this walk as
    /// its only caller.)
    pub(in crate::interpreter) fn vm_wake_cancelled_waiter_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        // Async host operation (SPEC 10.6): a task suspended on a pending
        // operation with an unmasked request is requeued so its next
        // slice cancels/drops the operation and resumes cancelled.
        // Shielded tasks keep their in-flight operation untouched.
        let host_suspended = {
            let t = runtime.borrow();
            !matches!(t.state, TaskState::Completed) && t.pending_cancelled && !t.shielded && t.host_op.is_some()
        };
        if host_suspended {
            self.vm_enqueue_runtime(key, runtime);
            return true;
        }
        let (target_key, line) = {
            let t = runtime.borrow();
            if matches!(t.state, TaskState::Completed) || !t.pending_cancelled || t.shielded {
                return false;
            }
            match &t.pending_await {
                Some(p) if p.delivery.is_none() => (p.target, p.line),
                _ => return false,
            }
        };
        // One registry fetch for the target too; a missing target
        // blocks the wake exactly as before.
        let Some(target_runtime) = self.vm_task_runtime_opt(target_key) else { return false };
        let target_blocked = {
            let t = target_runtime.borrow();
            t.shielded || t.outcome.is_some() || matches!(t.state, TaskState::Completed)
        };
        if target_blocked {
            return false;
        }
        target_runtime.borrow_mut().waiters.remove(key);
        {
            let mut t = runtime.borrow_mut();
            if let Some(p) = &mut t.pending_await {
                if p.target == target_key && p.delivery.is_none() {
                    p.delivery = Some(Err(Self::vm_cancelled_error(line)));
                }
            }
        }
        self.vm_enqueue_runtime(key, runtime);
        true
    }

    /// If `key` is suspended on a std.channel operation and now has
    /// an unmasked pending request, cancel the core wait: the waiter
    /// entry is removed (a waiting send's snapshot is dropped, no
    /// message is consumed or reordered) and the task is requeued at
    /// the ready tail to complete with the cancellation error at its
    /// operation. An already-committed outcome handed back by
    /// `WaitToken::cancel` is stored as the delivery so committed
    /// success is never retroactively cancelled. Shielded tasks wait
    /// normally (delivery masked) and return false. This is also the
    /// path cross-isolate cancellation takes: apply_external_cancel
    /// runs vm_cancel_task_tree, which reaches channel-waiting
    /// descendants here.
    /// Cancel a channel waiter using the cancel-tree walk's
    /// already-fetched handle (#157): one fetch shared by the
    /// walk, the delivery store, and the requeue. (The former
    /// key-based entry point had this walk as its only caller.)
    pub(in crate::interpreter) fn vm_cancel_channel_waiter_rc(&mut self, key: usize, runtime: &Rc<RefCell<TaskRuntime>>) -> bool {
        let token = {
            let t = runtime.borrow();
            if matches!(t.state, TaskState::Completed) || !t.pending_cancelled || t.shielded {
                return false;
            }
            match &t.channel_wait {
                Some(wait) => wait.token.clone(),
                None => return false,
            }
        };
        match token.cancel() {
            UnregisterOutcome::Removed => {
                self.vm_enqueue_runtime(key, runtime);
                true
            }
            UnregisterOutcome::AlreadyCompleted(outcome) => {
                {
                    let mut t = runtime.borrow_mut();
                    if t.channel_delivery.is_none() {
                        t.channel_delivery = Some(outcome);
                    }
                }
                self.vm_enqueue_runtime(key, runtime);
                true
            }
        }
    }

    /// Drain thread-safe channel wake keys into the FIFO ready queue
    /// (SPEC 10.7): stale/completed/duplicate keys are filtered by
    /// vm_enqueue_task. Called at channel-operation points and by
    /// the scheduler loop, always on the isolate thread. Never
    /// initializes the wake sink for channel-free scripts.
    pub(in crate::interpreter) fn vm_drain_channel_wakes(&mut self) {
        let Some(queue) = self.channel_wakes_if_initialized() else { return };
        if queue.is_empty() {
            return;
        }
        let mut keys: VecDeque<usize> = VecDeque::new();
        queue.drain_into(&mut keys);
        for key in keys {
            self.vm_enqueue_task(key);
        }
    }

    /// Whether any task is suspended on a channel operation that an
    /// external holder could still complete: a pending condition
    /// for the scheduler's blocked wait (like a pending host
    /// operation), so a parent isolate blocked receiving from a
    /// child wakes on the channel waker instead of deadlocking.
    /// External interest is counted from the shared core itself:
    /// the global external-ref count exceeds this isolate's
    /// accounted references (its tracked wrappers plus one core
    /// waiter hold per waiting task here) only when another
    /// isolate or embedder holds a wrapper that may send, receive,
    /// or close. A purely local wait with no external holder can
    /// never progress (no local task is ready to run) and keeps
    /// the ordinary deadlock outcome instead of hanging.
    pub(in crate::interpreter) fn vm_has_pending_channel_waits(&self) -> bool {
        use std::collections::HashMap as StdHashMap;
        use std::collections::hash_map::Entry;
        // Distinct channels keyed by allocation pointer: one hash
        // insert per waiting task instead of a linear scan of a
        // deduped Vec, so the check stays linear in the number of
        // waiting tasks however many distinct channels they wait on.
        let mut waits: StdHashMap<usize, (Arc<ChannelShared>, u64)> = StdHashMap::new();
        for runtime in self.tasks.values() {
            let Ok(t) = runtime.try_borrow() else { continue };
            if let Some(wait) = &t.channel_wait {
                let key = Arc::as_ptr(&wait.channel) as usize;
                match waits.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert((wait.channel.clone(), 1));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().1 += 1;
                    }
                }
            }
        }
        for (key, (channel, waiters)) in waits {
            let tracked_wrappers = self.collector.tracked_wrapper_count(&key);
            let local_accounted = tracked_wrappers + waiters;
            if channel.external_ref_count() > local_accounted {
                return true;
            }
        }
        false
    }
}
