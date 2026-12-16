//! Allocation-counting evidence for single-buffer `Value::map` (#84).
//!
//! This integration-test binary contains a single test and installs
//! its own counting global allocator, so allocation deltas measured
//! below are isolated to this test: counting is enabled only around
//! the measured `Value::map` calls on this thread, and the harness
//! thread is blocked waiting for this test while they run.
//!
//! Expected counts (measured on this implementation):
//! - small (<= 16 pairs) `Value::map`: exactly 1 allocation, the
//!   `Rc<Vec<...>>` box. Including the caller's exact-size input
//!   buffer (`Vec::with_capacity(4)`, as `OP_MAKE_MAP` builds):
//!   exactly 2 allocations — pair buffer + Rc box — with no second
//!   pair buffer.
//! - empty `Value::map`: exactly 1 allocation (the Rc box only; an
//!   empty Vec allocates no buffer).
//! - indexed (64 pairs, > 16): exactly 3 allocations during
//!   `Value::map` — the hashes Vec (64 * 8 bytes), the temporary
//!   `HashMap` index table, and the Rc box — and no allocation of
//!   `64 * size_of::<(Value, Value)>()` bytes (the former second
//!   pair buffer). Including the caller's input buffer: exactly 4.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::value::Value;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
static SIZE_COUNT: AtomicUsize = AtomicUsize::new(0);
// Allocation sizes seen while counting (at most 16 per measured
// window; every window below allocates at most 4 times).
static SIZES: [AtomicUsize; 16] = [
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
    sizes: [usize; 16],
    size_count: usize,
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
    let mut sizes = [0usize; 16];
    for (i, slot) in SIZES.iter().enumerate() {
        sizes[i] = slot.load(Ordering::SeqCst);
    }
    Stats {
        count: ALLOCATIONS.load(Ordering::SeqCst),
        bytes: ALLOCATED_BYTES.load(Ordering::SeqCst),
        sizes,
        size_count: SIZE_COUNT.load(Ordering::SeqCst),
    }
}

fn int_pairs(n: usize) -> Vec<(Value, Value)> {
    let mut pairs = Vec::with_capacity(n);
    for i in 0..n {
        pairs.push((Value::int(i as i64), Value::int(i as i64 * 10)));
    }
    pairs
}

