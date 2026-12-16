//! Allocation-counting evidence for borrowed string map keys (#88).
//!
//! This integration-test binary contains a single test and installs its
//! own counting global allocator, so the allocation deltas measured
//! below are isolated to this test thread: no other test in this binary
//! allocates concurrently, and the harness thread is blocked waiting
//! for this test while the measurements run.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::value::{map_get_str, map_insert_str, map_position_str, Value};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counter alongside.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn allocations() -> usize {
    ALLOCATIONS.load(Ordering::SeqCst)
}

fn reset() {
    ALLOCATIONS.store(0, Ordering::SeqCst);
}

#[test]
fn borrowed_str_map_keys_allocate_only_on_new_key_insert() {
    let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(16);
    pairs.push((Value::str("x"), Value::int(1)));
    pairs.push((Value::int(1), Value::str("one")));
    pairs.push((Value::Bool(true), Value::str("yes")));

    // Warm up every measured path once so any one-time lazy state is
    // established before the counter is reset.
    for i in 0..4 {
        black_box(map_get_str(&pairs, "x"));
        black_box(map_position_str(&pairs, "x"));
        map_insert_str(&mut pairs, "x", Value::int(i));
    }
    assert_eq!(map_get_str(&pairs, "x"), Some(&Value::int(3)));

    // Sanity: the counter really counts -- a temporary Value::str key is
    // a String buffer plus an Rc<String> box (2 allocations). The zero
    // deltas below are therefore not vacuous.
    reset();
    black_box(Value::str("probe"));
    assert_eq!(allocations(), 2);

    // Borrowed-key read hit and miss allocate nothing.
    reset();
    for _ in 0..1000 {
        black_box(map_get_str(&pairs, "x"));
        black_box(map_position_str(&pairs, "x"));
        black_box(map_get_str(&pairs, "missing"));
        black_box(map_position_str(&pairs, "missing"));
    }
    assert_eq!(allocations(), 0);

    // Updating an existing string key in place allocates nothing: no
    // temporary key and no replacement key object.
    reset();
    for i in 0..1000 {
        map_insert_str(&mut pairs, "x", Value::int(i));
    }
    assert_eq!(allocations(), 0);
    assert_eq!(map_get_str(&pairs, "x"), Some(&Value::int(999)));
    assert_eq!(pairs.len(), 3);

    // Inserting a genuinely new key allocates exactly the owned key
    // (String buffer + Rc<String> box). Capacity is pre-reserved so
    // pair-vector growth is not part of this measurement.
    pairs.reserve(1);
    reset();
    map_insert_str(&mut pairs, "new", Value::int(5));
    assert_eq!(allocations(), 2);
    assert_eq!(pairs.len(), 4);
    assert_eq!(pairs[3].0, Value::str("new"));
    assert_eq!(pairs[3].1, Value::int(5));
    black_box(&pairs);
}
