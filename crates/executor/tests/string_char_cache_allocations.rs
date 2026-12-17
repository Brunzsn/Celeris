//! Allocation-counting evidence for cached single-char strings
//! (#146), in its own test binary so the counting global allocator
//! below only measures this file's calls.
//!
//! This binary contains exactly one test. That matters for the
//! thread-local ASCII char cache under test: the harness runs the
//! single test body on one thread, every warm-up below runs inside
//! that same test body on that same thread, and only then are
//! counter windows opened -- so the cache consulted during a window
//! is the cache this thread warmed, never a sibling test's thread
//! (sibling tests, if any were added to this binary, would break
//! both properties, as would parallel measurement windows).
//!
//! Before #146 every char produced by string indexing, enumerate
//! over a string, and string iteration (OP_FOR_NEXT) allocated a
//! fresh Rc<StrVal> box (inline). After it, ASCII chars clone the bounded
//! per-thread cached payload in Value::char_str (128 entries max,
//! built once per thread), so a warmed ASCII index loop /
//! enumerate / iteration allocates zero per char. Non-ASCII scalars
//! are deliberately not cached (the cache must stay bounded) and
//! still allocate exactly their one box per char, which the exact
//! counts below pin down.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::ops::{index_slice, index_value};
use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_stdlib::call_builtin;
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

/// Open a counting window; returns the counter snapshot to diff
/// against after close_window.
fn open_window() -> usize {
    let start = ALLOCS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    start
}

fn close_window(start: usize) -> usize {
    COUNTING.store(false, Ordering::SeqCst);
    ALLOCS.load(Ordering::SeqCst).saturating_sub(start)
}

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

/// Allocations during one warmed run of source (the warm-up run
/// happens with counting off, on this test's thread, so the
/// thread-local char cache and interpreter lazy state are settled
/// before the window opens); also returns its value.
fn measured_run(label: &str, source: &str) -> (usize, Value) {
    let warm = run(source);
    let start = open_window();
    let value = run(source);
    let delta = close_window(start);
    println!("{label}: {delta} allocations for the measured run; result {}", value.repr());
    assert_eq!(warm.repr(), value.repr(), "{label}: warm-up and measured runs differ");
    (delta, value)
}

