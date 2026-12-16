use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use levitas_analysis::{analyze, collect_bindings};
use levitas_bench::{frontend_sources, parse_program, quiet_interpreter, script_cases};
use levitas_core::ops::{
    apply_binary, apply_unary, compare_values, index_slice, index_value, to_byte, to_i64,
};
use levitas_core::value::{
    contains_nan, map_get, map_insert, numbers_cmp, numbers_eq, EnumTypeVal, EnumVal,
    EnumVariantVal, RecordTypeVal, RecordVal,
};
use levitas_core::{Number, TransferSnapshot, Value};
use levitas_executor::vm::compiler::{compile_program, ModuleContext, RootOptions};
use levitas_stdlib::{call_builtin, call_method_on_value, is_builtin, parse_json, stringify_json};
use levitas_syntax::ast::{BinaryOp, UnaryOp};
use levitas_syntax::{lexer, parse_source, parse_tool, parser};
use std::collections::HashMap;
use std::hint::black_box;
use std::rc::Rc;
use std::time::Duration;

fn criterion_config() -> Criterion {
    Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(250))
        .measurement_time(Duration::from_millis(750))
        .without_plots()
}

fn module_context_for(stmts: &[levitas_syntax::ast::Stmt]) -> ModuleContext {
    let mut globals = HashMap::new();
    for (index, name) in collect_bindings(stmts).into_iter().enumerate() {
        if let Ok(slot) = u16::try_from(index) {
            globals.insert(name, slot);
        }
    }
    ModuleContext {
        globals,
        imports: Default::default(),
        dynamic: false,
    }
}

// ============================================================================
// Front end: lexer, parser, analysis, bytecode compilation
// ============================================================================

fn frontend_benches(c: &mut Criterion) {
    let src = frontend_sources();
    let samples: [(&str, &str); 3] = [
        ("small", src.small.as_str()),
        ("medium", src.medium.as_str()),
        ("large", src.large.as_str()),
    ];

    let mut group = c.benchmark_group("frontend_lexer");
    for (name, source) in samples {
        group.bench_function(format!("runtime/{name}"), |b| {
            b.iter(|| black_box(lexer::lex(source).expect("lex")))
        });
    }
    group.bench_function("runtime/comments", |b| {
        b.iter(|| black_box(lexer::lex(&src.comments).expect("lex")))
    });
    group.bench_function("runtime/literals", |b| {
        b.iter(|| black_box(lexer::lex(&src.literals).expect("lex")))
    });
    group.bench_function("tool/comments_trivia", |b| {
        b.iter(|| black_box(lexer::lex_with_trivia(&src.comments).expect("lex with trivia")))
    });
    group.bench_function("tool/medium_trivia", |b| {
        b.iter(|| black_box(lexer::lex_with_trivia(&src.medium).expect("lex with trivia")))
    });
    group.finish();

    let mut group = c.benchmark_group("frontend_parser");
    for (name, source) in samples {
        let tokens = lexer::lex(source).expect("lex");
        group.bench_function(format!("parse_tokens/{name}"), |b| {
            b.iter_batched(
                || tokens.clone(),
                |tokens| black_box(parser::parse(tokens).expect("parse")),
                BatchSize::SmallInput,
            )
        });
        group.bench_function(format!("parse_source/{name}"), |b| {
            b.iter(|| black_box(parse_source(source).expect("parse source")))
        });
    }
    group.bench_function("parse_tokens/grammar", |b| {
        let tokens = lexer::lex(&src.grammar).expect("lex");
        b.iter_batched(
            || tokens.clone(),
            |tokens| black_box(parser::parse(tokens).expect("parse")),
            BatchSize::SmallInput,
        )
    });
    group.bench_function("parse_tool/medium", |b| {
        b.iter(|| black_box(parse_tool(&src.medium).expect("parse tool")))
    });
    group.finish();

    let small_stmts = parse_program(&src.small);
    let medium_stmts = parse_program(&src.medium);
    let large_stmts = parse_program(&src.large);

    let mut group = c.benchmark_group("frontend_analysis");
    group.bench_function("analyze/medium", |b| {
        b.iter(|| black_box(analyze(&medium_stmts, is_builtin)))
    });
    group.bench_function("analyze/large", |b| {
        b.iter(|| black_box(analyze(&large_stmts, is_builtin)))
    });
    group.bench_function("collect_bindings/medium", |b| {
        b.iter(|| black_box(collect_bindings(&medium_stmts)))
    });
    group.finish();

    let small_ctx = module_context_for(&small_stmts);
    let medium_ctx = module_context_for(&medium_stmts);
    let large_ctx = module_context_for(&large_stmts);
    let mut group = c.benchmark_group("frontend_compile");
    group.bench_function("compile/small", |b| {
        b.iter(|| {
            black_box(
                compile_program(&small_stmts, &small_ctx, RootOptions::default(), 0)
                    .expect("compile"),
            )
        })
    });
    group.bench_function("compile/medium", |b| {
        b.iter(|| {
            black_box(
                compile_program(&medium_stmts, &medium_ctx, RootOptions::default(), 0)
                    .expect("compile"),
            )
        })
    });
    group.bench_function("compile/large", |b| {
        b.iter(|| {
            black_box(
                compile_program(&large_stmts, &large_ctx, RootOptions::default(), 0)
                    .expect("compile"),
            )
        })
    });
    group.finish();
}

