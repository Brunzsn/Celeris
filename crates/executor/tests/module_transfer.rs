#![forbid(unsafe_code)]

//! Reachable module-environment transfer (SPEC 10.7) exercised through
//! the in-process destination API: prepare in the source interpreter,
//! materialize into a fresh destination interpreter (Wave 4 replaces
//! the fresh interpreter with a threaded child isolate), and call the
//! transferred callable there.

use levitas_core::host::{
    AsyncNativeStart, HostContext, HostDescriptor, HostError, HostType, NativeExport,
    NativeModule, NativeResult,
};
use levitas_core::{Arity, ChannelShared, HostError as CoreHostError, Value};
use levitas_executor::{FreshInterpreterTransfer, Interpreter, PreparedModuleTransfer};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

static COUNTER: AtomicUsize = AtomicUsize::new(0);
static BOOT_CALLS: AtomicUsize = AtomicUsize::new(0);
static STATE_INIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static UNUSED_INIT_CALLS: AtomicUsize = AtomicUsize::new(0);

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

// ---- native test modules ---------------------------------------------------

fn bump_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let n = BOOT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    Ok(Value::int(n as i64))
}

fn add1_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args[0].as_i64()? + 1))
}

fn async_echo_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    Ok(AsyncNativeStart::Ready(Ok(Value::int(args[0].as_i64()?))))
}

fn state_init_hook(_ctx: &mut dyn HostContext) -> Result<Vec<NativeExport>, HostError> {
    let n = STATE_INIT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    Ok(vec![
        NativeExport::constant("instance", Value::int(n as i64)),
        NativeExport::function("add1", Arity::Exact(1), add1_fn),
        NativeExport::function("bump", Arity::Exact(0), bump_fn),
        NativeExport::async_function("async_echo", Arity::Exact(1), async_echo_fn),
    ])
}

fn unused_init_hook(_ctx: &mut dyn HostContext) -> Result<Vec<NativeExport>, HostError> {
    UNUSED_INIT_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(vec![NativeExport::constant("x", Value::int(1))])
}

fn state_module() -> NativeModule {
    NativeModule::new("myapp.state").init(state_init_hook)
}

fn unused_module() -> NativeModule {
    NativeModule::new("myapp.unused").init(unused_init_hook)
}

// Minimal Local host type (default transfer policy: rejected).
struct Counter {
    value: RefCell<i64>,
}

fn counter_display(c: &Counter) -> String {
    format!("<counter {}>", c.value.borrow())
}
fn counter_get(_ctx: &mut dyn HostContext, c: &Counter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn counter_value_prop(_ctx: &mut dyn HostContext, c: &Counter) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn make_counter_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    let desc = HostType::<Counter>::new("counter")
        .display(counter_display)
        .read_only_method("get", Arity::Exact(0), counter_get)
        .property("value", counter_value_prop)
        .build()?;
    desc.wrap(Counter { value: RefCell::new(n) })
}

fn counter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<Counter>::new("counter")
        .display(counter_display)
        .read_only_method("get", Arity::Exact(0), counter_get)
        .property("value", counter_value_prop)
        .build()
}

// Channel probe: creates one real channel per call, remembered here
// so tests can assert the exact external-reference counts in source
// and destination isolates.
static CHANPROBE_CREATED: Mutex<Vec<Arc<ChannelShared>>> = Mutex::new(Vec::new());

fn make_probe_channel_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let shared = Arc::new(ChannelShared::new_with_capacity(4242, 1));
    CHANPROBE_CREATED.lock().unwrap_or_else(|e| e.into_inner()).push(shared.clone());
    Ok(Value::channel_with_shared(shared))
}

fn chanprobe_module() -> NativeModule {
    NativeModule::new("myapp.chanprobe")
        .function("make_channel", Arity::Exact(0), make_probe_channel_fn)
}

fn chanprobe_created(index: usize) -> Arc<ChannelShared> {
    CHANPROBE_CREATED.lock().unwrap_or_else(|e| e.into_inner())[index].clone()
}

fn hosts_module() -> NativeModule {
    NativeModule::new("myapp.hosts")
        .function("make_counter", Arity::Range(0, Some(1)), make_counter_fn)
        .host_type(counter_descriptor().expect("valid counter descriptor"))
}

