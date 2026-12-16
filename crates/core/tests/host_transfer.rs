use levitas_core::host::CallbackScope;
use levitas_core::value::map_get;
use levitas_core::{
    Arity, AsyncNativeStart, Callback, DefaultTransferResolver, HostContext, HostDescriptor, HostError, HostType,
    HostValue, NativeResult, SharedHostHandle, TransferPolicy, TransferResolver, TransferSnapshot,
    TransferredHostPayload, Value,
};
use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn assert_send<T: Send>() {}
fn assert_sync<T: Sync>() {}
fn assert_send_sync<T: Send + Sync>() {}

struct NoopCtx {
    id: u64,
}

impl NoopCtx {
    fn new(id: u64) -> Self {
        NoopCtx { id }
    }
}

impl HostContext for NoopCtx {
    fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
        Err(HostError::host("no calls in noop context"))
    }
    fn callback(&mut self, _callee: &Value) -> Callback {
        Callback::scope_owned(Weak::new(), self.id, 0)
    }
    fn invoke(&mut self, callback: &Callback, _args: &[Value]) -> NativeResult {
        callback.check_origin(self.id)?;
        Err(HostError::host("no invocations in noop context"))
    }
    fn interpreter_id(&self) -> u64 {
        self.id
    }
}

fn host_of(value: &Value) -> Rc<HostValue> {
    match value {
        Value::Host(host) => host.clone(),
        other => panic!("expected host, got {}", other.type_name()),
    }
}

fn call_get(value: &Value) -> i64 {
    let host = host_of(value);
    let mut ctx = NoopCtx::new(1);
    host.call_method(&mut ctx, "get", &[])
        .expect("get")
        .as_i64()
        .expect("get int")
}

fn call_set(value: &Value, v: i64) {
    let host = host_of(value);
    let mut ctx = NoopCtx::new(1);
    host.call_method(&mut ctx, "set", &[Value::int(v)]).expect("set");
}

// ---- shared counter -------------------------------------------------------

struct SharedCounter {
    value: Mutex<i64>,
}

fn shared_display(c: &SharedCounter) -> String {
    format!("<sharedcounter {}>", c.value.lock().unwrap())
}
fn shared_get(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.lock().unwrap()))
}
fn shared_inc(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> NativeResult {
    let mut v = c.value.lock().unwrap();
    *v += 1;
    Ok(Value::int(*v))
}
fn shared_set(_ctx: &mut dyn HostContext, c: &SharedCounter, args: &[Value]) -> NativeResult {
    *c.value.lock().unwrap() = args[0].as_i64()?;
    Ok(Value::None)
}
fn shared_drive(ctx: &mut dyn HostContext, c: &SharedCounter, args: &[Value]) -> NativeResult {
    // Reentrancy pattern: copy out, release the lock, then call out.
    let current = *c.value.lock().unwrap();
    ctx.call(&args[0].clone(), &[Value::int(current)])
}
fn shared_value_prop(_ctx: &mut dyn HostContext, c: &SharedCounter) -> NativeResult {
    Ok(Value::int(*c.value.lock().unwrap()))
}
fn shared_close(c: &SharedCounter) -> Result<(), HostError> {
    if *c.value.lock().unwrap() == -1 {
        Err(HostError::io("close failed"))
    } else {
        Ok(())
    }
}

fn shared_counter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedCounter>::new("sharedcounter")
        .shared()
        .display(shared_display)
        .read_only_method("get", Arity::Exact(0), shared_get)
        .mutating_method("inc", Arity::Exact(0), shared_inc)
        .mutating_method("set", Arity::Exact(1), shared_set)
        .read_only_method("drive", Arity::Exact(1), shared_drive)
        .property("value", shared_value_prop)
        .close(shared_close)
        .build()
}

fn shared_counter_arc(v: i64) -> Arc<SharedCounter> {
    Arc::new(SharedCounter { value: Mutex::new(v) })
}

fn shared_counter_value(v: i64) -> Result<Value, HostError> {
    shared_counter_descriptor()?.wrap_shared_arc(shared_counter_arc(v))
}

// ---- shared value-equality box --------------------------------------------

