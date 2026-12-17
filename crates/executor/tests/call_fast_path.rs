//! Regression tests for the streamlined function call/return path
//! (#142): zero/one/four-argument fast paths, keyword/default
//! binding, self binding (direct and captured by nested closures),
//! recursion, mutual recursion, pooled-frame reuse across calls
//! with and without a read self slot, async lazy binding, and the
//! exact arity error diagnostics of the former slow path.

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
