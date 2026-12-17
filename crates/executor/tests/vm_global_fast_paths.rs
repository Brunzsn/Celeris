#![forbid(unsafe_code)]

//! #155 regression tests: top-level module-global arithmetic/loops get
//! local-style fused fast paths without changing semantics. Plain
//! self-assignment (`s = s op rhs`) with a pure rhs reads the lhs first
//! (like the former BINARY_SRC + STORE_GLOBAL pair); compound assignment
//! (`s op= rhs`) evaluates the rhs first (like the former temp-load +
//! OP_COMPOUND_GLOBAL pair). Complex rhs expressions are never fused.

use levitas_core::Value;
use levitas_executor::Interpreter;

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let toks = levitas_syntax::lexer::lex(src).expect("lex");
    levitas_syntax::parser::parse(toks).expect("parse")
}

fn run_vm(src: &str) -> String {
    let stmts = parse(src);
    let fmt = |res: Result<Option<Value>, levitas_core::RuntimeError>| match res {
        Ok(Some(v)) => format!("ok:{}", v.repr()),
        Ok(None) => "ok:none".to_string(),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    };
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("bundled modules");
    fmt(vm.run_repl(&stmts))
}

fn check(name: &str, src: &str, expected: &str) {
    let actual = run_vm(src);
    assert_eq!(actual, expected, "case {name}:\nsource:\n{src}");
}

#[test]
fn plain_self_assign_global_const_and_ops() {
    check("plain_ops", "s = 1\ns = s + 2\ns = s * 3\ns = s - 1\ns", "ok:8");
    check("plain_string", "t = \"a\"\nt = t + \"b\"\nt", "ok:\"ab\"");
    check("plain_cmp", "b = 1\nb = b == 1\nb", "ok:true");
    check("plain_global_rhs", "a = 2\nb = 3\na = a + b\n[a, b]", "ok:[5, 3]");
    check("plain_self_twice", "a = 2\na = a + a\na", "ok:4");
    check(
        "plain_rhs_call_reading_global",
        "g = 10\nfunction f(y) { return g + y }\ng = g + f(1)\ng",
        "ok:21",
    );
    check(
        "plain_div_zero",
        "s = 1\ntry { s = s / 0 } catch e { r = [e.kind, e.message] }\n[s, r]",
        "ok:[1, [\"zero_division\", \"division by zero\"]]",
    );
    check(
        "plain_overflow",
        "s = 9223372036854775807\ntry { s = s + 1 } catch e { r = [e.kind, e.message] }\n[s, r]",
        "ok:[9223372036854775807, [\"value\", \"integer overflow\"]]",
    );
    check(
        "plain_type_error",
        "s = \"a\"\ntry { s = s - 1 } catch e { r = [e.kind, e.message] }\n[s, r]",
        "ok:[\"a\", [\"type\", \"left operand must be a number, got string\"]]",
    );
}

#[test]
fn compound_global_ops_and_rhs() {
    check("compound_int_ops", "s = 10\ns += 5\ns -= 3\ns *= 2\ns %= 5\ns **= 2\ns", "ok:16");
    check("compound_div", "s = 10\ns /= 4\ns", "ok:2.5");
    check("compound_global_rhs", "a = 2\nb = 3\na += b\na", "ok:5");
    check(
        "compound_errors_keep_value",
        "s = 1\ntry { s /= 0 } catch e { r = [e.kind, e.message] }\n[s, r]",
        "ok:[1, [\"zero_division\", \"division by zero\"]]",
    );
}

#[test]
fn undefined_global_error_order_and_lines() {
    check("plain_undefined_lhs", "s = s + 1", "err:undefined:undefined variable 's':1");
    check(
        "plain_both_undefined_lhs_first",
        "try { s = s + t } catch e { r = [e.kind, e.message] }\nr",
        "ok:[\"undefined\", \"undefined variable 's'\"]",
    );
    check(
        "compound_both_undefined_rhs_first",
        "try { s += t } catch e { r = [e.kind, e.message] }\nr",
        "ok:[\"undefined\", \"undefined variable 't'\"]",
    );
    check(
        "compound_undefined_lhs",
        "try { s += 1 } catch e { r = [e.kind, e.message] }\nr",
        "ok:[\"undefined\", \"undefined variable 's'\"]",
    );
    check(
        "plain_undefined_rhs_line",
        "s = 1\nt = s + u",
        "err:undefined:undefined variable 'u':2",
    );
    check(
        "plain_undefined_rhs_keeps_lhs",
        "s = 1\ntry { s = s + t } catch e { r = [e.kind, e.message] }\n[s, r]",
        "ok:[1, [\"undefined\", \"undefined variable 't'\"]]",
    );
}

