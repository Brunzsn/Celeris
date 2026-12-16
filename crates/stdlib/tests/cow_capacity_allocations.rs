// #96 allocation evidence, in its own test binary so the counting
// global allocator below only measures this file's calls.
//
// COW mutation of a shared list/map/bytes clones the inner Vec once
// (one fresh buffer allocation) plus the new Rc box (one allocation)
// = 2 fresh allocations. Before #96 the clone had capacity exactly
// len, so the immediately following push/insert reallocated to
// double capacity: 2 fresh allocations PLUS 1 reallocation, and the
// reallocating copy moved every element a second time. After #96
// the clone carries spare capacity (clamp(len/2, 1, 64), at least
// any caller-requested reserve), so the following growth fits and
// performs zero reallocations. A uniquely owned receiver clones
// nothing: zero allocations (and zero reallocations here because
// the fixture is built with spare capacity).
//
// The cell loop mirrors lang_cell/container_state's shape
// (get -> append -> set): the full clone per iteration is inherent
// to value semantics and remains (2 allocations/iteration), but the
// per-iteration realloc is gone.
//
// This binary contains exactly one test, so no sibling test can
// allocate between the counter snapshots.

use std::alloc::{GlobalAlloc, Layout, System};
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
// prove the spare-capacity clones never immediately regrow.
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

fn ints(range: std::ops::Range<i64>) -> Vec<Value> {
    range.map(Value::int).collect()
}

fn list64() -> Value {
    Value::list(ints(0..64))
}

fn map64() -> Value {
    Value::map(ints(0..64).into_iter().map(|v| {
        let n = match &v { Value::Number(levitas_core::value::Number::Int(i)) => *i, _ => unreachable!() };
        (v, Value::int(n * 10))
    }).collect()).unwrap()
}

