#![forbid(unsafe_code)]

//! Parallel isolates (SPEC 10.7): `std.isolate.spawn` on dedicated OS
//! threads with fresh heaps/module environments, atomic transfer
//! validation, cross-thread result delivery, cancellation, and the
//! embedding spawner intercept. Synchronization uses shared-host
//! condvars/counters only (no sleeps); every blocking host wait has
//! a bounded timeout that fails the test instead of hanging.

use levitas_core::host::{
    AsyncNativeStart, Callback, HostContext, HostDescriptor, HostError, HostType, NativeExport,
    NativeModule, NativeResult,
};
use levitas_core::value::CellVal;
use levitas_core::{
    materialize_snapshot_internal_edges, register_snapshot_internal_edges,
    release_snapshot_internal_edges, Arity, ChannelGraph, ChannelShared, TransferSnapshot,
    TryReceive, Value,
};
use levitas_executor::{DedicatedThreadIsolateSpawner, Interpreter, IsolateSpawner};
use levitas_syntax::{lexer, parser};
use std::any::Any;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

// ---- shared counter host type ------------------------------------------------

struct SharedCounter {
    value: Mutex<i64>,
    changed: Condvar,
}

fn counter_get(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.lock().unwrap()))
}
fn counter_inc(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> NativeResult {
    let mut v = c.value.lock().unwrap();
    *v += 1;
    let now = *v;
    c.changed.notify_all();
    Ok(Value::int(now))
}
fn counter_set(_ctx: &mut dyn HostContext, c: &SharedCounter, args: &[Value]) -> NativeResult {
    let mut v = c.value.lock().unwrap();
    *v = args[0].as_i64()?;
    c.changed.notify_all();
    Ok(Value::None)
}
fn counter_wait_until_timeout(_ctx: &mut dyn HostContext, c: &SharedCounter, args: &[Value]) -> NativeResult {
    let target = args[0].as_i64()?;
    let millis = args[1].as_i64()?.max(0) as u64;
    let deadline = Instant::now() + Duration::from_millis(millis);
    let mut v = c.value.lock().unwrap();
    while *v < target {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Value::Bool(false));
        }
        let (guard, _) = c.changed.wait_timeout(v, remaining).unwrap();
        v = guard;
    }
    Ok(Value::Bool(true))
}
fn counter_wait_until(_ctx: &mut dyn HostContext, c: &SharedCounter, args: &[Value]) -> NativeResult {
    let target = args[0].as_i64()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut v = c.value.lock().unwrap();
    while *v < target {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HostError::host("wait_until timeout"));
        }
        let (guard, _) = c.changed.wait_timeout(v, remaining).unwrap();
        v = guard;
    }
    Ok(Value::Bool(true))
}
fn shared_counter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedCounter>::new("isocounter")
        .shared()
        .display(|c: &SharedCounter| format!("<isocounter {}>", c.value.lock().unwrap()))
        .read_only_method("get", Arity::exact(0), counter_get)
        .mutating_method("inc", Arity::exact(0), counter_inc)
        .mutating_method("set", Arity::exact(1), counter_set)
        .read_only_method("wait_until", Arity::exact(1), counter_wait_until)
        .read_only_method("wait_until_timeout", Arity::exact(2), counter_wait_until_timeout)
        .async_method("fetch_now", Arity::exact(0), counter_fetch_now)
        .build()
}
fn counter_fetch_now(_ctx: &mut dyn HostContext, c: &SharedCounter, _args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::Ready(Ok(Value::int(*c.value.lock().unwrap()))))
}fn make_shared_counter(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    let desc = shared_counter_descriptor()?;
    desc.wrap_shared_arc(Arc::new(SharedCounter { value: Mutex::new(n), changed: Condvar::new() }))
}

// ---- shared host callback holder --------------------------------------------

struct SharedCallbackHolder {
    callback: Mutex<Option<Callback>>,
}
fn holder_store_callback(ctx: &mut dyn HostContext, h: &SharedCallbackHolder, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    *h.callback.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    Ok(Value::None)
}
fn holder_invoke(ctx: &mut dyn HostContext, h: &SharedCallbackHolder, _args: &[Value]) -> NativeResult {
    let cb = h.callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match cb {
        Some(cb) => ctx.invoke(&cb, &[]),
        None => Err(HostError::host("no callback stored")),
    }
}
fn shared_callback_holder_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedCallbackHolder>::new("isocallbacks")
        .shared()
        .display(|_| "<isocallbacks>".to_string())
        .mutating_method("store", Arity::exact(1), holder_store_callback)
        .read_only_method("invoke", Arity::exact(0), holder_invoke)
        .build()
}
fn make_callback_holder(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    shared_callback_holder_descriptor()?
        .wrap_shared_arc(Arc::new(SharedCallbackHolder { callback: Mutex::new(None) }))
}

// ---- local / transfer counters ----------------------------------------------

struct LocalCounter {
    value: RefCell<i64>,
}
fn local_get(_ctx: &mut dyn HostContext, c: &LocalCounter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn local_inc(_ctx: &mut dyn HostContext, c: &LocalCounter, _args: &[Value]) -> NativeResult {
    *c.value.borrow_mut() += 1;
    Ok(Value::int(*c.value.borrow()))
}
fn local_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LocalCounter>::new("localcounter")
        .display(|c: &LocalCounter| format!("<localcounter {}>", c.value.borrow()))
        .read_only_method("get", Arity::exact(0), local_get)
        .mutating_method("inc", Arity::exact(0), local_inc)
        .build()
}
fn make_local_counter(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    local_descriptor()?.wrap(LocalCounter { value: RefCell::new(n) })
}

struct TransferPayload {
    value: i64,
}
fn transfer_ok(c: &LocalCounter) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    Ok(Arc::new(TransferPayload { value: *c.value.borrow() }))
}
fn transfer_failing(_c: &LocalCounter) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    Err(HostError::value("transfer boom"))
}
fn restore_ok(payload: &dyn Any) -> Result<LocalCounter, HostError> {
    let p = payload
        .downcast_ref::<TransferPayload>()
        .ok_or_else(|| HostError::host("bad transfer payload"))?;
    Ok(LocalCounter { value: RefCell::new(p.value) })
}
fn transfer_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LocalCounter>::new("transfercounter")
        .display(|c: &LocalCounter| format!("<transfercounter {}>", c.value.borrow()))
        .read_only_method("get", Arity::exact(0), local_get)
        .mutating_method("inc", Arity::exact(0), local_inc)
        .transfer(transfer_ok, restore_ok)
        .build()
}
fn make_transfer_counter(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    transfer_descriptor()?.wrap(LocalCounter { value: RefCell::new(n) })
}
fn failing_transfer_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LocalCounter>::new("failingtransfer")
        .transfer(transfer_failing, restore_ok)
        .build()
}
fn make_failing_transfer(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    failing_transfer_descriptor()?.wrap(LocalCounter { value: RefCell::new(1) })
}

