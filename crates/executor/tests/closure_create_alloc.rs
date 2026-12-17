//! Allocation regression test for closure creation (#99).
//!
//! This binary is a counting-allocator test in the workspace; like
//! format_writes_alloc.rs it contains a single test, so deltas of the
//! global allocation counter around runs are deterministic. Measured
//! runs loop closure creation 1,000 vs 2,000 times; the two runs differ
//! only in the loop-count literal, so their setup allocations are
//! identical and the difference is exactly 1,000 iterations of
//! per-iteration allocations (minus the no-closure control delta).
//!
//! Design counts per closure creation (OP_MAKE_CLOSURE), with
//! inline Captures storage on VmFunctionVal (#99):
//! - capture-free: 1 allocation, the Rc<VmFunctionVal> box only
//!   (Captures::Empty; module identity and proto name are Rc<str>
//!   refcount bumps, no String allocation).
//! - exactly 1 capture (including named functions): 1 allocation,
//!   the box only (Captures::One inline; no captures allocation).
//! - 2..=8 captures: 2 allocations, the Rc<[Option<Value>]> Many
//!   box built in one allocation from an exact-size stack array
//!   (only the used slots initialized, #154; no temporary Vec
//!   buffer) plus the function box. Both crates forbid
//!   unsafe_code, so the one-allocation Rc::new_uninit_slice route
//!   (which needs unsafe slot writes) is unavailable for the Many
//!   slice; the exact-size array route needs no unsafe and never
//!   zeroes the former collector's 8-slot array.
//! - more than 8 captures: 3 allocations, the documented fallback
//!   (pre-sized Vec buffer + Rc copy + function box).
//! Frame captures hold the same Captures enum, so calling a
//! one-capture closure clones One (a handle clone, no allocation)
//! instead of materialising an Rc slice per call.
//!
//! Before this fix a one-capture closure cost ~4 allocations per
//! creation (capture Vec, Rc copy, module_identity String, function
//! box; plus a name String for named functions).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::{Captures, Value, VmFunctionVal};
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
// arguments and only updates the gated counter alongside.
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

fn run(source: &str) -> Value {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    match interp.run_repl(&stmts) {
        Ok(Some(v)) => v,
        Ok(None) => Value::None,
        Err(e) => panic!("expected success, got error: {e}\nsource:\n{source}"),
    }
}

fn run_err(source: &str) -> String {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    match interp.run_repl(&stmts) {
        Ok(_) => panic!("expected error, got success\nsource:\n{source}"),
        Err(e) => format!("{e}"),
    }
}

/// Allocations during one warmed run of source; also returns its value.
fn measured_allocations(label: &str, source: &str) -> (usize, Value) {
    let warm = run(source);
    let start = ALLOCS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let value = run(source);
    COUNTING.store(false, Ordering::SeqCst);
    let delta = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
    println!("{label}: {delta} allocations for the measured run; result {}", value.repr());
    assert_eq!(warm.repr(), value.repr(), "{label}: warm-up and measured runs differ");
    (delta, value)
}

fn loop_source(template: &str, iterations: u32) -> String {
    template.replace("NNN", &iterations.to_string())
}

/// Per-1000-iterations allocation delta of shape over the control.
fn per_1000_delta(label: &str, template: &str, control_delta: usize) -> usize {
    let (a1000, v1000) = measured_allocations(&format!("{label}_1000"), &loop_source(template, 1000));
    let (a2000, v2000) = measured_allocations(&format!("{label}_2000"), &loop_source(template, 2000));
    assert_eq!(v1000.repr(), "1000", "{label}_1000 result");
    assert_eq!(v2000.repr(), "2000", "{label}_2000 result");
    let delta = a2000.saturating_sub(a1000);
    println!("{label} per-1000-iterations delta: {delta} (control {control_delta})");
    delta.saturating_sub(control_delta)
}

const CONTROL: &str = "function run() {\n  s = 0\n  for i in range(NNN) { s += 1 }\n  return s\n}\nrun()";