// ============================================================================
// Core value/ops microbenchmarks (no VM dispatch in the measured path)
// ============================================================================

fn record_point_value() -> Value {
    let typ = Rc::new(RecordTypeVal {
        name: "Point".to_string(),
        fields: vec!["x".to_string(), "y".to_string()],
    });
    Value::Record(Rc::new(RecordVal {
        typ,
        fields: vec![Value::int(1), Value::int(2)],
    }))
}

fn enum_shape_value() -> Value {
    let enum_type = Rc::new(EnumTypeVal {
        name: "Shape".to_string(),
        variants: vec![
            EnumVariantVal {
                name: "Circle".to_string(),
                fields: vec!["radius".to_string()],
            },
            EnumVariantVal {
                name: "Empty".to_string(),
                fields: vec![],
            },
        ],
    });
    Value::EnumValue(Rc::new(EnumVal {
        enum_type,
        variant: "Circle".to_string(),
        fields: vec![("radius".to_string(), Value::int(2))],
    }))
}

fn core_value_benches(c: &mut Criterion) {
    let short = Value::str("hello world");
    let long = Value::str("lorem ipsum dolor sit amet ".repeat(16));
    let bytes = Value::bytes((0u8..64).collect());
    let list = Value::list((0..16).map(Value::int).collect());
    let map = Value::map((0..16).map(|i| (Value::int(i), Value::int(i * 2))).collect()).unwrap();
    let record = record_point_value();
    let enum_value = enum_shape_value();
    let cell = Value::cell(Value::int(1));
    let task = Value::task(1);
    let channel = Value::channel_with_capacity(2, 4);

    let values: Vec<(&str, Value)> = vec![
        ("none", Value::None),
        ("bool", Value::Bool(true)),
        ("int", Value::int(1234567)),
        ("float", Value::float(1.5)),
        ("string_short", short.clone()),
        ("string_long", long.clone()),
        ("bytes_64", bytes.clone()),
        ("list_16", list.clone()),
        ("map_16", map.clone()),
        ("record", record.clone()),
        ("enum", enum_value.clone()),
        ("cell", cell.clone()),
        ("task", task.clone()),
        ("channel", channel.clone()),
    ];

    let mut group = c.benchmark_group("core_clone");
    for (name, value) in &values {
        group.bench_function(*name, |b| b.iter(|| black_box(value.clone())));
    }
    group.finish();

    let mut group = c.benchmark_group("core_repr");
    group.bench_function("int_display", |b| {
        let v = Value::int(1234567);
        b.iter(|| black_box(format!("{}", v)))
    });
    group.bench_function("float_display", |b| {
        let v = Value::float(3.14159);
        b.iter(|| black_box(format!("{}", v)))
    });
    group.bench_function("string_display", |b| b.iter(|| black_box(format!("{}", short))));
    group.bench_function("list_16_repr", |b| b.iter(|| black_box(list.repr())));
    group.bench_function("map_16_repr", |b| b.iter(|| black_box(map.repr())));
    group.bench_function("bytes_64_repr", |b| b.iter(|| black_box(bytes.repr())));
    group.bench_function("record_repr", |b| b.iter(|| black_box(record.repr())));
    group.bench_function("enum_repr", |b| b.iter(|| black_box(enum_value.repr())));
    group.bench_function("task_repr", |b| b.iter(|| black_box(task.repr())));
    group.bench_function("channel_repr", |b| b.iter(|| black_box(channel.repr())));
    group.bench_function("type_name_list", |b| {
        b.iter(|| black_box(list.type_name()))
    });
    group.bench_function("type_name_record", |b| {
        b.iter(|| black_box(record.type_name()))
    });
    group.bench_function("type_name_channel", |b| {
        b.iter(|| black_box(channel.type_name()))
    });
    group.finish();

    let list2 = Value::list((0..16).map(Value::int).collect());
    let map2 = Value::map((0..16).map(|i| (Value::int(i), Value::int(i * 2))).collect()).unwrap();
    let record2 = record_point_value();
    let enum2 = enum_shape_value();
    let bytes2 = Value::bytes((0u8..64).collect());
    let str2 = Value::str("hello world");

    let mut group = c.benchmark_group("core_eq");
    group.bench_function("int", |b| {
        let a = Value::int(12345);
        let c = Value::int(12345);
        b.iter(|| black_box(a == c))
    });
    group.bench_function("mixed_int_float", |b| {
        let a = Value::int(12345);
        let c = Value::float(12345.0);
        b.iter(|| black_box(a == c))
    });
    group.bench_function("string", |b| b.iter(|| black_box(short == str2)));
    group.bench_function("bytes_64", |b| b.iter(|| black_box(bytes == bytes2)));
    group.bench_function("list_16", |b| b.iter(|| black_box(list == list2)));
    group.bench_function("map_16", |b| b.iter(|| black_box(map == map2)));
    group.bench_function("record", |b| b.iter(|| black_box(record == record2)));
    group.bench_function("enum", |b| b.iter(|| black_box(enum_value == enum2)));
    group.bench_function("cell_identity", |b| {
        let c = cell.clone();
        b.iter(|| black_box(cell == c))
    });
    group.bench_function("task_identity", |b| {
        let t = task.clone();
        b.iter(|| black_box(task == t))
    });
    group.bench_function("channel_identity", |b| {
        let c = channel.clone();
        b.iter(|| black_box(channel == c))
    });
    group.finish();
}