fn restore_failing(_payload: &dyn Any) -> Result<LocalCounter, HostError> {
    Err(HostError::value("restore boom"))
}
fn restorefail_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LocalCounter>::new("restorefail")
        .display(|c: &LocalCounter| format!("<restorefail {}>", c.value.borrow()))
        .read_only_method("get", Arity::exact(0), local_get)
        .mutating_method("inc", Arity::exact(0), local_inc)
        .transfer(transfer_ok, restore_failing)
        .build()
}
fn make_restorefail_counter(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    restorefail_descriptor()?.wrap(LocalCounter { value: RefCell::new(n) })
}
fn panicker_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    panic!("child boom");
}
fn async_inc_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::Ready(Ok(Value::int(args[0].as_i64()? + 1))))
}
fn cell_consts_module() -> NativeModule {
    NativeModule::new("myapp.cellconsts").constant(
        "box",
        Value::Cell(Rc::new(CellVal::new(Value::int(5)))),
    )
}
fn bad_consts_module() -> NativeModule {
    let thing = local_descriptor()
        .expect("local descriptor")
        .wrap(LocalCounter { value: RefCell::new(41) })
        .expect("local constant wrap");
    NativeModule::new("myapp.badconsts")
        .constant("thing", thing)
        .constant("box", Value::Cell(Rc::new(CellVal::new(Value::int(5)))))
}
static CHANNEL_IDS: AtomicUsize = AtomicUsize::new(7000);
static CREATED_CHANNELS: Mutex<Vec<Arc<ChannelShared>>> = Mutex::new(Vec::new());
fn make_channel_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let id = CHANNEL_IDS.fetch_add(1, Ordering::SeqCst) as u64;
    let shared = Arc::new(ChannelShared::new_with_capacity(id, 1));
    CREATED_CHANNELS.lock().unwrap_or_else(|e| e.into_inner()).push(shared.clone());
    Ok(Value::channel_with_shared(shared))
}

fn created_channel_at(index: usize) -> Arc<ChannelShared> {
    CREATED_CHANNELS.lock().unwrap_or_else(|e| e.into_inner())[index].clone()
}

fn clear_created_channels() {
    CREATED_CHANNELS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn iso_module() -> NativeModule {
    NativeModule::new("myapp.iso")
        .function("make_shared_counter", Arity::Range(0, Some(1)), make_shared_counter)
        .function("make_local_counter", Arity::Range(0, Some(1)), make_local_counter)
        .function("make_transfer_counter", Arity::Range(0, Some(1)), make_transfer_counter)
        .function("make_failing_transfer", Arity::exact(0), make_failing_transfer)
        .function("make_restorefail_counter", Arity::Range(0, Some(1)), make_restorefail_counter)
        .function("panicker", Arity::exact(0), panicker_fn)
        .async_function("async_inc", Arity::exact(1), async_inc_fn)
        .function("make_channel", Arity::exact(0), make_channel_fn)
        .function("make_callback_holder", Arity::exact(0), make_callback_holder)
        .host_type(local_descriptor().expect("local descriptor"))
        .host_type(transfer_descriptor().expect("transfer descriptor"))
        .host_type(restorefail_descriptor().expect("restorefail descriptor"))
}

// ---- fresh native state module ----------------------------------------------

static BOOT_CALLS: AtomicUsize = AtomicUsize::new(0);
static INSTANCE_CALLS: AtomicUsize = AtomicUsize::new(0);

fn bump_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let n = BOOT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    Ok(Value::int(n as i64))
}
fn add1_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args[0].as_i64()? + 1))
}
fn state_init_hook(_ctx: &mut dyn HostContext) -> Result<Vec<NativeExport>, HostError> {
    let n = INSTANCE_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    Ok(vec![
        NativeExport::constant("instance", Value::int(n as i64)),
        NativeExport::function("bump", Arity::exact(0), bump_fn),
        NativeExport::function("add1", Arity::exact(1), add1_fn),
    ])
}
fn state_module() -> NativeModule {
    NativeModule::new("myapp.isostate").init(state_init_hook)
}

// ---- spawner fixtures ---------------------------------------------------------

struct FailSpawner {
    calls: Arc<AtomicUsize>,
}
impl IsolateSpawner for FailSpawner {
    fn spawn_isolate_thread(
        &self,
        _job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<levitas_executor::IsolateJoinHandle, HostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(HostError::host("failed to create isolate thread"))
    }
}

struct CountingSpawner {
    calls: Arc<AtomicUsize>,
}
impl IsolateSpawner for CountingSpawner {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<levitas_executor::IsolateJoinHandle, HostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        DedicatedThreadIsolateSpawner::new().spawn_isolate_thread(job)
    }
}

struct GateState {
    open: Mutex<bool>,
    cv: Condvar,
}

static SPAWN_GATE: Mutex<Option<Arc<GateState>>> = Mutex::new(None);

fn gate_release_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    if let Some(gate) = SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let mut open = gate.open.lock().unwrap_or_else(|e| e.into_inner());
        *open = true;
        gate.cv.notify_all();
    }
    Ok(Value::None)
}

fn gate_module() -> NativeModule {
    NativeModule::new("myapp.gate").function("release", Arity::exact(0), gate_release_fn)
}

struct GatedSpawner {
    gate: Arc<GateState>,
}
impl IsolateSpawner for GatedSpawner {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<levitas_executor::IsolateJoinHandle, HostError> {
        let gate = self.gate.clone();
        DedicatedThreadIsolateSpawner::new().spawn_isolate_thread(Box::new(move || {
            let mut open = gate.open.lock().unwrap_or_else(|e| e.into_inner());
            while !*open {
                open = gate.cv.wait(open).unwrap_or_else(|e| e.into_inner());
            }
            drop(open);
            job();
        }))
    }
}

// ---- harness ------------------------------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}
impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-isolates-{}-{}-{}", std::process::id(), name, n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp project");
        TempProject { dir }
    }
    fn write(&self, rel: &str, contents: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, contents).expect("write file");
    }
    fn entry(&self) -> PathBuf {
        self.dir.join("main.lv")
    }
}
impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn repl_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(iso_module()).expect("iso module");
    interp.register_native_module(state_module()).expect("state module");
    interp
}

fn eval_repr(interp: &mut Interpreter, src: &str) -> String {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
        .repr()
}

fn run_project(name: &str, files: &[(&str, &str)]) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = repl_interp();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    (project, interp)
}

// ---- tests --------------------------------------------------------------------

#[test]
fn basic_spawn_returns_transferred_result() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function add(a, b) { return a + b }
async function main() {
    t = spawn(add, 20, 22)
    kind = type(t)
    return [kind, await t, await spawn(add, 1, 2)]
}
await main()
"#,
    );
    assert_eq!(v, "[\"task\", 42, 3]");
}

#[test]
fn spawn_noncallable_exact_type_error() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
async function main() {
    out = []
    for bad in [42, "x", none, [1]] {
        try { spawn(bad) } catch e { out.append([e.kind, e.message]) }
    }
    try { spawn(function(a) { return a }, a=1) } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"type\", \"std.isolate.spawn() first argument must be callable, got number\"], [\"type\", \"std.isolate.spawn() first argument must be callable, got string\"], [\"type\", \"std.isolate.spawn() first argument must be callable, got none\"], [\"type\", \"std.isolate.spawn() first argument must be callable, got list\"], [\"arity\", \"native function std.isolate.spawn() does not accept keyword arguments\"]]"
    );
}

#[test]
fn spawn_native_and_builtin_callables_and_async_adoption() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.isostate import add1
async function af(x) { return x + 1 }
function wrap(x) { return af(x) }
async function main() {
    return [await spawn(add1, 41), await spawn(af, 41), await spawn(wrap, 41), await spawn(length, [1, 2, 3])]
}
await main()
"#,
    );
    assert_eq!(v, "[42, 42, 42, 3]");
}

