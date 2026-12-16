#![forbid(unsafe_code)]

//! Async host-operation execution (SPEC 10.6 Call contract, 6.7
//! cancellation/shielding, 13.3): lazy async native calls and async
//! host methods, producer-at-start semantics, poll progression,
//! cross-thread wakers, duplicate/stale wakes, cancellation before
//! start and while pending, shield masking, `HostContext::call` and
//! embedding `call_function` laziness, exact arity messages, a
//! custom `HostAsyncDriver`, and producer reentrancy.

use levitas_core::host::{
    Arity, AsyncNativeStart, HostAsyncDriver, HostContext, HostError, HostOp, HostOpContext,
    HostType, HostWaker, LazyTimerDriver, NativeModule, NativeResult, Poll,
};
use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Tests sharing the static counters serialize on this lock.
static SERIAL: Mutex<()> = Mutex::new(());
static IMMEDIATE_PROD: AtomicUsize = AtomicUsize::new(0);
static LATER_PROD: AtomicUsize = AtomicUsize::new(0);
static LATER_POLL: AtomicUsize = AtomicUsize::new(0);
static LATER_CANCEL: AtomicUsize = AtomicUsize::new(0);
static TWICE_PROD: AtomicUsize = AtomicUsize::new(0);
static TWICE_CANCEL: AtomicUsize = AtomicUsize::new(0);
static NEVER_PROD: AtomicUsize = AtomicUsize::new(0);
static NEVER_POLL: AtomicUsize = AtomicUsize::new(0);
static NEVER_CANCEL: AtomicUsize = AtomicUsize::new(0);
static NEVER_DROP: AtomicUsize = AtomicUsize::new(0);
static NEVER_READY: AtomicBool = AtomicBool::new(false);
static NEVER_WAKER: Mutex<Option<HostWaker>> = Mutex::new(None);
static DRIVEN_PROD: AtomicUsize = AtomicUsize::new(0);
static MAYBE_PROD: AtomicUsize = AtomicUsize::new(0);

fn reset_statics() {
    for counter in [
        &IMMEDIATE_PROD,
        &LATER_PROD,
        &LATER_POLL,
        &LATER_CANCEL,
        &TWICE_PROD,
        &TWICE_CANCEL,
        &NEVER_PROD,
        &NEVER_POLL,
        &NEVER_CANCEL,
        &NEVER_DROP,
        &DRIVEN_PROD,
        &MAYBE_PROD,
    ] {
        counter.store(0, Ordering::SeqCst);
    }
    NEVER_READY.store(false, Ordering::SeqCst);
    *NEVER_WAKER.lock().unwrap() = None;
}

/// Pending op that self-wakes `left` times, then is ready with `owned`.
struct CountdownOp {
    left: usize,
    owned: i64,
    polls: &'static AtomicUsize,
    cancels: &'static AtomicUsize,
}

impl HostOp for CountdownOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        if self.left == 0 {
            return Poll::Ready(Ok(Value::int(self.owned)));
        }
        self.left -= 1;
        context.wake();
        Poll::Pending
    }
    fn cancel(&mut self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        self.left = 0;
    }
}

fn countdown_fn(left: usize, polls: &'static AtomicUsize, cancels: &'static AtomicUsize, prod: &'static AtomicUsize) -> Box<dyn Fn(&mut dyn HostContext, &[Value]) -> Result<AsyncNativeStart, HostError>> {
    Box::new(move |_ctx: &mut dyn HostContext, args: &[Value]| {
        prod.fetch_add(1, Ordering::SeqCst);
        let owned = args[0].as_i64()?;
        Ok(AsyncNativeStart::pending_op(CountdownOp { left, owned, polls, cancels }))
    })
}

// `later` (one self-wake) and `twice` (two self-wakes) producers.
fn later_fn(ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    countdown_fn(1, &LATER_POLL, &LATER_CANCEL, &LATER_PROD)(ctx, args)
}

fn twice_fn(ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    countdown_fn(2, &LATER_POLL, &TWICE_CANCEL, &TWICE_PROD)(ctx, args)
}