struct SharedBox {
    v: Mutex<i64>,
}
fn shared_box_eq(a: &SharedBox, b: &SharedBox) -> bool {
    *a.v.lock().unwrap() == *b.v.lock().unwrap()
}
fn shared_box_hash(b: &SharedBox) -> u64 {
    (*b.v.lock().unwrap()) as u64
}
fn shared_box_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedBox>::new("sharedbox")
        .shared()
        .value_equality(shared_box_eq, shared_box_hash)
        .build()
}
fn shared_box_value(v: i64) -> Result<Value, HostError> {
    shared_box_descriptor()?.wrap_shared(SharedBox { v: Mutex::new(v) })
}

// ---- shared sequence -------------------------------------------------------

struct SharedSeq {
    items: Vec<i64>,
    pos: Mutex<usize>,
}
fn shared_seq_step(s: &SharedSeq) -> Result<Option<Value>, HostError> {
    let mut pos = s.pos.lock().unwrap();
    if *pos >= s.items.len() {
        return Ok(None);
    }
    let value = s.items[*pos];
    *pos += 1;
    Ok(Some(Value::int(value)))
}
fn shared_seq_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedSeq>::new("sharedseq").shared().iterator(shared_seq_step).build()
}

// ---- transfer counter ------------------------------------------------------

struct TransferCounter {
    value: RefCell<i64>,
}
struct TransferPayload {
    value: i64,
}
fn transfer_get(_ctx: &mut dyn HostContext, c: &TransferCounter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn transfer_set(_ctx: &mut dyn HostContext, c: &TransferCounter, args: &[Value]) -> NativeResult {
    *c.value.borrow_mut() = args[0].as_i64()?;
    Ok(Value::None)
}
fn transfer_ok(c: &TransferCounter) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    Ok(Arc::new(TransferPayload { value: *c.value.borrow() }))
}
fn transfer_failing(_c: &TransferCounter) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    Err(HostError::io("transfer boom"))
}
fn restore_ok(payload: &dyn Any) -> Result<TransferCounter, HostError> {
    let p = payload
        .downcast_ref::<TransferPayload>()
        .ok_or_else(|| HostError::host("transfer payload has unexpected type"))?;
    Ok(TransferCounter { value: RefCell::new(p.value) })
}
fn restore_failing(_payload: &dyn Any) -> Result<TransferCounter, HostError> {
    Err(HostError::host("restore boom"))
}
fn transfer_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<TransferCounter>::new("transfercounter")
        .display(|c: &TransferCounter| format!("<transfercounter {}>", c.value.borrow()))
        .read_only_method("get", Arity::Exact(0), transfer_get)
        .mutating_method("set", Arity::Exact(1), transfer_set)
        .transfer(transfer_ok, restore_ok)
        .build()
}
fn transfer_failing_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<TransferCounter>::new("failingtransfer")
        .read_only_method("get", Arity::Exact(0), transfer_get)
        .transfer(transfer_failing, restore_ok)
        .build()
}
fn restore_failing_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<TransferCounter>::new("failingrestore")
        .read_only_method("get", Arity::Exact(0), transfer_get)
        .mutating_method("set", Arity::Exact(1), transfer_set)
        .transfer(transfer_ok, restore_failing)
        .build()
}

const HOST_MSG: &str = "cannot transfer host value across isolate boundary";

#[test]
fn thread_safety_compile_asserts() {
    assert_send_sync::<SharedHostHandle>();
    assert_send_sync::<TransferredHostPayload>();
    assert_send_sync::<HostDescriptor>();
    assert_send::<TransferSnapshot>();
    assert_sync::<TransferSnapshot>();
    assert_send_sync::<Arc<SharedCounter>>();
}

