//! #89 allocation evidence for borrowed type names and the type()
//! builtin, in its own test binary so the counting global allocator
//! below only measures this file's calls.
//!
//! A static type(v) result used to allocate twice per call (the owned
//! type_name String and the Rc<String> box wrapping it). With the
//! interned static labels a warmed type(v) allocates nothing; a
//! dynamic record/enum name allocates exactly the result (the single
//! Rc<str> box from the borrowed name slice = 1, #91; formerly its
//! String buffer plus the Rc<String> box = 2).
//! This binary contains exactly one test, so no sibling test can
//! allocate between the counter snapshots.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::rc::Rc;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::host::HostType;
use levitas_core::value::{
    EnumTypeVal, EnumVal, EnumVariantVal, ModuleVal, RecordTypeVal, RecordVal, Value,
};
use levitas_stdlib::call_builtin;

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

fn reset() {
    GLOBAL.allocations.store(0, Ordering::SeqCst);
}

#[test]
fn type_builtin_allocations_static_interned_dynamic_result_only() {
    let record_type = Rc::new(RecordTypeVal::new("Point", vec!["x".to_string()]));
    let enum_type = Rc::new(EnumTypeVal::new(
        "Color",
        vec![EnumVariantVal::new("Red", vec![])],
    ));
    let static_values: Vec<(Value, &str)> = vec![
        (Value::None, "none"),
        (Value::Bool(true), "bool"),
        (Value::int(1), "number"),
        (Value::float(1.5), "number"),
        (Value::str("x"), "string"),
        (Value::bytes(vec![1, 2]), "bytes"),
        (Value::list(vec![]), "list"),
        (Value::map(vec![]).unwrap(), "map"),
        (Value::BuiltinRef("print"), "function"),
        (Value::Builtin("print".to_string()), "function"),
        (HostType::<i64>::new("thing").wrap(7).expect("host value"), "host"),
        (Value::cell(Value::int(1)), "cell"),
        (Value::task(1), "task"),
        (Value::channel(1), "channel"),
        (
            Value::Module(Rc::new(ModuleVal {
                id: 0,
                display: "m".to_string(),
                identity: "file:m".to_string(),
                interpreter_id: 0,
            })),
            "module",
        ),
        (Value::error("kind", "msg"), "error"),
        (Value::EnumType(enum_type.clone()), "type"),
        (Value::RecordType(record_type.clone()), "type"),
    ];
    let dynamic_values: Vec<(Value, &str)> = vec![
        (
            Value::Record(Rc::new(RecordVal {
                typ: record_type,
                fields: vec![Value::int(1)],
            })),
            "Point",
        ),
        (
            Value::EnumValue(Rc::new(EnumVal::new(enum_type, "Red", vec![]))),
            "Color",
        ),
    ];

    // Exact strings through the builtin for every value above, before
    // any measurement (these assertions allocate freely).
    for (value, expected) in static_values.iter().chain(dynamic_values.iter()) {
        assert_eq!(value.type_name(), *expected);
        assert_eq!(
            call_builtin("type", slice::from_ref(value), 1, &[]).unwrap(),
            Value::str(*expected)
        );
    }

    // Warm up every label (static cache inserts) and the dynamic path
    // once, so lazy initialization is excluded from the measurements.
    for (value, _) in static_values.iter().chain(dynamic_values.iter()) {
        black_box(call_builtin("type", slice::from_ref(value), 1, &[]).unwrap());
        black_box(value.type_name());
    }

    // Sanity: the counter really counts -- a fresh Value::Str is the
    // single Rc<str> allocation (1 allocation, #91). The zero and
    // exact deltas below are therefore not vacuous.
    reset();
    black_box(Value::str("probe"));
    assert_eq!(allocations(), 1);

    // Borrowed type_name() itself allocates nothing, static or dynamic.
    reset();
    for _ in 0..1000 {
        for (value, _) in static_values.iter().chain(dynamic_values.iter()) {
            black_box(value.type_name());
        }
    }
    assert_eq!(allocations(), 0, "borrowed type_name allocated");

    // Warmed type() on every static-label variety: 0 allocations per
    // call (the interned Rc<str> clone is a refcount bump). Before
    // #89 this was 2 per call.
    reset();
    for _ in 0..1000 {
        for (value, _) in &static_values {
            black_box(call_builtin("type", slice::from_ref(value), 1, &[]).unwrap());
        }
    }
    assert_eq!(allocations(), 0, "static type() allocated after warmup");

    // type() on dynamic record/enum names: exactly the result's 1
    // allocation per call (the single Rc<str> box from the borrowed
    // name slice, #91), with no temporary type-name String and no
    // caching of unbounded names.
    // 1000 iterations x 2 dynamic values x 1 allocation = 2000.
    reset();
    for _ in 0..1000 {
        for (value, _) in &dynamic_values {
            black_box(call_builtin("type", slice::from_ref(value), 1, &[]).unwrap());
        }
    }
    assert_eq!(
        allocations(),
        2000,
        "dynamic type() must allocate only the result (1 per call)"
    );
}