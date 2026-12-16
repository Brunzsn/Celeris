#![forbid(unsafe_code)]

//! Channel-graph collector regression tests (SPEC 10.7): cycles whose
//! handles are nested anywhere in queued snapshots (cells, closures,
//! containers, records, enums, map keys) reclaim deterministically,
//! repeated lifecycles do not leak strong references or internal
//! edge counts, unmaterialized snapshots drop cleanly, and live
//! channels survive concurrent sweeping.

use levitas_core::{
    ChannelGraph, ChannelShared, EnumTypeVal, EnumVal, EnumVariantVal, RecordTypeVal, RecordVal,
    TransferSnapshot, TryReceive, TrySend, UnregisterOutcome, Value, VmFunctionVal,
};
use std::rc::Rc;
use std::sync::{Arc, Barrier};

fn chan(id: u64, capacity: usize) -> Arc<ChannelShared> {
    Arc::new(ChannelShared::new_with_capacity(id, capacity))
}

fn snap(value: &Value) -> TransferSnapshot {
    TransferSnapshot::from_value(value).expect("snapshot builds")
}

fn materialize(snapshot: &TransferSnapshot) -> Value {
    snapshot.materialize_default().expect("materialize")
}

fn chan_value(shared: &Arc<ChannelShared>) -> Value {
    Value::channel_with_shared(shared.clone())
}

fn record_value(fields: Vec<Value>) -> Value {
    Value::Record(Rc::new(RecordVal {
        typ: Rc::new(RecordTypeVal {
            name: "Holder".to_string(),
            fields: fields.iter().map(|_| "v".to_string()).collect(),
        }),
        fields,
    }))
}

fn enum_value(field: Value) -> Value {
    Value::EnumValue(Rc::new(EnumVal {
        enum_type: Rc::new(EnumTypeVal {
            name: "Wrap".to_string(),
            variants: vec![EnumVariantVal {
                name: "One".to_string(),
                fields: vec!["v".to_string()],
            }],
        }),
        variant: "One".to_string(),
        fields: vec![("v".to_string(), field)],
    }))
}

fn closure_value(capture: Value) -> Value {
    Value::VmFunction(Rc::new(VmFunctionVal {
        name: None,
        proto_id: 0,
        captures: Rc::from(vec![Some(capture)]),
        module_id: 0,
        module_identity: None,
        interpreter_id: 0,
    }))
}

/// SPEC 10.7: a cross-channel cycle whose handles are nested inside
/// copied cells / closures / containers / records / enums / map
/// keys in the queued snapshots must mark through every nesting and
/// sweep deterministically once both external references drop.
#[test]
fn graph_cycles_through_nested_snapshot_handles_are_swept() {
    let nestings: Vec<(&str, fn(Value) -> Value)> = vec![
        ("list", |v| Value::list(vec![v])),
        ("cell", |v| Value::cell(v)),
        ("record", |v| record_value(vec![v])),
        ("enum", enum_value),
        ("closure capture", closure_value),
        (
            "map value",
            |v| Value::map(vec![(Value::str("k"), v)]).expect("map builds"),
        ),
        (
            "map key",
            |v| Value::map(vec![(v, Value::int(1))]).expect("map builds"),
        ),
        ("deeply nested", |v| {
            Value::list(vec![Value::cell(Value::list(vec![v]))])
        }),
    ];
    for (index, (label, wrap)) in nestings.iter().enumerate() {
        let graph = ChannelGraph::new();
        let a = chan(1000 + index as u64 * 2, 1);
        let b = chan(1001 + index as u64 * 2, 1);
        graph.register(&a);
        graph.register(&b);
        a.try_send(snap(&wrap(chan_value(&b))), false)
            .expect("a queues nested b");
        b.try_send(snap(&wrap(chan_value(&a))), false)
            .expect("b queues nested a");
        assert_eq!(a.internal_ref_count(), 1, "{label}: a internal edge counted");
        assert_eq!(b.internal_ref_count(), 1, "{label}: b internal edge counted");
        assert!(graph.is_reachable(&a), "{label}: reachable via externals");
        assert!(a.release_external_ref().reached_zero, "{label}");
        assert!(b.release_external_ref().reached_zero, "{label}");
        assert!(!graph.is_reachable(&a), "{label}: cycle now unreachable");
        let weak_a = Arc::downgrade(&a);
        let weak_b = Arc::downgrade(&b);
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 2, "{label}");
        assert_eq!(report.buffered_dropped, 2, "{label}");
        assert_eq!(report.internal_edges_released, 2, "{label}");
        assert!(a.is_swept() && b.is_swept(), "{label}");
        assert_eq!(a.internal_ref_count(), 0, "{label}");
        assert_eq!(b.internal_ref_count(), 0, "{label}");
        assert_eq!(graph.registered_count(), 0, "{label}");
        drop(a);
        drop(b);
        assert!(weak_a.upgrade().is_none(), "{label}: a leaked a strong ref");
        assert!(weak_b.upgrade().is_none(), "{label}: b leaked a strong ref");
    }
}

