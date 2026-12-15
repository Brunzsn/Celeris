//! Pure-core channel tests (SPEC 6.7/10.7): rendezvous and bounded
//! FIFO semantics, close/cancellation races, atomic multi-endpoint
//! registration, snapshot independence, multi-thread stress, and
//! channel-graph reference accounting/sweep hooks. No executor here:
//! tokens are consumed directly, mirroring what a runtime scheduler
//! would do on wakeup.

use levitas_core::{
    ChannelGraph, ChannelOpError, ChannelShared, ChannelVal, TransferSnapshot, TryReceive, TrySend,
    UnregisterOutcome, Value, WaitEndpoint, WaitOutcome, WaitRegistration, WaitToken,
    materialize_snapshot_internal_edges, register_snapshot_internal_edges, register_wait,
    register_wait_cancellable, release_snapshot_internal_edges, unregister_wait,
};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};

fn chan(id: u64, capacity: usize) -> Arc<ChannelShared> {
    Arc::new(ChannelShared::new_with_capacity(id, capacity))
}

fn snap(value: &Value) -> TransferSnapshot {
    TransferSnapshot::from_value(value).expect("snapshot builds")
}

fn snap_int(n: i64) -> TransferSnapshot {
    snap(&Value::int(n))
}

fn materialize(snapshot: &TransferSnapshot) -> Value {
    snapshot
        .materialize_default()
        .expect("materialize received snapshot")
}

fn waiting_send(channel: &Arc<ChannelShared>, snapshot: TransferSnapshot) -> WaitToken {
    match channel.try_send(snapshot, false).expect("send registers") {
        TrySend::Waiting(token) => token,
        TrySend::Committed => panic!("expected waiting sender"),
    }
}

fn waiting_receive(channel: &Arc<ChannelShared>) -> WaitToken {
    match channel.try_receive(false).expect("receive registers") {
        TryReceive::Waiting(token) => token,
        _ => panic!("expected waiting receiver"),
    }
}

fn received_value(channel: &Arc<ChannelShared>) -> Value {
    match channel.try_receive(false).expect("receive") {
        TryReceive::Received(snapshot) => materialize(&snapshot),
        TryReceive::ClosedEmpty => panic!("expected a message, channel closed-empty"),
        TryReceive::Waiting(_) => panic!("expected an immediate message"),
    }
}

fn assert_sent(token: &WaitToken, index: usize) {
    match token.take_completion() {
        Some(WaitOutcome::Sent { endpoint_index }) => assert_eq!(endpoint_index, index),
        other => panic!("expected Sent({index}), got {other:?}"),
    }
}

fn cell_rc(value: &Value) -> Rc<levitas_core::CellVal> {
    match value {
        Value::Cell(cell) => cell.clone(),
        other => panic!("expected cell, got {}", other.type_name()),
    }
}

#[test]
fn capacity_validation_and_exact_defaults() {
    // Foundation constructor stays rendezvous.
    assert_eq!(ChannelShared::new(1).capacity, 0);
    assert_eq!(
        ChannelShared::try_new(1, None).expect("omitted").capacity,
        0
    );
    assert_eq!(
        ChannelShared::try_new(1, Some(0)).expect("zero").capacity,
        0
    );
    assert_eq!(
        ChannelShared::try_new(1, Some(3))
            .expect("bounded")
            .capacity,
        3
    );
    let err = ChannelShared::try_new(1, Some(-1)).expect_err("negative rejected");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "channel() capacity must not be negative");

    let val = ChannelVal::try_new(7, Some(2)).expect("channel val");
    assert_eq!(val.shared().capacity, 2);
    assert_eq!(ChannelVal::new(7).shared().capacity, 0);
    let value = Value::channel_with_capacity(7, 5);
    assert_eq!(value.as_channel_shared().expect("channel").capacity, 5);

    // Fresh channels hold one external reference (the creating handle).
    let ch = chan(1, 0);
    assert_eq!(ch.external_ref_count(), 1);
    assert_eq!(ch.internal_ref_count(), 0);
    assert!(!ch.is_closed());
    assert!(!ch.is_swept());
}

#[test]
fn rendezvous_sender_waits_then_receiver_matches() {
    let ch = chan(1, 0);
    let token = waiting_send(&ch, snap_int(42));
    assert_eq!(ch.waiting_sender_count(), 1);
    assert_eq!(
        ch.external_ref_count(),
        2,
        "waiting sender holds an external handle"
    );
    assert_eq!(received_value(&ch), Value::int(42));
    assert_sent(&token, 0);
    assert_eq!(ch.waiting_sender_count(), 0);
    assert_eq!(ch.external_ref_count(), 1);
}

#[test]
fn rendezvous_receiver_waits_then_sender_hands_off() {
    let ch = chan(1, 0);
    let token = waiting_receive(&ch);
    assert_eq!(ch.waiting_receiver_count(), 1);
    match ch.try_send(snap_int(7), false).expect("send") {
        TrySend::Committed => {}
        _ => panic!("rendezvous send to a waiting receiver commits"),
    }
    match token.take_completion() {
        Some(WaitOutcome::Received {
            endpoint_index: 0,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(7));
        }
        other => panic!("expected Received, got {other:?}"),
    }
    assert_eq!(ch.waiting_receiver_count(), 0);
}

#[test]
fn bounded_buffer_backpressure_and_fifo_promotion() {
    let ch = chan(1, 2);
    assert!(matches!(
        ch.try_send(snap_int(1), false),
        Ok(TrySend::Committed)
    ));
    assert!(matches!(
        ch.try_send(snap_int(2), false),
        Ok(TrySend::Committed)
    ));
    assert_eq!(ch.queued_count(), 2);
    let third = waiting_send(&ch, snap_int(3));
    let fourth = waiting_send(&ch, snap_int(4));
    assert_eq!(ch.waiting_sender_count(), 2);

    // Each receive frees exactly one slot and promotes the head sender.
    assert_eq!(received_value(&ch), Value::int(1));
    assert_sent(&third, 0);
    assert_eq!(ch.queued_count(), 2);
    assert_eq!(received_value(&ch), Value::int(2));
    assert_sent(&fourth, 0);
    assert_eq!(received_value(&ch), Value::int(3));
    assert_eq!(received_value(&ch), Value::int(4));
    assert_eq!(ch.queued_count(), 0);
    assert_eq!(ch.external_ref_count(), 1);
}

