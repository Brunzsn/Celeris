//! Allocation regression test for the VM frame pool (#97).
//!
//! This binary is the second counting-allocator test in the workspace;
//! like `pattern_match_alloc.rs` it contains a single test, so deltas of
//! the global allocation counter around a run on a reused interpreter are
//! deterministic. The frame pool lives on the `Interpreter`, so warm-up
//! and measured runs share one interpreter: the warm-up run populates the
//! pool (deep recursion unwinds ~200 frames), and a measured run after
//! that must reuse those frames instead of allocating fresh `registers`
//! and `bound_params` Vecs per recursive call. Before the budgeted-pool
//! fix only 16 frames were retained, so each measured `even(200)` loop
//! (20 iterations) allocated ~184 frames x 2 Vecs x 20 = ~7,360 times.
//! A shallow-call control (same number of calls, depth 1) on the same
//! interpreter measures the remaining per-run setup baseline (lex /
//! parse / compile), which the deep run must stay close to.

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

/// Allocations during one run of `source` on the already-warmed
/// interpreter; also returns its value.
fn measured_allocations(interp: &mut Interpreter, label: &str, source: &str) -> (usize, Value) {
    let start = ALLOCS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let value = run_on(interp, source);
    COUNTING.store(false, Ordering::SeqCst);
    let delta = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
    println!(
        "{label}: {delta} allocations for the measured run; result {}",
        value.repr()
    );
    (delta, value)
}

fn num(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64(),
        other => panic!("expected number, got {}", other.repr()),
    }
}

// The exact bench shape from the issue: 20 iterations of depth-200
// mutual recursion (~4,020 calls).
const DEEP: &str = "function even(n) {\n  if n == 0 { return true }\n  return odd(n - 1)\n}\nfunction odd(n) {\n  if n == 0 { return false }\n  return even(n - 1)\n}\nfunction run() {\n  s = 0\n  for i in range(20) { if even(200) { s += 1 } }\n  return s\n}\nrun()";

// Same call count at depth 1: only run setup (lex/parse/compile and one
// shallow frame, pooled after warm-up) should allocate.
const CONTROL: &str = "function inc(n) { return n + 1 }\ns = 0\nfor i in range(4020) { s += inc(i) - i }\ns";

// Keyword/default binding across deep runs: a stale `bound_params`
// (not cleared on recycle) would report a duplicate binding or apply a
// stale default on the next call reusing the pooled frame.
const KEYWORD: &str = "function count(n, acc=100) { if n == 0 { return acc } return count(n - 1, acc=acc + 1) }\n[count(3), count(3, acc=7), count(0), count(n=2, acc=5)]";

// Deep recursion through try/finally frames (try_states retained in
// pooled frames must be reset for the next call).
const TRY_DEEP: &str = "function down(n) { try { if n == 0 { return 0 } return down(n - 1) + 1 } finally { } }\ndown(200)";

#[test]
fn frame_pool_deep_recursion_allocations() {
    let mut interp = Interpreter::new();

    // Correctness on the shared interpreter, interleaving runs so stale
    // registers / bound_params / try_states from a pooled frame would
    // corrupt a later run. Counting is off here.
    assert_eq!(num(&run_on(&mut interp, DEEP)), 20.0);
    assert_eq!(run_on(&mut interp, KEYWORD).repr(), "[103, 10, 100, 7]");
    assert_eq!(num(&run_on(&mut interp, TRY_DEEP)), 200.0);
    assert_eq!(num(&run_on(&mut interp, DEEP)), 20.0);
    assert_eq!(run_on(&mut interp, KEYWORD).repr(), "[103, 10, 100, 7]");

    // Warm the shallow control's pooled frame, then measure control and
    // deep runs back to back on the same interpreter. The pool now holds
    // the deep frames from the correctness runs above.
    assert_eq!(num(&run_on(&mut interp, CONTROL)), 4020.0);
    let (control_allocs, control_value) = measured_allocations(&mut interp, "control", CONTROL);
    assert_eq!(num(&control_value), 4020.0);

    let (deep_allocs, deep_value) = measured_allocations(&mut interp, "deep", DEEP);
    assert_eq!(num(&deep_value), 20.0);

    // A second measured deep run must stay at the same level: retained
    // pool memory is bounded, so repeated runs neither re-allocate the
    // frames nor grow the pool without limit.
    let (deep2_allocs, deep2_value) = measured_allocations(&mut interp, "deep-repeat", DEEP);
    assert_eq!(num(&deep2_value), 20.0);

    // Slack over the shallow control covers the deep script's larger
    // lex/parse/compile setup; it sits far below the pre-fix mechanism
    // (~7,360 frame Vec allocations per deep run), proving the pooled
    // frames are reused.
    const MAX_DEEP_OVER_CONTROL: usize = 500;
    assert!(
        deep_allocs <= control_allocs + MAX_DEEP_OVER_CONTROL,
        "deep recursion allocated {deep_allocs} times in one measured run (control {control_allocs}); pooled frames are not being reused"
    );
    assert!(
        deep2_allocs <= control_allocs + MAX_DEEP_OVER_CONTROL,
        "repeated deep recursion allocated {deep2_allocs} times (control {control_allocs}); pool reuse is not stable across runs"
    );
}