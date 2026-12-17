#![forbid(unsafe_code)]

use levitas_core::host::{
    Callback, HostContext, HostDescriptor, HostError, HostType, NativeModule, NativeResult,
};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

static DROPS: AtomicUsize = AtomicUsize::new(0);
static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

struct DropBox {
    id: i64,
}

impl Drop for DropBox {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

fn dropbox_display(b: &DropBox) -> String {
    format!("<dropbox {}>", b.id)
}

fn make_dropbox_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let id = if args.is_empty() { 0 } else { args[0].as_i64()? };
    let desc = HostType::<DropBox>::new("dropbox").display(dropbox_display).build()?;
    desc.wrap(DropBox { id })
}

fn drop_count_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(DROPS.load(Ordering::SeqCst) as i64))
}

/// Builds a cell in Rust without calling HostContext::register_cell:
/// the interpreter must track it when the native call returns it.
fn raw_cell_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::cell(args[0].clone()))
}

/// A manually constructed (never ctx-registered) cyclic cell holding a
/// DropBox: registration must happen at the host boundary that returns it.
fn nested_cyclic_cell_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::list(vec![manual_cyclic_cell()?]))
}

fn manual_cyclic_cell() -> NativeResult {
    let desc = HostType::<DropBox>::new("dropbox").display(dropbox_display).build()?;
    let dropbox = desc.wrap(DropBox { id: 7 })?;
    let value = Value::cell(Value::None);
    if let Value::Cell(cell) = &value {
        cell.set(Value::list(vec![value.clone(), dropbox]));
    }
    Ok(value)
}

fn holder_manual_prop(_ctx: &mut dyn HostContext, _h: &Holder) -> NativeResult {
    manual_cyclic_cell()
}

struct ManualCellSeq {
    done: RefCell<bool>,
}

fn manual_seq_step(s: &ManualCellSeq) -> Result<Option<Value>, HostError> {
    if *s.done.borrow() {
        return Ok(None);
    }
    *s.done.borrow_mut() = true;
    manual_cyclic_cell().map(Some)
}

fn make_manual_seq_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let desc = HostType::<ManualCellSeq>::new("manualseq").iterator(manual_seq_step).build()?;
    desc.wrap(ManualCellSeq { done: RefCell::new(false) })
}

struct Invoker {
    cb: RefCell<Option<Callback>>,
}

fn invoker_store(ctx: &mut dyn HostContext, inv: &Invoker, args: &[Value]) -> NativeResult {
    *inv.cb.borrow_mut() = Some(ctx.callback(&args[0]));
    Ok(Value::None)
}

fn invoker_fire(ctx: &mut dyn HostContext, inv: &Invoker, _args: &[Value]) -> NativeResult {
    let cb = inv.cb.borrow().clone();
    match cb {
        Some(cb) => {
            let cell = manual_cyclic_cell()?;
            ctx.invoke(&cb, &[cell])
        }
        None => Err(HostError::host("no callback stored")),
    }
}

fn make_invoker_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let desc = HostType::<Invoker>::new("invoker")
        .mutating_method("store_callback", Arity::Exact(1), invoker_store)
        .mutating_method("fire", Arity::Exact(0), invoker_fire)
        .build()?;
    desc.wrap(Invoker { cb: RefCell::new(None) })
}

fn big_list_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::list((0..1000).map(Value::int).collect()))
}

struct Holder {
    held: RefCell<Option<Value>>,
}

fn holder_held(_ctx: &mut dyn HostContext, h: &Holder, _args: &[Value]) -> NativeResult {
    Ok(h.held.borrow().clone().unwrap_or(Value::None))
}

fn make_holder_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let desc = HostType::<Holder>::new("holder")
        .read_only_method("held", Arity::Exact(0), holder_held)
        .property("manual", holder_manual_prop)
        .build()?;
    desc.wrap(Holder { held: RefCell::new(Some(args[0].clone())) })
}

