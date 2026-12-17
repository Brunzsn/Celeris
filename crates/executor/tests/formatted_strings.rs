//! Formatted string literals (SPEC §2.6): lexing, interpolation parsing,
//! evaluation order, Display conversion, and exact error cases.

use levitas_core::Value;
use levitas_syntax::lexer::{lex, TokenKind};
use levitas_syntax::parser;
use levitas_executor::Interpreter;

fn run(source: &str) -> Result<Option<Value>, String> {
    let tokens = lex(source).map_err(|e| e.to_string())?;
    let stmts = parser::parse(tokens).map_err(|e| e.to_string())?;
    let mut interp = Interpreter::new();
    interp.run_repl(&stmts).map_err(|e| e.into_parts().1)
}

fn run_value(source: &str) -> Value {
    match run(source) {
        Ok(Some(v)) => v,
        Ok(None) => panic!("expected a value from {source:?}, got none"),
        Err(e) => panic!("expected success from {source:?}, got error: {e}"),
    }
}

/// Evaluate a script whose trailing expression statement is the value under
/// test, requiring that value to be a string.
fn eval_str(source: &str) -> String {
    match run_value(source) {
        Value::Str(s) => (*s).to_owned(),
        other => panic!("expected string from {source:?}, got {}", other.repr()),
    }
}

fn lex_error(source: &str) -> levitas_syntax::lexer::LexError {
    match lex(source) {
        Err(e) => e,
        Ok(toks) => panic!("expected lex error from {source:?}, got tokens {toks:?}"),
    }
}

fn parse_error(source: &str) -> levitas_syntax::parser::ParseError {
    let tokens = lex(source).unwrap_or_else(|e| panic!("expected lex success for {source:?}, got {e}"));
    match parser::parse(tokens) {
        Err(e) => e,
        Ok(stmts) => panic!("expected parse error from {source:?}, got {stmts:?}"),
    }
}

// ---- evaluation: basics -------------------------------------------------

#[test]
fn spec_example() {
    assert_eq!(
        eval_str("name = \"ada\"\nf\"Hello, {name}! {1 + 2}\""),
        "Hello, ada! 3"
    );
}

#[test]
fn empty_and_literal_only() {
    assert_eq!(eval_str("f\"\""), "");
    assert_eq!(eval_str("f''"), "");
    assert_eq!(eval_str("f\"no interp\""), "no interp");
    assert_eq!(eval_str("f\" \""), " ");
}

#[test]
fn single_quoted_outer() {
    assert_eq!(eval_str("f'hi {1 + 1}'"), "hi 2");
}

#[test]
fn result_is_a_string_value() {
    let v = run_value("f\"x{1}y\"");
    assert!(matches!(v, Value::Str(_)), "{}", v.repr());
    assert_eq!(v.type_name(), "string");
}

