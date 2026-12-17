//! #156: OP_SLICE borrows its base/bound operands (register or
//! constant-pool) instead of cloning register Values, and OP_FORMAT
//! uses the capacity precomputed in FormatMeta at compile time and
//! borrows register values for Display instead of cloning them.
//!
//! These tests pin the exact observable semantics that must be
//! preserved: slice results for lists/strings/bytes (bounds,
//! clamping, negative indices/steps, Unicode scalars, huge steps),
//! slice/format error kinds, messages and lines, evaluation/read
//! order, unset-register errors, and snapshot independence of slice
//! results under later mutation of the source.

use levitas_core::{RuntimeError, Value};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;

fn run_source(source: &str) -> Result<Option<Value>, RuntimeError> {
    let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let mut interp = Interpreter::new();
    interp.run_repl(&stmts)
}

fn value_of(source: &str) -> Value {
    match run_source(source) {
        Ok(Some(v)) => v,
        Ok(None) => panic!("no trailing value for source {source:?}"),
        Err(e) => panic!("run failed for source {source:?}: {} ({})", e.msg(), e.kind()),
    }
}

fn repr_of(source: &str) -> String {
    value_of(source).repr()
}

fn str_of(source: &str) -> String {
    match value_of(source) {
        Value::Str(s) => (*s).to_owned(),
        other => panic!("expected string from {source:?}, got {}", other.repr()),
    }
}

/// Exact (kind, message, line) of the error raised by `source`.
fn err_parts_of(source: &str) -> (String, String, usize) {
    match run_source(source) {
        Ok(v) => panic!("expected error for source {source:?}, got {v:?}"),
        Err(e) => e.into_parts(),
    }
}

fn assert_err(source: &str, kind: &str, msg: &str, line: usize) {
    assert_eq!(
        err_parts_of(source),
        (kind.to_string(), msg.to_string(), line),
        "source {source:?}"
    );
}

// ---- OP_SLICE: list results --------------------------------------------

#[test]
fn list_slice_bounds_steps_and_clamping() {
    let xs = "xs = [0, 1, 2, 3, 4, 5]\n";
    let cases: &[(&str, &str)] = &[
        ("xs[1:4]", "[1, 2, 3]"),
        ("xs[:2]", "[0, 1]"),
        ("xs[3:]", "[3, 4, 5]"),
        ("xs[:]", "[0, 1, 2, 3, 4, 5]"),
        ("xs[::2]", "[0, 2, 4]"),
        ("xs[1:6:2]", "[1, 3, 5]"),
        ("xs[-2:]", "[4, 5]"),
        ("xs[:-2]", "[0, 1, 2, 3]"),
        ("xs[-3:-1]", "[3, 4]"),
        ("xs[::-1]", "[5, 4, 3, 2, 1, 0]"),
        ("xs[::-2]", "[5, 3, 1]"),
        ("xs[4:1:-1]", "[4, 3, 2]"),
        ("xs[-2::-1]", "[4, 3, 2, 1, 0]"),
        ("xs[10:20]", "[]"),
        ("xs[-100:100]", "[0, 1, 2, 3, 4, 5]"),
        ("xs[3:3]", "[]"),
        ("xs[5:2]", "[]"),
        ("xs[1:4:-1]", "[]"),
        ("xs[100::-1]", "[5, 4, 3, 2, 1, 0]"),
        ("xs[-100::-1]", "[]"),
        ("xs[:-100:-1]", "[5, 4, 3, 2, 1, 0]"),
        ("xs[1.0:3.0]", "[1, 2]"),
        ("xs[1 + 1:2 * 2]", "[2, 3]"),
        ("xs[(1):(4)]", "[1, 2, 3]"),
        ("xs[1::9223372036854775807]", "[1]"),
        ("xs[::(-9223372036854775807 - 1)]", "[5]"),
    ];
    for (expr, expected) in cases {
        assert_eq!(repr_of(&format!("{xs}{expr}")), *expected, "{expr}");
    }
    // Variable (register) bounds, mixed register/constant bounds.
    assert_eq!(repr_of(&format!("{xs}a = 1\nb = 4\nxs[a:b]")), "[1, 2, 3]");
    assert_eq!(repr_of(&format!("{xs}a = -2\nxs[a:]")), "[4, 5]");
    assert_eq!(repr_of(&format!("{xs}st = -1\nxs[4:1:st]")), "[4, 3, 2]");
    assert_eq!(repr_of(&format!("{xs}a = 2\nxs[a:5]")), "[2, 3, 4]");
    assert_eq!(repr_of(&format!("{xs}b = 3\nxs[1:b]")), "[1, 2]");
    // Empty containers.
    assert_eq!(repr_of("[][::-1]"), "[]");
    assert_eq!(repr_of("[][:]"), "[]");
}

