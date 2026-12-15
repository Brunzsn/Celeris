use celeris_core::Value;
use celeris_executor::{Engine, Interpreter};

fn parsed(src: &str) -> Vec<celeris_syntax::ast::Stmt> {
    let toks = celeris_syntax::lexer::lex(src).expect("lex");
    celeris_syntax::parser::parse(toks).expect("parse")
}

#[test]
fn default_engine_is_register_bytecode_vm() {
    assert_eq!(Engine::default(), Engine::Bytecode);
    assert_eq!(Engine::VM, Engine::Bytecode);
    assert_eq!(Interpreter::new().engine(), Engine::Bytecode);
    assert_eq!(Interpreter::new_tree_walker().engine(), Engine::TreeWalker);
}

#[test]
fn module_globals_have_distinct_slots_and_shadow_builtins_statically() {
    let src = "try { p = print\n print = 5 } catch e { result = [e.kind, e.message] }\nresult";
    let mut vm = Interpreter::new();
    let out = vm.run_repl(&parsed(src)).expect("run").expect("value");
    assert_eq!(out.repr(), "[\"undefined\", \"undefined variable 'print'\"]");

    // A real binding shadows the builtin on subsequent reads; with no
    // binding, builtins remain first-class values resolving last.
    let mut vm = Interpreter::new();
    let out = vm.run_repl(&parsed("p = print\n[p, type(p)]")).expect("run").expect("value");
    assert_eq!(out.repr(), "[<builtin print>, \"function\"]");
}

#[test]
fn closures_capture_only_referenced_free_variables() {
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("modules");
    vm.run_repl(&parsed(
        "from std.cell import cell\nfunction make(){ unused = cell(1)\n return () => 7 }\nf = make()",
    ))
    .expect("define");
    // The unreferenced cell was not captured by the closure and was dropped
    // when make returned, so no live cell remains while f is alive.
    let out = vm.run_repl(&parsed("[f(), f()]")).expect("run").expect("value");
    assert_eq!(out.repr(), "[7, 7]");
    assert_eq!(vm.live_cell_count(), 0);
}

#[test]
fn repl_result_option_tracks_trailing_expression_statement() {
    let mut vm = Interpreter::new();
    assert!(vm.run_repl(&parsed("x = 1")).expect("assign").is_none());
    assert_eq!(vm.run_repl(&parsed("x")).expect("expr"), Some(Value::int(1)));
    assert_eq!(vm.run_repl(&parsed("none")).expect("none expr"), Some(Value::None));
    assert!(vm.run_repl(&parsed("")).expect("empty").is_none());
    let mut tw = Interpreter::new_tree_walker();
    assert!(tw.run_repl(&parsed("x = 1")).expect("assign").is_none());
    assert_eq!(tw.run_repl(&parsed("x")).expect("expr"), Some(Value::int(1)));
    assert_eq!(tw.run_repl(&parsed("none")).expect("none expr"), Some(Value::None));
    assert!(tw.run_repl(&parsed("")).expect("empty").is_none());
}

#[test]
fn repl_snippets_fall_back_dynamically_to_later_globals() {
    let src1 = "function f() { return later }\n";
    let src2 = "later = 41\n";
    let mut vm = Interpreter::new();
    vm.run_repl(&parsed(src1)).expect("def");
    vm.run_repl(&parsed(src2)).expect("assign");
    assert_eq!(vm.run_repl(&parsed("f() + 1")).expect("call").expect("value"), Value::int(42));
}

#[test]
fn compiled_functions_are_vm_closures_not_ast_functions() {
    let mut vm = Interpreter::new();
    let stmts = parsed("function add(a, b = 2) { return a + b }\n");
    vm.run_parsed_source(&stmts, "test").expect("run");
    let f = vm.get_global("add").expect("global");
    assert!(matches!(f, Value::VmFunction(_)), "expected vm closure, got {}", f.repr());
    assert_eq!(vm.call_function(&f, &[Value::int(40)]).expect("call"), Value::int(42));
}

#[test]
fn cell_capturing_closure_cycle_keeps_oracle_drop_timing() {
    // Covered by the cell integration suite; this also asserts the VM
    // itself can create and retain the closure/cell cycle.
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("modules");
    vm.run_repl(&parsed(
        "from std.cell import cell\nfunction make(){ cc = cell(0)\n f = () => cc\n cc.set(f) }",
    ))
    .expect("define");
    vm.run_repl(&parsed("make()")).expect("run");
    assert_eq!(vm.live_cell_count(), 1);
    assert_eq!(vm.collect_cell_cycles(), 1);
    assert_eq!(vm.live_cell_count(), 0);
}