#[test]
fn close_drains_buffered_then_closed_empty_and_rejects_sends() {
    let ch = chan(1, 2);
    ch.try_send(snap_int(1), false).expect("send 1");
    ch.try_send(snap_int(2), false).expect("send 2");
    assert!(ch.close(), "first close transitions");
    assert!(!ch.close(), "close is idempotent");
    assert!(ch.is_closed());

    // Buffered messages still deliver FIFO after close.
    assert_eq!(received_value(&ch), Value::int(1));
    assert_eq!(received_value(&ch), Value::int(2));
    assert!(matches!(ch.try_receive(false), Ok(TryReceive::ClosedEmpty)));

    let err = ch.try_send(snap_int(3), false).expect_err("send on closed");
    assert_eq!(err, ChannelOpError::SendOnClosed);
    assert_eq!(err.kind(), "channel");
    assert_eq!(err.message(), "send on closed channel");
    assert_eq!(
        err.to_value(),
        Value::error("channel", "send on closed channel")
    );
    assert_eq!(err.to_host_error().kind(), "channel");
    assert_eq!(err.to_host_error().message(), "send on closed channel");
}

#[test]
fn close_wakes_all_waiting_receivers_closed_empty() {
    let ch = chan(1, 0);
    let r1 = waiting_receive(&ch);
    let r2 = waiting_receive(&ch);
    assert!(ch.close());
    for token in [&r1, &r2] {
        match token.take_completion() {
            Some(WaitOutcome::ClosedEmpty { endpoint_index: 0 }) => {}
            other => panic!("expected ClosedEmpty, got {other:?}"),
        }
    }
    assert_eq!(ch.waiting_receiver_count(), 0);

    // FIFO servicing before close: a sender matches the head receiver.
    let ch = chan(2, 0);
    let r1 = waiting_receive(&ch);
    let r2 = waiting_receive(&ch);
    match ch.try_send(snap_int(9), false).expect("send") {
        TrySend::Committed => {}
        _ => panic!("handoff commits"),
    }
    match r1.take_completion() {
        Some(WaitOutcome::Received { snapshot, .. }) => {
            assert_eq!(materialize(&snapshot), Value::int(9));
        }
        other => panic!("head receiver is serviced first, got {other:?}"),
    }
    assert!(!r2.is_completed(), "second receiver still waits");
    assert!(matches!(r2.cancel(), UnregisterOutcome::Removed));
}

#[test]
fn close_with_full_buffer_fails_waiting_sender_and_still_drains() {
    let ch = chan(1, 1);
    ch.try_send(snap_int(1), false).expect("buffered");
    let sender = waiting_send(&ch, snap_int(2));
    assert!(ch.close());
    match sender.take_completion() {
        Some(outcome) => {
            assert_eq!(outcome.channel_error(), Some(ChannelOpError::SendOnClosed));
            assert_eq!(outcome.endpoint_index(), Some(0));
        }
        None => panic!("waiting sender must complete on close"),
    }
    assert_eq!(ch.waiting_sender_count(), 0);
    assert_eq!(received_value(&ch), Value::int(1));
    assert!(matches!(ch.try_receive(false), Ok(TryReceive::ClosedEmpty)));
}

#[test]
fn cancellation_before_commit_consumes_and_enqueues_nothing() {
    let ch = chan(1, 1);
    ch.try_send(snap_int(1), false).expect("buffered");

    // Receive-cancel with a buffered message: message not consumed.
    let err = ch.try_receive(true).expect_err("cancelled receive");
    assert_eq!(err, ChannelOpError::Cancelled);
    assert_eq!(err.kind(), "cancelled");
    assert_eq!(err.message(), "task cancelled");
    assert_eq!(err.to_value(), Value::error("cancelled", "task cancelled"));
    assert_eq!(received_value(&ch), Value::int(1));

    // Send-cancel on an open channel with space: nothing enqueued.
    let err = ch.try_send(snap_int(2), true).expect_err("cancelled send");
    assert_eq!(err, ChannelOpError::Cancelled);
    assert_eq!(ch.queued_count(), 0);
    assert!(matches!(ch.try_receive(false), Ok(TryReceive::Waiting(_))));
}