const CAPTURE_FREE: &str = "function run() {\n  s = 0\n  for i in range(NNN) { f = x => x + 1; s += 1 }\n  return s\n}\nrun()";

const ONE_CAPTURE: &str = "function run() {\n  k = 5\n  s = 0\n  for i in range(NNN) { f = x => x + k; s += 1 }\n  return s\n}\nrun()";

const MULTI_CAPTURE: &str = "function run() {\n  a = 1; b = 2; c = 3\n  s = 0\n  for i in range(NNN) { f = x => x + a + b + c; s += 1 }\n  return s\n}\nrun()";

const TWO_CAPTURE: &str = "function run() {\n  a = 1; b = 2\n  s = 0\n  for i in range(NNN) { f = x => x + a + b; s += 1 }\n  return s\n}\nrun()";

const EIGHT_CAPTURE: &str = "function run() {\n  l1 = 1; l2 = 2; l3 = 3; l4 = 4; l5 = 5; l6 = 6; l7 = 7; l8 = 8\n  s = 0\n  for i in range(NNN) { f = x => x + l1 + l2 + l3 + l4 + l5 + l6 + l7 + l8; s += 1 }\n  return s\n}\nrun()";

const NINE_CAPTURES: &str = "function run() {\n  l1 = 1; l2 = 2; l3 = 3; l4 = 4; l5 = 5; l6 = 6; l7 = 7; l8 = 8; l9 = 9\n  s = 0\n  for i in range(NNN) { f = x => x + l1 + l2 + l3 + l4 + l5 + l6 + l7 + l8 + l9; s += 1 }\n  return s\n}\nrun()";

const NAMED_ONE_CAPTURE: &str = "function run() {\n  k = 5\n  s = 0\n  for i in range(NNN) { function adder(x) { return x + k }; s += 1 }\n  return s\n}\nrun()";

