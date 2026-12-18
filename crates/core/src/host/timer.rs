//! Lazy timer host async driver implementation.

use super::*;

/// Std-only lazy timer driver (SPEC 10.5 std.time.sleep, 13.3): a
/// HostAsyncDriver whose single background thread is created only on
/// the first schedule_wake call -- constructing the driver, or running
/// synchronous scripts, never starts a thread. The thread sleeps on a
/// condvar until the nearest deadline (or a new earlier entry /
/// shutdown), then wakes every due waker. Dropping the driver signals
/// shutdown, wakes the thread, and joins it.
pub struct LazyTimerDriver {
    state: Arc<LazyTimerState>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>
}

struct LazyTimerState {
    inner: std::sync::Mutex<LazyTimerInner>,
    cvar: std::sync::Condvar,
}

struct LazyTimerInner {
    entries: Vec<(std::time::Instant, u64, HostWaker)>,
    next_seq: u64,
    shutdown: bool,
    thread_started: bool,
}

impl LazyTimerDriver {
    pub fn new() -> Self {
        LazyTimerDriver {
            state: Arc::new(LazyTimerState {
                inner: std::sync::Mutex::new(LazyTimerInner {
                    entries: Vec::new(),
                    next_seq: 0,
                    shutdown: false,
                    thread_started: false,
                }),
                cvar: std::sync::Condvar::new(),
            }),
            thread: std::sync::Mutex::new(None),
        }
    }

    pub fn thread_started(&self) -> bool {
        self.state.inner.lock().unwrap().thread_started
    }

    pub fn pending_wakes(&self) -> usize {
        self.state.inner.lock().unwrap().entries.len()
    }

    fn ensure_thread(&self) {
        let needs_spawn = {
            let mut inner = self.state.inner.lock().unwrap();
            if inner.thread_started || inner.shutdown { false } else { inner.thread_started = true; true }
        };
        if needs_spawn {
            let state = self.state.clone();
            let handle = std::thread::spawn(move || lazy_timer_loop(state));
            *self.thread.lock().unwrap() = Some(handle);
        }
    }
}

impl Default for LazyTimerDriver {
    fn default() -> Self { Self::new() }
}

impl HostAsyncDriver for LazyTimerDriver {
    fn name(&self) -> &str { "lazy std timer driver" }

    fn schedule_wake(&self, delay: Duration, waker: HostWaker) -> Result<(), HostError> {
        {
            let mut inner = self.state.inner.lock().unwrap();
            if inner.shutdown {
                return Err(HostError::host("timer driver has been shut down"));
            }
            let deadline = match std::time::Instant::now().checked_add(delay) {
                Some(deadline) => deadline,
                None => return Err(HostError::value("wakeup delay is too large")),
            };
            let seq = inner.next_seq;
            inner.next_seq += 1;
            inner.entries.push((deadline, seq, waker));
        }
        self.ensure_thread();
        self.state.cvar.notify_all();
        Ok(())
    }

    fn unregister_waker(&self, waker: &HostWaker) {
        let mut inner = self.state.inner.lock().unwrap();
        inner.entries.retain(|(_, _, w)| !w.same_handler(waker));
    }
}

impl Drop for LazyTimerDriver {
    fn drop(&mut self) {
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.shutdown = true;
            inner.entries.clear();
        }
        self.state.cvar.notify_all();
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn lazy_timer_loop(state: Arc<LazyTimerState>) {
    loop {
        let due: Vec<HostWaker> = {
            let mut inner = state.inner.lock().unwrap();
            loop {
                if inner.shutdown { return; }
                let now = std::time::Instant::now();
                let mut due_entries = Vec::new();
                let mut keep = Vec::with_capacity(inner.entries.len());
                for entry in inner.entries.drain(..) {
                    if entry.0 <= now { due_entries.push(entry); } else { keep.push(entry); }
                }
                inner.entries = keep;
                if !due_entries.is_empty() {
                    due_entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
                    break due_entries.into_iter().map(|(_, _, w)| w).collect();
                }
                match inner.entries.iter().map(|(d, _, _)| *d).min() {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(now);
                        let (guard, _) = state.cvar.wait_timeout(inner, wait).unwrap();
                        inner = guard;
                    }
                    None => { inner = state.cvar.wait(inner).unwrap(); }
                }
            }
        };
        for waker in due { waker.wake(); }
    }
}
