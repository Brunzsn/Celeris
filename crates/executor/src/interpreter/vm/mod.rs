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

pub use runtime::frames::{Completion, Frame, LoopIterKind, LoopState, TryState};
pub(crate) use runtime::construct::ConstructIndexCache;
pub(crate) use runtime::scheduler::{TaskKind, TaskRuntime, TaskState};
#[cfg(test)]
use runtime::scheduler::{OwnedChildren, TaskWaiters};
pub(crate) use runtime::host_bridge::{HostOpStart, PendingHostOp};
pub(crate) use runtime::waits::{channel_task_waker, ChannelWakeQueue, HostWakeQueue};
pub(crate) use runtime::channels::ChannelWait;
pub(in crate::interpreter) use runtime::modules::{InitStep, ModuleInitProgress};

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





































#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::rc::Rc;
    use std::sync::Arc;
    use levitas_core::error::RuntimeError;
    use levitas_core::value::{EnumTypeVal, RecordTypeVal};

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
        let typ = Rc::new(RecordTypeVal::new("P", vec!["x".to_string(), "x".to_string(), "y".to_string()]));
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
        let twin = Rc::new(RecordTypeVal::new("P", vec!["x".to_string(), "x".to_string(), "y".to_string()]));
        let twin_index = cache.record_index(&twin);
        assert!(!Rc::ptr_eq(&first, &twin_index));
        assert_eq!(twin_index.declared_slots("x"), Some([0, 1].as_slice()));

        // Enum: first variant of a name wins (EnumTypeVal::variant find).
        let decl = Rc::new(EnumTypeVal::new("E", vec![
            EnumVariantVal::new("V", vec!["x".to_string()]),
            EnumVariantVal::new("V", vec!["y".to_string()]),
        ]));
        let eindex = cache.enum_index(&decl);
        assert_eq!(eindex.variant_index("V"), Some(0));
        assert_eq!(eindex.variant_index("missing"), None);
        assert_eq!(eindex.declared_slots(0, "x"), Some([0].as_slice()));
        assert_eq!(eindex.declared_slots(0, "y"), None);
        assert!(Rc::ptr_eq(&eindex, &cache.enum_index(&decl)));

        // The cache holds types only weakly: dropping the last strong
        // reference must not be undone by the cached descriptor.
        let gone = Rc::new(RecordTypeVal::new("G", vec!["a".to_string()]));
        let gone_key = Rc::as_ptr(&gone) as usize;
        let _ = cache.record_index(&gone);
        drop(gone);
        assert!(cache.records[&gone_key].0.upgrade().is_none());
    }

    #[test]
    fn task_waiters_duplicate_remove_and_reregister_order_53() {
        // #53: duplicate registration is suppressed, cancellation
        // unlinks without disturbing the remaining registration
        // (wake) order, and re-registering a removed key appends it
        // at the tail rather than reviving its old position.
        fn ordered(waiters: &TaskWaiters) -> Vec<usize> {
            let mut out = Vec::new();
            waiters.for_each(&mut |key| out.push(key));
            out
        }
        let mut waiters = TaskWaiters::new();
        assert!(waiters.register(10));
        assert!(waiters.register(20));
        assert!(waiters.register(30));
        assert!(!waiters.register(20));
        assert!(!waiters.register(10));
        assert_eq!(ordered(&waiters), vec![10, 20, 30]);
        // Early-exit search examines in order and stops at the match.
        let mut examined = 0;
        assert!(waiters.any(&mut |key| {
            examined += 1;
            key == 20
        }));
        assert_eq!(examined, 2);
        assert!(!waiters.any(&mut |key| {
            examined += 1;
            key == 99
        }));
        assert_eq!(examined, 5);
        // Middle unlink (the cancellation path), then tail re-append.
        assert!(waiters.remove(20));
        assert!(!waiters.remove(20));
        assert_eq!(ordered(&waiters), vec![10, 30]);
        assert!(waiters.register(20));
        assert_eq!(ordered(&waiters), vec![10, 30, 20]);
        // Head, tail, and single-element unlinks.
        assert!(waiters.remove(10));
        assert_eq!(ordered(&waiters), vec![30, 20]);
        assert!(waiters.remove(20));
        assert_eq!(ordered(&waiters), vec![30]);
        assert!(waiters.remove(30));
        assert_eq!(ordered(&waiters), Vec::<usize>::new());
        assert!(!waiters.remove(30));
        assert!(waiters.register(30));
        assert_eq!(waiters.into_ordered_vec(), vec![30]);
    }

    #[test]
    fn task_waiters_many_registrations_retain_alive_and_clear_53() {
        // #53 scaling, structural (no wall-clock assertion): 5000
        // registrations on one target each take the hash-membership
        // path and append at the tail, and the completion drain
        // replays exactly that order. The previous Vec::contains
        // guard rescanned the whole list per registration.
        const W: usize = 5000;
        fn ordered(waiters: &TaskWaiters) -> Vec<usize> {
            let mut out = Vec::new();
            waiters.for_each(&mut |key| out.push(key));
            out
        }
        let mut waiters = TaskWaiters::new();
        for key in 0..W {
            assert!(waiters.register(key));
        }
        assert!(!waiters.register(0));
        assert!(!waiters.register(W - 1));
        assert_eq!(ordered(&waiters), (0..W).collect::<Vec<_>>());
        // Prune path: only live keys survive, in order.
        let live: HashSet<usize> = (0..W).filter(|key| key % 2 == 0).collect();
        waiters.retain_alive(&live);
        assert_eq!(ordered(&waiters), (0..W).filter(|key| key % 2 == 0).collect::<Vec<_>>());
        // Clear path (runtime eviction), then registration restarts.
        waiters.clear();
        assert_eq!(ordered(&waiters), Vec::<usize>::new());
        assert!(waiters.register(7));
        assert_eq!(waiters.into_ordered_vec(), vec![7]);
    }

    fn err38(msg: &str) -> RuntimeError {
        RuntimeError::with_kind(0, "user", msg)
    }

    #[test]
    fn owned_children_order_and_first_unobserved_error_38() {
        // #38: attachment order (not completion order) selects the
        // first unobserved error at scope close; duplicate attach is
        // suppressed; observing a completed error releases its entry
        // and advances the selection to the next attached error.
        let mut children = OwnedChildren::new();
        assert!(children.attach(10));
        assert!(children.attach(20));
        assert!(children.attach(30));
        assert!(children.attach(40));
        assert!(!children.attach(20));
        assert!(!children.attach(10));
        assert!(children.contains(30));
        assert!(!children.contains(99));
        assert_eq!(children.incomplete_keys(), vec![10, 20, 30, 40]);
        assert!(children.has_incomplete());
        // 30 completes with an error before 20 does, but 20 was
        // attached first, so 20's error must win once both landed.
        assert!(children.complete_child(30, Some(err38("third"))));
        assert_eq!(children.first_unobserved_error().expect("error").msg(), "third");
        assert!(children.complete_child(20, Some(err38("second"))));
        assert_eq!(children.first_unobserved_error().expect("error").msg(), "second");
        // Success releases the entry immediately (bounded bookkeeping).
        assert!(children.complete_child(10, None));
        assert!(!children.contains(10));
        assert_eq!(children.present_count(), 3);
        assert_eq!(children.incomplete_keys(), vec![40]);
        // Observing the completed winner removes it and exposes the
        // next attached unobserved error.
        assert!(children.mark_observed(20));
        assert!(!children.contains(20));
        assert_eq!(children.first_unobserved_error().expect("error").msg(), "third");
        // Observing an incomplete entry is a no-op for the entry.
        assert!(!children.mark_observed(40));
        assert_eq!(children.incomplete_keys(), vec![40]);
        assert!(children.mark_observed(30));
        assert!(children.first_unobserved_error().is_none());
        // Missing keys are no-ops everywhere.
        assert!(!children.complete_child(99, Some(err38("ghost"))));
        assert!(!children.complete_child(99, None));
        assert!(!children.mark_observed(99));
        assert!(children.complete_child(40, None));
        assert_eq!(children.present_count(), 0);
        assert!(!children.has_incomplete());
        // Clear (owner completion / eviction) drops everything, then
        // fresh attaches start clean.
        assert!(children.attach(1));
        assert!(children.complete_child(1, Some(err38("x"))));
        children.clear();
        assert_eq!(children.present_count(), 0);
        assert!(children.first_unobserved_error().is_none());
        assert!(children.attach(2));
        assert_eq!(children.incomplete_keys(), vec![2]);
    }

    #[test]
    fn owned_children_many_reverse_completion_and_prune_38() {
        // #38 scaling, structural (no wall-clock assertion): 8000
        // attaches take the hash-index path, out-of-order (reverse)
        // completions unlink in O(1) each, and the present-entry
        // count stays exactly the not-yet-completed children —
        // successful entries never accumulate.
        const N: usize = 8000;
        let mut children = OwnedChildren::new();
        for key in 0..N {
            assert!(children.attach(key));
        }
        assert!(!children.attach(0));
        assert_eq!(children.present_count(), N);
        let mut retained_errors = 0usize;
        for key in (0..N).rev() {
            if key % 1000 == 0 {
                assert!(children.complete_child(key, Some(err38("boom"))));
                retained_errors += 1;
            } else {
                assert!(children.complete_child(key, None));
            }
            // Present = incomplete keys below `key` plus retained
            // errors among the completed keys at or above `key`.
            assert_eq!(children.present_count(), key + retained_errors);
        }
        // Retained entries are exactly the error children, and the
        // first-attached error wins despite reverse completion.
        assert_eq!(children.present_count(), 8);
        assert!(!children.has_incomplete());
        assert_eq!(children.first_unobserved_error().expect("error").msg(), "boom");
        // Prune at a full sweep: retained errors survive even with
        // no live child runtime; everything else present drops.
        let live: HashSet<usize> = HashSet::new();
        let dropped_incomplete = children.prune_bookkeeping(&live);
        assert_eq!(dropped_incomplete, Vec::<usize>::new());
        assert_eq!(children.present_count(), 8);
        // Fresh incomplete entries for evicted children are dropped
        // and reported so the #51 incomplete set can follow.
        let mut children2 = OwnedChildren::new();
        assert!(children2.attach(5));
        assert!(children2.attach(6));
        assert!(children2.attach(7));
        assert!(children2.complete_child(6, Some(err38("kept"))));
        let live2: HashSet<usize> = [7].into_iter().collect();
        let dropped2 = children2.prune_bookkeeping(&live2);
        assert_eq!(dropped2, vec![5]);
        assert_eq!(children2.incomplete_keys(), vec![7]);
        assert_eq!(children2.first_unobserved_error().expect("error").msg(), "kept");
    }
}