fn bad_consts_module() -> NativeModule {
    let thing = counter_descriptor()
        .expect("counter descriptor")
        .wrap(Counter { value: RefCell::new(41) })
        .expect("local constant wrap");
    NativeModule::new("myapp.badconsts").constant("thing", thing)
}
// ---- harness ----------------------------------------------------------------

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-modtransfer-{}-{}-{}", std::process::id(), name, n));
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

fn run_project(name: &str, files: &[(&str, &str)], configure: impl Fn(&mut Interpreter)) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    configure(&mut interp);
    interp.run_entry_file(&project.entry()).expect("entry should run");
    (project, interp)
}

fn global(interp: &Interpreter, name: &str) -> Value {
    interp.get_global(name).unwrap_or_else(|| panic!("no global {}", name))
}

fn call(interp: &mut Interpreter, func: &Value, args: &[Value]) -> Value {
    interp.call_function(func, args).expect("call should succeed")
}

fn dest_call(fresh: &mut FreshInterpreterTransfer, args: &[Value]) -> Value {
    let callable = fresh.callable().clone();
    fresh.interpreter().call_function(&callable, args).expect("dest call should succeed")
}

fn dest_call_err(fresh: &mut FreshInterpreterTransfer, args: &[Value]) -> CoreHostError {
    let callable = fresh.callable().clone();
    fresh.interpreter().call_function(&callable, args).expect_err("dest call should fail")
}

fn prepare_err(interp: &Interpreter, callable: &Value, args: &[Value]) -> CoreHostError {
    interp.prepare_module_transfer(callable, args).expect_err("prepare should fail")
}

const LEAF: &str = "\
from myapp.state import bump\n\
boots = bump()\n\
base = 40\n\
record Point { x, y }\n\
function get_boots() { return boots }\n\
function add_base(v) { return base + v }\n\
function make_adder(v) { return function(x) { return x + v + base } }\n\
function leaf_point() { return Point { x: 1, y: 2 } }\n";

const MID: &str = "\
import leaf\n\
from leaf import add_base\n\
mid_base = 2\n\
function via_leaf(v) { return leaf.add_base(v) + mid_base }\n\
function via_import(v) { return add_base(v) * 10 }\n\
function build(v) { return leaf.make_adder(v) }\n";

const MAIN_CLOSURE: &str = "\
import mid\n\
import leaf\n\
import leaf as leaf2\n\
function entry(v) { return mid.via_leaf(v) + mid.via_import(v) }\n\
adder = mid.build(10)\n\
function run_adder(x) { return adder(x) }\n\
function point_ok() { return leaf.leaf_point() == leaf.Point { x: 1, y: 2 } }\n\
function ns_eq() { return leaf == leaf2 }\n\
function mutate_leaf() { leaf.base = 999 }\n";

