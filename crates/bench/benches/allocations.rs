use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use levitas_bench::{parse_program, quiet_interpreter, script_cases};
use levitas_core::ops::{apply_binary, index_slice};
use levitas_core::value::map_insert;
use levitas_core::{TransferSnapshot, Value};
use levitas_stdlib::{call_builtin, call_method_on_value, parse_json, stringify_json};
use levitas_syntax::ast::BinaryOp;
use stats_alloc::{Region, Stats, StatsAlloc};

/// Counting allocator extended with a live-bytes high-water mark.
///
/// StatsAlloc reports cumulative allocation totals; this wrapper also tracks
/// the net live bytes at every point so each measured region can report its
/// peak live footprint and the bytes retained at the end (a leak signal).
struct PeakAlloc {
    stats: StatsAlloc<System>,
    live: AtomicIsize,
    peak: AtomicUsize,
}

impl PeakAlloc {
    const fn new() -> Self {
        Self {
            stats: StatsAlloc::system(),
            live: AtomicIsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    fn record_live_delta(&self, delta: isize) {
        let live = self.live.fetch_add(delta, Ordering::SeqCst) + delta;
        if delta > 0 {
            let live = live.max(0) as usize;
            let mut peak = self.peak.load(Ordering::SeqCst);
            while live > peak {
                match self.peak.compare_exchange_weak(
                    peak,
                    live,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(current) => peak = current,
                }
            }
        }
    }

    fn begin_region(&self) -> isize {
        let live = self.live.load(Ordering::SeqCst);
        self.peak.store(live.max(0) as usize, Ordering::SeqCst);
        live
    }

    fn end_region(&self, start_live: isize) -> MemoryShape {
        let end_live = self.live.load(Ordering::SeqCst);
        let peak_live = self.peak.load(Ordering::SeqCst) as isize;
        MemoryShape {
            peak_bytes: (peak_live - start_live).max(0) as u64,
            retained_bytes: (end_live - start_live) as i64,
        }
    }
}

// SAFETY: every method delegates to the inner StatsAlloc<System> with the
// same layout/pointer arguments and only updates atomic counters alongside.
unsafe impl GlobalAlloc for PeakAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.stats.alloc(layout) };
        if !ptr.is_null() {
            self.record_live_delta(layout.size() as isize);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.stats.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.record_live_delta(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.stats.dealloc(ptr, layout) };
        self.record_live_delta(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { self.stats.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            self.record_live_delta(new_size as isize - layout.size() as isize);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: PeakAlloc = PeakAlloc::new();

struct Row {
    benchmark: String,
    allocations: u64,
    bytes: u64,
    reallocations: u64,
    deallocations: u64,
    /// High-water mark of live bytes above the region baseline (whole region).
    peak_bytes: u64,
    /// Net live-byte change across the region (whole region; negative = freed).
    retained_bytes: i64,
}

struct MemoryShape {
    peak_bytes: u64,
    retained_bytes: i64,
}

fn report_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("CRITERION_HOME") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("CARGO_TARGET_DIR") {
        return PathBuf::from(path).join("criterion");
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("criterion")
}

fn push_report(
    rows: &mut Vec<Row>,
    name: &str,
    iterations: u64,
    stats: Stats,
    shape: MemoryShape,
) {
    let denom = iterations.max(1);
    rows.push(Row {
        benchmark: name.to_string(),
        allocations: stats.allocations as u64 / denom,
        bytes: stats.bytes_allocated as u64 / denom,
        reallocations: stats.reallocations as u64 / denom,
        deallocations: stats.deallocations as u64 / denom,
        peak_bytes: shape.peak_bytes,
        retained_bytes: shape.retained_bytes,
    });
}

fn measure<F>(rows: &mut Vec<Row>, name: &str, iterations: u64, mut op: F)
where
    F: FnMut(),
{
    for _ in 0..3 {
        op();
    }
    let start_live = GLOBAL.begin_region();
    let region = Region::new(&GLOBAL.stats);
    for _ in 0..iterations {
        op();
    }
    let stats = region.change();
    let shape = GLOBAL.end_region(start_live);
    push_report(rows, name, iterations, stats, shape);
}

fn script_allocations(rows: &mut Vec<Row>) {
    let iterations = 3u64;
    for case in script_cases().into_iter().filter(|case| case.allocations) {
        let stmts = parse_program(case.source);
        let name = format!("{}/{}", case.group, case.name);
        {
            let mut interp = quiet_interpreter(case.root);
            interp
                .run_parsed_source(&stmts, case.name)
                .expect("allocation benchmark script must run");
        }
        let mut interpreters: Vec<_> = (0..iterations)
            .map(|_| quiet_interpreter(case.root))
            .collect();
        let start_live = GLOBAL.begin_region();
        let region = Region::new(&GLOBAL.stats);
        for interp in interpreters.iter_mut() {
            interp
                .run_parsed_source(&stmts, case.name)
                .expect("allocation benchmark script must run");
        }
        let stats = region.change();
        let shape = GLOBAL.end_region(start_live);
        drop(interpreters);
        push_report(rows, &name, iterations, stats, shape);
    }
}

fn core_allocations(rows: &mut Vec<Row>) {
    let list_a = Value::list((0..16).map(Value::int).collect());
    let list_b = Value::list((16..32).map(Value::int).collect());
    let bytes_a = Value::bytes((0u8..32).collect());
    let bytes_b = Value::bytes((32u8..64).collect());
    let str_a = Value::str("the quick brown fox");
    let str_b = Value::str(" jumps over the lazy dog");

    measure(rows, "core/clone_list_16", 1000, || {
        let _ = black_box(list_a.clone());
    });
    let map_16 = Value::map((0..16).map(|i| (Value::int(i), Value::int(i))).collect()).unwrap();
    measure(rows, "core/clone_map_16", 1000, || {
        let _ = black_box(map_16.clone());
    });
    measure(rows, "core/string_concat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Add, &str_a, &str_b, 1).unwrap());
    });
    measure(rows, "core/list_concat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Add, &list_a, &list_b, 1).unwrap());
    });
    measure(rows, "core/bytes_concat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Add, &bytes_a, &bytes_b, 1).unwrap());
    });
    measure(rows, "core/string_repeat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Mul, &str_a, &Value::int(8), 1).unwrap());
    });
    measure(rows, "core/list_repeat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Mul, &list_a, &Value::int(8), 1).unwrap());
    });
    measure(rows, "core/bytes_repeat", 1000, || {
        let _ = black_box(apply_binary(BinaryOp::Mul, &bytes_a, &Value::int(8), 1).unwrap());
    });
    measure(rows, "core/map_build_16", 500, || {
        let _ = black_box(
            Value::map((0..16).map(|i| (Value::int(i), Value::int(i * 2))).collect()).unwrap(),
        );
    });
    measure(rows, "core/map_insert_256", 100, || {
        let mut pairs = Vec::<(Value, Value)>::new();
        for i in 0..256 {
            map_insert(&mut pairs, Value::int(i), Value::int(i));
        }
        let _ = black_box(pairs);
    });
    let slice_start = Value::int(2);
    let slice_stop = Value::int(24);
    let slice_step = Value::int(2);
    measure(rows, "core/list_slice", 1000, || {
        let _ = black_box(
            index_slice(&list_a, Some(&slice_start), Some(&slice_stop), Some(&slice_step), 1)
                .unwrap(),
        );
    });
    let range_args = [Value::int(512)];
    measure(rows, "core/builtin_range_512", 100, || {
        let _ = black_box(call_builtin("range", &range_args, 1, &[]).unwrap());
    });
    let mut string_recv = Value::str("the quick brown fox jumps over the lazy dog");
    measure(rows, "core/method_string_split_ws", 1000, || {
        let _ = black_box(call_method_on_value(&mut string_recv, "split", &[], 1).unwrap());
    });
    let mut bytes_recv = Value::bytes((0u8..32).collect());
    measure(rows, "core/method_bytes_hex", 1000, || {
        let _ = black_box(call_method_on_value(&mut bytes_recv, "hex", &[], 1).unwrap());
    });
    let small_json = r#"{"a": 1, "b": [true, false, null], "c": "text"}"#;
    measure(rows, "core/json_parse_small", 1000, || {
        let _ = black_box(parse_json(small_json).unwrap());
    });
    let json_value = parse_json(small_json).unwrap();
    measure(rows, "core/json_stringify_small", 1000, || {
        let _ = black_box(stringify_json(&json_value).unwrap());
    });
    let task = Value::task(1);
    measure(rows, "core/clone_task", 1000, || {
        let _ = black_box(task.clone());
    });
    let channel = Value::channel_with_capacity(1, 4);
    measure(rows, "core/clone_channel", 1000, || {
        let _ = black_box(channel.clone());
    });
    let transfer_flat = Value::list((0..32).map(Value::int).collect());
    measure(rows, "core/transfer_snapshot_list_32", 1000, || {
        let _ = black_box(TransferSnapshot::from_value(&transfer_flat).unwrap());
    });
    let transfer_flat_snapshot = TransferSnapshot::from_value(&transfer_flat).unwrap();
    measure(rows, "core/transfer_materialize_list_32", 1000, || {
        let _ = black_box(transfer_flat_snapshot.materialize_default().unwrap());
    });
    let transfer_nested = Value::list(
        (0..8)
            .map(|i| {
                Value::map(vec![
                    (Value::str("id"), Value::int(i)),
                    (
                        Value::str("values"),
                        Value::list(vec![Value::int(i), Value::int(i + 1)]),
                    ),
                ])
                .unwrap()
            })
            .collect(),
    );
    measure(rows, "core/transfer_snapshot_nested_8", 500, || {
        let _ = black_box(TransferSnapshot::from_value(&transfer_nested).unwrap());
    });
    let transfer_nested_snapshot = TransferSnapshot::from_value(&transfer_nested).unwrap();
    measure(rows, "core/transfer_materialize_nested_8", 500, || {
        let _ = black_box(transfer_nested_snapshot.materialize_default().unwrap());
    });
}

