//! Regression tests for the streamlined function call/return path
//! (#142): zero/one/four-argument fast paths, keyword/default
//! binding, self binding (direct and captured by nested closures),
//! recursion, mutual recursion, pooled-frame reuse across calls
//! with and without a read self slot, async lazy binding, and the
//! exact arity error diagnostics of the former slow path. Also
//! covers the #153 sized SmallArgs slices for the builtin, native,
//! and method fast paths (0-5 arguments, exact arity/keyword
//! errors, and argument side-effect order).

use levitas_core::Value;
use levitas_executor::Interpreter;

fn run_vm(src: &str) -> String {
    let tokens = levitas_syntax::lexer::lex(src).expect("lex");
    let stmts = levitas_syntax::parser::parse(tokens).expect("parse");
    let fmt = |res: Result<Option<Value>, levitas_core::RuntimeError>| match res {
        Ok(Some(v)) => format!("ok:{}", v.repr()),
        Ok(None) => "ok:none".to_string(),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    };
    let mut vm = Interpreter::new();
    fmt(vm.run_repl(&stmts))
}

fn check(name: &str, src: &str, expected: &str) {
    let toks = levitas_syntax::lexer::lex(src).unwrap_or_else(|e| panic!("lex {name}: {e:?}"));
    levitas_syntax::parser::parse(toks).unwrap_or_else(|e| panic!("parse {name}: {e:?}"));
    let actual = run_vm(src);
    assert_eq!(actual, expected, "case {name}:\nsource:\n{src}");
}

#[test]
fn zero_arg_call_fast_path() {
    check(
        "zero_arg_loop",
        "function forty_two() { return 42 }\ns = 0\nfor i in range(100) { s += forty_two() }\ns",
        "ok:4200",
    );
}

#[test]
fn one_and_four_arg_call_fast_paths() {
    check(
        "one_and_four_args",
        "function id(x) { return x }\nfunction sum4(a, b, c, d) { return a + b + c + d }\ns = 0\nfor i in range(100) { s += id(i) + sum4(1, 2, 3, 4) }\ns",
        "ok:5950",
    );
}

#[test]
fn many_params_call() {
    let params: Vec<String> = (0..20).map(|i| format!("p{i}")).collect();
    let args: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    let src = format!(
        "function f({}) {{ return {} }}\nf({})",
        params.join(", "),
        params.join("+"),
        args.join(", ")
    );
    check("twenty_params", &src, "ok:190");
}

#[test]
fn recursion_and_mutual_recursion() {
    check(
        "fib",
        "function fib(n) { if n < 2 { return n } return fib(n - 1) + fib(n - 2) }\nfib(18)",
        "ok:2584",
    );
    check(
        "mutual",
        "function is_even(n) { if n == 0 { return true } return is_odd(n - 1) }\nfunction is_odd(n) { if n == 0 { return false } return is_even(n - 1) }\n[is_even(100), is_odd(100), is_even(7)]",
        "ok:[true, false, false]",
    );
}

#[test]
fn keyword_and_default_binding() {
    check(
        "defaults_and_keywords_looped",
        "function greet(name, punct=\"!\") { return name + punct }\nfunction count(n, acc=100) { if n == 0 { return acc } return count(n - 1, acc=acc + 1) }\ns = 0\nfor i in range(10) { s += count(3) + count(3, acc=7) }\n[greet(\"hi\"), greet(\"hi\", punct=\"?\"), greet(name=\"yo\"), count(n=2, acc=5), s]",
        "ok:[\"hi!\", \"hi?\", \"yo!\", 7, 1130]",
    );
    check(
        "default_reads_earlier_param",
        "function f(a, b=a + 1) { return [a, b] }\n[f(1), f(1, 10), f(a=2)]",
        "ok:[[1, 2], [1, 10], [2, 3]]",
    );
    check(
        "try_finally_with_defaults",
        "function down(n, acc=0) { try { if n == 0 { return acc } return down(n - 1, acc + 1) } finally { } }\n[down(3), down(3, 100)]",
        "ok:[3, 103]",
    );
}