#[test]
fn import_closure_rebinding_closures_top_level_and_records() {
    let _serial = serial_lock();
    let boots_before = BOOT_CALLS.load(Ordering::SeqCst);
    let (_project, mut source) = run_project(
        "closure",
        &[("leaf.lv", LEAF), ("mid.lv", MID), ("main.lv", MAIN_CLOSURE)],
        |i| {
            i.register_native_module(state_module()).expect("register state");
        },
    );
    let boots_after_run = BOOT_CALLS.load(Ordering::SeqCst);
    assert_eq!(boots_after_run, boots_before + 1, "leaf top level ran once in source");

    let leaf_ns = source.load_module_by_name("leaf").expect("leaf namespace");
    let get_boots = source.module_export(&leaf_ns, "get_boots").expect("get_boots export");
    assert_eq!(call(&mut source, &get_boots, &[]), Value::int(boots_before as i64 + 1));

    // Entry function: defining module main, imports mid (namespace and
    // from-import) and leaf; leaf reads its own globals in destination.
    let entry = global(&source, "entry");
    let prepared = source
        .prepare_module_transfer(&entry, &[Value::int(5)])
        .expect("prepare entry");
    assert!(prepared.included_displays().contains(&"leaf"));
    assert!(prepared.included_displays().contains(&"mid"));
    assert!(prepared.included_displays().contains(&"main"));
    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&entry, &[Value::int(5)], |i| {
            i.register_native_module(state_module()).expect("register state in dest");
        })
        .expect("transfer entry");
    assert_eq!(dest_call(&mut fresh, &[Value::int(5)]), Value::int(497));

    // Fresh frozen namespace aliases in the destination.
    let dest_leaf_ns = fresh.transfer().namespace_by_display("leaf").expect("dest leaf ns").clone();
    assert_ne!(dest_leaf_ns, leaf_ns, "destination namespace is a distinct isolate alias");
    assert_eq!(dest_leaf_ns.to_string(), "<module leaf>");
    assert_eq!(
        fresh.interpreter().module_export(&dest_leaf_ns, "base").expect("dest base"),
        Value::int(40)
    );

    // Destination functions resolve imported bindings and namespaces.
    for (name, args, expected) in [
        ("run_adder", vec![Value::int(1)], Value::int(51)),
        ("point_ok", vec![], Value::Bool(true)),
        ("ns_eq", vec![], Value::Bool(true)),
    ] {
        let func = global(&source, name);
        let mut dest = source
            .transfer_call_to_fresh_interpreter(&func, &args, |i| {
                i.register_native_module(state_module()).expect("register state in dest");
            })
            .expect("transfer helper");
        assert_eq!(dest_call(&mut dest, &args), expected, "{}", name);
    }

    // Copying did not re-execute leaf top level, and the destination
    // namespace is read-only.
    assert_eq!(BOOT_CALLS.load(Ordering::SeqCst), boots_after_run, "no dest top-level execution");
    let mutate = global(&source, "mutate_leaf");
    let mut dest = source
        .transfer_call_to_fresh_interpreter(&mutate, &[], |i| {
            i.register_native_module(state_module()).expect("register state in dest");
        })
        .expect("transfer mutate");
    let err = dest_call_err(&mut dest, &[]);
    assert!(err.message().contains("read-only"), "{}", err.message());

    // Source state untouched by every destination above.
    assert_eq!(call(&mut source, &entry, &[Value::int(5)]), Value::int(497));
}

#[test]
fn frozen_exports_and_function_aliasing_preserved() {
    let (_project, mut source) = run_project(
        "frozen",
        &[
            ("data.lv", "items = [1, 2]\nfunction push(v) { items.append(v); return items }\n"),
            (
                "main.lv",
                "import data\nfrom data import items, push as imported_push\nlocal_alias = imported_push\nfunction both(v) { pushed = data.push(v); return [items, data.items, pushed, local_alias == imported_push, local_alias == data.push] }\n",
            ),
        ],
        |_| {},
    );
    let both = global(&source, "both");
    // Source: frozen export stays [1, 2] while the global advances.
    assert_eq!(call(&mut source, &both, &[Value::int(3)]).repr(), "[[1, 2], [1, 2], [1, 2, 3], true, true]");

    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&both, &[Value::int(9)], |_| {})
        .expect("transfer both");
    assert_eq!(
        dest_call(&mut fresh, &[Value::int(9)]).repr(),
        "[[1, 2], [1, 2], [1, 2, 3, 9], true, true]"
    );
    // Destination mutation did not leak back into the source.
    assert_eq!(call(&mut source, &both, &[Value::int(4)]).repr(), "[[1, 2], [1, 2], [1, 2, 3, 4], true, true]");
}