fn core_transfer_benches(c: &mut Criterion) {
    let flat = Value::list((0..32).map(Value::int).collect());
    let nested = Value::list(
        (0..8)
            .map(|i| {
                Value::map(vec![
                    (Value::str("id"), Value::int(i)),
                    (
                        Value::str("values"),
                        Value::list(vec![Value::int(i), Value::int(i + 1)]),
                    ),
                ])
                .expect("map")
            })
            .collect(),
    );
    let flat_snapshot = TransferSnapshot::from_value(&flat).expect("flat snapshot");
    let nested_snapshot = TransferSnapshot::from_value(&nested).expect("nested snapshot");

    let mut group = c.benchmark_group("core_transfer");
    group.bench_function("snapshot_list_32", |b| {
        b.iter(|| black_box(TransferSnapshot::from_value(&flat).expect("snapshot")))
    });
    group.bench_function("materialize_list_32", |b| {
        b.iter(|| black_box(flat_snapshot.materialize_default().expect("materialize")))
    });
    group.bench_function("snapshot_nested_8", |b| {
        b.iter(|| black_box(TransferSnapshot::from_value(&nested).expect("snapshot")))
    });
    group.bench_function("materialize_nested_8", |b| {
        b.iter(|| black_box(nested_snapshot.materialize_default().expect("materialize")))
    });
    group.finish();
}