#[test]
fn child_cell_and_heap_mutations_are_isolated() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.cell import cell
function cell_work(c, v) { c.set(c.get() + v); return c.get() }
function list_work(xs) { xs.append(99); return xs }
async function main() {
    c = cell(10)
    xs = [1, 2]
    a = await spawn(cell_work, c, 5)
    b = await spawn(list_work, xs)
    return [a, c.get(), b, xs]
}
await main()
"#,
    );
    // Cell copies are independent; list args copy by value.
    assert_eq!(v, "[15, 10, [1, 2, 99], [1, 2]]");
}

#[test]
fn result_transfer_preserves_cell_aliasing_and_cycles() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.cell import cell
function make_pair() {
    c = cell(0)
    return [c, c]
}
function make_cycle() {
    c = cell(none)
    c.set([c])
    return c
}
async function main() {
    p = await spawn(make_pair)
    same = p[0] == p[1]
    p[0].set(9)
    cyc = await spawn(make_cycle)
    is_cycle = cyc.get()[0] == cyc
    return [same, p[1].get(), is_cycle]
}
await main()
"#,
    );
    assert_eq!(v, "[true, 9, true]");
}

#[test]
fn child_errors_propagate_kind_and_message() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function boom() { throw "bang" }
function divz() { return 1 / 0 }
async function main() {
    out = []
    try { await spawn(boom) } catch e { out.append([e.kind, e.message]) }
    try { await spawn(divz) } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[[\"user\", \"bang\"], [\"zero_division\", \"division by zero\"]]");
}

#[test]
fn nontransferable_failures_are_atomic() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_local_counter, make_failing_transfer, make_transfer_counter
function ident(x) { return x }
async function atask() { return 1 }
async function main() {
    out = []
    local = make_local_counter(3)
    try { await spawn(ident, local) } catch e { out.append([e.kind, e.message]) }
    t = atask()
    try { await spawn(ident, t) } catch e { out.append([e.kind, e.message]) }
    failing = make_failing_transfer()
    try { await spawn(ident, failing) } catch e { out.append([e.kind, e.message]) }
    // No isolate/task leaked from the failures: a good spawn still works.
    good = make_transfer_counter(5)
    out.append(await spawn(ident, good.get()))
    return out
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"value\", \"cannot transfer host value across isolate boundary\"], [\"value\", \"cannot transfer task across isolate boundary\"], [\"value\", \"transfer boom\"], 5]"
    );
}

#[test]
fn shared_and_transfer_host_policies_across_isolates() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_shared_counter, make_transfer_counter
function shared_work(c) { c.inc(); c.inc(); return c.get() }
function transfer_work(c) { c.inc(); return c.get() }
async function main() {
    s = make_shared_counter(10)
    a = await spawn(shared_work, s)
    b = s.get()
    t = make_transfer_counter(5)
    d = await spawn(transfer_work, t)
    e = t.get()
    return [a, b, d, e]
}
await main()
"#,
    );
    // Shared: same resource (12 seen in parent). Transfer: independent
    // local handle in the child (parent source still 5).
    assert_eq!(v, "[12, 12, 6, 5]");
}

#[test]
fn channel_handles_transfer_as_same_shared_channel() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_channel
function echo(x) { return x }
async function main() {
    ch = make_channel()
    r = await spawn(echo, ch)
    return [r == ch, type(r)]
}
await main()
"#,
    );
    assert_eq!(v, "[true, \"channel\"]");
}

/// Regression (handoff race): a channel created in the child and
/// returned as the spawn result — with no parent wrapper existing
/// before completion — must survive the child interpreter's Drop
/// sweep (which runs before the parent materializes the result):
/// the result snapshot's registered internal edge blocks the sweep,
/// the parent converts it to its one external reference, and the
/// channel stays operable after the child is gone.
#[test]
fn spawn_snapshot_channel_protected_from_parent_sweep_until_child_adopts() {
    let _serial = serial_lock();
    let gate = Arc::new(GateState { open: Mutex::new(false), cv: Condvar::new() });
    *SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(gate.clone());
    let mut interp = repl_interp();
    interp.register_native_module(gate_module()).expect("gate module");
    interp.set_isolate_spawner(Some(Arc::new(GatedSpawner { gate })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.channel import channel
from std.task import yield_now
from myapp.gate import release
async function worker(ch) {
    await ch.send(42)
    return "ok"
}
async function main() {
    tmp = channel(1)
    t = spawn(worker, tmp)
    tmp = none
    for i in range(15) { x = channel(0) }
    await yield_now()
    release()
    out = []
    try { out.append(await t) } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    *SPAWN_GATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    assert_eq!(v, r#"["ok"]"#);
}

#[test]
fn child_created_channel_survives_result_handoff() {
    let _serial = serial_lock();
    clear_created_channels();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_channel
function make() { return make_channel() }
held = await spawn(make)
type(held)
"#,
    );
    assert_eq!(v, "\"channel\"");
    let shared = created_channel_at(0);
    assert!(!shared.is_swept(), "child Drop sweep took the result channel");
    assert_eq!(shared.internal_ref_count(), 0, "internal edge converted exactly once");
    assert_eq!(shared.external_ref_count(), 1, "only the parent wrapper charge remains");

    // Still operable after child exit (buffered capacity 1).
    let snap = TransferSnapshot::from_value(&Value::int(7)).expect("snap");
    assert!(matches!(shared.try_send(snap, false), Ok(levitas_core::TrySend::Committed)));
    match shared.try_receive(false).expect("receive") {
        TryReceive::Received(snapshot) => {
            assert_eq!(snapshot.materialize_default().expect("mat"), Value::int(7));
        }
        _ => panic!("expected buffered message"),
    }

    // Releasing the parent wrapper releases the last charge and sweeps.
    let stmts = parse("held = none\n");
    interp.run_repl(&stmts).expect("release held");
    // Evict the completed spawn task runtime (its cached outcome is
    // the last holder of the parent wrapper), then collect.
    interp.live_task_count();
    let report = interp.collect_channel_graph();
    assert_eq!(report.channels_swept, 1);
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
}

/// Deterministic simulation of the handoff ordering (child Drop
/// strictly before parent adoption): snapshot edges registered by
/// the child keep the channel unswept at external zero; parent
/// conversion charges exactly one external (no adopt double-charge).
#[test]
fn result_snapshot_edges_survive_child_drop_until_conversion() {
    let _serial = serial_lock();
    clear_created_channels();
    let graph = Arc::new(ChannelGraph::new());
    let mut parent = Interpreter::new();
    parent.set_channel_graph(graph.clone());
    let mut child = repl_interp();
    child.set_channel_graph(graph.clone());
    let stmts = parse("from myapp.iso import make_channel\nch = make_channel()\n");
    child.run_repl(&stmts).expect("child creates channel");
    let shared = created_channel_at(0);
    assert_eq!(shared.external_ref_count(), 1, "child creation charge");
    let child_value = child.get_global("ch").expect("child ch");
    let snapshot = TransferSnapshot::from_value(&child_value).expect("result snapshot");
    register_snapshot_internal_edges(&snapshot);
    assert_eq!(shared.internal_ref_count(), 1);
    drop(child_value);
    drop(child);
    assert_eq!(shared.external_ref_count(), 0, "child charge released at drop");
    assert_eq!(shared.internal_ref_count(), 1, "handoff edge still registered");
    assert!(!shared.is_swept(), "guarded sweep must refuse snapshot-held channel");

    let value = snapshot.materialize_default().expect("parent materializes");
    materialize_snapshot_internal_edges(&snapshot);
    parent.note_channel_value(&value);
    assert_eq!(shared.internal_ref_count(), 0);
    assert_eq!(shared.external_ref_count(), 1, "converted exactly once, no double charge");
    assert!(!shared.is_swept());

    drop(value);
    let report = parent.collect_channel_graph();
    assert_eq!(report.channels_swept, 1);
    assert!(shared.is_swept());
}

/// Stale/dropped result path: releasing the registered edges (as
/// `process_external_events` does for stale events and the queue
/// Drop does for unprocessed completions) makes the channel
/// ordinarily sweepable — no leaked internal count.
#[test]
fn dropped_result_snapshot_releases_internal_edges() {
    let _serial = serial_lock();
    clear_created_channels();
    let graph = Arc::new(ChannelGraph::new());
    let mut parent = Interpreter::new();
    parent.set_channel_graph(graph.clone());
    let mut child = repl_interp();
    child.set_channel_graph(graph.clone());
    let stmts = parse("from myapp.iso import make_channel\nch = make_channel()\n");
    child.run_repl(&stmts).expect("child creates channel");
    let shared = created_channel_at(0);
    let child_value = child.get_global("ch").expect("child ch");
    let snapshot = TransferSnapshot::from_value(&child_value).expect("result snapshot");
    register_snapshot_internal_edges(&snapshot);
    drop(child_value);
    drop(child);
    assert!(!shared.is_swept());
    assert_eq!(shared.internal_ref_count(), 1);

    release_snapshot_internal_edges(&snapshot);
    drop(snapshot);
    assert_eq!(shared.internal_ref_count(), 0, "stale release balances registration");
    let report = parent.collect_channel_graph();
    assert_eq!(report.channels_swept, 1);
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
}

#[test]
fn result_local_host_value_fails_transfer_back() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_local_counter
function make_local() { return make_local_counter(1) }
async function main() {
    out = []
    try { await spawn(make_local) } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[[\"value\", \"cannot transfer host value across isolate boundary\"]]");
}

#[test]
fn parallel_isolates_synchronize_through_shared_counter() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // Each worker increments, then blocks until both have incremented.
    // Serial execution would deadlock into the bounded wait timeout.
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_shared_counter
function worker(c) { c.inc(); c.wait_until(2); return c.get() }
async function main() {
    c = make_shared_counter(0)
    a = spawn(worker, c)
    b = spawn(worker, c)
    return [await a, await b, c.get()]
}
await main()
"#,
    );
    assert_eq!(v, "[2, 2, 2]");
}

#[test]
fn nested_isolate_spawn_inside_child() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function inner(x) { return x * 2 }
async function outer(x) {
    t = spawn(inner, x)
    return await t
}
async function main() { return await spawn(outer, 21) }
await main()
"#,
    );
    assert_eq!(v, "42");
}