fn immediate_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    IMMEDIATE_PROD.fetch_add(1, Ordering::SeqCst);
    Ok(AsyncNativeStart::ready(Value::int(args[0].as_i64()? + 100)))
}

fn fail_now_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::Ready(Err(HostError::value("ready boom"))))
}

fn start_fail_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Err(HostError::value("start boom"))
}

struct FailPollOp {
    left: usize,
}

impl HostOp for FailPollOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if self.left == 0 {
            return Poll::Ready(Err(HostError::io("poll boom")));
        }
        self.left -= 1;
        context.wake();
        Poll::Pending
    }
}

fn fail_poll_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::pending_op(FailPollOp { left: 1 }))
}

/// Pending op that is ready only once the test sets `NEVER_READY` and
/// fires the stored waker; records cancel/drop deterministically.
struct NeverOp {
    owned: i64,
}

impl HostOp for NeverOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        NEVER_POLL.fetch_add(1, Ordering::SeqCst);
        if NEVER_READY.load(Ordering::SeqCst) {
            return Poll::Ready(Ok(Value::int(self.owned)));
        }
        *NEVER_WAKER.lock().unwrap() = Some(context.waker().clone());
        Poll::Pending
    }
    fn cancel(&mut self) {
        NEVER_CANCEL.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for NeverOp {
    fn drop(&mut self) {
        NEVER_DROP.fetch_add(1, Ordering::SeqCst);
    }
}

fn never_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    NEVER_PROD.fetch_add(1, Ordering::SeqCst);
    Ok(AsyncNativeStart::pending_op(NeverOp { owned: args[0].as_i64()? }))
}

/// Op driven through the configured `HostAsyncDriver` schedule hook.
struct DrivenOp {
    owned: i64,
    scheduled: bool,
}

impl HostOp for DrivenOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if !self.scheduled {
            self.scheduled = true;
            return match context.schedule_wake_after(Duration::from_millis(1)) {
                Ok(()) => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            };
        }
        Poll::Ready(Ok(Value::int(self.owned)))
    }
}

fn driven_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    DRIVEN_PROD.fetch_add(1, Ordering::SeqCst);
    Ok(AsyncNativeStart::pending_op(DrivenOp { owned: args[0].as_i64()?, scheduled: false }))
}

fn call1_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}

fn reenter_fn(ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    // Producer reentrancy (SPEC 10.6): no host-state borrow is held
    // across this call into script code, which may call back into
    // the same host object through its synchronous methods.
    let called = ctx.call(&args[0], &[])?;
    let base = args[1].as_i64()?;
    Ok(AsyncNativeStart::ready(Value::int(called.as_i64()? + base)))
}

struct Thing {
    value: RefCell<i64>,
}

fn thing_get(_ctx: &mut dyn HostContext, t: &Thing, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*t.value.borrow()))
}

fn thing_fetch(_ctx: &mut dyn HostContext, t: &Thing, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    let owned = *t.value.borrow() + args[0].as_i64()?;
    Ok(AsyncNativeStart::pending_op(CountdownOp {
        left: 1,
        owned,
        polls: &LATER_POLL,
        cancels: &LATER_CANCEL,
    }))
}

fn thing_close(t: &Thing) -> Result<(), HostError> {
    *t.value.borrow_mut() = -1;
    Ok(())
}

fn make_thing(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    HostType::<Thing>::new("hthing")
        .async_method("fetch", Arity::Exact(1), thing_fetch)
        .read_only_method("get", Arity::Exact(0), thing_get)
        .close(thing_close)
        .build()?
        .wrap(Thing { value: RefCell::new(10) })
}

fn maybe_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    MAYBE_PROD.fetch_add(1, Ordering::SeqCst);
    let owned = if args.is_empty() { 0 } else { args[0].as_i64()? };
    Ok(AsyncNativeStart::ready(Value::int(owned)))
}