#[test]
fn cancelling_waiting_sender_drops_snapshot_without_reordering() {
    let ch = chan(1, 1);
    ch.try_send(snap_int(1), false).expect("buffered");
    let cancelled_sender = waiting_send(&ch, snap_int(2));
    let surviving_sender = waiting_send(&ch, snap_int(3));
    assert_eq!(ch.waiting_sender_count(), 2);

    assert!(matches!(
        cancelled_sender.cancel(),
        UnregisterOutcome::Removed
    ));
    match cancelled_sender.take_completion() {
        Some(WaitOutcome::Cancelled) => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(ch.waiting_sender_count(), 1);

    assert_eq!(received_value(&ch), Value::int(1));
    assert_sent(&surviving_sender, 0);
    assert_eq!(
        received_value(&ch),
        Value::int(3),
        "cancelled sender's message never appears"
    );
}

#[test]
fn cancelling_waiting_receiver_loses_no_message() {
    let ch = chan(1, 0);
    let first = waiting_receive(&ch);
    let second = waiting_receive(&ch);
    assert!(matches!(
        unregister_wait(&first),
        UnregisterOutcome::Removed
    ));
    assert_eq!(ch.waiting_receiver_count(), 1);

    match ch.try_send(snap_int(5), false).expect("send") {
        TrySend::Committed => {}
        _ => panic!("send commits to surviving receiver"),
    }
    match second.take_completion() {
        Some(WaitOutcome::Received { snapshot, .. }) => {
            assert_eq!(materialize(&snapshot), Value::int(5));
        }
        other => panic!("expected Received on second receiver, got {other:?}"),
    }
    assert!(matches!(
        first.take_completion(),
        Some(WaitOutcome::Cancelled)
    ));
}

#[test]
fn committed_send_is_not_retroactively_cancelled() {
    let ch = chan(1, 0);
    let sender = waiting_send(&ch, snap_int(11));
    assert_eq!(received_value(&ch), Value::int(11));
    // Cancellation arrives after commit: outcome stays Sent.
    match sender.cancel() {
        UnregisterOutcome::AlreadyCompleted(WaitOutcome::Sent { endpoint_index: 0 }) => {}
        UnregisterOutcome::AlreadyCompleted(other) => panic!("expected Sent, got {other:?}"),
        UnregisterOutcome::Removed => panic!("committed send must not be removed"),
    }
}

#[test]
fn cancelled_waiting_sender_never_delivers_after_cancel() {
    let ch = chan(1, 0);
    let sender = waiting_send(&ch, snap(&Value::str("gone")));
    assert!(matches!(sender.cancel(), UnregisterOutcome::Removed));
    let receiver = waiting_receive(&ch);
    assert_eq!(ch.waiting_sender_count(), 0);
    assert_eq!(ch.waiting_receiver_count(), 1);
    assert!(matches!(receiver.cancel(), UnregisterOutcome::Removed));
}

#[test]
fn multi_wait_immediate_winner_leaves_losers_unregistered() {
    let a = chan(1, 0);
    let b = chan(2, 1);
    b.try_send(snap_int(20), false).expect("buffered on b");
    let registration = register_wait(
        vec![WaitEndpoint::receive(&a), WaitEndpoint::receive(&b)],
        false,
    )
    .expect("register");
    match registration {
        WaitRegistration::Completed(WaitOutcome::Received {
            endpoint_index: 1,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(20));
        }
        other => panic!("expected Received(1), got {other:?}"),
    }
    // Loser endpoint A was never registered: a later send waits.
    assert_eq!(a.waiting_receiver_count(), 0);
    let sender = waiting_send(&a, snap_int(21));
    assert_eq!(received_value(&a), Value::int(21));
    assert_sent(&sender, 0);
}

#[test]
fn multi_wait_send_winner_drops_losing_snapshot() {
    let a = chan(1, 1); // has buffer space
    let b = chan(2, 0); // rendezvous, no receiver: would wait
    let registration = register_wait(
        vec![
            WaitEndpoint::send(&b, snap_int(100)),
            WaitEndpoint::send(&a, snap_int(200)),
        ],
        false,
    )
    .expect("register");
    match registration {
        WaitRegistration::Completed(WaitOutcome::Sent { endpoint_index: 1 }) => {}
        other => panic!("expected Sent(1), got {other:?}"),
    }
    assert_eq!(b.waiting_sender_count(), 0);
    assert_eq!(received_value(&a), Value::int(200));
    // The losing snapshot (100) was dropped, never delivered anywhere.
    assert!(matches!(b.try_receive(false), Ok(TryReceive::Waiting(_))));
}

#[test]
fn multi_wait_waiting_token_completes_once_and_cleans_losers() {
    let a = chan(1, 0);
    let b = chan(2, 0);
    let registration = register_wait(
        vec![WaitEndpoint::receive(&a), WaitEndpoint::receive(&b)],
        false,
    )
    .expect("register");
    let token = match registration {
        WaitRegistration::Waiting(token) => token,
        other => panic!("expected Waiting, got {other:?}"),
    };
    assert_eq!(a.waiting_receiver_count(), 1);
    assert_eq!(b.waiting_receiver_count(), 1);
    assert_eq!(a.external_ref_count(), 2);
    assert_eq!(b.external_ref_count(), 2);

    // Sender on B wins the race atomically; A's entry is removed.
    match b.try_send(snap_int(33), false).expect("send b") {
        TrySend::Committed => {}
        _ => panic!("direct handoff commits"),
    }
    match token.take_completion() {
        Some(WaitOutcome::Received {
            endpoint_index: 1,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(33));
        }
        other => panic!("expected Received(1), got {other:?}"),
    }
    assert_eq!(a.waiting_receiver_count(), 0, "losing waiter removed");
    assert_eq!(b.waiting_receiver_count(), 0);
    assert_eq!(a.external_ref_count(), 1);
    assert_eq!(b.external_ref_count(), 1);
    // A send to A now waits (the loser consumed nothing).
    let sender = waiting_send(&a, snap_int(34));
    assert_eq!(received_value(&a), Value::int(34));
    assert_sent(&sender, 0);
}

#[test]
fn multi_wait_cancel_removes_every_endpoint() {
    let a = chan(1, 0);
    let b = chan(2, 0);
    let token = match register_wait(
        vec![
            WaitEndpoint::receive(&a),
            WaitEndpoint::send(&b, snap_int(1)),
        ],
        false,
    )
    .expect("register")
    {
        WaitRegistration::Waiting(token) => token,
        other => panic!("expected Waiting, got {other:?}"),
    };
    assert!(matches!(token.cancel(), UnregisterOutcome::Removed));
    assert_eq!(a.waiting_receiver_count(), 0);
    assert_eq!(b.waiting_sender_count(), 0);
    assert_eq!(a.external_ref_count(), 1);
    assert_eq!(b.external_ref_count(), 1);
}

#[test]
fn multi_wait_cancelled_flag_registers_nothing() {
    let a = chan(1, 1);
    let err =
        register_wait(vec![WaitEndpoint::send(&a, snap_int(1))], true).expect_err("cancelled flag");
    assert_eq!(err, ChannelOpError::Cancelled);
    assert_eq!(a.queued_count(), 0);
    assert_eq!(a.waiting_sender_count(), 0);

    // Hook form consults the hook before registering.
    let blocked = register_wait_cancellable(vec![WaitEndpoint::receive(&a)], &|| true)
        .expect_err("hook reports cancellation");
    assert_eq!(blocked, ChannelOpError::Cancelled);
    assert_eq!(a.waiting_receiver_count(), 0);
    let waiting =
        register_wait_cancellable(vec![WaitEndpoint::receive(&a)], &|| false).expect("hook allows");
    assert!(waiting.is_waiting());
    assert!(matches!(
        waiting.token().expect("token").cancel(),
        UnregisterOutcome::Removed
    ));
}

#[test]
fn multi_wait_closed_send_ignored_while_live_endpoint_waits() {
    let closed = chan(1, 0);
    assert!(closed.close());
    let open = chan(2, 0);
    let registration = register_wait(
        vec![
            WaitEndpoint::send(&closed, snap_int(1)),
            WaitEndpoint::receive(&open),
        ],
        false,
    )
    .expect("register");
    let token = match registration {
        WaitRegistration::Waiting(token) => token,
        other => panic!("expected Waiting on the live endpoint, got {other:?}"),
    };
    assert_eq!(closed.waiting_sender_count(), 0);
    closed
        .try_send(snap_int(2), false)
        .expect_err("closed send still errors alone");
    match open.try_send(snap_int(3), false).expect("send open") {
        TrySend::Committed => {}
        _ => panic!("handoff"),
    }
    match token.take_completion() {
        Some(WaitOutcome::Received {
            endpoint_index: 1,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(3));
        }
        other => panic!("expected Received(1), got {other:?}"),
    }
}

#[test]
fn multi_wait_all_closed_sends_complete_with_closed_error() {
    let ch = chan(1, 0);
    assert!(ch.close());
    match register_wait(vec![WaitEndpoint::send(&ch, snap_int(1))], false).expect("register") {
        WaitRegistration::Completed(outcome) => {
            assert_eq!(outcome.channel_error(), Some(ChannelOpError::SendOnClosed));
            assert_eq!(outcome.endpoint_index(), Some(0));
        }
        other => panic!("expected Completed SendClosed, got {other:?}"),
    }
    // Closed-and-drained receive completes closed-empty immediately.
    match register_wait(vec![WaitEndpoint::receive(&ch)], false).expect("register") {
        WaitRegistration::Completed(WaitOutcome::ClosedEmpty { endpoint_index: 0 }) => {}
        other => panic!("expected ClosedEmpty, got {other:?}"),
    }
    // Empty waits are rejected.
    assert_eq!(
        register_wait(vec![], false).err(),
        Some(ChannelOpError::EmptyWait)
    );
}

#[test]
fn multi_wait_never_matches_its_own_send_to_its_own_receive() {
    let ch = chan(1, 0);
    let target = chan(9, 0);
    let self_value = Value::list(vec![Value::channel_with_shared(target.clone())]);
    let token = match register_wait(
        vec![
            WaitEndpoint::send(&ch, snap(&self_value)),
            WaitEndpoint::receive(&ch),
        ],
        false,
    )
    .expect("register")
    {
        WaitRegistration::Waiting(token) => token,
        other => panic!("expected Waiting (no self-match), got {other:?}"),
    };
    assert_eq!(ch.waiting_sender_count(), 1);
    assert_eq!(ch.waiting_receiver_count(), 1);
    assert_eq!(
        target.internal_ref_count(),
        1,
        "waiting snapshot holds its edge"
    );

    // An external sender completes the token through its receive
    // endpoint; the losing send snapshot is dropped, never delivered.
    match ch.try_send(snap_int(77), false).expect("external send") {
        TrySend::Committed => {}
        _ => panic!("external handoff commits"),
    }
    match token.take_completion() {
        Some(WaitOutcome::Received {
            endpoint_index: 1,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(77));
        }
        other => panic!("expected Received(1) external value, got {other:?}"),
    }
    assert_eq!(ch.waiting_sender_count(), 0);
    assert_eq!(ch.waiting_receiver_count(), 0);
    assert_eq!(
        target.internal_ref_count(),
        0,
        "losing snapshot edge released"
    );
    assert_eq!(ch.external_ref_count(), 1);
    // The self-sent list was not delivered to anyone.
    assert!(matches!(ch.try_receive(false), Ok(TryReceive::Waiting(_))));
}

#[test]
fn received_snapshots_materialize_independent_cells() {
    let ch = chan(1, 1);
    let source_cell = Value::cell(Value::int(7));
    let source = Value::list(vec![
        source_cell.clone(),
        source_cell.clone(),
        Value::int(1),
    ]);
    ch.try_send(snap(&source), false).expect("send");
    let snapshot = match ch.try_receive(false).expect("receive") {
        TryReceive::Received(snapshot) => snapshot,
        _ => panic!("expected immediate message"),
    };
    let dest = materialize(&snapshot);
    let items = dest.list_items().expect("dest list").clone();
    // Internal identity preserved within the materialization...
    assert!(Rc::ptr_eq(&cell_rc(&items[0]), &cell_rc(&items[1])));
    // ...but the cell is an independent copy, not the source cell.
    assert!(!Rc::ptr_eq(&cell_rc(&items[0]), &cell_rc(&source_cell)));
    cell_rc(&items[0]).set(Value::int(99));
    assert_eq!(
        cell_rc(&source_cell).get(),
        Value::int(7),
        "source cell untouched"
    );
    assert_eq!(
        cell_rc(&items[1]).get(),
        Value::int(99),
        "dest aliases share the copied cell"
    );
}

#[test]
fn channel_aliases_share_one_state_machine() {
    let value = Value::channel_with_capacity(9, 1);
    let shared_a = value.as_channel_shared().expect("shared a");
    let rematerialized = Value::channel_with_shared(shared_a.clone());
    assert_eq!(value, rematerialized);
    let val_b = ChannelVal::from_shared(shared_a.clone());
    assert!(val_b.same_channel(&ChannelVal::from_shared(shared_a.clone())));

    // Send through one alias's core, receive through another's.
    shared_a.try_send(snap_int(4), false).expect("send via a");
    let via_b = val_b.shared().clone();
    assert_eq!(received_value(&via_b), Value::int(4));
    assert_eq!(shared_a.internal_ref_count(), 0);
}

#[test]
fn snapshot_edges_convert_on_delivery_and_release_on_drop() {
    let target = chan(9, 0);
    let a = chan(1, 1);
    let held = Value::list(vec![Value::channel_with_shared(target.clone())]);
    let snapshot = snap(&held);

    // Manual edge hooks (what queue delivery/drop drive internally).
    register_snapshot_internal_edges(&snapshot);
    assert_eq!(target.internal_ref_count(), 1);
    release_snapshot_internal_edges(&snapshot);
    assert_eq!(target.internal_ref_count(), 0);
    register_snapshot_internal_edges(&snapshot);
    materialize_snapshot_internal_edges(&snapshot);
    assert_eq!(target.internal_ref_count(), 0);
    assert_eq!(
        target.external_ref_count(),
        2,
        "delivery converts internal to external"
    );

    // Enqueue into a buffer creates the edge; delivery releases it.
    let target2 = chan(10, 0);
    let held2 = Value::list(vec![Value::channel_with_shared(target2.clone())]);
    a.try_send(snap(&held2), false).expect("buffered send");
    assert_eq!(target2.internal_ref_count(), 1);
    let targets = a.internal_channel_handles();
    assert_eq!(targets.len(), 1);
    assert!(Arc::ptr_eq(&targets[0], &target2));
    let _received = match a.try_receive(false).expect("receive") {
        TryReceive::Received(snapshot) => snapshot,
        _ => panic!("expected message"),
    };
    assert_eq!(target2.internal_ref_count(), 0);
    assert_eq!(target2.external_ref_count(), 2);
}

#[test]
fn waiting_and_closed_snapshots_release_internal_edges() {
    let target = chan(9, 0);
    let held = Value::list(vec![Value::channel_with_shared(target.clone())]);

    // Waiting sender cancelled: edge released with the snapshot.
    let rendezvous = chan(1, 0);
    let sender = waiting_send(&rendezvous, snap(&held));
    assert_eq!(target.internal_ref_count(), 1);
    assert!(matches!(sender.cancel(), UnregisterOutcome::Removed));
    assert_eq!(target.internal_ref_count(), 0);

    // Waiting sender failed by close: edge released.
    let sender = waiting_send(&rendezvous, snap(&held));
    assert_eq!(target.internal_ref_count(), 1);
    assert!(rendezvous.close());
    assert_eq!(target.internal_ref_count(), 0);
    match sender.take_completion() {
        Some(outcome) => assert_eq!(outcome.channel_error(), Some(ChannelOpError::SendOnClosed)),
        None => panic!("closed waiting sender completes"),
    }
}

#[test]
fn external_ref_release_signals_zero() {
    let ch = chan(1, 0);
    assert_eq!(ch.add_external_ref(), 2);
    let first = ch.release_external_ref();
    assert_eq!(first.remaining, 1);
    assert!(!first.reached_zero);
    let second = ch.release_external_ref();
    assert_eq!(second.remaining, 0);
    assert!(second.reached_zero);
    // Saturating: releasing past zero never underflows.
    assert_eq!(ch.release_external_ref().remaining, 0);
}

#[test]
fn graph_marks_through_internal_edges_and_sweeps_unreachable() {
    let graph = ChannelGraph::new();
    let a = chan(1, 1);
    let b = chan(2, 1);
    assert!(graph.register(&a));
    assert!(!graph.register(&a), "re-registering is reported");
    assert!(graph.register(&b));

    // A holds a buffered snapshot referencing B; B is only reachable
    // through A once B's own external reference is released.
    let held_b = Value::list(vec![Value::channel_with_shared(b.clone())]);
    a.try_send(snap(&held_b), false).expect("a buffers b");
    assert!(b.release_external_ref().reached_zero);
    assert!(
        graph.is_reachable(&b),
        "reachable through a's queued snapshot"
    );
    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 0, "nothing unreachable yet");
    assert!(!b.is_swept());
    assert_eq!(a.queued_count(), 1);

    // Dropping A's last external reference makes the pair unreachable.
    assert!(a.release_external_ref().reached_zero);
    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 2);
    assert_eq!(report.buffered_dropped, 1);
    assert_eq!(report.internal_edges_released, 1);
    assert!(a.is_swept());
    assert!(b.is_swept());
    assert_eq!(a.queued_count(), 0);
    assert_eq!(b.internal_ref_count(), 0);
    assert_eq!(graph.registered_count(), 0);
}