#[test]
fn self_binding_direct_captured_and_skipped() {
    // Reads its own name as a value and calls through the alias.
    check(
        "self_as_value",
        "function count_down(n, acc) { if n == 0 { return acc } me = count_down; return me(n - 1, acc + 1) }\ncount_down(5, 0)",
        "ok:5",
    );
    // A nested closure captures the enclosing function's self slot;
    // skipping self materialization here would break the capture.
    check(
        "self_captured_by_nested_closure",
        "function down(n, acc) { if n == 0 { return acc } inner = () => down(n - 1, acc + 1); return inner() }\ndown(3, 10)",
        "ok:13",
    );
    // Interleave a self-reading recursive function with plain
    // functions that never read self: pooled frames reused across
    // both shapes must not leak a stale self slot or bound params.
    check(
        "interleaved_pooled_shapes",
        "function rec(n) { if n == 0 { return 0 } return rec(n - 1) + 1 }\nfunction plain(x) { return x * 2 }\nfunction plain2(a, b) { return a - b }\n[rec(4), plain(21), plain2(10, 3), rec(2), plain(1)]",
        "ok:[4, 42, 7, 2, 2]",
    );
}

#[test]
fn dynamic_closure_call_fast_path() {
    check(
        "closure_value_call",
        "function make_adder(n) { return (x) => x + n }\nadd_thousand = make_adder(1000)\ns = 0\nfor i in range(10) { s += add_thousand(i) }\ns",
        "ok:10045",
    );
}

#[test]
fn arity_errors_are_exact() {
    check(
        "too_many_positional",
        "function f(a, b) { return a }\nf(1, 2, 3)",
        "err:arity:function 'f' expects at most 2 argument(s), got 3:2",
    );
    check(
        "missing_one",
        "function f(a, b) { return a }\nf(1)",
        "err:arity:function 'f' missing required argument(s): 'b':2",
    );
    check(
        "missing_all",
        "function f(a, b) { return a }\nf()",
        "err:arity:function 'f' missing required argument(s): 'a', 'b':2",
    );
    check(
        "missing_despite_keyword",
        "function f(a, b) { return a }\nf(b=2)",
        "err:arity:function 'f' missing required argument(s): 'a':2",
    );
    check(
        "unexpected_keyword",
        "function f(a, b) { return a }\nf(1, z=2)",
        "err:arity:function 'f' got an unexpected keyword argument 'z':2",
    );
    check(
        "multiple_values",
        "function f(a, b) { return a }\nf(1, a=2)",
        "err:arity:function 'f' got multiple values for argument 'a':2",
    );
    // Successful pooled calls first, then a rejected call: the
    // pushed frame is popped/recycled and the caller stack and
    // error are exactly as before.
    check(
        "error_after_pooled_successes",
        "function f(a, b=10) { return a + b }\ns = 0\nfor i in range(5) { s += f(i) }\nf(1, z=2)",
        "err:arity:function 'f' got an unexpected keyword argument 'z':4",
    );
}

#[test]
fn async_lazy_call_binding() {
    check(
        "async_with_default",
        "async function af(a, b=2) { return a + b }\nt = af(1)\nawait t",
        "ok:3",
    );
    // Binding checks run at lazy-call creation, before any await.
    check(
        "async_missing_at_call",
        "async function af(a, b) { return a + b }\nt = af(1)",
        "err:arity:function 'af' missing required argument(s): 'b':2",
    );
}

#[test]
fn builtin_small_arg_slices() {
    // #153 OP_CALL builtin arm: 0-5 supplied arguments reach the
    // builtin as exactly that slice (sized storage up to four, the
    // pre-sized Vec fallback beyond).
    check(
        "builtin_0_to_5_args",
        "[args(), length(\"abcd\"), range(2, 5), range(0, 10, 3), max(1, 9, 3, 7), max(1, 9, 3, 7, 2), min(4, 2, 8, 1, 6)]",
        "ok:[[], 4, [2, 3, 4], [0, 3, 6, 9], 9, 9, 1]",
    );
}

#[test]
fn builtin_arity_and_keyword_errors_are_exact() {
    check(
        "builtin_zero_for_one",
        "length()",
        "err:arity:length() expects 1 argument(s), got 0:1",
    );
    check(
        "builtin_two_for_one",
        "length(\"a\", \"b\")",
        "err:arity:length() expects 1 argument(s), got 2:1",
    );
    check(
        "builtin_four_for_one",
        "abs(1, 2, 3, 4)",
        "err:arity:abs() expects 1 argument(s), got 4:1",
    );
    check(
        "builtin_one_for_zero",
        "args(1)",
        "err:arity:args() expects 0 argument(s), got 1:1",
    );
    check(
        "builtin_keyword",
        "length(x=[1])",
        "err:arity:length() does not accept keyword arguments:1",
    );
    check(
        "builtin_keyword_after_positional",
        "length([1], extra=2)",
        "err:arity:length() does not accept keyword arguments:1",
    );
}

