#![forbid(unsafe_code)]

//! Integration tests for the async host-operation ABI (SPEC 10.6):
//! Poll/HostOp/HostWaker, async native producers, async descriptor
//! methods, and the engine-neutral driver hook. A stub context drives
//! the state machine by hand exactly as the executor bridge does:
//! arity-checked producer at start, then poll/cancel. Script-level
//! execution is covered by the executor async-host-operation tests.

use levitas_core::host::{
    AsyncHostMethodFn, AsyncNativeFn, AsyncNativeStart, BoxedHostOp, Callback, HostAsyncDriver,
    HostContext, HostError, HostOp, HostOpContext, HostType, HostWaker, LazyTimerDriver, MethodKind, NativeExport,
    NativeFnVal, NativeModule, NativeResult, Poll, ReadyHostOp,
};
use levitas_core::Value;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn assert_send_sync<T: Send + Sync>() {}
fn assert_clone<T: Clone>() {}

struct StubCtx;
impl HostContext for StubCtx {
    fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
        Err(HostError::host("stub context cannot call"))
    }
    fn callback(&mut self, _callee: &Value) -> Callback {
        Callback::scope_owned(std::rc::Weak::new(), 1, 1)
    }
    fn invoke(&mut self, _callback: &Callback, _args: &[Value]) -> NativeResult {
        Err(HostError::host("stub context cannot invoke"))
    }
    fn interpreter_id(&self) -> u64 {
        1
    }
}

/// Fake pending operation: owns only extracted host data (an i64 and
/// counters), never a Value. Ready after `left` further polls.
struct CountdownOp {
    left: usize,
    owned: i64,
    cancelled: Arc<AtomicBool>,
    stored_waker: Option<HostWaker>,
}

impl HostOp for CountdownOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if self.left == 0 {
            return Poll::Ready(Ok(Value::int(self.owned)));
        }
        self.left -= 1;
        self.stored_waker = Some(context.waker().clone());
        Poll::Pending
    }
    fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.left = 0;
    }
}

fn countdown(owned: i64, left: usize) -> (BoxedHostOp, Arc<AtomicBool>) {
    let cancelled = Arc::new(AtomicBool::new(false));
    (
        Box::new(CountdownOp { left, owned, cancelled: cancelled.clone(), stored_waker: None }),
        cancelled,
    )
}

static PRODUCER_CALLS: AtomicUsize = AtomicUsize::new(0);

fn later_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    PRODUCER_CALLS.fetch_add(1, Ordering::SeqCst);
    // Extract owned data now; the pending op retains no Value.
    let owned = args[0].as_i64()?;
    let (op, _) = countdown(owned, 1);
    Ok(AsyncNativeStart::Pending(op))
}

fn immediate_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::ready(Value::int(args[0].as_i64()? * 2)))
}

fn sync_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(7))
}

#[test]
fn poll_helpers_and_ready_op_state_machine() {
    assert_eq!(Poll::Pending::<i32>.is_pending(), true);
    assert_eq!(Poll::Ready(3).ready(), Some(3));
    assert_eq!(Poll::<i32>::Pending.ready(), None);

    let ctx = HostOpContext::new(HostWaker::noop());
    let mut op = ReadyHostOp::ready(Value::int(9));
    assert_eq!(op.poll(&ctx), Poll::Ready(Ok(Value::int(9))));
    // Second poll is a catchable host error, not a panic or fake value.
    match op.poll(&ctx) {
        Poll::Ready(Err(e)) => {
            assert_eq!(e.kind(), "host");
            assert!(e.message().contains("polled after completion"));
        }
        other => panic!("expected ready error, got {:?}", other),
    }
}

#[test]
fn pending_op_polls_to_ready_and_cancel_is_observed() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = HostWaker::from_fn({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }
    });
    let ctx = HostOpContext::new(waker);
    let (mut op, cancelled) = countdown(41, 2);
    assert!(op.poll(&ctx).is_pending());
    assert!(op.poll(&ctx).is_pending());
    assert_eq!(op.poll(&ctx), Poll::Ready(Ok(Value::int(41))));
    assert!(!cancelled.load(Ordering::SeqCst));

    let (mut op, cancelled) = countdown(1, 5);
    assert!(op.poll(&ctx).is_pending());
    op.cancel();
    assert!(cancelled.load(Ordering::SeqCst));
}

