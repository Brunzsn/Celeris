// #94 allocation evidence, in its own test binary so the counting
// global allocator below only measures this file's calls.
//
// map.items() on an N-entry map must allocate exactly the fresh-list
// materialization its semantics require under the current
// Value::List(Rc<Vec<Value>>) representation: one outer Vec buffer +
// one outer Rc box + per entry one pair Vec buffer + one pair Rc box
// = 2 + 2*N allocations, and zero reallocations (the outer Vec and
// every pair Vec are presized to their exact final capacity). The
// remaining per-pair allocations are intrinsic to that representation:
// each returned pair is an independently mutable list, so pairs cannot
// be shared or cached across calls. An inline [Value; 2] pair variant
// would remove them only by at least doubling size_of::<Value>() (see
// the size assertions at the end of the test), taxing every Value copy
// workspace-wide to speed up this one call shape, so it is rejected.
// keys()/values() are the control: one Vec buffer + one Rc box = 2.
//
// This binary contains exactly one test, so no sibling test can
// allocate between the counter snapshots (the harness runs this single
// test thread while its main thread waits).

use std::alloc::{GlobalAlloc, Layout, System};
use std::mem::size_of;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_stdlib::call_method_on_value;

struct CountingAlloc {
    allocations: AtomicUsize,
    reallocations: AtomicUsize,
}

impl CountingAlloc {
    const fn new() -> Self {
        Self {
            allocations: AtomicUsize::new(0),
            reallocations: AtomicUsize::new(0),
        }
    }
    fn count_alloc(&self) {
        self.allocations.fetch_add(1, Ordering::SeqCst);
    }
    fn count_realloc(&self) {
        self.reallocations.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the counters alongside a non-null result.
// realloc is counted separately from fresh allocations so the test can
// prove the presized collections never grow.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() { self.count_alloc(); }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() { self.count_alloc(); }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() { self.count_realloc(); }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn counts() -> (usize, usize) {
    (
        GLOBAL.allocations.load(Ordering::SeqCst),
        GLOBAL.reallocations.load(Ordering::SeqCst),
    )
}

fn delta(before: (usize, usize)) -> (usize, usize) {
    let after = counts();
    (after.0 - before.0, after.1 - before.1)
}

// Representative mirror of the rejected design: Value plus an inline
// two-element pair payload, keeping the widest other payloads an
// inline variant would coexist with. Its size is the floor the real
// enum would grow to -- a smaller mirror can only understate it.
#[allow(dead_code)]
enum InlinePairMirror {
    Pair([Value; 2]),
    Text(String),
    List(Rc<Vec<Value>>),
    None,
}

#[test]
fn map_items_allocation_floor_is_exact_and_realloc_free() {
    // Every receiver is built before any measured region, so the
    // counter only sees the calls themselves. Integer keys/values
    // clone without allocating, so any allocation counted is list
    // materialization itself.
    let mut map64 = Value::map((0..64).map(|i| (Value::int(i), Value::int(i * 10))).collect()).unwrap();
    let mut empty = Value::map(vec![]).unwrap();
    let entries = map64.map_pairs().unwrap().len();
    assert_eq!(entries, 64);

    // Warm up (any one-off lazy initialization), then measure each
    // call shape exactly once with its result kept alive.
    for method in ["items", "keys", "values"] {
        let warmed = call_method_on_value(&mut map64, method, &[], 1).unwrap();
        std::hint::black_box(&warmed);
    }
    let warmed_empty = call_method_on_value(&mut empty, "items", &[], 1).unwrap();
    std::hint::black_box(&warmed_empty);

    // items(): outer Vec (1) + outer Rc box (1) + 64 pair Vec buffers
    // + 64 pair Rc boxes = 130 fresh allocations, 0 reallocations.
    let before = counts();
    let items = call_method_on_value(&mut map64, "items", &[], 1).unwrap();
    std::hint::black_box(&items);
    assert_eq!(delta(before), (130, 0), "items() must allocate exactly 2 + 2*64 with no growth");
    assert_eq!(items.list_items().unwrap().len(), 64);
    drop(items);

    // Control: keys() and values() materialize one flat list each --
    // one Vec buffer + one Rc box, no per-element allocations.
    let before = counts();
    let keys = call_method_on_value(&mut map64, "keys", &[], 1).unwrap();
    std::hint::black_box(&keys);
    assert_eq!(delta(before), (2, 0), "keys() control must stay at one Vec + one Rc box");
    drop(keys);

    let before = counts();
    let values = call_method_on_value(&mut map64, "values", &[], 1).unwrap();
    std::hint::black_box(&values);
    assert_eq!(delta(before), (2, 0), "values() control must stay at one Vec + one Rc box");
    drop(values);

    // Empty map: the presized outer Vec allocates nothing at capacity
    // 0; only the result Rc box remains.
    let before = counts();
    let empty_items = call_method_on_value(&mut empty, "items", &[], 1).unwrap();
    std::hint::black_box(&empty_items);
    assert_eq!(delta(before), (1, 0), "empty items() must allocate only the result Rc box");
    assert_eq!(empty_items, Value::list(vec![]));
    drop(empty_items);

    // Why the per-pair allocations stay: an inline pair payload is
    // [Value; 2], at least twice the size of every Value this enum
    // already carries, so adding that variant would grow the enum --
    // and with it every Value copy, Vec element, and stack slot in
    // the workspace -- past the size of the pair payload alone. The
    // 24-byte current size and the mirror below are measured, not
    // assumed.
    #[cfg(target_pointer_width = "64")]
    assert_eq!(size_of::<Value>(), 24, "current Value size changed; re-measure the inline-pair tradeoff");
    #[cfg(target_pointer_width = "64")]
    assert_eq!(size_of::<InlinePairMirror>(), 48, "inline-pair mirror measured at 48 bytes (2x current Value)");
    assert_eq!(size_of::<[Value; 2]>(), 2 * size_of::<Value>());
    assert!(
        size_of::<InlinePairMirror>() > size_of::<Value>(),
        "inline-pair mirror ({} bytes) must exceed current Value ({} bytes)",
        size_of::<InlinePairMirror>(),
        size_of::<Value>()
    );
    println!(
        "sizes: Value={} [Value;2]={} InlinePairMirror={}",
        size_of::<Value>(),
        size_of::<[Value; 2]>(),
        size_of::<InlinePairMirror>()
    );
}
