//! End-to-end tests for enum declarations, enum values, construction
//! literals, and match expressions (spec sections 4.11 and 6.6).
//! Programs run through the lexer, parser, and interpreter;
//! the trailing expression statement's value is the test result.

use levitas_core::Value;
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;

fn run(source: &str) -> Result<Value, String> {
    let tokens = lexer::lex(source).map_err(|e| e.to_string())?;
    let stmts = parser::parse(tokens).map_err(|e| e.to_string())?;
    let mut interp = Interpreter::new();
    match interp.run_repl(&stmts) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Ok(Value::None),
        Err(e) => Err(e.into_parts().1),
    }
}

fn ok(source: &str) -> Value {
    run(source).unwrap_or_else(|e| panic!("expected success, got error: {e}\nsource:\n{source}"))
}

fn err(source: &str) -> String {
    match run(source) {
        Ok(v) => panic!("expected error, got value {}\nsource:\n{source}", v.repr()),
        Err(e) => e,
    }
}

fn num(source: &str) -> f64 {
    match ok(source) {
        Value::Number(n) => n.as_f64(),
        other => panic!("expected number, got {}", other.repr()),
    }
}

fn string(source: &str) -> String {
    match ok(source) {
        Value::Str(s) => (*s).to_owned(),
        other => panic!("expected string, got {}", other.repr()),
    }
}

fn boolean(source: &str) -> bool {
    match ok(source) {
        Value::Bool(b) => b,
        other => panic!("expected bool, got {}", other.repr()),
    }
}

const SHAPE: &str = "enum Shape { Circle { radius }, Rect { width, height }, Empty }\n";

#[test]
fn nullary_variant_type_and_display() {
    let src = "enum Color { Red, Green, Blue }\n";
    assert_eq!(string(&format!("{src}type(Color.Red)")), "Color");
    assert_eq!(ok(&format!("{src}Color.Green")).repr(), "Color.Green");
    assert_eq!(string(&format!("{src}string(Color.Blue)")), "Color.Blue");
    assert!(boolean(&format!("{src}boolean(Color.Red)")));
}

#[test]
fn payload_construction_stores_declaration_order() {
    let v = ok(&format!("{SHAPE}Shape.Rect {{ height: 3, width: 2 }}"));
    assert_eq!(v.repr(), "Shape.Rect { width: 2, height: 3 }");
    assert_eq!(string(&format!("{SHAPE}type(Shape.Circle {{ radius: 1 }})")), "Shape");
    assert_eq!(string(&format!("{SHAPE}string(Shape.Circle {{ radius: 2 }})")), "Shape.Circle { radius: 2 }");
}

#[test]
fn zero_field_variant_bare_and_braces_are_equal() {
    let src = "enum E { A {}, B }\n";
    assert_eq!(ok(&format!("{src}[E.A == E.A {{}}, E.B == E.B {{}}]")).repr(), "[true, true]");
    assert_eq!(ok(&format!("{src}E.A")).repr(), "E.A");
}

#[test]
fn enum_declaration_errors() {
    assert!(err("enum E {}").contains("enum declaration must declare at least one variant"));
    assert!(err("enum E { A, A }").contains("duplicate variant 'A' in enum E"));
    assert!(err("enum E { A { x, x } }").contains("duplicate field 'x' in variant E.A"));
    assert!(err("function f() { enum E { A } return 1 }\nf()").contains("enum declarations are only allowed at the top level"));
    assert!(err("if true { enum E { A } }").contains("enum declarations are only allowed at the top level"));
}

#[test]
fn enum_declaration_trailing_commas_and_recursion() {
    let src = "enum Tree { Leaf { value }, Node { left, right }, }\n";
    let v = ok(&format!("{src}Tree.Node {{ right: Tree.Leaf {{ value: 2 }}, left: Tree.Leaf {{ value: 1 }} }}"));
    assert_eq!(v.repr(), "Tree.Node { left: Tree.Leaf { value: 1 }, right: Tree.Leaf { value: 2 } }");
    // A field-list variant with a trailing comma parses too.
    assert_eq!(ok("enum E { V { x, }, }\nE.V { x: 1 }").repr(), "E.V { x: 1 }");
}

#[test]
fn enum_type_value_identity_copy_and_map_key() {
    let src = "enum Color { Red }\n";
    assert_eq!(string(&format!("{src}type(Color)")), "type");
    assert_eq!(string(&format!("{src}string(Color)")), "<enum Color>");
    assert!(boolean(&format!("{src}Color == Color")));
    assert!(boolean(&format!("{src}Color.copy() == Color")));
    assert!(boolean(&format!("{src}boolean(Color)")));
    // A later declaration with the same name is a different type value.
    assert!(!boolean("enum A { X }\na = A\nenum A { X }\na == A"));
    assert_eq!(num(&format!("{src}{{Color: 7}}[Color]")), 7.0);
}


#[test]
fn construction_errors_exact_messages() {
    assert!(err(&format!("{SHAPE}Shape.Circle")).contains("variant Shape.Circle has fields; construct it with Shape.Circle { ... }"));
    assert!(err(&format!("{SHAPE}Shape.Square")).contains("enum Shape has no variant 'Square'"));
    assert!(err(&format!("{SHAPE}Shape.Square {{}}")).contains("enum Shape has no variant 'Square'"));
    assert!(err(&format!("{SHAPE}Shape.Circle {{}}")).contains("missing field 'radius' for variant Shape.Circle"));
    assert!(err(&format!("{SHAPE}Shape.Rect {{ width: 1 }}")).contains("missing field 'height' for variant Shape.Rect"));
    assert!(err(&format!("{SHAPE}Shape.Circle {{ r: 1 }}")).contains("variant Shape.Circle has no field 'r'"));
    assert!(err(&format!("{SHAPE}Shape.Circle {{ radius: 1, radius: 2 }}")).contains("duplicate field 'radius' in variant Shape.Circle"));
    assert!(err(&format!("{SHAPE}Shape {{ radius: 1 }}")).contains("enum type Shape requires a variant name (write Shape.Circle { ... })"));
}

#[test]
fn construction_head_resolution() {
    // Via a variable holding the type value.
    assert_eq!(ok(&format!("{SHAPE}E = Shape\nE.Circle {{ radius: 2 }}")).repr(), "Shape.Circle { radius: 2 }");
    // Via a dotted path through a map holding the type value.
    assert_eq!(ok(&format!("{SHAPE}shapes = {{\"Shape\": Shape}}\nshapes.Shape.Circle {{ radius: 3 }}")).repr(), "Shape.Circle { radius: 3 }");
    // A non-type head value.
    assert!(err("x = 5\nx {}").contains("cannot construct record from 5 (type number)"));
    assert!(err(&format!("{SHAPE}m = {{\"v\": 5}}\nm.v {{}}")).contains("cannot construct record from 5 (type number)"));
    // Ordinary lookup errors propagate from the head.
    assert!(err("Nope.Circle { radius: 1 }").contains("undefined variable 'Nope'"));
    assert!(err(&format!("{SHAPE}Shape = 5\nShape.Circle {{ radius: 1 }}")).contains("has no attribute 'Circle'"));
}

#[test]
fn construction_evaluation_order_is_source_order() {
    let src = "enum Pair { P { a, b } }\nlog = []\nfunction track(x) { log.append(x) return x }\n";
    let v = ok(&format!("{src}v = Pair.P {{ b: track(\"b\"), a: track(\"a\") }};\n[v, log]"));
    // Initializers ran left-to-right in source order; storage is declaration order.
    assert_eq!(v.repr(), "[Pair.P { a: \"a\", b: \"b\" }, [\"b\", \"a\"]]");
}

#[test]
fn variant_named_copy_uses_braces_and_patterns_only() {
    let src = "enum E { copy { v } }\n";
    assert_eq!(ok(&format!("{src}E.copy {{ v: 1 }}")).repr(), "E.copy { v: 1 }");
    // E.copy() is still the any-value method on the type value.
    assert_eq!(string(&format!("{src}type(E.copy())")), "type");
    assert_eq!(ok(&format!("{src}E.copy()")).repr(), "<enum E>");
    assert_eq!(num(&format!("{src}match (E.copy {{ v: 9 }}) {{ E.copy {{ v }} => v _ => 0 }}")), 9.0);
}