fn write_reports(rows: &[Row]) {
    let mut markdown = String::new();
    markdown.push_str(
        "| benchmark | allocations | bytes | reallocations | deallocations | peak live | retained |\n",
    );
    markdown.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for row in rows {
        writeln!(
            markdown,
            "| `{}` | {} | {} | {} | {} | {} | {} |",
            row.benchmark,
            row.allocations,
            row.bytes,
            row.reallocations,
            row.deallocations,
            row.peak_bytes,
            row.retained_bytes
        )
        .expect("format allocation row");
    }

    let mut json = String::from("[\n");
    for (index, row) in rows.iter().enumerate() {
        let comma = if index + 1 < rows.len() { "," } else { "" };
        writeln!(
            json,
            "  {{\"benchmark\": \"{}\", \"allocations\": {}, \"bytes\": {}, \"reallocations\": {}, \"deallocations\": {}, \"peak_bytes\": {}, \"retained_bytes\": {}}}{comma}",
            row.benchmark,
            row.allocations,
            row.bytes,
            row.reallocations,
            row.deallocations,
            row.peak_bytes,
            row.retained_bytes
        )
        .expect("format allocation json");
    }
    json.push_str("]\n");

    let directory = report_dir();
    fs::create_dir_all(&directory).expect("create report directory");
    fs::write(directory.join("allocations.md"), &markdown).expect("write allocations.md");
    fs::write(directory.join("allocations.json"), &json).expect("write allocations.json");

    println!();
    println!(
        "Allocation report (counts per iteration, peak live/retained bytes per measured region, counting allocator)"
    );
    println!();
    print!("{markdown}");
}

fn main() {
    let mut rows = Vec::new();
    core_allocations(&mut rows);
    script_allocations(&mut rows);
    write_reports(&rows);
}
