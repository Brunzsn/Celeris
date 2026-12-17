#![forbid(unsafe_code)]

//! Integration tests for the bundled std.json native module (SPEC 10.5),
//! run as Levitas source through the interpreter with bundled modules
//! enabled (the CLI does the same; see the CLI end-to-end tests).

use levitas_core::{
    Arity, HostContext, HostError, HostType, NativeModule, NativeResult, Value,
};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-std-json-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp project");
        TempProject { dir }
    }
    fn write(&self, rel: &str, contents: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, contents).expect("write file");
    }
    fn entry(&self) -> PathBuf {
        self.dir.join("main.lv")
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

/// Interpreter with all bundled modules enabled, rooted at a temp project.
fn interp(name: &str) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("register bundled modules");
    interp.set_project_root(project.dir.clone());
    (project, interp)
}

fn run(name: &str, src: &str) -> Value {
    let (_p, mut interp) = interp(name);
    interp.run_repl(&parse(src)).expect("script should run");
    interp
        .run_repl(&parse("result"))
        .expect("eval result")
        .expect("expected result value")
}

fn run_err(name: &str, src: &str) -> levitas_core::RuntimeError {
    let (_p, mut interp) = interp(name);
    interp
        .run_repl(&parse(src))
        .expect_err("script should fail")
}

fn catch_repr(name: &str, setup: &str, stmt: &str) -> String {
    let src = format!(
        "{}try {{ {} }} catch e {{ result = [e.kind, e.message] }}\nresult",
        setup, stmt
    );
    run(name, &src).repr()
}

#[test]
fn both_import_forms_alias_and_shared_handles() {
    let v = run(
        "forms",
        r#"
import std.json
import std.json as js
from std.json import parse, stringify
result = [type(json), string(json), parse == json.parse, parse == js.parse, stringify == json.stringify, string(parse), string(stringify), type(parse), parse("[1, 2]"), stringify({"a": 1})]
"#,
    );
    assert_eq!(
        v.repr(),
        "[\"module\", \"<module std.json>\", true, true, true, \"<native std.json.parse>\", \"<native std.json.stringify>\", \"function\", [1, 2], \"{\\\"a\\\":1}\"]"
    );
    let v = run(
        "alias-from",
        "from std.json import parse as p, stringify as s\nresult = [p(\"true\"), s(none)]\n",
    );
    assert_eq!(v.repr(), "[true, \"null\"]");
}

#[test]
fn parse_and_stringify_in_scripts_record_and_round_trip() {
    let v = run(
        "roundtrip",
        r#"
from std.json import parse, stringify
record Point { x, y }
data = parse('{"name": "ada", "scores": [1, 2.5, null], "ok": true}')
rec = stringify(Point { x: 1, y: 2 })
back = parse(rec)
orig = {"n": none, "b": true, "i": -9223372036854775807 - 1, "f": 2.0, "s": "hi", "l": [1, [2]], "m": {"k": "v"}}
rt = parse(stringify(orig)) == orig
negzero = stringify(parse("-0.0"))
big = stringify(float("1e300"))
result = [data.name, data.scores, data.ok, rec, type(back), back, rt, negzero, stringify(2.0), stringify(0.0), parse(big) == float("1e300")]
"#,
    );
    assert_eq!(
        v.repr(),
        "[\"ada\", [1, 2.5, none], true, \"{\\\"x\\\":1,\\\"y\\\":2}\", \"map\", {\"x\": 1, \"y\": 2}, true, \"-0.0\", \"2.0\", \"0.0\", true]"
    );
}

#[test]
fn parse_only_produces_core_types_and_folds_duplicate_keys() {
    let v = run(
        "core-types",
        r#"
from std.json import parse, stringify
dup = parse('{"a": 1, "b": 2, "a": 3}')
result = [type(parse("null")), type(parse("true")), type(parse("1")), type(parse("1.5")), type(parse("\"s\"")), type(parse("[]")), type(parse("{}")), stringify(dup), dup.keys()]
"#,
    );
    assert_eq!(
        v.repr(),
        "[\"none\", \"bool\", \"number\", \"number\", \"string\", \"list\", \"map\", \"{\\\"a\\\":3,\\\"b\\\":2}\", [\"a\", \"b\"]]"
    );
}

