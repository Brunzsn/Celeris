use levitas_core::{RuntimeError, Value};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;

fn run(source: &str) -> Result<Option<Value>, RuntimeError> {
    let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let mut interp = Interpreter::new();
    interp.run_repl(&stmts)
}

fn value(source: &str) -> Value {
    run(source).expect("program succeeds").expect("trailing value")
}

fn failure(source: &str) -> RuntimeError {
    run(source).expect_err("program fails")
}

fn strs(v: &Value) -> Vec<String> {
    match v {
        Value::List(items) => items
            .iter()
            .map(|x| match x {
                Value::Str(s) => (**s).to_owned(),
                other => panic!("expected string, got {}", other.repr()),
            })
            .collect(),
        other => panic!("expected list, got {}", other.repr()),
    }
}

fn text(source: &str) -> String {
    match value(source) {
        Value::Str(s) => (*s).to_owned(),
        other => panic!("expected string, got {}", other.repr()),
    }
}

fn caught_pair(stmt: &str) -> Vec<String> {
    let source = format!(
        "try {{ x = 1 / 0 }} catch e {{\n  try {{ {} }} catch e2 {{ result = [e2.kind, e2.message] }}\n}}\nresult",
        stmt
    );
    strs(&value(&source))
}

#[test]
fn catch_with_binding_reports_kind_and_message_and_continues() {
    let source = r#"
s = ""
try {
  s = s + "a"
  x = 1 / 0
  s = s + "never"
} catch e {
  s = s + "c"
  s = s + ":" + e.kind + ":" + e.message
} finally {
  s = s + "|f"
}
s
"#;
    assert_eq!(text(source), "ac:zero_division:division by zero|f");
}

#[test]
fn try_without_error_skips_catch_and_runs_finally() {
    let source = r#"
s = ""
try { s = s + "t" } catch e { s = s + "c" } finally { s = s + "f" }
s
"#;
    assert_eq!(text(source), "tf");
}

#[test]
fn catch_without_binding_discards_error() {
    let source = r#"
s = "before"
try { throw "x" } catch { s = "caught" }
s
"#;
    assert_eq!(text(source), "caught");
}

#[test]
fn catch_covers_many_runtime_kinds_with_exact_messages() {
    let cases: Vec<(&str, &str, &str)> = vec![
        ("y = 1 / 0", "zero_division", "division by zero"),
        ("y = 1 % 0", "zero_division", "division by zero (in '%')"),
        ("y = missing_xyz", "undefined", "undefined variable 'missing_xyz'"),
        ("xs = [1, 2]\ny = xs[5]", "index", "index out of bounds: 5 (length 2)"),
        ("m = {}\ny = m[\"k\"]", "key", "key not found: \"k\""),
        ("y = 1 + \"a\"", "type", "cannot add number and string"),
        // §6.3: too few arguments is now the missing-required message (kind stays "arity").
        ("function f(a, b) { return a }\ny = f(1)", "arity", "function 'f' missing required argument(s): 'b'"),
        ("s2 = \"abc\"\ns2[0] = \"x\"", "immutable", "strings are immutable: cannot assign to a string index"),
        ("y = -\"a\"", "type", "operand of '-' must be a number, got string"),
        ("y = \"a\" - 1", "type", "left operand must be a number, got string"),
    ];
    for (stmt, kind, msg) in cases {
        let source = format!("try {{ {} }} catch e {{ result = [e.kind, e.message] }}\nresult", stmt);
        assert_eq!(strs(&value(&source)), vec![kind.to_string(), msg.to_string()], "case: {}", stmt);
    }
}

#[test]
fn nested_try_inner_catch_handles_error() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } catch e { s = s + "inner" }
  s = s + "after"
} catch e { s = s + "outer" }
s
"#;
    assert_eq!(text(source), "innerafter");
}

#[test]
fn nested_try_finally_runs_then_outer_catch_handles() {
    let source = r#"
s = ""
try {
  try { s = s + "t"; throw "deep" } finally { s = s + "f" }
} catch e { s = s + "c:" + e.kind + ":" + e.message }
s
"#;
    assert_eq!(text(source), "tfc:user:deep");
}

#[test]
fn error_inside_called_function_is_caught_by_caller_try() {
    let source = r#"
function boom() { return 1 / 0 }
s = ""
try { boom() } catch e { s = e.kind + ":" + e.message }
s
"#;
    assert_eq!(text(source), "zero_division:division by zero");
}

#[test]
fn catch_body_does_not_catch_its_own_throw() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } catch e { throw "fromcatch" }
} catch e2 { s = "outer:" + e2.kind + ":" + e2.message }
s
"#;
    assert_eq!(text(source), "outer:user:fromcatch");
}

