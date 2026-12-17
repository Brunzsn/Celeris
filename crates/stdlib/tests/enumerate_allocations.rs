//! Allocation-counting evidence for `enumerate` (#93), in its own test
//! binary so the counting global allocator below only measures this
//! file's calls. This binary contains exactly one test, so no sibling
//! test can allocate between the counter snapshots.
//!
//! Before the fix, every `enumerate` call first materialized an
//! intermediate `Vec<Value>` of items: for a list source that was a
//! clone of the whole source Vec (1 buffer allocation plus n copied
//! `Value`s), for other kinds a collected Vec of converted elements.
//! Strings additionally built a temporary `char.to_string()` per char.
//! After the fix the source is iterated directly into a pre-sized
//! outer Vec, so the only remaining allocations are inherent to the
//! returned representation:
//!
//! - outer result list: Vec buffer (1) + `Rc<Vec>` box (1) = 2
//!   (0-sized outer Vec for empty inputs needs no buffer: 1 total);
//! - each pair list: Vec buffer (1) + `Rc<Vec>` box (1) = 2 per pair;
//! - each string char value: since #146, ASCII chars clone the
//!   bounded thread-local cached Rc<StrVal> payload (0 allocations
//!   after warm-up; the warm-up below builds the 128-entry cache on
//!   this test's thread), while non-ASCII chars still allocate
//!   their single `Rc<StrVal>` inline box (1 per char, copied directly from
//!   the char, #91). There is no separate temporary char String
//!   and no intermediate items Vec in either case.
//!
//! Expected counts per call are therefore `2 + 2n` for list/bytes/map
//! with n elements and for a warmed all-ASCII string with n chars
//! (pair Vec/Rc 2, char payload cached), plus 1 per non-ASCII char
//! in a mixed string. Before #146 a string cost `2 + 3n` (char box
//! 1 + pair Vec/Rc 2); before #93 every kind also paid the
//! intermediate Vec. The old mechanism added exactly 1 more
//! allocation per call in every case (the intermediate/source-clone
//! Vec buffer): 67 for a 32-element list/bytes, 35 for a 16-entry
//! map, 43 for a 10-char string (pre-#91 string shape, since removed:
//! char String buffer + Rc<String> box was 2 per char).

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_stdlib::call_builtin;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

// SAFETY: every method delegates to System with the same layout/pointer
// arguments and only updates the counter alongside a non-null result.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
        }
        ptr
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn allocations() -> usize {
    ALLOCATIONS.load(Ordering::SeqCst)
}

/// Allocations charged to exactly one `enumerate(arg)` call. `arg` is
/// built by the caller before measurement, so only the call itself is
/// counted. The result is inspected and dropped outside the delta.
fn enumerate_allocations(label: &str, arg: &Value) -> usize {
    let before = allocations();
    let result = call_builtin("enumerate", &[arg.clone()], 1, &[]).expect("enumerate");
    let allocated = allocations() - before;
    black_box(&result);
    println!("{label}: {allocated} allocations in one enumerate call; result {}", result.repr());
    allocated
}

#[test]
fn enumerate_allocates_only_the_returned_pair_lists() {
    // Sources are all built before any measurement.
    let list32 = Value::list((0..32).map(Value::int).collect());
    let bytes32 = Value::bytes(b"abcdefghijklmnopqrstuvwxyz012345".to_vec());
    let map16 = Value::map((0..16).map(|i| (Value::int(i), Value::int(i))).collect()).expect("map");
    let string10 = Value::str("abcdefghij");
    let string_multibyte = Value::str("a\u{e9}\u{20ac}\u{1f600}b"); // 5 chars
    let empty_list = Value::list(vec![]);
    let empty_string = Value::str("");
    let empty_bytes = Value::bytes(vec![]);
    let empty_map = Value::map(vec![]).expect("empty map");

    // Warm up every measured path so any one-time lazy state is
    // established before the counter snapshots below.
    for arg in [&list32, &bytes32, &map16, &string10, &string_multibyte, &empty_list, &empty_string, &empty_bytes, &empty_map] {
        black_box(call_builtin("enumerate", &[arg.clone()], 1, &[]).expect("enumerate"));
    }

    // Sanity: the counter really counts -- one pair list on its own is
    // a Vec buffer plus an Rc box (2 allocations). The exact deltas
    // below are therefore not vacuous, and 2 is the inherent per-pair
    // cost every expectation below is built from. (The temporary is
    // dropped after its count is taken; deallocations are not counted.)
    let before = allocations();
    black_box(Value::list(vec![Value::int(0), Value::int(1)]));
    assert_eq!(allocations() - before, 2, "one pair list must be buffer + Rc box");

    // List: 32 elements. Outer (buffer + Rc) 2 + 32 pairs x 2 = 66.
    // The old code also cloned the source Vec into an intermediate:
    // +1 buffer allocation (and 32 x Value copies). No element here is
    // a reference type, so the per-element Value clones into the pairs
    // allocate nothing.
    assert_eq!(enumerate_allocations("list32", &list32), 66);

    // Bytes: 32 elements, same shape: 2 + 32 x 2 = 66 (old: +1
    // intermediate Vec of ints = 67).
    assert_eq!(enumerate_allocations("bytes32", &bytes32), 66);

    // Map: 16 entries, keys only: 2 + 16 x 2 = 34 (old: +1 intermediate
    // key Vec = 35). Keys here are ints, so cloning a key allocates
    // nothing.
    assert_eq!(enumerate_allocations("map16", &map16), 34);

    // String: 10 ASCII chars, all warmed into the #146 cache by the
    // warm-up call above (this test's single thread). Outer 2 + per
    // char (pair Vec buffer + pair Rc box) 2 x 10 = 22, with zero
    // per-char Rc<StrVal> allocations. Before #146 each char also paid
    // its Rc<StrVal> box: 32 (#91 shape); before #91 the total was 42.
    assert_eq!(enumerate_allocations("string10", &string10), 22);

    // Multibyte string: 5 Unicode scalar chars -- 'a' and 'b' are
    // cached ASCII (0 char allocations) and the 2-, 3- and 4-byte
    // scalars still pay their one inline Rc<StrVal> box each: counted per
    // char, not per byte, 2 (outer) + 2 x 5 (pairs) + 3 (non-ASCII
    // char boxes) = 15. Before #146 this was 17.
    assert_eq!(enumerate_allocations("string_multibyte_5chars", &string_multibyte), 15);

    // Empty inputs: a zero-capacity outer Vec allocates no buffer, so
    // only the outer Rc box remains: exactly 1 per kind, and no pairs.
    assert_eq!(enumerate_allocations("empty_list", &empty_list), 1);
    assert_eq!(enumerate_allocations("empty_string", &empty_string), 1);
    assert_eq!(enumerate_allocations("empty_bytes", &empty_bytes), 1);
    assert_eq!(enumerate_allocations("empty_map", &empty_map), 1);
}