#[test]
fn spawner_failure_is_atomic_and_hook_counts() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_isolate_spawner(Some(Arc::new(FailSpawner { calls: calls.clone() })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function f() { return 7 }
async function main() {
    out = []
    try { await spawn(f) } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[[\"host\", \"failed to create isolate thread\"]]");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "spawner consulted exactly once");
    // Clearing the intercept restores the default spawner.
    interp.set_isolate_spawner(None);
    let v = eval_repr(
        &mut interp,
        r#"
async function main2() { return await spawn(f) }
await main2()
"#,
    );
    assert_eq!(v, "7");
}

#[test]
fn counting_spawner_intercepts_successful_spawn() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_isolate_spawner(Some(Arc::new(CountingSpawner { calls: calls.clone() })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function f() { return 3 }
async function main() { return await spawn(f) }
await main()
"#,
    );
    assert_eq!(v, "3");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cancel_child_cpu_loop_at_safepoint_and_thread_joined() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel
from myapp.iso import make_shared_counter
function looper(c) {
    c.inc()
    while true { c.inc() }
}
async function main() {
    c = make_shared_counter(0)
    t = spawn(looper, c)
    c.wait_until(1)
    cancel(t)
    out = []
    try { await t } catch e { out.append([e.kind, e.message]) }
    stopped = c.get()
    spin = 0
    while spin < 1000 { spin = spin + 1 }
    return [out, stopped, c.get() == stopped]
}
await main()
"#,
    );
    // The second element is only a progress count; equality with the
    // final read proves the child thread was joined before the parent
    // task completed (counter no longer moves).
    let parsed: Vec<levitas_core::Value> = Vec::new();
    let _ = parsed;
    assert!(v.starts_with("[[[\"cancelled\", \"task cancelled\"]], "), "got {}", v);
    assert!(v.ends_with(", true]"), "child counter must be stable after join: {}", v);
}

#[test]
fn external_cancel_applies_at_await_before_starting_target() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // The child is mid-slice (blocked in a sync native call) when the
    // parent requests cancellation. After the native call returns, the
    // child reaches an await in the same slice; the already-requested
    // external cancellation must be applied there and raise before
    // inner() is started (SPEC 6.7 cancellation point).
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel
from myapp.iso import make_shared_counter
async function inner(log) { log.inc(); return 1 }
async function child(stage, gate, log) {
    stage.inc()
    gate.wait_until(1)
    t = inner(log)
    try { await t } catch e { return [e.kind, e.message] }
    return "not-cancelled"
}
async function main() {
    stage = make_shared_counter(0)
    gate = make_shared_counter(0)
    log = make_shared_counter(0)
    t = spawn(child, stage, gate, log)
    stage.wait_until(1)
    cancel(t)
    gate.set(1)
    out = []
    try { out.append(await t) } catch e { out.append([e.kind, e.message]) }
    return [out, log.get()]
}
await main()
"#,
    );
    assert_eq!(v, "[[[\"cancelled\", \"task cancelled\"]], 0]");
}

#[test]
fn external_cancel_applies_at_channel_send_before_commit() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel
from std.channel import channel
from myapp.iso import make_shared_counter
async function child(stage, gate, ch) {
    stage.inc()
    gate.wait_until(1)
    t = ch.send(7)
    try { await t } catch e { return [e.kind, e.message] }
    return "sent"
}
async function main() {
    stage = make_shared_counter(0)
    gate = make_shared_counter(0)
    ch = channel(1)
    t = spawn(child, stage, gate, ch)
    stage.wait_until(1)
    cancel(t)
    gate.set(1)
    out = []
    try { out.append(await t) } catch e { out.append([e.kind, e.message]) }
    ch.close()
    pair = await ch.receive()
    return [out, pair]
}
await main()
"#,
    );
    assert_eq!(v, "[[[\"cancelled\", \"task cancelled\"]], [false, none]]");
}

#[test]
fn shielded_child_cleanup_completes_despite_cancel() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel, shield
from myapp.iso import make_shared_counter
function cleanup(stage, release) {
    stage.inc()
    spin = 0
    while release.get() == 0 { spin = spin + 1 }
    stage.inc()
    return none
}
async function child_main(stage, release) {
    await shield(cleanup, stage, release)
    return stage.get()
}
async function main() {
    stage = make_shared_counter(0)
    release = make_shared_counter(0)
    t = spawn(child_main, stage, release)
    stage.wait_until(1)
    cancel(t)
    release.set(1)
    out = []
    try { await t } catch e { out.append([e.kind, e.message]) }
    return [out, stage.get()]
}
await main()
"#,
    );
    // Shielded cleanup ran to completion (stage == 2) even though the
    // unshielded child root was cancelled.
    assert_eq!(v, "[[[\"cancelled\", \"task cancelled\"]], 2]");
}