fn celltest_module() -> NativeModule {
    let dropbox_desc: Rc<HostDescriptor> = HostType::<DropBox>::new("dropbox")
        .display(dropbox_display)
        .build()
        .expect("dropbox descriptor");
    let holder_desc: Rc<HostDescriptor> = HostType::<Holder>::new("holder")
        .read_only_method("held", Arity::Exact(0), holder_held)
        .build()
        .expect("holder descriptor");
    NativeModule::new("myapp.celltest")
        .function("make_dropbox", Arity::Range(0, Some(1)), make_dropbox_fn)
        .function("make_holder", Arity::Exact(1), make_holder_fn)
        .function("drop_count", Arity::Exact(0), drop_count_fn)
        .function("raw_cell", Arity::Exact(1), raw_cell_fn)
        .function("nested_cyclic", Arity::Exact(0), nested_cyclic_cell_fn)
        .function("make_manual_seq", Arity::Exact(0), make_manual_seq_fn)
        .function("make_invoker", Arity::Exact(0), make_invoker_fn)
        .function("big_list", Arity::Exact(0), big_list_fn)
        .host_type(dropbox_desc)
        .host_type(holder_desc)
}

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-cell-{}-{}-{}", std::process::id(), name, n));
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

fn repl_interp(name: &str) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp.register_native_module(celltest_module()).expect("register celltest module");
    interp.set_project_root(project.dir.clone());
    (project, interp)
}

fn run_value(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run").expect("expected trailing value")
}

fn run_ok(interp: &mut Interpreter, src: &str) {
    let stmts = parse(src);
    let _ = interp.run_repl(&stmts).expect("script should run");
}

fn run_err(interp: &mut Interpreter, src: &str) -> RuntimeError {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("script should fail")
}

fn err_of(name: &str, src: &str) -> RuntimeError {
    let (_p, mut interp) = repl_interp(name);
    run_err(&mut interp, src)
}

fn entry_result(name: &str, files: &[(&str, &str)]) -> Value {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp.run_entry_file(&project.entry()).expect("entry should run");
    run_value(&mut interp, "result")
}

fn entry_err(name: &str, files: &[(&str, &str)]) -> String {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp.run_entry_file(&project.entry()).expect_err("entry should fail").into_parts().1
}