#[test]
fn graph_sweep_breaks_unreachable_channel_cycles() {
    let graph = ChannelGraph::new();
    let a = chan(1, 1);
    let b = chan(2, 1);
    graph.register(&a);
    graph.register(&b);
    // Cross-cycle: a's queue holds b, b's queue holds a.
    a.try_send(snap(&Value::channel_with_shared(b.clone())), false)
        .expect("a<-b");
    b.try_send(snap(&Value::channel_with_shared(a.clone())), false)
        .expect("b<-a");
    assert_eq!(a.internal_ref_count(), 1);
    assert_eq!(b.internal_ref_count(), 1);

    assert!(a.release_external_ref().reached_zero);
    assert!(b.release_external_ref().reached_zero);
    let weak_a = Arc::downgrade(&a);
    let weak_b = Arc::downgrade(&b);
    let report = graph.collect();
    assert_eq!(report.channels_swept, 2);
    assert_eq!(report.buffered_dropped, 2);
    assert_eq!(report.internal_edges_released, 2);
    assert_eq!(a.internal_ref_count(), 0);
    assert_eq!(b.internal_ref_count(), 0);

    drop(a);
    drop(b);
    assert!(
        weak_a.upgrade().is_none(),
        "swept cycle must not leak strong refs"
    );
    assert!(weak_b.upgrade().is_none());
}