#[test]
fn string_slice_bounds_steps_and_unicode() {
    assert_eq!(str_of(r#""abcdef"[1:4]"#), "bcd");
    assert_eq!(str_of(r#""abcdef"[:2]"#), "ab");
    assert_eq!(str_of(r#""abcdef"[3:]"#), "def");
    assert_eq!(str_of(r#""abcdef"[::2]"#), "ace");
    assert_eq!(str_of(r#""abcdef"[::-1]"#), "fedcba");
    assert_eq!(str_of(r#""abcdef"[-3:]"#), "def");
    assert_eq!(str_of(r#""abcdef"[4:1:-1]"#), "edc");
    assert_eq!(str_of(r#""abcdef"[10:20]"#), "");
    assert_eq!(str_of(r#""abcdef"[-100:100]"#), "abcdef");
    assert_eq!(str_of(r#"""[::-1]"#), "");
    // Unicode scalars: a(0), e-acute(1), euro sign(2), grinning face(3), b(4).
    let uni = "s = \"aé€😀b\"\n";
    assert_eq!(str_of(&format!("{uni}s[1:3]")), "é€");
    assert_eq!(str_of(&format!("{uni}s[::-1]")), "b😀€éa");
    assert_eq!(str_of(&format!("{uni}s[::2]")), "a€b");
    assert_eq!(str_of(&format!("{uni}s[3:0:-1]")), "😀€é");
    assert_eq!(str_of(&format!("{uni}s[-2:]")), "😀b");
    assert_eq!(str_of(&format!("{uni}s[4:0:-2]")), "b€");
    assert_eq!(str_of(&format!("{uni}a = 1\ns[a:3]")), "é€");
}

#[test]
fn bytes_slice_bounds_steps_and_clamping() {
    assert_eq!(repr_of(r#"b"abcdef"[1:4]"#), "b\"bcd\"");
    assert_eq!(repr_of(r#"b"abcdef"[::2]"#), "b\"ace\"");
    assert_eq!(repr_of(r#"b"abcdef"[::-1]"#), "b\"fedcba\"");
    assert_eq!(repr_of(r#"b"abcdef"[-2::-1]"#), "b\"edcba\"");
    assert_eq!(repr_of(r#"b"abcdef"[10:20]"#), "b\"\"");
    assert_eq!(repr_of("b = b\"abcdef\"\na = 2\nb[a:]"), "b\"cdef\"");
    assert_eq!(repr_of("b = b\"abcdef\"\nst = -2\nb[5:0:st]"), "b\"fdb\"");
}

// ---- OP_SLICE: snapshot / aliasing --------------------------------------

#[test]
fn slice_results_are_independent_snapshots() {
    // Mutating the source list after slicing leaves the slice intact
    // (the slice buffer was built from borrowed operands at slice
    // time; only the result owns a fresh buffer).
    assert_eq!(
        repr_of("xs = [1, 2, 3, 4]\nys = xs[0:2]\nxs[0] = 99\nxs.append(5)\n[ys, xs]"),
        "[[1, 2], [99, 2, 3, 4, 5]]"
    );
    // Writing into the slice does not reach back into the source.
    assert_eq!(
        repr_of("xs = [[1], 2, 3]\nys = xs[0:2]\nys[0] = [9]\n[xs, ys]"),
        "[[[1], 2, 3], [[9], 2]]"
    );
    // Bytes slices copy their bytes.
    assert_eq!(
        repr_of("s = b\"abcd\"\nt = s[0:2]\ns[0] = 88\n[s, t]"),
        "[b\"Xbcd\", b\"ab\"]"
    );
    // Destination aliasing the base register: the snapshot is
    // computed before the destination write.
    assert_eq!(repr_of("x = [0, 1, 2, 3]\nx = x[1:3]\nx"), "[1, 2]");
    assert_eq!(str_of("s = \"abcdef\"\ns = s[::-1]\ns"), "fedcba");
    // Rebinding the source variable does not disturb a taken slice.
    assert_eq!(str_of("s = \"abcd\"\nt = s[1:3]\ns = \"wxyz\"\nt"), "bc");
    // Slice of a slice.
    assert_eq!(
        repr_of("xs = [0, 1, 2, 3, 4, 5]\nys = xs[1:5]\nys[1:3]"),
        "[2, 3]"
    );
}

// ---- OP_SLICE: errors, precedence, evaluation order ---------------------

#[test]
fn slice_errors_exact_kind_message_line() {
    assert_err("xs = [1, 2, 3]\nxs[::0]", "value", "slice step cannot be zero", 2);
    assert_err("[1, 2, 3][1.5:2]", "value", "slice index must be an integer", 1);
    assert_err("[1, 2, 3][:1.5]", "value", "slice index must be an integer", 1);
    assert_err(
        "[1, 2, 3][\"a\":]",
        "type",
        "slice index must be a number, got string",
        1,
    );
    assert_err(
        "[1, 2, 3][::\"x\"]",
        "type",
        "slice step must be a number, got string",
        1,
    );
    assert_err("[1, 2, 3][::1.5]", "value", "slice step must be an integer", 1);
    assert_err(
        "[1, 2, 3][true:]",
        "type",
        "slice index must be a number, got bool",
        1,
    );
    assert_err(
        "[1, 2, 3][none:]",
        "type",
        "slice index must be a number, got none",
        1,
    );
    // Step is validated before the bounds inside index_slice, so a
    // zero step wins over a bad constant start bound.
    assert_err("[1, 2, 3][\"a\"::0]", "value", "slice step cannot be zero", 1);
    // Start is validated before stop.
    assert_err(
        "[1, 2, 3][\"a\":1.5]",
        "type",
        "slice index must be a number, got string",
        1,
    );
    assert_err("[1, 2, 3][1.5:\"b\"]", "value", "slice index must be an integer", 1);
    // Non-sliceable base (checked after the step).
    assert_err("x = 5\nx[0:1]", "type", "cannot slice 5 (type number)", 2);
    assert_err("x = 5\nx[::0]", "value", "slice step cannot be zero", 2);
    // Register (variable) bounds error identically to constants.
    assert_err(
        "a = \"x\"\n[1, 2, 3][a:]",
        "type",
        "slice index must be a number, got string",
        2,
    );
    assert_err("s = 0\n[1, 2, 3][::s]", "value", "slice step cannot be zero", 2);
    assert_err(
        "s = 1.5\n[1, 2, 3][::s]",
        "value",
        "slice step must be an integer",
        2,
    );
}

#[test]
fn slice_bound_expressions_evaluate_in_order_before_validation() {
    // Object, then start, stop, step bound expressions run (in that
    // order) before OP_SLICE validation.
    let src = "log = []\nfunction rec(v) { log.append(v); return v }\nbase = [10, 20, 30, 40]\nys = base[rec(1):rec(3):rec(1)]\n[log, ys]";
    assert_eq!(repr_of(src), "[[1, 3, 1], [20, 30]]");
    // A failing bound expression (division by zero; not constant-
    // foldable to a value) errors at its own evaluation, before any
    // slice validation of the other bounds.
    assert_err("[1, 2, 3][1 / 0:\"a\"]", "zero_division", "division by zero", 1);
}

#[test]
fn slice_unset_local_operands_report_uninitialized_local() {
    // Base operand is an unset local slot: OP_SLICE reports the same
    // undefined-local error (kind, message via the caught error
    // value) as the former reg_get_named read.
    assert_eq!(
        repr_of(
            "function f() {\n  try { return xs[0:2] } catch e { return [e.kind, e.message] }\n  xs = [1, 2, 3]\n}\nf()"
        ),
        "[\"undefined\", \"local variable 'xs' is used before assignment\"]"
    );
    // Unset bound local (base is fine) reports the bound's name.
    assert_eq!(
        repr_of(
            "function f() {\n  try { return [1, 2, 3][a:2] } catch e { return [e.kind, e.message] }\n  a = 1\n}\nf()"
        ),
        "[\"undefined\", \"local variable 'a' is used before assignment\"]"
    );
}

// ---- OP_FORMAT: rendering ------------------------------------------------

#[test]
fn format_renders_all_value_types() {
    let src = "s = \"ada\"\nf\"{s}|{1.5}|{4 / 2}|{true}|{false}|{none}|{[1, \"a\", none]}|{ {\"k\": [1, 2]} }|{b\"xy\"}|{print}\"";
    assert_eq!(
        str_of(src),
        "ada|1.5|2|true|false|none|[1, \"a\", none]|{\"k\": [1, 2]}|b\"xy\"|<builtin print>"
    );
    assert_eq!(
        str_of("function make() { return 1 }\nf\"{make}|{(x) => x}|{[]}|{{}}\""),
        "<fn make>|<function>|[]|{}"
    );
    // Numbers keep their exact Display spellings (integral floats
    // without trailing .0, -0.0 as 0, full decimal magnitudes).
    assert_eq!(
        str_of("f\"n={1.0}|{-0.0}|{0.1}|{1e20}|{1e-7}|{1234567}\""),
        "n=1|0|0.1|100000000000000000000|0.0000001|1234567"
    );
    assert_eq!(str_of("f\"\""), "");
    assert_eq!(str_of("f\"plain text\""), "plain text");
    assert_eq!(str_of("f\"{1}{2}\""), "12");
    assert_eq!(str_of("f\"{1}mid{2}\""), "1mid2");
    // Slices and nested formatted strings inside interpolations.
    assert_eq!(str_of("f\"{[1, 2, 3][::-1]}\""), "[3, 2, 1]");
    assert_eq!(str_of("x = 7\nf\"{f\"x={x}\"}\""), "x=7");
    // Record and enum values render through Display.
    assert_eq!(
        str_of("enum Color { Red, Rgb { r, g, b } }\nrecord Point { x, y }\nf\"{Color.Red}|{Color.Rgb { r: 1, g: 2, b: 3 }}|{Point { x: 1, y: 2 }}\""),
        "Color.Red|Color.Rgb { r: 1, g: 2, b: 3 }|Point { x: 1, y: 2 }"
    );
}

#[test]
fn format_output_longer_than_capacity_hint_is_exact() {
    // The precomputed capacity (text + 16 bytes/register) is only a
    // hint: spellings longer than the estimate must not truncate.
    let long = "0123456789abcdefghijklmnopqrstuvwxyz"; // 36 chars > 16
    let src = format!("s = \"{long}\"\nf\"<{{s}}|{{s}}|{{[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]}}>\"");
    assert_eq!(
        str_of(&src),
        format!("<{long}|{long}|[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]>")
    );
    // The same compiled format executes repeatedly (same proto,
    // same precomputed capacity) with varying value lengths.
    let src = "out = []\nfor i in range(5) { out.append(f\"i={i} sq={i * i} tail=0123456789abcdef\") }\nout";
    assert_eq!(
        repr_of(src),
        "[\"i=0 sq=0 tail=0123456789abcdef\", \"i=1 sq=1 tail=0123456789abcdef\", \"i=2 sq=4 tail=0123456789abcdef\", \"i=3 sq=9 tail=0123456789abcdef\", \"i=4 sq=16 tail=0123456789abcdef\"]"
    );
    // Formatted result is a snapshot string independent of later
    // rebinding of the interpolated variable.
    assert_eq!(repr_of("x = \"a\"\ns = f\"{x}\"\nx = \"b\"\n[s, x]"), "[\"a\", \"b\"]");
}

#[test]
fn format_unset_local_part_reports_uninitialized_local_in_order() {
    // First unset part in part order is reported.
    assert_eq!(
        repr_of(
            "function f() {\n  try { return f\"{y}|{x}\" } catch e { return [e.kind, e.message] }\n  x = 1\n  y = 2\n}\nf()"
        ),
        "[\"undefined\", \"local variable 'y' is used before assignment\"]"
    );
    // A set part before the unset one does not change which unset
    // register is reported.
    assert_eq!(
        repr_of(
            "function f() {\n  try { return f\"{1}{x}\" } catch e { return [e.kind, e.message] }\n  x = 1\n}\nf()"
        ),
        "[\"undefined\", \"local variable 'x' is used before assignment\"]"
    );
}

// ---- Structural #156 evidence -------------------------------------------

#[test]
fn format_capacity_is_precomputed_in_meta() {
    use levitas_executor::vm::bytecode::{FormatMeta, FormatPartMeta};
    // Constructor computes the same fold the runtime used to run
    // per execution: text lengths + 16 per register part.
    let meta = FormatMeta::new(vec![
        FormatPartMeta::Text("abcd".to_string()),
        FormatPartMeta::Reg(3),
        FormatPartMeta::Reg(4),
    ]);
    assert_eq!(meta.capacity, 4 + 16 + 16);
    assert_eq!(FormatMeta::new(vec![]).capacity, 0);

    // Compiler emission stores the precomputed capacity on the
    // proto, and it survives the shared-proto round trip.
    let stmts = levitas_syntax::parse_source("x = 1\nf\"ab{x}c{x}def\"").expect("parse");
    let (protos, _globals) =
        levitas_executor::vm::disasm::compile_for_disassembly(&stmts).expect("compile");
    let proto = &protos[0];
    assert_eq!(proto.formats.len(), 1);
    assert_eq!(proto.formats[0].parts.len(), 5);
    assert_eq!(proto.formats[0].capacity, 2 + 1 + 3 + 16 + 16);
    let shared = proto.to_shared();
    assert_eq!(shared.formats[0].capacity, 38);
    let rebuilt = shared.into_proto();
    assert_eq!(rebuilt.formats[0].capacity, 38);
}

#[test]
fn slice_constant_bounds_are_const_metadata() {
    use levitas_executor::vm::bytecode::SliceBoundMeta;
    // Literal and constant-folded bounds (including unary minus and
    // infix literal arithmetic) are stored as constant-pool indices;
    // variable bounds stay register operands.
    let stmts = levitas_syntax::parse_source(
        "function g(xs, a) { return [xs[1:a:-1], xs[1 + 1:4], xs[a:]] }",
    )
    .expect("parse");
    let (protos, _globals) =
        levitas_executor::vm::disasm::compile_for_disassembly(&stmts).expect("compile");
    let all: Vec<_> = protos.iter().flat_map(|p| p.slices.iter()).collect();
    assert_eq!(all.len(), 3, "proto slices: {all:?}");
    let const_value = |proto: &levitas_executor::vm::Proto, bound: &SliceBoundMeta| match bound {
        SliceBoundMeta::Const(k) => proto.constants[*k as usize].clone(),
        SliceBoundMeta::Reg(r) => panic!("expected const bound, got reg {r}"),
    };
    let fn_proto = protos
        .iter()
        .find(|p| p.slices.len() == 3)
        .expect("function proto with three slices");
    assert_eq!(const_value(fn_proto, &fn_proto.slices[0].start.unwrap()), Value::int(1));
    assert!(matches!(fn_proto.slices[0].stop, Some(SliceBoundMeta::Reg(_))));
    assert_eq!(const_value(fn_proto, &fn_proto.slices[0].step.unwrap()), Value::int(-1));
    assert_eq!(const_value(fn_proto, &fn_proto.slices[1].start.unwrap()), Value::int(2));
    assert_eq!(const_value(fn_proto, &fn_proto.slices[1].stop.unwrap()), Value::int(4));
    assert!(matches!(fn_proto.slices[2].start, Some(SliceBoundMeta::Reg(_))));
    assert!(fn_proto.slices[2].stop.is_none());
    assert!(fn_proto.slices[2].step.is_none());
}