#[test]
fn cancelling_a_waiter_of_isolate_task() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel, spawn as task_spawn
from myapp.iso import make_shared_counter
function looper(c) {
    c.inc()
    while true { c.inc() }
}
async function waiter(t) { return await t }
async function main() {
    c = make_shared_counter(0)
    t = spawn(looper, c)
    w = task_spawn(waiter(t))
    c.wait_until(1)
    cancel(w)
    out = []
    try { await w } catch e { out.append([e.kind, e.message]) }
    cancel(t)
    try { await t } catch e { out.append([e.kind, e.message]) }
    stopped = c.get()
    spin = 0
    while spin < 1000 { spin = spin + 1 }
    return [out, c.get() == stopped]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[[\"cancelled\", \"task cancelled\"], [\"cancelled\", \"task cancelled\"]], true]"
    );
}

#[test]
fn abnormal_scope_close_cancels_isolate_child() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_shared_counter
function looper(c) {
    c.inc()
    while true { c.inc() }
}
async function owner(c) {
    t = spawn(looper, c)
    c.wait_until(1)
    throw "boom"
}
async function main() {
    c = make_shared_counter(0)
    out = []
    try { await owner(c) } catch e { out.append([e.kind, e.message]) }
    stopped = c.get()
    spin = 0
    while spin < 1000 { spin = spin + 1 }
    return [out, c.get() == stopped]
}
await main()
"#,
    );
    assert_eq!(v, "[[[\"user\", \"boom\"]], true]");
}

#[test]
fn unobserved_isolate_error_fails_owner_at_scope_close() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function boom() { throw "bang" }
async function owner() {
    t = spawn(boom)
    return "ok"
}
async function main() {
    out = []
    try { await owner() } catch e { out.append([e.kind, e.message]) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[[\"user\", \"bang\"]]");
}

#[test]
fn repeated_spawn_stress_no_leaked_tasks() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function sq(x) { return x * x }
async function main() {
    total = 0
    i = 0
    while i < 30 {
        total = total + await spawn(sq, i)
        i = i + 1
    }
    return total
}
await main()
"#,
    );
    assert_eq!(v, "8555");
    assert_eq!(interp.live_task_count(), 0, "completed isolate tasks must be evictable");
}

const LEAF: &str = "\
from myapp.isostate import bump, instance\n\
from std.cell import cell\n\
boots = bump()\n\
g = 10\n\
cellbox = cell(0)\n\
function info() { return [boots, instance, g, cellbox.get()] }\n\
function set_g(v) { g = v }\n\
function cell_set(v) { cellbox.set(v) }\n";

