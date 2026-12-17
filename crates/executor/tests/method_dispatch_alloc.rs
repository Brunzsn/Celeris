//! Allocation regression test for slow-path method dispatch (#98).
//!
//! This binary is intentionally a counting-allocator test binary with a
//! single test, so deltas of the global allocation counter around a run
//! are deterministic. The correctness cases run first with counting
//! disabled; the measured section then runs one warmed interpreter
//! twice (loop counts 0 and 3000) and subtracts, cancelling one-time
//! per-run setup (compilation, frame-pool growth, cell creation) so the
//! quotient is the exact per-iteration allocation count.
//!
//! Before the #98 fix, every captured method call cloned the root name
//! up to three times (`vm_root_name`, `vm_root_info`, and the repeat
//! inside `vm_read_place`), materialized owned key segments, and pushed
//! arguments into a fresh `Vec`: the `closure_state` bench script (three
//! captured cell calls per `inc()`) measured ~10 allocations per call
//! (30,268 allocations for 3,000 iterations). After the fix the root and
//! segments are borrowed/stack-resident and small positional argument
//! lists dispatch on a stack slice, so the exact per-iteration count is
//! zero.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::host::{Arity, Callback, HostContext, NativeModule, NativeResult};
use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

#[inline]
fn bump() {
    if COUNTING.load(Ordering::SeqCst) {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counter alongside.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn run_on(interp: &mut Interpreter, source: &str) -> Value {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    match interp.run_repl(&stmts) {
        Ok(Some(v)) => v,
        Ok(None) => Value::None,
        Err(e) => panic!("expected success, got error: {e}\nsource:\n{source}"),
    }
}

fn fresh_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp
}

/// Run `source` on a fresh interpreter; return the trailing value's repr.
fn repr_of(source: &str) -> String {
    run_on(&mut fresh_interp(), source).repr()
}

/// Run `source` on a fresh interpreter; format its error exactly.
fn err_of(source: &str) -> String {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    let mut interp = fresh_interp();
    match interp.run_repl(&stmts) {
        Ok(v) => panic!("expected error, got success: {:?}", v.map(|v| v.repr())),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    }
}

fn num(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64(),
        other => panic!("expected number, got {}", other.repr()),
    }
}

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-method-dispatch-{}-{}-{}", std::process::id(), name, n));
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

fn run_project(name: &str, files: &[(&str, &str)]) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = fresh_interp();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    (project, interp)
}

thread_local! {
    static CAPTURED: RefCell<Option<Callback>> = RefCell::new(None);
}

fn apply1_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}
fn capture_callback_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    CAPTURED.with(|cell| *cell.borrow_mut() = Some(cb));
    Ok(Value::None)
}
fn invoke_captured_fn(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let cb = CAPTURED.with(|cell| cell.borrow().clone());
    match cb {
        Some(cb) => ctx.invoke(&cb, &[]),
        None => Err(levitas_core::host::HostError::host("no callback captured")),
    }
}