#[test]
fn descriptor_policy_introspection_and_validation() {
    let local = HostType::<i64>::new("plain").build().expect("local descriptor");
    assert_eq!(local.transfer_policy(), TransferPolicy::Local);
    assert!(local.is_local());
    assert_eq!(TransferPolicy::default(), TransferPolicy::Local);

    let transfer = transfer_descriptor().expect("transfer descriptor");
    assert_eq!(transfer.transfer_policy(), TransferPolicy::Transfer);
    assert!(transfer.is_transfer());

    let shared = shared_counter_descriptor().expect("shared descriptor");
    assert_eq!(shared.transfer_policy(), TransferPolicy::Shared);
    assert!(shared.is_shared());

    // Shared via the generic setter is rejected: the bounded shared()
    // API (T: Send + Sync) is the only way to declare it.
    let err = HostType::<SharedCounter>::new("sneaky")
        .transfer_policy(TransferPolicy::Shared)
        .build()
        .expect_err("generic Shared declaration rejected");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("Send + Sync"), "message: {}", err.message());

    // Transfer policy declared without transfer/restore is rejected.
    let err = HostType::<i64>::new("half")
        .transfer_policy(TransferPolicy::Transfer)
        .build()
        .expect_err("Transfer without functions rejected");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("Transfer"), "message: {}", err.message());

    // Value equality without hash is still rejected, also for Shared.
    let err = HostType::<SharedBox>::new("badbox")
        .shared()
        .equality(shared_box_eq)
        .build()
        .expect_err("equality without hash rejected");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("without a hash"), "message: {}", err.message());

    // wrap() on a Shared descriptor directs to wrap_shared().
    let err = shared.wrap(SharedCounter { value: Mutex::new(1) }).expect_err("wrap rejected");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("wrap_shared"), "message: {}", err.message());

    // wrap_shared on a Local descriptor is rejected.
    let err = local.wrap_shared(1i64).expect_err("wrap_shared rejected for Local");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("not Shared"), "message: {}", err.message());
}

#[test]
fn local_rejection_is_exact_and_source_intact() {
    let local = HostType::<i64>::new("thing").wrap(7).expect("host value");
    for nested in [
        local.clone(),
        Value::list(vec![Value::int(1), local.clone()]),
        Value::cell(local.clone()),
        Value::map(vec![(Value::str("h"), local.clone())]).expect("map"),
        Value::list(vec![Value::list(vec![local.clone()])]),
    ] {
        let err = TransferSnapshot::from_value(&nested).expect_err("local rejected");
        assert_eq!(err.kind(), "value");
        assert_eq!(err.message(), HOST_MSG);
    }
    // Source host value is untouched and still usable.
    match &local {
        Value::Host(host) => assert_eq!(host.state().downcast_ref::<i64>(), Some(&7)),
        _ => panic!("expected host"),
    }
    assert_eq!(local, local.clone());
}

#[test]
fn transfer_produces_independent_destination_repeatedly() {
    let source = transfer_descriptor()
        .expect("desc")
        .wrap(TransferCounter { value: RefCell::new(5) })
        .expect("source");
    // Same source handle twice in one graph: one destination handle.
    let graph = Value::list(vec![source.clone(), source.clone()]);
    let snap = TransferSnapshot::from_value(&graph).expect("snapshot");
    let dest1 = snap.materialize(&DefaultTransferResolver).expect("materialize 1");
    let items1 = dest1.list_items().expect("dest list").clone();
    assert!(Rc::ptr_eq(&host_of(&items1[0]), &host_of(&items1[1])), "aliasing preserved in one materialization");
    assert!(!Rc::ptr_eq(&host_of(&items1[0]), &host_of(&source)));
    assert_eq!(call_get(&items1[0]), 5);

    // Mutating destination does not touch source.
    call_set(&items1[0], 99);
    assert_eq!(call_get(&items1[0]), 99);
    assert_eq!(call_get(&source), 5);

    // The same snapshot materializes again into an independent copy.
    let dest2 = snap.materialize(&DefaultTransferResolver).expect("materialize 2");
    let items2 = dest2.list_items().expect("dest2 list").clone();
    assert_eq!(call_get(&items2[0]), 5);
    call_set(&items2[0], 7);
    assert_eq!(call_get(&items1[0]), 99);
    assert_eq!(call_get(&source), 5);

    // Building a fresh snapshot from the (unchanged) source also works.
    let snap2 = TransferSnapshot::from_value(&source).expect("snapshot 2");
    let dest3 = snap2.materialize_default().expect("materialize 3");
    assert_eq!(call_get(&dest3), 5);
}

