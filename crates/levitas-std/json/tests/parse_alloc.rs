//! Allocation-counting evidence for the std.json parser (#101), in
//! its own test binary so the counting global allocator below only
//! measures this file's direct parse_json calls.
//!
//! Expected counts (measured on this implementation; the parser runs
//! over a &str with a byte pos, see crates/levitas-std/json/src/lib.rs):
//! - literals and numbers: 0 — numbers parse from the ASCII token
//!   slice in place (formerly one token String per number).
//! - no-escape strings (keys and values): exactly 1 per string —
//!   the single exact-size Rc<str> allocation of Value::str over
//!   the input slice (#91). No growth reallocs, however long the
//!   string: the slice length is known before copying (formerly
//!   String::new grown char by char, then String buffer + Rc box).
//! - escaped strings: exactly 2 — one buffer pre-sized to the raw
//!   content span (an upper bound on the decoded length) plus the
//!   Rc<str> box copied from it, with plain ranges copied as slices;
//!   no growth reallocs for long escaped strings. The buffer's
//!   spare capacity is dropped in the exact-fit box (#91).
//! - empty string/container results: 1 (Rc box only; empty buffers
//!   allocate nothing).
//! - arrays/objects: one buffer + one Rc box, plus amortized growth
//!   reallocs past 4 entries (the parser does not pre-scan to count
//!   entries). The parse_medium root array (8 elements) therefore
//!   costs alloc + 1 realloc + Rc, counted honestly below: the
//!   realloc is retained deliberately rather than paying a counting
//!   scan (or a guessed capacity) on every array.
//! - the former whole-input Vec<char> copy (4 bytes per input char)
//!   is gone entirely: no allocation of that size appears in any
//!   window below.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_std_json::parse_json;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
static SIZE_COUNT: AtomicUsize = AtomicUsize::new(0);
// Allocation sizes seen while counting (every window below allocates
// at most 128 times; the medium-shaped window is the largest at 67).
static SIZES: [AtomicUsize; 128] = [
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
    AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0),
];

struct CountingAlloc;

