//! #87 allocation evidence, in its own test binary so the counting
//! global allocator below only measures this file's calls.
//!
//! A valid arity check used to build `format!("{}()", method)` on every
//! successful method call. `arity_method` must allocate nothing when the
//! count is valid, both directly and through the converted method sites.
//! This binary contains exactly one test, so no sibling test can
//! allocate between the counter snapshots (the harness runs this single
//! test thread while its main thread waits).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_core::ops::arity_method;
use levitas_stdlib::call_method_on_value;

struct CountingAlloc {
    allocations: AtomicUsize,
}

impl CountingAlloc {
    const fn new() -> Self {
        Self { allocations: AtomicUsize::new(0) }
    }
    fn count(&self) {
        self.allocations.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the counter alongside a non-null result.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() { self.count(); }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() { self.count(); }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() { self.count(); }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn allocations() -> usize {
    GLOBAL.allocations.load(Ordering::SeqCst)
}

#[test]
fn valid_arity_checks_allocate_nothing() {
    // Every receiver and argument slice is built before the measured
    // region, so the counter only sees the calls themselves.
    let one = [Value::int(1)];
    let two = [Value::int(1), Value::int(2)];
    let none: [Value; 0] = [];
    // pop/remove on a missing key with a default: valid arity, returns
    // the default clone, and leaves the map unchanged, so the loop
    // needs no rebuilding allocations.
    let missing_default = [Value::int(9), Value::int(7)];

    // List/bytes receivers carry spare capacity for the warm-up plus
    // measured pushes below, so the pushes themselves cannot grow; any
    // allocation would have to come from arity validation.
    let mut list = Value::list(Vec::with_capacity(8192));
    let mut bytes = Value::bytes(Vec::with_capacity(8192));
    let mut map = Value::map(vec![(Value::int(1), Value::int(2))]).unwrap();
    // Whitespace-only text: strip/trim return "" (measured separately
    // below, because the result Value::str itself allocates its Rc cell).
    let mut text = Value::str("   ");

    let exercise = |list: &mut Value, bytes: &mut Value, map: &mut Value, iterations: usize| {
        for _ in 0..iterations {
            // The helper directly, for every converted shape/alias.
            arity_method("append", &one, &[1], 1).unwrap();
            arity_method("push", &one, &[1], 1).unwrap();
            arity_method("pop", &one, &[1, 2], 1).unwrap();
            arity_method("remove", &two, &[1, 2], 1).unwrap();
            arity_method("contains", &one, &[1], 1).unwrap();
            arity_method("has", &one, &[1], 1).unwrap();
            arity_method("strip", &none, &[0], 1).unwrap();
            arity_method("trim", &none, &[0], 1).unwrap();
            // Method calls through the converted sites whose successful
            // results allocate nothing. (String strip/trim are measured
            // separately below: their result is a new owned string.)
            call_method_on_value(list, "append", &one, 1).unwrap();
            call_method_on_value(list, "push", &one, 1).unwrap();
            call_method_on_value(bytes, "append", &one, 1).unwrap();
            call_method_on_value(bytes, "push", &one, 1).unwrap();
            call_method_on_value(map, "contains", &one, 1).unwrap();
            call_method_on_value(map, "has", &one, 1).unwrap();
            call_method_on_value(map, "pop", &missing_default, 1).unwrap();
            call_method_on_value(map, "remove", &missing_default, 1).unwrap();
        }
    };

    // Warm up (any one-off lazy initialization), then measure.
    exercise(&mut list, &mut bytes, &mut map, 10);
    let before = allocations();
    exercise(&mut list, &mut bytes, &mut map, 1000);
    let allocated = allocations() - before;
    assert_eq!(allocated, 0, "valid arity checks allocated {allocated} time(s) in 1000 iterations of every converted site");

    // String strip/trim through the method layer return a new owned
    // Value::str(...): exactly one allocation per call remains -- the
    // Rc result cell (the whitespace-only receiver makes the result "",
    // whose String buffer needs no allocation). The old eager label
    // added at least a second allocation per call, so exactly one per
    // call here proves the label is gone while the inherent result
    // allocation remains.
    let before = allocations();
    for _ in 0..1000 {
        call_method_on_value(&mut text, "strip", &none, 1).unwrap();
        call_method_on_value(&mut text, "trim", &none, 1).unwrap();
    }
    assert_eq!(allocations() - before, 2000, "strip/trim allocated more than the one inherent result allocation per call");
}