use levitas_core::Value;
use levitas_executor::{Engine, Interpreter};

fn run_both(src: &str) -> (String, String) {
    let tokens = levitas_syntax::lexer::lex(src).expect("lex");
    let stmts = levitas_syntax::parser::parse(tokens).expect("parse");
    let fmt = |res: Result<Option<Value>, levitas_core::RuntimeError>| match res {
        Ok(Some(v)) => format!("ok:{}", v.repr()),
        Ok(None) => "ok:none".to_string(),
        Err(e) => format!("err:{}:{}:{}", e.kind, e.msg, e.line),
    };
    let mut vm = Interpreter::with_engine(Engine::Bytecode);
    let vm_out = fmt(vm.run_repl(&stmts));
    let mut tw = Interpreter::with_engine(Engine::TreeWalker);
    let tw_out = fmt(tw.run_repl(&stmts));
    (vm_out, tw_out)
}

fn check(name: &str, src: &str) {
    let toks = levitas_syntax::lexer::lex(src).unwrap_or_else(|e| panic!("lex {name}: {e:?}"));
    levitas_syntax::parser::parse(toks).unwrap_or_else(|e| panic!("parse {name}: {e:?}"));
    let (vm, tw) = run_both(src);
    assert_eq!(vm, tw, "case {name}:\nvm={vm}\ntree={tw}\nsource:\n{src}");
}


#[test]
fn wide_operands_match_tree_walker() {
    // >255 locals exercise the WIDE operand escape for register/slot indices.
    let mut src = String::from("function f() {\n");
    for i in 0..320 {
        src.push_str(&format!("v{} = {}\n", i, i));
    }
    src.push_str("return [v0, v127, v256, v319]\n}\nf()");
    check("wide_locals", &src);

    // >255 distinct constants exercise wide constant-pool indices.
    let mut src = String::from("function f() {\nreturn [");
    for i in 0..330 {
        src.push_str(&format!("\"s{}\"", i));
        if i != 329 { src.push(','); }
    }
    src.push_str("]\n}\nf()");
    check("wide_constants", &src);

    // >255 child protos exercise wide closure proto ids.
    let mut src = String::from("[");
    for i in 0..300 {
        src.push_str(&format!("(x = {}) => x", i));
        if i != 299 { src.push(','); }
    }
    src.push_str("]\n");
    check("wide_children", &format!("fs = {}\na = fs[0]()\nb = fs[255]()\nc = fs[299]()\n[a, b, c]", src));

    // A very large conditional body uses long absolute jumps (>16-bit range).
    let mut src = String::from("function f(flag) {\n  y = 0\n  if flag {\n");
    for _ in 0..9000 {
        src.push_str("    y += 1\n");
    }
    src.push_str("  } else {\n    y = 2\n  }\n  return y\n}\n[f(1), f(0)]");
    check("long_conditional_jump", &src);
}