#[test]
fn closure_creation_allocations_and_capture_semantics() {
    println!("size_of VmFunctionVal={} Captures={} Value={} Option<Value>={}", std::mem::size_of::<VmFunctionVal>(), std::mem::size_of::<Captures>(), std::mem::size_of::<Value>(), std::mem::size_of::<Option<Value>>());
    // ---- capture semantics (counting off) ----
    // Snapshot isolation: mutating the source local after creation does
    // not change the captured value.
    assert_eq!(run("function make() { k = 5; f = x => x + k; k = 99; return f }\nf = make()\nf(1)").repr(), "6");
    // Each loop iteration captures that iteration's value.
    assert_eq!(run("function make() { fs = []; for x in [1, 2, 3] { fs.append(() => x) }; return [fs[0](), fs[1](), fs[2]()] }\nmake()").repr(), "[1, 2, 3]");
    // Cell captures share the cell handle: increments persist across calls.
    assert_eq!(run("from std.cell import cell\nfunction make() { c = cell(10); function inc() { c.set(c.get() + 1); return c.get() }; return inc }\nf = make()\n[f(), f(), f()]").repr(), "[11, 12, 13]");
    // Nested closures: inner reads the outer capture (ParentCapture)
    // plus its own captured local (ParentLocal).
    assert_eq!(run("function grand() { g = 7; function outer() { o = 1; function inner(x) { return x + g + o }; return inner }; return outer() }\nf = grand()\nf(10)").repr(), "18");
    // Capture order/indexing with distinct weights.
    assert_eq!(run("function make() { a = 1; b = 2; c = 3; return x => x + a * 100 + b * 10 + c }\nf = make()\nf(0)").repr(), "123");
    // Nine captures (spill path) keep order and values.
    assert_eq!(run("function make() { l1 = 1; l2 = 2; l3 = 3; l4 = 4; l5 = 5; l6 = 6; l7 = 7; l8 = 8; l9 = 9; return x => x + l1 + l2 + l3 + l4 + l5 + l6 + l7 + l8 + l9 }\nf = make()\nf(100)").repr(), "145");
    // Two captures (#154 exact-size arm): order and values.
    assert_eq!(run("function make() { a = 1; b = 2; return x => [a, b, x] }\nf = make()\nf(9)").repr(), "[1, 2, 9]");
    // Eight captures (#154 upper exact-size boundary): order and values.
    assert_eq!(run("function make() { l1 = 1; l2 = 2; l3 = 3; l4 = 4; l5 = 5; l6 = 6; l7 = 7; l8 = 8; return x => [l1, l2, l3, l4, l5, l6, l7, l8] }\nf = make()\nf(0)").repr(), "[1, 2, 3, 4, 5, 6, 7, 8]");
    // Uninitialized markers keep their positions in a 2-capture
    // closure: reading either one raises its own name's error.
    let err = run_err("function outer() { b = 2; function inner() { return a + b } a = 1; return inner() }\nouter()");
    assert!(err.contains("local variable 'a' is used before assignment"), "first-capture error was: {err}");
    let err = run_err("function outer() { a = 1; function inner() { return a + b } b = 2; return inner() }\nouter()");
    assert!(err.contains("local variable 'b' is used before assignment"), "second-capture error was: {err}");
    // A Cell captured alongside a plain local (#154 small-arm cell
    // path): the cell handle is shared (mutations persist) while
    // the plain capture stays snapshot-isolated.
    assert_eq!(run("from std.cell import cell\nfunction make() { c = cell(10); k = 5; function inc() { c.set(c.get() + 1); return [c.get(), k] } k = 99; return inc }\nf = make()\n[f(), f()]").repr(), "[[11, 5], [12, 5]]");
    // Named function display carries the proto name.
    assert_eq!(run("function adder(x) { return x }\nadder").repr(), "<fn adder>");
    // Arity errors name the function (name resolved from the shared
    // Rc<str> without a per-closure String clone).
    let err = run_err("function adder(x) { return x }\nadder(1, 2)");
    assert!(err.contains("function 'adder' expects at most 1 argument(s), got 2"), "arity error was: {err}");

    // ---- allocation counts (counting on, differential) ----
    let (c1000, _) = measured_allocations("control_1000", &loop_source(CONTROL, 1000));
    let (c2000, _) = measured_allocations("control_2000", &loop_source(CONTROL, 2000));
    let control_delta = c2000.saturating_sub(c1000);
    println!("control per-1000-iterations delta: {control_delta}");

    // Capture-free: only the Rc<VmFunctionVal> box per closure.
    assert_eq!(per_1000_delta("capture_free", CAPTURE_FREE, control_delta), 1000, "capture-free closure must allocate only the function box");
    // One capture: inline Captures::One, so only the function box.
    assert_eq!(per_1000_delta("one_capture", ONE_CAPTURE, control_delta), 1000, "one-capture closure must allocate only the function box (inline Captures::One)");
    // Two captures: exact-size array, Many Rc slice (1) + box (1).
    assert_eq!(per_1000_delta("two_capture", TWO_CAPTURE, control_delta), 2000, "two-capture closure (exact-size array) must allocate captures slice + function box only");
    // Eight captures: exact-size upper boundary, same counts.
    assert_eq!(per_1000_delta("eight_captures", EIGHT_CAPTURE, control_delta), 2000, "eight-capture closure (exact-size boundary) must allocate captures slice + function box only");
    // Three captures: Many Rc slice (1) + function box (1).
    assert_eq!(per_1000_delta("multi_capture", MULTI_CAPTURE, control_delta), 2000, "multi-capture closure (<=8) must allocate captures slice + function box only");
    // Named one-capture: name/module identity are Rc bumps (0 allocs).
    assert_eq!(per_1000_delta("named_one_capture", NAMED_ONE_CAPTURE, control_delta), 1000, "named one-capture closure must allocate only the function box (inline One, Rc-bump name/identity)");
    // Nine captures: documented spill fallback (Vec + Rc copy + box).
    assert_eq!(per_1000_delta("nine_captures", NINE_CAPTURES, control_delta), 3000, "nine-capture closure must use the Vec-spill fallback (3 allocations)");
}
