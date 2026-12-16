//! Allocation-counting evidence for the Rc<str> string representation
//! (#91), in its own test binary so the counting global allocator
//! below only measures this file's calls. This binary contains a
//! single test, so no sibling test can allocate between snapshots.
//!
//! Expected counts under Rc<str>:
//! - Value::str(&str) from a borrowed slice: 1 allocation (the Rc<str>
//!   box with its bytes inline), including the empty string.
//! - Value::str_owned(String): 2 allocations (the caller's buffer,
//!   built inside the measured window, plus the Rc<str> box copied
//!   from its slice) -- the same count as the former String buffer +
//!   Rc<String> box, with no extra shrink copy.
//! - String indexing (ASCII fast path, scalar walk, and from-end):
//!   1 allocation per indexed char (the char's byte range is copied
//!   straight from the source slice; formerly char.to_string() plus
//!   the box was 2).
//! - Step-1 string slices: 1 allocation (source slice -> Rc<str> box).
//! - Warmed static type_name_value(): 0 allocations (interned Rc<str>
//!   clone is a refcount bump).
//! - size_of::<Value>() is 24 bytes on 64-bit targets both before and
//!   after #91 (measured): the fat Rc<str> payload (16 bytes) still
//!   fits the enum's existing 24-byte payload slot, so the
//  representation change costs no Value-size growth.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::ops::{index_slice, index_value};
use levitas_core::Value;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static REALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

#[inline]
fn record_alloc() {
    if COUNTING.load(Ordering::SeqCst) {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
    }
}

#[inline]
fn record_realloc() {
    if COUNTING.load(Ordering::SeqCst) {
        REALLOCATIONS.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counters alongside.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_realloc();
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
}

fn start() {
    ALLOCATIONS.store(0, Ordering::SeqCst);
    REALLOCATIONS.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
}

fn stop() -> Stats {
    COUNTING.store(false, Ordering::SeqCst);
    Stats {
        allocs: ALLOCATIONS.load(Ordering::SeqCst),
        reallocs: REALLOCATIONS.load(Ordering::SeqCst),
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
        "{name}: allocs={} reallocs={}",
        stats.allocs, stats.reallocs
    );
    assert_eq!(stats.allocs, expected_allocs, "{name}: allocation count");
    assert_eq!(stats.reallocs, 0, "{name}: must not reallocate");
}

#[test]
fn rc_str_representation_allocation_counts() {
    // Value layout (#91): measured 24 bytes before (Rc<String>) and
    // after (Rc<str>) on this 64-bit target -- the fat pointer fits
    // the enum's existing largest payload slot, so no size tradeoff.
    #[cfg(target_pointer_width = "64")]
    assert_eq!(
        std::mem::size_of::<Value>(),
        24,
        "Value size must stay 24 bytes under Rc<str> (no size regression)"
    );

    let text = Value::str("aé€\u{1f600}b");
    let owned_source = String::from("owned result");

    // Warm up every measured path once so any one-time lazy state is
    // settled before counting starts.
    black_box(index_value(&text, &Value::int(0), 1).unwrap());
    black_box(index_value(&text, &Value::int(1), 1).unwrap());
    black_box(index_value(&text, &Value::int(-1), 1).unwrap());
    black_box(index_slice(&text, Some(&Value::int(1)), Some(&Value::int(4)), None, 1).unwrap());
    black_box(Value::int(1).type_name_value());
    black_box(Value::str("warm").type_name_value());

    // Sanity: the counter really counts -- Value::str(&str) is the
    // single Rc<str> allocation (1 alloc, 0 reallocs).
    let (s, _) = measure(|| Value::str("probe"));
    check("probe Value::str(&str)", &s, 1);

    // Borrowed slice construction: exactly the Rc<str> box.
    let (s, r) = measure(|| Value::str("borrowed slice"));
    check("Value::str(slice)", &s, 1);
    assert_eq!(r, Value::str("borrowed slice"));

    // Empty string: Rc<str> from an empty slice still allocates its
    // box (1), the same count as the former empty String + box shape
    // measured as Rc-only in the older counting tests.
    let (s, r) = measure(|| Value::str(""));
    check("Value::str(empty)", &s, 1);
    assert_eq!(r, Value::str(""));

    // Owned String construction: caller buffer (built in-window) +
    // Rc<str> box copy = 2, no reallocs.
    let (s, r) = measure(|| Value::str_owned(String::from("owned result")));
    check("Value::str_owned(String)", &s, 2);
    assert_eq!(r, Value::str_owned(owned_source));
    drop(r);

    // String indexing: 1 allocation per char on every path.
    let (s, r) = measure(|| index_value(&text, &Value::int(0), 1).unwrap());
    check("index ASCII fast path s[0]", &s, 1);
    assert_eq!(r, Value::str("a"));

    let (s, r) = measure(|| index_value(&text, &Value::int(1), 1).unwrap());
    check("index scalar walk s[1]", &s, 1);
    assert_eq!(r, Value::str("é"));

    let (s, r) = measure(|| index_value(&text, &Value::int(3), 1).unwrap());
    check("index 4-byte scalar s[3]", &s, 1);
    assert_eq!(r, Value::str("\u{1f600}"));

    let (s, r) = measure(|| index_value(&text, &Value::int(-1), 1).unwrap());
    check("index from end s[-1]", &s, 1);
    assert_eq!(r, Value::str("b"));

    // Step-1 slice: source slice copied straight into the box.
    let (s, r) = measure(|| index_slice(&text, Some(&Value::int(1)), Some(&Value::int(4)), None, 1).unwrap());
    check("step-1 slice s[1:4]", &s, 1);
    assert_eq!(r, Value::str("é€\u{1f600}"));

    // Static type names: warmed intern cache returns Rc<str> clones
    // with no allocation. Receivers are prebuilt outside the window
    // so only type_name_value itself is measured.
    let one = Value::int(1);
    let xval = Value::str("x");
    let (s, _) = measure(|| {
        for _ in 0..100 {
            black_box(one.type_name_value());
            black_box(xval.type_name_value());
        }
    });
    check("warmed static type_name_value x200", &s, 0);
}
