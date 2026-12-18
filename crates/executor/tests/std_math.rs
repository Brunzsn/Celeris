#![forbid(unsafe_code)]

//! Bundled `std.math` (SPEC 10.5) through the interpreter: only reachable
//! when bundled modules are enabled (the CLI does this; a bare
//! `Interpreter::new()` keeps capability scoping, SPEC 10.2/10.6).
//!
//! Value tests run as entry files (the canonical module harness); error
//! tests run in REPL chunks with the import in its own chunk first, like
//! the existing module REPL tests.

use levitas_core::NativeModule;
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;
use levitas_stdlib::bundled_modules;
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
            "levitas-stdmath-{}-{}-{}",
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
fn bundled_interp(name: &str) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("register bundled modules");
    interp.set_project_root(project.dir.clone());
    (project, interp)
}

fn run_value(interp: &mut Interpreter, src: &str) -> levitas_core::Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

fn run_ok(interp: &mut Interpreter, src: &str) {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run");
}

fn run_err(interp: &mut Interpreter, src: &str) -> levitas_core::RuntimeError {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("script should fail")
}

/// Run `main` as an entry file in a fresh bundled interpreter and return
/// the module's `result` global.
fn entry_result(name: &str, files: &[(&str, &str)]) -> levitas_core::Value {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("register bundled modules");
    interp
        .run_entry_file(&project.entry())
        .expect("entry should run");
    let stmts = parse("result\n");
    interp
        .run_repl(&stmts)
        .expect("lookup result")
        .expect("result value")
}

/// Collect `[kind, message]` pairs from try/catch around each snippet.
/// The import header runs in its own REPL chunk first (existing REPL
/// module-test pattern); the error script then runs as one chunk whose
/// final expression is `seen`.
fn run_errors(name: &str, header: &str, snippets: &[&str]) -> levitas_core::Value {
    let (_p, mut interp) = bundled_interp(name);
    run_ok(&mut interp, &format!("{header}\n"));
    let mut src = String::from("seen = []\n");
    for snippet in snippets {
        src.push_str(&format!(
            "try {{ {snippet} }} catch e {{ seen = seen + [[e.kind, e.message]] }}\n"
        ));
    }
    src.push_str("seen\n");
    run_value(&mut interp, &src)
}

#[test]
fn constants_namespace_and_from_import_identity() {
    let (_p, mut interp) = bundled_interp("consts");
    run_ok(
        &mut interp,
        "import std.math\nfrom std.math import pi as pi2, idiv as idiv2\n",
    );
    let v = run_value(
        &mut interp,
        "[type(math), string(math), type(math.pi), type(math.e), type(math.idiv), string(math.idiv), string(math.floor), string(math.ceil), string(math.round), string(math.divmod), math.pi == pi2, math.idiv == idiv2, math.pi > 3.14159, math.pi < 3.14160, math.e > 2.71828, math.e < 2.71829, math.pi, math.e]\n",
    );
    assert_eq!(
        v.repr(),
        "[\"module\", \"<module std.math>\", \"number\", \"number\", \"function\", \"<native std.math.idiv>\", \"<native std.math.floor>\", \"<native std.math.ceil>\", \"<native std.math.round>\", \"<native std.math.divmod>\", true, true, true, true, true, true, 3.141592653589793, 2.718281828459045]"
    );
}

#[test]
fn idiv_and_divmod_values_and_destructuring() {
    let v = entry_result(
        "idiv",
        &[(
            "main.lv",
            "from std.math import idiv, divmod\npair = divmod(-7, 2)\n[q, r] = pair\nresult = [idiv(7, 2), idiv(-7, 2), idiv(7, -2), idiv(-7, -2), idiv(7.0, 2), idiv(7, 2.0), idiv(-7.0, -2.0), idiv(6, 3), idiv(0, 5), idiv(1, 3), idiv(-1, 3), divmod(7, 2), divmod(-7, 2), divmod(7, -2), divmod(-7, -2), divmod(6, 3), divmod(0, -5), divmod(5, 0 - 9223372036854775807 - 1), divmod(0 - 9223372036854775807 - 1, 9223372036854775807), [q, r]]\n",
        )],
    );
    assert_eq!(
        v.repr(),
        "[3, -4, -4, 3, 3, 3, 3, 2, 0, 0, -1, [3, 1], [-4, 1], [-4, -1], [3, -1], [2, 0], [0, 0], [-1, -9223372036854775803], [-2, 9223372036854775806], [-4, 1]]"
    );
}

