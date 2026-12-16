//! Allocation-counting evidence for direct-write formatting (#90).
//!
//! This integration-test binary contains a single test and installs its
//! own counting global allocator, so the deltas below are isolated to
//! this file's calls: no sibling test in this binary allocates between
//! snapshots. It proves:
//!
//! - `string(number)`/`string(list)` allocate exactly the result buffer
//!   plus the `Rc<String>` box (2 per call): the former `format_number`
//!   String, `format!` String and container `repr()` temporaries are gone;
//! - `string(str)` allocates nothing (the input Rc is cloned);
//! - `print(a, b)` allocates exactly one output buffer per call.
//!
//! Before the fix `string(1234567)` allocated 3 times per call
//! (format_number + format! + Rc box) and `print` allocated one String
//! per argument plus a join buffer.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::host::ScriptStdio;
use levitas_core::Value;
use levitas_stdlib::call_builtin_with_stdio;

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

struct SinkStdio;

impl ScriptStdio for SinkStdio {
    fn read_line(&mut self, _buf: &mut String) -> Result<usize, std::io::Error> { Ok(0) }
    fn write(&mut self, _text: &str) -> Result<(), std::io::Error> { Ok(()) }
    fn flush(&mut self) -> Result<(), std::io::Error> { Ok(()) }
}

#[test]
fn string_and_print_direct_writes_allocate_result_only() {
    let mut stdio = SinkStdio;
    // Every receiver/argument is built before the measured regions.
    let text = Value::str("hello");
    let number = Value::int(1234567);
    let float = Value::float(1.5);
    let list = Value::list(vec![Value::int(1), Value::str("a"), Value::Bool(true), Value::float(1.5)]);

    let exercise = |stdio: &mut SinkStdio, iterations: usize| {
        for _ in 0..iterations {
            black_box(call_builtin_with_stdio("string", &[number.clone()], 1, &[], stdio).unwrap());
            black_box(call_builtin_with_stdio("string", &[float.clone()], 1, &[], stdio).unwrap());
            black_box(call_builtin_with_stdio("string", &[text.clone()], 1, &[], stdio).unwrap());
            black_box(call_builtin_with_stdio("string", &[list.clone()], 1, &[], stdio).unwrap());
            black_box(call_builtin_with_stdio("print", &[number.clone(), text.clone()], 1, &[], stdio).unwrap());
        }
    };

    // Warm up (one-off lazy state), then measure each path separately.
    exercise(&mut stdio, 10);

    // string(number): result String buffer + Rc<String> box = 2/call.
    // No format_number or format! temporary survives.
    let before = allocations();
    for _ in 0..1000 {
        black_box(call_builtin_with_stdio("string", &[number.clone()], 1, &[], &mut stdio).unwrap());
    }
    assert_eq!(allocations() - before, 2000, "string(int) must allocate only buffer+Rc per call");

    let before = allocations();
    for _ in 0..1000 {
        black_box(call_builtin_with_stdio("string", &[float.clone()], 1, &[], &mut stdio).unwrap());
    }
    assert_eq!(allocations() - before, 2000, "string(float) must allocate only buffer+Rc per call");

    // string(str): the input Rc is cloned -- zero allocations.
    let before = allocations();
    for _ in 0..1000 {
        black_box(call_builtin_with_stdio("string", &[text.clone()], 1, &[], &mut stdio).unwrap());
    }
    assert_eq!(allocations() - before, 0, "string(str) must allocate nothing");

    // string(list): Display reuses the single-pass repr writer into the
    // one result buffer -- buffer + Rc box = 2/call, no repr temp.
    let before = allocations();
    for _ in 0..1000 {
        black_box(call_builtin_with_stdio("string", &[list.clone()], 1, &[], &mut stdio).unwrap());
    }
    assert_eq!(allocations() - before, 2000, "string(list) must allocate only buffer+Rc per call");

    // print(number, str): one output buffer per call, no per-arg Strings,
    // no join buffer; the None result allocates nothing.
    let before = allocations();
    for _ in 0..1000 {
        black_box(call_builtin_with_stdio("print", &[number.clone(), text.clone()], 1, &[], &mut stdio).unwrap());
    }
    assert_eq!(allocations() - before, 1000, "print must allocate exactly one output buffer per call");
}