#[test]
fn module_env_transfer_fresh_native_no_top_level_rerun() {
    let _serial = serial_lock();
    let boots_before = BOOT_CALLS.load(Ordering::SeqCst);
    let (_project, interp) = run_project(
        "module-transfer",
        &[
            ("leaf.lv", LEAF),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
async function main() {\n\
    parent_info = [leaf.info()[0], leaf.info()[1]]\n\
    info = await spawn(leaf.info)\n\
    a = await spawn(leaf.set_g, 555)\n\
    b = await spawn(leaf.cell_set, 777)\n\
    return [parent_info, info, leaf.g, leaf.cellbox.get()]\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    let boots_after = BOOT_CALLS.load(Ordering::SeqCst);
    assert_eq!(boots_after, boots_before + 1, "leaf top-level ran once (parent only)");
    // [parent boots, parent instance], [child boots, child instance, child g,
    // child cell], parent g, parent cell. Child boots copied (no re-run),
    // child instance freshly initialized (parent + 1), child mutations of
    // leaf globals/cells do not leak back.
    let items = result.as_list().expect("result list");
    assert_eq!(items.len(), 4);
    let parent_info = items[0].as_list().expect("parent info");
    let child_info = items[1].as_list().expect("child info");
    assert_eq!(parent_info[0], child_info[0], "boots copied without re-running top-level");
    assert_eq!(
        child_info[1].as_i64().unwrap(),
        parent_info[1].as_i64().unwrap() + 1,
        "child native instance freshly initialized"
    );
    assert_eq!(child_info[2], Value::int(10));
    assert_eq!(child_info[3], Value::int(0));
    assert_eq!(items[2], Value::int(10), "parent leaf.g unchanged by child");
    assert_eq!(items[3], Value::int(0), "parent leaf cell unchanged by child");
}

#[test]
fn unrelated_module_with_local_does_not_block_spawn() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "unrelated",
        &[
            ("good.lv", "export_val = 7\nfunction f(x) { return x + export_val }\n"),
            (
                "bad.lv",
                "from myapp.iso import make_local_counter\nbad = make_local_counter(1)\nfunction get_bad() { return bad }\n",
            ),
            (
                "main.lv",
                "\
import good\n\
import bad\n\
from std.isolate import spawn\n\
async function main() {\n\
    out = []\n\
    try { await spawn(bad.get_bad) } catch e { out.append([e.kind, e.message]) }\n\
    out.append(await spawn(good.f, 35))\n\
    return out\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    let items = result.as_list().expect("result list");
    assert_eq!(items[0].as_list().unwrap()[0], Value::str("value"));
    assert_eq!(
        items[0].as_list().unwrap()[1],
        Value::str("cannot transfer host value across isolate boundary")
    );
    assert_eq!(items[1], Value::int(42), "unrelated bad module must not block good spawn");
}

#[test]
fn module_namespace_as_data_is_rejected() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "namespace-data",
        &[
            ("leaf.lv", "value = 1\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
function ident(x) { return x }\n\
async function main() {\n\
    out = []\n\
    try { await spawn(ident, leaf) } catch e { out.append([e.kind, e.message]) }\n\
    return out\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    let items = result.as_list().expect("result list");
    let first = items[0].as_list().expect("error pair");
    assert_eq!(first[0], Value::str("value"));
    assert_eq!(first[1], Value::str("cannot transfer module namespace across isolate boundary"));
}

#[test]
fn child_inherits_thread_safe_stdio_and_script_args() {
    let _serial = serial_lock();
    struct CaptureStdio {
        out: Arc<Mutex<Vec<u8>>>,
    }
    impl levitas_core::host::ScriptStdio for CaptureStdio {
        fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> {
            Ok(0)
        }
        fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
            use std::io::Write as _;
            self.out.lock().unwrap().write_all(text.as_bytes())
        }
        fn flush(&mut self) -> Result<(), std::io::Error> {
            Ok(())
        }
    }
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut interp = repl_interp();
    interp.set_script_args(vec!["a".to_string(), "b".to_string()]);
    interp.set_stdio_send(Box::new(CaptureStdio { out: out.clone() }));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function say() { print("child"); return args() }
async function main() {
    print("parent")
    return await spawn(say)
}
await main()
"#,
    );
    assert_eq!(v, "[\"a\", \"b\"]", "child inherits script args");
    let text = String::from_utf8(out.lock().unwrap().clone()).expect("utf8 output");
    assert!(text.contains("parent"), "parent print captured: {:?}", text);
    assert!(text.contains("child"), "child print inherits stdio: {:?}", text);
}
#[test]
fn returned_record_and_enum_rebind_to_parent_type_identity() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
record Point { x, y }
enum Color { Red, Green }
function make_point() { return Point { x: 1, y: 2 } }
function make_color() { return Color.Red }
async function main() {
    p = await spawn(make_point)
    c = await spawn(make_color)
    return [p == Point { x: 1, y: 2 }, c == Color.Red]
}
await main()
"#,
    );
    assert_eq!(v, "[true, true]");
}
#[test]
fn returned_many_record_and_enum_types_rebind_to_parent_identities() {
    let _serial = serial_lock();
    // Structural scaling (issue #62): 128 distinct record types and
    // 128 distinct enum types (256 total) cross the isolate boundary
    // in one result. Record/enum equality is allocation identity
    // (Rc::ptr_eq on the type), so whole-list equality against
    // parent-constructed values proves every type rebound to its
    // parent allocation through the hash-keyed registry. No timing
    // assertion (flaky); at this size the former quadratic registry
    // build and per-node linear resolver scans would each perform
    // 256*256 key/variant comparisons.
    let mut interp = repl_interp();
    let mut decls = String::new();
    let mut values = String::new();
    for i in 0..128 {
        decls.push_str(&format!("record R{i} {{ x, y }}\n"));
        decls.push_str(&format!("enum E{i} {{ A, B {{ x }} }}\n"));
        if i > 0 {
            values.push_str(", ");
        }
        values.push_str(&format!("R{i} {{ x: {i}, y: {i} }}"));
        values.push_str(", ");
        if i % 2 == 0 {
            values.push_str(&format!("E{i}.A"));
        } else {
            values.push_str(&format!("E{i}.B {{ x: {i} }}"));
        }
    }
    let src = format!(
        "from std.isolate import spawn\n{decls}function make_all() {{ return [{values}] }}\nasync function main() {{\n    got = await spawn(make_all)\n    exp = make_all()\n    return [got == exp, got[0].x, got[2].x]\n}}\nawait main()\n"
    );
    let v = eval_repr(&mut interp, &src);
    assert_eq!(v, "[true, 0, 1]");
}
#[test]
fn returned_enum_same_variants_different_names_stay_distinct() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
enum E1 { A, B { x } }
enum E2 { A, B { x } }
function make1() { return E1.B { x: 1 } }
function make2() { return E2.B { x: 1 } }
async function main() {
    r1 = await spawn(make1)
    r2 = await spawn(make2)
    return [r1 == E1.B { x: 1 }, r2 == E2.B { x: 1 }, r1 == r2]
}
await main()
"#,
    );
    assert_eq!(v, "[true, true, false]");
}
#[test]
fn returned_enum_same_name_different_variants_stay_distinct() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "enum-same-name",
        &[
            ("c.lv", "enum Kind { A }\nfunction make() { return Kind.A }\n"),
            (
                "d.lv",
                "enum Kind { A, B }\nfunction make() { return Kind.B }\n",
            ),
            (
                "main.lv",
                "import c\nimport d\nfrom std.isolate import spawn\nasync function main() {\n    rc = await spawn(c.make)\n    rd = await spawn(d.make)\n    return [rc == c.Kind.A, rd == d.Kind.B, rc == d.Kind.A]\n}\nresult = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "[true, true, false]");
}
#[test]
fn duplicate_record_declarations_dedupe_to_first_destination_identity() {
    let _serial = serial_lock();
    // Modules a and b each declare a distinct record Point { x, y }
    // allocation with the same nominal key; a also binds the alias
    // PointAlias to its Point. Registry traversal encounters a's
    // declaration first (module load order), so values from BOTH
    // modules must rebind to a's allocation: equality is Rc identity,
    // and a keep-last hash insertion would fail the from_b check.
    let (_project, interp) = run_project(
        "duplicate-point",
        &[
            (
                "a.lv",
                "record Point { x, y }\nPointAlias = Point\nfunction make() { return Point { x: 1, y: 2 } }\n",
            ),
            (
                "b.lv",
                "record Point { x, y }\nfunction make() { return Point { x: 1, y: 2 } }\n",
            ),
            (
                "main.lv",
                "import a\nimport b\nfrom std.isolate import spawn\nasync function main() {\n    from_a = await spawn(a.make)\n    from_b = await spawn(b.make)\n    direct = a.Point { x: 1, y: 2 }\n    return [from_a == direct, from_b == direct, from_a == from_b]\n}\nresult = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "[true, true, true]");
}
#[test]
fn cancel_child_awaiting_gated_nested_isolate_no_lost_wake() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // Regression (PR #30 review): B (child) root is suspended awaiting
    // nested isolate C, so B's scheduler blocks on its insertion
    // queue with an empty ready queue. Cancelling B from the parent
    // must wake B (even though the request can land between B's
    // cancellation check and its wait), B must cancel C, C's finally
    // must run, and both threads must join before the parent task
    // completes. The bounded wait turns a lost wake into a failed
    // assertion (gate released as cleanup) instead of a hang.
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel
from myapp.iso import make_shared_counter
function looper(stage, gate, stopped) {
    stage.inc()
    spin = 0
    try {
        while gate.get() == 0 { spin = spin + 1 }
    } finally {
        stopped.inc()
    }
}
async function outer(stage, gate, stopped) {
    t = spawn(looper, stage, gate, stopped)
    return await t
}
async function main() {
    stage = make_shared_counter(0)
    gate = make_shared_counter(0)
    stopped = make_shared_counter(0)
    tb = spawn(outer, stage, gate, stopped)
    stage.wait_until(1)
    cancel(tb)
    released = stopped.wait_until_timeout(1, 5000)
    if released == false { gate.set(1) }
    out = []
    try { await tb } catch e { out.append([e.kind, e.message]) }
    stopped_now = stopped.get()
    spin = 0
    while spin < 1000 { spin = spin + 1 }
    return [released, out, stopped_now, stopped.get() == stopped_now]
}
await main()
"#,
    );
    assert_eq!(v, "[true, [[\"cancelled\", \"task cancelled\"]], 1, true]");
}

#[test]
fn inherited_pending_at_spawn_cancels_child_without_running_body() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // A task with a pending cancellation request spawns an isolate:
    // the child root inherits the request and completes cancelled
    // at its first slice without running the callable body.
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel, yield_now
from std.cell import cell
from myapp.iso import make_shared_counter
function side_effect(c) { c.inc(); return 1 }
holder = cell(none)
async function victim(c) {
    cancel(holder.get())
    try { await yield_now() } catch e { caught = e.kind }
    holder.set(none)
    t = spawn(side_effect, c)
    out = []
    try { await t } catch e2 { out.append([e2.kind, e2.message]) }
    out.append(c.get())
    return out
}
async function main() {
    c = make_shared_counter(0)
    v = victim(c)
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled\", \"task cancelled\"], 0]");
}
#[test]
fn spawn_returned_function_rebinds_to_parent_module() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // Child creates a closure over a copied module global; the returned
    // function must execute in the parent against the parent's global.
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
base = 100
function make_adder(v) { return function(x) { return x + v + base } }
async function main() {
    adder = await spawn(make_adder, 5)
    return adder(37)
}
await main()
"#,
    );
    assert_eq!(v, "142");
}
#[test]
fn spawn_returned_named_function_is_parent_binding() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // A named module function returned from a child isolate resolves
    // through the parent's module environment: the returned handle
    // is identical to the parent's own binding and reads the
    // parent's globals (same transfer semantics as channel sends).
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
base = 100
function addbase(x) { return x + base }
function maker() { return addbase }
async function main() {
    f = await spawn(maker)
    return [f == addbase, f(37)]
}
await main()
"#,
    );
    assert_eq!(v, "[true, 137]");
}