#[test]
fn cells_copied_independent_with_identity_and_cycles() {
    let (_project, mut source) = run_project(
        "cells",
        &[(
            "main.lv",
            "from std.cell import cell\nc = cell(10)\nc2 = c\nloop_cell = cell(none)\nloop_cell.set(loop_cell)\nfunction inc() { c.set(c.get() + 1); return c.get() }\nfunction read() { return c.get() }\nfunction bump(shared) { shared.set(shared.get() + 1); return [shared.get(), shared == c, shared == c2] }\nfunction cycle_ok() { return loop_cell.get() == loop_cell }\nfunction probe(shared) { return [shared == c, c == c2, c.get(), shared.get()] }\n",
        )],
        |i| {
            i.register_bundled_modules().expect("bundled modules");
        },
    );
    let bundled = |i: &mut Interpreter| {
        i.register_bundled_modules().expect("bundled modules in dest");
    };

    let inc = global(&source, "inc");
    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&inc, &[], bundled)
        .expect("transfer inc");
    assert_eq!(dest_call(&mut fresh, &[]), Value::int(11));

    // Probe first (before any bump): is the argument cell the
    // destination module's own c?
    let probe = global(&source, "probe");
    let source_cell_probe = global(&source, "c");
    let mut fresh_probe = source
        .transfer_call_to_fresh_interpreter(&probe, &[source_cell_probe.clone()], bundled)
        .expect("transfer probe");
    let probe_args = fresh_probe.transfer().args().to_vec();
    let probe_result = dest_call(&mut fresh_probe, &probe_args);
    assert_eq!(probe_result.repr(), "[true, true, 10, 10]", "probe: {}", probe_result.repr());

    // The same source cell as an argument keeps identity with the
    // copied module global/cell alias, but stays independent.
    let bump = global(&source, "bump");
    let source_cell = global(&source, "c");
    let mut fresh2 = source
        .transfer_call_to_fresh_interpreter(&bump, &[source_cell.clone()], bundled)
        .expect("transfer bump");
    let bump_args = fresh2.transfer().args().to_vec();
    assert_eq!(dest_call(&mut fresh2, &bump_args).repr(), "[11, true, true]");

    let cycle_ok = global(&source, "cycle_ok");
    let mut fresh3 = source
        .transfer_call_to_fresh_interpreter(&cycle_ok, &[], bundled)
        .expect("transfer cycle check");
    assert_eq!(dest_call(&mut fresh3, &[]), Value::Bool(true));

    // Source cell was never mutated by destinations.
    let read = global(&source, "read");
    assert_eq!(call(&mut source, &read, &[]), Value::int(10));
}

const BAD_HOST: &str = "from myapp.hosts import make_counter\nh = make_counter(7)\nfunction bad_fn() { return h.get() }\n";
const GOOD: &str = "x = 5\nfunction getx() { return x }\n";

#[test]
fn unrelated_module_with_local_host_value_does_not_block() {
    let (_project, mut source) = run_project(
        "unrelated",
        &[("bad.lv", BAD_HOST), ("good.lv", GOOD), ("main.lv", "import good\nfunction entry() { return good.getx() }\n")],
        |i| {
            i.register_native_module(hosts_module()).expect("register hosts");
        },
    );
    // Load the unrelated module into the same source isolate.
    let bad_ns = source.load_module_by_name("bad").expect("load bad");
    let bad_fn = source.module_export(&bad_ns, "bad_fn").expect("bad_fn");

    let entry = global(&source, "entry");
    let prepared = source.prepare_module_transfer(&entry, &[]).expect("prepare must ignore unrelated bad");
    assert!(!prepared.included_displays().contains(&"bad"), "bad must not be in the closure: {:?}", prepared.included_displays());
    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&entry, &[], |i| {
            i.register_native_module(hosts_module()).expect("register hosts in dest");
        })
        .expect("transfer entry");
    assert_eq!(dest_call(&mut fresh, &[]), Value::int(5));

    // Control: the bad module's own function is reachable-rejecting.
    let err = prepare_err(&source, &bad_fn, &[]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer host value across isolate boundary");
}

