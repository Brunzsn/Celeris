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
fn wide_operands() {
    // >255 locals exercise the WIDE operand escape for register/slot indices.
    let mut src = String::from("function f() {\n");
    for i in 0..320 {
        src.push_str(&format!("v{} = {}\n", i, i));
    }
    src.push_str("return [v0, v127, v256, v319]\n}\nf()");
    check("wide_locals", &src, "ok:[0, 127, 256, 319]");

    // >255 distinct constants exercise wide constant-pool indices.
    let mut src = String::from("function f() {\nreturn [");
    for i in 0..330 {
        src.push_str(&format!("\"s{}\"", i));
        if i != 329 { src.push(','); }
    }
    src.push_str("]\n}\nf()");
    let expected_list: Vec<String> = (0..330).map(|i| format!("\"s{}\"", i)).collect();
    let expected = format!("ok:[{}]", expected_list.join(", "));
    check("wide_constants", &src, &expected);

    // >255 child protos exercise wide closure proto ids.
    let mut src = String::from("[");
    for i in 0..300 {
        src.push_str(&format!("(x = {}) => x", i));
        if i != 299 { src.push(','); }
    }
    src.push_str("]\n");
    check("wide_children", &format!("fs = {}\na = fs[0]()\nb = fs[255]()\nc = fs[299]()\n[a, b, c]", src), "ok:[0, 255, 299]");

    // A very large conditional body uses long absolute jumps (>16-bit range).
    let mut src = String::from("function f(flag) {\n  y = 0\n  if flag {\n");
    for _ in 0..9000 {
        src.push_str("    y += 1\n");
    }
    src.push_str("  } else {\n    y = 2\n  }\n  return y\n}\n[f(1), f(0)]");
    check("long_conditional_jump", &src, "ok:[9000, 9000]");
}

#[test]
fn keyword_binding_wide() {
    // #60: a wide function called with many keyword arguments in
    // reverse order (every name lookup walks far) inside a loop.
    // Exact structural results at this scale are the evidence of
    // linear per-call binding; no wall-clock assertion.
    const N: usize = 320;
    const ITERS: i64 = 50;
    let params: Vec<String> = (0..N).map(|i| format!("p{i}")).collect();
    let sum_expr = params.join("+");
    let reversed: Vec<String> = (0..N).rev().map(|i| format!("p{i}={i}")).collect();
    let sum_n: i64 = (0..N as i64).sum();
    let head = format!("function f({}) {{ return [p0, p{}, p{}, {}] }}\n", params.join(", "), N - 1, N / 2, sum_expr);
    let tail = format!("[0, {}, {}, {}]", N - 1, N / 2, sum_n);

    // All-keyword, reversed, looped.
    let src = format!(
        "{}total = 0\ni = 0\nwhile i < {} {{ r = f({}) total = total + r[3] i = i + 1 }}\n[r, total]",
        head,
        ITERS,
        reversed.join(", ")
    );
    check("wide_kwargs_reversed", &src, &format!("ok:[{}, {}]", tail, sum_n * ITERS));

    // All-positional at the same width.
    let positional: Vec<String> = (0..N).map(|i| i.to_string()).collect();
    let src = format!("{}f({})", head, positional.join(", "));
    check("wide_positional", &src, &format!("ok:{}", tail));

    // Mixed: first half positional, second half keyword reversed.
    let pos: Vec<String> = (0..N / 2).map(|i| i.to_string()).collect();
    let kw: Vec<String> = (0..N / 2).rev().map(|i| format!("p{}={}", N / 2 + i, N / 2 + i)).collect();
    let src = format!("{}f({}, {})", head, pos.join(", "), kw.join(", "));
    check("wide_mixed_args", &src, &format!("ok:{}", tail));

    // Defaults at width: second half defaulted and omitted.
    let params_d: Vec<String> = (0..N)
        .map(|i| if i >= N / 2 { format!("p{i}={i}") } else { format!("p{i}") })
        .collect();
    let head_d = format!("function f({}) {{ return [p0, p{}, p{}, {}] }}\n", params_d.join(", "), N - 1, N / 2, sum_expr);
    let kw_first: Vec<String> = (0..N / 2).rev().map(|i| format!("p{i}={i}")).collect();
    let src = format!("{}f({})", head_d, kw_first.join(", "));
    check("wide_kw_defaults", &src, &format!("ok:{}", tail));

    // Error precedence at width, caught structurally.
    let catch = |call: String| format!("{}r = none\ntry {{ {} }} catch e {{ r = [e.kind, e.message] }}\nr", head, call);
    // Unexpected keyword after every valid keyword.
    let src = catch(format!("f({}, zz=1)", reversed.join(", ")));
    check("wide_unexpected_kw", &src, "ok:[\"arity\", \"function 'f' got an unexpected keyword argument 'zz'\"]");
    // Duplicate value: positional p0 plus every keyword (p0 last).
    let src = catch(format!("f(999, {})", reversed.join(", ")));
    check("wide_multiple_values", &src, "ok:[\"arity\", \"function 'f' got multiple values for argument 'p0'\"]");
    // Too many positional beats the unknown keyword.
    let many: Vec<String> = (0..=N).map(|_| "0".to_string()).collect();
    let src = catch(format!("f({}, zz=1)", many.join(", ")));
    check("wide_too_many_positional", &src, &format!("ok:[\"arity\", \"function 'f' expects at most {} argument(s), got {}\"]", N, N + 1));
    // Missing the last required parameter.
    let missing_kw: Vec<String> = (0..N - 1).rev().map(|i| format!("p{i}={i}")).collect();
    let src = catch(format!("f({})", missing_kw.join(", ")));
    check("wide_missing_required", &src, "ok:[\"arity\", \"function 'f' missing required argument(s): 'p319'\"]");
}