fn core_ops_benches(c: &mut Criterion) {
    macro_rules! binary {
        ($group:expr, $name:expr, $op:expr, $l:expr, $r:expr) => {
            $group.bench_function($name, |b| {
                b.iter(|| black_box(apply_binary($op, &$l, &$r, 1).expect("binary op")))
            });
        };
    }

    let int_a = Value::int(12345);
    let int_b = Value::int(7);
    let int_big = Value::int(1000000);
    let float_a = Value::float(12345.5);
    let float_b = Value::float(7.25);
    let str_a = Value::str("the quick brown fox");
    let str_b = Value::str(" jumps over the lazy dog");
    let list_a = Value::list((0..16).map(Value::int).collect());
    let list_b = Value::list((16..32).map(Value::int).collect());
    let bytes_a = Value::bytes((0u8..32).collect());
    let bytes_b = Value::bytes((32u8..64).collect());
    let map = Value::map((0..16).map(|i| (Value::int(i), Value::int(i * 2))).collect()).unwrap();
    let key = Value::int(15);

    let mut group = c.benchmark_group("core_ops_arithmetic");
    binary!(group, "int_add", BinaryOp::Add, int_a, int_b);
    binary!(group, "int_sub", BinaryOp::Sub, int_a, int_b);
    binary!(group, "int_mul", BinaryOp::Mul, int_a, int_b);
    binary!(group, "int_div", BinaryOp::Div, int_a, int_b);
    binary!(group, "int_mod", BinaryOp::Rem, int_big, int_b);
    binary!(group, "int_pow", BinaryOp::Pow, int_b, Value::int(3));
    binary!(group, "float_add", BinaryOp::Add, float_a, float_b);
    binary!(group, "float_mul", BinaryOp::Mul, float_a, float_b);
    binary!(group, "float_div", BinaryOp::Div, float_a, float_b);
    binary!(group, "mixed_add", BinaryOp::Add, int_a, float_b);
    binary!(group, "string_concat", BinaryOp::Add, str_a, str_b);
    binary!(group, "list_concat", BinaryOp::Add, list_a, list_b);
    binary!(group, "bytes_concat", BinaryOp::Add, bytes_a, bytes_b);
    binary!(group, "string_repeat", BinaryOp::Mul, str_a, Value::int(8));
    binary!(group, "list_repeat", BinaryOp::Mul, list_a, Value::int(8));
    binary!(group, "bytes_repeat", BinaryOp::Mul, bytes_a, Value::int(8));
    group.finish();

    let mut group = c.benchmark_group("core_ops_bitwise");
    binary!(group, "and", BinaryOp::BitAnd, int_a, Value::int(255));
    binary!(group, "or", BinaryOp::BitOr, int_a, Value::int(255));
    binary!(group, "xor", BinaryOp::BitXor, int_a, Value::int(255));
    binary!(group, "shl", BinaryOp::Shl, int_a, Value::int(3));
    binary!(group, "shr", BinaryOp::Shr, int_a, Value::int(3));
    group.bench_function("not", |b| {
        b.iter(|| black_box(apply_unary(UnaryOp::BitNot, &int_a, 1).expect("bitnot")))
    });
    group.bench_function("unary_neg", |b| {
        b.iter(|| black_box(apply_unary(UnaryOp::Neg, &int_a, 1).expect("neg")))
    });
    group.bench_function("unary_not", |b| {
        b.iter(|| black_box(apply_unary(UnaryOp::Not, &int_a, 1).expect("not")))
    });
    group.finish();

    let mut group = c.benchmark_group("core_ops_compare_membership");
    binary!(group, "int_eq", BinaryOp::Eq, int_a, int_a);
    binary!(group, "int_lt", BinaryOp::Lt, int_a, int_b);
    binary!(group, "mixed_eq", BinaryOp::Eq, int_a, Value::float(12345.0));
    binary!(group, "string_lt", BinaryOp::Lt, str_a, str_b);
    binary!(group, "bytes_lt", BinaryOp::Lt, bytes_a, bytes_b);
    binary!(group, "in_list", BinaryOp::In, Value::int(15), list_a);
    binary!(group, "in_map", BinaryOp::In, key.clone(), map);
    binary!(group, "in_string_hit", BinaryOp::In, Value::str("brown"), str_a);
    binary!(group, "in_bytes_seq", BinaryOp::In, Value::bytes(vec![1, 2, 3]), bytes_a);
    group.bench_function("compare_int", |b| {
        b.iter(|| black_box(compare_values(&int_a, &int_b, 1).expect("cmp")))
    });
    group.bench_function("compare_mixed", |b| {
        let f = Value::float(12345.5);
        b.iter(|| black_box(compare_values(&int_a, &f, 1).expect("cmp")))
    });
    group.bench_function("compare_string", |b| {
        b.iter(|| black_box(compare_values(&str_a, &str_b, 1).expect("cmp")))
    });
    group.finish();

    let idx = Value::int(15);
    let neg_idx = Value::int(-1);
    let slice_start = Value::int(2);
    let slice_stop = Value::int(24);
    let slice_step = Value::int(2);
    let mut group = c.benchmark_group("core_ops_index_slice");
    group.bench_function("list_index", |b| {
        b.iter(|| black_box(index_value(&list_a, &idx, 1).expect("index")))
    });
    group.bench_function("list_negative_index", |b| {
        b.iter(|| black_box(index_value(&list_a, &neg_idx, 1).expect("index")))
    });
    group.bench_function("string_index", |b| {
        b.iter(|| black_box(index_value(&str_a, &idx, 1).expect("index")))
    });
    group.bench_function("bytes_index", |b| {
        b.iter(|| black_box(index_value(&bytes_a, &idx, 1).expect("index")))
    });
    group.bench_function("map_index", |b| {
        b.iter(|| black_box(index_value(&map, &key, 1).expect("index")))
    });
    group.bench_function("list_slice", |b| {
        b.iter(|| {
            black_box(
                index_slice(&list_a, Some(&slice_start), Some(&slice_stop), Some(&slice_step), 1)
                    .expect("slice"),
            )
        })
    });
    group.bench_function("string_slice", |b| {
        b.iter(|| {
            black_box(
                index_slice(&str_a, Some(&slice_start), Some(&slice_stop), None, 1)
                    .expect("slice"),
            )
        })
    });
    group.bench_function("bytes_slice", |b| {
        b.iter(|| {
            black_box(
                index_slice(&bytes_a, Some(&slice_start), Some(&slice_stop), Some(&slice_step), 1)
                    .expect("slice"),
            )
        })
    });
    group.bench_function("to_i64_int", |b| {
        b.iter(|| black_box(to_i64(&int_a, 1, "index").expect("to_i64")))
    });
    group.bench_function("to_i64_integral_float", |b| {
        let f = Value::float(15.0);
        b.iter(|| black_box(to_i64(&f, 1, "index").expect("to_i64")))
    });
    group.bench_function("to_byte", |b| {
        let bval = Value::int(200);
        b.iter(|| black_box(to_byte(&bval, 1).expect("to_byte")))
    });
    group.finish();

    let mut group = c.benchmark_group("core_map_linear");
    let pairs_16: Vec<(Value, Value)> = (0..16).map(|i| (Value::int(i), Value::int(i))).collect();
    let pairs_256: Vec<(Value, Value)> = (0..256).map(|i| (Value::int(i), Value::int(i))).collect();
    let key_16_last = Value::int(15);
    let key_256_last = Value::int(255);
    let key_256_mid = Value::int(128);
    group.bench_function("get_16_last", |b| {
        b.iter(|| black_box(map_get(&pairs_16, &key_16_last).is_some()))
    });
    group.bench_function("get_256_last", |b| {
        b.iter(|| black_box(map_get(&pairs_256, &key_256_last).is_some()))
    });
    group.bench_function("get_256_mid", |b| {
        b.iter(|| black_box(map_get(&pairs_256, &key_256_mid).is_some()))
    });
    group.bench_function("insert_build_16", |b| {
        b.iter_batched(
            || Vec::<(Value, Value)>::new(),
            |mut pairs| {
                for i in 0..16 {
                    map_insert(&mut pairs, Value::int(i), Value::int(i));
                }
                black_box(pairs)
            },
            BatchSize::SmallInput,
        )
    });
    group.bench_function("insert_build_64", |b| {
        b.iter_batched(
            || Vec::<(Value, Value)>::new(),
            |mut pairs| {
                for i in 0..64 {
                    map_insert(&mut pairs, Value::int(i), Value::int(i));
                }
                black_box(pairs)
            },
            BatchSize::SmallInput,
        )
    });
    group.bench_function("insert_build_256", |b| {
        b.iter_batched(
            || Vec::<(Value, Value)>::new(),
            |mut pairs| {
                for i in 0..256 {
                    map_insert(&mut pairs, Value::int(i), Value::int(i));
                }
                black_box(pairs)
            },
            BatchSize::SmallInput,
        )
    });
    group.bench_function("validate_map_key_int", |b| {
        b.iter(|| black_box(contains_nan(&key)))
    });
    group.finish();

    let mut group = c.benchmark_group("core_numbers");
    group.bench_function("format_int", |b| {
        b.iter(|| black_box(levitas_core::value::format_number(Number::Int(1234567))))
    });
    group.bench_function("format_float", |b| {
        b.iter(|| black_box(levitas_core::value::format_number(Number::Float(3.14159))))
    });
    group.bench_function("numbers_eq_mixed", |b| {
        b.iter(|| black_box(numbers_eq(Number::Int(12345), Number::Float(12345.0))))
    });
    group.bench_function("numbers_cmp_mixed", |b| {
        b.iter(|| black_box(numbers_cmp(Number::Int(12345), Number::Float(12345.5))))
    });
    group.finish();
}