#[test]
fn waker_is_clone_send_sync_and_wakes_across_threads() {
    assert_send_sync::<HostWaker>();
    assert_send_sync::<Arc<HostWaker>>();
    assert_send_sync::<HostOpContext>();
    assert_clone::<HostWaker>();

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = HostWaker::from_fn({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }
    });
    let clone = waker.clone();
    assert!(clone.same_handler(&waker));
    assert_eq!(clone.identity(), waker.identity());
    assert!(!HostWaker::noop().same_handler(&waker));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let w = waker.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..25 {
                w.wake();
            }
        }));
    }
    for h in handles {
        h.join().expect("waker thread");
    }
    assert_eq!(wakes.load(Ordering::SeqCst), 100);

    // The op-facing context wakes through the same handler.
    let ctx = HostOpContext::new(waker);
    ctx.wake();
    assert_eq!(wakes.load(Ordering::SeqCst), 101);
}

#[test]
fn async_export_validation_name_arity_duplicates_sync_async() {
    let module = NativeModule::new("myapp.asyncmod")
        .async_function("later", levitas_core::Arity::exact(1), later_fn)
        .function("ping", levitas_core::Arity::exact(0), sync_fn);
    module.validate().expect("valid async module");
    let exports = module.exports();
    assert_eq!(exports[0].name(), "later");
    assert!(exports[0].is_async());
    assert!(exports[0].is_function());
    assert_eq!(exports[0].arity(), Some(levitas_core::Arity::exact(1)));
    assert!(!exports[1].is_async());

    // Duplicate across sync/async kinds is rejected.
    let dup = NativeModule::new("myapp.dup")
        .function("f", levitas_core::Arity::exact(0), sync_fn)
        .async_function("f", levitas_core::Arity::exact(0), immediate_fn);
    let err = dup.validate().unwrap_err();
    assert!(err.contains("duplicate export 'f'"), "{}", err);

    let bad_name =
        NativeModule::new("myapp.bad").async_function("not a name", levitas_core::Arity::exact(0), immediate_fn);
    assert!(bad_name.validate().unwrap_err().contains("invalid export name"));

    let bad_arity = NativeModule::new("myapp.badarity")
        .async_function("f", levitas_core::Arity::Range(2, Some(1)), immediate_fn);
    assert!(bad_arity.validate().unwrap_err().contains("invalid arity for export 'f'"));

    // Direct export constructor + validate_exports agree.
    let ex = NativeExport::async_function("soon", levitas_core::Arity::Range(0, Some(1)), immediate_fn);
    assert!(ex.is_async());
    levitas_core::host::validate_exports("myapp.direct", &[ex]).expect("valid");
}

#[test]
fn async_native_fn_val_metadata_and_sync_stub_errors() {
    let val = NativeFnVal::new_async("myapp.asyncmod", "later", levitas_core::Arity::exact(1), later_fn, 7);
    assert!(val.is_async());
    assert!(!val.is_sync());
    assert_eq!(val.qualified_name(), "myapp.asyncmod.later");
    assert_eq!(val.display(), "<native myapp.asyncmod.later>");
    assert_eq!(val.arity, levitas_core::Arity::exact(1));
    let producer: AsyncNativeFn = val.async_func.expect("async producer");
    let before = PRODUCER_CALLS.load(Ordering::SeqCst);
    let mut ctx = StubCtx;
    match producer(&mut ctx, &[Value::int(20)]) {
        Ok(AsyncNativeStart::Pending(mut op)) => {
            let opctx = HostOpContext::new(HostWaker::noop());
            assert!(op.poll(&opctx).is_pending());
            assert_eq!(op.poll(&opctx), Poll::Ready(Ok(Value::int(20))));
        }
        other => panic!("expected pending, got {:?}", other),
    }
    assert_eq!(PRODUCER_CALLS.load(Ordering::SeqCst), before + 1);

    // Bridge entry: arity checked, producer runs at start.
    {
        let mut ctx = StubCtx;
        let err = val.start_async(&mut ctx, &[]).unwrap_err();
        assert_eq!(err.kind(), "arity");
        match val.start_async(&mut ctx, &[Value::int(3)]).expect("start_async") {
            AsyncNativeStart::Pending(mut op) => {
                let opctx = HostOpContext::new(HostWaker::noop());
                assert!(op.poll(&opctx).is_pending());
                assert_eq!(op.poll(&opctx), Poll::Ready(Ok(Value::int(3))));
            }
            _ => panic!("expected pending"),
        }
        let sync_val = NativeFnVal::new_sync("m", "f", levitas_core::Arity::exact(0), sync_fn, 1);
        let err = sync_val.start_async(&mut ctx, &[]).unwrap_err();
        assert_eq!(err.kind(), "host");
        assert!(err.message().contains("is not async"), "{}", err.message());
    }

    // The synchronous field is a stub: calling it never fakes a result.
    let mut ctx = StubCtx;
    let err = (val.func)(&mut ctx, &[Value::int(1)]).unwrap_err();
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("async host-operation bridge"), "{}", err.message());

    // Materializes as an ordinary function value.
    let v = Value::NativeFunction(std::rc::Rc::new(val));
    assert_eq!(v.type_name(), "function");
    assert_eq!(v.repr(), "<native myapp.asyncmod.later>");
}