fn hops_module() -> NativeModule {
    NativeModule::new("myapp.hops")
        .async_function("immediate", Arity::Exact(1), immediate_fn)
        .async_function("fail_now", Arity::Exact(0), fail_now_fn)
        .async_function("start_fail", Arity::Exact(0), start_fail_fn)
        .async_function("fail_poll", Arity::Exact(0), fail_poll_fn)
        .async_function("later", Arity::Exact(1), later_fn)
        .async_function("twice", Arity::Exact(1), twice_fn)
        .async_function("never", Arity::Exact(1), never_fn)
        .async_function("driven", Arity::Exact(1), driven_fn)
        .async_function("reenter", Arity::Exact(2), reenter_fn)
        .async_function("maybe", Arity::Range(0, Some(1)), maybe_fn)
        .function("call1", Arity::Exact(2), call1_fn)
        .function("make_thing", Arity::Exact(0), make_thing)
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(hops_module()).expect("hops module");
    interp
}

fn eval(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

fn eval_repr(interp: &mut Interpreter, src: &str) -> String {
    eval(interp, src).repr()
}

#[test]
fn lazy_call_no_producer_until_start_ready_and_error_outcomes() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import immediate, fail_now, start_fail, fail_poll
log = []
msgs = []
t = immediate(41)
log.append(type(t))
log.append("after-call")
r = await t
try { await fail_now() } catch e { msgs.append(e.kind + "|" + e.message) }
try { await start_fail() } catch e { msgs.append(e.kind + "|" + e.message) }
try { await fail_poll() } catch e { msgs.append(e.kind + "|" + e.message) }
[log, r, msgs]
"#,
    );
    assert_eq!(v, "[[\"task\", \"after-call\"], 141, [\"value|ready boom\", \"value|start boom\", \"io|poll boom\"]]");
    assert_eq!(IMMEDIATE_PROD.load(Ordering::SeqCst), 1, "producer ran once, at start");
}

#[test]
fn pending_poll_progression_and_fifo_multiple_tasks() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import later
from std.task import spawn, yield_now
log = []
async function wrap(label, x) {
    r = await later(x)
    log.append(label + ":" + string(r))
    return r
}
await wrap("direct", 3)
ta = wrap("a", 1)
tb = wrap("b", 2)
tc = wrap("c", 3)
spawn(ta)
spawn(tb)
spawn(tc)
await ta
await tb
await tc
log
"#,
    );
    assert_eq!(v, "[\"direct:3\", \"a:1\", \"b:2\", \"c:3\"]");
    assert_eq!(LATER_POLL.load(Ordering::SeqCst), 8, "two polls per later() call");
}

#[test]
fn waker_from_another_thread_wakes_and_duplicates_are_ignored() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let wake_thread = std::thread::spawn(|| {
        for _ in 0..10000 {
            if NEVER_WAKER.lock().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        NEVER_READY.store(true, Ordering::SeqCst);
        let waker = NEVER_WAKER.lock().unwrap().clone().expect("waker stored");
        waker.wake();
        waker.wake();
        waker.wake();
    });
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import never
await never(5)
"#,
    );
    wake_thread.join().expect("wake thread");
    assert_eq!(v, "5");
    assert_eq!(NEVER_PROD.load(Ordering::SeqCst), 1);
    assert_eq!(NEVER_POLL.load(Ordering::SeqCst), 2, "first poll, then one re-poll after the wake");
    assert_eq!(NEVER_CANCEL.load(Ordering::SeqCst), 0, "ready completion never cancels the op");
    assert_eq!(NEVER_DROP.load(Ordering::SeqCst), 1, "op dropped exactly once on completion");
}

#[test]
fn cancellation_before_start_never_invokes_producer() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import later
from std.task import cancel
t = later(9)
cancel(t)
msgs = []
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(v, "[\"cancelled|task cancelled\", \"cancelled|task cancelled\"]");
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 0, "producer never invoked");
}