#[test]
fn floor_ceil_round_values() {
    let v = entry_result(
        "rounding",
        &[(
            "main.lv",
            "from std.math import floor, ceil, round\nresult = [floor(2.5), floor(-2.5), floor(2.0), floor(-2.0), floor(7), floor(-7), floor(0.5), floor(-0.5), floor(2.9), floor(-2.1), ceil(2.5), ceil(-2.5), ceil(2.0), ceil(-2.0), ceil(7), ceil(-7), ceil(0.5), ceil(-0.5), ceil(2.1), ceil(-2.9), round(2.5), round(-2.5), round(2.4), round(-2.4), round(2.6), round(-2.6), round(0.5), round(-0.5), round(0.4), round(-0.4), round(7), round(-7), round(7.0), round(-7.0), [type(floor(2.5)), type(ceil(2)), type(round(2.5))]]\n",
        )],
    );
    assert_eq!(
        v.repr(),
        "[2, -3, 2, -2, 7, -7, 0, -1, 2, -3, 3, -2, 2, -2, 7, -7, 1, 0, 3, -2, 3, -3, 2, -2, 3, -3, 1, -1, 0, 0, 7, -7, 7, -7, [\"number\", \"number\", \"number\"]]"
    );
}

#[test]
fn idiv_divmod_error_kinds_and_messages() {
    let v = run_errors(
        "idiverr",
        "from std.math import idiv, divmod",
        &[
            "x = idiv(1, 0)",
            "x = divmod(1, 0)",
            "x = idiv(0 - 9223372036854775807 - 1, 0 - 1)",
            "x = divmod(0 - 9223372036854775807 - 1, 0 - 1)",
            "x = idiv(1.5, 1)",
            "x = idiv(1, 1.5)",
            "x = idiv(float(\"inf\"), 1)",
            "x = idiv(1, float(\"NaN\"))",
            "x = divmod(1.5, 1)",
            "x = idiv(\"x\", 1)",
            "x = idiv(1, none)",
            "x = divmod(true, 1)",
            "x = divmod(1, [])",
        ],
    );
    assert_eq!(
        v.repr(),
        "[[\"zero_division\", \"division by zero\"], [\"zero_division\", \"division by zero\"], [\"value\", \"integer overflow\"], [\"value\", \"integer overflow\"], [\"type\", \"idiv() argument must be an integer\"], [\"type\", \"idiv() argument must be an integer\"], [\"type\", \"idiv() argument must be an integer\"], [\"type\", \"idiv() argument must be an integer\"], [\"type\", \"divmod() argument must be an integer\"], [\"type\", \"idiv() argument must be a number, got string\"], [\"type\", \"idiv() argument must be a number, got none\"], [\"type\", \"divmod() argument must be a number, got bool\"], [\"type\", \"divmod() argument must be a number, got list\"]]"
    );
}

#[test]
fn rounding_error_kinds_and_messages() {
    let v = run_errors(
        "rounderr",
        "from std.math import floor, ceil, round",
        &[
            "x = floor(\"x\")",
            "x = ceil([])",
            "x = round(none)",
            "x = floor(true)",
            "x = floor(float(\"NaN\"))",
            "x = ceil(float(\"inf\"))",
            "x = round(float(\"-inf\"))",
            "x = floor(float(\"1e30\"))",
            "x = ceil(float(\"-1e30\"))",
            "x = round(float(\"1e30\"))",
        ],
    );
    assert_eq!(
        v.repr(),
        "[[\"type\", \"floor() argument must be a number, got string\"], [\"type\", \"ceil() argument must be a number, got list\"], [\"type\", \"round() argument must be a number, got none\"], [\"type\", \"floor() argument must be a number, got bool\"], [\"value\", \"cannot convert number to integer\"], [\"value\", \"cannot convert number to integer\"], [\"value\", \"cannot convert number to integer\"], [\"value\", \"cannot convert number to integer\"], [\"value\", \"cannot convert number to integer\"], [\"value\", \"cannot convert number to integer\"]]"
    );
}