#[test]
fn transfer_error_is_atomic_and_exact() {
    let source = transfer_failing_descriptor()
        .expect("desc")
        .wrap(TransferCounter { value: RefCell::new(3) })
        .expect("source");
    let ch = Value::channel(1234);
    let shared = ch.as_channel_shared().expect("channel");
    let before = Arc::strong_count(&shared);
    // Channel root first: its snapshot reference must be released on failure.
    let err = TransferSnapshot::from_roots(&[ch.clone(), Value::list(vec![source.clone()])])
        .expect_err("transfer fails");
    assert_eq!(err.kind(), "io");
    assert_eq!(err.message(), "transfer boom");
    assert_eq!(Arc::strong_count(&shared), before, "discarded arena releases channel ref");
    assert_eq!(call_get(&source), 3, "source intact");
}

#[test]
fn restore_error_is_atomic_and_exact() {
    let source = restore_failing_descriptor()
        .expect("desc")
        .wrap(TransferCounter { value: RefCell::new(4) })
        .expect("source");
    let snap = TransferSnapshot::from_roots(&[Value::int(1), source.clone()]).expect("build succeeds");
    let err = snap.materialize_roots(&DefaultTransferResolver).expect_err("restore fails");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "restore boom");
    // Repeated materialize fails the same way; source intact.
    let err = snap.materialize_roots(&DefaultTransferResolver).expect_err("restore fails again");
    assert_eq!(err.message(), "restore boom");
    assert_eq!(call_get(&source), 4);
}

struct RegistryResolver {
    shared_desc: Rc<HostDescriptor>,
    transfer_desc: Rc<HostDescriptor>,
    seen_shared: Mutex<Vec<String>>,
    seen_transfer: Mutex<Vec<String>>,
}

impl TransferResolver for RegistryResolver {
    fn resolve_shared_host(&self, handle: &SharedHostHandle) -> Result<Option<Value>, HostError> {
        self.seen_shared.lock().unwrap().push(handle.type_name().to_string());
        Ok(Some(handle.to_value_with_descriptor(self.shared_desc.clone())))
    }
    fn resolve_transferred_host(&self, type_name: &str, payload: &(dyn Any + Send + Sync)) -> Result<Option<Value>, HostError> {
        self.seen_transfer.lock().unwrap().push(type_name.to_string());
        Ok(Some(self.transfer_desc.restore_wrapped(payload)?))
    }
}

#[test]
fn destination_registry_hooks_resolve_by_type_name() {
    let shared_desc = shared_counter_descriptor().expect("shared desc");
    let transfer_desc = transfer_descriptor().expect("transfer desc");
    let shared_src = shared_desc.wrap_shared_arc(shared_counter_arc(10)).expect("shared source");
    let transfer_src = transfer_desc
        .wrap(TransferCounter { value: RefCell::new(20) })
        .expect("transfer source");
    let snap = TransferSnapshot::from_roots(&[shared_src.clone(), transfer_src.clone()]).expect("snapshot");
    let resolver = RegistryResolver {
        shared_desc: shared_desc.clone(),
        transfer_desc: transfer_desc.clone(),
        seen_shared: Mutex::new(Vec::new()),
        seen_transfer: Mutex::new(Vec::new()),
    };
    let dest = snap.materialize_roots(&resolver).expect("materialize via registry");
    assert_eq!(*resolver.seen_shared.lock().unwrap(), vec!["sharedcounter".to_string()]);
    assert_eq!(*resolver.seen_transfer.lock().unwrap(), vec!["transfercounter".to_string()]);
    assert_eq!(call_get(&dest[0]), 10);
    assert_eq!(call_get(&dest[1]), 20);
    // Registry-bound shared destination still aliases the source resource.
    call_set(&dest[0], 11);
    assert_eq!(call_get(&shared_src), 11);
    call_set(&dest[1], 21);
    assert_eq!(call_get(&transfer_src), 20);
}