#[test]
fn constructor_type_truthy_display_repr_and_cycle_safe_printing() {
    let (_p, mut interp) = repl_interp("basic");
    let v = run_value(&mut interp, r#"
from std.cell import cell
c = cell(42)
c.set([c, "x"])
fs = f"inside: {c}"
[type(c), boolean(c), string(c), fs, string([c]), string(c.get()), c.get()[0] == c, type(c.get())]
"#);
    assert_eq!(
        v.repr(),
        "[\"cell\", true, \"<cell>\", \"inside: <cell>\", \"[<cell>]\", \"[<cell>, \\\"x\\\"]\", true, \"list\"]"
    );
}

#[test]
fn get_set_any_values_and_set_returns_none() {
    let (_p, mut interp) = repl_interp("anyvalues");
    let v = run_value(&mut interp, r#"
from std.cell import cell
record Point { x, y }
enum Box { Wrap { v }, Empty }
lst = cell([1, 2])
mp = cell({"k": 1})
clo = cell(function(a) { return a * 2 })
rec = cell(Point { x: 1, y: 2 })
en = cell(Box.Wrap { v: 9 })
inner = cell("deep")
outer = cell(inner)
by = cell(b"hi")
r = lst.set(99)
[lst.get(), mp.get()["k"], clo.get()(21), rec.get().x, type(rec.get()), en.get(), outer.get() == inner, outer.get().get(), by.get().decode(), r, type(r)]
"#);
    assert_eq!(
        v.repr(),
        "[99, 1, 42, 1, \"Point\", Box.Wrap { v: 9 }, true, \"deep\", \"hi\", none, \"none\"]"
    );
}

#[test]
fn identity_copy_aliases_params_return_and_cow_containers() {
    let (_p, mut interp) = repl_interp("identity");
    let v = run_value(&mut interp, r#"
from std.cell import cell
a = cell(1)
b = a
cp = a.copy()
cp.set(2)
function bump(cc) {
    cc.set(cc.get() + 10)
    return cc
}
d = bump(a)
xs = [a]
ys = xs.copy()
ys.append(0)
ys[0].set(99)
m1 = {"c": a}
m2 = m1.copy()
m2["c"].set(100)
[a.get(), a == b, a == cp, a == d, a == cell(100), cell(1) == cell(1), xs.length(), ys.length(), xs[0].get(), m1["c"].get(), a.copy() == a]
"#);
    assert_eq!(v.repr(), "[100, true, true, true, false, false, 1, 2, 100, 100, true]");
}

#[test]
fn captured_cell_set_and_closure_shared_state() {
    let (_p, mut interp) = repl_interp("captured");
    let v = run_value(&mut interp, r#"
from std.cell import cell
function make() {
    n = cell(0)
    inc = function() { n.set(n.get() + 1); return n.get() }
    read = function() { return n.get() }
    return [inc, read]
}
pair = make()
first = pair[0]()
second = pair[0]()
[pair[0](), pair[1](), first, second]
"#);
    assert_eq!(v.repr(), "[3, 3, 1, 2]");
}

#[test]
fn cell_is_valid_map_key_by_identity_even_with_nan_inside() {
    let (_p, mut interp) = repl_interp("mapkey");
    let v = run_value(&mut interp, r#"
from std.cell import cell
nan = float("NaN")
c = cell(nan)
other = cell(nan)
m = {}
m[c] = "hit"
m[other] = "other"
k = [c]
m2 = {[c]: "listkey"}
[m[c], m[c.copy()], m[other], m2[[c]], m2[k], c in m, [c] in m2, m.length()]
"#);
    assert_eq!(v.repr(), "[\"hit\", \"hit\", \"other\", \"listkey\", \"listkey\", true, true, 2]");
}

#[test]
fn method_error_messages_and_kinds_are_exact() {
    let cases: &[(&str, &str, &str)] = &[
        ("from std.cell import cell\nc = cell(1)\nc.get(1)", "get() expects 0 argument(s), got 1", "arity"),
        ("from std.cell import cell\nc = cell(1)\nc.set()", "set() expects 1 argument(s), got 0", "arity"),
        ("from std.cell import cell\nc = cell(1)\nc.set(1, 2)", "set() expects 1 argument(s), got 2", "arity"),
        ("from std.cell import cell\nc = cell(1)\nc.foo()", "cell has no method 'foo'", "type"),
        ("from std.cell import cell\nc = cell(1)\nc.length()", "cell has no method 'length'", "type"),
        ("from std.cell import cell\nc = cell(1)\nc.get(x=1)", "get() does not accept keyword arguments", "arity"),
        ("from std.cell import cell\nc = cell(1)\nc.set(v=1)", "set() does not accept keyword arguments", "arity"),
        ("from std.cell import cell\nc = cell(1)\nc.copy(1)", "copy() expects 0 argument(s), got 1", "arity"),
        ("from std.cell import cell\ncell()", "cell() expects 1 argument(s), got 0", "arity"),
        ("from std.cell import cell\ncell(1, 2)", "cell() expects 1 argument(s), got 2", "arity"),
        ("from std.cell import cell\nc = cell(1)\nx = c.get", "cell has no attribute 'get' (methods must be called)", "type"),
        ("from std.cell import cell\nc = cell(1)\nx = c.set", "cell has no attribute 'set' (methods must be called)", "type"),
    ];
    for (i, (src, msg, kind)) in cases.iter().enumerate() {
        let e = err_of(&format!("methoderr{}", i), src);
        assert_eq!(e.msg(), *msg, "case {} src={:?}", i, src);
        assert_eq!(e.kind(), *kind, "case {} src={:?}", i, src);
    }
    let e = err_of("ctorkw", "from std.cell import cell\nc = cell(initial=1)");
    assert_eq!(e.msg(), "native function std.cell.cell() does not accept keyword arguments");
    assert_eq!(e.kind(), "arity");
}

#[test]
fn rebinding_and_place_assignment_on_cells() {
    let (_p, mut interp) = repl_interp("rebind");
    let v = run_value(&mut interp, r#"
from std.cell import cell
c = cell(1)
c = 99
[type(c), c]
"#);
    assert_eq!(v.repr(), "[\"number\", 99]");

    let e = err_of("cellindex", "from std.cell import cell\nc = cell(1)\nc[0] = 2");
    assert!(e.msg().contains("cannot assign index on <cell> (type cell)"), "{}", e.msg());
    let e = err_of("cellkey", "from std.cell import cell\nc = cell(1)\nc.x = 2");
    assert!(e.msg().contains("cannot assign '.x' on cell"), "{}", e.msg());
    let e = err_of("celliter", "from std.cell import cell\nc = cell(1)\nfor x in c { }");
    assert!(e.msg().contains("cannot iterate over cell"), "{}", e.msg());
    let e = err_of("cellcmp", "from std.cell import cell\nc = cell(1)\nx = c < c");
    assert!(e.msg().contains("cannot compare cell and cell"), "{}", e.msg());
}

#[test]
fn temporaries_and_nested_containers_can_set() {
    let (_p, mut interp) = repl_interp("temps");
    let v = run_value(&mut interp, r#"
from std.cell import cell
record Holder { c, n }
r1 = cell(3).set(4)
r2 = cell(5).get()
xs = [cell(1)]
xs[0].set(9)
h = Holder { c: cell(2), n: 0 }
h.c.set(8)
mp = {"c": cell(3)}
mp["c"].set(7)
[r1, r2, xs[0].get(), h.c.get(), mp.c.get()]
"#);
    assert_eq!(v.repr(), "[none, 5, 9, 8, 7]");
}

#[test]
fn records_enums_match_and_try_catch_with_cells() {
    let (_p, mut interp) = repl_interp("patterns");
    let v = run_value(&mut interp, r#"
from std.cell import cell
record Point { c, n }
enum Box { Wrap { c }, Empty }
p = Point { c: cell(1), n: 2 }
v1 = Box.Wrap { c: cell(3) }
m = match v1 {
    Box.Wrap { c } => c.get()
    Box.Empty => 0
}
m2 = match p.c {
    x => x.get()
}
cyc = cell(none)
node = Box.Wrap { c: cyc }
cyc.set(node)
caught = none
try { p.c.foo() } catch e { caught = [e.kind, e.message, type(e)] }
[m, m2, string(p), string(cyc), string(cyc.get()), caught]
"#);
    assert_eq!(
        v.repr(),
        "[3, 1, \"Point { c: <cell>, n: 2 }\", \"<cell>\", \"Box.Wrap { c: <cell> }\", [\"type\", \"cell has no method 'foo'\", \"error\"]]"
    );
}

#[test]
fn namespace_forms_init_once_identity() {
    let (_p, mut interp) = repl_interp("nsidentity");
    let v = run_value(&mut interp, r#"
import std.cell as left
import std.cell as right
[left == right, left.cell == right.cell, type(left), string(left)]
"#);
    assert_eq!(v.repr(), "[true, true, \"module\", \"<module std.cell>\"]");
    assert_eq!(run_value(&mut interp, "string(left.cell)"), Value::str("<native std.cell.cell>"));
    assert_eq!(run_value(&mut interp, "type(left.cell)"), Value::str("function"));

    let e = err_of("nsfreeze", "import std.cell as sc\nsc.cell = 1");
    assert!(e.msg().contains("module 'std.cell' is read-only: cannot assign '.cell'"), "{}", e.msg());
}

#[test]
fn imported_and_namespace_exported_cells_are_shared_and_settable() {
    let v = entry_result(
        "importedcell",
        &[
            ("shared.lv", "from std.cell import cell\nc = cell(10)\nitems = [cell(1)]\n"),
            ("main.lv", "from shared import c, items\nc.set(42)\nitems[0].set(43)\nresult = [c.get(), items[0].get()]\n"),
        ],
    );
    assert_eq!(v.repr(), "[42, 43]");

    let v = entry_result(
        "nscell",
        &[
            ("shared.lv", "from std.cell import cell\nc = cell(10)\n"),
            ("main.lv", "import shared\nshared.c.set(77)\nresult = [shared.c.get(), type(shared.c), string(shared.c)]\n"),
        ],
    );
    assert_eq!(v.repr(), "[77, \"cell\", \"<cell>\"]");

    let msg = entry_err(
        "importedrebind",
        &[
            ("shared.lv", "from std.cell import cell\nc = cell(10)\n"),
            ("main.lv", "from shared import c\nc = cell(0)\nresult = 1\n"),
        ],
    );
    // Static validation (SPEC 9.5): a top-level assignment to the imported
    // name in the same module is a load-time bind collision.
    assert!(msg.contains("cannot bind import name 'c': already defined in this module"), "{}", msg);

    let msg = entry_err(
        "nscowmut",
        &[
            ("shared.lv", "items = [1, 2]\n"),
            ("main.lv", "import shared\nshared.items.append(3)\nresult = 1\n"),
        ],
    );
    assert!(msg.contains("module 'shared' is read-only: cannot mutate '.items'"), "{}", msg);
}

#[test]
fn errors_and_host_values_inside_cells() {
    let _guard = serial_lock();
    let (_p, mut interp) = repl_interp("hostinside");
    let v = run_value(&mut interp, r#"
from std.cell import cell
from myapp.celltest import make_dropbox
h = make_dropbox(5)
c = cell(h)
errcell = cell(none)
try { throw "boom" } catch e { errcell.set(e) }
[type(c.get()), string(c.get()), c.get() == h, type(errcell.get()), errcell.get().kind, errcell.get().message]
"#);
    assert_eq!(v.repr(), "[\"host\", \"<dropbox 5>\", true, \"error\", \"user\", \"boom\"]");
}

fn collector_run(name: &str, src: &str) -> (TempProject, Interpreter) {
    let (project, mut interp) = repl_interp(name);
    run_ok(&mut interp, src);
    (project, interp)
}

#[test]
fn collector_reclaims_self_list_map_record_enum_closure_and_mutual_cycles() {
    let _guard = serial_lock();
    let shapes: &[(&str, &str, usize)] = &[
        (
            "selfcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nc = cell(make_dropbox())\nh = c.get()\nc.set([c, h])\nc = none\nh = none\n",
            1,
        ),
        (
            "listcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nc = cell(none)\nh = make_dropbox()\nb = [c, h]\nc.set(b)\nc = none\nb = none\nh = none\n",
            1,
        ),
        (
            "mapcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nc = cell(none)\nh = make_dropbox()\nc.set({\"self\": c, \"h\": h})\nc = none\nh = none\n",
            1,
        ),
        (
            "recordcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nrecord Node { next, tag }\nc = cell(none)\nh = make_dropbox()\nn = Node { next: c, tag: h }\nc.set(n)\nc = none\nn = none\nh = none\n",
            1,
        ),
        (
            "enumcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nenum Box { Wrap { c } }\nc = cell(none)\nh = make_dropbox()\nv = Box.Wrap { c: c }\nc.set([v, h])\nc = none\nv = none\nh = none\n",
            1,
        ),
        (
            "closurecycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nfunction make() {\n    cc = cell(none)\n    h = make_dropbox()\n    f = function() { return cc }\n    cc.set(f)\n    return none\n}\nmake()\n",
            1,
        ),
        (
            "mutualcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\na = cell(none)\nb = cell(none)\nh = make_dropbox()\na.set([b, h])\nb.set([a])\na = none\nb = none\nh = none\n",
            2,
        ),
        (
            "mapkeycycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nc = cell(none)\nh = make_dropbox()\nm = {[c, h]: 1}\nc.set(m)\nc = none\nh = none\nm = none\n",
            1,
        ),
        (
            "nestedcycle",
            "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nrecord Node { next, tag }\nc = cell(none)\nh = make_dropbox()\nn = Node { next: c, tag: h }\ninner = [n, c]\nc.set(inner)\nc = none\nn = none\ninner = none\nh = none\n",
            1,
        ),
    ];
    for (name, src, expected_cells) in shapes {
        DROPS.store(0, Ordering::SeqCst);
        let (_p, mut interp) = collector_run(name, src);
        assert_eq!(DROPS.load(Ordering::SeqCst), 0, "{} must be garbage-but-not-yet-collected", name);
        let reclaimed = interp.collect_cell_cycles();
        assert_eq!(reclaimed, *expected_cells, "{} reclaimed count", name);
        assert_eq!(DROPS.load(Ordering::SeqCst), 1, "{} host must drop on collection", name);
        assert_eq!(interp.live_cell_count(), 0, "{} live cells after collection", name);
    }
}

#[test]
fn collector_keeps_reachable_cycles_alive() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("reachable");
    let v = run_value(&mut interp, r#"
from std.cell import cell
c = cell(0)
c.set([c, 42])
alias = c
box = [c]
function make() {
    cc = cell(1)
    cc.set([cc])
    return function() { return cc.get()[0] == cc }
}
f = make()
[c.get()[1], alias == c, box[0] == c, f()]
"#);
    assert_eq!(v.repr(), "[42, true, true, true]");
    assert_eq!(interp.collect_cell_cycles(), 0);
    let v = run_value(&mut interp, "[c.get()[1], alias.get()[0] == c, box[0].get()[1], f()]");
    assert_eq!(v.repr(), "[42, true, 42, true]");

    let (_p2, mut interp2) = repl_interp("capreachable");
    run_ok(&mut interp2, r#"
from std.cell import cell
function make() {
    cc = cell(1)
    cc.set([cc])
    return function() { return cc.get()[0] == cc }
}
f = make()
"#);
    assert_eq!(interp2.collect_cell_cycles(), 0);
    assert_eq!(run_value(&mut interp2, "f()"), Value::Bool(true));

    let (_p3, mut interp3) = repl_interp("boxreachable");
    run_ok(&mut interp3, "from std.cell import cell\nc = cell(none)\nb = [c]\nc.set(b)\nc = none\n");
    assert_eq!(interp3.collect_cell_cycles(), 0);
    assert_eq!(run_value(&mut interp3, "b[0].get() == b"), Value::Bool(true));
}

#[test]
fn collector_mixed_acyclic_and_cyclic_contents_stay_correct() {
    let (_p, mut interp) = repl_interp("mixed");
    run_ok(&mut interp, r#"
from std.cell import cell
c = cell(none)
plain = [1, [2, 3], {"k": "v"}]
c.set({"self": c, "plain": plain})
"#);
    assert_eq!(interp.collect_cell_cycles(), 0);
    let v = run_value(&mut interp, "[c.get()[\"plain\"], c.get()[\"self\"] == c]");
    assert_eq!(v.repr(), "[[1, [2, 3], {\"k\": \"v\"}], true]");
}

#[test]
fn host_values_are_opaque_leaves_for_the_collector() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("hostopaque");
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.celltest import make_holder
c = cell(7)
h = make_holder(c)
c.set([c])
c = none
"#);
    assert_eq!(interp.collect_cell_cycles(), 0);
    assert_eq!(run_value(&mut interp, "h.held().get()[0] == h.held()"), Value::Bool(true));
    assert_eq!(interp.live_cell_count(), 1);
}

#[test]
fn collector_tracks_cells_returned_by_native_code_without_registration() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = collector_run(
        "rawcell",
        "from myapp.celltest import raw_cell, make_dropbox\nc = raw_cell(make_dropbox())\nh = c.get()\nc.set([c, h])\nc = none\nh = none\n",
    );
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
}

#[test]
fn collector_tracks_first_cell_nested_in_native_container() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("nestedfirst");
    // No std.cell creation happens first: this native call's list contains
    // the very first cell this interpreter sees.
    run_ok(&mut interp, r#"
from myapp.celltest import nested_cyclic
c = nested_cyclic()[0]
c.set([c])
c = none
"#);
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn collector_tracks_cells_passed_to_call_function() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("callargcell");
    run_ok(&mut interp, "function install(xs) { c = xs[0]\nc.set([c]) }\n");
    let install = interp.get_global("install").expect("install function");
    let cell = Value::cell(Value::None);
    let arg = Value::list(vec![cell]);
    interp.call_function(&install, &[arg.clone()]).expect("call install");
    drop(arg);
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn long_loop_creating_cycles_is_periodically_collected() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("longloop");
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.celltest import make_dropbox
for i in range(200) {
    t = cell(make_dropbox())
    t.set([t, t.get()])
    t = none
}
"#);
    let dropped = DROPS.load(Ordering::SeqCst);
    assert!(dropped >= 180, "automatic periodic collection must bound garbage, dropped={}", dropped);
    let _ = interp.collect_cell_cycles();
    assert_eq!(DROPS.load(Ordering::SeqCst), 200);
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn cell_free_scripts_pay_zero_collector_cost() {
    let (_p, mut interp) = repl_interp("cellfree");
    let v = run_value(&mut interp, "xs = [1, 2, 3]\nxs.append(4)\nxs.length()");
    assert_eq!(v, Value::int(4));
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(interp.collect_cell_cycles(), 0);
    assert_eq!(interp.cell_sweep_count(), 0);

    let (_p2, mut interp2) = repl_interp("importonly");
    run_ok(&mut interp2, "from std.cell import cell\nx = type(cell)\n");
    assert_eq!(interp2.cell_sweep_count(), 0);
    assert_eq!(interp2.live_cell_count(), 0);
}

#[test]
fn entry_file_run_collects_unreachable_cycles_at_end() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let project = TempProject::new("entrycollect");
    project.write(
        "main.lv",
        "from std.cell import cell\nfrom myapp.celltest import make_dropbox\nc = cell(make_dropbox())\nh = c.get()\nc.set([c, h])\nc = none\nh = none\n",
    );
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp.register_native_module(celltest_module()).expect("register");
    interp.run_entry_file(&project.entry()).expect("entry should run");
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn unimported_std_cell_costs_nothing_and_other_std_modules_stay_missing() {
    // Capability scoping (dev #16/#17 wiring): a bare interpreter has no
    // bundled modules enabled, so std.* imports are not-found until
    // register_bundled_modules() is called; registration alone runs no
    // sweep and creates no cells.
    let project = TempProject::new("lazy");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    assert_eq!(run_value(&mut interp, "type(print)"), Value::str("function"));
    assert_eq!(interp.cell_sweep_count(), 0);
    let e = run_err(&mut interp, "import std.math");
    assert!(e.msg().contains("module 'std.math' not found"), "{}", e.msg());
    let e = run_err(&mut interp, "import std.cell");
    assert!(e.msg().contains("module 'std.cell' not found"), "{}", e.msg());
    assert!(interp
        .register_native_module(NativeModule::new("std.cell"))
        .unwrap_err()
        .contains("'std' is reserved"));
    interp.register_bundled_modules().expect("register bundled modules");
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(run_value(&mut interp, "from std.cell import cell\ntype(cell(1))"), Value::str("cell"));
}
#[test]
fn collector_reclaims_cells_arriving_via_host_property() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = collector_run(
        "propertycell",
        "from myapp.celltest import make_holder\nh = make_holder(0)\nc = h.manual\nc = none\nh = none\n",
    );
    assert_eq!(DROPS.load(Ordering::SeqCst), 0, "cycle must be leaked-but-not-yet-collected before the sweep");
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1, "dropbox inside the property-returned manual cell must drop");
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn collector_reclaims_cells_arriving_via_iterator_step_and_next() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = collector_run(
        "iteratorcell",
        "from myapp.celltest import make_manual_seq\nit = make_manual_seq()\nfor x in it { }\nx = none\nit = none\n",
    );
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);

    DROPS.store(0, Ordering::SeqCst);
    let (_p2, mut interp2) = collector_run(
        "nextcell",
        "from myapp.celltest import make_manual_seq\nit = make_manual_seq()\npair = it.next()\ngot = pair[1]\npair = none\ngot = none\nit = none\n",
    );
    assert_eq!(interp2.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
}

#[test]
fn collector_reclaims_cells_arriving_via_callback_invoke_args() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = collector_run(
        "callbackcell",
        "from std.cell import cell\nfrom myapp.celltest import make_invoker\nholder = cell(none)\ninv = make_invoker()\ninv.store_callback(function(v) { holder.set(v) })\ninv.fire()\ninv = none\nholder.set(none)\n",
    );
    assert_eq!(DROPS.load(Ordering::SeqCst), 0);
    assert_eq!(interp.collect_cell_cycles(), 1);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
}

#[test]
fn promoted_cycle_survives_nursery_then_forced_collect_reclaims_exactly_it() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("promotedcycle");
    run_ok(&mut interp, "from std.cell import cell\nfrom myapp.celltest import make_dropbox, drop_count\ncells = []\nfor i in range(300) { cells.append(cell(i)) }\n");
    run_ok(&mut interp, "a = cell(none)\nb = cell(make_dropbox())\na.set(b)\nb.set([a, b.get()])\n");
    assert_eq!(interp.collect_scoped_cycles(), 0, "both cycle cells live via globals at the full sweep");
    run_ok(&mut interp, "a = none\nb = none\nfor i in range(32) { cells.append(cell(i)) }\n");
    assert_eq!(run_value(&mut interp, "drop_count()"), Value::int(0), "promoted cycle untouched by nursery sweeps");
    assert_eq!(interp.live_cell_count(), 334);
    assert_eq!(interp.collect_scoped_cycles(), 2, "forced full sweep reclaims exactly the promoted cycle");
    assert_eq!(run_value(&mut interp, "drop_count()"), Value::int(1));
    assert_eq!(interp.live_cell_count(), 332);
}

#[test]
fn repeated_get_on_large_cell_never_sweeps() {
    let (_p, mut interp) = repl_interp("bigget");
    run_ok(&mut interp, "from std.cell import cell\nc = cell(range(100000))\n");
    let before = interp.cell_sweep_count();
    let started = Instant::now();
    run_ok(&mut interp, "for i in range(2000) { x = c.get() }\n");
    assert_eq!(interp.cell_sweep_count(), before, "mere uses of a known cell must never trigger a sweep");
    assert!(started.elapsed() < Duration::from_secs(5), "repeated get must stay O(1) per call");
    assert_eq!(run_value(&mut interp, "length(c.get())"), Value::int(100000));
}

#[test]
fn cell_free_native_and_host_calls_never_register_or_sweep() {
    let (_p, mut interp) = repl_interp("cellfreehost");
    run_ok(&mut interp, r#"
from myapp.celltest import big_list, drop_count, make_holder
total = 0
for i in range(100) {
    xs = big_list()
    h = make_holder(0)
    n = drop_count()
    total = total + h.held() + xs.length()
}
"#);
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(run_value(&mut interp, "length(big_list())"), Value::int(1000));
    assert_eq!(interp.cell_sweep_count(), 0);
}
