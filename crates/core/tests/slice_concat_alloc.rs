//! Allocation-counting evidence for pre-sized slice/concat output
//! buffers (#95).
//!
//! This integration-test binary contains a single test and installs
//! its own counting global allocator, so allocation deltas measured
//! below are isolated to this test: counting is enabled only around
//! each measured call, and the harness thread is blocked waiting
//! for this test while they run. Allocations and reallocations are
//! counted distinctly (alloc/alloc_zeroed vs realloc), matching the
//! bench PeakAlloc/StatsAlloc distinction.
//!
//! Expected counts (buffer + Rc box, inherent to the result value):
//! - list/bytes slices with a non-empty result: 2 allocations (one
//!   exact-capacity output buffer + the Rc box), 0 reallocations.
//!   Step-1 string slices copy the source slice straight into the
//!   single Rc<str> box: 1 allocation (#91). Stepped string slices
//!   build one buffer (min(count*4, byte-span) upper-bound capacity
//!   for non-ASCII) then copy it into the exact-fit Rc<str> box:
//!   2 allocations, 0 reallocations, spare capacity dropped (#91).
//!   String concat/repeat likewise: builder buffer + Rc<str> box = 2.
//! - empty slices/concats/repeats: 1 allocation (the Rc box only;
//!   with_capacity(0) allocates no buffer), 0 reallocations.
//! - list/bytes/string concat of non-empty operands: 2 allocations
//!   (one exact-capacity buffer + Rc box), 0 reallocations.
//! - list/bytes/string repeat with count > 0: 2 allocations,
//!   0 reallocations (bytes repeat builds directly into its output
//!   buffer; there is no temporary clone of the source bytes).

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::ops::{apply_binary, index_slice, repeat};
use levitas_core::Value;
use levitas_syntax::ast::BinaryOp;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static REALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

#[inline]
fn record_alloc(size: usize) {
    if COUNTING.load(Ordering::SeqCst) {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        ALLOCATED_BYTES.fetch_add(size, Ordering::SeqCst);
    }
}

#[inline]
fn record_realloc(new_size: usize) {
    if COUNTING.load(Ordering::SeqCst) {
        REALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        ALLOCATED_BYTES.fetch_add(new_size, Ordering::SeqCst);
    }
}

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
#[derive(Debug)]
struct Stats {
    allocs: usize,
    reallocs: usize,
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
        allocs: ALLOCATIONS.load(Ordering::SeqCst),
        reallocs: REALLOCATIONS.load(Ordering::SeqCst),
        bytes: ALLOCATED_BYTES.load(Ordering::SeqCst),
    }
}

fn measure<R>(f: impl FnOnce() -> R) -> (Stats, R) {
    start();
    let result = f();
    let stats = stop();
    (stats, result)
}

fn check(name: &str, stats: &Stats, expected_allocs: usize) {
    println!(
        "{name}: allocs={} reallocs={} bytes={}",
        stats.allocs, stats.reallocs, stats.bytes
    );
    assert_eq!(stats.allocs, expected_allocs, "{name}: allocation count");
    assert_eq!(stats.reallocs, 0, "{name}: must not reallocate");
}

fn list_cap(v: &Value) -> usize {
    v.list_items().expect("list").capacity()
}

fn bytes_cap(v: &Value) -> usize {
    v.bytes_items().expect("bytes").capacity()
}

fn str_len(v: &Value) -> usize {
    match v {
        // Rc<str> payloads are exact-fit by construction (#91):
        // there is no spare capacity to observe.
        Value::Str(s) => s.len(),
        other => panic!("expected string, got {other:?}"),
    }
}

fn ints(n: i64) -> Vec<Value> {
    (0..n).map(Value::int).collect()
}

