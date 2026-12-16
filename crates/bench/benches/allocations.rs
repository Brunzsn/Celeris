use std::alloc::System;
use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;

use levitas_bench::{parse_program, quiet_interpreter, script_cases};
use levitas_core::ops::{apply_binary, index_slice};
use levitas_core::value::map_insert;
use levitas_core::{TransferSnapshot, Value};
use levitas_stdlib::{call_builtin, call_method_on_value, parse_json, stringify_json};
use levitas_syntax::ast::BinaryOp;
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, Stats, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

struct Row {
    benchmark: String,
    allocations: u64,
    bytes: u64,
    reallocations: u64,
    deallocations: u64,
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

fn push_report(rows: &mut Vec<Row>, name: &str, iterations: u64, stats: Stats) {
    let denom = iterations.max(1);
    rows.push(Row {
        benchmark: name.to_string(),
        allocations: stats.allocations as u64 / denom,
        bytes: stats.bytes_allocated as u64 / denom,
        reallocations: stats.reallocations as u64 / denom,
        deallocations: stats.deallocations as u64 / denom,
    });
}

fn measure<F>(rows: &mut Vec<Row>, name: &str, iterations: u64, mut op: F)
where
    F: FnMut(),
{
    for _ in 0..3 {
        op();
    }
    let region = Region::new(GLOBAL);
    for _ in 0..iterations {
        op();
    }
    let stats = region.change();
    push_report(rows, name, iterations, stats);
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
        let region = Region::new(GLOBAL);
        for interp in interpreters.iter_mut() {
            interp
                .run_parsed_source(&stmts, case.name)
                .expect("allocation benchmark script must run");
        }
        let stats = region.change();
        drop(interpreters);
        push_report(rows, &name, iterations, stats);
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
    markdown.push_str("| benchmark | allocations | bytes | reallocations | deallocations |\n");
    markdown.push_str("| --- | ---: | ---: | ---: | ---: |\n");
    for row in rows {
        writeln!(
            markdown,
            "| `{}` | {} | {} | {} | {} |",
            row.benchmark, row.allocations, row.bytes, row.reallocations, row.deallocations
        )
        .expect("format allocation row");
    }

    let mut json = String::from("[\n");
    for (index, row) in rows.iter().enumerate() {
        let comma = if index + 1 < rows.len() { "," } else { "" };
        writeln!(
            json,
            "  {{\"benchmark\": \"{}\", \"allocations\": {}, \"bytes\": {}, \"reallocations\": {}, \"deallocations\": {}}}{comma}",
            row.benchmark, row.allocations, row.bytes, row.reallocations, row.deallocations
        )
        .expect("format allocation json");
    }
    json.push_str("]\n");

    let directory = report_dir();
    fs::create_dir_all(&directory).expect("create report directory");
    fs::write(directory.join("allocations.md"), &markdown).expect("write allocations.md");
    fs::write(directory.join("allocations.json"), &json).expect("write allocations.json");

    println!();
    println!("Allocation report (per iteration, counting allocator)");
    println!();
    print!("{markdown}");
}

fn main() {
    let mut rows = Vec::new();
    core_allocations(&mut rows);
    script_allocations(&mut rows);
    write_reports(&rows);
}
