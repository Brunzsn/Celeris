//! Allocation-counting evidence for the std.json stringifier (#102),
//! in its own test binary so the counting global allocator below only
//! measures this file's direct stringify_json calls.
//!
//! Expected counts (measured on this implementation; the writer is
//! pre-sized by an allocation-free estimate walk, writes numbers via
//! fmt::Write straight into the output buffer, and writes strings in
//! plain segments with direct escape pushes — see lib.rs):
//! - stringify_json on any successfully serialized value: exactly 1
//!   allocation (the pre-sized output buffer) and 0 reallocations.
//!   There are no per-number temporary Strings (the numbers-heavy
//!   shape below serializes 160 ints; formerly 160 string allocs per
//!   stringify plus output growth reallocs), no per-escape
//!   temporaries, and no growth reallocs however long the output
//!   (long plain and escape-heavy strings below).
//! - Wrapping the result exactly as stringify_native does
//!   (`Value::str_owned(stringify_json(arg)?)`): 2 allocations (output
//!   buffer + the Rc<str> box inherent to the current
//!   representation; #91 tracks reducing it) and 0 reallocations.
//!   stringify_native itself is private to the crate, so this test
//!   replicates its exact final step at the public API boundary.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_std_json::{parse_json, stringify_json};

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static REALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn record_alloc(size: usize) {
    if COUNTING.load(Ordering::SeqCst) {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        ALLOCATED_BYTES.fetch_add(size, Ordering::SeqCst);
    }
}

#[inline]
fn record_realloc(size: usize) {
    if COUNTING.load(Ordering::SeqCst) {
        REALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        ALLOCATED_BYTES.fetch_add(size, Ordering::SeqCst);
    }
}