#[test]
fn cancellation_while_pending_cancels_drops_once_and_stale_wake_is_ignored() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import never
from std.task import spawn, cancel, yield_now
t = never(7)
spawn(t)
await yield_now()
await yield_now()
cancel(t)
msgs = []
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(v, "[\"cancelled|task cancelled\", \"cancelled|task cancelled\"]");
    assert_eq!(NEVER_PROD.load(Ordering::SeqCst), 1);
    assert_eq!(NEVER_CANCEL.load(Ordering::SeqCst), 1, "cancel hook called once");
    assert_eq!(NEVER_DROP.load(Ordering::SeqCst), 1, "op dropped deterministically once");
    // A stale wake after cancellation delivery is harmless, and the
    // cached cancelled outcome still stands.
    let waker = NEVER_WAKER.lock().unwrap().clone().expect("stored waker");
    waker.wake();
    let v2 = eval_repr(
        &mut interp,
        r#"
msgs = []
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(v2, "[\"cancelled|task cancelled\"]");
    assert_eq!(NEVER_CANCEL.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_is_persistent_after_catching_at_a_host_op() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import never
from std.task import spawn, cancel, yield_now
async function victim() {
    out = []
    t = never(3)
    spawn(t)
    await yield_now()
    await yield_now()
    try { await t } catch e { out.append(e.kind) }
    try { await yield_now() } catch e { out.append(e.kind + "|" + e.message) }
    return out
}
v = victim()
spawn(v)
await yield_now()
await yield_now()
await yield_now()
cancel(v)
await v
"#,
    );
    assert_eq!(v, "[\"cancelled\", \"cancelled|task cancelled\"]");
    assert_eq!(NEVER_CANCEL.load(Ordering::SeqCst), 1, "pending op cancelled via propagation");
}

#[test]
fn shielded_pending_op_is_not_cancelled_and_completes_normally() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import twice
from std.task import shield, cancel, spawn, yield_now
async function cleanup() {
    r = await twice(21)
    return r + 1
}
sh = shield(cleanup)
spawn(sh)
await yield_now()
cancel(sh)
await sh
"#,
    );
    assert_eq!(v, "22");
    assert_eq!(TWICE_CANCEL.load(Ordering::SeqCst), 0, "shielded op never cancelled");
}

#[test]
fn async_host_method_via_script() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import make_thing
thing = make_thing()
t = thing.fetch(5)
[type(t), await t, thing.get()]
"#,
    );
    assert_eq!(v, "[\"task\", 15, 10]");
}

#[test]
fn arity_and_keyword_errors_are_exact_at_the_call_site() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import later, make_thing
thing = make_thing()
msgs = []
try { later() } catch e { msgs.append(e.kind + "|" + e.message) }
try { later(1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { later(x = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { thing.fetch() } catch e { msgs.append(e.kind + "|" + e.message) }
try { thing.fetch(x = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(
        v,
        "[\"arity|later() expects 1 argument(s), got 0\", \"arity|later() expects 1 argument(s), got 2\", \"arity|native function myapp.hops.later() does not accept keyword arguments\", \"arity|fetch() expects 1 argument(s), got 0\", \"arity|fetch() does not accept keyword arguments\"]"
    );
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 0, "no producer invoked for rejected calls");
}

#[test]
fn host_context_call_on_async_native_returns_unstarted_task() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import call1, later
log = []
t = call1(later, 5)
log.append(type(t))
log.append("after-call")
r = await t
[log, r]
"#,
    );
    assert_eq!(v, "[[\"task\", \"after-call\"], 5]");
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 1);
}

#[test]
fn call_function_returns_unstarted_task_and_it_can_be_driven() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    eval_repr(
        &mut interp,
        r#"
from myapp.hops import later
from std.task import spawn
log = []
function go(t) { log.append(t); spawn(t); return 1 }
later
"#,
    );
    let later_fn = interp.get_global("later").expect("later export");
    let task = interp.call_function(&later_fn, &[Value::int(9)]).expect("async call_function returns a task");
    assert_eq!(task.type_name(), "task");
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 0, "producer not invoked by call_function");
    let go = interp.get_global("go").expect("go function");
    assert_eq!(interp.call_function(&go, &[task]).expect("go runs"), Value::int(1));
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 1, "producer ran when the task was driven");
    let v = eval_repr(
        &mut interp,
        r#"
await log[0]
"#,
    );
    assert_eq!(v, "9");
}