#[test]
fn string_escapes_and_unicode_in_scripts() {
    let v = run(
        "escapes",
        r#"
from std.json import parse, stringify
pair = parse("\"\\uD83D\\uDE00\"")
esc = parse("\"\\\"\\\\\\/\\b\\f\\n\\r\\t\"")
ctl = bytes([1, 11, 31]).decode()
result = [pair, length(pair), stringify(esc), stringify(ctl), stringify("a/b"), parse("\"x\"")]
"#,
    );
    let Value::List(items) = &v else {
        panic!("expected list, got {}", v.repr())
    };
    assert_eq!(items.len(), 6);
    assert_eq!(items[0], Value::str("\u{1F600}"));
    assert_eq!(items[1], Value::int(1));
    assert_eq!(items[2], Value::str(r#""\"\\/\b\f\n\r\t""#));
    assert_eq!(items[3], Value::str(r#""\u0001\u000b\u001f""#));
    assert_eq!(items[4], Value::str("\"a/b\""));
    assert_eq!(items[5], Value::str("x"));
}
#[test]
fn parse_errors_catchable_with_kind_and_position() {
    let setup = "from std.json import parse\n";
    assert_eq!(
        catch_repr("pos-multiline", setup, "parse(\"[1,\\n2,\\n@]\")"),
        "[\"parse\", \"unexpected character '@' at line 3, column 1\"]"
    );
    assert_eq!(
        catch_repr("type-arg", setup, "parse(1)"),
        "[\"type\", \"parse() argument must be a string, got number\"]"
    );
    assert_eq!(
        catch_repr("type-list", setup, "parse([])"),
        "[\"type\", \"parse() argument must be a string, got list\"]"
    );
    let v = run(
        "trailing",
        "from std.json import parse\nseen = \"\"\ntry { parse(\"1 2\") } catch e { seen = e.kind + \"|\" + e.message }\nresult = seen\n",
    );
    assert!(
        v.repr().contains("parse|trailing characters"),
        "{}",
        v.repr()
    );
    assert!(v.repr().contains("line 1, column 3"), "{}", v.repr());
}

#[test]
fn arity_and_keyword_rejection_uniform() {
    let setup = "from std.json import parse, stringify\nimport std.json\n";
    assert_eq!(
        catch_repr("arity0", setup, "parse()"),
        "[\"arity\", \"parse() expects 1 argument(s), got 0\"]"
    );
    assert_eq!(
        catch_repr("arity2", setup, "parse(\"1\", \"2\")"),
        "[\"arity\", \"parse() expects 1 argument(s), got 2\"]"
    );
    assert_eq!(
        catch_repr("arity-s0", setup, "stringify()"),
        "[\"arity\", \"stringify() expects 1 argument(s), got 0\"]"
    );
    assert_eq!(
        catch_repr("arity-s2", setup, "stringify(1, 2)"),
        "[\"arity\", \"stringify() expects 1 argument(s), got 2\"]"
    );
    assert_eq!(
        catch_repr("kw-parse", setup, "parse(text = \"1\")"),
        "[\"arity\", \"native function std.json.parse() does not accept keyword arguments\"]"
    );
    assert_eq!(
        catch_repr("kw-stringify", setup, "stringify(v = 1)"),
        "[\"arity\", \"native function std.json.stringify() does not accept keyword arguments\"]"
    );
    assert_eq!(
        catch_repr("kw-namespace", setup, "json.parse(\"1\", extra = 2)"),
        "[\"arity\", \"native function std.json.parse() does not accept keyword arguments\"]"
    );
}

#[test]
fn stringify_unrepresentable_values_in_scripts() {
    let v = run(
        "unrep",
        r#"
import std.json
from std.json import stringify
record Point { x }
enum Color { Red }
function f() { return 1 }
errv = none
try { q = 1 / 0 } catch e { errv = e }
seen = []
try { stringify(Color.Red) } catch e { seen.append([e.kind, e.message]) }
try { stringify(Color) } catch e { seen.append([e.kind, e.message]) }
try { stringify(Point) } catch e { seen.append([e.kind, e.message]) }
try { stringify(f) } catch e { seen.append([e.kind, e.message]) }
try { stringify(print) } catch e { seen.append([e.kind, e.message]) }
try { stringify(errv) } catch e { seen.append([e.kind, e.message]) }
try { stringify(b"hi") } catch e { seen.append([e.kind, e.message]) }
try { stringify(json) } catch e { seen.append([e.kind, e.message]) }
try { stringify({1: "x"}) } catch e { seen.append([e.kind, e.message]) }
try { stringify(float("NaN")) } catch e { seen.append([e.kind, e.message]) }
try { stringify(float("inf")) } catch e { seen.append([e.kind, e.message]) }
try { stringify(float("-inf")) } catch e { seen.append([e.kind, e.message]) }
result = seen
"#,
    );
    assert_eq!(
        v.repr(),
        "[[\"value\", \"cannot serialize enum as JSON\"], [\"value\", \"cannot serialize enum type as JSON\"], [\"value\", \"cannot serialize record type as JSON\"], [\"value\", \"cannot serialize function as JSON\"], [\"value\", \"cannot serialize function as JSON\"], [\"value\", \"cannot serialize error as JSON\"], [\"value\", \"cannot serialize bytes as JSON\"], [\"value\", \"cannot serialize module as JSON\"], [\"value\", \"cannot serialize map with non-string key as JSON\"], [\"value\", \"cannot serialize NaN as JSON\"], [\"value\", \"cannot serialize infinity as JSON\"], [\"value\", \"cannot serialize infinity as JSON\"]]"
    );
}

fn make_thing(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    HostType::<i64>::new("thing").wrap(7)
}

#[test]
fn stringify_host_value_is_rejected_without_traversal() {
    let (_p, mut interp) = interp("host-value");
    interp
        .register_native_module(NativeModule::new("myapp.things").function(
            "make",
            Arity::exact(0),
            make_thing,
        ))
        .expect("register things module");
    let v = interp
        .run_repl(&parse("from myapp.things import make\nfrom std.json import stringify\ntry { stringify(make()) } catch e { result = [e.kind, e.message] }\nresult\n"))
        .expect("script should run")
        .expect("expected trailing value");
    assert_eq!(v.repr(), "[\"value\", \"cannot serialize host as JSON\"]");
    let _ = HostError::host("unused in this test");
}

#[test]
fn nan_map_key_parity_language_rejects_key_stringify_rejects_value() {
    let v = run(
        "nan-parity",
        r#"
from std.json import stringify
seen = []
try { m = {float("NaN"): 1} } catch e { seen.append([e.kind, e.message]) }
try { stringify({"k": float("NaN")}) } catch e { seen.append([e.kind, e.message]) }
result = seen
"#,
    );
    assert_eq!(
        v.repr(),
        "[[\"value\", \"cannot use NaN as a map key\"], [\"value\", \"cannot serialize NaN as JSON\"]]"
    );
}

#[test]
fn nesting_limits_in_scripts_never_crash() {
    let v = run(
        "deep-parse",
        r#"
from std.json import parse
s = ""
for i in range(300) { s = s + "[" }
try { parse(s) } catch e { result = [e.kind, e.message] }
result
"#,
    );
    assert!(
        v.repr()
            .starts_with("[\"parse\", \"JSON nesting is too deep (limit 256)"),
        "{}",
        v.repr()
    );
    assert!(v.repr().contains("line 1, column 257"), "{}", v.repr());

    let v = run(
        "deep-stringify",
        r#"
from std.json import stringify
v = 0
for i in range(257) { v = [v] }
try { stringify(v) } catch e { result = [e.kind, e.message] }
result
"#,
    );
    assert_eq!(
        v.repr(),
        "[\"value\", \"JSON nesting is too deep (limit 256)\"]"
    );

    let v = run(
        "deep-256-ok",
        r#"
from std.json import parse, stringify
v = 0
for i in range(256) { v = [v] }
text = stringify(v)
result = [length(text), parse(text) == v]
"#,
    );
    assert_eq!(v.repr(), "[513, true]");

    let v = run(
        "deep-object-parse",
        r#"
from std.json import parse
s = ""
for i in range(257) { s = s + '{"a":' }
try { parse(s) } catch e { result = [e.kind, e.message] }
result
"#,
    );
    assert!(
        v.repr()
            .starts_with("[\"parse\", \"JSON nesting is too deep (limit 256)"),
        "{}",
        v.repr()
    );
}

#[test]
fn namespace_is_frozen_and_copies_to_itself() {
    let v = run(
        "frozen",
        r#"
import std.json
seen = ""
try { json.parse = 1 } catch e { seen = e.kind + "|" + e.message }
result = [seen, json == json.copy(), type(json.copy())]
"#,
    );
    assert_eq!(
        v.repr(),
        "[\"immutable|module 'std.json' is read-only: cannot assign '.parse'\", true, \"module\"]"
    );
}

#[test]
fn std_json_is_not_available_without_bundled_registration() {
    let project = TempProject::new("not-enabled");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    let e = interp
        .run_repl(&parse("import std.json\n"))
        .expect_err("std.json must not resolve unregistered");
    assert_eq!(e.kind(), "io");
    assert!(e.msg().contains("module 'std.json' not found"), "{}", e.msg());
    // Embedder registration of std.* stays rejected; bundled registration
    // is the privileged path and duplicates are rejected.
    assert!(
        interp
            .register_native_module(NativeModule::new("std.json"))
            .is_err()
    );
    interp
        .register_bundled_modules()
        .expect("bundled registration");
    assert!(interp.register_bundled_modules().is_err());
    assert!(
        interp
            .register_bundled_module(NativeModule::new("myapp.x"))
            .is_err()
    );
}

#[test]
fn std_resolution_precedes_filesystem_and_initializes_once() {
    let project = TempProject::new("precedence-once");
    project.write(
        "std/json.lv",
        "v = 999\nfunction parse(t) { return 999 }\n",
    );
    project.write("other.lv", "import std.json\nfunction get_parse() { return json.parse }\nfunction get_ns() { return json }\n");
    project.write(
        "main.lv",
        "import std.json\nimport other\nfrom std.json import stringify\nresult = [json.parse == other.get_parse(), json == other.get_ns(), stringify(json.parse(\"[3]\")), other.get_ns()]\n",
    );
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("register bundled");
    interp
        .run_entry_file(&project.entry())
        .expect("entry should run");
    let v = interp
        .run_repl(&parse("result"))
        .expect("eval result")
        .expect("value");
    assert_eq!(v.repr(), "[true, true, \"[3]\", <module std.json>]");
}

#[test]
fn uncaught_parse_error_propagates_as_parse_kind() {
    let e = run_err(
        "uncaught",
        "from std.json import parse\nresult = parse(\"{bad\")\n",
    );
    assert_eq!(e.kind(), "parse");
    assert!(e.msg().contains("line 1, column "), "{}", e.msg());
}