struct CountingAlloc;

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counters alongside.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_realloc(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Statistics snapshot for one measured window.
struct Stats {
    allocations: usize,
    reallocations: usize,
    bytes: usize,
}

fn start() {
    ALLOCATIONS.store(0, Ordering::SeqCst);
    REALLOCATIONS.store(0, Ordering::SeqCst);
    ALLOCATED_BYTES.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
}

fn stop() -> Stats {
    COUNTING.store(false, Ordering::SeqCst);
    Stats {
        allocations: ALLOCATIONS.load(Ordering::SeqCst),
        reallocations: REALLOCATIONS.load(Ordering::SeqCst),
        bytes: ALLOCATED_BYTES.load(Ordering::SeqCst),
    }
}

/// Warm one stringify of `value`, then measure exactly one direct
/// `stringify_json` call. Returns the output (kept alive past the
/// window). Asserts the #102 contract: 1 allocation, 0 reallocations.
fn measure(label: &str, value: &Value) -> String {
    black_box(stringify_json(value).expect("warm-up stringify"));
    start();
    let out = stringify_json(value).expect("measured stringify");
    let stats = stop();
    println!(
        "{label}: allocs={} reallocs={} bytes={} len={}",
        stats.allocations,
        stats.reallocations,
        stats.bytes,
        out.len()
    );
    assert_eq!(
        stats.allocations, 1,
        "{label}: expected exactly 1 allocation (the pre-sized output \
         buffer), got {} ({} bytes)",
        stats.allocations, stats.bytes
    );
    assert_eq!(
        stats.reallocations, 0,
        "{label}: expected 0 reallocations, got {}",
        stats.reallocations
    );
    assert!(
        stats.bytes >= out.len(),
        "{label}: allocated {} bytes for {} output bytes",
        stats.bytes,
        out.len()
    );
    out
}

/// A medium shape in the parse_medium family: `objects` objects with
/// id/name/values keys under a root array (built and parsed outside
/// every measured window when used). Each object serializes 5 ints
/// (id + 4 values), so 32 objects serialize 160 numbers — formerly
/// 160 temporary Strings per stringify.
fn medium_text(objects: usize) -> String {
    let mut text = String::from("[");
    for i in 0..objects {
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
fn json_stringify_allocation_counts() {
    // Single test in this binary: no sibling test can allocate between
    // the counter snapshots.

    // Sanity: the counter really counts — a temporary Value::str is
    // the single Rc<str> allocation (1 allocation, 0 reallocs, #91).
    // The exact deltas below are therefore not vacuous.
    start();
    black_box(Value::str("probe"));
    let probe = stop();
    println!(
        "probe Value::str: allocs={} reallocs={} bytes={}",
        probe.allocations, probe.reallocations, probe.bytes
    );
    assert_eq!(probe.allocations, 1);
    assert_eq!(probe.reallocations, 0);

    // stringify_small bench shape: {"a": 1, "b": [true, false, null],
    // "c": "text"} (parsed outside the window).
    let small = parse_json("{\"a\": 1, \"b\": [true, false, null], \"c\": \"text\"}")
        .expect("parse small shape");
    let out = measure("stringify_small shape", &small);
    assert_eq!(out, "{\"a\":1,\"b\":[true,false,null],\"c\":\"text\"}");

    // Top-level int at the estimate boundary (i64::MIN, 20 chars).
    let out = measure("int i64::MIN", &Value::int(i64::MIN));
    assert_eq!(out, "-9223372036854775808");

    // Floats-heavy list x8 cycles: direct Debug writes, no temps.
    let mut items = Vec::new();
    for _ in 0..8 {
        items.extend([
            Value::float(1.0),
            Value::float(-0.0),
            Value::float(1e20),
            Value::float(1.5),
            Value::float(f64::MAX),
        ]);
    }
    let floats = Value::list(items);
    let out = measure("floats-heavy list", &floats);
    let mut expected = String::from("[");
    for cycle in 0..8 {
        if cycle > 0 {
            expected.push(',');
        }
        expected.push_str("1.0,-0.0,1e20,1.5,1.7976931348623157e308");
    }
    expected.push(']');
    assert_eq!(out, expected);

    // Medium shape: parse_medium-style text scaled to 32 objects:
    // 160 serialized ints (id + 4 values per object).
    // Formerly: 160 i.to_string() temporaries + output growth reallocs
    // per stringify. Now: 1 buffer allocation, 0 reallocations.
    let medium = parse_json(&medium_text(32)).expect("parse medium shape");
    let out = measure("stringify_medium shape (160 numbers)", &medium);
    assert!(
        out.starts_with("[{\"id\":0,\"name\":\"item0\",\"values\":[1,2,3,4]},"),
        "medium output prefix: {}",
        &out[..out.len().min(64)]
    );
    assert!(
        out.ends_with("{\"id\":31,\"name\":\"item31\",\"values\":[125,126,127,128]}]"),
        "medium output suffix"
    );
    assert_eq!(parse_json(&out).expect("reparse medium output"), medium);

    // Long plain string (512 chars): one pre-sized buffer, no growth.
    let plain = Value::str_owned("a".repeat(512));
    let out = measure("long plain string", &plain);
    assert_eq!(out.len(), 514);

    // Long escape-heavy string: quote, backslash, a non-short control,
    // a short escape, DEL, and 2-/4-byte UTF-8 per unit, x256. One
    // pre-sized buffer; escapes are pushed directly, and multi-byte
    // sequences ride inside the plain segments verbatim.
    let unit = "\"\\\u{0001}\u{0008}\n\u{007F}\u{00E9}\u{1F600}";
    let esc_value = Value::str_owned(unit.repeat(256));
    let mut expected = String::from("\"");
    for _ in 0..256 {
        expected.push_str("\\\"\\\\\\u0001\\b\\n");
        expected.push('\u{007F}');
        expected.push('\u{00E9}');
        expected.push('\u{1F600}');
    }
    expected.push('"');
    let out = measure("long escape-heavy string", &esc_value);
    assert_eq!(out, expected);

    // Empty string / empty list outputs ("" and []) still cost exactly
    // the one pre-sized buffer.
    let out = measure("empty string", &Value::str(""));
    assert_eq!(out, "\"\"");
    let out = measure("empty list", &Value::list(vec![]));
    assert_eq!(out, "[]");

    // The stringify_native step (Value::str(stringify_json(arg)?), see
    // the module docs): buffer + Rc box = 2 allocations, 0 reallocs.
    black_box(Value::str_owned(stringify_json(&small).expect("warm-up wrap")));
    start();
    let wrapped = Value::str_owned(stringify_json(&small).expect("measured wrap"));
    let stats = stop();
    println!(
        "native step (buffer + Rc box): allocs={} reallocs={} bytes={}",
        stats.allocations, stats.reallocations, stats.bytes
    );
    assert_eq!(
        stats.allocations, 2,
        "native step: expected 2 allocations (output buffer + Rc box), \
         got {} ({} bytes)",
        stats.allocations, stats.bytes
    );
    assert_eq!(
        stats.reallocations, 0,
        "native step: expected 0 reallocations, got {}",
        stats.reallocations
    );
    assert_eq!(
        wrapped,
        Value::str("{\"a\":1,\"b\":[true,false,null],\"c\":\"text\"}")
    );
}