#[test]
fn shared_snapshot_identity_aliasing_and_strong_refs() {
    let arc = shared_counter_arc(7);
    let desc = shared_counter_descriptor().expect("desc");
    let source = desc.wrap_shared_arc(arc.clone()).expect("source");
    let handle = host_of(&source).shared_handle().expect("shared handle");
    assert!(handle.same_resource(&handle));
    let baseline = handle.strong_count();

    let graph = Value::list(vec![source.clone(), source.clone()]);
    let snap = TransferSnapshot::from_value(&graph).expect("snapshot");
    assert_eq!(handle.strong_count(), baseline + 1, "snapshot holds one strong ref");
    let handles = snap.shared_host_handles();
    assert_eq!(handles.len(), 1);
    assert!(handles[0].same_resource(&handle));
    assert!(snap.contains_shared_host(&handle));

    let dest1 = snap.materialize(&DefaultTransferResolver).expect("materialize 1");
    let items1 = dest1.list_items().expect("dest1").clone();
    assert_eq!(items1[0], source, "shared identity equality across boundary");
    assert!(Rc::ptr_eq(&host_of(&items1[0]), &host_of(&items1[1])), "aliasing within materialization");
    assert_eq!(call_get(&items1[0]), 7);
    // Mutation through destination is visible through source (same resource).
    let host1 = host_of(&items1[0]);
    let mut ctx = NoopCtx::new(1);
    host1.call_method(&mut ctx, "inc", &[]).expect("inc dest");
    assert_eq!(call_get(&source), 8);

    let dest2 = snap.materialize(&DefaultTransferResolver).expect("materialize 2");
    let items2 = dest2.list_items().expect("dest2").clone();
    assert_eq!(items2[0], source);
    assert!(!Rc::ptr_eq(&host_of(&items1[0]), &host_of(&items2[0])), "fresh local wrappers per materialization");
    assert_eq!(call_get(&items2[0]), 8);

    drop(dest2);
    drop(dest1);
    drop(items2);
    drop(items1);
    drop(host1);
    drop(handles);
    assert_eq!(handle.strong_count(), baseline + 1, "snapshot still holds its ref");
    drop(snap);
    assert_eq!(handle.strong_count(), baseline, "dropping snapshot releases its ref");
}

#[test]
fn shared_host_handles_many_distinct_preserve_first_encounter_order_and_dedupe_aliases() {
    const N: i64 = 128;
    let desc = shared_counter_descriptor().expect("desc");
    let sources: Vec<Value> = (0..N)
        .map(|value| desc.wrap_shared_arc(shared_counter_arc(value)).expect("shared source"))
        .collect();
    let handles: Vec<SharedHostHandle> = sources
        .iter()
        .map(|source| host_of(source).shared_handle().expect("shared handle"))
        .collect();
    let baseline: Vec<usize> = handles.iter().map(|handle| handle.strong_count()).collect();
    // Distinct hosts first (in order), then aliases in reverse.
    let mut items: Vec<Value> = sources.clone();
    items.extend(sources.iter().rev().cloned());
    items.push(sources[0].clone());
    let snap = TransferSnapshot::from_value(&Value::list(items)).expect("snapshot");

    let enumerated = snap.shared_host_handles();
    assert_eq!(enumerated.len(), N as usize);
    for (index, handle) in enumerated.iter().enumerate() {
        assert!(handle.same_resource(&handles[index]), "shared host {index} out of first-encounter order");
    }
    drop(enumerated);

    for handle in &handles {
        assert!(snap.contains_shared_host(handle));
    }
    let outsider = desc.wrap_shared_arc(shared_counter_arc(-1)).expect("outsider");
    let outsider_handle = host_of(&outsider).shared_handle().expect("shared handle");
    assert!(!snap.contains_shared_host(&outsider_handle));

    // The handle index holds no handle clones of its own: exactly one
    // snapshot strong reference per distinct host, aliases aside.
    for (index, handle) in handles.iter().enumerate() {
        assert_eq!(handle.strong_count(), baseline[index] + 1, "shared host {index}");
    }
    drop(snap);
    for (index, handle) in handles.iter().enumerate() {
        assert_eq!(handle.strong_count(), baseline[index], "shared host {index} after drop");
    }
}