#[test]
fn arity_and_keyword_errors() {
    let v = run_errors(
        "arity",
        "from std.math import idiv, divmod, floor, ceil, round",
        &[
            "x = idiv()",
            "x = idiv(1)",
            "x = idiv(1, 2, 3)",
            "x = divmod(1)",
            "x = floor()",
            "x = floor(1, 2)",
            "x = ceil()",
            "x = ceil(1, 2, 3)",
            "x = round()",
            "x = round(1, 2)",
            "x = idiv(a = 7, b = 2)",
            "x = divmod(a = 7, b = 2)",
            "x = floor(x = 2.5)",
            "x = ceil(x = 2.5)",
            "x = round(x = 2.5)",
        ],
    );
    assert_eq!(
        v.repr(),
        "[[\"arity\", \"idiv() expects 2 argument(s), got 0\"], [\"arity\", \"idiv() expects 2 argument(s), got 1\"], [\"arity\", \"idiv() expects 2 argument(s), got 3\"], [\"arity\", \"divmod() expects 2 argument(s), got 1\"], [\"arity\", \"floor() expects 1 argument(s), got 0\"], [\"arity\", \"floor() expects 1 argument(s), got 2\"], [\"arity\", \"ceil() expects 1 argument(s), got 0\"], [\"arity\", \"ceil() expects 1 argument(s), got 3\"], [\"arity\", \"round() expects 1 argument(s), got 0\"], [\"arity\", \"round() expects 1 argument(s), got 2\"], [\"arity\", \"native function std.math.idiv() does not accept keyword arguments\"], [\"arity\", \"native function std.math.divmod() does not accept keyword arguments\"], [\"arity\", \"native function std.math.floor() does not accept keyword arguments\"], [\"arity\", \"native function std.math.ceil() does not accept keyword arguments\"], [\"arity\", \"native function std.math.round() does not accept keyword arguments\"]]"
    );
}

#[test]
fn namespace_is_read_only_and_imported_bindings_are_read_only() {
    let (_p, mut interp) = bundled_interp("readonly");
    run_ok(
        &mut interp,
        "import std.math as m\nfrom std.math import pi\n",
    );
    let v = run_value(
        &mut interp,
        "seen = []\ntry { m.pi = 3 } catch e { seen = seen + [[e.kind, e.message]] }\ntry { pi = 3 } catch e { seen = seen + [[e.kind, e.message]] }\ntry { m.idiv = 3 } catch e { seen = seen + [[e.kind, e.message]] }\nseen\n",
    );
    assert_eq!(
        v.repr(),
        "[[\"immutable\", \"module 'std.math' is read-only: cannot assign '.pi'\"], [\"immutable\", \"cannot assign to imported binding 'pi'\"], [\"immutable\", \"module 'std.math' is read-only: cannot assign '.idiv'\"]]"
    );
}

#[test]
fn no_extra_exports_and_private_names() {
    let v = run_errors(
        "noextra",
        "import std.math as m",
        &[
            "x = m.sin",
            "x = m.cos",
            "x = m.sqrt",
            "x = m.log",
            "x = m.is_nan",
            "x = m._hidden",
        ],
    );
    assert_eq!(
        v.repr(),
        "[[\"key\", \"module 'std.math' has no exported name 'sin'\"], [\"key\", \"module 'std.math' has no exported name 'cos'\"], [\"key\", \"module 'std.math' has no exported name 'sqrt'\"], [\"key\", \"module 'std.math' has no exported name 'log'\"], [\"key\", \"module 'std.math' has no exported name 'is_nan'\"], [\"value\", \"name '_hidden' in module 'std.math' is private\"]]"
    );
}