#[test]
fn await_task_entry_point_drives_async_and_preserves_errors() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset_statics();
    let mut interp = interp();
    eval_repr(
        &mut interp,
        r#"
from myapp.hops import later, fail_now
later
"#,
    );
    let later_fn = interp.get_global("later").expect("later export");
    let task = interp.call_function(&later_fn, &[Value::int(21)]).expect("lazy task");
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 0);
    let v = interp.await_task(&task).expect("await drives the task");
    assert_eq!(v, Value::int(21));
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 1);
    let cached = interp.await_task(&task).expect("completed task cached");
    assert_eq!(cached, Value::int(21));
    assert_eq!(LATER_PROD.load(Ordering::SeqCst), 1, "completed task is not re-run");

    let fail_fn = interp.get_global("fail_now").expect("fail_now export");
    let failing = interp.call_function(&fail_fn, &[]).expect("lazy failing task");
    let err = interp.await_task(&failing).expect_err("failing task error");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "ready boom");

    let err = interp.await_task(&Value::int(1)).expect_err("non-task");
    assert_eq!(err.kind(), "type");
    assert_eq!(err.message(), "await expects a task, got number");
}

#[derive(Clone, Default)]
struct ThreadDriver {
    calls: Arc<Mutex<Vec<String>>>,
}

impl HostAsyncDriver for ThreadDriver {
    fn name(&self) -> &str {
        "test thread driver"
    }
    fn register_waker(&self, _waker: &HostWaker) -> Result<(), HostError> {
        self.calls.lock().unwrap().push("register".to_string());
        Ok(())
    }
    fn schedule_wake(&self, delay: Duration, waker: HostWaker) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(format!("schedule:{}", delay.as_millis()));
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            waker.wake();
        });
        Ok(())
    }
    fn unregister_waker(&self, _waker: &HostWaker) {
        self.calls.lock().unwrap().push("unregister".to_string());
    }
}

#[test]
fn custom_host_async_driver_schedules_and_unregisters() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let driver = ThreadDriver::default();
    let calls = driver.calls.clone();
    let mut interp = interp();
    interp.set_host_async_driver(Some(Arc::new(driver)));
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import driven
await driven(8)
"#,
    );
    assert_eq!(v, "8");
    assert_eq!(DRIVEN_PROD.load(Ordering::SeqCst), 1);
    let recorded = calls.lock().unwrap().clone();
    assert!(recorded.iter().any(|c| c == "schedule:1"), "{recorded:?}");
    assert!(recorded.iter().any(|c| c == "unregister"), "{recorded:?}");
}

#[test]
fn producer_reentrancy_into_script_and_back_into_same_host_object() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import make_thing, reenter
thing = make_thing()
function cb() { return thing.get() }
[await reenter(cb, 5), type(thing.fetch(1)), await thing.fetch(2)]
"#,
    );
    assert_eq!(v, "[15, \"task\", 12]");
}
fn run_ok(interp: &mut Interpreter, src: &str) {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run");
}

#[test]
fn isolate_awaiting_host_op_wakes_parent() {
    let mut interp = interp();
    interp.set_host_async_driver(Some(Arc::new(LazyTimerDriver::new())));
    run_ok(&mut interp, "from std.isolate import spawn\nfrom std.time import sleep\n");
    let v = eval_repr(
        &mut interp,
        r#"
async function nap(x) { await sleep(10); return x + 1 }
async function main() { t = spawn(nap, 41); return [type(t), await t] }
await main()
"#,
    );
    assert_eq!(v, "[\"task\", 42]");
}