#[test]
fn shared_snapshot_moves_to_another_thread_and_materializes() {
    let source = shared_counter_value(3).expect("source");
    let snap = TransferSnapshot::from_value(&source).expect("snapshot");
    let moved = std::thread::spawn(move || {
        let dest = snap.materialize_default().expect("materialize on thread");
        let host = host_of(&dest);
        host.shared_handle().expect("shared").type_name() == "sharedcounter" && call_get(&dest) == 3
    });
    assert!(moved.join().expect("thread"));
    assert_eq!(call_get(&source), 3);
}

#[test]
fn shared_concurrent_method_calls_are_thread_safe() {
    let arc = shared_counter_arc(0);
    let desc = shared_counter_descriptor().expect("desc");
    let source = desc.wrap_shared_arc(arc.clone()).expect("source");
    let handle = host_of(&source).shared_handle().expect("handle");
    let mut joins = Vec::new();
    for _ in 0..4 {
        let h = handle.clone();
        joins.push(std::thread::spawn(move || {
            let mut ctx = NoopCtx::new(9);
            for _ in 0..25 {
                h.call_method(&mut ctx, "inc", &[]).expect("inc");
            }
        }));
    }
    for join in joins {
        join.join().expect("worker");
    }
    assert_eq!(call_get(&source), 100);
    assert_eq!(*arc.value.lock().unwrap(), 100);
}

#[test]
fn shared_closed_state_is_shared_across_aliases_and_threads() {
    let source = shared_counter_value(1).expect("source");
    let snap = TransferSnapshot::from_value(&source).expect("snapshot before close");
    let host = host_of(&source);
    let mut ctx = NoopCtx::new(1);
    assert_eq!(host.call_method(&mut ctx, "close", &[]).expect("close"), Value::None);
    assert!(host.is_closed());
    // Repeated close is a no-op.
    assert_eq!(host.call_method(&mut ctx, "close", &[]).expect("close again"), Value::None);
    // Later method/property access through the same alias fails closed.
    let err = host.call_method(&mut ctx, "get", &[]).expect_err("get after close");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "host value of type 'sharedcounter' is closed");
    let err = host.property(&mut ctx, "value").expect_err("property after close");
    assert_eq!(err.kind(), "host");

    // A destination materialized after the close observes closed state.
    let dest = snap.materialize_default().expect("materialize after close");
    let dest_host = host_of(&dest);
    assert!(dest_host.is_closed());
    assert_eq!(dest_host.call_method(&mut ctx, "close", &[]).expect("dest close noop"), Value::None);
    let err = dest_host.call_method(&mut ctx, "inc", &[]).expect_err("dest inc after close");
    assert_eq!(err.kind(), "host");

    // Direct handle access from another thread also observes it.
    let handle = host.shared_handle().expect("handle");
    let thread_result = std::thread::spawn(move || {
        let mut tctx = NoopCtx::new(2);
        let closed = handle.is_closed();
        let close_noop = matches!(handle.call_method(&mut tctx, "close", &[]), Ok(Value::None));
        let inc_err_kind = handle.call_method(&mut tctx, "inc", &[]).map(|_| String::new()).unwrap_err().kind().to_string();
        (closed, close_noop, inc_err_kind)
    })
    .join()
    .expect("thread");
    assert!(thread_result.0);
    assert!(thread_result.1, "repeated close is a no-op on another thread");
    assert_eq!(thread_result.2, "host");
}

#[test]
fn shared_close_failure_still_closes() {
    let source = shared_counter_value(-1).expect("source");
    let host = host_of(&source);
    let mut ctx = NoopCtx::new(1);
    let err = host.call_method(&mut ctx, "close", &[]).expect_err("close fails");
    assert_eq!(err.kind(), "io");
    assert_eq!(err.message(), "close failed");
    assert!(host.is_closed(), "closed state tracked even when close fn errors");
    assert_eq!(host.call_method(&mut ctx, "close", &[]).expect("retry is noop"), Value::None);
}

#[test]
fn shared_value_equality_and_map_keys() {
    let a = shared_box_value(4).expect("a");
    let b = shared_box_value(4).expect("b");
    let c = shared_box_value(5).expect("c");
    assert_eq!(a, b, "value equality across distinct shared handles");
    assert_ne!(a, c);
    assert_eq!(a, a);
    let map = Value::map(vec![(a.clone(), Value::str("four"))]).expect("map");
    let pairs = map.map_pairs().expect("pairs");
    assert_eq!(map_get(pairs, &b), Some(&Value::str("four")));
    assert_eq!(map_get(pairs, &c), None);
    // Hash is declared consistently with equality.
    assert_eq!(host_of(&a).hash_value(), Some(4));
    assert_eq!(host_of(&b).hash_value(), Some(4));
}