#[test]
fn local_and_global_method_small_arg_slices() {
    // Local receiver fast path (#153): zero, one, and two arguments.
    check(
        "local_method_0_1_2_args",
        "function f() {\n  xs = [3, 1]\n  n = xs.length()\n  xs.append(2)\n  xs.insert(0, 9)\n  g = xs.get(0)\n  s = \"hi\"\n  return [n, g, xs, s.upper(), s.length()]\n}\nf()",
        "ok:[2, 9, [9, 3, 1, 2], \"HI\", 2]",
    );
    // Bare global receiver fast path (#153): zero, one, and two args.
    check(
        "global_method_0_1_2_args",
        "xs = [1]\nxs.append(2)\nn = xs.length()\nxs.insert(0, 9)\n[n, xs]",
        "ok:[2, [9, 1, 2]]",
    );
}

#[test]
fn temporary_and_captured_receiver_slices() {
    // Slow stack-args path (#153): temporary-value receivers and
    // captured receivers dispatch on the same sized slice.
    check(
        "temporary_receiver_methods",
        "[\"abc\".upper(), \"abc\".length(), [1, 2].length()]",
        "ok:[\"ABC\", 3, 2]",
    );
    check(
        "captured_receiver_zero_arg",
        "function make() {\n  xs = [1, 2, 3]\n  return function() { return xs.length() }\n}\nf = make()\nf()",
        "ok:3",
    );
    check(
        "captured_receiver_mutation_error",
        "function make() {\n  xs = [1]\n  f = function() { return xs.append(2) }\n  return f()\n}\nmake()",
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3",
    );
}

#[test]
fn method_arity_and_keyword_errors_are_exact() {
    check(
        "local_method_four_args_for_append",
        "function f() { xs = [1]; return xs.append(1, 2, 3, 4) }\nf()",
        "err:arity:append() expects 1 argument(s), got 4:1",
    );
    check(
        "local_method_zero_args_for_append",
        "function f() { xs = [1]; xs.append(); return xs }\nf()",
        "err:arity:append() expects 1 argument(s), got 0:1",
    );
    check(
        "global_method_five_args_for_append",
        "xs = [1]\nxs.append(1, 2, 3, 4, 5)",
        "err:arity:append() expects 1 argument(s), got 5:2",
    );
    check(
        "local_method_keyword",
        "function f() { xs = [1]; xs.append(x=2); return xs }\nf()",
        "err:arity:append() does not accept keyword arguments:1",
    );
    check(
        "global_method_keyword",
        "xs = [1]\nxs.append(x=2)",
        "err:arity:append() does not accept keyword arguments:2",
    );
    check(
        "temporary_method_keyword",
        "[1].append(x=2)",
        "err:arity:append() does not accept keyword arguments:1",
    );
}

#[test]
fn argument_side_effect_order_is_preserved() {
    // Builtin arm: side effects run in source order and the slice
    // holds the values in position (four-arg sized storage, then
    // the >4 Vec fallback).
    check(
        "builtin_arg_order",
        "log = []\nfunction mark(v) { log.append(v); return v }\na = max(mark(3), mark(9), mark(4), mark(7))\nb = max(mark(1), mark(8), mark(2), mark(6), mark(5))\n[log, a, b]",
        "ok:[[3, 9, 4, 7, 1, 8, 2, 6, 5], 9, 8]",
    );
    // Local method arm: insert(index, value) only succeeds with the
    // arguments in their supplied positions, and the log proves
    // left-to-right evaluation.
    check(
        "local_method_arg_order",
        "log = []\nfunction mark(v) { log.append(v); return v }\nfunction f() {\n  xs = []\n  xs.insert(mark(0), mark(42))\n  return [log, xs]\n}\nf()",
        "ok:[[0, 42], [42]]",
    );
    // Global receiver arm: the receiver is resolved after argument
    // evaluation, so the argument call's append to the same global
    // list lands first.
    check(
        "global_receiver_after_args",
        "xs = [1]\nfunction side() { xs.append(2); return 99 }\nxs.append(side())\nxs",
        "ok:[1, 2, 99]",
    );
}

#[test]
fn range_prepare_small_arg_slices() {
    // OP_FOR_RANGE_PREPARE (#153 audit site): one- and three-register
    // prepares reach range_spec as exactly that slice (the two-register
    // prepare is covered by vm_regression's range(3, 1) case).
    check(
        "range_prepare_1_and_3_args",
        "a = []\nfor i in range(3) { a.append(i) }\nb = []\nfor i in range(1, 6, 2) { b.append(i) }\nc = []\nfor i in range(5, 0, -2) { c.append(i) }\n[a, b, c]",
        "ok:[[0, 1, 2], [1, 3, 5], [5, 3, 1]]",
    );
    check(
        "range_prepare_zero_step",
        "for i in range(1, 5, 0) { }",
        "err:value:range() step must not be zero:1",
    );
}