#[test]
fn enum_structural_equality_and_map_keys() {
    let src = "enum Color { Red, Green }\n";
    assert!(boolean(&format!("{SHAPE}Shape.Circle {{ radius: 2 }} == Shape.Circle {{ radius: 2 }}")));
    assert!(!boolean(&format!("{SHAPE}Shape.Circle {{ radius: 2 }} == Shape.Circle {{ radius: 3 }}")));
    assert!(!boolean(&format!("{SHAPE}Shape.Circle {{ radius: 2 }} == Shape.Rect {{ width: 2, height: 2 }}")));
    assert!(!boolean(&format!("{SHAPE}Shape.Circle {{ radius: 1 }} == {{\"radius\": 1}}")));
    assert!(!boolean(&format!("{SHAPE}Shape.Circle {{ radius: 1 }} == 1")));
    assert!(boolean(&format!("{src}Color.Red in [Color.Red, Color.Green]")));
    assert!(boolean(&format!("{src}Color.Red in {{Color.Red: 1}}")));
    assert_eq!(string(&format!("{src}m = {{Color.Red: \"r\"}}\nm[Color.Red]")), "r");
    // Two declarations with the same name are different enum types.
    assert!(!boolean("enum A { X { v } }\na = A.X { v: 1 }\nenum A { X { v } }\na == A.X { v: 1 }"));
}

#[test]
fn enum_display_in_containers() {
    let src = "enum Color { Red }\nenum Shape { Circle { radius } }\n";
    let v = ok(&format!("{src}[Color.Red, {{\"s\": Shape.Circle {{ radius: \"r\"}}}}]"));
    assert_eq!(v.repr(), "[Color.Red, {\"s\": Shape.Circle { radius: \"r\" }}]");
}

#[test]
fn enum_immutability_and_access_errors() {
    let pre = format!("{SHAPE}s = Shape.Circle {{ radius: 2 }}\n");
    assert!(err(&format!("{pre}s.radius")).contains("cannot access '.radius' on enum Shape (match the value to extract its fields)"));
    assert!(err(&format!("{pre}s.radius = 3")).contains("cannot assign '.radius' on Shape (enum values are immutable; construct a new value)"));
    assert!(err(&format!("{pre}s.radius[0] = 3")).contains("cannot access '.radius' on enum Shape (match the value to extract its fields)"));
    assert!(err(&format!("{pre}l = [s]\nl[0].radius = 3")).contains("cannot assign '.radius' on Shape (enum values are immutable; construct a new value)"));
    assert!(err(&format!("{pre}s.radius += 1")).contains("cannot access '.radius' on enum Shape"));
}

#[test]
fn enum_method_and_operation_restrictions() {
    let pre = format!("{SHAPE}s = Shape.Circle {{ radius: 2 }}\n");
    assert!(boolean(&format!("{pre}s.copy() == s")));
    assert!(boolean(&format!("{SHAPE}Shape.Circle {{ radius: 2 }}.copy() == Shape.Circle {{ radius: 2 }}")));
    assert!(err(&format!("{pre}s.foo()")).contains("Shape has no method 'foo'"));
    assert!(err(&format!("{SHAPE}Shape.foo()")).contains("type has no method 'foo'"));
    assert!(err(&format!("{pre}length(s)")).contains("length() of Shape.Circle { radius: 2 } (type Shape)"));
    assert!(err(&format!("{pre}for x in s {{}}")).contains("cannot iterate over Shape"));
    assert!(err(&format!("{pre}s[0]")).contains("cannot index Shape.Circle { radius: 2 } (type Shape)"));
    assert!(err(&format!("{pre}s[0:1]")).contains("cannot slice Shape.Circle { radius: 2 } (type Shape)"));
    assert!(err(&format!("{pre}s < s")).contains("cannot compare Shape and Shape"));
    assert!(err(&format!("{pre}min(s, s)")).contains("cannot compare Shape and Shape"));
    assert!(err(&format!("{pre}enumerate(s)")).contains("enumerate() expects a list, string, map or bytes, got Shape"));
    assert!(err(&format!("{SHAPE}length(Shape)")).contains("(type type)"));
}

#[test]
fn enum_nan_map_key_rejected() {
    assert!(err("enum E { V { x } }\nm = {}\nm[E.V { x: float(\"NaN\") }] = 1").contains("cannot use NaN as a map key"));
    assert!(err("enum E { V { x } }\n{E.V { x: float(\"NaN\") }: 1}").contains("cannot use NaN as a map key"));
}


#[test]
fn match_evaluates_recursive_enum_expr() {
    let src = "enum Expr { Num { value }, Add { left, right }, Neg { operand } }\nfunction eval(e) { return match e { Expr.Num { value } => value Expr.Add { left, right } => eval(left) + eval(right) Expr.Neg { operand } => -eval(operand) } }\n";
    assert_eq!(num(&format!("{src}eval(Expr.Add {{ left: Expr.Num {{ value: 2 }}, right: Expr.Neg {{ operand: Expr.Num {{ value: 5 }} }} }})")), -3.0);
    let tree = "enum Tree { Leaf { value }, Node { left, right } }\nfunction sum(e) { return match e { Tree.Leaf { value } => value Tree.Node { left, right } => sum(left) + sum(right) } }\n";
    assert_eq!(num(&format!("{tree}sum(Tree.Node {{ left: Tree.Leaf {{ value: 1 }}, right: Tree.Node {{ left: Tree.Leaf {{ value: 2 }}, right: Tree.Leaf {{ value: 3 }} }} }})")), 6.0);
}

#[test]
fn match_wildcard_and_binding_patterns() {
    assert_eq!(string("match 5 { _ => \"any\" }"), "any");
    assert_eq!(num("match 5 { x => x + 1 }"), 6.0);
    assert_eq!(num("match 7 { _x => _x * 2 }"), 14.0);
    // A bare underscore outside patterns is an ordinary variable.
    assert_eq!(num("_ = 5\n_ + 1"), 6.0);
    // Bindings remain assigned after the match (top level and function-wide).
    assert_eq!(num("match 3 { y => y }\ny"), 3.0);
    assert_eq!(num("function f() { match 3 { y => y } return y }\nf()"), 3.0);
    // A binding from a guard-failed arm keeps its value for later arms.
    assert_eq!(num("function f(v) { return match v { x if false => 0 _ => x } }\nf(42)"), 42.0);
}

#[test]
fn match_literal_patterns() {
    let src = "function classify(v) { return match v { none => \"none\"; true => \"t\"; false => \"f\"; -1 => \"neg1\"; -2.5 => \"negfloat\"; 0 => \"zero\"; \"hi\" => \"hi\"; _ => \"other\" } }\n";
    let v = ok(&format!("{src}[classify(none), classify(true), classify(false), classify(-1), classify(-2.5), classify(0), classify(0.0), classify(-0.0), classify(\"hi\"), classify(2.5)]"));
    assert_eq!(v.repr(), "[\"none\", \"t\", \"f\", \"neg1\", \"negfloat\", \"zero\", \"zero\", \"zero\", \"hi\", \"other\"]");
    // Literal patterns only match the same type (true is not 1, \"1\" is not 1).
    assert_eq!(string("match 1 { true => \"bool\" 1 => \"num\" }"), "num");
    assert_eq!(string("match \"1\" { 1 => \"num\" _ => \"other\" }"), "other");
}

#[test]
fn match_variant_patterns() {
    let pre = format!("{SHAPE}s = Shape.Circle {{ radius: 4 }}\n");
    // Payload variant without braces tests only the variant.
    assert_eq!(string(&format!("{pre}match s {{ Shape.Circle => \"circ\" _ => \"other\" }}")), "circ");
    assert_eq!(string(&format!("{pre}match s {{ Shape.Circle {{}} => \"circ\" _ => \"other\" }}")), "circ");
    assert_eq!(string(&format!("{pre}match s {{ Shape.Rect {{ width, height }} => \"rect\" _ => \"other\" }}")), "other");
    // Shorthand binds the field name; renaming binds another name; _ ignores.
    assert_eq!(num(&format!("{SHAPE}match (Shape.Rect {{ width: 3, height: 4 }}) {{ Shape.Rect {{ width, height: h }} => width + h _ => 0 }}")), 7.0);
    assert_eq!(string(&format!("{pre}match s {{ Shape.Circle {{ radius: _ }} => \"any radius\" _ => \"no\" }}")), "any radius");
    // Head via a variable holding the type value, and via a dotted map path.
    assert_eq!(num(&format!("{pre}E = Shape\nmatch s {{ E.Circle {{ radius }} => radius _ => 0 }}")), 4.0);
    assert_eq!(num(&format!("{pre}shapes = {{\"Shape\": Shape}}\nmatch s {{ shapes.Shape.Circle {{ radius }} => radius _ => 0 }}")), 4.0);
}