#[test]
fn shared_iterator_exhaustion_is_shared() {
    let desc = shared_seq_descriptor().expect("desc");
    let source = desc
        .wrap_shared(SharedSeq { items: vec![1, 2], pos: Mutex::new(0) })
        .expect("source");
    // Snapshot taken before stepping: destination shares exhausted state.
    let snap = TransferSnapshot::from_value(&source).expect("snapshot");
    let host = host_of(&source);
    assert_eq!(host.step().expect("step1"), Some(Value::int(1)));
    let dest = snap.materialize_default().expect("dest");
    let dest_host = host_of(&dest);
    assert_eq!(dest_host.step().expect("dest step2"), Some(Value::int(2)));
    assert_eq!(host.step().expect("source exhausted"), None);
    assert_eq!(dest_host.step().expect("dest exhausted sticky"), None);
    assert!(host.is_exhausted() && dest_host.is_exhausted());
    let mut ctx = NoopCtx::new(1);
    assert_eq!(
        dest_host.call_method(&mut ctx, "next", &[]).expect("next pair"),
        Value::list(vec![Value::Bool(false), Value::None])
    );
}

struct ReentrantCtx {
    id: u64,
    handle: SharedHostHandle,
    calls: Arc<AtomicUsize>,
}

impl HostContext for ReentrantCtx {
    fn call(&mut self, _callee: &Value, args: &[Value]) -> NativeResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Re-enter the same shared handle while drive() has released its lock.
        let mut inner = NoopCtx::new(self.id);
        self.handle.call_method(&mut inner, "inc", &[])?;
        Ok(Value::int(args[0].as_i64()? + 1000))
    }
    fn callback(&mut self, _callee: &Value) -> Callback {
        Callback::scope_owned(Weak::new(), self.id, 0)
    }
    fn invoke(&mut self, _callback: &Callback, _args: &[Value]) -> NativeResult {
        Err(HostError::host("no invocations"))
    }
    fn interpreter_id(&self) -> u64 {
        self.id
    }
}

#[test]
fn shared_reentrancy_via_callback_does_not_deadlock() {
    let source = shared_counter_value(10).expect("source");
    let handle = host_of(&source).shared_handle().expect("handle");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut ctx = ReentrantCtx { id: 5, handle, calls: calls.clone() };
    let host = host_of(&source);
    let result = host
        .call_method(&mut ctx, "drive", &[Value::Builtin("noop".to_string())])
        .expect("drive completes without deadlock");
    assert_eq!(result, Value::int(1010));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(call_get(&source), 11, "reentrant inc applied exactly once");
}

#[test]
fn callback_origin_is_recorded_and_checked() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Callback>();
    let scope: Rc<CallbackScope> = Rc::new(RefCell::new(HashMap::new()));
    // Foreign thread id, obtained from a real spawned thread.
    let (tx, rx) = std::sync::mpsc::channel();
    let foreign = std::thread::spawn(move || {
        let _ = tx.send(std::thread::current().id());
    });
    let foreign_id = rx.recv().expect("foreign thread id");
    foreign.join().expect("thread");

    let foreign_cb = Callback::scope_owned_with_thread(Rc::downgrade(&scope), 42, 1, foreign_id);
    assert_eq!(foreign_cb.interpreter_id(), 42);
    assert_eq!(foreign_cb.origin_thread_id(), foreign_id);
    assert!(foreign_cb.check_origin_interpreter(42).is_ok());
    let err = foreign_cb.check_origin_interpreter(7).expect_err("wrong interpreter");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "callback belongs to a different interpreter");
    let err = foreign_cb.check_origin_thread().expect_err("wrong thread");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "callback belongs to a different thread");
    let err = foreign_cb.check_origin(42).expect_err("wrong thread via check_origin");
    assert_eq!(err.message(), "callback belongs to a different thread");

    // A callback created here passes both checks here.
    let local_cb = Callback::scope_owned(Rc::downgrade(&scope), 42, 2);
    assert!(local_cb.check_origin(42).is_ok());
    assert_eq!(local_cb.origin_thread_id(), std::thread::current().id());

    // Dead scope resolves to a catchable host error, as before.
    let dead = Callback::scope_owned(Weak::new(), 42, 3);
    let err = dead.resolve().expect_err("dead scope");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "callback scope is no longer alive");
}