#[test]
fn vm_regression_programs() {
    let cases: &[(&str, &str, &str)] = &[
        ("nested_try_return", "function f(){ try { return 1 } finally { try { return 2 } finally { } } } f()", "ok:2"),
        ("nested_finally_order", "log=[]\nfunction f(){ try { try { log.append(1); return 9 } finally { log.append(2) } } finally { log.append(3) } }\n[f(), log]", "ok:[9, [1, 2, 3]]"),
        ("nested_loop_finally", "log=[]\nfunction f(){ i=0\n while i < 3 { i += 1\n  try { if i == 2 { continue }\n   if i == 3 { break }\n   log.append(i) } finally { log.append(i*10) } }\n return log }\nf()", "ok:[1, 10, 20, 30]"),
        ("try_finally_inner_loop", "log=[]\ntry { for i in [1,2,3] { try { if i==2 { break }\n log.append(i) } finally { log.append(-i) } } } finally { log.append(99) }\nlog", "ok:[1, -1, -2, 99]"),
        ("try_finally_continue_outer", "log=[]\ni=0\nwhile i < 3 { i += 1\n try { try { if i==2 { continue }\n log.append(i) } finally { log.append(i*10) } } finally { log.append(i*100) } }\nlog", "ok:[1, 10, 100, 20, 200, 3, 30, 300]"),
        ("finally_error_caught_outer", "s=[]\ntry { try { throw \"a\" } finally { throw \"b\" } } catch e { s.append(e.kind + \":\" + e.message) }\ns", "ok:[\"user:b\"]"),
        ("catch_binding_uninit_closure_before", "function f(){ g=() => e\n try { throw \"x\" } catch e { }\n return g() }\nf()", "err:undefined:local variable 'e' is used before assignment:1"),
        ("closure_nested_capture_chain", "function f(){ a=1\n function g(){ b=2\n  return () => () => a+b }\n return g() }\nf()()()", "ok:3"),
        ("closure_uninit_outer_nested", "function f(){ g = () => () => x\n x = 5\n return g()() }\nf()", "err:undefined:local variable 'x' is used before assignment:1"),
        ("closure_loop_fresh", "fs=[]\nfor i in [1,2,3] { fs.append(() => i) }\n[f[0](), f[1](), f[2]()]", "err:undefined:undefined variable 'f':3"),
        ("method_order_error", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P { x }\np=P{x:1}\ntry { p.z.copy(t(1)) } catch e { log.append(e.kind) }\nlog", "ok:[1, \"key\"]"),
        ("place_order_rhs_idx_error", "log=[]\nfunction t(v){ log.append(v); return v }\na=[10]\nrecord P{x}\np=P{x:[1]}\ntry { p.x[t(0)] = t(2) } catch e { log.append(e.kind) }\n[a,p,log]", "ok:[[10], P { x: [2] }, [2, 0]]"),
        ("place_captured_errors", "function make(){ xs=[1]\n try { xs.append(2) } catch e { return [e.kind,e.message] } }\nmake()", "ok:none"),
        ("compound_local_place", "record P { xs }\np = P { xs: [1,2] }\np.xs[0] += 10\np", "ok:P { xs: [11, 2] }"),
        ("destructure_nested", "[x, [y, z]] = [5, [6, 7]]\n[x, y, z]", "ok:[5, 6, 7]"),
        ("construct_enum_unknown_side_effect", "enum E { A { x } }\nlog=[]\nfunction t(v){ log.append(v); return v }\ntry { E.B { x: t(1) } } catch e { log.append(e.kind) }\nlog", "ok:[\"type\"]"),
        ("construct_record_unknown_side_effect", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P { x, y }\ntry { P { x: t(1) } } catch e { log.append(e.kind) }\nlog", "ok:[1, \"value\"]"),
        ("construct_record_bad_head_side_effect", "record P { x }\nlog=[]\nfunction t(v){ log.append(v); return v }\ntry { n = P.Circle { x: t(1) } } catch e { log.append(e.kind) }\nlog", "ok:[\"type\"]"),
        ("match_block_return", "function f(v){ r = match v { 1 => { mark = 9; return 42 } _ => 7 }; return [r, mark] }\nf(1)", "ok:42"),
        ("match_guard_binding_remains", "function f(v){ r = match v { x if x > 10 => x\n 2 => 20 }\n return r }\nf(2)", "ok:20"),
        ("match_no_match", "try { match 9 { 1 => 2 } } catch e { [e.kind,e.message] }", "ok:none"),
        ("match_pattern_head_error_priority", "enum A { X }\nenum B { Y }\ntry { match A.X { A.Y => 1\n Missing.Z => 2 } } catch e { [e.kind,e.message] }", "ok:none"),
        ("match_variant_bind", "enum E { Pair { a, b } }\nv=E.Pair { a: 1, b: 2 }\nmatch v { E.Pair { a, b } => a+b }", "ok:3"),
        ("return_inside_default_match", "function f(x = match 1 { _ => { return 5 } }) { return x }\nf()", "ok:5"),
        ("break_inside_default_match", "function f(x = match 1 { _ => { break } }) { }\ntry { f() } catch e { [e.kind,e.message] }", "ok:none"),
        ("break_toplevel_try", "try { break } finally { x = 5 }", "err:value:'break' outside a loop:1"),
        ("continue_toplevel_try_catch", "try { continue } catch e { x = e.kind }", "err:value:'continue' outside a loop:1"),
        ("return_toplevel_try_catch", "try { return 5 } catch e { x = e.kind }", "err:value:'return' outside a function:1"),
        ("sort_key_error", "xs=[1,2]\ntry { xs.sort((x) => 1/0) } catch e { [e.kind,e.message,xs] }", "ok:none"),
        ("sort_nested_place", "record B { items }\nb=B { items: [3,1,2] }\nb.items.sort()\nb", "ok:B { items: [1, 2, 3] }"),
        ("mutating_temp_paren", "record B { items }\nb=B { items: [3,1,2] }\n(b.items).sort()\nb", "ok:B { items: [3, 1, 2] }"),
        ("map_key_validation_order", "log=[]\nfunction t(v){ log.append(v); return v }\ntry { m = { [t(1)]: t(2) } } catch e { log.append(e.kind) }\nlog", "ok:[1, 2]"),
        ("if_expr_truthiness", "r=[]\nfor v in [none,false,0,\"\",[],{}] { r.append(if v { 1 } else { 0 }) }\nr", "ok:[0, 0, 1, 1, 1, 1]"),
        ("and_or_values", "r=[]\nfor v in [none,false,0,\"\",[],{}] { r.append([v and 7, v or 8]) }\nr", "ok:[[false, true], [false, true], [true, true], [true, true], [true, true], [true, true]]"),
        ("global_static_before_assign", "function f(){ return g }\ntry { f() } catch e { [e.kind,e.message] }\ng = 1", "ok:none"),
        ("catch_top_level_import_ish", "try { throw \"x\" } catch e { e.message }", "ok:none"),
        ("slice_edges", "[[1,2,3,4][::-1], \"abcd\"[::2], b\"abcd\"[::-1], [1,2,3][3:0:-1]]", "ok:[[4, 3, 2, 1], \"ac\", b\"dcba\", [3, 2]]"),
        ("bytes_mutate_cow", "a=b\"abc\"\nb=a\nb[0]=88\n[a,b]", "ok:[b\"abc\", b\"Xbc\"]"),
        ("record_cow_nested", "record I{v}\nrecord O{i,xs}\no=O{i:I{v:1},xs:[1]}\np=o\np.i.v=2\np.xs.append(2)\n[o,p]", "ok:[O { i: I { v: 1 }, xs: [1] }, O { i: I { v: 2 }, xs: [1, 2] }]"),
        ("enum_equality_nullary", "enum C { R, G, B { x } }\n[C.R == C.R, C.R == C.G, C.R == C.B { x: 1 }, C.B{x:1} == C.B{x:2}]", "ok:[true, false, false, false]"),
        ("format_values", "record P{x}\nf\"{P{x:1}} {1.0} {true} {[1,2]}\"", "ok:\"P { x: 1 } 1 true [1, 2]\""),
        ("defaults_keyword_order", "log=[]\nfunction t(v){ log.append(v); return v }\nfunction f(a=t(1), b=t(2)) { return [a,b] }\n[f(), f(b=t(9)), f(t(5)), log]", "ok:[[1, 2], [1, 9], [5, 2], [1, 2, 9, 1, 5, 2]]"),
        ("defaults_error_precedence", "function f(a, b=2) { return [a,b] }\ntry { f() } catch e { [e.kind,e.message] }\ntry { f(1,2,3) } catch e { [e.kind,e.message] }\ntry { f(1, c=3) } catch e { [e.kind,e.message] }", "ok:none"),
        ("method_keyword_after_receiver_error", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P{x}\np=P{x:1}\ntry { p.z.copy(x=t(1)) } catch e { [e.kind,e.message,log] }", "ok:none"),
        ("mutating_builtin_root", "try { print.append(1) } catch e { [e.kind,e.message] }", "ok:none"),
        ("bound_builtin_shadow_mutate", "print = [1]\nprint.append(2)\nprint", "ok:[1, 2]"),
        ("nested_named_function_recursion", "function outer(){ function fact(n){ if n<=1 { return 1 }\n return n*fact(n-1) }\n return fact(5) }\nouter()", "ok:120"),
        ("named_function_expr_recursion", "f = function fact(n){ if n<=1 { return 1 }\n return n*fact(n-1) }\nf(5)", "ok:120"),
        ("for_destructure_nested", "s=0\nfor [a,[b,c]] in [[1,[2,3]],[4,[5,6]]] { s += a+b+c }\ns", "ok:21"),
        ("for_map_snapshot", "m={\"a\":1,\"b\":2}\nr=[]\nfor k in m { m[k]=0\n r.append(k) }\n[m,r]", "ok:[{\"a\": 0, \"b\": 0}, [\"a\", \"b\"]]"),
        ("for_host_like_string", "r=[]\nfor c in \"a😀b\" { r.append(c) }\nr", "ok:[\"a\", \"😀\", \"b\"]"),
        ("list_repeat_cow", "a=[1]\nb=a*3\nb.append(2)\n[a,b]", "ok:[[1], [1, 1, 1, 2]]"),
        ("record_zero_construct", "record E{}\n[E{}, E{} == E{}]", "ok:[E {}, true]"),
        ("enum_zero_variant_braces", "enum C { R, G {x} }\n[C.R == C.R {}, type(C.R)]", "ok:[true, \"C\"]"),
        ("toplevel_break_line_match_block", "x = match 1 {\n _ => {\n   break\n }\n}", "err:value:'break' outside a loop:1"),
        ("toplevel_return_line_if", "if true {\n  x = 1\n  return 5\n}", "err:value:'return' outside a function:1"),
        ("toplevel_return_line_try_finally", "try {\n  return 5\n} finally {\n  x = 1\n}", "err:value:'return' outside a function:1"),
        ("function_break_line_call", "function f(){\n  break\n}\ntry {\n  f()\n} catch e {\n  [e.kind, e.message, e.line]\n}", "err:type:error has no attribute 'line' (methods must be called):7"),
        ("default_break_function_line", "function f(a = match 1 {\n _ => {\n  break\n }\n}){}\ntry {\n f()\n} catch e {\n [e.kind, e.message, e.line]\n}", "err:type:error has no attribute 'line' (methods must be called):9"),
    ];
    for (name, src, expected) in cases {
        check(name, src, expected);
    }
}
#[test]
fn iteration_snapshots_and_range_loops() {
    // COW-handle snapshots: mutating the source container during iteration
    // must not change the already-captured snapshot items.
    check(
        "for_list_snapshot_mutation",
        "xs=[1,2,3]\nr=[]\nfor x in xs { r.append(x)\n xs.append(9)\n xs[0]=0 }\n[r,xs]",
        "ok:[[1, 2, 3], [0, 2, 3, 9, 9, 9]]",
    );
    check(
        "for_map_snapshot_insert",
        "m={\"a\":1}\nr=[]\nfor k in m { r.append(k)\n m[\"b\"]=2 }\n[r,m]",
        "ok:[[\"a\"], {\"a\": 1, \"b\": 2}]",
    );
    check(
        "for_bytes_snapshot_mutation",
        "b=b\"ab\"\nr=[]\nfor v in b { r.append(v)\n b.append(65) }\n[r,b]",
        "ok:[[97, 98], b\"abAA\"]",
    );

    // Counted range-loop lowering preserves range() validation, values,
    // negative steps, empty loops, shadowing fallback, and loop control.
    check(
        "for_range_basic",
        "r=[]\nfor i in range(3) { r.append(i) }\nr",
        "ok:[0, 1, 2]",
    );
    check(
        "for_range_negative_step",
        "r=[]\nfor i in range(5,0,-2) { r.append(i) }\nr",
        "ok:[5, 3, 1]",
    );
    check(
        "for_range_empty_retains_binding",
        "i=9\nr=[]\nfor i in range(3,1) { r.append(i) }\n[r,i]",
        "ok:[[], 9]",
    );
    check(
        "for_range_global_binding",
        "i=99\ns=0\nfor i in range(4) { s += i }\n[s,i]",
        "ok:[6, 3]",
    );
    check(
        "for_range_break_continue",
        "r=[]\nfor i in range(5) { if i == 3 { break }\n if i == 1 { continue }\n r.append(i) }\nr",
        "ok:[0, 2]",
    );
    check(
        "for_range_shadowed_global",
        "range=(n) => [7,8]\nr=[]\nfor i in range(2) { r.append(i) }\nr",
        "ok:[7, 8]",
    );
    check(
        "for_range_shadowed_local",
        "function f(){ range=(n) => [7,8]\n r=[]\n for i in range(2) { r.append(i) }\n return r }\nf()",
        "ok:[7, 8]",
    );
    check(
        "for_range_keyword_falls_back",
        "function f(){ try { for i in range(stop=3) { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"arity\", \"range() does not accept keyword arguments\"]",
    );
    check(
        "for_range_zero_step_error",
        "function f(){ try { for i in range(3,2,0) { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"value\", \"range() step must not be zero\"]",
    );
    check(
        "for_range_arg_error",
        "function f(){ try { for i in range(\"x\") { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"type\", \"range() argument must be a number, got string\"]",
    );
}

#[test]
fn dispatch_fast_path_regressions_141() {
    // #141: the tight dispatch loop fast path must be indistinguishable
    // from the former per-instruction vm_step envelope: identical
    // values, identical error kind/message/line (errors delegate to
    // vm_step, which owns line_for), across control flow, exceptions
    // and finally, wide operands, and async suspension.
    // Runtime (non-constant-foldable) operands via parameters, so
    // every case below executes the dispatch-loop fast path (or its
    // documented delegation) instead of compile-time folding.
    check(
        "int_runtime_ops",
        "function f(a, b) { return [a + b, a - b, a * b, a / b, a % b, a ** b, a & b, a | b, a ^ b, a << b, a >> b, a < b, a <= b, a > b, a >= b, a == b, a != b] } [f(12, 5), f(7, 2)]",
        "ok:[[17, 7, 60, 2.4, 2, 248832, 4, 13, 9, 384, 0, false, false, true, true, false, true], [9, 5, 14, 3.5, 1, 49, 2, 7, 5, 28, 1, false, false, true, true, false, true]]",
    );
    check(
        "float_mixed_runtime_ops",
        "function g(x, y) { return [x + y, x - y, x * y, x / y, x % y, x < y, x == y, x != y] } [g(7.5, 2.0), g(1, 0.5)]",
        "ok:[[9.5, 5.5, 15, 3.75, 1.5, false, false, true], [1.5, 0.5, 0.5, 2, 0, false, false, true]]",
    );
    check(
        "mixed_and_string_eq_via_vars",
        "function h(a, b) { return [a == b, a != b] } [h(1, 1.0), h(1, 2.0), h(\"x\", \"x\"), h(\"x\", \"y\")]",
        "ok:[[true, false], [false, true], [true, false], [false, true]]",
    );
    check(
        "unary_runtime_ops",
        "function u(a, b, c) { return [-a, not b, ~c] } [u(5, true, 5), u(2.5, none, 5.0)]",
        "ok:[[-5, false, -6], [-2.5, true, -6]]",
    );
    check(
        "bitnot_nonintegral_delegates",
        "function u(c) { return ~c }\ntry { r = u(2.5) } catch e { r = [e.kind, e.message] }\nr",
        "ok:[\"value\", \"bitwise operand must be an integer\"]",
    );
    // The captured variable is first bound standalone (t = v), so
    // materialisation goes through compile_expr(Var) ->
    // emit_load_name -> OP_LOAD_CAPTURE (compiler.rs), NOT through
    // the OP_BINARY_SRC capture-source path that 'v + 1' alone takes.
    // A separate disassembly test below pins the emitted opcode.
    check(
        "load_capture_runtime",
        "function make(v) { return function() { t = v; return t + 1 } }\nfunction make2(v) { return function() { t = v; return t * 2 } }\n[make(41)(), make2(21)()]",
        "ok:[42, 42]",
    );
    check(
        "int_overflow_line",
        "x = 9223372036854775807\ny = x + 1\ny",
        "err:value:integer overflow:2",
    );
    check(
        "div_zero_catch_finally",
        "log = []\ntry {\n  x = 1 / 0\n} catch e {\n  log.append([e.kind, e.message])\n} finally {\n  log.append(\"fin\")\n}\nlog",
        "ok:[[\"zero_division\", \"division by zero\"], \"fin\"]",
    );
    check(
        "range_loop_local_break_continue",
        "function f() {\n  s = 0\n  for i in range(10) {\n    if i == 3 { continue }\n    if i == 8 { break }\n    s += i\n  }\n  return s\n}\nf()",
        "ok:25",
    );
    check(
        "while_loop_backedge",
        "function f() {\n  i = 0\n  s = 0\n  while i < 100 {\n    s += i\n    i += 1\n  }\n  return [s, i]\n}\nf()",
        "ok:[4950, 100]",
    );
    check(
        "uninitialized_local_caught",
        "function f() {\n  try { return x } catch e { return [e.kind, e.message] }\n  x = 1\n}\nf()",
        "ok:[\"undefined\", \"local variable 'x' is used before assignment\"]",
    );
    check(
        "shift_and_type_errors_caught",
        "log = []\ntry { x = 1 << 64 } catch e { log.append([e.kind, e.message]) }\ntry { y = \"a\" - 1 } catch e { log.append([e.kind, e.message]) }\nlog",
        "ok:[[\"value\", \"shift count out of range\"], [\"type\", \"left operand must be a number, got string\"]]",
    );
    check(
        "finally_error_propagates",
        "log = []\nfunction f() {\n  try {\n    x = 10 / 0\n  } finally {\n    log.append(1 + 2)\n  }\n}\ntry { f() } catch e { log.append(e.kind) }\nlog",
        "ok:[3, \"zero_division\"]",
    );
    check(
        "async_range_loop_await",
        "async function g() { return 1 }\nasync function f() {\n  s = 0\n  for i in range(4) {\n    s += i\n    await g()\n  }\n  return s\n}\nawait f()",
        "ok:6",
    );
    // Wide (>255) local slots delegate through the wide decode path.
    let mut src = String::from("function f() {\n");
    for i in 0..260 {
        src.push_str(&format!("v{} = {}\n", i, i));
    }
    src.push_str("return v259 + v0 + 1\n}\nf()");
    check("wide_local_arith", &src, "ok:260");
}

#[test]
fn load_capture_emits_op_load_capture_141() {
    // Empirical opcode-path evidence for the fast OP_LOAD_CAPTURE arm
    // (#141 round 3): a standalone capture bind compiles through
    // compile_expr(Var) -> emit_load_name -> OP_LOAD_CAPTURE, while a
    // capture used directly as a binary operand compiles to
    // OP_BINARY_SRC with a Capture value source (no load emitted).
    use levitas_executor::vm::disasm::{compile_for_disassembly, disassemble_protos};
    let src = "function make(v) { return function() { t = v; return t + 1 } }\nmake(41)()";
    let stmts = levitas_syntax::parse_source(src).expect("parse");
    let (protos, globals) = compile_for_disassembly(&stmts).expect("compile");
    let text = disassemble_protos(&protos, &globals);
    assert!(text.contains("LOAD_CAPTURE"), "standalone capture bind must emit OP_LOAD_CAPTURE:\n{text}");

    let src2 = "function make(v) { return () => v + 1 }\nmake(41)()";
    let stmts2 = levitas_syntax::parse_source(src2).expect("parse2");
    let (protos2, globals2) = compile_for_disassembly(&stmts2).expect("compile2");
    let text2 = disassemble_protos(&protos2, &globals2);
    assert!(text2.contains("BINARY_SRC"), "direct binary capture must emit OP_BINARY_SRC:\n{text2}");
    assert!(!text2.contains("LOAD_CAPTURE"), "direct binary capture must not emit OP_LOAD_CAPTURE:\n{text2}");
}

#[test]
fn deep_recursion_reuses_pooled_frames() {
    // #97: depth-200 mutual recursion exceeds the old 16-frame pool
    // cap; repeated chains (both parities), keyword/default binding,
    // and try/finally recursion on pooled frames must all stay exact
    // (no stale registers, bound_params, or try_states).
    check(
        "deep_mutual_recursion_pool_reuse",
        "function even(n) { if n == 0 { return true } return odd(n - 1) }\nfunction odd(n) { if n == 0 { return false } return even(n - 1) }\nfunction count(n, acc=100) { if n == 0 { return acc } return count(n - 1, acc=acc + 1) }\nfunction down(n) { try { if n == 0 { return 0 } return down(n - 1) + 1 } finally { } }\ns = 0\nt = 0\nfor i in range(20) { if even(200) { s += 1 } }\nfor i in range(20) { if even(199) { t += 1 } }\n[s, t, count(3), count(3, acc=7), count(0), down(200)]",
        "ok:[20, 0, 103, 10, 100, 200]",
    );
}

#[test]
fn generalized_index_and_branch_opcodes() {
    // Chained indexing is no longer fixed to obj[i][j]: deeper paths,
    // negative/constant keys, and string/bytes final rows all use the
    // same OP_GET_INDEX_PATH / ValueSource::Index path metadata.
    check(
        "chained_index_depth_and_keys",
        "g = [[[1, 2], [3, 4]], [[5, 6], [7, 8]]]\na = g[1][0][1]\nb = g[0][1][0]\nc = g[-1][-1][-1]\nd = [[\"ab\", \"cd\"], [\"ef\", \"gh\"]]\ne = d[1][1][0]\nf = [[b\"xy\"], [b\"z\"]][1][0][0]\n[a, b, c, e, f]",
        "ok:[6, 3, 8, \"g\", 122]",
    );

    // Truthiness branches on single and nested index paths share the
    // generalized OP_JUMP_IF_VALUE metadata source.
    check(
        "index_truthiness",
        "a = [[false, true], [2, none]]\nr = []\nfor i in range(2) { for j in range(2) { if a[i][j] { r.append([i, j]) } } }\nr",
        "ok:[[0, 1], [1, 0]]",
    );

    // Indexed operands work on either side of any binary operator via
    // BINARY_SRC, not just local + container[const].
    check(
        "index_binary_sources",
        "xs = [10, 20, 30]\ni = 1\nr = [xs[i] - 5, 100 - xs[i], xs[0] + xs[2], xs[i] * 2]\ni = 2\n[r, xs[i] + xs[0]]",
        "ok:[[15, 80, 40, 40], 40]",
    );

    // length() comparisons are generalized to any comparison op and
    // constant/local rhs through ValueSource::Length.
    check(
        "length_compare_generalized",
        "xs = [1, 2, 3]\ns = \"hello\"\nm = {1: \"a\"}\nflags = [length(xs) > 0, length(xs) == 3, length(xs) < 2, length(s) == 5, length(s) >= 5, length(m) == 0]\nflags",
        "ok:[true, true, false, true, true, false]",
    );

    // Short-circuit AND/OR chains of pure comparisons (including index
    // paths and length()) lower to one OP_JUMP_IF_CMP_CHAIN branch.
    check(
        "comparison_chain_and_or",
        "g = [[1, 2], [3, 4]]\nfunction inside(r, c, rows, cols) { if r >= 0 and r < rows and c >= 0 and c < cols { return true } return false }\nfunction edge(x, n) { if x < 0 or x >= n or x == 5 { return true } return false }\nfunction at(r, c) { if g[r][c] == 4 { return \"four\" } if g[r][c] > 2 { return \"big\" } return \"small\" }\n[inside(1, 2, 3, 4), inside(-1, 0, 3, 4), edge(5, 10), edge(4, 10), at(0, 0), at(1, 0), at(1, 1)]",
        "ok:[true, false, true, false, \"small\", \"big\", \"four\"]",
    );

    // Disassembly exposes the generalized opcodes (and none of the old
    // pattern-specific names removed by the refactor).
    use levitas_executor::vm::disasm::{compile_for_disassembly, disassemble_protos};
    let src = "function f(a, i, j, n) {\n  x = a[i][j]\n  if a[i][j] { return 1 }\n  if length(a) == 0 or length(a) < n { return 2 }\n  if i < 0 or i >= n or j < 0 or j >= n { return a[i][j] + 1 }\n  return x\n}\nf([[1]], 0, 0, 1)";
    let stmts = levitas_syntax::parse_source(src).expect("parse");
    let (protos, globals) = compile_for_disassembly(&stmts).expect("compile");
    let text = disassemble_protos(&protos, &globals);
    for op in ["GET_INDEX_PATH", "JUMP_IF_VALUE", "JUMP_IF_CMP_CHAIN", "BINARY_SRC"] {
        assert!(text.contains(op), "expected {op} in disassembly:\n{text}");
    }
    for old in [
        "INDEX_BINARY_CONST",
        "JUMP_IF_RANGE_CHAIN",
        "GET_INDEX2",
        "JUMP_IF_INDEX2",
        "JUMP_IF_CMP_INDEX2",
        "INDEX_PAIR_RANGE",
        "JUMP_IF_LENGTH_GT_ZERO",
    ] {
        assert!(!text.contains(old), "removed opcode {old} still emitted:\n{text}");
    }
}

#[test]
fn generalized_pair_branch_fusion() {
    use levitas_executor::vm::disasm::{compile_for_disassembly, disassemble_protos};
    // Two adjacent pure BINARY_SRC updates feeding a comparison chain
    // fuse into BINARY_PAIR_BRANCH (generalized grid_bfs bounds shape).
    let src = "function step(row, col, rows, cols, dir) {\n  nr = row + dir[0]\n  nc = col + dir[1]\n  if nr < 0 or nr >= rows or nc < 0 or nc >= cols { return -1 }\n  return nr * cols + nc\n}\n[step(1, 1, 3, 3, [1, 0]), step(0, 0, 3, 3, [-1, 0]), step(1, 1, 3, 3, [0, 1]), step(1, 1, 3, 3, [0, -1])]";
    let stmts = levitas_syntax::parse_source(src).expect("parse");
    let (protos, globals) = compile_for_disassembly(&stmts).expect("compile");
    let text = disassemble_protos(&protos, &globals);
    assert!(text.contains("BINARY_PAIR_BRANCH"), "expected fused pair branch:\n{text}");
    check(
        "pair_branch_semantics",
        src,
        "ok:[7, -1, 5, 3]",
    );
    // The fused update order is sequential: the second source sees the
    // first destination's new value.
    check(
        "pair_branch_sequential_dependency",
        "function dep(x) {\n  a = x + 1\n  b = a + 1\n  if a < 0 or b < 0 { return 1 }\n  return a * 10 + b\n}\n[dep(1), dep(-5)]",
        "ok:[23, 1]",
    );
}