#[test]
fn child_panic_is_contained_as_host_error() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    // A panicking native function in the child must not hang the
    // parent on its insertion queue: the child thread contains the
    // unwind and delivers a catchable host error outcome.
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import panicker
function ok(x) { return x + 1 }
async function main() {
    out = []
    try { await spawn(panicker) } catch e { out.append([e.kind, e.message]) }
    out.append(await spawn(ok, 41))
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[[\"host\", \"isolate panicked\"], 42]");
    assert_eq!(interp.live_task_count(), 0, "panicked child must not leak its parent task");
}

#[test]
fn cancel_child_waiting_on_channel_receive() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from std.task import cancel
from std.channel import channel
from myapp.iso import make_shared_counter
async function child(stage, ch, stopped) {
    stage.inc()
    try { await ch.receive() } finally { stopped.inc() }
    return "got"
}
async function main() {
    ch = channel(1)
    stage = make_shared_counter(0)
    stopped = make_shared_counter(0)
    t = spawn(child, stage, ch, stopped)
    stage.wait_until(1)
    cancel(t)
    released = stopped.wait_until_timeout(1, 5000)
    if released == false { await ch.send("x") }
    out = []
    try { await t } catch e { out.append([e.kind, e.message]) }
    return [released, out, stopped.get()]
}
await main()
"#,
    );
    // The child's finally ran promptly on external cancellation,
    // without a message ever being sent.
    assert_eq!(v, "[true, [[\"cancelled\", \"task cancelled\"]], 1]");
}

#[test]
fn function_sent_over_channel_from_child_rebinds_before_completion() {
    let _serial = serial_lock();
    // Regression: predicted module aliases recorded at spawn time
    // must map the child's module ids back to the parent's source
    // modules. With both directions inserted into one key space a
    // later source id overwrote an earlier predicted child id and
    // this closure (defined in the entry module) rebound to the
    // wrong module, failing with an undefined-variable error when
    // the parent called it before the completion event landed.
    let (_project, interp) = run_project(
        "chanfn-child",
        &[
            ("leaf.lv", "base = 1000\nfunction leaf_base() { return base }\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
from std.channel import channel\n\
from myapp.iso import make_shared_counter\n\
base = 7\n\
ch = channel(1)\n\
gate = make_shared_counter(0)\n\
async function sender() {\n\
    await ch.send(function(x) { return x + base + leaf.base })\n\
    gate.wait_until(1)\n\
    return none\n\
}\n\
async function main() {\n\
    t = spawn(sender)\n\
    r = await ch.receive()\n\
    got = r[1](5)\n\
    gate.set(1)\n\
    await t\n\
    return [got, base, leaf.base]\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "[1012, 7, 1000]");
}

#[test]
fn function_sent_over_channel_to_child_rebinds_parent_modules() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "chanfn-parent",
        &[
            ("leaf.lv", "base = 1000\nfunction leaf_base() { return base }\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.channel import channel\n\
from std.isolate import spawn\n\
base = 7\n\
async function child(ch) {\n\
    r = await ch.receive()\n\
    return r[1](5)\n\
}\n\
async function main() {\n\
    ch = channel(1)\n\
    await ch.send(function(x) { return x + base + leaf.base })\n\
    return await spawn(child, ch)\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "1012");
}

#[test]
fn module_global_snapshot_is_taken_at_spawn_time() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "snapshot-timing",
        &[
            ("leaf.lv", "g = 10\nfunction read_g() { return g }\nfunction set_g(v) { g = v }\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
from myapp.iso import make_shared_counter\n\
gate = make_shared_counter(0)\n\
async function gated() {\n\
    gate.wait_until(1)\n\
    return leaf.read_g()\n\
}\n\
function set_leaf(v) { leaf.set_g(v) }\n\
async function main() {\n\
    t = spawn(gated)\n\
    set_leaf(999)\n\
    gate.set(1)\n\
    return await t\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    // The child copied leaf.g at spawn time; the parent's later
    // top-level write (999) is not visible to it, and the parent
    // keeps its own updated value.
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "10");
}

#[test]
fn namespace_as_data_in_module_global_and_capture_rejected() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "ns-global-capture",
        &[
            ("leaf.lv", "value = 1\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
holder = leaf\n\
function get_holder() { return holder }\n\
function make_capture() { return function() { return holder } }\n\
async function main() {\n\
    out = []\n\
    try { await spawn(get_holder) } catch e { out.append([e.kind, e.message]) }\n\
    try { await spawn(make_capture()) } catch e { out.append([e.kind, e.message]) }\n\
    return out\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    let items = result.as_list().expect("result list");
    assert_eq!(items.len(), 2);
    for item in &items {
        let pair = item.as_list().expect("error pair");
        assert_eq!(pair[0], Value::str("value"));
        assert_eq!(
            pair[1],
            Value::str("cannot transfer module namespace across isolate boundary")
        );
    }
}

#[test]
fn namespace_in_channel_message_rejected() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "ns-channel",
        &[
            ("leaf.lv", "value = 1\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.channel import channel\n\
async function main() {\n\
    ch = channel(1)\n\
    out = []\n\
    try { await ch.send(leaf) } catch e { out.append([e.kind, e.message]) }\n\
    try { await ch.send([leaf]) } catch e { out.append([e.kind, e.message]) }\n\
    return out\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(
        result.repr(),
        "[[\"value\", \"cannot transfer module namespace across isolate boundary\"], [\"value\", \"cannot transfer module namespace across isolate boundary\"]]"
    );
}

#[test]
fn transfer_restore_failure_fails_spawn_and_leaves_source_intact() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_isolate_spawner(Some(Arc::new(CountingSpawner { calls: calls.clone() })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_restorefail_counter
function ident(x) { return x.get() }
async function main() {
    h = make_restorefail_counter(9)
    out = []
    t = none
    try { t = spawn(ident, h) } catch e { out.append([e.kind, e.message]) }
    return [out, t == none, h.get()]
}
await main()
"#,
    );
    assert_eq!(v, "[[[\"value\", \"restore boom\"]], true, 9]");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "restore failure must not create a thread");
}

#[test]
fn shared_host_callback_stays_origin_bound_across_isolates() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_callback_holder
function child(h) { return h.invoke() }
async function main() {
    h = make_callback_holder()
    h.store(() => 5)
    parent = h.invoke()
    child_out = ""
    try {
        r = await spawn(child, h)
        child_out = "ok:" + string(r)
    } catch e {
        child_out = e.kind + ":" + e.message
    }
    return [parent, child_out]
}
await main()
"#,
    );
    assert_eq!(v, "[5, \"host:callback belongs to a different interpreter\"]");
}

#[test]
fn shared_host_identity_equality_and_map_key_across_isolates() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_shared_counter
function work(a, b) {
    m = {a: "A"}
    return [a == b, m.get(b), a]
}
async function main() {
    s = make_shared_counter(3)
    r = await spawn(work, s, s)
    return [r[0], r[1], r[2] == s, type(r[2])]
}
await main()
"#,
    );
    assert_eq!(v, "[true, \"A\", true, \"host\"]");
}

#[test]
fn shared_host_async_method_runs_in_child_isolate() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import make_shared_counter
async function work(s) {
    s.inc()
    return await s.fetch_now()
}
async function main() {
    s = make_shared_counter(10)
    got = await spawn(work, s)
    return [got, s.get()]
}
await main()
"#,
    );
    assert_eq!(v, "[11, 11]");
}

#[test]
fn spawn_async_native_callable() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.iso import async_inc
async function main() { return await spawn(async_inc, 41) }
await main()
"#,
    );
    assert_eq!(v, "42");
}

#[test]
fn native_cell_constant_is_fresh_per_child() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    interp.register_native_module(cell_consts_module()).expect("cell consts");
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.cellconsts import box
function read_box() { return box.get() }
function bump_box() { box.set(99); return box.get() }
async function main() {
    out = []
    out.append(await spawn(bump_box))
    out.append(box.get())
    out.append(await spawn(read_box))
    return out
}
await main()
"#,
    );
    // Each child materializes its own copy of the declared cell
    // constant: the child's write is visible inside that child
    // only, and the next child (and the parent) still see 5.
    assert_eq!(v, "[99, 5, 5]");
}