#[test]
fn catch_body_does_not_catch_its_own_runtime_error() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } catch e { y = missing_xyz }
} catch e2 { s = e2.kind + ":" + e2.message }
s
"#;
    assert_eq!(text(source), "undefined:undefined variable 'missing_xyz'");
}

#[test]
fn finally_runs_on_return() {
    let source = r#"
g = []
function f() {
  try { g.append("t"); return 7 } finally { g.append("f") }
}
r = f()
result = [r, g]
result
"#;
    assert_eq!(value(source).repr(), "[7, [\"t\", \"f\"]]");
}

#[test]
fn finally_runs_on_break_and_catch_is_skipped() {
    let source = r#"
s = ""
while true {
  try { s = s + "t"; break } catch e { s = s + "c" } finally { s = s + "f" }
  s = s + "never"
}
s
"#;
    assert_eq!(text(source), "tf");
}

#[test]
fn finally_runs_on_continue_each_iteration() {
    let source = r#"
s = ""
i = 0
while i < 2 {
  i = i + 1
  try { s = s + "t"; continue } finally { s = s + "f" }
}
s
"#;
    assert_eq!(text(source), "tftf");
}

#[test]
fn return_passes_through_catch_without_triggering_it() {
    let source = r#"
function f() {
  try { return 5 } catch e { return 6 }
}
f()
"#;
    assert_eq!(value(source).repr(), "5");
}

#[test]
fn finally_return_overrides_pending_error() {
    let source = r#"
function f() {
  try { x = 1 / 0 } finally { return 42 }
}
f()
"#;
    assert_eq!(value(source).repr(), "42");
}

#[test]
fn finally_return_overrides_pending_return() {
    let source = r#"
function f() {
  try { return 1 } finally { return 2 }
}
f()
"#;
    assert_eq!(value(source).repr(), "2");
}

#[test]
fn finally_break_overrides_pending_return() {
    let source = r#"
function f() {
  while true {
    try { return 1 } finally { break }
  }
  return 2
}
f()
"#;
    assert_eq!(value(source).repr(), "2");
}

#[test]
fn finally_continue_overrides_pending_return() {
    let source = r#"
function f() {
  s = 0
  while s < 3 {
    s = s + 1
    try { return 99 } finally { continue }
  }
  return s
}
f()
"#;
    assert_eq!(value(source).repr(), "3");
}

#[test]
fn finally_throw_overrides_pending_error() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } finally { throw "fin" }
} catch e { s = e.kind + ":" + e.message }
s
"#;
    assert_eq!(text(source), "user:fin");
}

#[test]
fn finally_normal_completion_continues_pending_error() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } finally { s = s + "f" }
} catch e { s = s + "|" + e.kind }
s
"#;
    assert_eq!(text(source), "f|zero_division");
}

#[test]
fn finally_in_called_function_runs_before_caller_catch() {
    let source = r#"
g = []
function h() {
  try { throw "deep" } finally { g.append("hf") }
}
try { h() } catch e { g.append("c") } finally { g.append("f") }
g
"#;
    assert_eq!(value(source).repr(), "[\"hf\", \"c\", \"f\"]");
}

#[test]
fn error_value_basics() {
    let source = r#"
try { x = 1 / 0 } catch e {
  result = [type(e), e.kind, e.message, string(e), boolean(e), e == e.copy(), type(e.copy())]
}
result
"#;
    assert_eq!(
        value(source).repr(),
        "[\"error\", \"zero_division\", \"division by zero\", \"division by zero\", true, true, \"error\"]"
    );
}

#[test]
fn error_copy_supports_attribute_reads() {
    let source = r#"
try { x = 1 / 0 } catch e { s = e.copy().kind + ":" + e.copy().message }
s
"#;
    assert_eq!(text(source), "zero_division:division by zero");
}

#[test]
fn error_repr_inside_containers() {
    let source = r#"
try { x = 1 / 0 } catch e { result = [e, {"k": e}] }
result
"#;
    assert_eq!(
        value(source).repr(),
        "[error(\"zero_division\", \"division by zero\"), {\"k\": error(\"zero_division\", \"division by zero\")}]"
    );
}

#[test]
fn error_equality_is_structural_and_usable_as_map_key() {
    let source = r#"
first = none
second = none
try { x = 1 / 0 } catch e { first = e }
try { y = 1 / 0 } catch e { second = e }
m = {}
m[first] = 42
found = m[second]
same = first == second
try { throw "division by zero" } catch e { third = e }
diffkind = first == third
diffkind_noteq = first != third
result = [found, same, diffkind, diffkind_noteq]
result

"#;
    assert_eq!(value(source).repr(), "[42, true, false, true]");
}

#[test]
fn error_value_is_truthy() {
    let source = r#"
s = "unset"
try { x = 1 / 0 } catch e {
  if e { s = "yes" } else { s = "no" }
}
s
"#;
    assert_eq!(text(source), "yes");
}

