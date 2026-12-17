use levitas_core::{RuntimeError, Value};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;

fn run_source(source: &str) -> Result<Option<Value>, RuntimeError> {
    let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
    let mut interp = Interpreter::new();
    interp.run_repl(&stmts)
}

fn value_of(source: &str) -> Value {
    match run_source(source) {
        Ok(Some(v)) => v,
        Ok(None) => panic!("no trailing value for source {:?}", source),
        Err(e) => panic!("run failed for source {:?}: {}", source, e.msg()),
    }
}

fn repr_of(source: &str) -> String {
    value_of(source).repr()
}

fn display_of(source: &str) -> String {
    format!("{}", value_of(source))
}

fn err_of(source: &str) -> String {
    match run_source(source) {
        Ok(v) => panic!("expected error for source {:?}, got {:?}", source, v),
        Err(e) => e.into_parts().1,
    }
}

fn assert_err(source: &str, expected: &str) {
    let msg = err_of(source);
    assert!(msg.contains(expected), "expected {:?} in {:?} for source {:?}", expected, msg, source);
}

#[test]
fn bytes_type_truthy_display_repr_and_string() {
    assert_eq!(repr_of(r#"type(b"hi")"#), "\"bytes\"");
    assert_eq!(repr_of(r#"type(b"hi"[0])"#), "\"number\"");
    assert_eq!(repr_of(r#"boolean(b"")"#), "true");
    assert_eq!(repr_of(r#"boolean(b"hi")"#), "true");
    assert_eq!(repr_of("r = if b\"\" { 1 } else { 2 }\nr"), "1");
    assert_eq!(display_of(r#"b"hi""#), "b\"hi\"");
    assert_eq!(display_of(r#"b"""#), "b\"\"");
    assert_eq!(display_of(r#"b"\x00\xff""#), "b\"\\x00\\xff\"");
    assert_eq!(display_of(r#"b"\n\r\t""#), "b\"\\n\\r\\t\"");
    assert_eq!(display_of(r#"b"\\""#), "b\"\\\\\"");
    assert_eq!(display_of(r#"b"\"""#), "b\"\\\"\"");
    assert_eq!(display_of(r#"b"\x1b\x7f\x80""#), "b\"\\x1b\\x7f\\x80\"");
    assert_eq!(display_of(r"b'\''"), "b\"'\"");
    assert_eq!(display_of(r#"b" ~!""#), "b\" ~!\"");
    // repr inside containers is identical to display
    assert_eq!(repr_of(r#"[b"a", b"\xff"]"#), "[b\"a\", b\"\\xff\"]");
    assert_eq!(repr_of(r#"{b"k": 1}"#), "{b\"k\": 1}");
    // string(b) returns display text (print uses the same Display form)
    assert_eq!(value_of(r#"string(b"hi")"#), Value::str("b\"hi\""));
    assert_eq!(value_of(r#"string(b"\xff")"#), Value::str("b\"\\xff\""));
    assert_eq!(repr_of(r#"length(string(b"\""))"#), "5");
    assert_eq!(repr_of(r#"length(string(b"\n"))"#), "5");
}

#[test]
fn bytes_equality_ordering_min_max_and_map_keys() {
    assert_eq!(repr_of(r#"b"a" == b"a""#), "true");
    assert_eq!(repr_of(r#"b"a" == b"b""#), "false");
    assert_eq!(repr_of(r#"b"a" != b"b""#), "true");
    assert_eq!(repr_of(r#"b"a" == "a""#), "false");
    assert_eq!(repr_of(r#"b"a" != "a""#), "true");
    assert_eq!(repr_of(r#"b"a" == [97]"#), "false");
    assert_eq!(repr_of(r#"b"a" == 97"#), "false");
    assert_eq!(repr_of(r#"[b"a"] == [b"a"]"#), "true");
    assert_eq!(repr_of(r#"[b"a"] == ["a"]"#), "false");
    assert_eq!(repr_of(r#"{b"a": 1} == {b"a": 1}"#), "true");
    assert_eq!(repr_of(r#"b"a" < b"b""#), "true");
    assert_eq!(repr_of(r#"b"ab" < b"b""#), "true");
    assert_eq!(repr_of(r#"b"aa" < b"ab""#), "true");
    assert_eq!(repr_of(r#"b"" < b"\x00""#), "true");
    assert_eq!(repr_of(r#"b"\x00\xff" > b"\xff""#), "false");
    assert_eq!(repr_of(r#"b"\xff" > b"\x00\xff""#), "true");
    assert_eq!(repr_of(r#"b"b" >= b"a""#), "true");
    assert_eq!(repr_of(r#"b"b" <= b"b""#), "true");
    assert_eq!(repr_of(r#"b"b" > b"b""#), "false");
    assert_eq!(repr_of(r#"min(b"b", b"a")"#), "b\"a\"");
    assert_eq!(repr_of(r#"max(b"b", b"a", b"c")"#), "b\"c\"");
    assert_eq!(repr_of("m = {b\"k\": 1}\nm[b\"k\"]"), "1");
    assert_eq!(repr_of("m = {b\"k\": 1}\nm[b\"k\"] = 2\nm[b\"k\"]"), "2");
    assert_eq!(repr_of("m = {}\nm[b\"k\"] = 7\nm"), "{b\"k\": 7}");
    assert_eq!(repr_of("m = {b\"k\": 1}\nb\"k\" in m"), "true");
    assert_err("m = {b\"k\": 1}\nm[b\"x\"]", "key not found: b\"x\"");
    assert_err(r#"b"a" < "a""#, "cannot compare bytes and string");
    assert_err(r#""a" < b"a""#, "cannot compare string and bytes");
    assert_err(r#"b"a" < 1"#, "cannot compare bytes and number");
    assert_err(r#"min(b"a", 1)"#, "cannot compare number and bytes");
}

#[test]
fn bytes_builtin_conversions_and_errors() {
    assert_eq!(repr_of(r#"bytes("hi")"#), "b\"hi\"");
    assert_eq!(repr_of(r#"bytes("hello").hex()"#), "\"68656c6c6f\"");
    assert_eq!(repr_of("bytes(\"héllo\").hex()"), "\"68c3a96c6c6f\"");
    assert_eq!(repr_of(r#"bytes([104, 105])"#), "b\"hi\"");
    assert_eq!(repr_of(r#"bytes([0, 255])"#), "b\"\\x00\\xff\"");
    assert_eq!(repr_of(r#"bytes([104.0])"#), "b\"h\"");
    assert_eq!(repr_of(r#"bytes([])"#), "b\"\"");
    assert_eq!(repr_of(r#"bytes(b"xy")"#), "b\"xy\"");
    assert_eq!(repr_of(r#"type(bytes("x"))"#), "\"bytes\"");
    // bytes(bytes) shares the handle (COW): mutating the copy leaves the source
    assert_eq!(repr_of("a = b\"hi\"\nc = bytes(a)\nc.append(33)\nresult = [a, c]\nresult"), "[b\"hi\", b\"hi!\"]");

    assert_err("bytes(5)", "cannot convert number to bytes");
    assert_err("bytes(1.5)", "cannot convert number to bytes");
    assert_err("bytes(0)", "cannot convert number to bytes");
    assert_err("bytes(none)", "cannot convert none to bytes");
    assert_err("bytes(true)", "cannot convert bool to bytes");
    assert_err("bytes({})", "cannot convert map to bytes");
    assert_err(r#"bytes(print)"#, "cannot convert function to bytes");
    assert_err("bytes([256])", "byte value must be in 0..255");
    assert_err("bytes([-1])", "byte value must be in 0..255");
    assert_err("bytes([0, 300])", "byte value must be in 0..255");
    assert_err("bytes([1.5])", "byte must be an integer");
    assert_err(r#"bytes(["x"])"#, "byte must be a number, got string");
    assert_err("bytes([true])", "byte must be a number, got bool");
    assert_err("bytes([none])", "byte must be a number, got none");
    assert_err("bytes([b\"a\"])", "byte must be a number, got bytes");
    assert_err("bytes()", "bytes() expects 1 argument(s), got 0");
    assert_err("bytes(1, 2)", "bytes() expects 1 argument(s), got 2");
}

#[test]
fn bytes_indexing_and_get() {
    assert_eq!(repr_of(r#"b"abc"[0]"#), "97");
    assert_eq!(repr_of(r#"b"abc"[2]"#), "99");
    assert_eq!(repr_of(r#"b"abc"[-1]"#), "99");
    assert_eq!(repr_of(r#"b"abc"[-3]"#), "97");
    assert_eq!(repr_of(r#"b"\xff"[0]"#), "255");
    assert_eq!(repr_of(r#"b"\x00"[0]"#), "0");
    assert_eq!(repr_of(r#"b"abc".get(1)"#), "98");
    assert_eq!(repr_of(r#"b"abc".get(-2)"#), "98");
    assert_eq!(repr_of(r#"b"abc"[1.0]"#), "98");

    assert_err(r#"b"abc"[3]"#, "index out of bounds: 3 (length 3)");
    assert_err(r#"b"abc"[-4]"#, "index out of bounds: -4 (length 3)");
    assert_err(r#"b""[0]"#, "index out of bounds: 0 (length 0)");
    assert_err(r#"b"abc".get(99)"#, "index out of bounds: 99 (length 3)");
    assert_err(r#"b"abc".get(-99)"#, "index out of bounds: -99 (length 3)");
    assert_err(r#"b"abc"[1.5]"#, "index must be an integer");
    assert_err(r#"b"abc"["0"]"#, "index must be a number, got string");
    assert_err(r#"b"abc"[true]"#, "index must be a number, got bool");
    assert_err(r#"b"abc".get()"#, "get() expects 1 argument(s), got 0");
    assert_err(r#"b"abc".get(0, 1)"#, "get() expects 1 argument(s), got 2");
    assert_err(r#"b"abc".get(1.5)"#, "index must be an integer");
}

#[test]
fn bytes_length_builtin_and_method() {
    assert_eq!(repr_of(r#"length(b"hello")"#), "5");
    assert_eq!(repr_of(r#"length(b"")"#), "0");
    assert_eq!(repr_of(r#"b"hello".length()"#), "5");
    assert_eq!(repr_of(r#"b"".length()"#), "0");
    assert_err(r#"b"hi".length(1)"#, "length() expects 0 argument(s), got 1");
}

#[test]
fn bytes_slicing() {
    assert_eq!(repr_of(r#"b"abcdef"[1:4]"#), "b\"bcd\"");
    assert_eq!(repr_of(r#"b"abcdef"[:2]"#), "b\"ab\"");
    assert_eq!(repr_of(r#"b"abcdef"[2:]"#), "b\"cdef\"");
    assert_eq!(repr_of(r#"b"abcdef"[::2]"#), "b\"ace\"");
    assert_eq!(repr_of(r#"b"abcdef"[::-1]"#), "b\"fedcba\"");
    assert_eq!(repr_of(r#"b"abcdef"[-2:]"#), "b\"ef\"");
    assert_eq!(repr_of(r#"b"abcdef"[:-2]"#), "b\"abcd\"");
    assert_eq!(repr_of(r#"b"abcdef"[4:1:-1]"#), "b\"edc\"");
    assert_eq!(repr_of(r#"b"abcdef"[-2::-1]"#), "b\"edcba\"");
    assert_eq!(repr_of(r#"b"abcdef"[10:20]"#), "b\"\"");
    assert_eq!(repr_of(r#"b"abcdef"[-100:100]"#), "b\"abcdef\"");
    assert_eq!(repr_of(r#"b"abcdef"[3:3]"#), "b\"\"");
    assert_eq!(repr_of(r#"b""[::-1]"#), "b\"\"");
    assert_eq!(repr_of(r#"type(b"ab"[0:1])"#), "\"bytes\"");
    // slicing copies: mutating the slice does not affect the source
    assert_eq!(repr_of("s = b\"abcd\"\nt = s[0:2]\nt[0] = 88\nresult = [s, t]\nresult"), "[b\"abcd\", b\"Xb\"]");
    assert_eq!(repr_of("s = b\"abcd\"\nt = s[0:2]\nt.append(88)\nresult = [s, t]\nresult"), "[b\"abcd\", b\"abX\"]");

    assert_err(r#"b"abc"[::0]"#, "slice step cannot be zero");
    assert_err(r#"b"abc"[1.5:2]"#, "slice index must be an integer");
    assert_err(r#"b"abc"["x":2]"#, "slice index must be a number, got string");
    assert_err(r#"b"abc"[::"x"]"#, "slice step must be a number, got string");
    assert_err(r#"b"abc"[::1.5]"#, "slice step must be an integer");
}

#[test]
fn bytes_slice_huge_step_does_not_overflow() {
    // Extreme steps must terminate the slice loop safely, matching list/string slicing.
    assert_eq!(repr_of("b\"abc\"[1::9223372036854775807]"), "b\"b\"");
    assert_eq!(repr_of("b\"abc\"[1::(-9223372036854775807 - 1)]"), "b\"b\"");
    assert_eq!(repr_of("b\"abc\"[::9223372036854775807]"), "b\"a\"");
}

#[test]
fn bytes_iteration_enumerate_and_snapshot() {
    assert_eq!(repr_of("total = 0\nfor v in b\"\\x01\\x02\\x03\" { total = total + v }\ntotal"), "6");
    assert_eq!(repr_of(r#"enumerate(b"ab")"#), "[[0, 97], [1, 98]]");
    assert_eq!(repr_of(r#"enumerate(b"")"#), "[]");
    assert_eq!(repr_of(r#"enumerate(b"\xff")"#), "[[0, 255]]");
    // snapshot: appending inside the loop does not extend the iteration
    assert_eq!(repr_of("b = b\"ab\"\ncount = 0\nfor v in b { count = count + 1\nb.append(65) }\ncount"), "2");
    assert_eq!(repr_of("b = b\"ab\"\nfor v in b { b.append(65) }\nb"), "b\"abAA\"");
    assert_err("enumerate(5)", "enumerate() expects a list, string, map or bytes, got number");
    assert_err("enumerate()", "enumerate() expects 1 argument(s), got 0");
}

#[test]
fn bytes_membership_contains_and_find() {
    assert_eq!(repr_of(r#"97 in b"abc""#), "true");
    assert_eq!(repr_of(r#"122 in b"abc""#), "false");
    assert_eq!(repr_of(r#"0 in b"\x00""#), "true");
    assert_eq!(repr_of(r#"255 in b"\xff""#), "true");
    assert_eq!(repr_of(r#"b"bc" in b"abc""#), "true");
    assert_eq!(repr_of(r#"b"xyz" in b"abc""#), "false");
    assert_eq!(repr_of(r#"b"" in b"abc""#), "true");
    assert_eq!(repr_of(r#"b"" in b"""#), "true");
    assert_eq!(repr_of(r#"b"abcd" in b"abc""#), "false");

    assert_eq!(repr_of(r#"b"abc".contains(98)"#), "true");
    assert_eq!(repr_of(r#"b"abc".contains(122)"#), "false");
    assert_eq!(repr_of(r#"b"abc".contains(b"bc")"#), "true");
    assert_eq!(repr_of(r#"b"abc".contains(b"")"#), "true");
    assert_eq!(repr_of(r#"b"".contains(b"")"#), "true");
    assert_eq!(repr_of(r#"b"".contains(0)"#), "false");

    assert_eq!(repr_of(r#"b"abc".find(98)"#), "1");
    assert_eq!(repr_of(r#"b"abc".find(b"c")"#), "2");
    assert_eq!(repr_of(r#"b"abc".find(b"bc")"#), "1");
    assert_eq!(repr_of(r#"b"abc".find(b"")"#), "0");
    assert_eq!(repr_of(r#"b"".find(b"")"#), "0");
    assert_eq!(repr_of(r#"b"abc".find(122)"#), "-1");
    assert_eq!(repr_of(r#"b"abc".find(b"xyz")"#), "-1");
    assert_eq!(repr_of(r#"b"aa".find(b"aaa")"#), "-1");
    assert_eq!(repr_of(r#"b"aaaa".find(b"aa")"#), "0");
    assert_eq!(repr_of(r#"b"abcabc".find(b"bc")"#), "1");

    assert_err(r#""a" in b"abc""#, "left side of 'in' for bytes must be a byte integer or bytes, got string");
    assert_err(r#"[97] in b"abc""#, "left side of 'in' for bytes must be a byte integer or bytes, got list");
    assert_err(r#"none in b"abc""#, "left side of 'in' for bytes must be a byte integer or bytes, got none");
    assert_err(r#"true in b"abc""#, "left side of 'in' for bytes must be a byte integer or bytes, got bool");
    assert_err(r#"256 in b"abc""#, "byte value must be in 0..255");
    assert_err(r#"-1 in b"abc""#, "byte value must be in 0..255");
    assert_err(r#"1.5 in b"abc""#, "byte must be an integer");
    assert_err(r#"b"abc".contains("x")"#, "contains() argument must be a byte integer or bytes, got string");
    assert_err(r#"b"abc".contains([98])"#, "contains() argument must be a byte integer or bytes, got list");
    assert_err(r#"b"abc".contains(256)"#, "byte value must be in 0..255");
    assert_err(r#"b"abc".contains(1.5)"#, "byte must be an integer");
    assert_err(r#"b"abc".find("x")"#, "find() argument must be a byte integer or bytes, got string");
    assert_err(r#"b"abc".find(none)"#, "find() argument must be a byte integer or bytes, got none");
    assert_err(r#"b"abc".find(300)"#, "byte value must be in 0..255");
    assert_err(r#"b"abc".contains()"#, "contains() expects 1 argument(s), got 0");
    assert_err(r#"b"abc".find(1, 2)"#, "find() expects 1 argument(s), got 2");
    assert_err("1 in 5", "right side of 'in' must be a list, map, string or bytes, got number");
}

#[test]
fn bytes_concat_and_repeat_operators() {
    assert_eq!(repr_of(r#"b"ab" + b"cd""#), "b\"abcd\"");
    assert_eq!(repr_of(r#"b"ab" + b"""#), "b\"ab\"");
    assert_eq!(repr_of("a = b\"ab\"\nc = a + b\"cd\"\nresult = [a, c]\nresult"), "[b\"ab\", b\"abcd\"]");
    assert_eq!(repr_of(r#"b"ab" * 3"#), "b\"ababab\"");
    assert_eq!(repr_of(r#"3 * b"ab""#), "b\"ababab\"");
    assert_eq!(repr_of(r#"b"ab" * 1"#), "b\"ab\"");
    assert_eq!(repr_of(r#"b"ab" * 0"#), "b\"\"");
    assert_eq!(repr_of(r#"b"ab" * -2"#), "b\"\"");
    assert_eq!(repr_of(r#"-1 * b"ab""#), "b\"\"");
    assert_eq!(repr_of(r#"b"ab" * 2.0"#), "b\"abab\"");
    assert_eq!(repr_of(r#"b"" * 5"#), "b\"\"");

    assert_err(r#"b"a" + "b""#, "cannot add bytes and string");
    assert_err(r#""b" + b"a""#, "cannot add string and bytes");
    assert_err(r#"b"a" + [97]"#, "cannot add bytes and list");
    assert_err(r#"[97] + b"a""#, "cannot add list and bytes");
    assert_err(r#"b"a" + 1"#, "cannot add bytes and number");
    assert_err(r#"b"a" * "x""#, "cannot multiply bytes and string");
    assert_err(r#""x" * b"a""#, "cannot multiply string and bytes");
    assert_err(r#"b"a" * [1]"#, "cannot multiply bytes and list");
    assert_err(r#"b"a" * b"b""#, "cannot multiply bytes and bytes");
    assert_err(r#"b"a" * 1.5"#, "repeat count must be an integer");
    assert_err(r#"1.5 * b"a""#, "repeat count must be an integer");
    assert_err(r#"b"a" * 1000001"#, "repeat count is too large");
    assert_err(r#"1000001 * b"a""#, "repeat count is too large");
}

#[test]
fn bytes_place_assignment_and_compound() {
    assert_eq!(repr_of("b = b\"abc\"\nb[0] = 65\nb"), "b\"Abc\"");
    assert_eq!(repr_of("b = b\"abc\"\nb[-1] = 90\nb"), "b\"abZ\"");
    assert_eq!(repr_of("b = b\"abc\"\nb[0] += 1\nb"), "b\"bbc\"");
    assert_eq!(repr_of("b = b\"abc\"\nb[0] -= 1\nb"), "b\"`bc\"");
    assert_eq!(repr_of("b = b\"a\\x02\"\nb[1] *= 2\nb"), "b\"a\\x04\"");
    assert_eq!(repr_of("b = b\"abc\"\nb[1] = 66\nb"), "b\"aBc\"");
    // RHS is evaluated before index sub-expressions (SPEC 6.5): log is [65, 1]
    let order_src = "log = []\nfunction note(x) { log.append(x)\nreturn x }\nb = b\"abc\"\nb[note(1)] = note(65)\n";
    assert_eq!(repr_of(&format!("{}log", order_src)), "[65, 1]");
    assert_eq!(repr_of(&format!("{}b", order_src)), "b\"aAc\"");

    assert_err("b = b\"hi\"\nb[0] = 256", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb[0] = -1", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb[0] = 1.5", "byte must be an integer");
    assert_err("b = b\"hi\"\nb[0] = \"x\"", "byte must be a number, got string");
    assert_err("b = b\"hi\"\nb[0] = true", "byte must be a number, got bool");
    assert_err("b = b\"hi\"\nb[0] = [1]", "byte must be a number, got list");
    assert_err("b = b\"hi\"\nb[5] = 65", "index out of bounds: 5 (length 2)");
    assert_err("b = b\"hi\"\nb[-3] = 65", "index out of bounds: -3 (length 2)");
    assert_err("b = b\"hi\"\nb[9] = 999", "index out of bounds: 9 (length 2)");
    assert_err("b = b\"hi\"\nb[0] += 200", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb[0] -= 200", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb[0][0] = 1", "cannot mutate through a bytes index (bytes elements are numbers)");
    assert_err("a = [b\"hi\"]\na[0][0][0] = 1", "cannot mutate through a bytes index (bytes elements are numbers)");
}

#[test]
fn bytes_cow_isolation_root_nested_and_copy() {
    assert_eq!(repr_of("a = b\"hi\"\nc = a\nc[0] = 72\nresult = [a, c]\nresult"), "[b\"hi\", b\"Hi\"]");
    assert_eq!(repr_of("a = b\"hi\"\nc = a\nc.append(33)\nresult = [a, c]\nresult"), "[b\"hi\", b\"hi!\"]");
    assert_eq!(repr_of("a = [b\"hi\"]\na2 = a\na[0][0] = 72\nresult = [a, a2]\nresult"), "[[b\"Hi\"], [b\"hi\"]]");
    assert_eq!(repr_of("a = [b\"hi\"]\na2 = a\na[0].append(33)\nresult = [a, a2]\nresult"), "[[b\"hi!\"], [b\"hi\"]]");
    assert_eq!(repr_of("m = {\"k\": b\"hi\"}\nm2 = m\nm[\"k\"].append(33)\nresult = [m, m2]\nresult"), "[{\"k\": b\"hi!\"}, {\"k\": b\"hi\"}]");
    assert_eq!(repr_of("m = {\"k\": b\"hi\"}\nm2 = m\nm[\"k\"][0] = 72\nresult = [m, m2]\nresult"), "[{\"k\": b\"Hi\"}, {\"k\": b\"hi\"}]");
    assert_eq!(repr_of("a = b\"hi\"\nc = a.copy()\nc.append(33)\nresult = [a, c]\nresult"), "[b\"hi\", b\"hi!\"]");
    assert_eq!(repr_of(r#"b"hi".copy()"#), "b\"hi\"");
    assert_err(r#"b"hi".copy(1)"#, "copy() expects 0 argument(s), got 1");
    // passing to a function copies the handle; mutation inside stays local
    assert_eq!(
        repr_of("function add(bs) { bs.append(33)\nreturn bs }\na = b\"hi\"\nr = add(a)\nresult = [a, r]\nresult"),
        "[b\"hi\", b\"hi!\"]"
    );
    assert_eq!(repr_of("function first(bs) { return bs[0] }\nfirst(b\"\\x07\")"), "7");
}

#[test]
fn bytes_mutating_methods() {
    assert_eq!(repr_of("b = b\"hi\"\nb.append(33)\nb"), "b\"hi!\"");
    assert_eq!(repr_of("b = b\"hi\"\nb.push(33)\nb"), "b\"hi!\"");
    assert_eq!(repr_of("b = b\"hi\"\nb.extend(b\"!\")\nb"), "b\"hi!\"");
    assert_eq!(repr_of("b = b\"hi\"\nb.extend(b\"\")\nb"), "b\"hi\"");
    assert_eq!(repr_of("b = b\"abc\"\nx = b.pop()\nresult = [b, x]\nresult"), "[b\"ab\", 99]");
    assert_eq!(repr_of("b = b\"abc\"\nx = b.pop(0)\nresult = [b, x]\nresult"), "[b\"bc\", 97]");
    assert_eq!(repr_of("b = b\"abc\"\nx = b.pop(-2)\nresult = [b, x]\nresult"), "[b\"ac\", 98]");
    assert_eq!(repr_of("b = b\"abc\"\nb.reverse()\nb"), "b\"cba\"");
    assert_eq!(repr_of("b = b\"abc\"\nb.clear()\nb"), "b\"\"");
    assert_eq!(repr_of("b = b\"hi\"\nb.append(65)\nb.pop()\nb.pop()\nb"), "b\"h\"");
    // mutating methods return none (except pop)
    assert_eq!(repr_of("b = b\"hi\"\nb.append(33)"), "none");
    assert_eq!(repr_of("b = b\"hi\"\nb.reverse()"), "none");

    assert_err("b = b\"hi\"\nb.append()", "append() expects 1 argument(s), got 0");
    assert_err("b = b\"hi\"\nb.append(1, 2)", "append() expects 1 argument(s), got 2");
    assert_err("b = b\"hi\"\nb.push()", "push() expects 1 argument(s), got 0");
    assert_err("b = b\"hi\"\nb.append(256)", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb.append(-1)", "byte value must be in 0..255");
    assert_err("b = b\"hi\"\nb.append(1.5)", "byte must be an integer");
    assert_err("b = b\"hi\"\nb.append(\"x\")", "byte must be a number, got string");
    assert_err("b = b\"hi\"\nb.push(true)", "byte must be a number, got bool");
    assert_err("b = b\"hi\"\nb.extend(\"x\")", "extend() expects bytes, got string");
    assert_err("b = b\"hi\"\nb.extend([104])", "extend() expects bytes, got list");
    assert_err("b = b\"hi\"\nb.extend(5)", "extend() expects bytes, got number");
    assert_err("b = b\"hi\"\nb.extend()", "extend() expects 1 argument(s), got 0");
    assert_err("b = b\"\"\nb.pop()", "pop from empty bytes");
    assert_err("b = b\"\"\nb.pop(0)", "index out of bounds: 0 (length 0)");
    assert_err("b = b\"hi\"\nb.pop(9)", "index out of bounds: 9 (length 2)");
    assert_err("b = b\"hi\"\nb.pop(-3)", "index out of bounds: -3 (length 2)");
    assert_err("b = b\"hi\"\nb.pop(1.5)", "index must be an integer");
    assert_err("b = b\"hi\"\nb.pop(\"x\")", "index must be a number, got string");
    assert_err("b = b\"hi\"\nb.pop(1, 2)", "pop() expects 0 or 1 argument(s), got 2");
    assert_err("b = b\"hi\"\nb.clear(1)", "clear() expects 0 argument(s), got 1");
    assert_err("b = b\"hi\"\nb.reverse(1)", "reverse() expects 0 argument(s), got 1");
}

#[test]
fn bytes_readonly_methods_hex_decode_to_list() {
    assert_eq!(repr_of(r#"b"hi".hex()"#), "\"6869\"");
    assert_eq!(repr_of(r#"b"".hex()"#), "\"\"");
    assert_eq!(repr_of(r#"b"\x00\xff".hex()"#), "\"00ff\"");
    assert_eq!(repr_of(r#"b"hi".decode()"#), "\"hi\"");
    assert_eq!(repr_of(r#"b"".decode()"#), "\"\"");
    assert_eq!(value_of(r#"b"\xc3\xa9".decode()"#), Value::str("é"));
    assert_eq!(repr_of(r#"b"hi".to_list()"#), "[104, 105]");
    assert_eq!(repr_of(r#"b"".to_list()"#), "[]");
    assert_eq!(repr_of(r#"b"\x00\xff".to_list()"#), "[0, 255]");
    assert_eq!(repr_of("l = b\"hi\".to_list()\nl.append(106)\nresult = [b\"hi\".to_list(), l]\nresult"), "[[104, 105], [104, 105, 106]]");

    assert_err(r#"b"\xff".decode()"#, "invalid UTF-8 at byte 0");
    assert_err(r#"b"ab\xff".decode()"#, "invalid UTF-8 at byte 2");
    assert_err(r#"b"\xc3".decode()"#, "invalid UTF-8 at byte 0");
    assert_err(r#"b"a\xc3\x28b".decode()"#, "invalid UTF-8 at byte 1");
    assert_err(r#"b"abc\xc3\xa9\xff".decode()"#, "invalid UTF-8 at byte 5");
    assert_err(r#"b"hi".hex(1)"#, "hex() expects 0 argument(s), got 1");
    assert_err(r#"b"hi".decode(1)"#, "decode() expects 0 argument(s), got 1");
    assert_err(r#"b"hi".to_list(1)"#, "to_list() expects 0 argument(s), got 1");
}

#[test]
fn bytes_unknown_method_and_attribute() {
    assert_err(r#"b"hi".foo()"#, "bytes has no method 'foo'");
    assert_err(r#"b"hi".upper()"#, "bytes has no method 'upper'");
    assert_err(r#"b"hi".split()"#, "bytes has no method 'split'");
    assert_err("b = b\"hi\"\nb.length", "bytes has no attribute 'length' (methods must be called)");
    assert_err(r#"b"hi".sort()"#, "sort() must be called on a list, got bytes");
}

#[test]
fn bytes_sort_keys() {
    assert_eq!(repr_of("l = [b\"b\", b\"a\", b\"c\"]\nl.sort()\nl"), "[b\"a\", b\"b\", b\"c\"]");
    assert_eq!(repr_of("l = [b\"ab\", b\"a\"]\nl.sort()\nl"), "[b\"a\", b\"ab\"]");
    assert_eq!(repr_of("l = [\"bb\", \"a\", \"ab\"]\nl.sort((s) => bytes(s))\nl"), "[\"a\", \"ab\", \"bb\"]");
    assert_eq!(repr_of("l = []\nl.sort()\nl"), "[]");
    assert_eq!(repr_of("l = [b\"b\", b\"a\"]\nl.sort()\nl.sort((x) => x)\nl"), "[b\"a\", b\"b\"]");
    assert_err("l = [1, b\"a\"]\nl.sort()", "sort() keys must be all numbers, all strings, or all bytes");
    assert_err("l = [b\"a\", \"a\"]\nl.sort()", "sort() keys must be all numbers, all strings, or all bytes");
    assert_err("l = [b\"a\", [1]]\nl.sort()", "sort() keys must be all numbers, all strings, or all bytes");
}

#[test]
fn bytes_temp_receiver_mutation_is_discarded_but_return_value_kept() {
    assert_eq!(repr_of("b = b\"hi\"\nx = b\"xx\".pop()\nresult = [b, x]\nresult"), "[b\"hi\", 120]");
    assert_eq!(repr_of("b = b\"hi\"\nb\"yy\".append(65)\nb"), "b\"hi\"");
    assert_eq!(repr_of("b = b\"hi\"\nbytes(\"zz\").reverse()\nb"), "b\"hi\"");
    assert_eq!(repr_of(r#"b"ab".pop()"#), "98");
}

#[test]
fn identifier_b_and_bytes_variable() {
    assert_eq!(repr_of("b = 41\nb + 1"), "42");
    assert_eq!(repr_of("b = b\"hi\"\nb[0]"), "104");
    assert_eq!(repr_of("b = 'hi'\nb"), "\"hi\"");
}
#[test]
fn bytes_errors_carry_upstream_kinds() {
    fn caught_pair(source: &str) -> Vec<String> {
        match value_of(source) {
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
    // (setup, statement, expected kind, expected message)
    let cases: Vec<(&str, &str, &str, &str)> = vec![
        ("", r#"x = b"\xff".decode()"#, "value", "invalid UTF-8 at byte 0"),
        ("", r#"x = b"hi"[5]"#, "index", "index out of bounds: 5 (length 2)"),
        ("", r#"x = b"hi"[-3]"#, "index", "index out of bounds: -3 (length 2)"),
        ("b = b\"hi\"\n", "b.append(256)", "value", "byte value must be in 0..255"),
        ("b = b\"hi\"\n", "b.append(\"x\")", "type", "byte must be a number, got string"),
        ("b = b\"hi\"\n", "b.append(1.5)", "value", "byte must be an integer"),
        ("", "x = bytes(5)", "type", "cannot convert number to bytes"),
        ("", "x = bytes([256])", "value", "byte value must be in 0..255"),
        ("b = b\"hi\"\n", "x = b.foo()", "type", "bytes has no method 'foo'"),
        ("b = b\"hi\"\n", "b.extend(\"x\")", "type", "extend() expects bytes, got string"),
        ("", r#"x = "a" in b"hi""#, "type", "left side of 'in' for bytes must be a byte integer or bytes, got string"),
        ("", r#"x = b"hi" < "a""#, "type", "cannot compare bytes and string"),
        ("b = b\"hi\"\n", "b[0][0] = 1", "immutable", "cannot mutate through a bytes index (bytes elements are numbers)"),
        ("b = b\"\"\n", "x = b.pop()", "value", "pop from empty bytes"),
        ("", r#"x = b"hi" + "a""#, "type", "cannot add bytes and string"),
        ("b = b\"hi\"\n", r#"x = b.contains("a")"#, "type", "contains() argument must be a byte integer or bytes, got string"),
        ("", r#"x = b"hi"[1.5]"#, "value", "index must be an integer"),
        ("b = b\"hi\"\n", "x = b.get()", "arity", "get() expects 1 argument(s), got 0"),
        ("b = b\"hi\"\n", "b[0] = \"x\"", "type", "byte must be a number, got string"),
    ];
    for (setup, stmt, kind, msg) in cases {
        let source = format!("{}try {{ {} }} catch e {{ result = [e.kind, e.message] }}\nresult", setup, stmt);
        assert_eq!(caught_pair(&source), vec![kind.to_string(), msg.to_string()], "case: {}", stmt);
    }
    // Uncaught bytes errors also carry the kind on the RuntimeError itself.
    let err = run_source(r#"b"\xff".decode()"#).unwrap_err();
    assert_eq!(err.kind(), "value");
    assert_eq!(err.msg(), "invalid UTF-8 at byte 0");
    let err = run_source(r#"b"hi"[9]"#).unwrap_err();
    assert_eq!(err.kind(), "index");
    assert_eq!(err.msg(), "index out of bounds: 9 (length 2)");
}
#[test]
fn bytes_keys_are_valid_alongside_nan_key_rejection() {
    // Bytes (and containers of bytes) contain no NaN, so they stay valid keys
    // even with upstream NaN-key validation on every map operation.
    assert_eq!(repr_of("m = {[b\"a\", b\"b\"]: 7}\nm[[b\"a\", b\"b\"]]"), "7");
    assert_eq!(repr_of("m = {}\nm[b\"k\"] = 1\nm[b\"k\"]"), "1");
    assert_err("{float(\"NaN\"): 1}", "cannot use NaN as a map key");
    assert_err("m = {}\nm[float(\"NaN\")]", "cannot use NaN as a map key");
    assert_err("{[b\"a\", float(\"NaN\")]: 1}", "cannot use NaN as a map key");
    assert_eq!(
        repr_of("try { m = {float(\"NaN\"): 1} } catch e { result = [e.kind, e.message] }\nresult"),
        "[\"value\", \"cannot use NaN as a map key\"]"
    );
}
#[test]
fn bytes_captured_bindings_are_read_only_for_mutation() {
    // Mutating methods, place assignment, compound assignment, and mutation
    // through a captured place all reject captured bytes bindings (#9).
    assert_err(
        "function outer() {\n  b = b\"hi\"\n  function inner() { b.append(33) }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'b' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  b = b\"hi\"\n  function inner() { return b.pop() }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'b' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  b = b\"hi\"\n  function inner() { b.reverse() }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'b' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  b = b\"hi\"\n  function inner() { b[0] = 65 }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'b' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  b = b\"hi\"\n  function inner() { b[0] += 1 }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'b' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  xs = [b\"hi\"]\n  function inner() { xs[0].append(33) }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'xs' (captured by value; use a cell)",
    );
    assert_err(
        "function outer() {\n  xs = [b\"hi\"]\n  function inner() { xs[0][0] = 65 }\n  inner()\n}\nouter()",
        "cannot mutate captured binding 'xs' (captured by value; use a cell)",
    );
    // Read-only methods and copy() on captured bytes remain allowed.
    assert_eq!(
        repr_of("function outer() {\n  b = b\"hi\"\n  function inner() { return [b.hex(), b.length(), b.get(0), b.contains(104), b.copy().length()] }\n  return inner()\n}\nouter()"),
        "[\"6869\", 2, 104, true, 2]"
    );
    assert_eq!(
        repr_of("function outer() {\n  b = b\"hi\"\n  function inner() { c = b.copy()\n  c.append(33)\n  return c }\n  return [inner(), b]\n}\nouter()"),
        "[b\"hi!\", b\"hi\"]"
    );
    // Module-global bytes remain mutable places from inside a function.
    assert_eq!(
        repr_of("g = b\"hi\"\nfunction f() { g.append(33)\nreturn g }\nr = f()\nresult = [g, r]\nresult"),
        "[b\"hi!\", b\"hi!\"]"
    );
    // Function-wide locals: reading or placing into an uninitialized bytes
    // local before its assignment is an error.
    assert_err(
        "function f() { r = b.hex()\nb = b\"hi\"\nreturn r }\nf()",
        "local variable 'b' is used before assignment",
    );
    assert_err(
        "function f() { b[0] = 65\nb = b\"hi\"\nreturn b }\nf()",
        "local variable 'b' is used before assignment",
    );
}
#[test]
fn bytes_newline_termination_and_continuations() {
    // A trailing binary operator continues the statement on the next line.
    assert_eq!(repr_of("x = b\"a\" +\n  b\"b\"\nx"), "b\"ab\"");
    assert_eq!(repr_of("x = b\"a\" +\n  b\"b\" *\n  2\nx"), "b\"abb\"");
    // A fluent method chain on the next line continues the expression.
    assert_eq!(repr_of("x = b\"hi\"\n  .hex()\nx"), "\"6869\"");
    assert_eq!(repr_of("r = b\"hi\"\n  .decode()\nr"), "\"hi\"");
    // A newline terminates a statement: a bracket on the next line is a new
    // list statement, not an index into the previous bytes value.
    assert_eq!(repr_of("x = b\"hi\"\n[0]\nx"), "b\"hi\"");
    // Multi-line containers / index / slice expressions with bytes.
    assert_eq!(repr_of("lst = [\n  b\"a\",\n  b\"b\",\n]\nlst"), "[b\"a\", b\"b\"]");
    assert_eq!(repr_of("b\"abcdef\"[\n  1:\n  4\n]"), "b\"bcd\"");
    assert_eq!(repr_of("b\"abc\"[\n  -1\n]"), "99");
}