#[test]
fn native_local_constant_fails_spawn_atomically_before_thread_creation() {
    let _serial = serial_lock();
    // `good` lives in its own module that does not import the bad
    // constants module, so its spawn is reachable-only and succeeds.
    let project = TempProject::new("badconsts-atomic");
    project.write("good.lv", "function seven() { return 7 }\n");
    project.write(
        "main.lv",
        "\
import good\n\
from std.isolate import spawn\n\
from myapp.badconsts import thing, box\n\
function read_thing() { return thing.get() }\n\
function read_box() { return box.get() }\n\
async function main() {\n\
    out = []\n\
    try { await spawn(read_thing) } catch e { out.append([e.kind, e.message]) }\n\
    try { await spawn(read_box) } catch e { out.append([e.kind, e.message]) }\n\
    out.append(await spawn(good.seven))\n\
    return out\n\
}\n\
result = await main()\n",
    );
    let mut interp = repl_interp();
    interp.register_native_module(bad_consts_module()).expect("bad consts");
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_isolate_spawner(Some(Arc::new(CountingSpawner { calls: calls.clone() })));
    interp.set_project_root(project.dir.clone());
    interp.run_entry_file(&project.entry()).expect("entry should run");
    let v = interp.get_global("result").expect("result global").repr();
    // A declared Local constant of a referenced native module
    // cannot be snapshot for the child descriptor: the spawn fails
    // atomically at prepare time with the exact transfer error and
    // the spawner is never consulted for those attempts.
    assert_eq!(
        v,
        "[[\"value\", \"cannot transfer host value across isolate boundary\"], [\"value\", \"cannot transfer host value across isolate boundary\"], 7]"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "only the good spawn created a thread");
}

#[test]
fn grandchild_native_instance_freshly_initialized() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
from myapp.isostate import instance
async function inner() { return instance }
async function outer() {
    child_inst = instance
    grand = await spawn(inner)
    return [child_inst, grand]
}
async function main() {
    parent_inst = instance
    r = await spawn(outer)
    return [parent_inst, r[0], r[1]]
}
await main()
"#,
    );
    let items: Vec<i64> = v
        .trim_matches(|c| c == '[' || c == ']')
        .split(", ")
        .map(|p| p.parse().expect("instance numbers"))
        .collect();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1], items[0] + 1, "child native instance freshly initialized");
    assert_eq!(items[2], items[0] + 2, "grandchild native instance freshly initialized");
}

#[test]
fn cross_module_cell_aliasing_inside_child() {
    let _serial = serial_lock();
    // Note: bare assignment inside a function writes a local
    // (SPEC 6.4), so cross-module mutation is observed through the
    // copied cell: set via leaf functions through mid's namespace
    // import, read back through the same copied leaf environment.
    let (_project, interp) = run_project(
        "cross-cell",
        &[
            (
                "leaf.lv",
                "from std.cell import cell\nbox = cell(0)\nfunction set_box(v) { box.set(v) }\nfunction get_box() { return box.get() }\n",
            ),
            (
                "mid.lv",
                "import leaf\nfunction work(v) { leaf.set_box(v); return leaf.get_box() }\nfunction read() { return leaf.get_box() }\n",
            ),
            (
                "main.lv",
                "\
import leaf\n\
import mid\n\
from std.isolate import spawn\n\
async function main() {\n\
    r = await spawn(mid.work, 77)\n\
    parent_after = leaf.get_box()\n\
    leaf.set_box(5)\n\
    r2 = await spawn(mid.read)\n\
    return [r, parent_after, r2, leaf.get_box()]\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "[77, 0, 5, 5]");
}

#[test]
fn result_namespace_rejected_and_returned_task_adopted() {
    let _serial = serial_lock();
    let (_project, interp) = run_project(
        "result-ns-task",
        &[
            ("leaf.lv", "value = 1\n"),
            (
                "main.lv",
                "\
import leaf\n\
from std.isolate import spawn\n\
function get_ns() { return leaf }\n\
async function atask() { return 1 }\n\
function get_task() { return atask() }\n\
async function main() {\n\
    out = []\n\
    try { await spawn(get_ns) } catch e { out.append([e.kind, e.message]) }\n\
    out.append(await spawn(get_task))\n\
    return out\n\
}\n\
result = await main()\n",
            ),
        ],
    );
    let result = interp.get_global("result").expect("result global");
    assert_eq!(
        result.repr(),
        "[[\"value\", \"cannot transfer module namespace across isolate boundary\"], 1]"
    );
}

#[test]
fn root_uncaught_unobserved_isolate_error_is_reported() {
    let _serial = serial_lock();
    let project = TempProject::new("root-uncaught");
    project.write(
        "main.lv",
        "from std.isolate import spawn\nfunction boom() { throw \"rootbang\" }\nt = spawn(boom)\n",
    );
    let mut interp = repl_interp();
    interp.set_project_root(project.dir.clone());
    let err = interp.run_entry_file(&project.entry()).expect_err("root must fail");
    assert!(err.to_string().contains("rootbang"), "{}", err);
}

#[test]
fn nested_spawn_inherits_custom_spawner() {
    let _serial = serial_lock();
    let mut interp = repl_interp();
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_isolate_spawner(Some(Arc::new(CountingSpawner { calls: calls.clone() })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function inner(x) { return x * 2 }
async function outer(x) { return await spawn(inner, x) }
async function main() { return await spawn(outer, 21) }
await main()
"#,
    );
    assert_eq!(v, "42");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "child config inherits the spawner intercept");
}

#[test]
fn child_spawn_rejects_non_send_stdio_atomically() {
    let _serial = serial_lock();
    struct RcStdio {
        out: Rc<RefCell<Vec<u8>>>,
    }
    impl levitas_core::host::ScriptStdio for RcStdio {
        fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> {
            Ok(0)
        }
        fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
            use std::io::Write as _;
            self.out.borrow_mut().write_all(text.as_bytes())
        }
        fn flush(&mut self) -> Result<(), std::io::Error> {
            Ok(())
        }
    }
    // Rc-based stdio is !Send and cannot cross to the child thread;
    // spawn must fail atomically instead of silently substituting
    // different handles (SPEC 10.7 child configuration inheritance).
    let captured = Rc::new(RefCell::new(Vec::new()));
    let mut interp = repl_interp();
    let calls = Arc::new(AtomicUsize::new(0));
    interp.set_stdio(Box::new(RcStdio { out: captured.clone() }));
    interp.set_isolate_spawner(Some(Arc::new(CountingSpawner { calls: calls.clone() })));
    let v = eval_repr(
        &mut interp,
        r#"
from std.isolate import spawn
function say() { print("child-out"); return 7 }
async function main() {
    print("parent-out")
    out = []
    t = none
    try { t = spawn(say) } catch e { out.append([e.kind, e.message]) }
    return [out, t == none]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[[\"host\", \"standard I/O is not thread-safe and cannot be inherited by a child isolate\"]], true]"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "stdio failure must be atomic before thread creation");
    let text = String::from_utf8(captured.borrow().clone()).expect("utf8");
    assert!(text.contains("parent-out"), "parent stdio captured: {:?}", text);
    assert!(!text.contains("child-out"), "fallback must not print to process stdio: {:?}", text);
}