/// SPEC 10.7/13.5: repeated create/cycle/sweep lifecycles against
/// one long-lived graph leave no registry entries, strong refs, or
/// stale internal counts behind.
#[test]
fn repeated_channel_cycles_against_one_graph_do_not_leak() {
    let graph = ChannelGraph::new();
    for round in 0..128u64 {
        let a = chan(5000 + round * 2, 1);
        let b = chan(5001 + round * 2, 1);
        graph.register(&a);
        graph.register(&b);
        a.try_send(snap(&chan_value(&b)), false).expect("a<-b");
        b.try_send(snap(&chan_value(&a)), false).expect("b<-a");
        assert!(a.release_external_ref().reached_zero, "round {round}");
        assert!(b.release_external_ref().reached_zero, "round {round}");
        let weak_a = Arc::downgrade(&a);
        let weak_b = Arc::downgrade(&b);
        let report = graph.sweep_unreachable();
        assert_eq!(report.channels_swept, 2, "round {round}");
        assert_eq!(graph.registered_count(), 0, "round {round}");
        // A second sweep is a safe no-op (repeated sweeps).
        assert_eq!(graph.sweep_unreachable().channels_swept, 0, "round {round}");
        drop(a);
        drop(b);
        assert!(weak_a.upgrade().is_none(), "round {round}: a leaked");
        assert!(weak_b.upgrade().is_none(), "round {round}: b leaked");
    }
}

/// SPEC 10.7: a waiting sender holds an external reference exactly
/// like a waiting receiver; its channel is never swept while the
/// wait is live.
#[test]
fn waiting_sender_channel_is_never_swept() {
    let graph = ChannelGraph::new();
    let ch = chan(77, 0);
    graph.register(&ch);
    let sender = match ch.try_send(snap(&Value::int(1)), false).expect("register") {
        TrySend::Waiting(token) => token,
        TrySend::Committed => panic!("rendezvous send must wait"),
    };
    assert!(!ch.release_external_ref().reached_zero, "waiter holds one");
    assert_eq!(ch.external_ref_count(), 1);
    assert_eq!(graph.sweep_unreachable().channels_swept, 0);
    assert!(!ch.is_swept());
    assert!(matches!(sender.cancel(), UnregisterOutcome::Removed));
    assert_eq!(ch.external_ref_count(), 0);
    assert_eq!(graph.sweep_unreachable().channels_swept, 1);
    assert!(ch.is_swept());
}