#[test]
fn literal_brace_escapes() {
    assert_eq!(eval_str(r##"f"{{literal braces}}""##), "{literal braces}");
    assert_eq!(eval_str(r##"f"{{""##), "{");
    assert_eq!(eval_str(r##"f"}}""##), "}");
    assert_eq!(eval_str(r##"f"{{}}""##), "{}");
    assert_eq!(eval_str("x = 7\nf\"{{{x}}}\"") , "{7}");
    assert_eq!(eval_str("x = 7\nf\"{{}}{x}{{}}\""), "{}7{}");
}

#[test]
fn escapes_in_literal_text() {
    // Levitas source contains backslash escapes; the value is decoded.
    let got = eval_str(r##"f"a\nb\tc\rd\0e\\f\"g\'h""##);
    assert_eq!(got, "a\nb\tc\rd\0e\\f\"g'h");
}

#[test]
fn display_conversion() {
    // Strings raw (no quotes), numbers per number formatting, bool/none,
    // containers in repr form, builtin display.
    let src = r##"s = "ada"
f"{s}|{1.5}|{4 / 2}|{true}|{none}|{[1, "a", none]}|{ {"k": [1, 2]} }|{print}""##;
    assert_eq!(
        eval_str(src),
        "ada|1.5|2|true|none|[1, \"a\", none]|{\"k\": [1, 2]}|<builtin print>"
    );
    assert_eq!(
        eval_str("function make() { return 1 }\nf\"{make}\""),
        "<fn make>"
    );
    assert_eq!(eval_str("f\"{(x) => x}\""), "<function>");
    assert_eq!(eval_str("f\"{[]}{{}}\""), "[]{}");
}

#[test]
fn direct_write_number_and_container_interpolations() {
    // Numbers render through the direct writer: integral floats have no
    // trailing .0, -0.0 is "0", magnitudes are full decimal digits.
    assert_eq!(
        eval_str("f\"n={1.0}|{2.0}|{-0.0}|{0.1}|{1e20}|{1e-7}|{1234567}\""),
        "n=1|2|0|0.1|100000000000000000000|0.0000001|1234567"
    );
    // Multiple interpolations of numbers/strings/containers plus literal
    // braces, in one formatted string.
    assert_eq!(
        eval_str(r##"x = 3
f"a={x} b={1.5} c={1.0} d={[1, 's', none]} e={ {'k': x} } {{lit}}""##),
        "a=3 b=1.5 c=1 d=[1, \"s\", none] e={\"k\": 3} {lit}"
    );
    // Nested formatted strings interpolating numbers and containers.
    assert_eq!(
        eval_str(r##"s = "ada"
f"{s}|{f"n={2.0}"}|{f"{[1.5]}"}""##),
        "ada|n=2|[1.5]"
    );
    // Record and enum values render through Display.
    assert_eq!(
        eval_str("enum Color { Red, Rgb { r, g, b } }\nrecord Point { x, y }\nf\"{Color.Red}|{Color.Rgb { r: 1, g: 2, b: 3 }}|{Point { x: 1, y: 2 }}\""),
        "Color.Red|Color.Rgb { r: 1, g: 2, b: 3 }|Point { x: 1, y: 2 }"
    );
}

#[test]
fn adjacent_and_boundary_interpolations() {
    assert_eq!(eval_str("f\"{1}{2}\""), "12");
    assert_eq!(eval_str("f\"{1}mid{2}\""), "1mid2");
    assert_eq!(eval_str("f\" {1} \""), " 1 ");
}

// ---- evaluation: interpolation expressions -----------------------------

#[test]
fn nested_brackets_and_literals() {
    assert_eq!(eval_str(r##"f"{ {"a": 1}["a"] }""##), "1");
    assert_eq!(eval_str(r##"f"{ {"a": 1}}" "##), "{\"a\": 1}");
    assert_eq!(eval_str("f\"{ [10, 20, 30][1] }\""), "20");
    assert_eq!(eval_str("f\"{ [10, 20, 30][0:2] }\""), "[10, 20]");
    assert_eq!(eval_str("f\"{ [1, 2, 3][::-1] }\""), "[3, 2, 1]");
    assert_eq!(eval_str("f\"{ (1 + 2) * 3 }\""), "9");
    assert_eq!(eval_str("f\"{ {} }\""), "{}");
    assert_eq!(eval_str("f\"{ {\"a\": 5}.a }\""), "5");
}

#[test]
fn if_expressions_inside() {
    assert_eq!(eval_str("f\"{ if true { \"yes\" } else { \"no\" } }\""), "yes");
    assert_eq!(eval_str("f\"{ if false { \"yes\" } else { \"no\" } }\""), "no");
    assert_eq!(eval_str("f\"{ if false { 1 } }\""), "none");
}

#[test]
fn calls_lambdas_and_function_expressions() {
    assert_eq!(eval_str("g = (x) => x * 2\nf\"{g(21)}\""), "42");
    assert_eq!(eval_str("f\"{ ((x) => x + 1)(5) }\""), "6");
    assert_eq!(eval_str("f\"{ function() { return 7 }() }\""), "7");
    assert_eq!(eval_str("f\"{ function() { return \"x\" }() }\""), "x");
    assert_eq!(eval_str("f\"{ \"ab\".upper() }\""), "AB");
    assert_eq!(eval_str("f\"{ function g() { return 3 }() }\""), "3");
    // A function named f called with a formatted-string argument.
    assert_eq!(eval_str("function f(s) { return s }\nf(f\"hi\")"), "hi");
}

#[test]
fn postfix_on_formatted_string() {
    assert_eq!(eval_str("f\"{'ab'}\".upper()"), "AB");
    assert_eq!(eval_str("f\"abc\"[1]"), "b");
    assert_eq!(eval_str("f\"abc\"[0:2]"), "ab");
}

#[test]
fn nested_formatted_strings() {
    // Same-quote nesting, three levels deep.
    assert_eq!(eval_str("x = 7\nf\"{f\"{f\"{x}\"}\"}\""), "7");
    assert_eq!(
        eval_str("f'outer {f\"inner {3}\"} end'"),
        "outer inner 3 end"
    );
    // Nested formatted string after an operator.
    assert_eq!(eval_str("f\"{ \"a\" + f\"b{2}\" }\""), "ab2");
    // Formatted strings as map keys inside an interpolation.
    assert_eq!(eval_str("f\"{ {f\"k{1}\": 2}[f\"k{1}\"] }\""), "2");
}

#[test]
fn braces_and_quotes_inside_nested_strings() {
    assert_eq!(eval_str("f\"{ \"}\" }\""), "}");
    assert_eq!(eval_str("f\"{ \"{{\" }\""), "{{");
    assert_eq!(eval_str("f\"{ {\"}\": 9}[\"}\"] }\""), "9");
    // Escaped quotes (and a brace) inside a nested string literal.
    assert_eq!(eval_str("f\"{ \"a\\\"}b\" }\""), "a\"}b");
    assert_eq!(eval_str("f'{'a\\'b'}'"), "a'b");
}

#[test]
fn whitespace_and_comments_in_interpolation() {
    assert_eq!(eval_str("f\"{   1   +   2   }\""), "3");
    assert_eq!(eval_str("f\"{ 1 /* plus */ + 2 }\""), "3");
    // A brace inside a block comment does not close the interpolation.
    assert_eq!(eval_str("f\"{ 1 /* } */ + 2 }\""), "3");
    // An escaped backslash in literal text does not escape the following '{'.
    assert_eq!(eval_str("x = 7\nf\"\\\\{x}\""), "\\7");
}

#[test]
fn operators_inside_interpolation() {
    assert_eq!(eval_str("f\"{ 1 in [1, 2] }\""), "true");
    assert_eq!(eval_str("f\"{ not false }\""), "true");
    assert_eq!(eval_str("f\"{ 2 ** 3 }\""), "8");
    assert_eq!(eval_str("f\"{ \"a\" + \"b\" }\""), "ab");
}

#[test]
fn closure_capture() {
    assert_eq!(
        eval_str("function make(n) { return () => f\"n={n}\" }\nmake(9)()"),
        "n=9"
    );
}

// ---- evaluation: order, exactly once, error propagation ----------------

#[test]
fn evaluation_left_to_right_exactly_once() {
    let src = "log = []\n\
        function mark(x) { log.append(x) return x }\n\
        s = f\"{mark(1)}-{f\"{mark(2)}\"}-{mark(3)}\"\n\
        result = [s, log]\n\
        result";
    let v = run_value(src);
    assert_eq!(v.repr(), "[\"1-2-3\", [1, 2, 3]]");
}

#[test]
fn errors_from_expressions_propagate() {
    let err = run("f\"{ 1 / 0 }\"").unwrap_err();
    assert!(err.contains("division by zero"), "{err}");
    let err = run("f\"{ zzz_undefined }\"").unwrap_err();
    assert!(err.contains("undefined variable 'zzz_undefined'"), "{err}");
}

// ---- lexing: f identifier vs formatted string ---------------------------

#[test]
fn f_is_an_ordinary_identifier_elsewhere() {
    // Bare identifier token.
    let toks = lex("f").unwrap();
    assert!(matches!(toks[0].kind, TokenKind::Ident(ref n) if n == "f"), "{:?}", toks[0].kind);
    // f immediately followed by a quote is a formatted string token.
    let toks = lex("f\"x\"").unwrap();
    assert!(matches!(toks[0].kind, TokenKind::FStr(_)), "{:?}", toks[0].kind);
    // Longer identifiers starting with f are identifiers.
    let toks = lex("fx").unwrap();
    assert!(matches!(toks[0].kind, TokenKind::Ident(ref n) if n == "fx"));
    let toks = lex("f2").unwrap();
    assert!(matches!(toks[0].kind, TokenKind::Ident(ref n) if n == "f2"));
}

#[test]
fn f_identifier_still_works_at_runtime() {
    assert_eq!(eval_str("f = 41\nf\"{f}\""), "41");
    match run_value("f = 41\nf + 1") {
        Value::Number(n) => assert_eq!(n, levitas_core::Number::Int(42)),
        other => panic!("expected 42, got {}", other.repr()),
    }
    // f as a function name, called with a string argument.
    assert_eq!(
        eval_str("function f(s) { return s + \"!\" }\nf(\"hi\")"),
        "hi!"
    );
    assert_eq!(eval_str("f2 = 3\nf\"{f2}\""), "3");
}

#[test]
fn plain_strings_never_interpolate() {
    assert_eq!(eval_str("\"{not interp} } {\""), "{not interp} } {");
    assert_eq!(eval_str("\"{{x}}\""), "{{x}}");
    assert_eq!(eval_str("'a}b'"), "a}b");
}

// ---- lex errors: exact messages -----------------------------------------

#[test]
fn lex_eof_in_literal() {
    let e = lex_error("x = f\"abc");
    assert_eq!(e.msg, "unterminated formatted string");
    assert!(e.is_eof);
    assert_eq!((e.line, e.col), (1, 10));
}

#[test]
fn lex_eof_after_trailing_backslash() {
    let e = lex_error("x = f\"abc\\");
    assert_eq!(e.msg, "unterminated formatted string");
    assert!(e.is_eof);
    assert_eq!((e.line, e.col), (1, 11));
}

#[test]
fn lex_newline_in_literal() {
    let e = lex_error("x = f\"abc\ndef\"\n");
    assert_eq!(e.msg, "unterminated formatted string (newline in formatted string)");
    assert!(!e.is_eof);
    // Matches the plain-string convention: position after the newline.
    assert_eq!((e.line, e.col), (2, 1));
}

#[test]
fn lex_newline_in_interpolation() {
    let e = lex_error("x = f\"{1 +\n2}\"\n");
    assert_eq!(e.msg, "unterminated formatted string (newline in formatted string)");
    assert!(!e.is_eof);
}

#[test]
fn lex_unknown_escapes() {
    let e = lex_error("x = f\"a\\qb\"");
    assert_eq!(e.msg, "unknown escape sequence '\\q'");
    assert!(!e.is_eof);
    // \xNN is not supported in formatted strings.
    let e = lex_error("x = f\"\\x41\"");
    assert_eq!(e.msg, "unknown escape sequence '\\x'");
    assert!(!e.is_eof);
    // \u is not supported either.
    let e = lex_error("x = f\"\\u1234\"");
    assert_eq!(e.msg, "unknown escape sequence '\\u'");
    assert!(!e.is_eof);
}

#[test]
fn plain_string_lex_errors_unchanged() {
    let e = lex_error("\"abc");
    assert_eq!(e.msg, "unterminated string");
    assert!(e.is_eof);
    let e = lex_error("\"abc\ndef\"");
    assert_eq!(e.msg, "unterminated string (newline in string)");
    assert!(!e.is_eof);
    assert_eq!((e.line, e.col), (2, 1));
}

// ---- parse errors: exact messages and positions --------------------------

#[test]
fn parse_unmatched_closing_brace() {
    let e = parse_error("x = f\"a}b\"");
    assert_eq!(e.msg, "unmatched '}' in formatted string (use '}}' for a literal brace)");
    assert_eq!((e.line, e.col), (1, 8));
    assert!(!e.is_eof);
    let e = parse_error("x = f\"}\"");
    assert_eq!(e.msg, "unmatched '}' in formatted string (use '}}' for a literal brace)");
    assert_eq!((e.line, e.col), (1, 7));
}

#[test]
fn parse_empty_interpolation() {
    let e = parse_error("x = f\"{}\"");
    assert_eq!(e.msg, "empty interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 7)); // at the '{'
    assert!(!e.is_eof);
    let e = parse_error("x = f\"{   }\"");
    assert_eq!(e.msg, "empty interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 7));
    // A comment alone is still empty.
    let e = parse_error("x = f\"{ /* hi */ }\"");
    assert_eq!(e.msg, "empty interpolation in formatted string");
    // Correct line on a later line.
    let e = parse_error("a = 1\nx = f\"{}\"");
    assert_eq!(e.msg, "empty interpolation in formatted string");
    assert_eq!((e.line, e.col), (2, 7));
}

#[test]
fn parse_unterminated_interpolation_at_closing_quote() {
    let e = parse_error("x = f\"{1 + 2\"");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 7)); // at the '{'
    assert!(!e.is_eof);
    // Second interpolation on the same line: position of its '{'.
    let e = parse_error("x = f\"a {1} b {2\"");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 15));
}

#[test]
fn parse_unterminated_interpolation_at_eof() {
    let e = parse_error("x = f\"{1 + 2");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 7));
    // D1: EOF inside the interpolation is an EOF error (SPEC §2.8/§11.3),
    // which is also the REPL continuation predicate.
    assert!(e.is_eof);
}

#[test]
fn parse_unterminated_nested_interpolation() {
    // The inner formatted string's interpolation is unterminated; the error
    // is reported at the inner '{' (column 10).
    let e = parse_error("x = f\"{f\"{1\"}\"");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 10));
    assert!(!e.is_eof); // reached via the closing quote, not EOF
}

#[test]
fn parse_incomplete_and_extra_interpolation_expressions() {
    let e = parse_error("x = f\"{1 + }\"");
    assert_eq!(e.msg, "expected expression, found end of input");
    assert_eq!((e.line, e.col), (1, 12)); // at the closing '}'
    let e = parse_error("x = f\"{1 2}\"");
    assert_eq!(e.msg, "expected end of input, found number '2'");
    assert_eq!((e.line, e.col), (1, 10));
}
#[test]
fn parse_adjacent_same_quote_strings_is_expression_error() {
    // D3: adjacent same-quote strings inside an interpolation are an inner
    // string literal followed by junk, not the outer closing quote.
    let e = parse_error("x = f\"{ \"a\" \"b\" }\"");
    assert_eq!(e.msg, "expected end of input, found string");
    assert_eq!((e.line, e.col), (1, 13));
    assert!(!e.is_eof);
    // The different-quote equivalent reports the identical error.
    let e = parse_error("x = f\"{ 'a' 'b' }\"");
    assert_eq!(e.msg, "expected end of input, found string");
    assert_eq!((e.line, e.col), (1, 13));
    assert!(!e.is_eof);
}

#[test]
fn lex_nested_plain_string_newline_reports_formatted() {
    // D2: a raw newline inside a plain string nested in an interpolation is
    // a newline in the formatted string.
    let e = lex_error("x = f\"{ \"abc\ndef\" }\"");
    assert_eq!(e.msg, "unterminated formatted string (newline in formatted string)");
    assert!(!e.is_eof);
    assert_eq!((e.line, e.col), (2, 1));
    // Same through a nested formatted string's interpolation.
    let e = lex_error("x = f\"{f\"{ \"abc\ndef\" }\"}\"");
    assert_eq!(e.msg, "unterminated formatted string (newline in formatted string)");
    assert!(!e.is_eof);
    assert_eq!((e.line, e.col), (2, 1));
}

#[test]
fn lex_nested_plain_string_eof_reports_formatted() {
    // D2: EOF inside a plain string nested in an interpolation is EOF in
    // the formatted string.
    let e = lex_error("x = f\"{ \"abc");
    assert_eq!(e.msg, "unterminated formatted string");
    assert!(e.is_eof);
    assert_eq!((e.line, e.col), (1, 13));
    // Trailing backslash at EOF inside the nested string.
    let e = lex_error("x = f\"{ \"abc\\");
    assert_eq!(e.msg, "unterminated formatted string");
    assert!(e.is_eof);
}

#[test]
fn parse_nested_unterminated_interpolation_at_eof_reports_innermost() {
    // D4: at EOF the innermost unterminated interpolation is reported,
    // matching the nested closing-quote case (both at the inner '{').
    let e = parse_error("x = f\"{f\"{1");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 10));
    assert!(e.is_eof);
    // Three levels deep: innermost '{' at column 13.
    let e = parse_error("x = f\"{f\"{f\"{1");
    assert_eq!(e.msg, "unterminated interpolation in formatted string");
    assert_eq!((e.line, e.col), (1, 13));
    assert!(e.is_eof);
}

#[test]
fn elif_and_nonassociative_comparisons_inside_interpolation() {
    // Upstream dev features work inside interpolations (merged in).
    assert_eq!(
        eval_str("f\"{ if false { 1 } elif true { 2 } else { 3 } }\""),
        "2"
    );
    let e = parse_error("x = f\"{1 < 2 < 3}\"");
    assert_eq!(e.msg, "comparison operators cannot be chained; use parentheses to group comparisons");
}