#[test]
fn error_rejects_other_methods_length_index_slice_iteration_and_ordering() {
    let repr = "error(\"zero_division\", \"division by zero\")";
    let cases: Vec<(&str, String)> = vec![
        ("e.length()", "error has no method 'length'".to_string()),
        ("e.foo()", "error has no method 'foo'".to_string()),
        ("length(e)", format!("length() of {} (type error)", repr)),
        ("y = e[0]", format!("cannot index {} (type error)", repr)),
        ("y = e[0:1]", format!("cannot slice {} (type error)", repr)),
        ("for z in e { }", "cannot iterate over error".to_string()),
        ("y = e < e", "cannot compare error and error".to_string()),
        ("y = e.foo", "error has no attribute 'foo' (methods must be called)".to_string()),
    ];
    for (stmt, msg) in cases {
        assert_eq!(caught_pair(stmt), vec!["type".to_string(), msg.clone()], "case: {}", stmt);
    }
}

#[test]
fn error_fields_are_read_only() {
    let cases: Vec<(&str, &str, &str)> = vec![
        ("e.message = \"new\"", "immutable", "cannot assign '.message' on error"),
        ("e.kind = \"new\"", "immutable", "cannot assign '.kind' on error"),
        ("e.message += \"x\"", "immutable", "cannot assign '.message' on error"),
        ("e.message.foo = 1", "immutable", "cannot access '.message' on error"),
    ];
    for (stmt, kind, msg) in cases {
        assert_eq!(caught_pair(stmt), vec![kind.to_string(), msg.to_string()], "case: {}", stmt);
    }
}

#[test]
fn failed_field_assignment_leaves_error_unchanged() {
    let source = r#"
try { x = 1 / 0 } catch e {
  try { e.message = "new" } catch e2 { }
  result = e.message
}
result
"#;
    assert_eq!(text(source), "division by zero");
}

#[test]
fn throw_error_reraises_it_unchanged() {
    let source = r#"
s = ""
try {
  try { x = 1 / 0 } catch e { throw e }
} catch e2 { s = e2.kind + ":" + e2.message }
s
"#;
    assert_eq!(text(source), "zero_division:division by zero");
}

#[test]
fn throw_string_wraps_as_user_error() {
    let source = r#"
s = ""
try { throw "boom" } catch e { s = e.kind + ":" + e.message }
s
"#;
    assert_eq!(text(source), "user:boom");
}

#[test]
fn throw_other_values_is_a_type_error() {
    for operand in ["42", "none", "[1]", "true"] {
        let source = format!(
            "s = \"\"\ntry {{ throw {} }} catch e {{ s = e.kind + \":\" + e.message }}\ns",
            operand
        );
        assert_eq!(text(&source), "type:can only throw an error or string", "operand: {}", operand);
    }
}

#[test]
fn uncaught_throw_carries_user_kind_and_throw_line() {
    let error = failure("throw \"boom\"");
    assert_eq!(error.kind(), "user");
    assert_eq!(error.msg(), "boom");
    assert_eq!(error.line(), 1);
}

#[test]
fn runtime_error_carries_line_kind_and_message() {
    let error = failure("x = 1\ny = 1 / 0");
    assert_eq!(error.kind(), "zero_division");
    assert_eq!(error.msg(), "division by zero");
    assert_eq!(error.line(), 2);
    assert_eq!(format!("{}", error), "line 2: division by zero");
}

#[test]
fn catch_binding_is_a_function_wide_local() {
    let source = r#"
function f() {
  try { x = 1 / 0 } catch e { }
  return e.kind
}
f()
"#;
    assert_eq!(text(source), "zero_division");
}

#[test]
fn catch_binding_at_top_level_persists() {
    let source = "try { x = 1 / 0 } catch e { }\ne.message";
    assert_eq!(text(source), "division by zero");
}

#[test]
fn try_requires_catch_or_finally() {
    let error = failure("try { print(1) }");
    assert!(
        error.msg().contains("expected 'catch' or 'finally' after try block"),
        "msg: {}",
        error.msg()
    );
}

#[test]
fn catch_requires_a_block() {
    let error = failure("try { print(1) } catch");
    assert!(error.msg().contains("expected '{'"), "msg: {}", error.msg());
}

#[test]
fn try_catch_finally_and_throw_are_reserved_keywords() {
    for source in ["try = 1", "catch = 1", "finally = 1", "throw = 1", "x = try"] {
        assert!(run(source).is_err(), "source should fail: {}", source);
    }
}

#[test]
fn parse_errors_are_not_catchable_at_the_interpreter_level() {
    // A parse error anywhere in the program aborts before any statement runs,
    // so the surrounding try never executes.
    let source = "try { x = } catch e { print(\"caught\") }";
    let error = failure(source);
    assert!(error.msg().contains("expected expression"), "msg: {}", error.msg());
}