#[test]
fn differential_programs_match_tree_walker() {
    let cases: &[(&str, &str)] = &[
        ("nested_try_return", "function f(){ try { return 1 } finally { try { return 2 } finally { } } } f()"),
        ("nested_finally_order", "log=[]\nfunction f(){ try { try { log.append(1); return 9 } finally { log.append(2) } } finally { log.append(3) } }\n[f(), log]"),
        ("nested_loop_finally", "log=[]\nfunction f(){ i=0\n while i < 3 { i += 1\n  try { if i == 2 { continue }\n   if i == 3 { break }\n   log.append(i) } finally { log.append(i*10) } }\n return log }\nf()"),
        ("try_finally_inner_loop", "log=[]\ntry { for i in [1,2,3] { try { if i==2 { break }\n log.append(i) } finally { log.append(-i) } } } finally { log.append(99) }\nlog"),
        ("try_finally_continue_outer", "log=[]\ni=0\nwhile i < 3 { i += 1\n try { try { if i==2 { continue }\n log.append(i) } finally { log.append(i*10) } } finally { log.append(i*100) } }\nlog"),
        ("finally_error_caught_outer", "s=[]\ntry { try { throw \"a\" } finally { throw \"b\" } } catch e { s.append(e.kind + \":\" + e.message) }\ns"),
        ("catch_binding_uninit_closure_before", "function f(){ g=() => e\n try { throw \"x\" } catch e { }\n return g() }\nf()"),
        ("closure_nested_capture_chain", "function f(){ a=1\n function g(){ b=2\n  return () => () => a+b }\n return g() }\nf()()()"),
        ("closure_uninit_outer_nested", "function f(){ g = () => () => x\n x = 5\n return g()() }\nf()"),
        ("closure_loop_fresh", "fs=[]\nfor i in [1,2,3] { fs.append(() => i) }\n[f[0](), f[1](), f[2]()]"),
        ("method_order_error", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P { x }\np=P{x:1}\ntry { p.z.copy(t(1)) } catch e { log.append(e.kind) }\nlog"),
        ("place_order_rhs_idx_error", "log=[]\nfunction t(v){ log.append(v); return v }\na=[10]\nrecord P{x}\np=P{x:[1]}\ntry { p.x[t(0)] = t(2) } catch e { log.append(e.kind) }\n[a,p,log]"),
        ("place_captured_errors", "function make(){ xs=[1]\n try { xs.append(2) } catch e { return [e.kind,e.message] } }\nmake()"),
        ("compound_local_place", "record P { xs }\np = P { xs: [1,2] }\np.xs[0] += 10\np"),
        ("destructure_nested", "[x, [y, z]] = [5, [6, 7]]\n[x, y, z]"),
        ("construct_enum_unknown_side_effect", "enum E { A { x } }\nlog=[]\nfunction t(v){ log.append(v); return v }\ntry { E.B { x: t(1) } } catch e { log.append(e.kind) }\nlog"),
        ("construct_record_unknown_side_effect", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P { x, y }\ntry { P { x: t(1) } } catch e { log.append(e.kind) }\nlog"),
        ("construct_record_bad_head_side_effect", "record P { x }\nlog=[]\nfunction t(v){ log.append(v); return v }\ntry { n = P.Circle { x: t(1) } } catch e { log.append(e.kind) }\nlog"),
        ("match_block_return", "function f(v){ r = match v { 1 => { mark = 9; return 42 } _ => 7 }; return [r, mark] }\nf(1)"),
        ("match_guard_binding_remains", "function f(v){ r = match v { x if x > 10 => x\n 2 => 20 }\n return r }\nf(2)"),
        ("match_no_match", "try { match 9 { 1 => 2 } } catch e { [e.kind,e.message] }"),
        ("match_pattern_head_error_priority", "enum A { X }\nenum B { Y }\ntry { match A.X { A.Y => 1\n Missing.Z => 2 } } catch e { [e.kind,e.message] }"),
        ("match_variant_bind", "enum E { Pair { a, b } }\nv=E.Pair { a: 1, b: 2 }\nmatch v { E.Pair { a, b } => a+b }"),
        ("return_inside_default_match", "function f(x = match 1 { _ => { return 5 } }) { return x }\nf()"),
        ("break_inside_default_match", "function f(x = match 1 { _ => { break } }) { }\ntry { f() } catch e { [e.kind,e.message] }"),
        ("break_toplevel_try", "try { break } finally { x = 5 }"),
        ("continue_toplevel_try_catch", "try { continue } catch e { x = e.kind }"),
        ("return_toplevel_try_catch", "try { return 5 } catch e { x = e.kind }"),
        ("sort_key_error", "xs=[1,2]\ntry { xs.sort((x) => 1/0) } catch e { [e.kind,e.message,xs] }"),
        ("sort_nested_place", "record B { items }\nb=B { items: [3,1,2] }\nb.items.sort()\nb"),
        ("mutating_temp_paren", "record B { items }\nb=B { items: [3,1,2] }\n(b.items).sort()\nb"),
        ("map_key_validation_order", "log=[]\nfunction t(v){ log.append(v); return v }\ntry { m = { [t(1)]: t(2) } } catch e { log.append(e.kind) }\nlog"),
        ("if_expr_truthiness", "r=[]\nfor v in [none,false,0,\"\",[],{}] { r.append(if v { 1 } else { 0 }) }\nr"),
        ("and_or_values", "r=[]\nfor v in [none,false,0,\"\",[],{}] { r.append([v and 7, v or 8]) }\nr"),
        ("global_static_before_assign", "function f(){ return g }\ntry { f() } catch e { [e.kind,e.message] }\ng = 1"),
        ("catch_top_level_import_ish", "try { throw \"x\" } catch e { e.message }"),
        ("slice_edges", "[[1,2,3,4][::-1], \"abcd\"[::2], b\"abcd\"[::-1], [1,2,3][3:0:-1]]"),
        ("bytes_mutate_cow", "a=b\"abc\"\nb=a\nb[0]=88\n[a,b]"),
        ("record_cow_nested", "record I{v}\nrecord O{i,xs}\no=O{i:I{v:1},xs:[1]}\np=o\np.i.v=2\np.xs.append(2)\n[o,p]"),
        ("enum_equality_nullary", "enum C { R, G, B { x } }\n[C.R == C.R, C.R == C.G, C.R == C.B { x: 1 }, C.B{x:1} == C.B{x:2}]"),
        ("format_values", "record P{x}\nf\"{P{x:1}} {1.0} {true} {[1,2]}\""),
        ("defaults_keyword_order", "log=[]\nfunction t(v){ log.append(v); return v }\nfunction f(a=t(1), b=t(2)) { return [a,b] }\n[f(), f(b=t(9)), f(t(5)), log]"),
        ("defaults_error_precedence", "function f(a, b=2) { return [a,b] }\ntry { f() } catch e { [e.kind,e.message] }\ntry { f(1,2,3) } catch e { [e.kind,e.message] }\ntry { f(1, c=3) } catch e { [e.kind,e.message] }"),
        ("method_keyword_after_receiver_error", "log=[]\nfunction t(v){ log.append(v); return v }\nrecord P{x}\np=P{x:1}\ntry { p.z.copy(x=t(1)) } catch e { [e.kind,e.message,log] }"),
        ("mutating_builtin_root", "try { print.append(1) } catch e { [e.kind,e.message] }"),
        ("bound_builtin_shadow_mutate", "print = [1]\nprint.append(2)\nprint"),
        ("nested_named_function_recursion", "function outer(){ function fact(n){ if n<=1 { return 1 }\n return n*fact(n-1) }\n return fact(5) }\nouter()"),
        ("named_function_expr_recursion", "f = function fact(n){ if n<=1 { return 1 }\n return n*fact(n-1) }\nf(5)"),
        ("for_destructure_nested", "s=0\nfor [a,[b,c]] in [[1,[2,3]],[4,[5,6]]] { s += a+b+c }\ns"),
        ("for_map_snapshot", "m={\"a\":1,\"b\":2}\nr=[]\nfor k in m { m[k]=0\n r.append(k) }\n[m,r]"),
        ("for_host_like_string", "r=[]\nfor c in \"a😀b\" { r.append(c) }\nr"),
        ("list_repeat_cow", "a=[1]\nb=a*3\nb.append(2)\n[a,b]"),
        ("record_zero_construct", "record E{}\n[E{}, E{} == E{}]"),
        ("enum_zero_variant_braces", "enum C { R, G {x} }\n[C.R == C.R {}, type(C.R)]"),
        ("toplevel_break_line_match_block", "x = match 1 {\n _ => {\n   break\n }\n}"),
        ("toplevel_return_line_if", "if true {\n  x = 1\n  return 5\n}"),
        ("toplevel_return_line_try_finally", "try {\n  return 5\n} finally {\n  x = 1\n}"),
        ("function_break_line_call", "function f(){\n  break\n}\ntry {\n  f()\n} catch e {\n  [e.kind, e.message, e.line]\n}"),
        ("default_break_function_line", "function f(a = match 1 {\n _ => {\n  break\n }\n}){}\ntry {\n f()\n} catch e {\n [e.kind, e.message, e.line]\n}"),
    ];
    for (name, src) in cases {
        check(name, src);
    }
}