#[test]
fn reachable_module_with_local_host_value_fails_atomically() {
    let (_project, mut source) = run_project(
        "reachablehost",
        &[("bad.lv", BAD_HOST), ("main.lv", "import bad\nfunction entry() { return 1 }\n")],
        |i| {
            i.register_native_module(hosts_module()).expect("register hosts");
        },
    );
    let entry = global(&source, "entry");
    // Import closure includes bad even though entry never calls it.
    let err = prepare_err(&source, &entry, &[]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer host value across isolate boundary");

    // A Local host value passed directly as an argument also fails.
    let bad_ns = source.load_module_by_name("bad").expect("load bad");
    let host_value = source.module_export(&bad_ns, "h").expect("host export");
    let err = prepare_err(&source, &entry, &[host_value]);
    assert_eq!(err.message(), "cannot transfer host value across isolate boundary");

    // Atomic: source behavior is exactly as before the failures.
    assert_eq!(call(&mut source, &entry, &[]), Value::int(1));
    let bad_fn = source.module_export(&bad_ns, "bad_fn").expect("bad_fn");
    assert_eq!(call(&mut source, &bad_fn, &[]), Value::int(7));
}

#[test]
fn namespace_as_data_rejected_symbolic_imports_ok() {
    // Project A: a module global holding a namespace is data, not wiring.
    let (_pa, source_a) = run_project(
        "nsdata",
        &[("good.lv", GOOD), ("main.lv", "import good\nsaved = good\nfunction entry() { return good.getx() }\n")],
        |_| {},
    );
    let entry = global(&source_a, "entry");
    let err = prepare_err(&source_a, &entry, &[]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer module namespace across isolate boundary");

    // Project B: symbolic imports alone transfer fine; an explicit
    // namespace argument does not.
    let (_pb, mut source_b) = run_project(
        "nsdata2",
        &[(
            "good.lv",
            GOOD,
        ), (
            "main.lv",
            "import good\nfunction identity_ns(ns) { return ns }\n",
        )],
        |_| {},
    );
    let good_ns = source_b.load_module_by_name("good").expect("good namespace");
    let identity_ns = global(&source_b, "identity_ns");
    let err = prepare_err(&source_b, &identity_ns, &[good_ns.clone()]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer module namespace across isolate boundary");

    // Project C: a closure capturing a namespace as data (and any
    // included environment holding such a closure) does not transfer.
    let (_pc, mut source_c) = run_project(
        "nsdata3",
        &[(
            "good.lv",
            GOOD,
        ), (
            "holder.lv",
            "import good\nfunction maker(ns) { return function() { return ns } }\ncap = maker(good)\n",
        ), (
            "main.lv",
            "import holder\nfunction entry() { return 1 }\n",
        )],
        |_| {},
    );
    let holder_ns = source_c.load_module_by_name("holder").expect("holder namespace");
    let cap = source_c.module_export(&holder_ns, "cap").expect("cap export");
    let err = prepare_err(&source_c, &cap, &[]);
    assert_eq!(err.message(), "cannot transfer module namespace across isolate boundary");
    let entry_c = global(&source_c, "entry");
    let err = prepare_err(&source_c, &entry_c, &[]);
    assert_eq!(err.message(), "cannot transfer module namespace across isolate boundary");

    // Same function with no namespace data prepares and materializes;
    // the destination namespace is a fresh alias of the copied module.
    let mut fresh = source_b
        .transfer_call_to_fresh_interpreter(&identity_ns, &[], |_| {})
        .expect("transfer identity_ns");
    let dest_ns = fresh.transfer().namespace_by_display("good").expect("dest good ns").clone();
    let returned = dest_call(&mut fresh, &[dest_ns.clone()]);
    assert_eq!(returned, dest_ns);
    assert_ne!(returned, good_ns);
}

#[test]
fn native_module_fresh_init_per_destination_and_lazy_unreferenced() {
    let _serial = serial_lock();
    let state_before = STATE_INIT_CALLS.load(Ordering::SeqCst);
    let unused_before = UNUSED_INIT_CALLS.load(Ordering::SeqCst);
    let (_project, mut source) = run_project(
        "nativefresh",
        &[
            ("used.lv", "import myapp.state\nfrom myapp.state import add1\nfunction inst() { return state.instance }\nfunction alias_ok() { return add1 == state.add1 }\nfunction plus(v) { return add1(v) }\n"),
            ("main.lv", "import used\nfunction entry() { return used.inst() }\n"),
        ],
        |i| {
            i.register_native_module(state_module()).expect("state");
            i.register_native_module(unused_module()).expect("unused");
        },
    );
    assert_eq!(STATE_INIT_CALLS.load(Ordering::SeqCst), state_before + 1, "source init ran once");
    assert_eq!(UNUSED_INIT_CALLS.load(Ordering::SeqCst), unused_before, "unused module stays lazy in source");

    let entry = global(&source, "entry");
    assert_eq!(call(&mut source, &entry, &[]), Value::int(state_before as i64 + 1));

    let configure = |i: &mut Interpreter| {
        i.register_native_module(state_module()).expect("state in dest");
        i.register_native_module(unused_module()).expect("unused in dest");
    };
    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&entry, &[], configure)
        .expect("transfer entry");
    assert_eq!(STATE_INIT_CALLS.load(Ordering::SeqCst), state_before + 2, "dest init ran exactly once");
    assert_eq!(UNUSED_INIT_CALLS.load(Ordering::SeqCst), unused_before, "unreferenced native not initialized in dest");
    assert_eq!(dest_call(&mut fresh, &[]), Value::int(state_before as i64 + 2));
    assert_eq!(call(&mut source, &entry, &[]), Value::int(state_before as i64 + 1), "source instance unchanged");

    // From-import and namespace access yield the same fresh handle.
    let used_ns = source.load_module_by_name("used").expect("used ns");
    let alias_ok = source.module_export(&used_ns, "alias_ok").expect("alias_ok");
    let mut fresh2 = source.transfer_call_to_fresh_interpreter(&alias_ok, &[], |i| {
        i.register_native_module(state_module()).expect("state in dest");
    }).expect("transfer alias_ok");
    assert_eq!(dest_call(&mut fresh2, &[]), Value::Bool(true));

    // A native function transfers by module/export identity alone.
    let state_ns = source.load_module_by_name("myapp.state").expect("state ns");
    let add1 = source.module_export(&state_ns, "add1").expect("add1");
    let mut fresh3 = source.transfer_call_to_fresh_interpreter(&add1, &[Value::int(41)], |i| {
        i.register_native_module(state_module()).expect("state in dest");
    }).expect("transfer add1");
    assert_eq!(dest_call(&mut fresh3, &[Value::int(41)]), Value::int(42));
    let dest_id = fresh3.interpreter().interpreter_id();
    match fresh3.callable() {
        Value::NativeFunction(func) => {
            assert_eq!(func.interpreter_id, dest_id);
            assert_ne!(func.interpreter_id, source.interpreter_id());
            assert_eq!(func.module, "myapp.state");
            assert_eq!(func.name, "add1");
        }
        other => panic!("expected native function, got {}", other),
    }
    // Async native exports rebind to the destination's async value.
    let async_echo = source.module_export(&state_ns, "async_echo").expect("async_echo");
    let mut fresh4 = source.transfer_call_to_fresh_interpreter(&async_echo, &[Value::int(41)], |i| {
        i.register_native_module(state_module()).expect("state in dest");
    }).expect("transfer async_echo");
    let fresh4_id = fresh4.interpreter().interpreter_id();
    match fresh4.callable() {
        Value::NativeFunction(func) => {
            assert!(func.is_async(), "destination async_echo must be async");
            assert_eq!(func.interpreter_id, fresh4_id);
            assert_eq!(func.name, "async_echo");
        }
        other => panic!("expected native function, got {}", other),
    }
    let dest_state_ns = fresh3.interpreter().load_module_by_name("myapp.state").expect("dest state ns");
    let dest_add1 = fresh3.interpreter().module_export(&dest_state_ns, "add1").expect("dest add1");
    assert_eq!(dest_add1, *fresh3.callable(), "transferred handle is the dest namespace export");
}

#[test]
fn callable_validation_task_rejection_program_check_and_builtin() {
    fn assert_send<T: Send>() {}
    assert_send::<PreparedModuleTransfer>();

    let (_project, mut source) = run_project(
        "validation",
        &[("main.lv", "function f(x) { return x + 1 }\n")],
        |_| {},
    );
    let f = global(&source, "f");

    let err = prepare_err(&source, &Value::int(1), &[]);
    assert_eq!(err.kind(), "type");
    assert_eq!(err.message(), "std.isolate.spawn() first argument must be callable, got number");

    let ns = source.load_module_by_name("main").expect("main ns");
    let err = prepare_err(&source, &ns, &[]);
    assert_eq!(err.kind(), "type");
    assert_eq!(err.message(), "std.isolate.spawn() first argument must be callable, got module");

    // A function from another interpreter indexes a foreign proto /
    // module table and cannot be prepared here.
    let mut other = Interpreter::new();
    other.run_entry_file(&_project.entry()).expect("other entry");
    let foreign = global(&other, "f");
    let err = prepare_err(&source, &foreign, &[]);
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "cannot transfer function from a different interpreter");

    let err = prepare_err(&source, &f, &[Value::task(4242)]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer task across isolate boundary");

    // Manual materialize path: destination must share the program.
    let prepared = source.prepare_module_transfer(&f, &[Value::int(41)]).expect("prepare f");
    let mut dest = Interpreter::new();
    let err = prepared.materialize_into(&mut dest).expect_err("dest without program must fail");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("compiled program"), "{}", err.message());
    dest.share_compiled_program_from(&source).expect("share program");
    let prepared = source.prepare_module_transfer(&f, &[Value::int(41)]).expect("prepare f again");
    let materialized = prepared.materialize_into(&mut dest).expect("materialize with shared program");
    let (callable, args) = materialized.into_parts();
    assert_eq!(call(&mut dest, &callable, &args), Value::int(42));

    // Builtins transfer by name with no module closure.
    let mut fresh = source
        .transfer_call_to_fresh_interpreter(&Value::Builtin("length".to_string()), &[Value::list(vec![Value::int(1), Value::int(2)])], |_| {})
        .expect("transfer builtin");
    assert_eq!(
        dest_call(&mut fresh, &[Value::list(vec![Value::int(1), Value::int(2)])]),
        Value::int(2)
    );
}

/// SPEC 10.7 blocker regression: a channel reachable only inside a
/// bare cell (module global and spawn arg are both `cell(ch)`) must
/// be adopt-charged and registered in the destination. Before the
/// bare-cell interior scan, the destination never charged it, so
/// the source release drove the external count to zero and a live
/// destination channel was swept prematurely.
#[test]
fn cell_wrapped_channel_is_adopt_charged_in_destination() {
    let _serial = serial_lock();
    CHANPROBE_CREATED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let (_project, source) = run_project(
        "cell-channel",
        &[(
            "main.lv",
            "from std.cell import cell\nfrom myapp.chanprobe import make_channel\nboxed = cell(make_channel())\nfunction probe(arg) { return [arg == boxed, type(boxed.get())] }\n",
        )],
        |i| {
            i.register_bundled_modules().expect("bundled modules");
            i.register_native_module(chanprobe_module()).expect("chanprobe");
        },
    );
    let shared = chanprobe_created(0);
    assert_eq!(shared.external_ref_count(), 1, "source creation charge only");

    let probe = global(&source, "probe");
    let source_boxed = global(&source, "boxed");
    let prepared = source
        .prepare_module_transfer(&probe, &[source_boxed.clone()])
        .expect("prepare probe");
    let mut dest = Interpreter::new();
    dest.register_bundled_modules().expect("bundled in dest");
    dest.register_native_module(chanprobe_module()).expect("chanprobe in dest");
    dest.share_compiled_program_from(&source).expect("share program");
    let materialized = prepared.materialize_into(&mut dest).expect("materialize into dest");

    // Destination adopted exactly one charge (creation 1 + dest 1)
    // and registered the channel in its graph, even though every
    // root (global and arg) reaches it only through a bare cell.
    assert_eq!(shared.external_ref_count(), 2, "source + destination charges");
    assert_eq!(dest.live_channel_count(), 1);
    assert_eq!(dest.channel_graph().registered_count(), 1);
    assert!(dest.channel_graph().is_reachable(&shared));

    let (callable, args) = materialized.into_parts();
    assert_eq!(call(&mut dest, &callable, &args).repr(), "[true, \"channel\"]");

    // Releasing the source side (drop its arg clone, then the whole
    // source isolate, whose Drop releases its tracked creation
    // charge) must not sweep the live destination channel.
    drop(source_boxed);
    drop(probe);
    drop(source);
    assert_eq!(shared.external_ref_count(), 1, "destination charge remains");
    assert!(!shared.is_swept(), "destination channel swept prematurely");

    // Dropping the destination releases its charge and sweeps.
    drop(dest);
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
}

/// #61: many module global/export roots (plus the callable arg)
/// aliasing one large shared graph must be adopted with work
/// linear in distinct nodes + roots — one shared seen set for the
/// whole materialization — and the channel inside must be charged
/// exactly once, however many roots reach it.
#[test]
fn aliased_roots_adopt_shared_graph_once_and_charge_channel_once() {
    let _serial = serial_lock();
    CHANPROBE_CREATED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // graph = [boxed(cell(ch)), ch, 1..=200]; 32 globals alias it,
    // and frozen exports re-root every global, so the destination
    // graph is reachable through ~70 roots in the source script.
    let mut script = String::from(
        "from std.cell import cell\nfrom myapp.chanprobe import make_channel\nch = make_channel()\nboxed = cell(ch)\ngraph = [boxed, ch",
    );
    for i in 1..=200 {
        script.push_str(&format!(", {}", i));
    }
    script.push_str("]\n");
    for i in 0..32 {
        script.push_str(&format!("alias{} = graph\n", i));
    }
    script.push_str("function probe(arg) { return [arg == graph, boxed.get() == ch] }\n");
    let (_project, source) = run_project(
        "aliased-roots",
        &[("main.lv", script.as_str())],
        |i| {
            i.register_bundled_modules().expect("bundled modules");
            i.register_native_module(chanprobe_module()).expect("chanprobe");
        },
    );
    let shared = chanprobe_created(0);
    assert_eq!(shared.external_ref_count(), 1, "source creation charge only");

    let probe = global(&source, "probe");
    let graph_arg = global(&source, "graph");
    let prepared = source
        .prepare_module_transfer(&probe, &[graph_arg.clone()])
        .expect("prepare probe");
    let mut dest = Interpreter::new();
    dest.register_bundled_modules().expect("bundled in dest");
    dest.register_native_module(chanprobe_module()).expect("chanprobe in dest");
    dest.share_compiled_program_from(&source).expect("share program");
    let materialized = prepared.materialize_into(&mut dest).expect("materialize into dest");

    // Exactly one destination charge despite globals + exports +
    // bare cell/channel globals + all 32 aliases + the callable arg
    // reaching the same materialized wrapper.
    assert_eq!(shared.external_ref_count(), 2, "source + one dest charge");
    assert_eq!(dest.live_channel_count(), 1);
    assert_eq!(dest.live_cell_count(), 1, "only the boxed cell is copied");
    // Deterministic adoption work: the distinct graph has ~204
    // nodes and there are ~70 roots, so linear adoption is a few
    // hundred pops; per-root rescanning would be ~70 x 204.
    let work = dest.deep_registration_nodes_visited();
    assert!(work <= 600, "adoption rescanned shared graph per root: {} pops", work);
    assert!(work < 70 * 204 / 8, "adoption work {} not linear in distinct nodes + roots", work);

    let (callable, args) = materialized.into_parts();
    // Callable/arg sharing with globals preserved in destination.
    assert_eq!(call(&mut dest, &callable, &args).repr(), "[true, true]");

    drop(graph_arg);
    drop(probe);
    drop(source);
    assert_eq!(shared.external_ref_count(), 1, "destination charge remains");
    assert!(!shared.is_swept(), "destination channel swept prematurely");

    drop(dest);
    assert_eq!(shared.external_ref_count(), 0, "destination charge released exactly once");
    assert!(shared.is_swept());
}
#[test]
fn prepare_rejects_local_native_constant_and_reachable_only_allows_unrelated() {
    let _serial = serial_lock();
    let (_project, mut source) = run_project(
        "badconst",
        &[
            ("good.lv", "function f(x) { return x + 1 }\n"),
            (
                "main.lv",
                "from myapp.badconsts import thing\nfunction read_thing() { return thing.get() }\n",
            ),
        ],
        |i| {
            i.register_native_module(bad_consts_module()).expect("bad consts");
        },
    );
    // The entry module imports a declared Local constant of a native
    // module: preparing a transfer whose closure includes that module
    // environment fails atomically with the exact transfer error
    // (no destination snapshot of the constant is ever produced).
    let read_thing = global(&source, "read_thing");
    let err = prepare_err(&source, &read_thing, &[]);
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "cannot transfer host value across isolate boundary");
    // Reachable-only: a function from an unrelated module that does
    // not import the bad-constants module prepares fine.
    let good_ns = source.load_module_by_name("good").expect("good namespace");
    let good_f = source.module_export(&good_ns, "f").expect("good.f export");
    let prepared = source
        .prepare_module_transfer(&good_f, &[Value::int(1)])
        .expect("unrelated module prepares");
    assert_eq!(prepared.module_count(), 1);
}