#[test]
fn value_map_is_single_buffer() {
    let pair_size = std::mem::size_of::<(Value, Value)>();

    // Warm up every measured path once (small, empty, indexed) so any
    // one-time lazy state (e.g. HashMap RandomState keys) is settled
    // before counting starts.
    black_box(Value::map(int_pairs(4)).expect("warm small"));
    black_box(Value::map(Vec::new()).expect("warm empty"));
    black_box(Value::map(int_pairs(64)).expect("warm indexed"));

    // Sanity: the counter really counts — a temporary Value::str key
    // is a String buffer plus an Rc<String> box (2 allocations). The
    // exact deltas below are therefore not vacuous.
    start();
    black_box(Value::str("probe"));
    let probe = stop();
    println!("probe Value::str: count={} bytes={}", probe.count, probe.bytes);
    assert_eq!(probe.count, 2);

    // Small map (4 pairs, linear path): Value::map itself allocates
    // exactly once — the Rc box. The input buffer was built outside
    // the measured window.
    let pairs = int_pairs(4);
    start();
    let m = Value::map(pairs).expect("small map");
    let small = stop();
    println!("small4 map-only: count={} bytes={} sizes={:?}", small.count, small.bytes, &small.sizes[..small.size_count]);
    assert_eq!(small.count, 1, "Value::map (small) must allocate only the Rc box");
    assert_eq!(small.bytes, small.sizes[0]);
    let rc_bytes = small.bytes;
    assert_eq!(m.map_pairs().expect("map").len(), 4);
    assert_eq!(m.map_pairs().expect("map")[3], (Value::int(3), Value::int(30)));

    // Total for a 4-entry literal including the caller's input
    // buffer: exactly 2 allocations (buffer + Rc box), exactly
    // 4 * pair_size + rc_bytes bytes — no second pair buffer.
    start();
    let mut pairs = Vec::with_capacity(4);
    for i in 0..4 {
        pairs.push((Value::int(i as i64), Value::int(i as i64 * 10)));
    }
    let m = Value::map(pairs).expect("small map total");
    let small_total = stop();
    println!("small4 total: count={} bytes={} sizes={:?}", small_total.count, small_total.bytes, &small_total.sizes[..small_total.size_count]);
    assert_eq!(small_total.count, 2, "buffer + Rc box only");
    assert_eq!(small_total.bytes, 4 * pair_size + rc_bytes);
    assert_eq!(m.map_pairs().expect("map").len(), 4);

    // Empty map: exactly 1 allocation (Rc box only), same Rc size.
    start();
    let m = Value::map(Vec::new()).expect("empty map");
    let empty = stop();
    println!("empty map-only: count={} bytes={}", empty.count, empty.bytes);
    assert_eq!(empty.count, 1);
    assert_eq!(empty.bytes, rc_bytes);
    assert_eq!(m.map_pairs().expect("map").len(), 0);

    // Indexed map (64 pairs): Value::map allocates exactly 3 times —
    // hashes Vec + HashMap index table + Rc box — and none of the
    // allocations is the former second pair buffer
    // (64 * pair_size bytes).
    let pairs = int_pairs(64);
    start();
    let m = Value::map(pairs).expect("indexed map");
    let indexed = stop();
    let second_buffer_bytes = 64 * pair_size;
    println!(
        "indexed64 map-only: count={} bytes={} sizes={:?} pair_buffer={}",
        indexed.count, indexed.bytes, &indexed.sizes[..indexed.size_count], second_buffer_bytes
    );
    assert_eq!(indexed.count, 3, "hashes Vec + HashMap index + Rc box, no second pair buffer");
    assert_eq!(indexed.bytes, indexed.sizes[..indexed.size_count].iter().sum::<usize>());
    assert!(
        !indexed.sizes[..indexed.size_count].contains(&second_buffer_bytes),
        "no allocation may be the second pair buffer ({second_buffer_bytes} bytes)"
    );
    assert!(indexed.sizes[..indexed.size_count].contains(&(64 * std::mem::size_of::<u64>())));
    assert!(indexed.sizes[..indexed.size_count].contains(&rc_bytes));
    assert_eq!(m.map_pairs().expect("map").len(), 64);
    assert_eq!(m.map_pairs().expect("map")[63], (Value::int(63), Value::int(630)));

    // Indexed total including the caller's input buffer:
    // 1 (input) + 2 (index: hashes + HashMap) + 1 (Rc) = 4.
    start();
    let mut pairs = Vec::with_capacity(64);
    for i in 0..64 {
        pairs.push((Value::int(i as i64), Value::int(i as i64 * 10)));
    }
    let m = Value::map(pairs).expect("indexed map total");
    let indexed_total = stop();
    println!("indexed64 total: count={} bytes={} sizes={:?}", indexed_total.count, indexed_total.bytes, &indexed_total.sizes[..indexed_total.size_count]);
    assert_eq!(indexed_total.count, 4, "input buffer + hashes + HashMap index + Rc box");
    assert!(
        indexed_total.sizes[..indexed_total.size_count].contains(&second_buffer_bytes),
        "the caller's own input buffer is the one pair-sized allocation"
    );
    assert_eq!(m.map_pairs().expect("map").len(), 64);
    // Byte accounting closes exactly: input buffer plus the same
    // index+Rc bytes as the map-only window, nothing else.
    assert_eq!(indexed_total.bytes, second_buffer_bytes + indexed.bytes);

    // Duplicate-heavy compaction (indexed path, 100 duplicates of one
    // key): folds to length 1, first key object and last value kept.
    // The input buffer's capacity is retained in the Rc Vec after
    // truncation (no shrink_to_fit realloc) — the documented
    // retained-capacity tradeoff of the single-buffer fold.
    let mut pairs = Vec::with_capacity(100);
    for i in 0..100 {
        pairs.push((Value::int(1), Value::int(i)));
    }
    let m = Value::map(pairs).expect("dup-heavy map");
    let built = m.map_pairs().expect("map");
    println!("dup100: len={} capacity={} pair={built:?}", built.len(), built.capacity());
    assert_eq!(built.len(), 1);
    assert_eq!(built[0], (Value::int(1), Value::int(99)));
    assert_eq!(built.capacity(), 100, "retained input capacity; truncate does not shrink");

    // Small duplicate folding keeps the first key object (Int over
    // Float) with the last value, exactly as the former fold did.
    let m = Value::map(vec![
        (Value::int(1), Value::str("a")),
        (Value::float(1.0), Value::str("b")),
    ])
    .expect("small dup map");
    assert_eq!(m.repr(), "{1: \"b\"}");
    assert!(matches!(&m.map_pairs().expect("map")[0].0, Value::Number(levitas_core::Number::Int(1))));
}
