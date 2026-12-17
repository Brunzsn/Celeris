//! Allocation regression test for record literal construction (#150).
//!
//! This binary is intentionally a counting-allocator test with a
//! single test function: measurements run one script at a time, so
//! deltas of the global allocation counter are deterministic. Each
//! shape is measured at two loop counts (1,000 and 2,000 iterations)
//! after an uncounted warm-up run, and the per-iteration count is
//! the slope between the two runs — one-time interpreter setup
//! (compile, frame/globals, construct-index cache) is identical in
//! both runs and cancels out. This mirrors enum_storage_alloc.rs
//! (#100).
//!
//! Expected slopes after #150 (values buffer + Rc<RecordVal> box
//! only; no per-literal slot_regs Vec in any path, and the common
//! declaration-order form also skips the construct-index cache):
//! - non-empty record literal (in declaration order, reordered,
//!   aliased head, wide): 2 allocations per construction (the
//!   exact-capacity fields buffer + the Rc box).
//! - nested literals: 2 per literal level (4 for a record wrapping
//!   a record).
//! - empty record literal: 1 allocation (the Rc box; the empty
//!   fields Vec allocates no buffer).
//!
//! Before #150 a non-empty literal allocated 3 per iteration
//! (slot_regs Vec<Option<u16>> + fields Vec + Rc box) and a nested
//! literal 6 per iteration; the empty literal was already 1.
//! Measured against the pre-fix code with this file (slope per
//! 1,000 iterations): two-field in-order 3000, two-field
//! reordered 3000, one-field 3000, aliased head 3000, nested
//! 6000, empty 1000, wide16 in-order 3000, wide16 reversed 3000.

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

/// Measure the exact per-iteration allocation slope for a loop shape
/// (script at 1,000 vs 2,000 iterations; result must be the iteration
/// count). Failures are collected so one run reports every shape;
/// the caller asserts the collection is empty.
fn check_per_iteration_allocations(
    failures: &mut Vec<String>,
    label: &str,
    shape: &dyn Fn(usize) -> String,
    expected: usize,
) {
    let source_1000 = shape(1000);
    let source_2000 = shape(2000);
    let (allocs_1000, value_1000) = measured_allocations(&format!("{label}_1000"), &source_1000);
    let (allocs_2000, value_2000) = measured_allocations(&format!("{label}_2000"), &source_2000);
    assert_eq!(num(&value_1000), 1000.0, "{label}_1000 result");
    assert_eq!(num(&value_2000), 2000.0, "{label}_2000 result");
    let slope = allocs_2000.saturating_sub(allocs_1000);
    println!("{label}: {slope} allocations per 1000 iterations ({expected} expected)");
    if slope != expected * 1000 {
        failures.push(format!(
            "{label}: expected {expected} allocations/iteration, measured slope {slope}/1000 iterations (1000-run {allocs_1000}, 2000-run {allocs_2000})"
        ));
    }
}

fn wide_source(n: usize, reversed: bool) -> String {
    let fields: Vec<String> = (0..16).map(|i| format!("f{i}")).collect();
    let decl = fields.join(", ");
    let supplied: Vec<String> = if reversed {
        (0..16).rev().map(|i| format!("{}: i", fields[i])).collect()
    } else {
        fields.iter().map(|f| format!("{f}: i")).collect()
    };
    format!(
        "record Wide {{ {decl} }}\nfunction run() {{ s = 0 for i in range({n}) {{ w = Wide {{ {} }} s += 1 }} return s }}\nrun()",
        supplied.join(", ")
    )
}

#[test]
fn record_construction_allocations() {
    let mut failures: Vec<String> = Vec::new();

    // Two-field literal in declaration order (the common form and
    // the lang_records/construct bench shape).
    check_per_iteration_allocations(
        &mut failures,
        "two_field_in_order",
        &|n| format!(
            "record Point {{ x, y }}\nfunction run() {{ s = 0 for i in range({n}) {{ p = Point {{ x: i, y: i }} s += 1 }} return s }}\nrun()"
        ),
        2,
    );

    // Two-field literal with supplied fields reordered.
    check_per_iteration_allocations(
        &mut failures,
        "two_field_reordered",
        &|n| format!(
            "record Point {{ x, y }}\nfunction run() {{ s = 0 for i in range({n}) {{ p = Point {{ y: i, x: i }} s += 1 }} return s }}\nrun()"
        ),
        2,
    );

    // One-field literal.
    check_per_iteration_allocations(
        &mut failures,
        "one_field",
        &|n| format!(
            "record P {{ x }}\nfunction run() {{ s = 0 for i in range({n}) {{ p = P {{ x: i }} s += 1 }} return s }}\nrun()"
        ),
        2,
    );

    // Aliased (dynamic) head still takes the declaration-order
    // fast path.
    check_per_iteration_allocations(
        &mut failures,
        "aliased_head",
        &|n| format!(
            "record Point {{ x, y }}\nAlias = Point\nfunction run() {{ s = 0 for i in range({n}) {{ p = Alias {{ x: i, y: i }} s += 1 }} return s }}\nrun()"
        ),
        2,
    );

    // Nested literal: outer fields buffer + box, inner fields
    // buffer + box.
    check_per_iteration_allocations(
        &mut failures,
        "nested",
        &|n| format!(
            "record Point {{ x, y }}\nrecord Outer {{ inner, n }}\nfunction run() {{ s = 0 for i in range({n}) {{ o = Outer {{ inner: Point {{ x: i, y: i }}, n: i }} s += 1 }} return s }}\nrun()"
        ),
        4,
    );

    // Empty record literal: Rc box only (empty fields Vec allocates
    // no buffer; no slot_regs buffer either).
    check_per_iteration_allocations(
        &mut failures,
        "empty",
        &|n| format!(
            "record E {{}}\nfunction run() {{ s = 0 for i in range({n}) {{ e = E {{}} s += 1 }} return s }}\nrun()"
        ),
        1,
    );

    // Wide (16-field) literal in declaration order.
    check_per_iteration_allocations(&mut failures, "wide16_in_order", &|n| wide_source(n, false), 2);

    // Wide (16-field) literal supplied in reverse order: the
    // general path must also allocate no slot_regs buffer.
    check_per_iteration_allocations(&mut failures, "wide16_reversed", &|n| wide_source(n, true), 2);

    assert!(failures.is_empty(), "allocation slope failures:\n{}", failures.join("\n"));
}