#[test]
fn waiting_channel_is_never_swept_and_closed_buffered_stays_alive() {
    let graph = ChannelGraph::new();

    // A live waiter holds an external reference, so the channel marks.
    let waiting = chan(1, 0);
    graph.register(&waiting);
    let receiver = waiting_receive(&waiting);
    assert!(
        waiting.release_external_ref().reached_zero == false,
        "waiter still holds one"
    );
    assert_eq!(waiting.external_ref_count(), 1);
    assert_eq!(graph.sweep_unreachable().channels_swept, 0);
    assert!(matches!(receiver.cancel(), UnregisterOutcome::Removed));
    assert_eq!(waiting.external_ref_count(), 0);
    assert_eq!(graph.sweep_unreachable().channels_swept, 1);
    assert!(waiting.is_swept());

    // Closed with a buffered message: alive while externally referenced.
    let closed = chan(2, 1);
    graph.register(&closed);
    closed.try_send(snap_int(1), false).expect("buffered");
    assert!(closed.close());
    assert_eq!(graph.sweep_unreachable().channels_swept, 0);
    assert_eq!(closed.queued_count(), 1);
    assert!(closed.release_external_ref().reached_zero);
    let report = graph.sweep_unreachable();
    assert_eq!(report.channels_swept, 1);
    assert_eq!(report.buffered_dropped, 1);
    assert_eq!(closed.queued_count(), 0);
}

