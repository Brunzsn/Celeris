//! Allocation regression test for record path writes (#151).
//!
//! This binary is intentionally a counting-allocator test binary with a
//! single test, so deltas of the global allocation counter around a run
//! are deterministic. Correctness cases run first with counting disabled;
//! the measured section then runs one warmed interpreter twice (loop
//! counts 0 and 3000) per shape and subtracts, cancelling one-time
//! per-run setup (compilation, frame pools, record construction) so the
//! quotient is the exact per-iteration allocation count.
//!
//! Before the #151 fix, 'descend_mut' (interpreter.rs Record arm) and
//! 'set_final' (Record arm) each computed
//! 'rec.typ.name().to_string()' unconditionally before the field lookup,
//! allocating a String on every successful record field write even
//! though the name is only used in the missing-field error branch:
//! 1 allocation per shallow write ('p.x = i', 'set_final' only) and
//! 2 per nested write ('l.a.x = i', 'descend_mut' for 'a' plus
//! 'set_final' for 'x'). After the fix the type name is borrowed as
//! '&str' only inside the missing-field error branch, so successful
//! uniquely-owned writes allocate zero per iteration. The shared-alias
//! shape ('p = base; p.x = i') still allocates exactly its legitimate
//! COW copy per iteration (the cloned 'RecordVal' fields Vec plus the
//! Rc box: 2), with no typ_name allocation on top; it is measured
//! separately so COW allocations are not conflated with the removed
//! error-name allocation. Probes named for before/after reports:
//! 'lang_records/write', 'lang_records/nested_write', and
//! 'lang_records/write_shared_cow' bench scripts have the same shapes.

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

/// Run 'source' on a fresh interpreter; return the trailing value's repr.
fn repr_of(source: &str) -> String {
    run_on(&mut fresh_interp(), source).repr()
}

/// Run 'source' on a fresh interpreter; format its error exactly
/// (kind, message, line).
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

