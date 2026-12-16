use levitas_core::Value;
use levitas_executor::Interpreter;

fn parsed(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let toks = levitas_syntax::lexer::lex(src).expect("lex");
    levitas_syntax::parser::parse(toks).expect("parse")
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
fn cell_capturing_closure_cycle_is_collected() {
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

#[test]
fn entry_module_range_loops_and_snapshots() {
    let src = r#"
function collect() {
  r = []
  for i in range(3) { r.append(i) }
  for i in range(5, 0, -2) { r.append(i) }
  for i in range(3, 1) { r.append(99) }
  s = 0
  for i in range(4) {
    if i == 3 { break }
    if i == 1 { continue }
    s += i
  }
  xs = [1, 2, 3]
  seen = []
  for x in xs {
    seen.append(x)
    xs.append(9)
    xs[0] = 0
  }
  return [r, s, seen, xs]
}
result = collect()
"#;
    let mut vm = Interpreter::new();
    vm.run_parsed_source(&parsed(src), "entry-range").expect("run entry");
    let result = vm.get_global("result").expect("result global");
    assert_eq!(
        result.repr(),
        "[[0, 1, 2, 5, 3, 1], 2, [1, 2, 3], [0, 2, 3, 9, 9, 9]]"
    );
}

#[test]
fn entry_module_range_loop_shadowing_and_errors() {
    let mut vm = Interpreter::new();
    vm.run_parsed_source(
        &parsed("range = (n) => [7, 8]\nr = []\nfor i in range(2) { r.append(i) }\nresult = r\n"),
        "entry-shadow",
    )
    .expect("run shadowed range");
    assert_eq!(vm.get_global("result").expect("result").repr(), "[7, 8]");

    let mut vm = Interpreter::new();
    vm.run_parsed_source(
        &parsed(
            "function f() {\n  try { for i in range(3, 2, 0) { } } catch e { return [e.kind, e.message] }\n}\nresult = f()\n",
        ),
        "entry-range-error",
    )
    .expect("run range error");
    assert_eq!(
        vm.get_global("result").expect("result").repr(),
        "[\"value\", \"range() step must not be zero\"]"
    );
}

#[cfg(feature = "vm-counters")]
#[test]
fn entry_module_range_loop_uses_counted_opcodes() {
    use levitas_executor::vm::bytecode::{
        OP_BIND_PATTERN, OP_FOR_NEXT, OP_FOR_PREPARE, OP_FOR_RANGE_NEXT, OP_FOR_RANGE_PREPARE,
    };
    let mut vm = Interpreter::new();
    vm.run_parsed_source(&parsed("s = 0\nfor i in range(4) { s += i }\n"), "entry-steps")
        .expect("run");
    let counts = vm.vm_counters();
    assert_eq!(counts.opcodes[OP_FOR_RANGE_PREPARE as usize], 1);
    assert!(counts.opcodes[OP_FOR_RANGE_NEXT as usize] >= 4);
    assert_eq!(counts.opcodes[OP_FOR_PREPARE as usize], 0);
    assert_eq!(counts.opcodes[OP_FOR_NEXT as usize], 0);
    assert_eq!(counts.opcodes[OP_BIND_PATTERN as usize], 0);
}