#[test]
fn cow_spare_capacity_allocation_counts() {
    // Fixtures are all built before any measured region; shared
    // receivers are fresh clones of a kept-alive base so the COW
    // clone must happen. Integer/byte elements clone without
    // allocating, so counted allocations are the COW buffer, the
    // Rc box, and any regrowth realloc.
    //
    // Warm up every exercised shape once so any one-off lazy
    // initialization lands outside the measured windows.
    {
        let base = list64();
        let mut xs = base.clone();
        call_method_on_value(&mut xs, "append", &[Value::int(999)], 1).unwrap();
        let base_map = map64();
        let mut m = base_map.clone();
        call_method_on_value(&mut m, "set", &[Value::int(999), Value::int(1)], 1).unwrap();
        let b = Value::bytes((0..64u8).collect());
        let base_b = b.clone();
        let mut b2 = base_b.clone();
        call_method_on_value(&mut b2, "append", &[Value::int(200)], 1).unwrap();
        std::hint::black_box((xs, m, b, b2));
    }

    // Shared list append (cow_append pattern): clone buffer + Rc
    // box = 2 allocations, 0 reallocations. Spare policy for len 64
    // is 32 slots, so the retained capacity is 96 at length 65.
    {
        let base = list64();
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "append", &[Value::int(999)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared append must clone once with spare capacity and never realloc");
        let items = xs.list_items().unwrap();
        assert_eq!(items.len(), 65);
        assert_eq!(items.capacity(), 96, "len 64 shared clone carries clamp(64/2, 1, 64) = 32 spare slots");
        assert_eq!(*items.last().unwrap(), Value::int(999));
        assert_eq!(base, Value::list(ints(0..64)), "alias base must be untouched");
    }

    // Shared map set of a new key (cow_set pattern): same counts.
    {
        let base = map64();
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "set", &[Value::int(999), Value::int(1)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared map set-new-key must clone once with spare capacity");
        let pairs = xs.map_pairs().unwrap();
        assert_eq!(pairs.len(), 65);
        assert_eq!(pairs.capacity(), 96);
        assert_eq!(pairs.last().unwrap().0, Value::int(999));
        assert_eq!(base.map_pairs().unwrap().len(), 64, "alias base map must be untouched");
    }

    // Shared bytes append: same counts, 1-byte elements.
    {
        let base = Value::bytes((0..64u8).collect());
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "append", &[Value::int(200)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared bytes append must clone once with spare capacity");
        let data = xs.bytes_items().unwrap();
        assert_eq!(data.len(), 65);
        assert_eq!(data.capacity(), 96);
        assert_eq!(data.last().unwrap(), &200);
        assert_eq!(base.bytes_items().unwrap().len(), 64, "alias base bytes must be untouched");
    }

    // Unique receiver: no COW clone at all. The fixture has spare
    // capacity (128 for 64 elements), so the push also needs no
    // realloc, and the buffer address is unchanged.
    {
        let mut buf: Vec<Value> = Vec::with_capacity(128);
        buf.extend(ints(0..64));
        assert_eq!(buf.capacity(), 128);
        let mut xs = Value::list(buf);
        let ptr_before = xs.list_items().unwrap().as_ptr();
        let before = counts();
        call_method_on_value(&mut xs, "append", &[Value::int(999)], 1).unwrap();
        assert_eq!(delta(before), (0, 0), "unique append must not clone or realloc");
        assert_eq!(xs.list_items().unwrap().as_ptr(), ptr_before, "unique append must reuse the same buffer");
        assert_eq!(xs.list_items().unwrap().len(), 65);
    }

    // Shared pop / remove / map-set-existing: the COW clone still
    // happens (buffer + Rc box = 2, spare capacity included) even
    // though no growth follows; contents and the alias are exact.
    {
        let base = list64();
        let mut xs = base.clone();
        let before = counts();
        let popped = call_method_on_value(&mut xs, "pop", &[], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared pop must clone once, no realloc");
        assert_eq!(popped, Value::int(63));
        assert_eq!(xs.list_items().unwrap().len(), 63);
        assert_eq!(base, Value::list(ints(0..64)));
    }
    {
        let base = list64();
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "remove", &[Value::int(0)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared remove must clone once, no realloc");
        let items = xs.list_items().unwrap();
        assert_eq!(items.len(), 63);
        assert_eq!(items[0], Value::int(1));
        assert_eq!(base, Value::list(ints(0..64)));
    }
    {
        let base = map64();
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "set", &[Value::int(5), Value::int(555)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared set-existing must clone once, no realloc");
        let pairs = xs.map_pairs().unwrap();
        assert_eq!(pairs.len(), 64, "replacing an existing key adds no entry");
        assert_eq!(pairs.capacity(), 96, "the COW clone still carries the policy spare");
        assert_eq!(pairs[5].1, Value::int(555));
        assert_eq!(base.map_pairs().unwrap()[5].1, Value::int(50), "alias value must be untouched");
    }

    // Shared insert at the front: reserve(1) growth fits the spare.
    {
        let base = list64();
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "insert", &[Value::int(0), Value::int(999)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared insert must clone once with spare capacity");
        assert_eq!(xs.list_items().unwrap()[0], Value::int(999));
        assert_eq!(xs.list_items().unwrap().len(), 65);
        assert_eq!(base, Value::list(ints(0..64)));
    }

    // Extend with an empty source on a shared list: clone only.
    {
        let base = list64();
        let mut xs = base.clone();
        let empty = Value::list(vec![]);
        let before = counts();
        call_method_on_value(&mut xs, "extend", &[empty.clone()], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "extend-empty on shared must clone once, no realloc");
        assert_eq!(xs, Value::list(ints(0..64)));
        assert_eq!(base, Value::list(ints(0..64)));
    }

    // Extend by 100 on a shared 64-list: the reserve guarantees the
    // whole extend fits the cloned buffer (capacity 64 + 100 = 164),
    // where the bare policy spare (32) would realloc mid-extend.
    {
        let base = list64();
        let mut xs = base.clone();
        let extra = Value::list(ints(100..200));
        let before = counts();
        call_method_on_value(&mut xs, "extend", &[extra.clone()], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "shared extend must reserve the full source length");
        let items = xs.list_items().unwrap();
        assert_eq!(items.len(), 164);
        assert_eq!(items.capacity(), 164);
        assert_eq!(*items.last().unwrap(), Value::int(199));
        assert_eq!(base, Value::list(ints(0..64)));
    }

    // Empty shared list via the append method: reserve(1) asks for
    // one slot, so the clone allocates its buffer (2 allocations,
    // 0 reallocations) instead of growing from exact-empty.
    {
        let base = Value::list(vec![]);
        let mut xs = base.clone();
        let before = counts();
        call_method_on_value(&mut xs, "append", &[Value::int(7)], 1).unwrap();
        assert_eq!(delta(before), (2, 0), "append to shared empty must fit its reserve");
        assert_eq!(xs.list_items().unwrap().capacity(), 1);
        assert_eq!(xs, Value::list(vec![Value::int(7)]));
        assert_eq!(base, Value::list(vec![]));
    }

    // The default make_list_mut on a shared EMPTY list keeps the
    // documented exact clone (no buffer allocation, capacity 0);
    // a direct push then grows by Vec's normal policy (1 realloc).
    {
        let base = Value::list(vec![]);
        let mut xs = base.clone();
        let before = counts();
        xs.make_list_mut().unwrap().push(Value::int(7));
        // Rc box + the push's first (fresh, counted-as-alloc) buffer;
        // an exact clone allocated no buffer, and growth from empty
        // has no old buffer to realloc.
        assert_eq!(delta(before), (2, 0), "empty default clone allocates no buffer; only Rc box + push buffer");
        assert_eq!(xs, Value::list(vec![Value::int(7)]));
        assert_eq!(base, Value::list(vec![]));
    }

    // container_state shape: cell get -> append -> set, 50 rounds.
    // The full-list clone per iteration is inherent (2 allocations:
    // buffer + Rc box), but no iteration reallocates now. Only the
    // realloc count and exact final contents are asserted; the
    // allocation total is the inherent 2/iteration, not linear
    // growth toward a persistent-container design.
    {
        let cell_val = Value::cell(Value::list(ints(0..3)));
        let cell = match &cell_val { Value::Cell(c) => c, _ => unreachable!() };
        let before = counts();
        for i in 0..50i64 {
            let mut xs = cell.get();
            xs.make_list_mut_reserve(1).unwrap().push(Value::int(100 + i));
            cell.set(xs);
        }
        let (allocs, reallocs) = delta(before);
        assert_eq!(reallocs, 0, "no cell-loop iteration may realloc after its COW clone");
        assert_eq!(allocs, 100, "each iteration still clones buffer + Rc box (inherent O(n) copy)");
        let mut expected = ints(0..3);
        expected.extend(ints(100..150));
        assert_eq!(cell.get(), Value::list(expected));
    }

    // Failed mutating calls leave receiver and alias contents
    // unchanged (arity and key validation run before any clone;
    // pop-on-empty errors without changing either list).
    {
        let base = list64();
        let mut xs = base.clone();
        assert!(call_method_on_value(&mut xs, "append", &[], 1).is_err());
        assert_eq!(xs, base);
        let mut empty = Value::list(vec![]);
        assert!(call_method_on_value(&mut empty, "pop", &[], 1).is_err());
        assert_eq!(empty, Value::list(vec![]));
        let base_map = map64();
        let mut m = base_map.clone();
        assert!(call_method_on_value(&mut m, "set", &[Value::float(f64::NAN), Value::int(1)], 1).is_err());
        assert_eq!(m, base_map);
    }
}