#[test]
fn record_path_write_allocations_and_error_semantics() {
    // ---- Successful writes: values, declaration field order, COW -----
    // Shallow write preserves declaration field order regardless of
    // construction order, and leaves the other field untouched.
    assert_eq!(
        repr_of("record Point { x, y }\np = Point { y: 2, x: 1 }\np.x = 9\np.y = 8\np"),
        "Point { x: 9, y: 8 }"
    );
    // Compound shallow write goes through the same set_final arm.
    assert_eq!(
        repr_of("record Point { x, y }\np = Point { x: 1, y: 2 }\np.x += 10\np"),
        "Point { x: 11, y: 2 }"
    );
    // Nested write (descend_mut intermediate + set_final final) updates
    // only the addressed inner field; sibling fields keep their values.
    assert_eq!(
        repr_of("record Point { x, y }\nrecord Line { a, b }\nl = Line { b: Point { x: 3, y: 4 }, a: Point { x: 1, y: 2 } }\nl.a.x = 99\nl"),
        "Line { a: Point { x: 99, y: 2 }, b: Point { x: 3, y: 4 } }"
    );
    // COW shallow: writing through one alias does not leak into the other.
    assert_eq!(
        repr_of("record Point { x, y }\np = Point { x: 1, y: 2 }\nq = p\np.x = 99\n[p, q]"),
        "[Point { x: 99, y: 2 }, Point { x: 1, y: 2 }]"
    );
    // COW nested: writing l.a.x copies the shared inner record (and, when
    // l itself is shared, l) so neither the outer alias nor an alias of
    // the inner record observes the write.
    assert_eq!(
        repr_of("record Point { x, y }\nrecord Line { a, b }\nl = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }\ninner = l.a\nm = l\nl.a.x = 99\n[l, m, inner]"),
        "[Line { a: Point { x: 99, y: 2 }, b: Point { x: 3, y: 4 } }, Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }, Point { x: 1, y: 2 }]"
    );
    // A missing-field write on a shared record errors without mutating
    // either alias (the lookup precedes any make_record_mut COW copy):
    // the catch observes the exact error and both records are intact.
    assert_eq!(
        repr_of("record Point { x, y }\np = Point { x: 1, y: 2 }\nq = p\nr = \"\"\ntry { p.z = 3 } catch e { r = e.kind + \":\" + e.message }\n[r, p, q]"),
        "[\"key:record Point has no field 'z'\", Point { x: 1, y: 2 }, Point { x: 1, y: 2 }]"
    );
    assert_eq!(
        repr_of("record Point { x, y }\nrecord Line { a, b }\nl = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }\nr = \"\"\ntry { l.a.z = 3 } catch e { r = e.kind + \":\" + e.message }\n[r, l]"),
        "[\"key:record Point has no field 'z'\", Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }]"
    );

    // ---- Exact missing-field errors (kind, message, line) ------------
    // set_final, shallow final segment.
    assert_eq!(
        err_of("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z = 3"),
        "err:key:record Point has no field 'z':3"
    );
    // Compound shallow missing field (old-value read precedes set_final;
    // same kind/message/line).
    assert_eq!(
        err_of("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z += 3"),
        "err:key:record Point has no field 'z':3"
    );
    // descend_mut, missing intermediate segment names the outer type.
    assert_eq!(
        err_of("record Point { x, y }\nrecord Line { a, b }\nl = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }\nl.nope.x = 5"),
        "err:key:record Line has no field 'nope':4"
    );
    // set_final, missing final segment of a nested path names the inner type.
    assert_eq!(
        err_of("record Point { x, y }\nrecord Line { a, b }\nl = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }\nl.a.z = 5"),
        "err:key:record Point has no field 'z':4"
    );
    // Read path unchanged (get_attribute already formatted lazily).
    assert_eq!(
        err_of("record Point { x, y }\np = Point { x: 1, y: 2 }\np.z"),
        "err:key:record Point has no field 'z':3"
    );

    // ---- Exact enum / module / immutable errors (unchanged arms) -----
    // Enum read-only, set_final arm.
    assert_eq!(
        err_of("enum Shape { Circle { radius } }\ns = Shape.Circle { radius: 2 }\ns.radius = 3"),
        "err:immutable:cannot assign '.radius' on Shape (enum values are immutable; construct a new value):3"
    );
    // Enum read-only, descend_mut arm (enum_cannot_access).
    assert_eq!(
        err_of("enum Shape { Circle { radius } }\ns = Shape.Circle { radius: 2 }\ns.radius[0] = 3"),
        "err:immutable:cannot access '.radius' on enum Shape (match the value to extract its fields):3"
    );
    // Module read-only, set_final arm.
    assert_eq!(
        err_of("import std.cell as sc\nsc.cell = 1"),
        "err:immutable:module 'std.cell' is read-only: cannot assign '.cell':2"
    );
    // Module read-only, descend_mut arm.
    assert_eq!(
        err_of("import std.cell as sc\nsc.cell.x = 1"),
        "err:immutable:module 'std.cell' is read-only: cannot mutate '.cell':2"
    );
    // Immutable string index, set_final and descend_mut arms.
    assert_eq!(
        err_of("s = \"abc\"\ns[0] = \"x\""),
        "err:immutable:strings are immutable: cannot assign to a string index:2"
    );
    assert_eq!(
        err_of("s = \"abc\"\ns[0].x = 1"),
        "err:immutable:cannot mutate through a string index (strings are immutable):2"
    );

    // ---- Allocation counts (counting on, twin differential) ----------
    // Each shape is defined once; the measured runs invoke the already
    // compiled 'run_*' functions through the embedding slice API, so no
    // compilation cost enters the deltas and the twin runs differ only
    // in loop iterations.
    let mut interp = fresh_interp();
    run_on(
        &mut interp,
        "record Point { x, y }\n\
         record Line { a, b }\n\
         function run_shallow(n) {\n\
           p = Point { x: 0, y: 0 }\n\
           i = 0\n\
           while i < n {\n\
             p.x = i\n\
             i += 1\n\
           }\n\
           return p.x\n\
         }\n\
         function run_nested(n) {\n\
           l = Line { a: Point { x: 0, y: 0 }, b: Point { x: 0, y: 0 } }\n\
           i = 0\n\
           while i < n {\n\
             l.a.x = i\n\
             i += 1\n\
           }\n\
           return l.a.x\n\
         }\n\
         function run_shared(n) {\n\
           base = Point { x: 1, y: 2 }\n\
           s = 0\n\
           i = 0\n\
           while i < n {\n\
             p = base\n\
             p.x = i\n\
             s += p.x\n\
             i += 1\n\
           }\n\
           return s\n\
         }",
    );
    let shapes: [(&str, &str, f64); 3] = [
        ("shallow", "run_shallow", 2999.0),
        ("nested", "run_nested", 2999.0),
        ("shared_cow", "run_shared", 4_498_500.0),
    ];
    for (label, fname, expected_full) in shapes {
        let func = interp.get_global(fname).unwrap_or_else(|| panic!("{fname} missing"));
        let call_run = |interp: &mut Interpreter, n: i64| -> Value {
            interp.call_function(&func, &[Value::int(n)]).expect("run(n) call")
        };
        // Warm-up (counting off): settle frame/record pools, then burst
        // empty runs to pre-grow per-interpreter registries so counted
        // runs allocate only steady-state per-run setup, identically
        // for both twins.
        let warm = call_run(&mut interp, 3000);
        assert_eq!(num(&warm), expected_full, "{label}: warm-up result");
        for _ in 0..24 {
            let _ = call_run(&mut interp, 0);
        }

        let start = ALLOCS.load(Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        let zero = call_run(&mut interp, 0);
        COUNTING.store(false, Ordering::SeqCst);
        let zero_allocs = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
        assert_eq!(num(&zero), 0.0, "{label}: zero-iteration result");

        let start = ALLOCS.load(Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        let full = call_run(&mut interp, 3000);
        COUNTING.store(false, Ordering::SeqCst);
        let full_allocs = ALLOCS.load(Ordering::SeqCst).saturating_sub(start);
        assert_eq!(num(&full), expected_full, "{label}: full-run result");

        let per_iteration = full_allocs
            .saturating_sub(zero_allocs)
            .checked_div(3000)
            .unwrap_or(usize::MAX);
        println!(
            "record_path_write_alloc[{label}]: run(0)={zero_allocs} allocs, run(3000)={full_allocs} allocs, per-iteration={per_iteration}"
        );
        assert_eq!(
            full_allocs - zero_allocs,
            per_iteration * 3000,
            "{label}: run(0)={zero_allocs} allocs, run(3000)={full_allocs} allocs: per-iteration allocation count is not exact"
        );
        // Shallow (set_final) and nested (descend_mut + set_final) writes
        // on a uniquely-owned record allocate nothing per iteration:
        // pre-fix these were 1 and 2 respectively (the unconditional
        // typ_name String in each arm). The shared-alias shape allocates
        // exactly its COW RecordVal clone (fields Vec + Rc box = 2) per
        // iteration, with no typ_name allocation; pre-fix it was 3.
        let expected_per_iteration = match label {
            "shallow" | "nested" => 0,
            "shared_cow" => 2,
            _ => unreachable!(),
        };
        assert_eq!(
            per_iteration, expected_per_iteration,
            "{label}: record path write allocated {per_iteration} time(s) per iteration (expected {expected_per_iteration}; run(0)={zero_allocs}, run(3000)={full_allocs})"
        );
    }
}
