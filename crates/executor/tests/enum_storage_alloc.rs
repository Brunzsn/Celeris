//! Allocation regression test for enum value storage (#100).
//!
//! This binary is intentionally a counting-allocator test with a
//! single test function: measurements run one script at a time, so
//! deltas of the global allocation counter are deterministic. Each
//! shape is measured at two loop counts (1,000 and 2,000 iterations)
//! after an uncounted warm-up run, and the per-iteration count is
//! the slope between the two runs — one-time interpreter setup
//! (compile, frame/globals, construct-index cache) is identical in
//! both runs and cancels out.
//!
//! Expected slopes after the #100 storage change (variant index +
//! `Vec<Value>` in declaration order, no name Strings):
//! - one/multi-field construction: 2 allocations per construction
//!   (the exact-capacity fields buffer + the `Rc<EnumVal>` box);
//!   the OP_CONSTRUCT_PREPARE variant name is an interned `Rc<str>`
//!   clone (refcount bump, no allocation) and validation/build
//!   re-scans compile-time metadata instead of allocating a
//!   slot_regs Vec or (name, value) pairs.
//! - nullary variant evaluation/construction: 1 allocation (the
//!   Rc box; the empty fields Vec allocates no buffer).
//! - pattern matching a pre-built value: 0 allocations (field
//!   access is the declared-index lookup, bindings write directly).
//!
//! Before #100 a one-field construction allocated 5+ per iteration
//! (prepare String clone, slot_regs Vec, ordered (String, Value)
//! Vec, field-name String clone, variant String, Rc box) and a
//! nullary evaluation allocated 2 (variant String + Rc box).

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
    println!(
        "{label}: {delta} allocations for the measured run; result {}",
        value.repr()
    );
    assert_eq!(
        warm.repr(),
        value.repr(),
        "{label}: warm-up and measured runs differ"
    );
    (delta, value)
}

fn num(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64(),
        other => panic!("expected number, got {}", other.repr()),
    }
}

/// Assert the exact per-iteration allocation slope for a loop shape
/// by measuring the same script at 1,000 and 2,000 iterations. The
/// script's result must be the iteration count in both runs (each
/// shape sums 1 per iteration), which also pins script semantics.
fn assert_per_iteration_allocations(label: &str, shape: &dyn Fn(usize) -> String, expected: usize) {
    let source_1000 = shape(1000);
    let source_2000 = shape(2000);
    let (allocs_1000, value_1000) = measured_allocations(&format!("{label}_1000"), &source_1000);
    let (allocs_2000, value_2000) = measured_allocations(&format!("{label}_2000"), &source_2000);
    assert_eq!(num(&value_1000), 1000.0, "{label}_1000 result");
    assert_eq!(num(&value_2000), 2000.0, "{label}_2000 result");
    let slope = allocs_2000 - allocs_1000;
    println!("{label}: {slope} allocations per 1000 iterations ({expected} expected)");
    assert_eq!(
        slope,
        expected * 1000,
        "{label}: expected {expected} allocations per iteration          (1000-run {allocs_1000}, 2000-run {allocs_2000})"
    );
}

#[test]
fn enum_storage_construction_allocations() {
    // One-field payload: Expr.Num { value: i } — fields buffer + Rc box.
    assert_per_iteration_allocations(
        "payload_one_field",
        &|n| format!(
            "enum Expr {{ Num {{ value }}, Add {{ left, right }}, Neg {{ operand }} }}\n\
             function run() {{ s = 0 for i in range({n}) {{ e = Expr.Num {{ value: i }} s += 1 }} return s }}\n\
             run()"
        ),
        2,
    );

    // Two-field payload in declaration order: still exactly 2.
    assert_per_iteration_allocations(
        "payload_two_fields",
        &|n| format!(
            "enum Expr {{ Num {{ value }}, Add {{ left, right }}, Neg {{ operand }} }}\n\
             function run() {{ s = 0 for i in range({n}) {{ e = Expr.Add {{ left: i, right: i }} s += 1 }} return s }}\n\
             run()"
        ),
        2,
    );

    // Three-field payload with supplied fields out of order.
    assert_per_iteration_allocations(
        "payload_three_fields_reordered",
        &|n| format!(
            "enum P {{ V {{ x, y, z }} }}\n\
             function run() {{ s = 0 for i in range({n}) {{ e = P.V {{ z: i, x: i, y: i }} s += 1 }} return s }}\n\
             run()"
        ),
        2,
    );

    // Nullary variant evaluation (Color.Red): Rc box only.
    assert_per_iteration_allocations(
        "nullary_evaluation",
        &|n| format!(
            "enum Color {{ Red, Green, Blue }}\n\
             function run() {{ s = 0 for i in range({n}) {{ c = Color.Red s += 1 }} return s }}\n\
             run()"
        ),
        1,
    );

    // Nullary variant braces construction (Color.Red {}): Rc box only.
    assert_per_iteration_allocations(
        "nullary_construction",
        &|n| format!(
            "enum Color {{ Red, Green, Blue }}\n\
             function run() {{ s = 0 for i in range({n}) {{ c = Color.Red {{}} s += 1 }} return s }}\n\
             run()"
        ),
        1,
    );

    // Pattern matching a pre-built Declared value: zero allocations
    // per iteration (declared-index field access, direct bindings).
    assert_per_iteration_allocations(
        "pattern_match_declared",
        &|n| format!(
            "enum Expr {{ Num {{ value }}, Add {{ left, right }}, Neg {{ operand }} }}\n\
             tree = Expr.Add {{ left: Expr.Num {{ value: 5 }}, right: Expr.Neg {{ operand: Expr.Num {{ value: 7 }} }} }}\n\
             function run() {{ s = 0 for i in range({n}) {{ s += match tree {{ Expr.Num {{ value }} => 0 Expr.Add {{ left: Expr.Num {{ value: v }}, right: Expr.Neg {{ operand: Expr.Num {{ value: w }} }} }} => v + w - 11 _ => 0 }} }} return s }}\n\
             run()"
        ),
        0,
    );
}
