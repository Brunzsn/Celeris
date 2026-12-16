//! Allocation-counting evidence for string method results under the
//! Rc<str> representation (#91), in its own test binary so the
//! counting global allocator below only measures this file's calls.
//! This binary contains a single test, so no sibling test can
//! allocate between snapshots.
//!
//! Expected counts per call:
//! - split()/split(sep): 1 allocation per piece (the Rc<str> box
//!   copied from the source slice; formerly piece String + Rc box
//!   was 2), plus the result list's own Vec buffer allocations/
//!   growth reallocs and its Rc box.
//! - lower()/upper()/replace(): 2 allocations (the transformed
//!   String buffer plus the Rc<str> box from str_owned).
//! - strip()/lstrip()/rstrip(): 1 allocation (trimmed source slice
//!   copied straight into the Rc<str> box; formerly slice
//!   to_string() plus box was 2).
//! - join() over string elements: 2 allocations (the pre-sized
//!   output buffer plus the Rc<str> box from str_owned).
//! - args(): 1 allocation per script argument (Rc<str> box from
//!   the borrowed &String slice, #91 F1), plus the result list's
//!   Vec buffer and Rc box.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::host::ScriptStdio;
use levitas_core::Value;
use levitas_stdlib::{call_builtin_with_stdio, call_method_on_value};

struct SinkStdio;

impl ScriptStdio for SinkStdio {
    fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> { Ok(0) }
    fn write(&mut self, _text: &str) -> Result<(), std::io::Error> { Ok(()) }
    fn flush(&mut self) -> Result<(), std::io::Error> { Ok(()) }
}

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

fn check(name: &str, stats: &Stats, expected_allocs_per_call: usize, iterations: usize) {
    println!(
        "{name}: allocs={} reallocs={} over {iterations} calls",
        stats.allocs, stats.reallocs
    );
    assert_eq!(
        stats.allocs,
        expected_allocs_per_call * iterations,
        "{name}: allocation count"
    );
    assert_eq!(stats.reallocs, 0, "{name}: must not reallocate");
}

#[test]
fn string_method_result_allocation_counts() {
    let sentence = Value::str("the quick brown fox jumps over the lazy dog");
    let spaced = Value::str("  Héllo World  ");
    let sep = Value::str(" ");
    let from = Value::str("o");
    let to = Value::str("0");
    let words = Value::list(vec![
        Value::str("a"),
        Value::str("bb"),
        Value::str("ccc"),
    ]);

    // Warm up every measured path once so any one-time lazy state is
    // settled before counting starts.
    let mut warm = sentence.clone();
    black_box(call_method_on_value(&mut warm, "split", &[], 1).unwrap());
    let mut warm = spaced.clone();
    black_box(call_method_on_value(&mut warm, "lower", &[], 1).unwrap());
    let mut warm = spaced.clone();
    black_box(call_method_on_value(&mut warm, "upper", &[], 1).unwrap());
    let mut warm = spaced.clone();
    black_box(call_method_on_value(&mut warm, "strip", &[], 1).unwrap());
    let mut warm = sentence.clone();
    black_box(call_method_on_value(&mut warm, "replace", &[from.clone(), to.clone()], 1).unwrap());
    let mut warm = sep.clone();
    black_box(call_method_on_value(&mut warm, "join", &[words.clone()], 1).unwrap());

    const ITERATIONS: usize = 1000;

    // split() whitespace: 9 pieces.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = sentence.clone();
            black_box(call_method_on_value(&mut recv, "split", &[], 1).unwrap());
        }
    });
    // Per call: 9 piece Rc<str> boxes + 1 result-Vec buffer alloc +
    // 1 list Rc box = 11 allocations, plus 2 result-Vec growth
    // reallocs (collect does not know the piece count up front).
    // Before #91 the pieces were String + Rc box each: 20 allocs.
    println!(
        "split(): allocs={} reallocs={} over {ITERATIONS} calls",
        s.allocs, s.reallocs
    );
    assert_eq!(s.allocs, 11 * ITERATIONS, "split(): allocations per call");
    assert_eq!(s.reallocs, 2 * ITERATIONS, "split(): result-Vec growth reallocs per call");
    let pieces = {
        let mut recv = sentence.clone();
        call_method_on_value(&mut recv, "split", &[], 1).unwrap()
    };
    assert_eq!(pieces.list_items().unwrap().len(), 9);
    assert_eq!(pieces.list_items().unwrap()[0], Value::str("the"));

    // split(sep): same 9 pieces through the separator path.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = sentence.clone();
            black_box(call_method_on_value(&mut recv, "split", &[sep.clone()], 1).unwrap());
        }
    });
    println!(
        "split(sep): allocs={} reallocs={} over {ITERATIONS} calls",
        s.allocs, s.reallocs
    );
    assert_eq!(s.allocs, 11 * ITERATIONS, "split(sep): allocations per call");
    assert_eq!(s.reallocs, 2 * ITERATIONS, "split(sep): result-Vec growth reallocs per call");

    // lower()/upper(): transformed String buffer + Rc<str> box = 2.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = spaced.clone();
            black_box(call_method_on_value(&mut recv, "lower", &[], 1).unwrap());
        }
    });
    check("lower", &s, 2, ITERATIONS);

    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = spaced.clone();
            black_box(call_method_on_value(&mut recv, "upper", &[], 1).unwrap());
        }
    });
    check("upper", &s, 2, ITERATIONS);

    // strip(): trimmed slice straight into the box = 1.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = spaced.clone();
            black_box(call_method_on_value(&mut recv, "strip", &[], 1).unwrap());
        }
    });
    check("strip", &s, 1, ITERATIONS);

    // replace(): result String buffer + Rc<str> box = 2.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = sentence.clone();
            black_box(call_method_on_value(&mut recv, "replace", &[from.clone(), to.clone()], 1).unwrap());
        }
    });
    check("replace", &s, 2, ITERATIONS);

    // join(): pre-sized output buffer + Rc<str> box = 2.
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            let mut recv = sep.clone();
            black_box(call_method_on_value(&mut recv, "join", &[words.clone()], 1).unwrap());
        }
    });
    check("join", &s, 2, ITERATIONS);

    // args(): 1 allocation per script argument (Rc<str> box from
    // the borrowed &String slice) + result Vec buffer + list Rc
    // box = 5 per call for 3 arguments, 0 reallocs.
    let script_args: Vec<String> = vec!["one".to_string(), "two".to_string(), "three".to_string()];
    let mut stdio = SinkStdio;
    black_box(call_builtin_with_stdio("args", &[], 1, &script_args, &mut stdio).unwrap());
    let (s, _) = measure(|| {
        for _ in 0..ITERATIONS {
            black_box(call_builtin_with_stdio("args", &[], 1, &script_args, &mut stdio).unwrap());
        }
    });
    check("args", &s, 5, ITERATIONS);
    assert_eq!(
        call_builtin_with_stdio("args", &[], 1, &script_args, &mut stdio).unwrap(),
        Value::list(vec![Value::str("one"), Value::str("two"), Value::str("three")])
    );

    // Result contents (outside counting windows).
    let mut recv = spaced.clone();
    assert_eq!(
        call_method_on_value(&mut recv, "strip", &[], 1).unwrap(),
        Value::str("Héllo World")
    );
    let mut recv = sentence.clone();
    assert_eq!(
        call_method_on_value(&mut recv, "split", &[sep.clone()], 1).unwrap(),
        pieces
    );
}