#[test]
fn match_nested_variant_patterns() {
    let src = "enum Expr { Num { value }, Add { left, right } }\nfunction check(e) { return match e { Expr.Add { left: Expr.Num { value: 0 }, right } => right Expr.Add { left, right } => left _ => -1 } }\n";
    assert_eq!(ok(&format!("{src}check(Expr.Add {{ left: Expr.Num {{ value: 0 }}, right: Expr.Num {{ value: 9 }} }})")).repr(), "Expr.Num { value: 9 }");
    assert_eq!(ok(&format!("{src}check(Expr.Add {{ left: Expr.Num {{ value: 5 }}, right: Expr.Num {{ value: 9 }} }})")).repr(), "Expr.Num { value: 5 }");
    assert_eq!(num(&format!("{src}check(Expr.Num {{ value: 3 }})")), -1.0);
}

#[test]
fn match_guards() {
    let src = format!("{SHAPE}function size(s) {{ return match s {{ Shape.Circle {{ radius }} if radius > 2 => \"big\" Shape.Circle {{ radius }} => \"small\" _ => \"other\" }} }}\n");
    assert_eq!(string(&format!("{src}size(Shape.Circle {{ radius: 5 }})")), "big");
    assert_eq!(string(&format!("{src}size(Shape.Circle {{ radius: 1 }})")), "small");
    assert_eq!(string(&format!("{src}size(Shape.Empty)")), "other");
    // Guard on a binding pattern; truthiness is spec truthiness (0 is truthy).
    assert_eq!(string("function f(x) { return match x { v if v > 10 => \"big\" v => \"small\" } }\nf(20)"), "big");
    assert_eq!(string("function f(x) { return match x { v if v > 10 => \"big\" v => \"small\" } }\nf(3)"), "small");
    assert_eq!(string(&format!("{SHAPE}match (Shape.Circle {{ radius: 0 }}) {{ Shape.Circle {{ radius }} if radius => \"truthy\" _ => \"falsy\" }}")), "truthy");
}

#[test]
fn match_heads_resolved_before_any_arm() {
    // An earlier wildcard arm would match, but head errors win.
    assert!(err("match 1 { _ => \"w\" Nope.Variant => \"v\" }").contains("undefined variable 'Nope'"));
    assert!(err("x = 5\nmatch 1 { _ => \"w\" x.Variant => \"v\" }").contains("variant pattern requires an enum type value, got 5 (type number)"));
    assert!(err(&format!("{SHAPE}match 1 {{ _ => \"w\" Shape.Nope => \"v\" }}")).contains("enum Shape has no variant 'Nope'"));
    assert!(err(&format!("{SHAPE}match 1 {{ _ => \"w\" Shape.Circle {{ bad: _ }} => \"v\" }}")).contains("variant Shape.Circle has no field 'bad'"));
    // Nested heads are resolved up front too.
    let src = "enum E { P { x }, Q { y } }\n";
    assert!(err(&format!("{src}match 1 {{ _ => 0 E.P {{ x: Nope2.Q {{ y }} }} => 1 }}")).contains("undefined variable 'Nope2'"));
}

#[test]
fn match_no_match_error() {
    assert!(err(&format!("{SHAPE}match (Shape.Circle {{ radius: -1 }}) {{ Shape.Rect {{ width, height }} => 0 }}")).contains("no match for value Shape.Circle { radius: -1 }"));
    assert!(err("enum Color { Red, Blue }\nmatch Color.Red { Color.Blue => 1 }").contains("no match for value Color.Red"));
    // Every guard failing is also no match.
    assert!(err("match 5 { x if x > 10 => 1 }").contains("no match for value 5"));
}

#[test]
fn match_pattern_parse_errors() {
    assert!(err("match 1 {}").contains("match requires at least one arm"));
    assert!(err(&format!("{SHAPE}match 1 {{ Shape.Rect {{ width: w, width: w2 }} => 0 }}")).contains("duplicate field 'width' in pattern"));
    assert!(err(&format!("{SHAPE}match (Shape.Rect {{ width: 1, height: 2 }}) {{ Shape.Rect {{ width: x, height: x }} => x }}")).contains("duplicate binding 'x' in pattern"));
    assert!(err("match 1 { [1] => 2 }").contains("expected pattern"));
    assert!(err("match 1 { 1 + 2 => 3 }").contains("expected '=>'"));
}


#[test]
fn match_block_arms_evaluate_to_none_and_run_statements() {
    assert_eq!(ok("x = match 1 { _ => { y = 2 } };\n[x, y]").repr(), "[none, 2]");
    assert_eq!(ok("match 1 { _ => {} }").repr(), "none");
    // A parenthesized map is an expression arm, a bare brace is a block.
    assert_eq!(ok("match 1 { _ => ({}) }").repr(), "{}");
    assert_eq!(ok("match 1 { _ => ({'a': 1}) }").repr(), "{\"a\": 1}");
}

#[test]
fn match_block_arm_control_flow() {
    assert_eq!(string("function f(v) { return match v { 1 => { return 'one' } _ => 'other' } }\nf(1)"), "one");
    assert_eq!(string("function f(v) { return match v { 1 => { return 'one' } _ => 'other' } }\nf(2)"), "other");
    assert_eq!(ok("log = []\nfor i in [1, 2, 3] { match i { 2 => { break } _ => { log.append(i) } } }\nlog").repr(), "[1]");
    assert_eq!(ok("log = []\nfor i in [1, 2, 3] { match i { 2 => { continue } _ => { log.append(i) } } }\nlog").repr(), "[1, 3]");
    // Return propagates through nested block arms.
    assert_eq!(string("function f() { return match 1 { _ => { return match 2 { 2 => { return 'deep' } _ => 'x' } } } }\nf()"), "deep");
}

#[test]
fn match_in_expression_positions() {
    // Assignment, return, call argument, list element, nested match, if branch.
    assert_eq!(num("x = match 1 { _ => 2 }\nx"), 2.0);
    assert_eq!(num("length(match 'ab' { _ => 'abcd' })"), 4.0);
    assert_eq!(ok("x = [match 1 { _ => 2 }]\nx").repr(), "[2]");
    assert_eq!(string("match 1 { 1 => match 2 { 2 => 'inner' _ => 'x' } _ => 'outer' }"), "inner");
    assert_eq!(num("r = if true { match 1 { _ => 5 } } else { 6 }\nr"), 5.0);
    // A match statement discards its value.
    assert_eq!(num("match 1 { _ => 99 }\n42"), 42.0);
    // Scrutinees of any type, evaluated once.
    assert_eq!(ok("match [1, 2] { xs => xs }").repr(), "[1, 2]");
    assert_eq!(num("log = []\nfunction scrut() { log.append(1) return 7 }\nmatch scrut() { 7 => log.length() _ => 0 }"), 1.0);
}

#[test]
fn match_arm_separation() {
    assert_eq!(string("match 2 { 1 => 'one'; 2 => 'two'; _ => 'other' }"), "two");
    assert_eq!(string("match 1 {\n  1 =>\n    'one'\n  _ => 'other'\n}"), "one");
    assert_eq!(num("match 1 {\n  _ => 1 +\n    2\n}"), 3.0);
    assert_eq!(num("function f(v) { return match v {\n  1 => 10\n  -1 => 20\n  _ => 30\n} }\nf(-1)"), 20.0);
    assert_eq!(num("function f(v) { return match v {\n  1 => 10\n  -1 => 20\n  _ => 30\n} }\nf(9)"), 30.0);
}

#[test]
fn match_guards_bare_identifier_and_lambda() {
    assert_eq!(string("match 5 { x if x == 5 => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match 5 { x if ((f => f)(x)) == 5 => 'yes' _ => 'no' }"), "yes");
}