#[test]
fn sweep_clears_queued_and_waiting_deterministically() {
    let ch = chan(1, 1);
    ch.try_send(snap_int(1), false).expect("buffered");
    let sender = waiting_send(&ch, snap_int(2));
    let report = ch.sweep();
    assert_eq!(report.buffered_dropped, 1);
    assert_eq!(report.waiting_senders_dropped, 1);
    assert_eq!(ch.queued_count(), 0);
    assert_eq!(ch.waiting_sender_count(), 0);
    match sender.take_completion() {
        Some(outcome) => assert_eq!(outcome.channel_error(), Some(ChannelOpError::SendOnClosed)),
        None => panic!("swept sender completes closed"),
    }
    // Second sweep is a no-op report; operations observe swept/closed.
    assert_eq!(ch.sweep().buffered_dropped, 0);
    assert_eq!(
        ch.try_send(snap_int(3), false).expect_err("swept send"),
        ChannelOpError::SendOnClosed
    );
    assert!(matches!(ch.try_receive(false), Ok(TryReceive::ClosedEmpty)));
    let snapshot = ch.graph_snapshot();
    assert!(snapshot.swept && snapshot.closed);
    assert_eq!(snapshot.capacity, 1);
}

#[test]
fn blocking_rendezvous_handoff_between_threads() {
    let ch = chan(1, 0);
    let sender_ch = ch.clone();
    let handle = std::thread::spawn(move || {
        sender_ch.send_blocking(snap_int(5)).expect("blocking send");
    });
    let received = ch
        .receive_blocking()
        .expect("blocking receive")
        .expect("message");
    assert_eq!(materialize(&received), Value::int(5));
    handle.join().expect("sender thread");
}

#[test]
fn concurrent_multi_wait_registration_opposite_orders_no_deadlock() {
    let a = chan(1, 0);
    let b = chan(2, 0);
    let (tx, rx) = mpsc::channel::<WaitToken>();
    let mut handles = Vec::new();
    for thread_index in 0..8 {
        let a = a.clone();
        let b = b.clone();
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            for round in 0..25 {
                let endpoints = if (thread_index + round) % 2 == 0 {
                    vec![WaitEndpoint::receive(&a), WaitEndpoint::receive(&b)]
                } else {
                    vec![WaitEndpoint::receive(&b), WaitEndpoint::receive(&a)]
                };
                match register_wait(endpoints, false).expect("register") {
                    WaitRegistration::Waiting(token) => {
                        tx.send(token).expect("report token");
                    }
                    other => panic!("empty rendezvous channels must wait, got {other:?}"),
                }
            }
        }));
    }
    drop(tx);
    let mut tokens = Vec::new();
    while let Ok(token) = rx.recv() {
        tokens.push(token);
    }
    for handle in handles {
        handle.join().expect("registration thread");
    }
    assert_eq!(tokens.len(), 200);
    assert_eq!(a.waiting_receiver_count(), 200);
    assert_eq!(b.waiting_receiver_count(), 200);
    for token in &tokens {
        assert!(matches!(token.cancel(), UnregisterOutcome::Removed));
    }
    assert_eq!(a.waiting_receiver_count(), 0);
    assert_eq!(b.waiting_receiver_count(), 0);
    assert_eq!(a.external_ref_count(), 1);
    assert_eq!(b.external_ref_count(), 1);
}

#[test]
fn multi_thread_bounded_stress_no_loss_or_duplication() {
    let ch = chan(1, 4);
    const PRODUCERS: i64 = 4;
    const PER_PRODUCER: i64 = 50;
    const TOTAL: usize = (PRODUCERS * PER_PRODUCER) as usize;

    let collected: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let consumed = Arc::new(AtomicUsize::new(0));
    let mut consumers = Vec::new();
    for _ in 0..3 {
        let ch = ch.clone();
        let collected = collected.clone();
        let consumed = consumed.clone();
        consumers.push(std::thread::spawn(move || {
            loop {
                if consumed.load(Ordering::SeqCst) >= TOTAL {
                    break;
                }
                match ch.receive_blocking().expect("blocking receive") {
                    Some(snapshot) => {
                        let value = materialize(&snapshot);
                        let n = value.as_i64().expect("int message");
                        collected.lock().expect("collect lock").push(n);
                        consumed.fetch_add(1, Ordering::SeqCst);
                    }
                    None => break, // closed and drained
                }
            }
        }));
    }

    let mut producers = Vec::new();
    for producer in 0..PRODUCERS {
        let ch = ch.clone();
        producers.push(std::thread::spawn(move || {
            for i in 0..PER_PRODUCER {
                ch.send_blocking(snap_int(producer * 1000 + i))
                    .expect("blocking send");
            }
        }));
    }
    for handle in producers {
        handle.join().expect("producer thread");
    }
    assert!(ch.close());
    for handle in consumers {
        handle.join().expect("consumer thread");
    }

    let mut got = collected.lock().expect("collect lock").clone();
    got.sort_unstable();
    let mut expected: Vec<i64> = Vec::new();
    for producer in 0..PRODUCERS {
        for i in 0..PER_PRODUCER {
            expected.push(producer * 1000 + i);
        }
    }
    expected.sort_unstable();
    assert_eq!(
        got, expected,
        "every committed message delivered exactly once"
    );
}

#[test]
fn waker_is_woken_on_completion() {
    struct CountingWaker(Arc<AtomicUsize>);
    impl std::task::Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = std::task::Waker::from(Arc::new(CountingWaker(wakes.clone())));
    let ch = chan(1, 0);
    let token = waiting_receive(&ch);
    token.set_waker(&waker);
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    ch.try_send(snap_int(1), false).expect("send");
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "completion wakes the registered waker"
    );
    assert!(token.is_completed());
}

#[test]
fn direct_rendezvous_delivery_preserves_other_snapshots_internal_edge() {
    let target = chan(9, 0);
    let a = chan(1, 1);
    let held = Value::list(vec![Value::channel_with_shared(target.clone())]);
    // Another queued snapshot already accounts for target.internal == 1.
    a.try_send(snap(&held), false).expect("buffered on a");
    assert_eq!(target.internal_ref_count(), 1);
    let external_before = target.external_ref_count();

    // Direct rendezvous handoff of a snapshot containing the same
    // target: register-then-convert nets internal unchanged and
    // external +1 (it must not steal a's queued edge).
    let b = chan(2, 0);
    let receiver = waiting_receive(&b);
    match b.try_send(snap(&held), false).expect("direct send") {
        TrySend::Committed => {}
        _ => panic!("rendezvous handoff commits"),
    }
    match receiver.take_completion() {
        Some(WaitOutcome::Received { snapshot, .. }) => {
            assert_eq!(materialize(&snapshot), held);
        }
        other => panic!("expected Received, got {other:?}"),
    }
    assert_eq!(
        target.internal_ref_count(),
        1,
        "a's queued edge still accounted"
    );
    assert_eq!(target.external_ref_count(), external_before + 1);

    // Draining a's queued snapshot converts its edge normally.
    assert_eq!(received_value(&a), held);
    assert_eq!(target.internal_ref_count(), 0);
    assert_eq!(target.external_ref_count(), external_before + 2);
}