#[test]
fn imported_bindings_stay_read_only_and_readable() {
    // Import in one REPL step, then assign in the next: a single-step
    // source that both imports and assigns the same name is a
    // duplicate-binding error before execution, which is not the
    // read-only assignment path under test here.
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("bundled modules");
    vm.run_repl(&parse("from std.math import pi\n")).expect("import step");
    let out = vm
        .run_repl(&parse(
            "seen = []\ntry { pi = pi + 1 } catch e { seen.append([e.kind, e.message]) }\ntry { pi += 1 } catch e { seen.append([e.kind, e.message]) }\n[seen, pi > 3, pi < 4]",
        ))
        .expect("assign step")
        .expect("value");
    assert_eq!(
        out.repr(),
        "[[[\"immutable\", \"cannot assign to imported binding 'pi'\"], [\"immutable\", \"cannot assign to imported binding 'pi'\"]], true, true]"
    );
    check(
        "imported_rhs",
        "from std.math import pi\ns = 1\ns = s + pi\n[s > 4, s < 5]",
        "ok:[true, true]",
    );
}

#[test]
fn evaluation_order_side_effects_preserved() {
    // The call appends to the global list `s` itself. Plain
    // `s = s + f()` reads the lhs list before the call (snapshot
    // [1] + [10]); compound `s += f()` evaluates the rhs call first,
    // so its old-value read observes the append ([1, 99] + [10]).
    check(
        "plain_complex_rhs_lhs_first",
        "s = [1]\nfunction f() { s.append(99)\nreturn [10] }\ns = s + f()\ns",
        "ok:[1, 10]",
    );
    check(
        "compound_rhs_first",
        "s = [1]\nfunction f() { s.append(99)\nreturn [10] }\ns += f()\ns",
        "ok:[1, 99, 10]",
    );
}

#[test]
fn top_level_global_loops() {
    check("range_plain", "s = 0\nfor i in range(5) { s = s + i }\n[s, i]", "ok:[10, 4]");
    check("range_compound_const", "s = 0\nfor i in range(100) { s += 1 }\ns", "ok:100");
    check(
        "range_negative_step",
        "s = 0\nfor i in range(10, 0, -3) { s += i }\n[s, i]",
        "ok:[22, 1]",
    );
    check(
        "range_body_assign_does_not_perturb",
        "r = []\nfor i in range(4) { r.append(i)\n i = 99 }\n[r, i]",
        "ok:[[0, 1, 2, 3], 99]",
    );
    check(
        "range_break_continue",
        "s = 0\nfor i in range(10) { if i == 3 { continue }\n if i == 8 { break }\n s += i }\n[s, i]",
        "ok:[25, 8]",
    );
    check("for_list_global", "s = 0\nfor x in [1, 2, 3] { s += x }\n[s, x]", "ok:[6, 3]");
    check(
        "for_list_snapshot",
        "xs = [1, 2, 3]\ns = 0\nfor x in xs { s += x\n xs.append(9) }\n[s, xs]",
        "ok:[6, [1, 2, 3, 9, 9, 9]]",
    );
    check("for_string", "r = []\nfor c in \"ab\" { r.append(c) }\nr", "ok:[\"a\", \"b\"]");
    check(
        "while_global",
        "s = 0\ni = 0\nwhile i < 5 { s += i\n i += 1 }\n[s, i]",
        "ok:[10, 5]",
    );
    check(
        "nested_range",
        "s = 0\nfor i in range(3) { for j in range(3) { s += 1 } }\ns",
        "ok:9",
    );
    check("empty_range_retains", "i = 9\nfor i in range(3, 1) { }\ni", "ok:9");
    check(
        "local_loop_unchanged",
        "function f() {\n s = 0\n for i in range(5) { s = s + i }\n return s\n}\nf()",
        "ok:10",
    );
}

#[test]
fn plain_self_assign_emits_fused_compound_global() {
    use levitas_executor::vm::disasm::{compile_for_disassembly, disassemble_protos};
    let root_section = |src: &str| -> String {
        let stmts = parse(src);
        let (protos, globals) = compile_for_disassembly(&stmts).expect("compile");
        let text = disassemble_protos(&protos, &globals);
        text.split("\nproto #1").next().unwrap_or(&text).to_string()
    };
    let fused = root_section("s = s + 1\n");
    assert!(fused.contains("COMPOUND_GLOBAL"), "plain self-assign must fuse:\n{fused}");
    assert!(!fused.contains("BINARY_SRC"), "plain self-assign must not emit BINARY_SRC:\n{fused}");
    assert!(!fused.contains("STORE_GLOBAL"), "plain self-assign must not emit STORE_GLOBAL:\n{fused}");
    let complex = root_section("s = 1\nfunction f() { return 1 }\ns = s + f()\n");
    assert!(!complex.contains("COMPOUND_GLOBAL"), "complex rhs must not fuse:\n{complex}");
    assert!(complex.contains("STORE_GLOBAL"), "complex rhs keeps the store:\n{complex}");
}