#[test]
fn block_header_parenthesization() {
    // Parenthesized construction at the start of a header expression works.
    assert_eq!(num(&format!("{SHAPE}match (Shape.Circle {{ radius: 3 }}) {{ Shape.Circle {{ radius }} => radius _ => 0 }}")), 3.0);
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = if (Shape.Circle {{ radius: 1 }}).copy() == s {{ 'y' }} else {{ 'n' }}\nr")), "y");
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = '?'\nif (Shape.Circle {{ radius: 1 }}).copy() == s {{ r = 'y' }} else {{ r = 'n' }}\nr")), "y");
    // Unparenthesized, the brace opens the arm list / block instead: parse error.
    assert!(err(&format!("{SHAPE}match Shape.Circle {{ radius: 1 }} {{ _ => 1 }}")).contains("expected '=>'"));
}

#[test]
fn enum_and_match_are_keywords() {
    assert!(err("match = 5").contains("expected expression"));
    assert!(err("enum = 5").contains("expected enum name"));
    assert_eq!(num("matchCalc = 3\nmatchCalc"), 3.0);
    assert_eq!(num("enumerator = 4\nenumerator"), 4.0);
}

#[test]
fn enum_binding_is_an_ordinary_reassignable_binding() {
    assert_eq!(num("enum Color { Red }\nColor = 5\nColor"), 5.0);
    // Existing values keep the declaration they were constructed with.
    assert_eq!(string("enum Color { Red }\nc = Color.Red\nColor = 5\ntype(c)"), "Color");
}
#[test]
fn parenthesized_guards_parse() {
    // D1: a parenthesized guard expression is not a lambda parameter list.
    assert_eq!(string("match 5 { x if (x > 1) => 'big' _ => 'small' }"), "big");
    assert_eq!(string("match 5 { x if (x) => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match false { b if (b) => 'yes' _ => 'no' }"), "no");
    assert_eq!(string("match 1 { _ if (true) => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match 1 { _ if (false) => 'yes' _ => 'no' }"), "no");
    assert_eq!(string("match 5 { _ if (y => true) => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match 5 { x if ((y => y > 0)(x)) => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match 0 { x if ((y => y > 0)(x)) => 'yes' _ => 'no' }"), "no");
    // Unparenthesized lambda-call guard still parses (params not followed by =>).
    assert_eq!(string("match 5 { x if (y => y > 0)(x) => 'yes' _ => 'no' }"), "yes");
}

#[test]
fn map_literal_at_block_header_start_rejected() {
    // D2: a map literal at the very start of a header expression opens
    // the block instead, so it is a parse error in every header position.
    assert!(err("match {'a': 1} { m => type(m) }").contains("expected expression, found '{'"));
    assert!(err("if {'a': 1} { print('yes') }").contains("expected expression, found '{'"));
    assert!(err("while {'a': 1} { print('yes') }").contains("expected expression, found '{'"));
    assert!(err("for k in {'a': 1} { print(k) }").contains("expected expression, found '{'"));
    assert!(err("r = if {'a': 1} { 'y' } else { 'n' }").contains("expected expression, found '{'"));
    // Parenthesized forms work in every position.
    assert_eq!(string("match ({'a': 1}) { m => type(m) }").as_str(), "map");
    assert_eq!(string("r = '?'\nif ({'a': 1}) { r = 'y' } else { r = 'n' }\nr"), "y");
    assert_eq!(num("n = 0\nwhile (match n { 3 => false _ => true }) { n = n + 1 }\nn"), 3.0);
    assert_eq!(string("last = ''\nfor k in ({'a': 1}) { last = k }\nlast"), "a");
    assert_eq!(string("r = if ({'a': 1}) { 'y' } else { 'n' }\nr"), "y");
}

