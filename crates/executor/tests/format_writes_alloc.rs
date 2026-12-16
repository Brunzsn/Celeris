//! Allocation regression test for direct-write f-strings (#90).
//!
//! This binary is intentionally a counting-allocator test in the
//! workspace: a single test runs one script at a time on the main
//! thread, so deltas of the global allocation counter around a run are
//! deterministic. Warm-up runs (counter disabled) settle interpreter
//! structures; the measured runs loop an f-string assignment 1,000 vs
//! 2,000 times. The two runs differ only in the loop-count literal, so
//! their setup allocations are identical and the difference is exactly
//! 1,000 iterations of per-iteration allocations. Before the fix
//! `s = f"value={i}"` allocated ~4 times per iteration (output buffer
//! growth/realloc, `format!` temp, `format_number` temp, Rc box); after
//! the direct-write fix it allocates only the result: output String
//! buffer (pre-sized from the literal parts + per-register estimate) +
//! `Rc<String>` box = 2 per iteration, with no growth realloc inside
//! the measured shapes and no per-interpolation temporaries.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
        unsafe { System.dealloc(ptr, layout) };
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
    match interp.run_repl(&stmts) {
        Ok(Some(v)) => v,
        Ok(None) => Value::None,
        Err(e) => panic!("expected success, got error: {e}\nsource:\n{source}"),
    }
}

/// Allocations during one warmed run of `source`; also returns its value.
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

const CONTROL: &str = r##"s = 0
for i in range(NNN) { s = i }
s"##;

const SIMPLE: &str = r##"s = ""
for i in range(NNN) { s = f"value={i}" }
s"##;

const MULTI: &str = r##"s = ""
for i in range(NNN) { s = f"{i}-{i}-{i}-{i}" }
s"##;

#[test]
fn fstring_direct_writes_allocate_result_only_per_iteration() {
    // Control loop with no formatting: the 2,000-iteration run minus the
    // 1,000-iteration run isolates pure per-iteration loop cost (0).
    let (control_1000, control_value_1000) = measured_allocations("control_1000", &loop_source(CONTROL, 1000));
    assert_eq!(control_value_1000.repr(), "999");
    let (control_2000, control_value_2000) = measured_allocations("control_2000", &loop_source(CONTROL, 2000));
    assert_eq!(control_value_2000.repr(), "1999");
    let control_delta = control_2000.saturating_sub(control_1000);
    println!("control per-1000-iterations delta: {control_delta}");

    // Simple f-string: per iteration exactly the result allocations
    // (output buffer + Rc box = 2), no format-number/format! temporaries
    // and no growth realloc beyond the pre-sized capacity.
    let (simple_1000, simple_value_1000) = measured_allocations("fstring_simple_1000", &loop_source(SIMPLE, 1000));
    assert_eq!(simple_value_1000.repr(), "\"value=999\"");
    let (simple_2000, simple_value_2000) = measured_allocations("fstring_simple_2000", &loop_source(SIMPLE, 2000));
    assert_eq!(simple_value_2000.repr(), "\"value=1999\"");
    let simple_delta = simple_2000.saturating_sub(simple_1000);
    println!("fstring_simple per-1000-iterations delta: {simple_delta}");
    assert_eq!(simple_delta, control_delta + 2000, "fstring_simple allocated more than buffer+Rc per iteration");
    assert_eq!(simple_delta, 2000, "fstring_simple per-iteration allocations must be result-only (2)");

    // Multi-interpolation f-string: four registers per iteration still
    // cost only the result buffer + Rc box -- no per-register temporaries.
    let (multi_1000, multi_value_1000) = measured_allocations("fstring_multi_1000", &loop_source(MULTI, 1000));
    assert_eq!(multi_value_1000.repr(), "\"999-999-999-999\"");
    let (multi_2000, multi_value_2000) = measured_allocations("fstring_multi_2000", &loop_source(MULTI, 2000));
    assert_eq!(multi_value_2000.repr(), "\"1999-1999-1999-1999\"");
    let multi_delta = multi_2000.saturating_sub(multi_1000);
    println!("fstring_multi per-1000-iterations delta: {multi_delta}");
    assert_eq!(multi_delta, control_delta + 2000, "fstring_multi allocated more than buffer+Rc per iteration");
    assert_eq!(multi_delta, 2000, "fstring_multi per-iteration allocations must be result-only (2)");
}