#[test]
fn mixed_shared_and_transfer_graph_transfers_atomically() {
    let shared_src = shared_counter_value(30).expect("shared");
    let transfer_src = transfer_descriptor()
        .expect("desc")
        .wrap(TransferCounter { value: RefCell::new(31) })
        .expect("transfer");
    let graph = Value::list(vec![shared_src.clone(), transfer_src.clone(), Value::cell(shared_src.clone())]);
    let snap = TransferSnapshot::from_value(&graph).expect("snapshot");
    let dest = snap.materialize_default().expect("materialize");
    let items = dest.list_items().expect("dest list").clone();
    // Shared: same resource in both slots (direct and inside the cell).
    assert_eq!(items[0], shared_src);
    match &items[2] {
        Value::Cell(cell) => assert_eq!(cell.get(), shared_src),
        other => panic!("expected cell, got {}", other.type_name()),
    }
    assert_eq!(call_get(&items[1]), 31);
    call_set(&items[1], 32);
    assert_eq!(call_get(&transfer_src), 31);
}

fn shared_fetch_now(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::ready(Value::int(*c.value.lock().unwrap())))
}

#[test]
fn shared_and_transfer_policies_coexist_with_async_methods() {
    // Shared descriptor with an async method (PR24 ABI): policy rules
    // and async classification/introspection hold together.
    let desc = HostType::<SharedCounter>::new("sharedasync")
        .shared()
        .read_only_method("get", Arity::Exact(0), shared_get)
        .async_method("fetch_now", Arity::Exact(0), shared_fetch_now)
        .close(shared_close)
        .build()
        .expect("shared async descriptor");
    assert_eq!(desc.transfer_policy(), TransferPolicy::Shared);
    assert!(desc.is_async_method("fetch_now"));
    assert_eq!(desc.async_method_names(), vec!["fetch_now".to_string()]);
    let source = desc.wrap_shared_arc(shared_counter_arc(6)).expect("shared source");
    let host = host_of(&source);
    let mut ctx = NoopCtx::new(1);
    match host.start_async_method(&mut ctx, "fetch_now", &[]).expect("start async") {
        AsyncNativeStart::Ready(r) => assert_eq!(r.expect("ready"), Value::int(6)),
        AsyncNativeStart::Pending(_) => panic!("expected ready"),
    }
    let err = host.call_method(&mut ctx, "fetch_now", &[]).expect_err("sync call of async method");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("cannot be called synchronously"), "message: {}", err.message());
    // Snapshot transfer of the shared async-method value still aliases.
    let dest = TransferSnapshot::from_value(&source)
        .expect("snapshot")
        .materialize_default()
        .expect("materialize");
    assert_eq!(dest, source);
    // Closed shared handles reject async starts too (atomic flag).
    host_of(&source).call_method(&mut ctx, "close", &[]).expect("close");
    let err = host_of(&dest).start_async_method(&mut ctx, "fetch_now", &[]).expect_err("closed async start");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("is closed"), "message: {}", err.message());

    // Transfer descriptor with an async method builds and classifies.
    let tdesc = HostType::<TransferCounter>::new("transferasync")
        .read_only_method("get", Arity::Exact(0), transfer_get)
        .transfer(transfer_ok, restore_ok)
        .async_method("fetch_now", Arity::Exact(0), |_ctx: &mut dyn HostContext, c: &TransferCounter, _args: &[Value]| {
            Ok(AsyncNativeStart::ready(Value::int(*c.value.borrow())))
        })
        .build()
        .expect("transfer async descriptor");
    assert_eq!(tdesc.transfer_policy(), TransferPolicy::Transfer);
    assert!(tdesc.is_async_method("fetch_now"));
}