#[test]
fn immediate_ready_async_producer() {
    let mut ctx = StubCtx;
    let start = immediate_fn(&mut ctx, &[Value::int(21)]).expect("producer");
    assert!(start.is_ready());
    match start {
        AsyncNativeStart::Ready(r) => assert_eq!(r.expect("ready value"), Value::int(42)),
        _ => panic!("expected ready"),
    }
}

// ---- async host methods ----------------------------------------------------

struct Thing {
    value: RefCell<i64>,
}

fn thing_get(_ctx: &mut dyn HostContext, t: &Thing, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*t.value.borrow()))
}

fn thing_fetch(_ctx: &mut dyn HostContext, t: &Thing, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    // Reentrancy rule: copy out under the borrow, release it, then
    // build the pending operation from owned data only.
    let base = *t.value.borrow();
    let owned = base + args[0].as_i64()?;
    let (op, _) = countdown(owned, 1);
    Ok(AsyncNativeStart::Pending(op))
}

fn thing_fetch_now(
    _ctx: &mut dyn HostContext,
    t: &Thing,
    _args: &[Value],
) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::ready(Value::int(*t.value.borrow())))
}

fn thing_descriptor() -> Result<std::rc::Rc<levitas_core::HostDescriptor>, HostError> {
    HostType::<Thing>::new("thing")
        .read_only_method("get", levitas_core::Arity::exact(0), thing_get)
        .async_method("fetch", levitas_core::Arity::exact(1), thing_fetch)
        .async_method("fetch_now", levitas_core::Arity::exact(0), thing_fetch_now)
        .build()
}

#[test]
fn async_host_method_descriptor_classification_and_start() {
    let desc = thing_descriptor().expect("descriptor");
    assert_eq!(desc.method_kind("fetch"), Some(MethodKind::Async));
    assert_eq!(desc.method_kind("fetch_now"), Some(MethodKind::Async));
    assert_eq!(desc.method_kind("get"), Some(MethodKind::ReadOnly));
    assert!(desc.is_async_method("fetch"));
    assert!(!desc.is_async_method("get"));
    assert_eq!(desc.async_method_names(), vec!["fetch".to_string(), "fetch_now".to_string()]);
    let info = desc.method("fetch").expect("method info");
    assert_eq!(info.kind, MethodKind::Async);
    assert_eq!(info.arity, levitas_core::Arity::exact(1));

    let value = desc.wrap(Thing { value: RefCell::new(10) }).expect("wrap");
    let host = match &value {
        Value::Host(h) => h.clone(),
        other => panic!("expected host, got {}", other.type_name()),
    };
    let mut ctx = StubCtx;

    // Synchronous call path refuses async methods clearly (the executor
    // bridge creates the lazy task instead) without running the producer.
    let err = host.call_method(&mut ctx, "fetch", &[Value::int(1)]).unwrap_err();
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("cannot be called synchronously"), "{}", err.message());

    // Sync methods are unaffected.
    assert_eq!(host.call_method(&mut ctx, "get", &[]).expect("get"), Value::int(10));

    // Bridge entry: arity checked, producer extracted owned args.
    let arity_err = host.start_async_method(&mut ctx, "fetch", &[]).unwrap_err();
    assert_eq!(arity_err.kind(), "arity");
    assert_eq!(arity_err.message(), "fetch() expects 1 argument(s), got 0");

    // Starting a sync method through the async entry is a host error.
    let err = host.start_async_method(&mut ctx, "get", &[]).unwrap_err();
    assert!(err.message().contains("is not async"), "{}", err.message());

    match host.start_async_method(&mut ctx, "fetch", &[Value::int(5)]).expect("start") {
        AsyncNativeStart::Pending(mut op) => {
            let opctx = HostOpContext::new(HostWaker::noop());
            assert!(op.poll(&opctx).is_pending());
            assert_eq!(op.poll(&opctx), Poll::Ready(Ok(Value::int(15))));
        }
        _ => panic!("expected pending"),
    }
    match host.start_async_method(&mut ctx, "fetch_now", &[]).expect("start now") {
        AsyncNativeStart::Ready(r) => assert_eq!(r.expect("value"), Value::int(10)),
        _ => panic!("expected ready"),
    }
}