#[test]
fn literals_after_operator_in_header_are_allowed() {
    // Only the very start is suppressed: after an operator, map and
    // construction literals are ordinary primaries in header position.
    assert_eq!(string("m = {'a': 1}\nr = if m == {'a': 1} { 'y' } else { 'n' }\nr"), "y");
    // Construction literals are suppressed anywhere in a header (unified
    // with records upstream in #12), so parenthesize after an operator too.
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = if s == (Shape.Circle {{ radius: 1 }}) {{ 'y' }} else {{ 'n' }}\nr")), "y");
    assert!(err(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = if s == Shape.Circle {{ radius: 1 }} {{ 'y' }} else {{ 'n' }}")).contains("expected"));
    assert_eq!(string("m = {'a': 1}\nmatch m == {'a': 1} { true => 'y' _ => 'n' }"), "y");
}
#[test]
fn match_bindings_are_function_wide_locals() {
    // Reading a match-bound name before its match assigns it is the
    // uninitialized-local error, not a fall-back to a global (SPEC 6.4/6.6).
    assert!(err("g = 99\nfunction f() { r = y match 3 { y => y } return r }\nf()").contains("local variable 'y' is used before assignment"));
    // A match binding in a nested block is still the function-wide slot.
    assert_eq!(num("function f() { if true { match 4 { y => y } } return y }\nf()"), 4.0);
    // Closures capture the match-bound local by value at definition time.
    assert_eq!(num("function f() { match 7 { y => y } return () => y }\nf()()"), 7.0);
    // A closure defined before the match assigns the name sees it uninitialized.
    assert!(err("function f() { g = () => y match 7 { y => y } return g() }\nf()").contains("local variable 'y' is used before assignment"));
    // A later assignment to the same slot is visible to later reads.
    assert_eq!(num("function f() { match 7 { y => y } y = y + 1 return y }\nf()"), 8.0);
}

#[test]
fn match_failed_arm_leaves_no_partial_bindings() {
    // #86: a failed arm must not leak bindings it would have made before
    // the failing subpattern. The sentinel survives into the fallback arm.
    let pre = "enum E { P { a, b }, Wrap { inner } }\n";
    assert_eq!(num(&format!("{pre}function f() {{ x = 111 return match (E.Wrap {{ inner: E.P {{ a: 5, b: 7 }} }}) {{ E.Wrap {{ inner: E.P {{ a: x, b: 0 }} }} => 1 _ => x }} }}\nf()")), 111.0);
    // Same-name binding in the next arm takes that arm's value, not the
    // failed arm's partial one.
    assert_eq!(num(&format!("{pre}function f() {{ x = 111 return match (E.Wrap {{ inner: E.P {{ a: 5, b: 7 }} }}) {{ E.Wrap {{ inner: E.P {{ a: x, b: 0 }} }} => 1 E.Wrap {{ inner: E.P {{ a: x, b }} }} => x + b }} }}\nf()")), 12.0);
    // Flat variant: an earlier field binds, a later literal fails.
    assert_eq!(num(&format!("{pre}function f() {{ x = 111 return match (E.P {{ a: 5, b: 7 }}) {{ E.P {{ a: x, b: 0 }} => 1 _ => x }} }}\nf()")), 111.0);
    // Nested literal mismatch falls through to the correct nested arm.
    let src = "enum Expr { Num { value }, Add { left, right } }\nfunction f() { return match (Expr.Add { left: Expr.Num { value: 5 }, right: Expr.Num { value: 9 } }) { Expr.Add { left: Expr.Num { value: 0 }, right } => -1 Expr.Add { left: Expr.Num { value: v }, right: Expr.Num { value: w } } => v + w _ => -2 } }\n";
    assert_eq!(num(&format!("{src}f()")), 14.0);
    // The recursive-eval shape from the allocation report still evaluates
    // correctly with fallthrough across variant arms.
    let src = "enum Expr { Num { value }, Add { left, right }, Neg { operand } }\nfunction eval(e) { return match e { Expr.Num { value } => value Expr.Add { left, right } => eval(left) + eval(right) Expr.Neg { operand } => -eval(operand) } }\n";
    assert_eq!(num(&format!("{src}eval(Expr.Add {{ left: Expr.Num {{ value: 2 }}, right: Expr.Neg {{ operand: Expr.Num {{ value: 5 }} }} }})")), -3.0);
}

#[test]
fn upstream_error_kinds_and_try_catch() {
    // No-match is catchable with kind value (SPEC 6.6/11.4).
    assert_eq!(string("r = ''\ntry { match 1 { 2 => 'x' } } catch e { r = e.kind }\nr"), "value");
    assert_eq!(string("r = ''\ntry { match 1 { 2 => 'x' } } catch e { r = e.message }\nr"), "no match for value 1");
    // Enum immutability errors carry kind immutable (reads and final writes).
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = ''\ntry {{ x = s.radius }} catch e {{ r = e.kind }}\nr")), "immutable");
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = ''\ntry {{ s.radius = 2 }} catch e {{ r = e.kind }}\nr")), "immutable");
    assert_eq!(string(&format!("{SHAPE}s = Shape.Circle {{ radius: 1 }}\nr = ''\ntry {{ s.radius[0] = 2 }} catch e {{ r = e.kind }}\nr")), "immutable");
    // Type-shape errors carry kind type; undefined head roots carry undefined.
    assert_eq!(string("x = 5\nr = ''\ntry { match 1 { x.Variant => 1 _ => 2 } } catch e { r = e.kind }\nr"), "type");
    assert_eq!(string("r = ''\ntry { match 1 { Nope.Variant => 1 _ => 2 } } catch e { r = e.kind }\nr"), "undefined");
    assert_eq!(string(&format!("{SHAPE}r = ''\ntry {{ x = Shape.Circle {{}} }} catch e {{ r = e.kind }}\nr")), "value");
    // finally runs around a no-match error; execution continues after.
    assert_eq!(ok("log = []\ntry { match 1 { 2 => 'x' } } catch e { log.append('caught') } finally { log.append('fin') }\nlog").repr(), "[\"caught\", \"fin\"]");
}

#[test]
fn fstrings_elif_and_nonassoc_in_match() {
    // Formatted strings interpolate enum values with Display.
    assert_eq!(string(&format!("{SHAPE}{}", "f\"{Shape.Circle { radius: 2 }}\"")), "Shape.Circle { radius: 2 }");
    assert_eq!(string("enum Color { Red }\nf\"got {Color.Red}!\""), "got Color.Red!");
    // elif chains work inside match block arms and as arm expressions.
    assert_eq!(string("function f(v) { return match v { _ => { if v == 1 { return 'one' } elif v == 2 { return 'two' } else { return 'other' } } } }\nf(2)"), "two");
    assert_eq!(string("match 2 { _ => if 1 == 1 { 'a' } elif 2 == 2 { 'b' } else { 'c' } }"), "a");
    assert_eq!(string("match 3 { _ => if 1 == 2 { 'a' } elif 3 == 3 { 'b' } else { 'c' } }"), "b");
    // Comparisons do not chain, including in guards (upstream nonassoc rule).
    assert!(err("match 5 { x if 1 < x < 10 => 'y' _ => 'n' }").contains("cannot be chained"));
    assert!(err("match 1 { _ => 1 < 2 < 3 }").contains("cannot be chained"));
}
#[test]
fn multiline_enum_and_match_forms() {
    // Enum declarations may span lines freely (upstream newline parser).
    assert_eq!(string("enum E\n{\n  A,\n  B {\n    x,\n    y\n  }\n}\ntype(E.B { x: 1, y: 2 })"), "E");
    // Construction literals with multiline field lists.
    assert_eq!(ok("enum E { B { x, y } }\nE.B {\n  x: 1,\n  y: 2\n}").repr(), "E.B { x: 1, y: 2 }");
    // Variant patterns with multiline field lists.
    assert_eq!(num("enum E { B { x, y } }\nmatch (E.B { x: 3, y: 4 }) {\n  E.B {\n    x,\n    y\n  } => x + y\n  _ => 0\n}"), 7.0);
    // The match arm-list brace may open on the line after the scrutinee.
    assert_eq!(string("match 1\n{\n  _ => 'one'\n}"), "one");
    // A dotted construction head split across lines inside parentheses.
    assert_eq!(ok("enum Shape { Circle { radius } }\n(Shape.\nCircle { radius: 5 })\n").repr(), "Shape.Circle { radius: 5 }");
}

#[test]
fn bytes_literal_patterns() {
    assert_eq!(string("match b\"a\" { b\"a\" => 'yes' _ => 'no' }"), "yes");
    assert_eq!(string("match b\"a\" { \"a\" => 'str' _ => 'no' }"), "no");
    assert_eq!(string("match \"a\" { b\"a\" => 'bytes' _ => 'no' }"), "no");
}
#[test]
fn numeric_literal_patterns_exact() {
    // Exact mixed int/float equality (SPEC 4.4/6.6): 1 matches 1.0 both ways.
    assert_eq!(string("match 1.0 { 1 => 'int-pat' _ => 'no' }"), "int-pat");
    assert_eq!(string("match 1 { 1.0 => 'float-pat' _ => 'no' }"), "float-pat");
    assert_eq!(string("match -0.0 { 0 => 'zero' _ => 'no' }"), "zero");
    assert_eq!(string("match 0 { -0.0 => 'negzero' _ => 'no' }"), "negzero");
    assert_eq!(string("match 2 { 2.0 => 'two' _ => 'no' }"), "two");
    // Big integers beyond 2^53 stay exact: no float rounding anywhere.
    let src = "function check(v) { return match v { 9007199254740993 => 'exact' _ => 'no' } }\n";
    assert_eq!(ok(&format!("{src}[check(9007199254740993), check(9007199254740992.0), check(9007199254740992)]")).repr(), "[\"exact\", \"no\", \"no\"]");
    // INT_MIN arises by computation; a literal magnitude past i64::MAX is a lex error.
    assert_eq!(string("match (-9223372036854775807 - 1) { x if x == -9223372036854775807 - 1 => 'min' _ => 'no' }"), "min");
    assert!(err("match 1 { -9223372036854775808 => 'x' _ => 'no' }").contains("out of range"));
    // Enum fields keep exact integers in display and equality.
    assert_eq!(ok("enum E { V { x } }\nE.V { x: 9007199254740993 }").repr(), "E.V { x: 9007199254740993 }");
    assert!(boolean("enum E { V { x } }\nE.V { x: 1 } == E.V { x: 1.0 }"));
    assert!(!boolean("enum E { V { x } }\nE.V { x: 9007199254740993 } == E.V { x: 9007199254740992.0 }"));
    // Bitwise operators work in guards (upstream number model).
    assert_eq!(string("match 12 { x if (x & 4) == 4 => 'y' _ => 'n' }"), "y");
}
#[test]
fn records_and_enums_mixed() {
    // Record-type prefix in a construction head: exact spec error, now
    // reachable end-to-end with real record declarations.
    assert!(err("record Point { x, y }\nPoint.Circle { radius: 1 }").contains("record type Point has no variants"));
    // Records holding enum values; the enum is extracted by match.
    let src = "enum Shape { Circle { radius }, Empty }\nrecord Holder { s }\nh = Holder { s: Shape.Circle { radius: 3 } }\n";
    assert_eq!(ok(&format!("{src}h")).repr(), "Holder { s: Shape.Circle { radius: 3 } }");
    assert_eq!(num(&format!("{src}match h.s {{ Shape.Circle {{ radius }} => radius _ => 0 }}")), 3.0);
    // Enums holding records; pattern binds the record, body reads its fields.
    let src2 = "record Point { x, y }\nenum E { V { p } }\ne = E.V { p: Point { x: 4, y: 5 } }\n";
    assert_eq!(num(&format!("{src2}match e {{ E.V {{ p }} => p.x + p.y _ => 0 }}")), 9.0);
    // Enum with a bytes field matched by a bytes literal subpattern.
    assert_eq!(string("enum E { V { data } }\nmatch (E.V { data: b\"a\" }) { E.V { data: b\"a\" } => 'yes' _ => 'no' }"), "yes");
    // Record construction through a dotted head stored in a map.
    assert_eq!(ok("record Point { x, y }\nshapes = {'Point': Point}\nshapes.Point { x: 1, y: 2 }").repr(), "Point { x: 1, y: 2 }");
    // Direct enum-type head still errors by name with the first variant.
    assert!(err(&format!("{SHAPE}Shape {{ radius: 1 }}")).contains("enum type Shape requires a variant name (write Shape.Circle { ... })"));
    // Enum equality never crosses into records with the same fields.
    assert!(!boolean("record R { x }\nenum E { V { x } }\nR { x: 1 } == E.V { x: 1 }"));
}
struct TempProject { dir: std::path::PathBuf }

impl TempProject {
    fn new(name: &str) -> TempProject {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-enum-modules-{}-{}-{}", std::process::id(), name, n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp project");
        TempProject { dir }
    }
    fn write(&self, rel: &str, contents: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).expect("create parent"); }
        std::fs::write(&path, contents).expect("write file");
    }
    fn entry(&self) -> std::path::PathBuf { self.dir.join("main.lv") }
}