#[test]
fn missing_from_import_and_unknown_std_module_are_not_found() {
    let project = TempProject::new("frommissing");
    project.write("main.lv", "from std.math import nosuch\nresult = 1\n");
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled");
    let err = interp
        .run_entry_file(&project.entry())
        .expect_err("missing export must fail");
    assert!(
        err.msg()
            .contains("module 'std.math' has no exported name 'nosuch'"),
        "{}",
        err.msg()
    );

    let (_p2, mut interp2) = bundled_interp("unknownstd");
    let e = run_err(&mut interp2, "import std.nothere\n");
    assert_eq!(e.kind(), "io");
    assert!(
        e.msg().contains("module 'std.nothere' not found"),
        "{}",
        e.msg()
    );
    let e2 = run_err(&mut interp2, "import std.unknown\n");
    assert!(e2.msg().contains("module 'std.unknown' not found"), "{}", e2.msg());
}

#[test]
fn bare_interpreter_without_bundled_registration_does_not_find_std_math() {
    let project = TempProject::new("bare");
    project.write("std/math.lv", "v = 999\npi = 0\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    let e = run_err(&mut interp, "import std.math\n");
    assert_eq!(e.kind(), "io");
    assert!(e.msg().contains("module 'std.math' not found"), "{}", e.msg());
}

#[test]
fn bundled_registration_rules() {
    // The reserved std namespace cannot be registered through the public
    // embedder API...
    let mut interp = Interpreter::new();
    let err = interp
        .register_native_module(levitas_stdlib::math_module())
        .unwrap_err();
    assert!(err.contains("'std' is reserved"), "{err}");
    // ...bundled registration accepts std.* only, once.
    interp
        .register_bundled_modules()
        .expect("first bundled registration");
    let err2 = interp.register_bundled_modules().unwrap_err();
    assert!(err2.contains("already registered"), "{err2}");
    let err3 = interp
        .register_bundled_module(NativeModule::new("myapp.x"))
        .unwrap_err();
    assert!(err3.contains("bundled modules live under 'std.'"), "{err3}");
    // The central bundled list is exactly the bundled modules (std.math, std.json, std.cell, std.task, std.isolate, std.time, std.channel, std.fs, std.env, std.process).
    let names: Vec<String> = bundled_modules()
        .iter()
        .map(|m| m.name().to_string())
        .collect();
    assert_eq!(names, ["std.math", "std.json", "std.cell", "std.task", "std.isolate", "std.time", "std.channel", "std.fs", "std.env", "std.process"]);
}

#[test]
fn std_math_wins_over_std_file_in_entry_mode_and_initializes_once() {
    let project = TempProject::new("entrymode");
    // A decoy std/math.lv file must never be consulted (SPEC 10.2).
    project.write("std/math.lv", "v = 999\npi = 0\n");
    project.write("a.lv", "from std.math import idiv\nmyidiv = idiv\n");
    project.write("main.lv", "import std.math\nimport a\nfrom std.math import pi\nresult = [math.pi == pi, a.myidiv == math.idiv, math.idiv(-7, 2)]\n");
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled");
    interp
        .run_entry_file(&project.entry())
        .expect("entry should run");
    let stmts = parse("result\n");
    let v = interp
        .run_repl(&stmts)
        .expect("lookup result")
        .expect("result value");
    assert_eq!(v.repr(), "[true, true, -4]");
}

#[test]
fn unimported_bundled_module_costs_nothing_and_import_is_lazy() {
    // Registration alone runs no script code and installs no binding:
    // a script that never imports std.math runs normally, and the module
    // is materialized (once) by the first import in a later input.
    let (_p, mut interp) = bundled_interp("lazy");
    let v = run_value(&mut interp, "40 + 2\n");
    assert_eq!(v.repr(), "42");
    run_ok(&mut interp, "from std.math import floor\n");
    let v2 = run_value(&mut interp, "floor(9.7)\n");
    assert_eq!(v2.repr(), "9");
    // A second import of the same module in the same interpreter reuses
    // the single materialized namespace/function handles.
    run_ok(&mut interp, "import std.math as m2\n");
    let v3 = run_value(&mut interp, "[m2.floor == floor, m2.floor(9.7)]\n");
    assert_eq!(v3.repr(), "[true, 9]");
}