#[test]
fn async_host_method_validation_duplicates_and_reserved_names() {
    // Duplicate sync+async name.
    let dup: AsyncHostMethodFn<Thing> = thing_fetch_now;
    let res = HostType::<Thing>::new("thing")
        .read_only_method("get", levitas_core::Arity::exact(0), thing_get)
        .async_method(
            "get",
            levitas_core::Arity::exact(0),
            dup,
        )
        .build();
    assert!(res.is_err());
    assert!(res.unwrap_err().message().contains("duplicate method 'get'"));

    // Invalid async method name / reserved copy / bad arity.
    let bad = HostType::<Thing>::new("thing")
        .async_method("not a name", levitas_core::Arity::exact(0), thing_fetch_now)
        .build();
    assert!(bad.unwrap_err().message().contains("invalid method name"));

    let copy = HostType::<Thing>::new("thing")
        .async_method("copy", levitas_core::Arity::exact(0), thing_fetch_now)
        .build();
    assert!(copy.unwrap_err().message().contains("cannot declare method 'copy'"));

    let bad_arity = HostType::<Thing>::new("thing")
        .async_method("fetch_now", levitas_core::Arity::Range(3, Some(1)), thing_fetch_now)
        .build();
    assert!(bad_arity.unwrap_err().message().contains("invalid arity for method 'fetch_now'"));
}

// ---- driver hook in HostOpContext -----------------------------------------

#[derive(Clone, Default)]
struct FakeDriver {
    calls: Arc<Mutex<Vec<String>>>,
}

impl HostAsyncDriver for FakeDriver {
    fn name(&self) -> &str {
        "fake-driver"
    }
    fn register_waker(&self, waker: &HostWaker) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(format!("register:{}", waker.identity() != 0));
        Ok(())
    }
    fn schedule_wake(&self, delay: Duration, _waker: HostWaker) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(format!("schedule:{}", delay.as_millis()));
        Ok(())
    }
    fn unregister_waker(&self, _waker: &HostWaker) {
        self.calls.lock().unwrap().push("unregister".to_string());
    }
}

#[test]
fn host_op_context_driver_hooks_and_no_driver_errors() {
    assert_send_sync::<FakeDriver>();
    let driver = FakeDriver::default();
    let calls = driver.calls.clone();
    let ctx = HostOpContext::with_driver(HostWaker::noop(), Some(Arc::new(driver)));
    assert!(ctx.has_driver());
    assert_eq!(ctx.driver().expect("driver").name(), "fake-driver");
    ctx.register_pending().expect("register");
    ctx.schedule_wake_after(Duration::from_millis(12)).expect("schedule");
    ctx.unregister_pending();
    let got = calls.lock().unwrap().clone();
    assert_eq!(got, vec!["register:true".to_string(), "schedule:12".to_string(), "unregister".to_string()]);

    let bare = HostOpContext::new(HostWaker::noop());
    assert!(!bare.has_driver());
    let err = bare.register_pending().unwrap_err();
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("no host async driver configured"));
    let err = bare.schedule_wake_after(Duration::from_millis(1)).unwrap_err();
    assert_eq!(err.kind(), "host");
    bare.unregister_pending(); // no driver: harmless no-op
}

#[test]
fn lazy_timer_driver_oversized_delay_errors_without_panic_or_thread() {
    let driver = LazyTimerDriver::new();
    assert!(!driver.thread_started());
    let err = driver
        .schedule_wake(Duration::from_secs(u64::MAX), HostWaker::noop())
        .unwrap_err();
    assert_eq!(err.kind(), "value");
    assert!(err.message().contains("too large"), "{}", err.message());
    assert!(!driver.thread_started(), "failed schedule must not start the thread");
    assert_eq!(driver.pending_wakes(), 0);
    // Bare registration inherits the trait default error: the timer
    // driver only wakes on scheduled deadlines.
    let err = driver.register_waker(&HostWaker::noop()).unwrap_err();
    assert_eq!(err.kind(), "host");
}

