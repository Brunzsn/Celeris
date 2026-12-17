#![forbid(unsafe_code)]

use levitas_core::{NativeModule, Number, Value};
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
        let dir = std::env::temp_dir().join(format!("levitas-modules-{}-{}-{}", std::process::id(), name, n));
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

fn run_project(name: &str, files: &[(&str, &str)]) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    (project, interp)
}

fn run_project_err(name: &str, files: &[(&str, &str)]) -> (TempProject, String) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = Interpreter::new();
    let err = interp.run_entry_file(&project.entry()).expect_err("entry should fail");
    (project, err.to_string())
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn parse_err(src: &str) -> String {
    let tokens = match lexer::lex(src) {
        Ok(t) => t,
        Err(e) => return e.to_string(),
    };
    parser::parse(tokens).expect_err("parse should fail").to_string()
}

fn eval(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("eval should run").expect("eval should produce a value")
}

fn eval_err_msg(interp: &mut Interpreter, src: &str) -> String {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("eval should fail").to_string()
}

fn entry_result(name: &str, files: &[(&str, &str)]) -> Value {
    let (_project, mut interp) = run_project(name, files);
    eval(&mut interp, "result")
}

#[test]
fn import_forms_aliases_from_items_and_trailing_comma() {
    let value = entry_result(
        "forms",
        &[
            ("utils/math.lv", "function add(a, b) { return a + b }\nx = 10\n"),
            (
                "main.lv",
                "import utils.math\nimport utils.math as m\nfrom utils.math import add, x, x as ten,\nresult = [math.add(1, 2), m.add(3, 4), add(5, 6), x, ten]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[3, 7, 11, 10, 10]");
}

#[test]
fn namespace_type_display_equality_copy_and_map_key() {
    let value = entry_result(
        "nsvalue",
        &[
            ("a/b.lv", "x = 1\n"),
            (
                "main.lv",
                "import a.b\nimport a.b as other\nm = {b: 42}\nresult = [type(b), string(b), b == other, b == b.copy(), boolean(b), m[b], b.copy() == b]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[\"module\", \"<module a.b>\", true, true, true, 42, true]");
}

#[test]
fn namespace_attribute_and_call_semantics() {
    let value = entry_result(
        "nscall",
        &[
            ("a.lv", "x = 5\nfunction getx() { return x }\n"),
            (
                "main.lv",
                "import a\nf = a.getx\nresult = [a.x, a.getx(), f()]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[5, 5, 5]");
}

#[test]
fn namespace_missing_and_private_errors() {
    let project = TempProject::new("nserrors");
    project.write("a.lv", "_secret = 1\nx = 2\n");
    project.write("main.lv", "import a\nresult = a.missing\n");
    let mut interp = Interpreter::new();
    let err = interp.run_entry_file(&project.entry()).expect_err("should fail").to_string();
    assert!(err.contains("module 'a' has no exported name 'missing'"), "{}", err);

    let project2 = TempProject::new("nsprivate");
    project2.write("a.lv", "_secret = 1\nx = 2\n");
    project2.write("main.lv", "import a\nresult = a._secret\n");
    let mut interp2 = Interpreter::new();
    let err2 = interp2.run_entry_file(&project2.entry()).expect_err("should fail").to_string();
    assert!(err2.contains("name '_secret' in module 'a' is private"), "{}", err2);
}

#[test]
fn namespace_mutation_errors() {
    for (name, main, expected) in [
        ("nsassign", "import a\na.x = 5\n", "module 'a' is read-only: cannot assign '.x'"),
        ("nscompound", "import a\na.x += 1\n", "module 'a' is read-only: cannot assign '.x'"),
        ("nsmutate", "import a\na.items.append(9)\n", "module 'a' is read-only: cannot mutate '.items'"),
        ("nsplace", "import a\na.items[0] = 9\n", "module 'a' is read-only: cannot mutate '.items'"),
        ("nssort", "import a\na.items.sort()\n", "module 'a' is read-only: cannot mutate '.items'"),
        ("nsmapmut", "import a\na.mapping.set(\"k\", 9)\n", "module 'a' is read-only: cannot mutate '.mapping'"),
    ] {
        let (_p, err) = run_project_err(
            name,
            &[
                ("a.lv", "x = 1\nitems = [1]\nmapping = {}\n"),
                ("main.lv", main),
            ],
        );
        assert!(err.contains(expected), "{}: err={} expected={}", name, err, expected);
    }
}

#[test]
fn namespace_not_indexable_iterable_or_sized() {
    for (name, main, expected) in [
        ("nsindex", "import a\nresult = a[0]\n", "cannot index <module a> (type module)"),
        ("nsiter", "import a\nfor y in a { result = y }\n", "cannot iterate over module"),
        ("nslen", "import a\nresult = length(a)\n", "length() of <module a> (type module)"),
        ("nsmethod", "import a\nresult = a.append(1)\n", "module has no method 'append'"),
    ] {
        let (_p, err) = run_project_err(name, &[("a.lv", "x = 1\n"), ("main.lv", main)]);
        assert!(err.contains(expected), "{}: err={} expected={}", name, err, expected);
    }
}

#[test]
fn parse_errors_for_import_forms_and_placement() {
    assert!(parse_err("function f() { import a\nreturn 1 }").contains("'import' is only allowed at the top level"));
    assert!(parse_err("if true { import a }").contains("'import' is only allowed at the top level"));
    assert!(parse_err("while true { from a import x }").contains("only allowed at the top level"));
    assert!(parse_err("for y in [1] { import a }").contains("'import' is only allowed at the top level"));
    let comma = parse_err("import a, b");
    assert!(comma.contains("expected end of import declaration"), "{}", comma);
}

#[test]
fn parse_errors_wildcard_paren_relative_and_malformed() {
    let wildcard = parse_err("from a import *");
    assert!(wildcard.contains("expected imported name"), "{}", wildcard);
    assert!(wildcard.contains("'*'"), "{}", wildcard);
    let paren = parse_err("from a import (x)");
    assert!(paren.contains("expected imported name"), "{}", paren);
    let relative = parse_err("import .a");
    assert!(relative.contains("expected module name"), "{}", relative);
    let dots = parse_err("import a..b");
    assert!(dots.contains("expected module name segment"), "{}", dots);
    let trailing_dot = parse_err("import a.");
    assert!(trailing_dot.contains("expected module name segment"), "{}", trailing_dot);
    let dynamic = parse_err("x = import(a)");
    assert!(!dynamic.is_empty());
    let from_missing = parse_err("from a import");
    assert!(from_missing.contains("expected imported name"), "{}", from_missing);
    let alias_missing = parse_err("import a as");
    assert!(alias_missing.contains("expected alias"), "{}", alias_missing);
    assert!(!parse_err("import = 1").is_empty());
    assert!(!parse_err("from = 1").is_empty());
    assert!(!parse_err("as = 1").is_empty());
}

#[test]
fn missing_module_error_identifies_expected_path() {
    let (project, err) = run_project_err("missingmod", &[("main.lv", "import nope.mod\n")]);
    let expected_path = project.dir.join("nope").join("mod.lv");
    let expected = format!("module 'nope.mod' not found (expected {})", expected_path.display());
    assert!(err.contains(&expected), "err={} expected={}", err, expected);
}

#[test]
fn dependency_parse_and_lex_errors_abort_before_entry_code() {
    let (_p, err) = run_project_err(
        "depparse",
        &[("main.lv", "import bad\nresult = 1\n"), ("bad.lv", "x = \n")],
    );
    assert!(err.contains("bad.lv"), "{}", err);
    assert!(err.contains(":2:1:"), "err should carry line:col of the offending file: {}", err);

    let (_p2, err2) = run_project_err(
        "deplex",
        &[("main.lv", "import bad\nresult = 1\n"), ("bad.lv", "x = @\n")],
    );
    assert!(err2.contains("bad.lv"), "{}", err2);
    assert!(err2.contains("unexpected character '@'"), "{}", err2);
}

#[test]
fn circular_imports_report_cycle_with_display_names() {
    let (_p, err) = run_project_err(
        "cycle-entry",
        &[("main.lv", "import a\n"), ("a.lv", "import main\n")],
    );
    assert!(err.contains("circular import: main -> a -> main"), "{}", err);

    let (_p2, err2) = run_project_err(
        "cycle-self",
        &[("main.lv", "import main\n")],
    );
    assert!(err2.contains("circular import: main -> main"), "{}", err2);

    let (_p3, err3) = run_project_err(
        "cycle-multi",
        &[
            ("main.lv", "import a\n"),
            ("a.lv", "import b\n"),
            ("b.lv", "import c\n"),
            ("c.lv", "import a\n"),
        ],
    );
    assert!(err3.contains("circular import: a -> b -> c -> a"), "{}", err3);
}

#[test]
fn duplicate_and_colliding_import_bindings_are_load_errors() {
    let (_p, err) = run_project_err(
        "dupbind",
        &[
            ("main.lv", "import a\nfrom b import x as a\n"),
            ("a.lv", "x = 1\n"),
            ("b.lv", "x = 1\n"),
        ],
    );
    assert!(err.contains("duplicate import binding 'a'"), "{}", err);

    for (name, main) in [
        ("collide-plain", "from a import x\nx = 5\n"),
        ("collide-if", "from a import x\nif true { x = 5 }\n"),
        ("collide-while", "from a import x\nwhile false { x = 5 }\n"),
        ("collide-for-var", "from a import x\nfor x in [1] { }\n"),
        ("collide-destructure", "from a import x\n[x, y] = [1, 2]\n"),
        ("collide-for-body", "from a import x\nfor y in [1] { x = 5 }\n"),
        ("collide-fndef-in-if", "from a import x\nif true { function x() { return 1 } }\n"),
        ("collide-compound", "from a import x\nx += 1\n"),
    ] {
        let (_p, err) = run_project_err(name, &[("a.lv", "x = 1\n"), ("main.lv", main)]);
        assert!(
            err.contains("cannot bind import name 'x': already defined in this module"),
            "{}: {}",
            name,
            err
        );
    }
}

#[test]
fn collision_scan_stops_at_function_bodies() {
    let value = entry_result(
        "collide-stop",
        &[
            ("a.lv", "x = 1\n"),
            (
                "main.lv",
                "from a import x\nfunction f() { x = 5\nreturn x }\nresult = [f(), x]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[5, 1]");
}

#[test]
fn topological_initialization_dependency_values() {
    let value = entry_result(
        "topovals",
        &[
            ("c.lv", "v = 1\n"),
            ("b.lv", "import c\nv = c.v + 1\n"),
            ("a.lv", "import b\nv = b.v + 1\n"),
            ("main.lv", "import a\nresult = a.v\n"),
        ],
    );
    assert_eq!(value.repr(), "3");
}

#[test]
fn same_module_via_aliases_is_one_module() {
    let value = entry_result(
        "alias-once",
        &[
            (
                "a.lv",
                "counter = [0]\nfunction bump() { counter[0] += 1\nreturn counter[0] }\n",
            ),
            (
                "main.lv",
                "import a\nimport a as a2\nfrom a import bump\nresult = [a.bump(), a2.bump(), bump()]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[1, 2, 3]");
}

#[test]
fn many_module_graph_runs_once_in_dependency_order() {
    // Wide diamond generated programmatically: main imports COUNT
    // leaves in order, every leaf imports one shared base and bumps
    // its counter at init time. The expected per-leaf values pin
    // dependency-first order (shared before every leaf), leaves in
    // import order, and shared initializing exactly once.
    const COUNT: usize = 160;
    let project = TempProject::new("many-modules");
    project.write(
        "shared.lv",
        "base = 1\ncounter = [0]\nfunction bump() { counter[0] += 1\nreturn counter[0] }\n",
    );
    for i in 0..COUNT {
        project.write(&format!("m{i}.lv"), "import shared\nv = shared.bump() + shared.base\n");
    }
    let mut main_src = String::new();
    let mut expected: Vec<String> = Vec::new();
    for i in 0..COUNT {
        main_src.push_str(&format!("import m{i}\n"));
        expected.push((i + 2).to_string());
    }
    main_src.push_str("result = [");
    for i in 0..COUNT {
        if i > 0 {
            main_src.push_str(", ");
        }
        main_src.push_str(&format!("m{i}.v"));
    }
    main_src.push_str("]\n");
    project.write("main.lv", &main_src);
    let mut interp = Interpreter::new();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    let value = eval(&mut interp, "result");
    assert_eq!(value.repr(), format!("[{}]", expected.join(", ")));
}

#[test]
fn from_import_missing_and_private_abort_with_module_errors() {
    let (_p, err) = run_project_err(
        "frommissing",
        &[("a.lv", "x = 1\n"), ("main.lv", "from a import nope\nresult = 1\n")],
    );
    assert!(err.contains("module 'a' has no exported name 'nope'"), "{}", err);

    let (_p2, err2) = run_project_err(
        "fromprivate",
        &[("a.lv", "_secret = 1\nx = 2\n"), ("main.lv", "from a import _secret\nresult = 1\n")],
    );
    assert!(err2.contains("name '_secret' in module 'a' is private"), "{}", err2);
}

#[test]
fn exports_are_own_non_underscore_bindings_without_builtins_or_reexports() {
    let value = entry_result(
        "exports",
        &[
            ("b.lv", "foo = 3\n"),
            (
                "a.lv",
                "from b import foo\nfunction _priv() { return 1 }\nfunction pub() { return _priv() + foo }\npublic_value = 10\nfor loop_var in [7] { }\n[dx, dy] = [20, 30]\n",
            ),
            (
                "main.lv",
                "import a\nresult = [a.pub(), a.public_value, a.loop_var, a.dx, a.dy]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[4, 10, 7, 20, 30]");

    let (_p, err) = run_project_err(
        "no-reexport-from",
        &[
            ("b.lv", "foo = 3\n"),
            ("a.lv", "from b import foo\n"),
            ("main.lv", "import a\nresult = a.foo\n"),
        ],
    );
    assert!(err.contains("module 'a' has no exported name 'foo'"), "{}", err);

    let (_p2, err2) = run_project_err(
        "no-reexport-ns",
        &[
            ("b.lv", "foo = 3\n"),
            ("a.lv", "import b\n"),
            ("main.lv", "import a\nresult = a.b\n"),
        ],
    );
    assert!(err2.contains("module 'a' has no exported name 'b'"), "{}", err2);

    let (_p3, err3) = run_project_err(
        "no-builtin-export",
        &[
            ("a.lv", "function use_print() { return print }\n"),
            ("main.lv", "import a\nresult = a.print\n"),
        ],
    );
    assert!(err3.contains("module 'a' has no exported name 'print'"), "{}", err3);
}

#[test]
fn exports_are_a_frozen_snapshot() {
    let value = entry_result(
        "frozen",
        &[
            (
                "a.lv",
                "items = [1]\nfunction additem() { items.append(2)\nreturn items }\n",
            ),
            (
                "main.lv",
                "import a\nfrom a import items\na.additem()\nresult = [a.items, items]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[[1], [1]]");
}

#[test]
fn module_export_wide_keyword_binding() {
    // #60: a module-export method call routes through vm_collect_args
    // (position -> keyword-name) and vm_build_callee_frame
    // (name -> parameter), the EvaluatedArgs-side cited sites. Wide
    // reversed keywords in a loop must still bind exactly.
    const N: usize = 200;
    const ITERS: i64 = 40;
    let params: Vec<String> = (0..N).map(|i| format!("p{i}")).collect();
    let sum_expr = params.join("+");
    let module = format!("function f({}) {{ return [p0, p{}, {}] }}\n", params.join(", "), N - 1, sum_expr);
    let reversed: Vec<String> = (0..N).rev().map(|i| format!("p{i}={i}")).collect();
    let main = format!(
        "import a\ntotal = 0\ni = 0\nwhile i < {} {{ r = a.f({}) total = total + r[2] i = i + 1 }}\nresult = [r, total]\n",
        ITERS,
        reversed.join(", ")
    );
    let value = entry_result("wide-kwargs", &[("a.lv", &module), ("main.lv", &main)]);
    let sum_n: i64 = (0..N as i64).sum();
    assert_eq!(value.repr(), format!("[[0, {}, {}], {}]", N - 1, sum_n, sum_n * ITERS));

    // Exact binding errors survive on this path too.
    let bad_main = format!("import a\nresult = a.f({}, zz=1)\n", reversed.join(", "));
    let (_p, err) = run_project_err("wide-kwargs-unknown", &[("a.lv", &module), ("main.lv", &bad_main)]);
    assert!(err.contains("function 'f' got an unexpected keyword argument 'zz'"), "{err}");

    let dup_main = format!("import a\nresult = a.f(999, {})\n", reversed.join(", "));
    let (_p2, err2) = run_project_err("wide-kwargs-dup", &[("a.lv", &module), ("main.lv", &dup_main)]);
    assert!(err2.contains("function 'f' got multiple values for argument 'p0'"), "{err2}");
}

#[test]
fn imported_bindings_are_read_only_for_mutation_but_readable() {
    for (name, main, expected) in [
        ("imp-append", "from a import items\nitems.append(3)\n", "cannot mutate imported binding 'items' (read-only)"),
        ("imp-place", "from a import items\nitems[0] = 9\n", "cannot mutate imported binding 'items' (read-only)"),
        ("imp-compound-place", "from a import items\nitems[0] += 9\n", "cannot mutate imported binding 'items' (read-only)"),
        ("imp-sort", "from a import items\nitems.sort()\n", "cannot mutate imported binding 'items' (read-only)"),
        ("imp-for-place", "from a import items\nfor z in [0] { items[0] = 9 }\n", "cannot mutate imported binding 'items' (read-only)"),
    ] {
        let (_p, err) = run_project_err(name, &[("a.lv", "items = [1, 2]\n"), ("main.lv", main)]);
        assert!(err.contains(expected), "{}: err={} expected={}", name, err, expected);
    }

    let value = entry_result(
        "imp-read",
        &[
            ("a.lv", "items = [1, 2]\nmapping = {\"k\": 5}\n"),
            (
                "main.lv",
                "from a import items, mapping\nlocal_copy = items.copy()\nlocal_copy.append(3)\nresult = [items.length(), items[0], local_copy, mapping.get(\"k\")]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[2, 1, [1, 2, 3], 5]");
}

#[test]
fn module_isolation_and_defining_module_lookup() {
    let value = entry_result(
        "isolation",
        &[
            ("a.lv", "g = 10\nfunction getg() { return g }\nfunction getprint() { return print }\n"),
            (
                "main.lv",
                "import a\ng = 99\nresult = [a.getg(), g, type(a.getprint())]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[10, 99, \"function\"]");

    let (_p, err) = run_project_err(
        "isolation-undef",
        &[
            ("a.lv", "function getonly() { return only_main }\n"),
            ("main.lv", "import a\nonly_main = 5\nresult = a.getonly()\n"),
        ],
    );
    assert!(err.contains("undefined variable 'only_main'"), "{}", err);
}

#[test]
fn defining_module_imports_and_recursion_across_modules() {
    let value = entry_result(
        "defining-imports",
        &[
            ("sub.lv", "function base() { return 100 }\n"),
            ("a.lv", "import sub\nfunction fact(n) { if n <= 1 { return sub.base() }\nreturn n * fact(n - 1) }\nfunction is_even(n) { if n == 0 { return true }\nreturn is_odd(n - 1) }\nfunction is_odd(n) { if n == 0 { return false }\nreturn is_even(n - 1) }\n"),
            ("main.lv", "from a import fact, is_even\nresult = [fact(3), is_even(10), is_even(7)]\n"),
        ],
    );
    assert_eq!(value.repr(), "[600, true, false]");
}

#[test]
fn function_local_assignment_shadows_import_and_is_function_wide() {
    let (_p, err) = run_project_err(
        "fw-shadow-read",
        &[
            ("a.lv", "x = 1\n"),
            ("main.lv", "from a import x\nfunction f() { y = x\nx = 5\nreturn y }\nresult = f()\n"),
        ],
    );
    assert!(err.contains("local variable 'x' is used before assignment"), "{}", err);

    let value = entry_result(
        "fw-shadow-write",
        &[
            ("a.lv", "x = 1\n"),
            ("main.lv", "from a import x\nfunction f() { x = 5\nreturn x }\nresult = [f(), x]\n"),
        ],
    );
    assert_eq!(value.repr(), "[5, 1]");
}

#[test]
fn captured_bindings_are_read_only() {
    let (_p, err) = run_project_err(
        "captured-mut",
        &[("main.lv", "function make() { xs = [1]\nreturn () => xs.append(2) }\nf = make()\nresult = f()\n")],
    );
    assert!(err.contains("cannot mutate captured binding 'xs'"), "{}", err);
}

#[test]
fn closure_reading_uninitialized_outer_local_errors() {
    let (_p, err) = run_project_err(
        "uninit-captured",
        &[("main.lv", "x = 100\nfunction outer() { f = () => x\nx = 5\nreturn f }\nresult = outer()()\n")],
    );
    assert!(err.contains("local variable 'x' is used before assignment"), "{}", err);
}

#[test]
fn project_root_discovery_nearest_fallback_and_override() {
    let project = TempProject::new("root-nearest-direct");
    project.write("levitas.toml", "");
    project.write("util.lv", "v = \"outer\"\n");
    project.write("mid/levitas.toml", "");
    project.write("mid/util.lv", "v = \"mid\"\n");
    project.write("mid/sub/main.lv", "from util import v\nresult = v\n");
    let mut interp = Interpreter::new();
    interp.run_entry_file(&project.dir.join("mid").join("sub").join("main.lv")).expect("run nested entry");
    assert_eq!(eval(&mut interp, "result").repr(), "\"mid\"");
}

#[test]
fn project_root_fallback_uses_entry_directory() {
    let project2 = TempProject::new("root-fallback2");
    project2.write("util.lv", "v = 8\n");
    project2.write("main.lv", "from util import v\nresult = v\n");
    let mut interp2 = Interpreter::new();
    interp2.run_entry_file(&project2.entry()).expect("run fallback entry");
    assert_eq!(eval(&mut interp2, "result").repr(), "8");

    let project3 = TempProject::new("root-override");
    project3.write("elsewhere/util.lv", "v = 77\n");
    project3.write("entry/util.lv", "v = 1\n");
    project3.write("entry/main.lv", "from util import v\nresult = v\n");
    let mut interp3 = Interpreter::new();
    interp3.set_project_root(project3.dir.join("elsewhere"));
    interp3.run_entry_file(&project3.dir.join("entry").join("main.lv")).expect("run override entry");
    assert_eq!(eval(&mut interp3, "result").repr(), "77");
}

#[test]
fn single_file_without_imports_behaves_as_before() {
    let value = entry_result("single", &[("main.lv", "result = 41 + 1\n")]);
    assert_eq!(value.repr(), "42");
}

#[test]
fn std_segment_resolves_against_native_registry_not_files() {
    let (_p, err) = run_project_err(
        "std-notfound",
        &[
            ("std/math.lv", "v = 999\n"),
            ("main.lv", "import std.math\nresult = math.v\n"),
        ],
    );
    assert!(err.contains("module 'std.math' not found"), "{}", err);

    let project = TempProject::new("native-hook");
    project.write("main.lv", "import custom.values\nresult = values.answer\n");
    let mut interp = Interpreter::new();
    assert!(interp.register_native_module(NativeModule::new("std.foo")).is_err());
    let module = NativeModule::new("custom.values").constant("answer", Value::Number(Number::Int(42)));
    interp.register_native_module(module).expect("register native module");
    interp.run_entry_file(&project.entry()).expect("run with native module");
    assert_eq!(eval(&mut interp, "result").repr(), "42");
}

#[test]
fn repl_imports_persist_and_are_cached_and_read_only() {
    let project = TempProject::new("repl-imports");
    project.write(
        "a.lv",
        "counter = [0]\nx = 33\nfunction bump() { counter[0] += 1\nreturn counter[0] }\n",
    );
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());

    let stmts = parse("import a\n");
    interp.run_repl(&stmts).expect("repl import");
    assert_eq!(eval(&mut interp, "a.x").repr(), "33");
    assert_eq!(eval(&mut interp, "a.bump()").repr(), "1");

    let stmts2 = parse("import a as a2\n");
    interp.run_repl(&stmts2).expect("repl re-import");
    assert_eq!(eval(&mut interp, "a2.bump()").repr(), "2");

    let stmts3 = parse("from a import x\n");
    interp.run_repl(&stmts3).expect("repl from-import");
    assert_eq!(eval(&mut interp, "x").repr(), "33");

    let _ = interp.run_repl(&parse("g = 10\n")).expect("repl assignment");
    assert_eq!(eval(&mut interp, "g + 1").repr(), "11");

    let err = eval_err_msg(&mut interp, "x = 5");
    assert!(err.contains("cannot assign to imported binding 'x'"), "{}", err);
    let err2 = eval_err_msg(&mut interp, "a.x = 5");
    assert!(err2.contains("module 'a' is read-only: cannot assign '.x'"), "{}", err2);
}

#[test]
fn repl_rebinding_existing_import_binding_is_duplicate_error() {
    let project = TempProject::new("repl-dup-rebind");
    project.write("a.lv", "x = 1\n");
    project.write("b.lv", "x = 2\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());

    interp.run_repl(&parse("import a\n")).expect("first import");
    let err = interp.run_repl(&parse("import b as a\n")).expect_err("rebinding a must fail");
    assert!(err.to_string().contains("duplicate import binding 'a'"), "{}", err);
    assert_eq!(eval(&mut interp, "a.x").repr(), "1");

    interp.run_repl(&parse("from a import x\n")).expect("from import");
    let err2 = interp.run_repl(&parse("from b import x\n")).expect_err("rebinding x must fail");
    assert!(err2.to_string().contains("duplicate import binding 'x'"), "{}", err2);
    assert_eq!(eval(&mut interp, "x").repr(), "1");
}

#[test]
fn repl_reimporting_same_binding_is_duplicate_error() {
    let project = TempProject::new("repl-same-reimport");
    project.write("a.lv", "x = 1\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    interp.run_repl(&parse("import a\n")).expect("first import");
    let err = interp.run_repl(&parse("import a\n")).expect_err("second import of same binding must fail");
    assert!(err.to_string().contains("duplicate import binding 'a'"), "{}", err);
}

#[test]
fn repl_failed_import_retry_repeats_module_error_not_internal() {
    let project = TempProject::new("repl-retry-private");
    project.write("b.lv", "counter = [0]\ncounter[0] = 1\n_secret = 9\nfunction bump() { counter[0] += 1\nreturn counter[0] }\n");
    project.write("a.lv", "from b import _secret\nx = 1\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());

    let err1 = interp.run_repl(&parse("import a\n")).expect_err("first attempt must fail");
    assert!(err1.to_string().contains("name '_secret' in module 'b' is private"), "{}", err1);
    let err2 = interp.run_repl(&parse("import a\n")).expect_err("retry must fail the same way");
    assert!(err2.to_string().contains("name '_secret' in module 'b' is private"), "{}", err2);
    assert!(!err2.to_string().contains("internal error"), "{}", err2);

    // b finished initializing during the first attempt and stays cached:
    // importing it directly works and its top level ran exactly once.
    interp.run_repl(&parse("from b import bump\n")).expect("b is cached");
    assert_eq!(eval(&mut interp, "bump()").repr(), "2");
}

#[test]
fn repl_failed_batch_import_can_be_retried() {
    let project = TempProject::new("repl-retry-batch");
    project.write("a.lv", "x = 7\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());

    let err = interp.run_repl(&parse("import a\nimport missingmod\n")).expect_err("batch with missing module must fail");
    assert!(err.to_string().contains("module 'missingmod' not found"), "{}", err);
    assert!(!err.to_string().contains("internal error"), "{}", err);

    interp.run_repl(&parse("import a\n")).expect("retry after failed batch");
    assert_eq!(eval(&mut interp, "a.x").repr(), "7");
}

#[test]
fn repl_missing_from_import_retry_repeats_same_error() {
    let project = TempProject::new("repl-retry-missing-from");
    project.write("a.lv", "x = 1\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    for _ in 0..2 {
        let err = interp.run_repl(&parse("from a import nope\n")).expect_err("missing export must fail");
        assert!(err.to_string().contains("module 'a' has no exported name 'nope'"), "{}", err);
    }
}

#[test]
fn hoisted_imports_are_visible_before_declaration_textually() {
    let value = entry_result(
        "hoisted",
        &[
            ("a.lv", "x = 4\n"),
            ("main.lv", "result = x\nfrom a import x\n"),
        ],
    );
    assert_eq!(value.repr(), "4");
}
#[test]
fn collision_scan_covers_try_catch_and_finally_at_top_level() {
    for (name, main, binding) in [
        ("collide-catch-binding", "from a import e\ntry { throw \"x\" } catch e { }\n", "e"),
        ("collide-try-body", "from a import x\ntry { x = 5 } catch { }\n", "x"),
        ("collide-finally-body", "from a import x\ntry { } finally { x = 5 }\n", "x"),
        ("collide-catch-body", "from a import x\ntry { throw \"x\" } catch { x = 5 }\n", "x"),
    ] {
        let (_p, err) = run_project_err(name, &[("a.lv", "x = 1\ne = 2\n"), ("main.lv", main)]);
        assert!(
            err.contains(&format!("cannot bind import name '{}': already defined in this module", binding)),
            "{}: {}",
            name,
            err
        );
    }

    // A catch binding inside a function is function-local: no collision, and
    // it shadows the import within that function only.
    let value = entry_result(
        "catch-in-fn-no-collide",
        &[
            ("a.lv", "x = 1\n"),
            (
                "main.lv",
                "from a import x\nfunction f() { try { throw \"boom\" } catch x { return x.message } }\nresult = [f(), x]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[\"boom\", 1]");
}

#[test]
fn module_errors_carry_upstream_kinds() {
    // Load-time: missing module is io, dependency parse errors are parse.
    let project = TempProject::new("kind-missing-module");
    project.write("main.lv", "import nope.mod\n");
    let mut interp = Interpreter::new();
    let err = interp.run_entry_file(&project.entry()).expect_err("missing module");
    assert_eq!(err.kind(), "io", "{}", err);
    assert!(err.msg().contains("module 'nope.mod' not found"), "{}", err.msg());

    let project2 = TempProject::new("kind-dep-parse");
    project2.write("main.lv", "import bad\n");
    project2.write("bad.lv", "x = \n");
    let mut interp2 = Interpreter::new();
    let err2 = interp2.run_entry_file(&project2.entry()).expect_err("dep parse error");
    assert_eq!(err2.kind(), "parse", "{}", err2);
    assert!(err2.msg().contains("bad.lv"), "{}", err2.msg());

    // Load-time: circular/duplicate bindings are value errors.
    let project3 = TempProject::new("kind-circular");
    project3.write("main.lv", "import a\n");
    project3.write("a.lv", "import main\n");
    let mut interp3 = Interpreter::new();
    let err3 = interp3.run_entry_file(&project3.entry()).expect_err("circular");
    assert_eq!(err3.kind(), "value", "{}", err3);

    let project4 = TempProject::new("kind-duplicate");
    project4.write("main.lv", "import a\nimport a\n");
    project4.write("a.lv", "x = 1\n");
    let mut interp4 = Interpreter::new();
    let err4 = interp4.run_entry_file(&project4.entry()).expect_err("duplicate");
    assert_eq!(err4.kind(), "value", "{}", err4);
    assert!(err4.msg().contains("duplicate import binding 'a'"), "{}", err4.msg());

    // Init-time: missing from-import name is a key error.
    let project5 = TempProject::new("kind-from-missing");
    project5.write("a.lv", "x = 1\n");
    project5.write("main.lv", "from a import nope\n");
    let mut interp5 = Interpreter::new();
    let err5 = interp5.run_entry_file(&project5.entry()).expect_err("from missing");
    assert_eq!(err5.kind(), "key", "{}", err5);

    // Runtime namespace errors are catchable with proper kinds.
    let value = entry_result(
        "kind-runtime-ns",
        &[
            ("a.lv", "x = 1\n"),
            (
                "main.lv",
                "import a\nseen = []\ntry { print(a.nope) } catch e { seen = [e.kind, e.message] }\ntry { a.x = 9 } catch e { seen = seen + [e.kind, e.message] }\nresult = seen\n",
            ),
        ],
    );
    assert_eq!(
        value.repr(),
        "[\"key\", \"module 'a' has no exported name 'nope'\", \"immutable\", \"module 'a' is read-only: cannot assign '.x'\"]"
    );
}

#[test]
fn try_catch_elif_and_fstrings_inside_modules() {
    let value = entry_result(
        "upstream-in-modules",
        &[
            (
                "a.lv",
                "base = 40\ntry { throw \"inner\" } catch e { recovered = e.message }\nfunction classify(n) { if n < 0 { return \"neg\" } elif n == 0 { return \"zero\" } else { return f\"pos:{n + base}\" } }\nfunction boom() { throw \"from-a\" }\n",
            ),
            (
                "main.lv",
                "import a\nseen = \"\"\ntry { a.boom() } catch e { seen = e.kind + \":\" + e.message }\nresult = [a.recovered, a.classify(0 - 5), a.classify(0), a.classify(2), seen, f\"x={a.base}\"]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[\"inner\", \"neg\", \"zero\", \"pos:42\", \"user:from-a\", \"x=40\"]");
}

#[test]
fn import_inside_try_body_is_parse_error() {
    let err = parse_err("try { import a } catch { }\n");
    assert!(err.contains("'import' is only allowed at the top level"), "{}", err);
}
#[test]
fn multi_line_import_declarations() {
    let value = entry_result(
        "multiline-imports",
        &[
            ("a/b.lv", "x = 1\ny = 2\n"),
            (
                "main.lv",
                "import a.\nb\nfrom a.b\nimport x,\n    y\nresult = [b.x, x, y]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[1, 1, 2]");
}
#[test]
fn bytes_exports_and_imported_mutation_rules() {
    let value = entry_result(
        "bytes-in-module",
        &[
            ("a.lv", "data = b\"hi\"\n"),
            (
                "main.lv",
                "from a import data\nlocal_copy = data.copy()\nlocal_copy.append(33)\nresult = [data.length(), data[0], local_copy.length()]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[2, 104, 3]");

    let (_p, err) = run_project_err(
        "bytes-imported-mutate",
        &[("a.lv", "data = b\"hi\"\n"), ("main.lv", "from a import data\ndata.append(33)\n")],
    );
    assert!(err.contains("cannot mutate imported binding 'data' (read-only)"), "{}", err);
}
#[test]
fn namespaced_and_from_imported_functions_accept_defaults_and_kwargs() {
    let value = entry_result(
        "kwargs-in-modules",
        &[
            ("b.lv", "suffix = \"!!\"\n"),
            (
                "a.lv",
                "from b import suffix\nfunction greet(name, punct = suffix) { return \"hi \" + name + punct }\nfunction named(first, last = \"L\", age = 0) { return [first, last, age] }\n",
            ),
            (
                "main.lv",
                "import a\nfrom a import greet, named\nsuffix = \"ENTRY\"\nresult = [a.greet(\"bob\"), a.greet(\"ada\", punct = \"?\"), greet(\"cy\"), greet(name = \"di\", punct = \".\"), a.named(\"x\", age = 3), named(last = \"Z\", first = \"y\"), named(\"solo\")]\n",
            ),
        ],
    );
    assert_eq!(
        value.repr(),
        "[\"hi bob!!\", \"hi ada?\", \"hi cy!!\", \"hi di.\", [\"x\", \"L\", 3], [\"y\", \"Z\", 0], [\"solo\", \"L\", 0]]"
    );
}

#[test]
fn builtin_export_via_namespace_is_positional_only() {
    let (_p, err) = run_project_err(
        "builtin-ns-kwarg",
        &[
            ("a.lv", "p = print\n"),
            ("main.lv", "import a\na.p(\"x\", bogus = 1)\n"),
        ],
    );
    assert!(err.contains("does not accept keyword arguments"), "{}", err);
    assert!(err.to_string().contains("arity") || err.contains("print()"), "{}", err);
}

#[test]
fn namespaced_function_unexpected_keyword_is_arity_error() {
    let (_p, err) = run_project_err(
        "ns-unexpected-kwarg",
        &[
            ("a.lv", "function f(x) { return x }\n"),
            ("main.lv", "import a\nresult = a.f(1, bogus = 2)\n"),
        ],
    );
    assert!(err.contains("unexpected keyword"), "{}", err);
}
#[test]
fn namespace_attribute_extraction_and_paren_receivers() {
    let value = entry_result(
        "ns-extraction-paren",
        &[
            ("a.lv", "items = [1]\nfunction getx() { return 7 }\n"),
            (
                "main.lv",
                "import a\nf = a.getx\nresult = [type(a.getx), f(), (a.getx)(), a.getx(), type(f)]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[\"function\", 7, 7, 7, \"function\"]");

    // Missing-export extraction errors apply inside parentheses too.
    let (_p, err) = run_project_err(
        "ns-paren-missing",
        &[("a.lv", "x = 1\n"), ("main.lv", "import a\nresult = (a.missing)()\n")],
    );
    assert!(err.contains("has no exported name 'missing'"), "{}", err);

    // A parenthesized exported container is a temporary receiver (SPEC 7.1):
    // mutation is discarded and the frozen export is unchanged.
    let value2 = entry_result(
        "ns-paren-temp",
        &[
            ("a.lv", "items = [1]\n"),
            ("main.lv", "import a\n(a.items).append(9)\nresult = a.items\n"),
        ],
    );
    assert_eq!(value2.repr(), "[1]");
}

#[test]
fn from_imported_functions_with_method_shaped_calls() {
    let value = entry_result(
        "from-imported-method-shaped",
        &[
            (
                "a.lv",
                "function make_list() { return [3, 1] }\nfunction greet(name, punct = \"!\") { return \"hi \" + name + punct }\n",
            ),
            (
                "main.lv",
                "from a import make_list, greet\nxs = make_list()\nxs.append(2)\nxs.sort()\nresult = [xs, make_list().pop(), make_list().length(), greet(\"bob\"), greet(name = \"ada\", punct = \"?\")]\n",
            ),
        ],
    );
    assert_eq!(value.repr(), "[[1, 2, 3], 1, 2, \"hi bob!\", \"hi ada?\"]");
}
#[test]
fn exact_numbers_and_bitwise_across_modules() {
    let value = entry_result(
        "numbers-modules",
        &[
            (
                "a.lv",
                "big = 9007199254740993\none_float = 1.0\nfunction mask(x) { return x & 12 | 3 }\nfunction bits(x) { return ~x & 15 }\nfunction boom() { return 9223372036854775807 + 1 }\n",
            ),
            (
                "main.lv",
                "import a\nfrom a import big, one_float\nseen = \"\"\ntry { a.boom() } catch e { seen = e.kind + \":\" + e.message }\nresult = [big, big == 9007199254740992, big + 1, a.mask(10), a.bits(10), {1: \"int\"}[one_float], seen]\n",
            ),
        ],
    );
    assert_eq!(
        value.repr(),
        "[9007199254740993, false, 9007199254740994, 11, 5, \"int\", \"value:integer overflow\"]"
    );
}
#[test]
fn record_type_exported_and_constructed_via_namespace_and_from_import() {
    let value = entry_result(
        "record-ns-construct",
        &[
            (
                "a.lv",
                "record Point { x, y }\norigin = Point { x: 0, y: 0 }\nfunction make(x, y) { return Point { x: x, y: y } }\n",
            ),
            (
                "main.lv",
                "import a\nfrom a import Point, origin\nresult = [a.Point { x: 1, y: 2 }, Point { x: 1, y: 2 }, origin, a.make(1, 2), a.Point { x: 1, y: 2 } == a.make(1, 2), type(Point { x: 1, y: 2 }), type(a.Point), a.Point == Point]\n",
            ),
        ],
    );
    assert_eq!(
        value.repr(),
        "[Point { x: 1, y: 2 }, Point { x: 1, y: 2 }, Point { x: 0, y: 0 }, Point { x: 1, y: 2 }, true, \"Point\", \"type\", true]"
    );
}

#[test]
fn private_record_type_is_hidden_from_namespace_and_from_imports() {
    let dep = "record _Point { x }\nrecord Public { x }\nsecret = _Point { x: 1 }\n";
    let (_p, err) = run_project_err(
        "record-private-ns",
        &[("a.lv", dep), ("main.lv", "import a\nresult = a._Point\n")],
    );
    assert!(err.contains("name '_Point' in module 'a' is private"), "{}", err);

    let (_p2, err2) = run_project_err(
        "record-private-from",
        &[("a.lv", dep), ("main.lv", "from a import _Point\nresult = 1\n")],
    );
    assert!(err2.contains("name '_Point' in module 'a' is private"), "{}", err2);
}

#[test]
fn exported_record_value_snapshot_is_cow_frozen() {
    let value = entry_result(
        "record-cow-snapshot",
        &[
            (
                "a.lv",
                "record Point { x, y }\np = Point { x: 1, y: 2 }\nfunction bump() { p.x = 99\nreturn p }\n",
            ),
            (
                "main.lv",
                "import a\nfrom a import p\nlocal_copy = p.copy()\nlocal_copy.x = 5\nbumped = a.bump()\nresult = [local_copy, p, a.p, bumped]\n",
            ),
        ],
    );
    assert_eq!(
        value.repr(),
        "[Point { x: 5, y: 2 }, Point { x: 1, y: 2 }, Point { x: 1, y: 2 }, Point { x: 99, y: 2 }]"
    );
}

#[test]
fn namespace_and_imported_record_mutation_errors() {
    let dep = "record Point { x, y }\np = Point { x: 1, y: 2 }\n";
    for (name, main, expected) in [
        ("rec-ns-field-place", "import a\na.p.x = 99\n", "module 'a' is read-only: cannot mutate '.p'"),
        ("rec-ns-assign", "import a\na.p = 5\n", "module 'a' is read-only: cannot assign '.p'"),
        ("rec-ns-type-assign", "import a\na.Point = 5\n", "module 'a' is read-only: cannot assign '.Point'"),
        ("rec-imported-field-place", "from a import p\np.x = 99\n", "cannot mutate imported binding 'p' (read-only)"),
        ("rec-imported-compound", "from a import p\np.x += 1\n", "cannot mutate imported binding 'p' (read-only)"),
    ] {
        let (_p, err) = run_project_err(name, &[("a.lv", dep), ("main.lv", main)]);
        assert!(err.contains(expected), "{}: err={} expected={}", name, err, expected);
    }

    // Record field reads through a namespace export work by value.
    let value = entry_result(
        "rec-ns-field-read",
        &[("a.lv", dep), ("main.lv", "import a\nresult = [a.p.x, a.p.y, type(a.p)]\n")],
    );
    assert_eq!(value.repr(), "[1, 2, \"Point\"]");
}

#[test]
fn record_decl_collides_with_import_binding_and_construction_errors() {
    let (_p, err) = run_project_err(
        "record-collide-import",
        &[
            ("a.lv", "record Point { x }\n"),
            ("main.lv", "from a import Point\nrecord Point { y }\nresult = 1\n"),
        ],
    );
    assert!(err.contains("cannot bind import name 'Point': already defined in this module"), "{}", err);

    let (_p2, err2) = run_project_err(
        "record-ns-unknown-field",
        &[
            ("a.lv", "record Point { x }\n"),
            ("main.lv", "import a\nresult = a.Point { x: 1, z: 2 }\n"),
        ],
    );
    assert!(err2.contains("record Point has no field 'z'"), "{}", err2);

    // A record declaration inside a dependency function is a load-time
    // parse error identifying the dependency file.
    let (_p3, err3) = run_project_err(
        "record-in-dep-fn",
        &[
            ("a.lv", "function f() { record Inner { x }\nreturn 1 }\n"),
            ("main.lv", "import a\nresult = 1\n"),
        ],
    );
    assert!(err3.contains("a.lv"), "{}", err3);
    assert!(err3.contains("record declarations are only allowed at the top level"), "{}", err3);
}