#[test]
fn slice_and_concat_buffers_are_presized() {
    let xs = Value::list(ints(64));
    let bs = Value::bytes((0..64u8).collect());
    let ascii = Value::str_owned("abcd".repeat(16));
    let e_acute = Value::str_owned("é".repeat(32));
    let uni = Value::str("aé€\u{1f600}b");
    let list16a = Value::list(ints(16));
    let list16b = Value::list((16..32).map(Value::int).collect());
    let bytes16a = Value::bytes((0..16u8).collect());
    let bytes16b = Value::bytes((16..32u8).collect());
    let empty_list = Value::list(vec![]);
    let empty_bytes = Value::bytes(vec![]);
    let empty_str = Value::str("");

    // Warm up every measured path once so any one-time lazy state is
    // settled before counting starts.
    black_box(index_slice(&xs, None, None, Some(&Value::int(-1)), 1).unwrap());
    black_box(index_slice(&bs, None, None, Some(&Value::int(-1)), 1).unwrap());
    black_box(index_slice(&ascii, None, None, Some(&Value::int(2)), 1).unwrap());
    black_box(index_slice(&e_acute, None, None, Some(&Value::int(2)), 1).unwrap());
    black_box(index_slice(&uni, None, None, Some(&Value::int(-1)), 1).unwrap());
    black_box(apply_binary(BinaryOp::Add, &list16a, &list16b, 1).unwrap());
    black_box(apply_binary(BinaryOp::Add, &bytes16a, &bytes16b, 1).unwrap());
    black_box(apply_binary(BinaryOp::Add, &ascii, &ascii, 1).unwrap());
    black_box(repeat(&list16a, 2, 1).unwrap());
    black_box(repeat(&bytes16a, 2, 1).unwrap());
    black_box(repeat(&ascii, 2, 1).unwrap());

    // Sanity: the counter really counts -- a temporary Value::str is
    // the single Rc<str> allocation (1 alloc, 0 reallocs, #91). The
    // exact deltas below are therefore not vacuous.
    let (s, _) = measure(|| Value::str("probe"));
    check("probe Value::str", &s, 1);

    // List slice [1:32] of 64: buffer capacity exactly 31 + Rc box.
    let (s, r) = measure(|| index_slice(&xs, Some(&Value::int(1)), Some(&Value::int(32)), None, 1).unwrap());
    check("list[1:32]", &s, 2);
    assert_eq!(list_cap(&r), 31);
    assert_eq!(r, Value::list((1..32).map(Value::int).collect()));

    // List slice [::-1] of 64: capacity exactly 64.
    let (s, r) = measure(|| index_slice(&xs, None, None, Some(&Value::int(-1)), 1).unwrap());
    check("list[::-1]64", &s, 2);
    assert_eq!(list_cap(&r), 64);
    assert_eq!(r, Value::list((0..64).rev().map(Value::int).collect()));

    // List slice [::2] of 64: capacity exactly 32.
    let (s, r) = measure(|| index_slice(&xs, None, None, Some(&Value::int(2)), 1).unwrap());
    check("list[::2]64", &s, 2);
    assert_eq!(list_cap(&r), 32);
    assert_eq!(r, Value::list((0..64).step_by(2).map(Value::int).collect()));

    // Empty list slice: Rc box only, no buffer.
    let (s, r) = measure(|| index_slice(&xs, Some(&Value::int(5)), Some(&Value::int(5)), None, 1).unwrap());
    check("list[5:5]", &s, 1);
    assert_eq!(list_cap(&r), 0);
    assert_eq!(r, empty_list);

    // Bytes slice [::-1] of 64: capacity exactly 64.
    let (s, r) = measure(|| index_slice(&bs, None, None, Some(&Value::int(-1)), 1).unwrap());
    check("bytes[::-1]64", &s, 2);
    assert_eq!(bytes_cap(&r), 64);
    assert_eq!(r, Value::bytes((0..64u8).rev().collect()));

    // Bytes slice [::3] of 64: capacity exactly 22.
    let (s, r) = measure(|| index_slice(&bs, None, None, Some(&Value::int(3)), 1).unwrap());
    check("bytes[::3]64", &s, 2);
    assert_eq!(bytes_cap(&r), 22);
    assert_eq!(r, Value::bytes((0..64u8).step_by(3).collect()));

    // Empty bytes slice: Rc box only.
    let (s, r) = measure(|| index_slice(&bs, Some(&Value::int(64)), None, None, 1).unwrap());
    check("bytes[64:]", &s, 1);
    assert_eq!(bytes_cap(&r), 0);
    assert_eq!(r, empty_bytes);

    // List concat 16 + 16: one capacity-32 buffer + Rc box.
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &list16a, &list16b, 1).unwrap());
    check("list concat 16+16", &s, 2);
    assert_eq!(list_cap(&r), 32);
    assert_eq!(r, Value::list(ints(32)));

    // Bytes concat 16 + 16: one capacity-32 buffer + Rc box.
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &bytes16a, &bytes16b, 1).unwrap());
    check("bytes concat 16+16", &s, 2);
    assert_eq!(bytes_cap(&r), 32);
    assert_eq!(r, Value::bytes((0..32u8).collect()));

    // String concat: String::with_capacity(a.len()+b.len()) buffer
    // copied into the Rc<str> box -- 2 allocations (str_owned, #91).
    // Operands are pre-built so their own buffers/Rc boxes are
    // outside the measured window.
    let lhs = Value::str("hello");
    let rhs = Value::str(" world");
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &lhs, &rhs, 1).unwrap());
    check("str concat prebuilt", &s, 2);
    assert_eq!(str_len(&r), 11);
    assert_eq!(r, Value::str("hello world"));

    // Empty concats: Rc box only for each kind.
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &empty_list, &empty_list, 1).unwrap());
    check("list concat empty+empty", &s, 1);
    assert_eq!(r, empty_list);
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &empty_bytes, &empty_bytes, 1).unwrap());
    check("bytes concat empty+empty", &s, 1);
    assert_eq!(r, empty_bytes);
    let (s, r) = measure(|| apply_binary(BinaryOp::Add, &empty_str, &empty_str, 1).unwrap());
    check("str concat empty+empty", &s, 1);
    assert_eq!(r, empty_str);

    // ASCII string stepped slice [::2] of 64 chars: exact capacity 32.
    let (s, r) = measure(|| index_slice(&ascii, None, None, Some(&Value::int(2)), 1).unwrap());
    check("ascii str[::2]64", &s, 2);
    assert_eq!(str_len(&r), 32);
    assert_eq!(r, Value::str_owned("ac".repeat(16)));

    // ASCII string step-1 slice copies the source slice directly
    // into the Rc<str> box: 1 allocation (#91).
    let (s, r) = measure(|| index_slice(&ascii, Some(&Value::int(1)), Some(&Value::int(4)), None, 1).unwrap());
    check("ascii str[1:4]", &s, 1);
    assert_eq!(str_len(&r), 3);
    assert_eq!(r, Value::str("bcd"));

    // Non-ASCII stepped slice: 32 x 'é' (2 bytes each), [::2] selects
    // 16 scalars = 32 output bytes; capacity min(16*4, 64-span) = 64
    // is an upper bound; the spare is dropped in the Rc<str> copy.
    let (s, r) = measure(|| index_slice(&e_acute, None, None, Some(&Value::int(2)), 1).unwrap());
    check("non-ascii str[::2]", &s, 2);
    assert_eq!(str_len(&r), 32);
    assert_eq!(r, Value::str_owned("é".repeat(16)));

    // Sparse non-ASCII stepped slice: [::8] of 32 scalars selects
    // indices 0, 8, 16, 24 (4 scalars, 8 output bytes); capacity
    // min(4*4, 64-byte span) = 16 (not the whole span).
    let (s, r) = measure(|| index_slice(&e_acute, None, None, Some(&Value::int(8)), 1).unwrap());
    check("non-ascii str[::8]", &s, 2);
    assert_eq!(str_len(&r), 8);
    assert_eq!(r, Value::str_owned("é".repeat(4)));

    // Non-ASCII reverse slice: span is 11 bytes, count*4 = 20, so
    // capacity is exactly the span and also the output length.
    let (s, r) = measure(|| index_slice(&uni, None, None, Some(&Value::int(-1)), 1).unwrap());
    check("non-ascii str[::-1]", &s, 2);
    assert_eq!(str_len(&r), 11);
    assert_eq!(r, Value::str("b\u{1f600}€éa"));

    // Non-ASCII step-1 slice copies the source slice directly: 1.
    let (s, r) = measure(|| index_slice(&uni, Some(&Value::int(1)), Some(&Value::int(4)), None, 1).unwrap());
    check("non-ascii str[1:4]", &s, 1);
    assert_eq!(str_len(&r), 9);
    assert_eq!(r, Value::str("é€\u{1f600}"));

    // Empty string slice: Rc box only (early empty return).
    let (s, r) = measure(|| index_slice(&ascii, Some(&Value::int(5)), Some(&Value::int(5)), None, 1).unwrap());
    check("str[5:5] empty", &s, 1);
    assert_eq!(r, Value::str(""));

    // Repeat audits: list/bytes/str with count > 0 are buffer + Rc.
    let small_list = Value::list(vec![Value::int(1), Value::int(2)]);
    let (s, r) = measure(|| repeat(&small_list, 3, 1).unwrap());
    check("list repeat x3", &s, 2);
    assert_eq!(list_cap(&r), 6);
    assert_eq!(r, Value::list(vec![Value::int(1), Value::int(2), Value::int(1), Value::int(2), Value::int(1), Value::int(2)]));

    let small_bytes = Value::bytes(vec![1, 2]);
    let (s, r) = measure(|| repeat(&small_bytes, 3, 1).unwrap());
    check("bytes repeat x3", &s, 2);
    assert_eq!(bytes_cap(&r), 6);
    assert_eq!(r, Value::bytes(vec![1, 2, 1, 2, 1, 2]));

    let small_str = Value::str("ab");
    let (s, r) = measure(|| repeat(&small_str, 3, 1).unwrap());
    check("str repeat x3", &s, 2);
    assert_eq!(str_len(&r), 6);
    assert_eq!(r, Value::str("ababab"));

    // Zero-count repeats: Rc box only for each kind.
    let (s, r) = measure(|| repeat(&small_list, 0, 1).unwrap());
    check("list repeat x0", &s, 1);
    assert_eq!(r, Value::list(vec![]));
    let (s, r) = measure(|| repeat(&small_bytes, 0, 1).unwrap());
    check("bytes repeat x0", &s, 1);
    assert_eq!(r, Value::bytes(vec![]));
    let (s, r) = measure(|| repeat(&small_str, 0, 1).unwrap());
    check("str repeat x0", &s, 1);
    assert_eq!(r, Value::str(""));
}