#[test]
fn method_dispatch_correctness_and_allocations() {
    // ---- Captured cell method calls: exact script result -----------------
    assert_eq!(
        repr_of(
            "from std.cell import cell\n\
             function make_counter() {\n\
               c = cell(0)\n\
               return function() { c.set(c.get() + 1); return c.get() }\n\
             }\n\
             inc = make_counter()\n\
             s = 0\n\
             for i in range(3000) { s += inc() }\n\
             s"
        ),
        "4501500"
    );

    // ---- Global-root mutating places, COW aliasing, compound assign ------
    assert_eq!(repr_of("xs = []\nfor i in range(4) { xs.append(i) }\nxs"), "[0, 1, 2, 3]");
    assert_eq!(repr_of("b = {\"xs\": [1]}\nb.xs += [2]\nb.xs"), "[1, 2]");
    assert_eq!(repr_of("g = [[1], [2]]\ng[0].append(9)\ng"), "[[1, 9], [2]]");
    // COW: mutating through one alias must not leak into the other.
    assert_eq!(repr_of("a = [1]\nb = a\nb.append(2)\n[a, b]"), "[[1], [1, 2]]");
    // More than eight segments: heap-fallback segment views still borrow keys.
    let deep = format!("{}v", "a.".repeat(9));
    assert_eq!(
        repr_of(&format!(
            "d = {{\"v\": [1]}}\nfor i in range(9) {{ d = {{\"a\": d}} }}\nd.{deep}.append(2)\nd.{deep}"
        )),
        "[1, 2]"
    );

    // ---- #144 global empty-segment fast path: borrowed reads, slot
    // take/put mutation, alias names, and exact errors ------------------
    assert_eq!(repr_of("xs = [1, 2, 3]\ns = 0\nfor i in range(3) { s += xs.length() }\ns"), "9");
    assert_eq!(repr_of("xs = [1]\nys = xs\nxs.push(2)\n[ys, xs]"), "[[1], [1, 2]]");
    assert_eq!(repr_of("xs = [1]\nfunction add(v) { xs.append(v); return xs.length() }\nn = add(2)\n[xs, n]"), "[[1, 2], 2]");
    assert_eq!(repr_of("m = {}\nm.set(\"a\", 1)\n[m.get(\"a\"), m.has(\"a\"), m]"), "[1, true, {\"a\": 1}]");
    assert_eq!(repr_of("s = \"hi\"\nt = s.upper()\n[s, t]"), "[\"hi\", \"HI\"]");
    assert_eq!(repr_of("b = b\"hi\"\nb.append(33)\nb.hex()"), "\"686921\"");
    assert_eq!(repr_of("xs = [3, 1, 2]\nxs.sort()\nxs"), "[1, 2, 3]");
    assert_eq!(repr_of("xs = [1]\nys = xs.copy()\nys.append(2)\n[xs, ys]"), "[[1], [1, 2]]");
    assert_eq!(
        repr_of("function make() {\n  xs = [1, 2]\n  f = function() { return xs.length() }\n  return f()\n}\nmake()"),
        "2"
    );
    assert_eq!(err_of("xs = []\nxs.push()"), "err:arity:push() expects 1 argument(s), got 0:2");
    assert_eq!(err_of("xs = []\nxs.push(1, 2)"), "err:arity:push() expects 1 argument(s), got 2:2");
    assert_eq!(err_of("xs = [1]\nxs.foo()"), "err:type:list has no method 'foo':2");
    assert_eq!(err_of("xs = []\nxs.push(x = 1)"), "err:arity:push() does not accept keyword arguments:2");
    assert_eq!(err_of("s = \"  hi  \"\ns.trim(1)"), "err:arity:trim() expects 0 argument(s), got 1:2");
    assert_eq!(err_of("s = \"x\"\ns.append(1)"), "err:type:string has no method 'append':2");
    // ---- Exact dispatch errors (kind, message, line) ---------------------
    // Uninitialized local receiver.
    assert_eq!(
        err_of("function f() {\n  xs.append(1)\n  xs = [1]\n  return xs\n}\nf()"),
        "err:undefined:local variable 'xs' is used before assignment:2"
    );
    // Uninitialized captured receiver read through a closure.
    assert_eq!(
        err_of("from std.cell import cell\nfunction make() {\n  f = function() { return c.get() }\n  c = cell(0)\n  return f()\n}\nmake()"),
        "err:undefined:local variable 'c' is used before assignment:3"
    );
    // Undefined name receiver.
    assert_eq!(err_of("nope.append(1)"), "err:undefined:undefined variable 'nope':1");
    // Captured list mutation is rejected.
    assert_eq!(
        err_of("function make() {\n  xs = [1]\n  f = function() { return xs.append(2) }\n  return f()\n}\nmake()"),
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3"
    );
    // Captured list sort is rejected with the same error shape.
    assert_eq!(
        err_of("function make() {\n  xs = [2, 1]\n  f = function() { xs.sort(); return xs }\n  return f()\n}\nmake()"),
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3"
    );

    // ---- Sort with a comparator key function (global place) --------------
    assert_eq!(
        repr_of("function neg(x) { return -x }\nxs = [3, 1, 2]\nxs.sort(neg)\nxs"),
        "[3, 2, 1]"
    );

    // ---- Module namespace calls: positional and keyword arguments --------
    let (_p, mut interp) = run_project(
        "namespace",
        &[
            (
                "mod.lv",
                "function add(a, b) { return a + b }\nfunction greet(name, punct) { return name + punct }\n",
            ),
            (
                "main.lv",
                "import mod as m\nresult = [m.add(20, 22), m.greet(name = \"hi\", punct = \"!\"), m.greet(\"yo\", punct = \"?\")]\n",
            ),
        ],
    );
    assert_eq!(run_on(&mut interp, "result").repr(), "[42, \"hi!\", \"yo?\"]");

    // ---- From-imported function keywords; imported mutation error --------
    let (_p, mut interp) = run_project(
        "fromimport",
        &[
            ("mod.lv", "function greet(name, punct) { return name + punct }\n"),
            (
                "main.lv",
                "from mod import greet\nresult = greet(punct = \"?\", name = \"ada\")\n",
            ),
        ],
    );
    assert_eq!(run_on(&mut interp, "result").repr(), "\"ada?\"");

    let project = TempProject::new("imported-mutation");
    project.write("mod.lv", "items = [1]\n");
    project.write("main.lv", "from mod import items\nitems.append(2)\n");
    let mut interp = fresh_interp();
    let e = interp.run_entry_file(&project.entry()).expect_err("imported mutation should fail");
    assert_eq!(
        format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
        "err:immutable:cannot mutate imported binding 'items' (read-only):2"
    );
    drop(project);

    // ---- Async module function: lazy task, args stay correct -------------
    let (_p, mut interp) = run_project(
        "asyncmodule",
        &[
            (
                "mod.lv",
                "async function work(box) { box.set(box.get() + 1); return box.get() }\n",
            ),
            (
                "main.lv",
                "from std.cell import cell\nimport mod as m\nbox = cell(41)\nt = m.work(box)\nbefore = box.get()\nr = await t\nresult = [before, r, box.get()]\n",
            ),
        ],
    );
    assert_eq!(run_on(&mut interp, "result").repr(), "[41, 42, 42]");

    // ---- Host callbacks through the slice call path -----------------------
    let project = TempProject::new("hostcallback");
    project.write(
        "main.lv",
        "from myapp.test import apply1, capture_callback, invoke_captured\n\
         from std.cell import cell\n\
         box = cell(1)\n\
         inc = function(x) { x.set(x.get() + 1); return x.get() }\n\
         r1 = apply1(inc, box)\n\
         bump = function() { box.set(box.get() + 10); return box.get() }\n\
         capture_callback(bump)\n\
         r2 = invoke_captured()\n\
         result = [r1, r2, box.get()]\n",
    );
    let mut interp = fresh_interp();
    interp
        .register_native_module(
            NativeModule::new("myapp.test")
                .function("apply1", Arity::Exact(2), apply1_fn)
                .function("capture_callback", Arity::Exact(1), capture_callback_fn)
                .function("invoke_captured", Arity::Exact(0), invoke_captured_fn),
        )
        .expect("register test module");
    interp.run_entry_file(&project.entry()).expect("entry should run");
    assert_eq!(run_on(&mut interp, "result").repr(), "[2, 12, 12]");
    drop(project);

    // ---- Embedding call_function on a borrowed slice ----------------------
    let mut interp = fresh_interp();
    run_on(&mut interp, "function plus_one(x) { return x + 1 }\nplus_one");
    let func = interp.get_global("plus_one").expect("plus_one global");
    let called = interp.call_function(&func, &[Value::int(41)]).expect("call_function");
    assert_eq!(called.repr(), "42");

    // ---- Exact allocation count for captured method dispatch -------------
    // The script is defined once; the measured runs invoke the already
    // compiled `run` through the embedding slice API, so no compilation
    // or re-import cost enters the deltas and the twin runs differ only
    // in loop iterations.
    let mut interp = fresh_interp();
    run_on(
        &mut interp,
        "from std.cell import cell\n\
         function make_counter() {\n\
           c = cell(0)\n\
           return function() {\n\
             c.set(c.get() + 1)\n\
             return c.get()\n\
           }\n\
         }\n\
         function run(n) {\n\
           inc = make_counter()\n\
           s = 0\n\
           i = 0\n\
           while i < n {\n\
             s += inc()\n\
             i += 1\n\
           }\n\
           return s\n\
         }",
    );
    let run_fn = interp.get_global("run").expect("run global");
    let call_run = |interp: &mut Interpreter, n: i64| -> Value {
        interp.call_function(&run_fn, &[Value::int(n)]).expect("run(n) call")
    };
    // Warm-up (counting off): one full run settles frame pools, and a
    // burst of empty runs pre-grows the per-interpreter registries
    // (task/cell tracking maps) past their early capacity thresholds,
    // so the counted runs below allocate only their steady-state
    // per-run setup, identically for both twins.
    let warm = call_run(&mut interp, 3000);
    assert_eq!(num(&warm), 4_501_500.0);
    for _ in 0..24 {
        let _ = call_run(&mut interp, 0);
    }

    let start = ALLOCS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let zero = call_run(&mut interp, 0);
    COUNTING.store(false, Ordering::SeqCst);
    let zero_allocs = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
    assert_eq!(num(&zero), 0.0);

    let start = ALLOCS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let full = call_run(&mut interp, 3000);
    COUNTING.store(false, Ordering::SeqCst);
    let full_allocs = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
    assert_eq!(num(&full), 4_501_500.0);

    // Each iteration is one closure call performing three captured cell
    // method calls (`c.get()`, `c.set(...)`, `c.get()`) plus while-loop
    // bookkeeping. The twin subtraction cancels per-run setup, so the
    // quotient is the exact per-iteration count: zero allocations.
    let per_iteration = full_allocs
        .saturating_sub(zero_allocs)
        .checked_div(3000)
        .unwrap_or(usize::MAX);
    println!(
        "method_dispatch_alloc: run(0)={zero_allocs} allocs, run(3000)={full_allocs} allocs, per-iteration={per_iteration}"
    );
    assert_eq!(
        full_allocs - zero_allocs,
        per_iteration * 3000,
        "run(0)={zero_allocs} allocs, run(3000)={full_allocs} allocs: per-iteration allocation count is not exact"
    );
    assert_eq!(
        per_iteration, 0,
        "captured method dispatch allocated {per_iteration} time(s) per inc() iteration (run(0)={zero_allocs}, run(3000)={full_allocs}); pre-fix count was ~10"
    );
}