impl Drop for TempProject {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

fn entry_result(name: &str, files: &[(&str, &str)]) -> Value {
    let project = TempProject::new(name);
    for (rel, contents) in files { project.write(rel, contents); }
    let mut interp = Interpreter::new();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    let tokens = lexer::lex("result").expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    interp.run_repl(&stmts).expect("eval should run").expect("result value")
}

fn entry_err(name: &str, files: &[(&str, &str)]) -> String {
    let project = TempProject::new(name);
    for (rel, contents) in files { project.write(rel, contents); }
    let mut interp = Interpreter::new();
    interp.run_entry_file(&project.entry()).expect_err("entry should fail").to_string()
}

#[test]
fn module_exported_enums_construct_and_match() {
    let shapes = "enum Shape { Circle { radius }, Empty }\n";
    // Construction through a module namespace (dotted head).
    let v = entry_result("nsconstruct", &[("shapes.lv", shapes), ("main.lv", "import shapes\nresult = shapes.Shape.Circle { radius: 2 }\n")]);
    assert_eq!(v.repr(), "Shape.Circle { radius: 2 }");
    // From-imported enum type constructs variants directly.
    let v = entry_result("fromconstruct", &[("shapes.lv", shapes), ("main.lv", "from shapes import Shape\nresult = Shape.Empty\n")]);
    assert_eq!(v.repr(), "Shape.Empty");
    // Variant patterns with namespace and imported heads.
    let v = entry_result("nspattern", &[("shapes.lv", shapes), ("main.lv", "import shapes\nresult = match (shapes.Shape.Circle { radius: 7 }) { shapes.Shape.Circle { radius } => radius _ => 0 }\n")]);
    assert_eq!(v.repr(), "7");
    let v = entry_result("frompattern", &[("shapes.lv", shapes), ("main.lv", "from shapes import Shape\nresult = match (Shape.Circle { radius: 8 }) { Shape.Circle { radius } => radius _ => 0 }\n")]);
    assert_eq!(v.repr(), "8");
    // Exported enum values keep their declaring module's nominal identity.
    let v = entry_result("nsvalue", &[("shapes.lv", "enum Color { Red }\nc = Color.Red\n"), ("main.lv", "import shapes\nresult = [shapes.c, type(shapes.c), shapes.c == shapes.Color.Red]\n")]);
    assert_eq!(v.repr(), "[Color.Red, \"Color\", true]");
}

#[test]
fn module_enum_identity_and_privacy() {
    // A same-named local declaration is a different enum type.
    let v = entry_result("identity", &[("shapes.lv", "enum Shape { Circle { radius } }\n"), ("main.lv", "import shapes\nenum Shape { Circle { radius } }\nresult = shapes.Shape.Circle { radius: 1 } == Shape.Circle { radius: 1 }\n")]);
    assert_eq!(v.repr(), "false");
    let v = entry_result("identitypat", &[("shapes.lv", "enum Shape { Circle { radius } }\n"), ("main.lv", "import shapes\nenum Shape { Circle { radius } }\nresult = match (shapes.Shape.Circle { radius: 1 }) { Shape.Circle { radius } => 'local' _ => 'other' }\n")]);
    assert_eq!(v.repr(), "\"other\"");
    // Private (_-prefixed) enum declarations are not exported.
    let err = entry_err("privateattr", &[("shapes.lv", "enum _Hidden { A }\n"), ("main.lv", "import shapes\nresult = shapes._Hidden\n")]);
    assert!(err.contains("is private"), "{}", err);
    let err = entry_err("privatefrom", &[("shapes.lv", "enum _Hidden { A }\n"), ("main.lv", "from shapes import _Hidden\nresult = _Hidden.A\n")]);
    assert!(err.contains("is private"), "{}", err);
    // Namespaces and imported enum bindings are read-only.
    let err = entry_err("nsreadonly", &[("shapes.lv", "enum Shape { Empty }\n"), ("main.lv", "import shapes\nshapes.Shape = 5\n")]);
    assert!(err.contains("read-only"), "{}", err);
    let err = entry_err("impreadonly", &[("shapes.lv", "enum Shape { Empty }\n"), ("main.lv", "from shapes import Shape\nShape = 5\n")]);
    assert!(err.contains("import"), "{}", err);
    // Records and enums mixed across modules.
    let v = entry_result("mixedmod", &[("geo.lv", "record Point { x, y }\nenum E { V { p } }\n"), ("main.lv", "import geo\nresult = match (geo.E.V { p: geo.Point { x: 4, y: 5 } }) { geo.E.V { p } => p.x + p.y _ => 0 }\n")]);
    assert_eq!(v.repr(), "9");
}

#[test]
fn record_construction_error_precedence_and_ordering_43() {
    // #43: duplicate/unknown/missing errors and storage ordering for
    // records, including the interleaved precedence between them.
    let pre = "record Point { x, y }\n";
    assert_eq!(ok(&format!("{pre}Point {{ y: 2, x: 1 }}")).repr(), "Point { x: 1, y: 2 }");
    let kind_msg = |body: &str| -> String {
        let src = format!(
            "{pre}r = ''\ntry {{ p = Point {} }} catch e {{ r = e.kind + ':' + e.message }}\nr",
            body
        );
        string(&src)
    };
    // Duplicate (kind value), wherever the repeat appears.
    assert_eq!(kind_msg("{ x: 1, x: 2, y: 3 }"), "value:duplicate field 'x' in record Point");
    assert_eq!(kind_msg("{ x: 1, y: 2, x: 3 }"), "value:duplicate field 'x' in record Point");
    // Unknown field (kind key for records).
    assert_eq!(kind_msg("{ x: 1, y: 2, z: 3 }"), "key:record Point has no field 'z'");
    // Missing field (kind value): first missing in declaration order.
    assert_eq!(kind_msg("{ x: 1 }"), "value:missing field 'y' for record Point");
    assert_eq!(kind_msg("{ y: 2 }"), "value:missing field 'x' for record Point");
    assert_eq!(kind_msg("{}"), "value:missing field 'x' for record Point");
    // Supplied-field validation (unknown/duplicate) precedes missing.
    assert_eq!(kind_msg("{ x: 1, z: 2 }"), "key:record Point has no field 'z'");
    assert_eq!(kind_msg("{ x: 1, x: 2 }"), "value:duplicate field 'x' in record Point");
    // Interleaving in supplied order: an earlier duplicate beats a
    // later unknown, and an earlier unknown beats a later duplicate.
    assert_eq!(kind_msg("{ x: 1, x: 2, z: 3 }"), "value:duplicate field 'x' in record Point");
    assert_eq!(kind_msg("{ z: 1, x: 2, x: 3 }"), "key:record Point has no field 'z'");
    // A repeated unknown name reports unknown (first occurrence).
    assert_eq!(kind_msg("{ z: 1, z: 2 }"), "key:record Point has no field 'z'");
    // Dynamic heads (alias / holder map) keep the declared type name
    // in errors and declaration order in stored values.
    assert_eq!(
        ok(&format!("{pre}Alias = Point\nAlias {{ y: 2, x: 1 }}")).repr(),
        "Point { x: 1, y: 2 }"
    );
    assert!(err(&format!("{pre}Alias = Point\nAlias {{ x: 1 }}"))
        .contains("missing field 'y' for record Point"));
    assert_eq!(
        ok(&format!("{pre}holders = {{\"Point\": Point}}\nholders.Point {{ y: 2, x: 1 }}")).repr(),
        "Point { x: 1, y: 2 }"
    );
}

#[test]
fn record_construction_fast_and_general_paths_150() {
    // #150: the declaration-order fast path and the re-scanning
    // general path (neither allocates a slot_regs Vec) must store
    // declaration order, read fields by declared slot, and keep
    // nested/empty records, COW aliasing, and field evaluation
    // side effects identical to the former slot_regs path. Exact
    // kind/message/line for every validation error is pinned here
    // as well as in the #43 precedence test above.
    // Storage order and field reads, both paths, distinct values.
    assert_eq!(
        ok("record Point { x, y, z }\np = Point { x: 1, y: 2, z: 3 }\nq = Point { z: 30, x: 10, y: 20 }\n[p, q, p.x + p.y * 10 + p.z * 100, q.x + q.y * 10 + q.z * 100]").repr(),
        "[Point { x: 1, y: 2, z: 3 }, Point { x: 10, y: 20, z: 30 }, 321, 3210]"
    );
    // Nested records (inner literal both paths) and empty record.
    assert_eq!(
        ok("record Inner { v }\nrecord Outer { inner, tag }\nrecord E {}\no = Outer { tag: 7, inner: Inner { v: 42 } }\n[o, o.inner.v, E {} == E {}, type(E {}), E {}]").repr(),
        "[Outer { inner: Inner { v: 42 }, tag: 7 }, 42, true, \"E\", E {}]"
    );
    // COW aliasing of a general-path (reordered) nested record:
    // mutating the alias at depth must not touch the original.
    assert_eq!(
        ok("record Inner { v }\nrecord Outer { inner, n }\no = Outer { n: 2, inner: Inner { v: 1 } }\na = o\na.inner.v = 5\n[o, a]").repr(),
        "[Outer { inner: Inner { v: 1 }, n: 2 }, Outer { inner: Inner { v: 5 }, n: 2 }]"
    );
    // Exact kind/message/line per validation error. The construct
    // expression is on line 3 of each source.
    let err_parts = |body: &str| -> (String, String, usize) {
        let src = format!("record Point {{ x, y }}\n\nPoint {body}");
        let tokens = lexer::lex(&src).expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        let mut interp = Interpreter::new();
        match interp.run_repl(&stmts) {
            Err(e) => e.into_parts(),
            Ok(v) => panic!("expected error, got {v:?} for {body}"),
        }
    };
    assert_eq!(
        err_parts("{ x: 1, x: 2 }"),
        ("value".to_string(), "duplicate field 'x' in record Point".to_string(), 3)
    );
    assert_eq!(
        err_parts("{ y: 1, x: 2, y: 3 }"),
        ("value".to_string(), "duplicate field 'y' in record Point".to_string(), 3)
    );
    assert_eq!(
        err_parts("{ x: 1, z: 2 }"),
        ("key".to_string(), "record Point has no field 'z'".to_string(), 3)
    );
    // Earlier unknown beats a later duplicate; earlier duplicate
    // beats a later unknown.
    assert_eq!(
        err_parts("{ z: 1, x: 2, x: 3 }"),
        ("key".to_string(), "record Point has no field 'z'".to_string(), 3)
    );
    assert_eq!(
        err_parts("{ x: 1, x: 2, z: 3 }"),
        ("value".to_string(), "duplicate field 'x' in record Point".to_string(), 3)
    );
    // Missing is the first missing field in declaration order.
    assert_eq!(
        err_parts("{ y: 2 }"),
        ("value".to_string(), "missing field 'x' for record Point".to_string(), 3)
    );
    assert_eq!(
        err_parts("{ x: 1 }"),
        ("value".to_string(), "missing field 'y' for record Point".to_string(), 3)
    );
    assert_eq!(
        err_parts("{}"),
        ("value".to_string(), "missing field 'x' for record Point".to_string(), 3)
    );
    // Field expressions evaluate in supplied order, all of them
    // before construction validation raises.
    assert_eq!(
        ok("record Point { x, y }\nlog = []\nfunction t(v) { log.append(v); return v }\nr = ''\ntry { p = Point { z: t(1), y: t(2), x: t(3) } } catch e { r = e.kind }\n[log, r]").repr(),
        "[[1, 2, 3], \"key\"]"
    );
    assert_eq!(
        ok("record Point { x, y }\nlog = []\nfunction t(v) { log.append(v); return v }\nr = ''\ntry { p = Point { x: t(1), x: t(2), y: t(3) } } catch e { r = e.kind }\n[log, r]").repr(),
        "[[1, 2, 3], \"value\"]"
    );
    assert_eq!(
        ok("record Point { x, y }\nlog = []\nfunction t(v) { log.append(v); return v }\np = Point { y: t(2), x: t(1) }\n[log, p]").repr(),
        "[[2, 1], Point { x: 1, y: 2 }]"
    );
}

#[test]
fn enum_construction_error_precedence_and_ordering_43() {
    // #43: duplicate/unknown/missing errors and storage ordering for
    // enum variants, including precedence and dynamic heads.
    assert_eq!(
        ok(&format!("{SHAPE}Shape.Rect {{ height: 3, width: 2 }}")).repr(),
        "Shape.Rect { width: 2, height: 3 }"
    );
    let kind_msg = |expr: &str| -> String {
        let src = format!(
            "{SHAPE}r = ''\ntry {{ v = {} }} catch e {{ r = e.kind + ':' + e.message }}\nr",
            expr
        );
        string(&src)
    };
    // Duplicate (kind value), preceding missing fill.
    assert_eq!(
        kind_msg("Shape.Rect { width: 1, width: 2 }"),
        "value:duplicate field 'width' in variant Shape.Rect"
    );
    // Unknown field (kind type for variants), preceding missing.
    assert_eq!(
        kind_msg("Shape.Rect { width: 1, depth: 2 }"),
        "type:variant Shape.Rect has no field 'depth'"
    );
    // Missing (kind value): first missing in declaration order.
    assert_eq!(
        kind_msg("Shape.Rect { height: 2 }"),
        "value:missing field 'width' for variant Shape.Rect"
    );
    assert_eq!(
        kind_msg("Shape.Rect {}"),
        "value:missing field 'width' for variant Shape.Rect"
    );
    // Interleaving in supplied order, as for records.
    assert_eq!(
        kind_msg("Shape.Rect { depth: 1, width: 1, width: 2 }"),
        "type:variant Shape.Rect has no field 'depth'"
    );
    assert_eq!(
        kind_msg("Shape.Rect { width: 1, width: 2, depth: 3 }"),
        "value:duplicate field 'width' in variant Shape.Rect"
    );
    // A repeated unknown name reports unknown, not duplicate.
    assert_eq!(
        kind_msg("Shape.Circle { r: 1, r: 2 }"),
        "type:variant Shape.Circle has no field 'r'"
    );
    // Unknown variant (kind type) precedes every field check.
    assert_eq!(
        kind_msg("Shape.Square { radius: 1 }"),
        "type:enum Shape has no variant 'Square'"
    );
    assert_eq!(
        kind_msg("Shape.Square { bad: 1, bad: 2 }"),
        "type:enum Shape has no variant 'Square'"
    );
    // Dynamic heads (alias / holder map) keep declaration order.
    assert_eq!(
        ok(&format!("{SHAPE}E = Shape\nE.Rect {{ height: 3, width: 2 }}")).repr(),
        "Shape.Rect { width: 2, height: 3 }"
    );
    assert_eq!(
        ok(&format!(
            "{SHAPE}shapes = {{\"Shape\": Shape}}\nshapes.Shape.Rect {{ height: 3, width: 2 }}"
        ))
        .repr(),
        "Shape.Rect { width: 2, height: 3 }"
    );
    assert!(err(&format!("{SHAPE}E = Shape\nE.Rect {{ width: 1 }}"))
        .contains("missing field 'height' for variant Shape.Rect"));
}

#[test]
fn wide_record_construction_in_loop_43() {
    // #43 scaling, deterministic (no wall-clock assertion): a 160-field
    // record supplied in reverse declaration order, constructed 2000
    // times in a loop. Indexed slot filling costs one hash lookup per
    // supplied field; the previous validation/reordering rescanned the
    // supplied and declared fields per field (O(F^2) per construction).
    const F: usize = 160;
    const ITERS: usize = 2000;
    let fields: Vec<String> = (0..F).map(|i| format!("f{i}")).collect();
    let decl = format!("record Wide {{ {} }}\n", fields.join(", "));
    let supplied: Vec<String> = (0..F)
        .rev()
        .map(|i| format!("{}: {}", fields[i], i))
        .collect();
    let expected_repr = format!(
        "Wide {{ {} }}",
        (0..F)
            .map(|i| format!("{}: {}", fields[i], i))
            .collect::<Vec<_>>().join(", ")
    );
    let src = format!(
        "{decl}total = 0\ni = 0\nwhile i < {ITERS} {{\n  w = Wide {{ {} }}\n  total += w.f0 + w.f{}\n  i += 1\n}}\n[total, w]",
        supplied.join(", "),
        F - 1
    );
    assert_eq!(
        ok(&src).repr(),
        format!("[{}, {}]", ITERS * (F - 1), expected_repr)
    );
}

#[test]
fn wide_enum_construction_in_loop_43() {
    // #43 scaling, deterministic (no wall-clock assertion): the wide
    // variant sits behind 200 dummy variants, so the per-construction
    // variant lookup plus the 120-field validation/reordering run
    // 2000 times; both must stay indexed/linear instead of rescanning
    // the variant list and fields per construction.
    const V: usize = 200;
    const F: usize = 120;
    const ITERS: usize = 2000;
    let mut variants: Vec<String> = (0..V).map(|i| format!("V{i} {{ x }}")).collect();
    let fields: Vec<String> = (0..F).map(|i| format!("f{i}")).collect();
    variants.push(format!("Wide {{ {} }}", fields.join(", ")));
    let decl = format!("enum Big {{ {} }}\n", variants.join(", "));
    let supplied: Vec<String> = (0..F)
        .rev()
        .map(|i| format!("{}: {}", fields[i], i))
        .collect();
    let expected_repr = format!(
        "Big.Wide {{ {} }}",
        (0..F)
            .map(|i| format!("{}: {}", fields[i], i))
            .collect::<Vec<_>>().join(", ")
    );
    let src = format!(
        "{decl}total = 0\ni = 0\nwhile i < {ITERS} {{\n  e = Big.Wide {{ {} }}\n  total += 1\n  i += 1\n}}\n[total, e]",
        supplied.join(", ")
    );
    assert_eq!(ok(&src).repr(), format!("[{ITERS}, {expected_repr}]"));
}
#[test]
fn wide_record_field_access_in_loop_48() {
    // #48 scaling, deterministic (no wall-clock assertion): a
    // 160-field record is read and written through every field on
    // each of 200 iterations, flat and through a nested record.
    // Indexed access costs one hash lookup per access; the former
    // declaration scan made a full pass over all fields quadratic.
    // COW aliasing is pinned: writes through one alias never disturb
    // the other.
    const F: usize = 160;
    const ITERS: usize = 200;
    let fields: Vec<String> = (0..F).map(|i| format!("f{i}")).collect();
    let decl = format!("record Wide {{ {} }}\n", fields.join(", "));
    let supplied: Vec<String> = (0..F).map(|i| format!("{}: {}", fields[i], i)).collect();
    let writes: Vec<String> = fields.iter().map(|f| format!("w.{f} = w.{f} + 1")).collect();
    let reads: Vec<String> = fields.iter().map(|f| format!("total = total + w.{f}")).collect();
    let nested_writes: Vec<String> = fields
        .iter()
        .map(|f| format!("o.inner.{f} = o.inner.{f} + 1"))
        .collect();
    let nested_reads: Vec<String> = fields
        .iter()
        .map(|f| format!("ntotal = ntotal + o.inner.{f}"))
        .collect();
    let src = format!(
        "{decl}record Outer {{ inner }}\nw = Wide {{ {} }}\nalias = w\no = Outer {{ inner: Wide {{ {} }} }}\ntotal = 0\nntotal = 0\ni = 0\nwhile i < {ITERS} {{\n{}\n{}\n{}\n{}\n  i += 1\n}}\n[total, ntotal, w.f0, alias.f0, o.inner.f{}]",
        supplied.join(", "),
        supplied.join(", "),
        writes.join("\n"),
        reads.join("\n"),
        nested_writes.join("\n"),
        nested_reads.join("\n"),
        F - 1
    );
    // Each pass reads back supplied_i + iteration for every field, for
    // the flat and nested records alike; alias keeps the pre-loop
    // values (copy-on-write), so alias.f0 is still its supplied 0.
    let supplied_sum: i64 = (0..F as i64).sum();
    let increments: i64 = (F as i64) * (ITERS as i64) * ((ITERS as i64) + 1) / 2;
    let per_pass = supplied_sum * (ITERS as i64) + increments;
    assert_eq!(
        ok(&src).repr(),
        format!("[{per_pass}, {per_pass}, {ITERS}, 0, {}]", F - 1 + ITERS)
    );
    // Missing-field errors keep kind and message on the direct and
    // nested (descend) paths, for reads and writes alike.
    let pre = format!("{decl}w = Wide {{ {} }}\n", supplied.join(", "));
    let kind_msg = |body: &str| -> String {
        let src = format!("{pre}r = ''\ntry {{ {body} }} catch e {{ r = e.kind + ':' + e.message }}\nr");
        string(&src)
    };
    assert_eq!(kind_msg("x = w.nope"), "key:record Wide has no field 'nope'");
    assert_eq!(kind_msg("w.nope = 1"), "key:record Wide has no field 'nope'");
    assert_eq!(kind_msg("w.nope += 1"), "key:record Wide has no field 'nope'");
    let nested = format!(
        "{decl}record Outer {{ inner }}\no = Outer {{ inner: Wide {{ {} }} }}\n",
        supplied.join(", ")
    );
    assert!(err(&format!("{nested}o.inner.nope = 1")).contains("record Wide has no field 'nope'"));
    assert!(err(&format!("{nested}x = o.inner.nope")).contains("record Wide has no field 'nope'"));
}

#[test]
fn wide_enum_variant_access_and_match_48() {
    // #48 scaling, deterministic (no wall-clock assertion): the wide
    // variant sits behind 200 dummy variants and carries 120 fields.
    // Type-attribute variant lookup, pattern-head resolution, and
    // per-field pattern extraction each run 200 times in a loop;
    // indexed lookup keeps every one hash-based instead of rescanning
    // the variant list or the declared/stored fields per name.
    const V: usize = 200;
    const F: usize = 120;
    const ITERS: usize = 200;
    let fields: Vec<String> = (0..F).map(|i| format!("f{i}")).collect();
    let mut variants: Vec<String> = (0..V).map(|i| format!("D{i}")).collect();
    variants.push(format!("Wide {{ {} }}", fields.join(", ")));
    let decl = format!("enum Big {{ {} }}\n", variants.join(", "));
    let supplied: Vec<String> = (0..F).rev().map(|i| format!("{}: {}", fields[i], i)).collect();
    let pattern_fields = fields.join(", ");
    let sum_expr = fields.join(" + ");
    let src = format!(
        "{decl}total = 0\ni = 0\nwhile i < {ITERS} {{\n  e = Big.Wide {{ {} }}\n  r = match e {{ Big.Wide {{ {pattern_fields} }} => {sum_expr} _ => -1 }}\n  total += r\n  i += 1\n}}\n[total, Big.D{}, e]",
        supplied.join(", "),
        V - 1
    );
    let per_match: i64 = (0..F as i64).sum();
    let expected_repr = format!(
        "Big.Wide {{ {} }}",
        (0..F).map(|i| format!("{}: {}", fields[i], i)).collect::<Vec<_>>().join(", ")
    );
    assert_eq!(
        ok(&src).repr(),
        format!("[{}, Big.D{}, {}]", per_match * ITERS as i64, V - 1, expected_repr)
    );
    // Variant/field errors keep their kind and message on the indexed
    // paths: bare type access, pattern heads, and enum immutability.
    let pre = format!("{decl}e = Big.Wide {{ {} }}\n", supplied.join(", "));
    assert!(err(&format!("{decl}Big.Nope")).contains("enum Big has no variant 'Nope'"));
    assert!(err(&format!("{decl}Big.Wide"))
        .contains("variant Big.Wide has fields; construct it with Big.Wide { ... }"));
    assert!(err(&format!("{pre}match e {{ Big.Wide {{ nope }} => 1 _ => 0 }}"))
        .contains("variant Big.Wide has no field 'nope'"));
    assert!(err(&format!("{pre}match e {{ Big.Nope {{ f0 }} => 1 _ => 0 }}"))
        .contains("enum Big has no variant 'Nope'"));
    assert!(err(&format!("{pre}e.f0 = 1"))
        .contains("cannot assign '.f0' on Big (enum values are immutable; construct a new value)"));
    assert!(err(&format!("{pre}x = e.f0"))
        .contains("cannot access '.f0' on enum Big (match the value to extract its fields)"));
}