fn core_stdlib_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_builtins_direct");
    let list_args = [Value::list((0..64).map(Value::int).collect())];
    group.bench_function("length_list_64", |b| {
        b.iter(|| black_box(call_builtin("length", &list_args, 1, &[]).expect("length")))
    });
    let string_args = [Value::str("the quick brown fox")];
    group.bench_function("length_string", |b| {
        b.iter(|| black_box(call_builtin("length", &string_args, 1, &[]).expect("length")))
    });
    let range_args = [Value::int(512)];
    group.bench_function("range_512", |b| {
        b.iter(|| black_box(call_builtin("range", &range_args, 1, &[]).expect("range")))
    });
    let enumerate_args = [Value::list((0..32).map(Value::int).collect())];
    group.bench_function("enumerate_list_32", |b| {
        b.iter(|| black_box(call_builtin("enumerate", &enumerate_args, 1, &[]).expect("enumerate")))
    });
    let type_args = [Value::list(vec![Value::int(1)])];
    group.bench_function("type_list", |b| {
        b.iter(|| black_box(call_builtin("type", &type_args, 1, &[]).expect("type")))
    });
    let integer_args = [Value::float(1234.9)];
    group.bench_function("integer_float", |b| {
        b.iter(|| black_box(call_builtin("integer", &integer_args, 1, &[]).expect("integer")))
    });
    let float_args = [Value::str("1.5")];
    group.bench_function("float_string", |b| {
        b.iter(|| black_box(call_builtin("float", &float_args, 1, &[]).expect("float")))
    });
    group.finish();

    let mut group = c.benchmark_group("core_methods_direct");
    let mut list_recv = Value::list((0..16).map(Value::int).collect());
    group.bench_function("list_length", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut list_recv, "length", &[], 1).expect("length"))
        })
    });
    let mut list_get_recv = Value::list((0..16).map(Value::int).collect());
    let get_args = [Value::int(15)];
    group.bench_function("list_get_15", |b| {
        b.iter(|| {
            black_box(
                call_method_on_value(&mut list_get_recv, "get", &get_args, 1).expect("get"),
            )
        })
    });
    group.bench_function("list_append", |b| {
        b.iter_batched(
            || Value::list((0..16).map(Value::int).collect()),
            |mut recv| {
                call_method_on_value(&mut recv, "append", &[Value::int(9)], 1).expect("append");
                black_box(recv)
            },
            BatchSize::SmallInput,
        )
    });
    let mut map_recv =
        Value::map((0..16).map(|i| (Value::int(i), Value::int(i * 2))).collect()).unwrap();
    let map_key = [Value::int(15)];
    group.bench_function("map_get_15", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut map_recv, "get", &map_key, 1).expect("get"))
        })
    });
    let mut string_recv = Value::str("the quick brown fox jumps over the lazy dog");
    group.bench_function("string_upper", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut string_recv, "upper", &[], 1).expect("upper"))
        })
    });
    let mut string_split_recv = Value::str("the quick brown fox jumps over the lazy dog");
    group.bench_function("string_split_ws", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut string_split_recv, "split", &[], 1).expect("split"))
        })
    });
    let mut string_contains_recv = Value::str("the quick brown fox jumps over the lazy dog");
    let needle = [Value::str("brown")];
    group.bench_function("string_contains", |b| {
        b.iter(|| {
            black_box(
                call_method_on_value(&mut string_contains_recv, "contains", &needle, 1)
                    .expect("contains"),
            )
        })
    });
    let mut bytes_recv = Value::bytes((0u8..32).collect());
    group.bench_function("bytes_hex", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut bytes_recv, "hex", &[], 1).expect("hex"))
        })
    });
    let mut bytes_decode_recv = Value::bytes(b"the quick brown fox jumps over the lazy dog".to_vec());
    group.bench_function("bytes_decode", |b| {
        b.iter(|| {
            black_box(call_method_on_value(&mut bytes_decode_recv, "decode", &[], 1).expect("decode"))
        })
    });
    group.finish();

    let small_json = r#"{"a": 1, "b": [true, false, null], "c": "text"}"#;
    let medium_json = r#"[{"id":0,"name":"item0","values":[1,2,3,4]},{"id":1,"name":"item1","values":[5,6,7,8]},{"id":2,"name":"item2","values":[9,10,11,12]},{"id":3,"name":"item3","values":[13,14,15,16]}]"#;
    let json_value = parse_json(small_json).expect("json value");
    let mut group = c.benchmark_group("core_json");
    group.bench_function("parse_small", |b| {
        b.iter(|| black_box(parse_json(small_json).expect("parse json")))
    });
    group.bench_function("parse_medium", |b| {
        b.iter(|| black_box(parse_json(medium_json).expect("parse json")))
    });
    group.bench_function("stringify_small", |b| {
        b.iter(|| black_box(stringify_json(&json_value).expect("stringify json")))
    });
    group.finish();
}