fn same_str_payload(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

#[test]
fn string_char_cache_sharing_and_allocation_counts() {
    // ---- Correctness (counting off): semantics are exactly the
    // pre-cache ones. ASCII and non-ASCII scalars, combining marks,
    // negative indices, ASCII-prefix fast path inside a non-ASCII
    // string, and the exact OOB errors. ----
    let ascii = Value::str("abcdefghij");
    let unicode = Value::str("a\u{e9}\u{20ac}\u{1f600}b"); // a, e-acute, euro, emoji, b
    assert_eq!(index_value(&unicode, &Value::int(0), 1).unwrap(), Value::str("a"));
    assert_eq!(index_value(&unicode, &Value::int(1), 1).unwrap(), Value::str("\u{e9}"));
    assert_eq!(index_value(&unicode, &Value::int(2), 1).unwrap(), Value::str("\u{20ac}"));
    assert_eq!(index_value(&unicode, &Value::int(3), 1).unwrap(), Value::str("\u{1f600}"));
    assert_eq!(index_value(&unicode, &Value::int(4), 1).unwrap(), Value::str("b"));
    assert_eq!(index_value(&unicode, &Value::int(-1), 1).unwrap(), Value::str("b"));
    assert_eq!(index_value(&unicode, &Value::int(-5), 1).unwrap(), Value::str("a"));
    let combining = Value::str("e\u{301}x");
    assert_eq!(index_value(&combining, &Value::int(1), 1).unwrap(), Value::str("\u{301}"));
    assert_eq!(index_value(&combining, &Value::int(-1), 1).unwrap(), Value::str("x"));
    assert_eq!(index_value(&Value::str("abc\u{e9}"), &Value::int(2), 1).unwrap(), Value::str("c"));
    assert_eq!(index_value(&Value::str("\u{e9}abcd"), &Value::int(3), 1).unwrap(), Value::str("c"));
    let err = index_value(&Value::str("\u{e9}a"), &Value::int(2), 1).unwrap_err();
    assert_eq!((err.kind(), err.msg(), err.line()), ("index", "index out of bounds: 2 (length 2)", 1));
    let err = index_value(&unicode, &Value::int(-6), 1).unwrap_err();
    assert_eq!((err.kind(), err.msg()), ("index", "index out of bounds: -6 (length 5)"));
    // Slicing behavior is untouched by the per-char cache (slices
    // build their one result string as before).
    assert_eq!(
        index_slice(&unicode, Some(&Value::int(1)), Some(&Value::int(4)), None, 1).unwrap(),
        Value::str("\u{e9}\u{20ac}\u{1f600}")
    );
    assert_eq!(
        index_slice(&unicode, None, None, Some(&Value::int(-1)), 1).unwrap(),
        Value::str("b\u{1f600}\u{20ac}\u{e9}a")
    );

    // ---- Sharing: warmed ASCII index results are the cached
    // payload itself, on every index path (ASCII fast path, forward
    // scalar walk, backward from-end walk, and the post-resolve
    // fallback). Non-ASCII results are fresh boxes each time. ----
    for code in 0u8..=0x7f {
        black_box(Value::char_str(code as char));
    }
    let cached_a = Value::char_str('a');
    let cached_b = Value::char_str('b');
    assert!(same_str_payload(&index_value(&ascii, &Value::int(0), 1).unwrap(), &cached_a));
    assert!(same_str_payload(&index_value(&unicode, &Value::int(0), 1).unwrap(), &cached_a));
    assert!(same_str_payload(&index_value(&unicode, &Value::int(-1), 1).unwrap(), &cached_b));
    assert!(same_str_payload(&index_value(&unicode, &Value::int(-5), 1).unwrap(), &cached_a));
    let non_ascii_first = index_value(&unicode, &Value::int(1), 1).unwrap();
    let non_ascii_second = index_value(&unicode, &Value::int(1), 1).unwrap();
    assert_eq!(non_ascii_first, non_ascii_second);
    assert!(!same_str_payload(&non_ascii_first, &non_ascii_second));

    // enumerate(string) chars share the cache for ASCII and are
    // exact one-scalar strings otherwise.
    let enumerated = call_builtin("enumerate", &[ascii.clone()], 1, &[]).expect("enumerate");
    let Value::List(pairs) = &enumerated else { panic!("enumerate result is not a list") };
    assert_eq!(pairs.len(), 10);
    let Value::List(first_pair) = &pairs[0] else { panic!("pair is not a list") };
    assert!(same_str_payload(&first_pair[1], &cached_a));
    let enumerated_unicode = call_builtin("enumerate", &[unicode.clone()], 1, &[]).expect("enumerate");
    assert_eq!(
        enumerated_unicode.repr(),
        "[[0, \"a\"], [1, \"\u{e9}\"], [2, \"\u{20ac}\"], [3, \"\u{1f600}\"], [4, \"b\"]]"
    );

    // ---- Script string iteration (counting off): scalars in
    // order, including non-ASCII, and snapshot semantics --
    // reassigning the source variable inside the body does not
    // change the string being iterated. ----
    let collected = run("out = []\nfor ch in \"a\u{e9}\u{20ac}\u{1f600}b\" { out.append(ch) }\nout");
    assert_eq!(collected.repr(), "[\"a\", \"\u{e9}\", \"\u{20ac}\", \"\u{1f600}\", \"b\"]");
    let snapshot = run("out = []\ns = \"abc\"\nfor ch in s {\n  out.append(ch)\n  s = \"xyz\"\n}\nout");
    assert_eq!(snapshot.repr(), "[\"a\", \"b\", \"c\"]");
    let combining_iter = run("out = []\nfor ch in \"e\u{301}x\" { out.append(ch) }\nout");
    // repr() escapes the combining mark as literal \u{301} text.
    assert_eq!(combining_iter.repr(), "[\"e\", \"\\u{301}\", \"x\"]");

    // ---- Warm-up on this thread: every measured path once more,
    // so all 128 ASCII cache entries a window can touch and all
    // interpreter lazy state exist before any snapshot. ----
    for i in 0..10 {
        black_box(index_value(&ascii, &Value::int(i), 1).unwrap());
        black_box(index_value(&ascii, &Value::int(-i - 1), 1).unwrap());
    }
    black_box(index_value(&unicode, &Value::int(1), 1).unwrap());
    black_box(call_builtin("enumerate", &[ascii.clone()], 1, &[]).unwrap());
    black_box(call_builtin("enumerate", &[unicode.clone()], 1, &[]).unwrap());
    black_box(run("last = \"\"\nfor r in range(3) {\n  for ch in \"abcdefghij\" { last = ch }\n}\nlast"));

    // Sanity: the counter really counts -- one fresh Value::str is
    // exactly its one inline Rc<StrVal> box, so the zero / exact deltas below
    // are not vacuous.
    let start = open_window();
    black_box(Value::str("probe"));
    assert_eq!(close_window(start), 1, "one Value::str must be one allocation");

    // ---- String index loop: 2,000 warmed ASCII indexes (forward
    // and negative, alternating) allocate nothing. Before #146
    // this was exactly 2,000 (one Rc<StrVal> box per index). ----
    let start = open_window();
    for i in 0..2_000i64 {
        let idx = if i % 2 == 0 { i % 10 } else { -(i % 10) - 1 };
        black_box(index_value(&ascii, &Value::int(idx), 1).unwrap());
    }
    let index_allocs = close_window(start);
    println!("string index loop: {index_allocs} allocations for 2000 warmed ASCII indexes");
    assert_eq!(index_allocs, 0, "warmed ASCII string indexing must not allocate per char");

    // Non-ASCII index fallback, honestly pinned: 500 indexes of the
    // uncached scalar allocate exactly 500 boxes (1 per index) --
    // the bounded cache never retains non-ASCII payloads.
    let start = open_window();
    for _ in 0..500 {
        black_box(index_value(&unicode, &Value::int(1), 1).unwrap());
    }
    let non_ascii_index_allocs = close_window(start);
    println!("non-ASCII string index loop: {non_ascii_index_allocs} allocations for 500 indexes");
    assert_eq!(non_ascii_index_allocs, 500, "non-ASCII indexing must allocate only its one box per char");

    // ---- enumerate(string): warmed ASCII is outer Vec+Rc (2) +
    // 10 pairs x (Vec+Rc) = 22 with zero char boxes (see also
    // enumerate_allocations.rs); the mixed string adds exactly one
    // box per non-ASCII char: base for 5 pairs is 2 + 2 x 5 = 12,
    // plus 3 non-ASCII boxes = 15. ----
    let start = open_window();
    let enumerated = call_builtin("enumerate", &[ascii.clone()], 1, &[]).expect("enumerate");
    let enumerate_allocs = close_window(start);
    black_box(&enumerated);
    println!("enumerate(ascii10): {enumerate_allocs} allocations");
    assert_eq!(enumerate_allocs, 22, "warmed enumerate(string) must allocate no per-char boxes");

    let start = open_window();
    let enumerated_unicode = call_builtin("enumerate", &[unicode.clone()], 1, &[]).expect("enumerate");
    let enumerate_unicode_allocs = close_window(start);
    black_box(&enumerated_unicode);
    println!("enumerate(mixed5): {enumerate_unicode_allocs} allocations");
    assert_eq!(enumerate_unicode_allocs, 15, "enumerate must allocate only for non-ASCII chars (3) plus pairs/outer");

    // ---- String iteration (OP_FOR_NEXT): the 1,000- and
    // 2,000-rep runs differ only in the rep-count literal (same
    // digit width), so subtracting cancels all per-run setup
    // (lex/parse/compile/frame setup, identical in both). The
    // difference is 1,000 reps x 10 chars = 10,000 iterated chars:
    // warmed ASCII iteration allocates exactly 0 of them. Before
    // #146 the difference was 10,000 (one box per char).
    // Non-ASCII iteration of the single uncached scalar allocates
    // exactly 1 per char: difference 1,000 for 1,000 extra reps. ----
    let ascii_iter = "last = \"\"\nfor r in range(NNN) {\n  for ch in \"abcdefghij\" { last = ch }\n}\nlast";
    let (ascii_1000, value_1000) = measured_run("string_iter_1000", &ascii_iter.replace("NNN", "1000"));
    let (ascii_2000, value_2000) = measured_run("string_iter_2000", &ascii_iter.replace("NNN", "2000"));
    assert_eq!(value_1000.repr(), "\"j\"");
    assert_eq!(value_2000.repr(), "\"j\"");
    let ascii_iter_delta = ascii_2000.saturating_sub(ascii_1000);
    println!("string iteration per-10000-chars delta: {ascii_iter_delta}");
    assert_eq!(ascii_iter_delta, 0, "warmed ASCII string iteration must not allocate per char");

    let non_ascii_iter = "last = \"\"\nfor r in range(NNN) {\n  for ch in \"\u{e9}\" { last = ch }\n}\nlast";
    let (na_1000, na_value_1000) = measured_run("non_ascii_string_iter_1000", &non_ascii_iter.replace("NNN", "1000"));
    let (na_2000, na_value_2000) = measured_run("non_ascii_string_iter_2000", &non_ascii_iter.replace("NNN", "2000"));
    assert_eq!(na_value_1000, Value::str("\u{e9}"));
    assert_eq!(na_value_2000, Value::str("\u{e9}"));
    let non_ascii_iter_delta = na_2000.saturating_sub(na_1000);
    println!("non-ASCII string iteration per-1000-chars delta: {non_ascii_iter_delta}");
    assert_eq!(non_ascii_iter_delta, 1000, "non-ASCII iteration must allocate only its one box per char");
}