struct CountingWake {
    wakes: Arc<AtomicUsize>,
}

impl levitas_core::host::WakeHandler for CountingWake {
    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn waker_from_arc_sharing_one_handler_has_one_identity() {
    // Two wakers built from the same shared handler are one wakeup
    // identity (SPEC 10.6 same_handler): a driver registry keyed
    // by identity must treat them as a single registration, and a
    // wake through either reaches the shared handler.
    let wakes = Arc::new(AtomicUsize::new(0));
    let handler: Arc<dyn levitas_core::host::WakeHandler> =
        Arc::new(CountingWake { wakes: wakes.clone() });
    let a = HostWaker::from_arc(handler.clone());
    let b = HostWaker::from_arc(handler);
    assert!(a.same_handler(&b));
    assert_eq!(a.identity(), b.identity());
    a.wake();
    b.wake();
    assert_eq!(wakes.load(Ordering::SeqCst), 2);

    // Distinct live handlers keep distinct identities.
    let other = HostWaker::from_fn(|| {});
    assert!(!a.same_handler(&other));
    assert_ne!(a.identity(), other.identity());

    // Unregistering through a from_arc sibling (the LazyTimerDriver
    // detach path) removes the registration made through the other.
    let driver = LazyTimerDriver::new();
    driver.schedule_wake(Duration::from_secs(60), a).expect("schedule");
    assert_eq!(driver.pending_wakes(), 1);
    driver.unregister_waker(&b);
    assert_eq!(driver.pending_wakes(), 0, "sibling waker detach removes the entry");
}

fn recording_waker(label: &'static str, order: Arc<Mutex<Vec<&'static str>>>) -> HostWaker {
    HostWaker::from_fn(move || order.lock().unwrap().push(label))
}

#[test]
fn lazy_timer_due_order_unregister_and_reuse() {
    let driver = LazyTimerDriver::new();
    assert!(!driver.thread_started(), "constructing the driver starts no thread");
    let order = Arc::new(Mutex::new(Vec::new()));

    // Scheduled out of deadline order; equal deadlines keep FIFO
    // (schedule) order. A cancelled far entry never wakes.
    let cancelled = recording_waker("cancelled", order.clone());
    driver.schedule_wake(Duration::from_millis(500), cancelled.clone()).expect("schedule far");
    driver.schedule_wake(Duration::from_millis(30), recording_waker("late", order.clone())).expect("schedule late");
    driver.schedule_wake(Duration::from_millis(5), recording_waker("early-a", order.clone())).expect("schedule early-a");
    driver.schedule_wake(Duration::from_millis(5), recording_waker("early-b", order.clone())).expect("schedule early-b");
    assert!(driver.thread_started(), "first schedule starts the lazy thread");
    driver.unregister_waker(&cancelled);
    driver.unregister_waker(&cancelled); // repeated detach is a harmless no-op
    assert_eq!(driver.pending_wakes(), 3);

    // Bounded wait for the three due wakes (generous margin over the
    // 30ms deadline; ordering is by deadline/sequence, not arrival).
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while order.lock().unwrap().len() < 3 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(order.lock().unwrap().clone(), vec!["early-a", "early-b", "late"]);
    assert_eq!(driver.pending_wakes(), 0, "fired entries are consumed");

    // The idle thread is reused for a later round instead of leaking
    // one thread per sleep.
    driver.schedule_wake(Duration::from_millis(1), recording_waker("again", order.clone())).expect("reuse");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while order.lock().unwrap().len() < 4 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(order.lock().unwrap().clone(), vec!["early-a", "early-b", "late", "again"]);
    assert_eq!(driver.pending_wakes(), 0);
}

#[test]
fn lazy_timer_driver_drop_joins_promptly_with_pending_entry() {
    let driver = LazyTimerDriver::new();
    driver.schedule_wake(Duration::from_secs(30), HostWaker::noop()).expect("schedule");
    assert!(driver.thread_started());
    let start = std::time::Instant::now();
    drop(driver);
    assert!(start.elapsed() < Duration::from_secs(2), "drop must shut down and join, took {:?}", start.elapsed());
}