// ============================================================================
// Language-level script microbenchmarks
// ============================================================================

fn script_benches(c: &mut Criterion) {
    let cases = script_cases();
    let mut groups: Vec<&'static str> = Vec::new();
    for case in &cases {
        if !groups.contains(&case.group) {
            groups.push(case.group);
        }
    }
    for group_name in groups {
        let mut group = c.benchmark_group(group_name);
        for case in cases.iter().filter(|case| case.group == group_name) {
            let stmts = parse_program(case.source);
            let root = case.root;
            group.bench_function(case.name, |b| {
                b.iter_batched(
                    || quiet_interpreter(root),
                    |mut interp| {
                        interp
                            .run_parsed_source(&stmts, case.name)
                            .expect("benchmark script must run");
                        black_box(());
                    },
                    BatchSize::SmallInput,
                )
            });
        }
        group.finish();
    }
}

fn startup_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("startup");
    group.bench_function("interpreter_new_executor", |b| {
        b.iter(|| black_box(levitas_executor::Interpreter::new()))
    });
    group.bench_function("interpreter_with_modules_and_host", |b| {
        b.iter(|| black_box(quiet_interpreter(None)))
    });
    group.bench_function("public_interpreter_new", |b| {
        b.iter(|| black_box(levitas::Interpreter::new()))
    });
    group.bench_function("public_builder_all_modules", |b| {
        b.iter(|| {
            black_box(
                levitas::Interpreter::builder()
                    .enable_all_bundled_modules()
                    .build()
                    .expect("build interpreter"),
            )
        })
    });
    group.bench_function("bundled_module_descriptors", |b| {
        b.iter(|| black_box(levitas_stdlib::bundled_modules()))
    });
    let empty_stmts: Vec<levitas_syntax::ast::Stmt> = Vec::new();
    group.bench_function("run_empty_source_fresh", |b| {
        b.iter_batched(
            || quiet_interpreter(None),
            |mut interp| {
                interp
                    .run_parsed_source(&empty_stmts, "empty")
                    .expect("empty source");
                black_box(());
            },
            BatchSize::SmallInput,
        )
    });
    group.bench_function("public_run_empty_source", |b| {
        b.iter(|| {
            let mut interp = levitas::Interpreter::new();
            interp.run_source("").expect("empty source");
            black_box(());
        })
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = criterion_config();
    targets = frontend_benches, core_value_benches, core_ops_benches, core_transfer_benches,
        core_stdlib_benches, script_benches, startup_benches,
}
criterion_main!(benches);