/// SPEC 10.7: a snapshot that is never materialized drops its strong
/// channel references deterministically; internal edges exist only
/// while registered/enqueued and are released on drop/sweep.
#[test]
fn unmaterialized_snapshot_drop_releases_strong_refs() {
    use levitas_core::{register_snapshot_internal_edges, release_snapshot_internal_edges};

    let target = chan(88, 0);
    let holder = chan_value(&target);
    let strong_before = Arc::strong_count(&target);

    // Never enqueued: no internal counter was ever charged, and the
    // snapshot's strong Arc clones go away with the snapshot.
    let snapshot = snap(&Value::list(vec![holder.clone()]));
    assert!(Arc::strong_count(&target) > strong_before);
    assert_eq!(target.internal_ref_count(), 0);
    drop(snapshot);
    assert_eq!(Arc::strong_count(&target), strong_before);
    assert_eq!(target.internal_ref_count(), 0);

    // Manually registered then dropped without materializing: the
    // release path returns the counter to zero before the drop.
    let snapshot = snap(&holder);
    register_snapshot_internal_edges(&snapshot);
    assert_eq!(target.internal_ref_count(), 1);
    release_snapshot_internal_edges(&snapshot);
    assert_eq!(target.internal_ref_count(), 0);
    drop(snapshot);
    assert_eq!(Arc::strong_count(&target), strong_before);
    assert_eq!(target.internal_ref_count(), 0);

    // Enqueued then swept without delivery: the sweep releases the
    // internal edge and the snapshot's strong reference together.
    let a = chan(89, 1);
    a.try_send(snap(&Value::list(vec![holder.clone()])), false)
        .expect("buffered");
    assert_eq!(target.internal_ref_count(), 1);
    assert!(Arc::strong_count(&target) > strong_before);
    let report = a.sweep();
    assert_eq!(report.buffered_dropped, 1);
    assert_eq!(report.internal_edges_released, 1);
    assert_eq!(target.internal_ref_count(), 0);
    assert_eq!(Arc::strong_count(&target), strong_before);
}

/// SPEC 10.7: concurrent enqueue/delivery against repeated guarded
/// sweeps never sweeps a target referenced only through a live
/// source channel's queued/waiting snapshots (in-flight claims and
/// internal edges cover the whole commit window). End-state counts
/// are exact: every delivery converted exactly one internal edge.
#[test]
fn concurrent_sweep_never_sweeps_live_sources_target() {
    const PRODUCERS: i64 = 4;
    const PER_PRODUCER: i64 = 25;
    const TOTAL: usize = (PRODUCERS * PER_PRODUCER) as usize;

    let graph = Arc::new(ChannelGraph::new());
    // Buffered for the whole run so producers never wait on the
    // (later) consumer; delivery backpressure is covered elsewhere.
    let source = chan(2001, TOTAL);
    let target = chan(2002, 0);
    graph.register(&source);
    graph.register(&target);
    // The target's creation reference stays as the producers' root
    // for the whole run (modeling the executor wrapper tracking
    // that holds an external ref while a send value is in a task
    // frame): between snapshot build and the send entry claim,
    // only that caller-held reference protects the target.

    let barrier = Arc::new(Barrier::new(1 + PRODUCERS as usize + 2));
    let mut handles = Vec::new();
    for producer in 0..PRODUCERS {
        let source = source.clone();
        let target = target.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for i in 0..PER_PRODUCER {
                // The held send value is an in-progress root: charge
                // it while it lives in this thread's frame, release
                // exactly that charge after the send commits.
                target.add_external_ref();
                let held = Value::list(vec![
                    Value::int(producer * 1000 + i),
                    chan_value(&target),
                ]);
                source
                    .send_blocking(snap(&held))
                    .expect("blocking send commits");
                drop(held);
                target.release_external_ref();
            }
        }));
    }
    for _ in 0..2 {
        let graph = graph.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..400 {
                graph.sweep_unreachable();
            }
        }));
    }
    barrier.wait();
    for handle in handles.drain(..) {
        handle.join().expect("worker thread");
    }

    assert!(!target.is_swept(), "target swept while source live");
    assert!(!source.is_swept());

    // Drain every message exactly once; each delivery converts the
    // snapshot's internal edge on the target to an external ref.
    let mut got: Vec<i64> = Vec::new();
    for _ in 0..TOTAL {
        let snapshot = source
            .receive_blocking()
            .expect("receive registers")
            .expect("message present");
        let value = materialize(&snapshot);
        let items = value.list_items().expect("message list").clone();
        got.push(items[0].as_i64().expect("payload int"));
    }
    got.sort_unstable();
    let mut expected: Vec<i64> = Vec::new();
    for producer in 0..PRODUCERS {
        for i in 0..PER_PRODUCER {
            expected.push(producer * 1000 + i);
        }
    }
    expected.sort_unstable();
    assert_eq!(got, expected, "every committed message delivered once");
    assert_eq!(target.internal_ref_count(), 0);
    assert_eq!(
        target.external_ref_count(),
        TOTAL as u64 + 1,
        "creation root plus one conversion per delivered snapshot"
    );
    assert_eq!(source.external_ref_count(), 1);

    assert!(source.close());
    assert!(matches!(
        source.try_receive(false),
        Ok(TryReceive::ClosedEmpty)
    ));
    assert!(!target.is_swept(), "closed source still externally held");

    let weak_source = Arc::downgrade(&source);
    let weak_target = Arc::downgrade(&target);
    assert!(source.release_external_ref().reached_zero);
    for _ in 0..=TOTAL {
        target.release_external_ref();
    }
    assert_eq!(target.external_ref_count(), 0);
    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 2);
    assert_eq!(graph.registered_count(), 0);
    drop(source);
    drop(target);
    assert!(weak_source.upgrade().is_none(), "source leaked");
    assert!(weak_target.upgrade().is_none(), "target leaked");
}

