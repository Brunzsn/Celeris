//! Allocation evidence for std.fs path helpers (#103), in its own test
//! binary so the counting global allocator below only measures this
//! file's direct helper calls (module dispatch is #98, out of scope).
//!
//! Expected counts on the Rc<str> representation (#91): a fresh
//! result copied from a borrowed slice is the single Rc<str> box
//! (1); a result built as an owned String (join) is its buffer plus
//! the Rc<str> box copied from it (2). The PathBuf buffer built by
//! join is reused as that String via OsString::into_string, so join
//! is still 2 (no extra String copy, no PathBuf growth).
//! Single-argument join and whole-path basename share the caller's
//! Rc<str> by cloning the Value: 0. Empty results are Rc-only: 1.
//! Before this fix join allocated the PathBuf buffer grew by pushes,
//! plus a lossy String copy and the Rc box (4+), and every helper
//! built an intermediate owned String via to_string_lossy().into_owned().

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use levitas_core::host::{Callback, HostContext, HostError, NativeExport, NativeFn, NativeResult};
use levitas_core::Value;
use levitas_std_fs::std_fs_module;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

fn bump(ptr: *mut u8) {
    if !ptr.is_null() && COUNTING.load(Ordering::SeqCst) {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the atomic counter alongside a live result.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        bump(ptr);
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        bump(ptr);
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        bump(new_ptr);
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn allocations() -> usize {
    ALLOCS.load(Ordering::SeqCst)
}

struct MinimalCtx;

impl HostContext for MinimalCtx {
    fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
        Err(HostError::host("unused"))
    }
    fn callback(&mut self, _callee: &Value) -> Callback {
        unreachable!("path helpers do not call back into the host")
    }
    fn invoke(&mut self, _callback: &Callback, _args: &[Value]) -> NativeResult {
        Err(HostError::host("unused"))
    }
    fn interpreter_id(&self) -> u64 {
        1
    }
}

fn func(name: &str) -> NativeFn {
    let module = std_fs_module();
    for export in module.exports() {
        if let NativeExport::Function { name: export_name, func, .. } = export {
            if export_name == name {
                return *func;
            }
        }
    }
    panic!("std.fs export {name} not found")
}

fn assert_case(label: &str, func: NativeFn, args: &[Value], expected: &str, per_call: usize) {
    let mut ctx = MinimalCtx;
    let value = func(&mut ctx, args).expect(label);
    match &value {
        Value::Str(text) => assert_eq!(&**text, expected, "{label}: wrong result"),
        other => panic!("{label}: expected string, got {}", other.type_name()),
    }
    drop(value);
    const ITERATIONS: usize = 1000;
    // Warm up with counting disabled, then measure the same calls.
    for _ in 0..10 {
        let value = func(&mut ctx, args).expect(label);
        drop(value);
    }
    let before = allocations();
    COUNTING.store(true, Ordering::SeqCst);
    for _ in 0..ITERATIONS {
        let value = func(&mut ctx, args).expect(label);
        drop(value);
    }
    COUNTING.store(false, Ordering::SeqCst);
    let allocated = allocations() - before;
    println!("{label}: {allocated} allocations for {ITERATIONS} calls ({per_call} per call)");
    assert_eq!(
        allocated,
        per_call * ITERATIONS,
        "{label}: allocated {allocated} times in {ITERATIONS} calls, expected {} per call",
        per_call
    );
}

#[test]
fn path_helper_allocation_counts() {
    // Single test in this binary: no sibling test can allocate between
    // the counter snapshots.
    let join = func("join");
    let basename = func("basename");
    let dirname = func("dirname");
    let extension = func("extension");

    let joined = PathBuf::from("root")
        .join("dir")
        .join("file.txt")
        .to_string_lossy()
        .into_owned();
    assert_case(
        "join 3 args",
        join,
        &[Value::str("root"), Value::str("dir"), Value::str("file.txt")],
        &joined,
        2,
    );
    assert_case("join 1 arg (shared clone)", join, &[Value::str("solo")], "solo", 0);
    let joined_empty = PathBuf::from("a").join("").to_string_lossy().into_owned();
    assert_case(
        "join with empty segment",
        join,
        &[Value::str("a"), Value::str("")],
        &joined_empty,
        2,
    );

    assert_case("basename whole path (shared clone)", basename, &[Value::str("plain")], "plain", 0);
    assert_case(
        "basename substring",
        basename,
        &[Value::str("root/dir/file.txt")],
        "file.txt",
        1,
    );
    assert_case(
        "basename trailing slash (not whole)",
        basename,
        &[Value::str("plain/")],
        "plain",
        1,
    );
    assert_case("basename parent", basename, &[Value::str("..")], "..", 1);
    assert_case("basename curdir", basename, &[Value::str(".")], ".", 1);
    assert_case("basename root (empty)", basename, &[Value::str("/")], "", 1);

    assert_case(
        "dirname substring",
        dirname,
        &[Value::str("root/dir/file.txt")],
        "root/dir",
        1,
    );
    assert_case("dirname no dir (empty)", dirname, &[Value::str("plain")], "", 1);
    assert_case("dirname root", dirname, &[Value::str("/")], "/", 1);

    assert_case(
        "extension substring",
        extension,
        &[Value::str("root/dir/file.txt")],
        "txt",
        1,
    );
    assert_case("extension none (empty)", extension, &[Value::str("noext")], "", 1);
}