#[test]
fn external_cancel_reaches_task_pending_on_host_op() {
    let mut interp = interp();
    interp.set_host_async_driver(Some(Arc::new(LazyTimerDriver::new())));
    run_ok(
        &mut interp,
        "from std.isolate import spawn\nfrom std.time import sleep\nfrom std.task import cancel, yield_now\n",
    );
    let start = Instant::now();
    let v = eval_repr(
        &mut interp,
        r#"
async function nap() { await sleep(5000); return "slept" }
async function main() {
    t = spawn(nap)
    await yield_now()
    await yield_now()
    cancel(t)
    msgs = []
    try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
    return msgs
}
await main()
"#,
    );
    assert_eq!(v, "[\"cancelled|task cancelled\"]");
    assert!(start.elapsed() < Duration::from_secs(4), "external cancel did not reach the pending host op promptly: {:?}", start.elapsed());
}

#[test]
fn many_pending_ops_cancel_and_drop_exactly_once_across_cycles() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import never
from std.task import spawn, cancel, yield_now
msgs = []
batch = []
i = 0
while i < 8 {
    t = never(i)
    spawn(t)
    batch.append(t)
    i = i + 1
}
await yield_now()
await yield_now()
for t in batch {
    cancel(t)
    try { await t } catch e { msgs.append(e.kind) }
}
repeated = 0
j = 0
while j < 8 {
    t = never(j)
    spawn(t)
    await yield_now()
    await yield_now()
    cancel(t)
    try { await t } catch e { repeated = repeated + 1 }
    j = j + 1
}
[msgs.length(), repeated]
"#,
    );
    assert_eq!(v, "[8, 8]");
    assert_eq!(NEVER_PROD.load(Ordering::SeqCst), 16, "one producer per started op");
    assert_eq!(NEVER_CANCEL.load(Ordering::SeqCst), 16, "cancel exactly once per pending op");
    assert_eq!(NEVER_DROP.load(Ordering::SeqCst), 16, "drop exactly once per op");
}

#[test]
fn closed_async_host_method_is_rejected_at_call_and_before_start() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import make_thing
thing = make_thing()
pending = thing.fetch(1)
thing.close()
msgs = []
try { await pending } catch e { msgs.append(e.kind + "|" + e.message) }
try { thing.fetch(1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { thing.get() } catch e { msgs.append(e.kind + "|" + e.message) }
closing_again = thing.close()
[msgs, closing_again, type(thing)]
"#,
    );
    assert_eq!(
        v,
        "[[\"host|host value of type 'hthing' is closed\", \"host|host value of type 'hthing' is closed\", \"host|host value of type 'hthing' is closed\"], none, \"host\"]"
    );
    assert_eq!(LATER_POLL.load(Ordering::SeqCst), 0, "closed task never started its producer op");
}

#[test]
fn async_native_range_arity_checked_at_call_site() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import maybe
msgs = []
try { maybe(1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { maybe(x = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
[await maybe(), await maybe(7), msgs]
"#,
    );
    assert_eq!(
        v,
        "[0, 7, [\"arity|maybe() expects 0 or 1 argument(s), got 2\", \"arity|native function myapp.hops.maybe() does not accept keyword arguments\"]]"
    );
    assert_eq!(MAYBE_PROD.load(Ordering::SeqCst), 2, "producer ran only for admitted calls, at start");
}

#[test]
fn transferred_async_native_keeps_identity_display_and_works() {
    let _guard = SERIAL.lock().unwrap();
    reset_statics();
    let mut interp = interp();
    interp.set_host_async_driver(Some(Arc::new(LazyTimerDriver::new())));
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.hops import later
from std.time import sleep
from std.channel import channel
from std.isolate import spawn
async function use_later(f, x) {
    r = await f(x)
    return [type(f), string(f), r, f == later]
}
ch = channel(1)
await ch.send([later, later, sleep])
pair = await ch.receive()
vals = pair[1]
via_channel = await vals[0](9)
await vals[2](1)
via_isolate = await spawn(use_later, later, 13)
[vals[0] == vals[1], vals[0] == later, string(vals[0]), via_channel, via_isolate]
"#,
    );
    assert_eq!(
        v,
        "[true, true, \"<native myapp.hops.later>\", 9, [\"function\", \"<native myapp.hops.later>\", 13, true]]"
    );
}