/// SPEC 10.7: marking follows channel handles nested in *waiting
/// sender* snapshots too, not just buffered queue snapshots.
#[test]
fn graph_marks_through_waiting_sender_nested_handles() {
    let graph = ChannelGraph::new();
    let a = chan(3001, 0); // rendezvous: the send below waits
    let b = chan(3002, 1);
    graph.register(&a);
    graph.register(&b);
    let held = Value::list(vec![Value::cell(chan_value(&b))]);
    let sender = match a.try_send(snap(&held), false).expect("register") {
        TrySend::Waiting(token) => token,
        TrySend::Committed => panic!("rendezvous send must wait"),
    };
    assert_eq!(b.internal_ref_count(), 1);
    assert!(b.release_external_ref().reached_zero);
    assert!(graph.is_reachable(&b), "marked through waiting sender snapshot");
    assert_eq!(graph.sweep_unreachable().channels_swept, 0);
    assert!(!b.is_swept());

    assert!(matches!(sender.cancel(), levitas_core::UnregisterOutcome::Removed));
    assert_eq!(b.internal_ref_count(), 0);
    assert!(a.release_external_ref().reached_zero);
    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 2);
    assert_eq!(report.waiting_senders_dropped, 0, "sender already cancelled");
    assert!(a.is_swept() && b.is_swept());
}

/// SPEC 10.7: a registered candidate whose internal edge comes
/// from outside the candidate set (here an unregistered channel
/// queued snapshot referencing it twice, one distinct edge) is
/// refused by the guarded sweep until that outside edge is
/// released; the duplicate handle in the snapshot counts once.
#[test]
fn graph_sweep_refuses_candidate_with_edge_from_outside_candidate_set() {
    let graph = ChannelGraph::new();
    let registered = chan(4001, 1);
    let outside = chan(4002, 1);
    graph.register(&registered);
    // The outside (unregistered) channel queues a snapshot holding
    // the registered channel twice: one distinct internal edge.
    let held = Value::list(vec![chan_value(&registered), chan_value(&registered)]);
    outside
        .try_send(snap(&held), false)
        .expect("outside queues registered");
    assert_eq!(
        registered.internal_ref_count(),
        1,
        "distinct snapshot edge counted once"
    );
    assert!(registered.release_external_ref().reached_zero);
    drop(held);

    let refused = graph.sweep_unreachable();
    assert_eq!(
        refused.channels_swept, 0,
        "outside edge must refuse the candidate"
    );
    assert!(!registered.is_swept());
    assert_eq!(registered.internal_ref_count(), 1);
    assert_eq!(graph.registered_count(), 1);

    // Releasing the outside edge (unconditional clear of the
    // unregistered holder) unblocks the guarded graph sweep.
    let cleared = outside.sweep();
    assert_eq!(cleared.buffered_dropped, 1);
    assert_eq!(
        cleared.internal_edges_released, 1,
        "duplicate handle released once"
    );
    assert_eq!(registered.internal_ref_count(), 0);

    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 1);
    assert!(registered.is_swept());
    assert_eq!(graph.registered_count(), 0);
}