#[inline]
fn record(size: usize) {
    if COUNTING.load(Ordering::SeqCst) {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        ALLOCATED_BYTES.fetch_add(size, Ordering::SeqCst);
        let slot = SIZE_COUNT.fetch_add(1, Ordering::SeqCst);
        if slot < SIZES.len() {
            SIZES[slot].store(size, Ordering::SeqCst);
        }
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counters alongside.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Statistics snapshot for one measured window.
struct Stats {
    count: usize,
    bytes: usize,
    sizes: Vec<usize>,
}

fn start() {
    ALLOCATIONS.store(0, Ordering::SeqCst);
    ALLOCATED_BYTES.store(0, Ordering::SeqCst);
    SIZE_COUNT.store(0, Ordering::SeqCst);
    for slot in &SIZES {
        slot.store(0, Ordering::SeqCst);
    }
    COUNTING.store(true, Ordering::SeqCst);
}

fn stop() -> Stats {
    COUNTING.store(false, Ordering::SeqCst);
    let recorded = SIZE_COUNT.load(Ordering::SeqCst).min(SIZES.len());
    let mut sizes = Vec::with_capacity(recorded);
    for slot in SIZES.iter().take(recorded) {
        sizes.push(slot.load(Ordering::SeqCst));
    }
    Stats {
        count: ALLOCATIONS.load(Ordering::SeqCst),
        bytes: ALLOCATED_BYTES.load(Ordering::SeqCst),
        sizes,
    }
}

/// Warm one parse of text, then measure exactly one parse of it.
/// Returns the parsed value (kept alive past the window) and its stats.
fn measure(label: &str, text: &str, expected: usize) -> (Value, Stats) {
    black_box(parse_json(text).expect("warm-up parse"));
    start();
    let value = parse_json(text).expect("measured parse");
    let stats = stop();
    println!(
        "{label}: count={} bytes={} sizes={:?}",
        stats.count, stats.bytes, stats.sizes
    );
    assert_eq!(
        stats.count, expected,
        "{label}: expected {expected} allocations, got {} ({} bytes)",
        stats.count, stats.bytes
    );
    assert_eq!(
        stats.bytes,
        stats.sizes.iter().sum::<usize>(),
        "{label}: byte accounting must close over the recorded sizes"
    );
    assert_eq!(
        stats.sizes.len(),
        stats.count.min(SIZES.len()),
        "{label}: recorded size count must cover the whole window"
    );
    // The former parser allocated one Vec<char> of 4 bytes per input
    // char; no allocation in any window may have exactly that size.
    let char_vec_bytes = 4 * text.chars().count();
    assert!(
        !stats.sizes.contains(&char_vec_bytes),
        "{label}: found a {char_vec_bytes}-byte allocation (the former Vec<char> copy)"
    );
    (value, stats)
}

/// The parse_medium bench shape: 8 objects with id/name/values keys
/// under a root array (built outside every measured window).
fn medium_text() -> String {
    let mut text = String::from("[");
    for i in 0..8 {
        if i > 0 {
            text.push(',');
        }
        text.push_str(&format!(
            "{{\"id\":{i},\"name\":\"item{i}\",\"values\":[{},{},{},{}]}}",
            i * 4 + 1,
            i * 4 + 2,
            i * 4 + 3,
            i * 4 + 4
        ));
    }
    text.push(']');
    text
}

#[test]
fn json_parser_allocation_counts() {
    // Single test in this binary: no sibling test can allocate between
    // the counter snapshots.

    // Sanity: the counter really counts — a temporary Value::str is
    // the single Rc<str> allocation (1 allocation, #91). The exact
    // deltas below are therefore not vacuous.
    start();
    black_box(Value::str("probe"));
    let probe = stop();
    println!("probe Value::str: count={} bytes={}", probe.count, probe.bytes);
    assert_eq!(probe.count, 1);

    // Literals and numbers allocate nothing (static Values; numbers
    // parse from the token slice with no token String).
    let (v, _) = measure("literal true", "true", 0);
    assert_eq!(v, Value::Bool(true));
    let (v, _) = measure("int", "42", 0);
    assert_eq!(v, Value::int(42));
    let (v, _) = measure("float exponent", "-12.5e2", 0);
    assert_eq!(v, Value::float(-1250.0));

    // Five numbers in an array: items buffer alloc + one growth
    // realloc (4 -> 8) + list Rc box = 3; the five number tokens
    // allocate nothing (formerly 5 token Strings).
    let (v, _) = measure("number array", "[1, 2.5, -3, 1e10, 0]", 3);
    let Value::List(items) = &v else { panic!("expected list") };
    assert_eq!(items.len(), 5);
    assert_eq!(items[3], Value::float(1e10));

    // Empty string and empty containers: Rc box only.
    let (v, _) = measure("empty string", "\"\"", 1);
    assert_eq!(v, Value::str(""));
    let (v, _) = measure("empty array", "[]", 1);
    let Value::List(items) = &v else { panic!("expected list") };
    assert_eq!(items.len(), 0);
    let (v, _) = measure("empty object", "{}", 1);
    assert_eq!(v.map_pairs().expect("object").len(), 0);

    // Short no-escape string: single Rc<str> box = 1 (#91).
    let (v, _) = measure("short string", "\"hello\"", 1);
    assert_eq!(v, Value::str("hello"));

    // Short escaped string: pre-sized buffer + Rc box = 2.
    let (v, _) = measure("short escaped string", r#""a\nbé""#, 2);
    assert_eq!(v, Value::str("a\nbé"));

    // Long no-escape string (512 chars): heap String copy + box = 2
    // under Rc<StrVal> (#147: borrowed strings over the 16-byte
    // inline capacity need the heap buffer plus the payload box;
    // short strings above stay at 1), zero growth reallocs (the
    // former char-by-char String grew).
    let plain = "a".repeat(512);
    let long_plain = format!("\"{plain}\"");
    let (v, _) = measure("long plain string", &long_plain, 2);
    assert_eq!(v, Value::str(plain.as_str()));
    let Value::Str(s) = &v else { panic!("expected string") };
    assert_eq!(s.len(), 512);

    // Long escaped string: 256 \n escapes (512 raw content bytes)
    // decode to 256 newlines in one pre-sized buffer + Rc<str> box
    // copy = 2, no growth. The buffer's spare capacity (the raw span
    // is twice the decoded length) is dropped in the exact-fit box.
    let raw = "\\n".repeat(256);
    let long_escaped = format!("\"{raw}\"");
    let (v, _) = measure("long escaped string", &long_escaped, 2);
    let expected = "\n".repeat(256);
    assert_eq!(v, Value::str(expected.as_str()));
    let Value::Str(s) = &v else { panic!("expected string") };
    assert_eq!(s.len(), 256);

    // parse_small bench shape: {"a": 1, "b": [true, false, null],
    // "c": "text"} -> keys a/b/c (1 each, #91) + "text" (1) + array
    // buffer/Rc (2) + object pairs buffer (1) + map Rc (1) = 8.
    // The number token allocates nothing and there is no Vec<char>.
    // (Former parser shape, after the #84 single-buffer map fold:
    // the same plus Vec<char> 1 and the number token 1.)
    let small = "{\"a\": 1, \"b\": [true, false, null], \"c\": \"text\"}";
    let (v, _) = measure("parse_small shape", small, 8);
    assert_eq!(v.repr(), "{\"a\": 1, \"b\": [true, false, none], \"c\": \"text\"}");

    // parse_medium bench shape: per object, 4 strings x 1 (3 keys +
    // name, #91) = 4, pairs buffer 1 + map Rc 1, values array buffer
    // + Rc 2, five number tokens 0 -> 8 per object x 8 = 64; root
    // array: buffer alloc + 1 growth realloc (4 -> 8) + Rc = 3.
    // Total 67.
    // (Former parser shape, after #84: 99 + Vec<char> 1 + 40 number
    // tokens + any string-growth reallocs.)
    let medium = medium_text();
    let (v, _) = measure("parse_medium shape", &medium, 67);
    let Value::List(items) = &v else { panic!("expected list") };
    assert_eq!(items.len(), 8);
    assert_eq!(items[0].repr(), "{\"id\": 0, \"name\": \"item0\", \"values\": [1, 2, 3, 4]}");
    assert_eq!(
        items[7].repr(),
        "{\"id\": 7, \"name\": \"item7\", \"values\": [29, 30, 31, 32]}"
    );
}