#[test]
fn committable_beats_terminal_closed_empty_regardless_of_order() {
    // Pinned precedence: phase-1 committable outcomes beat phase-2
    // terminal closed-empty even when the terminal endpoint is first.
    let closed = chan(1, 0);
    assert!(closed.close());
    let open = chan(2, 1);
    open.try_send(snap_int(20), false).expect("buffered");
    match register_wait(
        vec![WaitEndpoint::receive(&closed), WaitEndpoint::receive(&open)],
        false,
    )
    .expect("register")
    {
        WaitRegistration::Completed(WaitOutcome::Received {
            endpoint_index: 1,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(20));
        }
        other => panic!("expected Received(1) to beat terminal, got {other:?}"),
    }

    let closed = chan(3, 0);
    assert!(closed.close());
    let open = chan(4, 1);
    open.try_send(snap_int(21), false).expect("buffered");
    match register_wait(
        vec![WaitEndpoint::receive(&open), WaitEndpoint::receive(&closed)],
        false,
    )
    .expect("register")
    {
        WaitRegistration::Completed(WaitOutcome::Received {
            endpoint_index: 0,
            snapshot,
        }) => {
            assert_eq!(materialize(&snapshot), Value::int(21));
        }
        other => panic!("expected Received(0), got {other:?}"),
    }
}

#[test]
fn dropping_pending_token_cancels_wait() {
    let ch = chan(1, 0);
    let receiver = waiting_receive(&ch);
    assert_eq!(ch.waiting_receiver_count(), 1);
    drop(receiver);
    assert_eq!(
        ch.waiting_receiver_count(),
        0,
        "dropped receiver token removes its entry"
    );
    assert_eq!(ch.external_ref_count(), 1);

    let sender = waiting_send(&ch, snap_int(3));
    assert_eq!(ch.waiting_sender_count(), 1);
    drop(sender);
    assert_eq!(
        ch.waiting_sender_count(),
        0,
        "dropped sender token drops its snapshot"
    );
    assert_eq!(ch.external_ref_count(), 1);

    // Neither zombie entry consumes or delivers anything.
    let live_receiver = waiting_receive(&ch);
    match ch.try_send(snap_int(4), false).expect("send") {
        TrySend::Committed => {}
        _ => panic!("handoff to live receiver"),
    }
    match live_receiver.take_completion() {
        Some(WaitOutcome::Received { snapshot, .. }) => {
            assert_eq!(
                materialize(&snapshot),
                Value::int(4),
                "dropped sender's 3 never delivered"
            );
        }
        other => panic!("expected Received(4), got {other:?}"),
    }
}

#[test]
fn graph_sweep_never_sweeps_a_registering_waiter() {
    for round in 0..40u64 {
        let graph = ChannelGraph::new();
        let ch = chan(round, 0);
        graph.register(&ch);
        assert!(ch.release_external_ref().reached_zero);
        let barrier = Arc::new(Barrier::new(2));
        let thread_ch = ch.clone();
        let thread_barrier = barrier.clone();
        let handle = std::thread::spawn(move || {
            thread_barrier.wait();
            thread_ch.try_receive(false)
        });
        barrier.wait();
        let _report = graph.sweep_unreachable();
        match handle.join().expect("waiter thread") {
            Ok(TryReceive::Waiting(token)) => {
                assert!(
                    !ch.is_swept(),
                    "round {round}: live waiter channel was swept"
                );
                assert!(matches!(token.cancel(), UnregisterOutcome::Removed));
                assert!(!ch.is_swept());
            }
            Ok(TryReceive::ClosedEmpty) => {
                assert!(ch.is_swept(), "round {round}: closed-empty without sweep");
            }
            Ok(TryReceive::Received(_)) => panic!("round {round}: no sends in this race"),
            Err(e) => panic!("round {round}: unexpected error {e:?}"),
        }
    }
}

#[test]
fn graph_sweep_never_sweeps_a_delivering_snapshots_target() {
    for round in 0..40u64 {
        let graph = ChannelGraph::new();
        let a = chan(round * 2 + 1, 1);
        let target = chan(round * 2 + 2, 0);
        graph.register(&a);
        graph.register(&target);
        let held = Value::list(vec![Value::channel_with_shared(target.clone())]);
        a.try_send(snap(&held), false).expect("buffered");
        assert!(a.release_external_ref().reached_zero);
        assert!(target.release_external_ref().reached_zero);
        let barrier = Arc::new(Barrier::new(2));
        let thread_a = a.clone();
        let thread_barrier = barrier.clone();
        let handle = std::thread::spawn(move || {
            thread_barrier.wait();
            match thread_a.try_receive(false).expect("receive registers") {
                // Snapshots cross threads; Values (Rc) do not, so the
                // receiver thread returns the snapshot itself.
                TryReceive::Received(snapshot) => Some(snapshot),
                TryReceive::ClosedEmpty => None,
                TryReceive::Waiting(_) => panic!("queued or swept channel must not wait"),
            }
        });
        barrier.wait();
        let _report = graph.sweep_unreachable();
        match handle.join().expect("receiver thread") {
            Some(snapshot) => {
                let value = materialize(&snapshot);
                assert_eq!(value, held, "round {round}");
                assert!(
                    !target.is_swept(),
                    "round {round}: swept target whose snapshot was delivered"
                );
                assert!(
                    target.external_ref_count() >= 1,
                    "round {round}: delivery conversion lost"
                );
            }
            None => {
                assert!(a.is_swept(), "round {round}: closed-empty without sweep");
                assert!(
                    target.is_swept(),
                    "round {round}: lock-all sweep consistency"
                );
            }
        }
    }
}

