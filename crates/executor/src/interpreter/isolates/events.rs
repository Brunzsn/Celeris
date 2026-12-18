//! Thread-safe isolate wake queue, cancellation signals, external events, and
//! shared parent/child isolate state.

use super::*;

/// Sticky cross-thread cancellation signal for one child isolate:
/// setting it wakes the child's scheduler (through its insertion
/// queue) so the request is applied to the child root task tree at
/// the child's next safepoint/slice boundary.
pub(crate) struct CancelSignal {
    flag: AtomicBool,
    queue: Arc<ExternalWakeQueue>,
}

impl CancelSignal {
    pub(crate) fn new(queue: Arc<ExternalWakeQueue>) -> Self {
        CancelSignal { flag: AtomicBool::new(false), queue }
    }
    pub(crate) fn request_cancel(&self) {
        // Notify on *every* request (repeats are harmless spurious
        // wakes): the flag store precedes `notify_all`, which bumps
        // the queue generation under the queue lock, so a scheduler
        // that snapshotted the generation before checking the flag
        // (see `vm_drive_scheduler`) always observes the bump.
        self.flag.store(true, Ordering::SeqCst);
        self.queue.notify_all();
    }
    pub(crate) fn is_requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Shared state for one live child isolate, held by the parent task
/// runtime (and by the completion event once delivered).
pub(crate) struct IsolateShared {
    pub(crate) signal: Arc<CancelSignal>,
    join: Mutex<Option<IsolateJoinHandle>>,
}

impl IsolateShared {
    pub(crate) fn new(signal: Arc<CancelSignal>) -> Self {
        IsolateShared { signal, join: Mutex::new(None) }
    }
    pub(crate) fn store_join(&self, handle: IsolateJoinHandle) {
        if let Ok(mut slot) = self.join.lock() {
            *slot = Some(handle);
        }
    }
    pub(crate) fn join_thread(&self) {
        let handle = {
            let Ok(mut slot) = self.join.lock() else { return };
            slot.take()
        };
        if let Some(handle) = handle {
            handle.join();
        }
    }
}

/// Outcome of a child isolate root, carried across threads as an
/// isolate-neutral snapshot (or a plain kind/message error).
pub(crate) enum ExternalOutcome {
    Value(TransferSnapshot),
    Error { kind: String, message: String },
}

/// One cross-thread delivery into an isolate's insertion queue.
pub(crate) struct ExternalEvent {
    /// Parent-isolate task key (handle allocation address).
    pub(crate) task_key: usize,
    pub(crate) shared: Arc<IsolateShared>,
    pub(crate) outcome: ExternalOutcome,
    /// Child module id -> parent module id (for rebounding returned
    /// functions through the parent's module environments).
    pub(crate) reverse_modules: HashMap<usize, usize>,
}

#[derive(Default)]
struct ExternalQueueInner {
    events: VecDeque<ExternalEvent>,
    /// Registered isolate tasks whose completion has not been
    /// processed yet. The scheduler blocks only while this is > 0.
    pending: usize,
    generation: u64,
}

/// Thread-safe insertion queue into one isolate (SPEC 10.7): child
/// threads push completions here; the owning isolate's scheduler
/// pops them FIFO and blocks on the condvar only when its ready
/// queue is empty and external work is pending. Stale/duplicate
/// deliveries are ignored by the consumer (task already completed
/// or evicted). The same queue wakes a child scheduler when its
/// cancellation signal fires.
pub(crate) struct ExternalWakeQueue {
    inner: Mutex<ExternalQueueInner>,
    cond: Condvar,
}

impl ExternalWakeQueue {
    pub(crate) fn new() -> Self {
        ExternalWakeQueue {
            inner: Mutex::new(ExternalQueueInner::default()),
            cond: Condvar::new(),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, ExternalQueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn register_pending(&self) {
        self.lock().pending += 1;
    }
    pub(crate) fn pending_count(&self) -> usize {
        self.lock().pending
    }
    pub(crate) fn has_events(&self) -> bool {
        !self.lock().events.is_empty()
    }
    pub(crate) fn push_completion(&self, event: ExternalEvent) {
        {
            let mut inner = self.lock();
            inner.events.push_back(event);
            inner.generation += 1;
        }
        self.cond.notify_all();
    }
    pub(crate) fn pop_event(&self) -> Option<ExternalEvent> {
        let mut inner = self.lock();
        let event = inner.events.pop_front()?;
        inner.pending = inner.pending.saturating_sub(1);
        Some(event)
    }

    /// Release the snapshot internal edges of every still-queued
    /// completion (see `run_child_isolate`: edges are registered
    /// before `push_completion` and converted/released exactly once
    /// by the consumer). Dropping the queue without processing —
    /// isolate teardown with pending deliveries — must not leak
    /// those edges: after release, the channels are ordinary
    /// external-zero candidates for the next graph sweep on any
    /// isolate sharing the graph.
    fn release_queued_snapshot_edges(&self) {
        let events: Vec<ExternalEvent> = {
            let mut inner = self.lock();
            inner.events.drain(..).collect()
        };
        for event in &events {
            if let ExternalOutcome::Value(snapshot) = &event.outcome {
                release_snapshot_internal_edges(snapshot);
            }
        }
    }
    pub(crate) fn notify_all(&self) {
        {
            let mut inner = self.lock();
            inner.generation += 1;
        }
        self.cond.notify_all();
    }
    /// Current queue generation (bumped under the lock by every
    /// event push and every notification). Schedulers snapshot this
    /// *before* checking external state (e.g. a cancellation flag),
    /// then wait for a change since the snapshot: any push/request
    /// landing between the check and the wait therefore flips the
    /// generation first and the wait returns immediately instead of
    /// sleeping through a missed wake.
    pub(crate) fn generation(&self) -> u64 {
        self.lock().generation
    }
    /// Block until an event arrives or the generation moves past
    /// `generation` (a push or notification since the snapshot).
    pub(crate) fn wait_for_change_since(&self, generation: u64) {
        let mut inner = self.lock();
        while inner.events.is_empty() && inner.generation == generation {
            inner = self.cond.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Dropping the queue releases internal edges of completions that
/// were never processed (stale/teardown path), exactly once each;
/// processed events already converted or released their edges
/// before leaving the queue.
impl Drop for ExternalWakeQueue {
    fn drop(&mut self) {
        self.release_queued_snapshot_edges();
    }
}

// ---- native descriptor sharing ----------------------------------------------