#[test]
fn live_source_concurrent_enqueue_never_sweeps_queued_target() {
    for round in 0..40u64 {
        let graph = ChannelGraph::new();
        let live = chan(round * 2 + 1, 1);
        let target = chan(round * 2 + 2, 0);
        graph.register(&live);
        graph.register(&target);
        let held = Value::list(vec![Value::channel_with_shared(target.clone())]);
        let snapshot = snap(&held);
        assert!(target.release_external_ref().reached_zero);
        // Sender hot-spins on a release flag (already scheduled on
        // its core); releasing it and sweeping concurrently means
        // the entry in-flight claim lands while the sweep is still
        // marking/checking — the exact race the claim exists for.
        let go = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_live = live.clone();
        let thread_go = go.clone();
        let thread_ready = ready.clone();
        let handle = std::thread::spawn(move || {
            thread_ready.store(true, Ordering::Relaxed);
            while !thread_go.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            match thread_live.try_send(snapshot, false).expect("live enqueue") {
                TrySend::Committed => {}
                other => panic!("bounded live enqueue must commit, got {other:?}"),
            }
        });
        // Wait until the sender is hot-spinning, then release it and
        // sweep concurrently: its entry claim lands while the sweep
        // is still in its mark phase.
        while !ready.load(Ordering::Relaxed) {
            std::hint::spin_loop();
        }
        go.store(true, Ordering::Relaxed);
        // Deterministic barrier on the observable enqueue point:
        // wait until the snapshot is queued in the live source (its
        // deferred register apply may still be in flight), then sweep
        // concurrently with that apply.
        while live.queued_count() == 0 {
            std::hint::spin_loop();
        }
        let _report = graph.sweep_unreachable();
        handle.join().expect("enqueue thread");
        assert_eq!(
            live.queued_count(),
            1,
            "round {round}: snapshot queued in live source"
        );
        assert!(
            !target.is_swept(),
            "round {round}: target swept while its snapshot is queued in a live channel"
        );
        assert!(graph.is_reachable(&target), "round {round}");
        assert_eq!(received_value(&live), held);
    }
}

#[test]
fn token_clone_drop_only_last_owner_cancels() {
    let ch = chan(1, 0);
    let token = waiting_receive(&ch);
    let clone = token.clone();
    drop(token);
    assert_eq!(
        ch.waiting_receiver_count(),
        1,
        "non-last clone drop must not cancel"
    );
    assert!(!clone.is_completed());
    drop(clone);
    assert_eq!(
        ch.waiting_receiver_count(),
        0,
        "last clone drop cancels the wait"
    );
    assert_eq!(ch.external_ref_count(), 1);
}

#[test]
fn cancelled_flag_beats_closed_and_consumes_nothing() {
    // Cancellation is checked before commit/registration (SPEC 6.7):
    // even on a closed channel the caller sees Cancelled, and on an
    // open channel with a queued message nothing is consumed.
    let closed = chan(9101, 1);
    assert!(closed.close());
    let err = closed
        .try_send(snap_int(1), true)
        .expect_err("cancelled send on closed channel");
    assert_eq!(err, ChannelOpError::Cancelled);
    let err = closed
        .try_receive(true)
        .expect_err("cancelled receive on closed channel");
    assert_eq!(err, ChannelOpError::Cancelled);
    assert_eq!(closed.queued_count(), 0);

    let open = chan(9102, 1);
    assert!(matches!(
        open.try_send(snap_int(41), false).expect("commit"),
        TrySend::Committed
    ));
    let err = open
        .try_receive(true)
        .expect_err("cancelled receive must not consume");
    assert_eq!(err, ChannelOpError::Cancelled);
    let err = open
        .try_send(snap_int(42), true)
        .expect_err("cancelled send must not enqueue");
    assert_eq!(err, ChannelOpError::Cancelled);
    assert_eq!(received_value(&open), Value::int(41));
    assert_eq!(open.queued_count(), 0);
}

#[test]
fn peek_preserves_queue_identity_and_internal_edges() {
    // Peek is advisory materialization support only: it must not
    // consume, convert edges, or change counts, and its clone drop
    // must not release the queued snapshot's internal edge.
    let carrier = chan(9201, 1);
    let target = chan(9202, 0);
    let held = Value::channel_with_shared(target.clone());
    assert!(matches!(
        carrier.try_send(snap(&held), false).expect("commit"),
        TrySend::Committed
    ));
    assert_eq!(target.internal_ref_count(), 1, "queued snapshot edge");
    let ext_before = target.external_ref_count();
    let peeked = carrier.peek_receive_snapshot().expect("head message");
    let peek_id = peeked.id();
    assert_eq!(carrier.queued_count(), 1);
    assert_eq!(target.internal_ref_count(), 1, "peek does not convert");
    assert_eq!(target.external_ref_count(), ext_before);
    drop(peeked);
    assert_eq!(carrier.queued_count(), 1);
    assert_eq!(
        target.internal_ref_count(),
        1,
        "peek clone drop releases nothing"
    );

    match carrier.try_receive(false).expect("receive") {
        TryReceive::Received(snapshot) => {
            assert_eq!(snapshot.id(), peek_id, "same snapshot the peek saw");
            assert_eq!(target.internal_ref_count(), 0, "delivery converts the edge");
            assert_eq!(target.external_ref_count(), ext_before + 1);
            let value = materialize(&snapshot);
            let got = value.as_channel_shared().expect("channel value");
            assert!(Arc::ptr_eq(&got, &target));
        }
        other => panic!("expected Received, got {other:?}"),
    }
}

#[test]
fn repeated_close_is_idempotent_at_core() {
    let ch = chan(9301, 0);
    let token = waiting_receive(&ch);
    assert!(ch.close(), "first close transitions");
    assert!(!ch.close(), "repeated close is a no-op");
    assert!(!ch.close(), "repeated close stays a no-op");
    match token.take_completion() {
        Some(WaitOutcome::ClosedEmpty { endpoint_index: 0 }) => {}
        other => panic!("expected ClosedEmpty(0), got {other:?}"),
    }
    let err = ch
        .try_send(snap_int(1), false)
        .expect_err("send after close");
    assert_eq!(err, ChannelOpError::SendOnClosed);
    assert_eq!(err.kind(), "channel");
    assert_eq!(err.message(), "send on closed channel");
    match ch.try_receive(false).expect("closed-empty receive") {
        TryReceive::ClosedEmpty => {}
        _ => panic!("expected ClosedEmpty"),
    }
}
