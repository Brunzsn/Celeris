//! Targeted regression tests for #145 (place-resolution plumbing):
//! direct module-global slot paths for bare-receiver method calls
//! and segmented place assignment, single segment-view resolution
//! for local compound assignment, and the exact root/error
//! precedence of the former generic paths (missing vs unassigned
//! vs builtin-only globals, captured mutation, imported and
//! module read-only errors, index/key errors, COW aliasing).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};

fn run_on(interp: &mut Interpreter, source: &str) -> Value {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    match interp.run_repl(&stmts) {
        Ok(Some(v)) => v,
        Ok(None) => Value::None,
        Err(e) => panic!("expected success, got error: {e}\nsource:\n{source}"),
    }
}

fn fresh_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("register bundled modules");
    interp
}

/// Run `source` on a fresh interpreter; return the trailing value's repr.
fn repr_of(source: &str) -> String {
    run_on(&mut fresh_interp(), source).repr()
}

/// Run `source` on a fresh interpreter; format its error exactly.
fn err_of(source: &str) -> String {
    let tokens = lexer::lex(source).expect("lex");
    let stmts = parser::parse(tokens).expect("parse");
    let mut interp = fresh_interp();
    match interp.run_repl(&stmts) {
        Ok(v) => panic!("expected error, got success: {:?}", v.map(|v| v.repr())),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    }
}

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-place-global-{}-{}-{}", std::process::id(), name, n));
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

fn project_err(name: &str, main: &str) -> String {
    let project = TempProject::new(name);
    project.write("a.lv", "items = [1]\nx = 1\n");
    project.write("main.lv", main);
    let mut interp = fresh_interp();
    let e = interp
        .run_entry_file(&project.entry())
        .expect_err("project should fail");
    format!("err:{}:{}:{}", e.kind(), e.msg(), e.line())
}

#[test]
fn global_empty_segment_method_read_write() {
    // Mutating bare-receiver method on a module global (#145 fast path).
    assert_eq!(repr_of("xs = []\nfor i in range(5) { xs.append(i) }\nxs"), "[0, 1, 2, 3, 4]");
    // Non-mutating reads: length/copy run on one owned clone; the
    // global itself is untouched by copy().
    assert_eq!(repr_of("xs = [1, 2, 3]\n[xs.length(), xs.copy()]"), "[3, [1, 2, 3]]");
    // Arguments evaluate exactly once, before the method body runs:
    // bump()'s cell side effect lands before the append completes.
    // (Levitas functions cannot reassign module globals directly, so
    // receiver-after-argument resolution is exercised through the
    // post-argument slot recheck in the fast path instead.)
    assert_eq!(
        repr_of(
            "from std.cell import cell\nbox = cell(0)\nxs = [1]\nfunction bump() { box.set(box.get() + 1); return 2 }\nxs.append(bump())\n[xs, box.get()]"
        ),
        "[[1, 2], 1]"
    );
    // Sort keeps working through its generic path.
    assert_eq!(repr_of("xs = [3, 1, 2]\nxs.sort()\nxs"), "[1, 2, 3]");
    // COW: mutating through one global alias must not leak into the other.
    assert_eq!(repr_of("a = [1]\nb = a\nb.append(2)\n[a, b]"), "[[1], [1, 2]]");
}

#[test]
fn global_segmented_assign_and_method() {
    // Plain and compound indexed writes on a global root.
    assert_eq!(repr_of("s = [0, 0]\ns[1] = 9\ns[0] += 5\ns"), "[5, 9]");
    // Compound dotted write through a global map.
    assert_eq!(repr_of("m = {\"a\": [1]}\nm.a += [2]\nm.a"), "[1, 2]");
    // Plain segmented write creates a missing map key.
    assert_eq!(repr_of("m = {}\nm.k = 7\nm"), "{\"k\": 7}");
    // Segmented receiver method on a global root (generic inner path).
    assert_eq!(repr_of("g = [[1], [2]]\ng[0].append(9)\ng"), "[[1, 9], [2]]");
    // COW through a segmented compound write: the alias keeps the old list.
    assert_eq!(repr_of("a = [[1]]\nb = a\nb[0] += [2]\n[a, b]"), "[[[1]], [[1, 2]]]");
    // Three-segment global method still resolves through the stack views.
    assert_eq!(
        repr_of("d = {\"v\": [1]}\nfor i in range(3) { d = {\"a\": d} }\nd.a.a.a.v.append(2)\nd.a.a.a.v"),
        "[1, 2]"
    );
}

#[test]
fn local_compound_reuses_index_values() {
    // The index expression runs once (its call is compiled before the
    // assign opcode); the compound read and the descend/set share the
    // single resolved index value.
    assert_eq!(
        repr_of(
            "from std.cell import cell\nbox = cell(0)\nfunction idx() { box.set(box.get() + 1); return 0 }\nfunction main() { xs = [10, 20]; xs[idx()] += 5; return [xs, box.get()] }\nmain()"
        ),
        "[[15, 20], 1]"
    );
    assert_eq!(
        repr_of("function main() { xs = [1, 2]; i = 0; xs[i] += 10; xs[i] += 100; return xs }\nmain()"),
        "[111, 2]"
    );
    // Segmented local method receiver.
    assert_eq!(repr_of("function main() { g = [[1]]; g[0].append(2); return g }\nmain()"), "[[1, 2]]");
    // Compound apply error precedes the mutation.
    assert_eq!(
        err_of("function main() { xs = [1]; xs[0] += \"a\"; return xs }\nmain()"),
        "err:type:cannot add number and string:1"
    );
}

#[test]
fn captured_place_mutation_errors() {
    assert_eq!(
        err_of("function make() {\n  xs = [1]\n  f = function() { return xs.append(2) }\n  return f()\n}\nmake()"),
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3"
    );
    // Segmented plain assignment to a captured root.
    assert_eq!(
        err_of("function make() {\n  xs = [1]\n  f = function() { xs[0] = 9 }\n  return f()\n}\nmake()"),
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3"
    );
    // Segmented compound assignment: the old value is read and the
    // binary op applies, then the captured-mutation error fires.
    assert_eq!(
        err_of("function make() {\n  xs = [1]\n  f = function() { xs[0] += 9 }\n  return f()\n}\nmake()"),
        "err:immutable:cannot mutate captured binding 'xs' (captured by value; use a cell):3"
    );
}

#[test]
fn root_resolution_error_precedence() {
    // Missing name: bare method, segmented plain assign, segmented compound.
    assert_eq!(err_of("nope.append(1)"), "err:undefined:undefined variable 'nope':1");
    assert_eq!(err_of("nope[0] = 1"), "err:undefined:undefined variable 'nope':1");
    assert_eq!(err_of("nope[0] += 1"), "err:undefined:undefined variable 'nope':1");
    // Declared-but-unassigned global reports as undefined (not the
    // local uninitialized error), for both method and assign places.
    assert_eq!(err_of("xs.append(1)\nxs = [1]"), "err:undefined:undefined variable 'xs':1");
    assert_eq!(err_of("s[0] = 1\ns = [0]"), "err:undefined:undefined variable 's':1");
    // Builtin-only names keep the undefined-variable mutation errors.
    assert_eq!(err_of("len.append(1)"), "err:undefined:undefined variable 'len':1");
    assert_eq!(err_of("len[0] = 1"), "err:undefined:undefined variable 'len':1");
    assert_eq!(err_of("len[0] += 1"), "err:undefined:undefined variable 'len':1");
    // Index bounds: plain write and compound read report the same error.
    assert_eq!(err_of("s = [1]\ns[5] = 2"), "err:index:index out of bounds: 5 (length 1):2");
    assert_eq!(err_of("s = [1]\ns[5] += 2"), "err:index:index out of bounds: 5 (length 1):2");
    // Compound dotted read on a missing key errors before apply/mutation
    // (plain dotted write above creates the key instead).
    assert_eq!(err_of("m = {}\nm.k += 1"), "err:key:key not found: \"k\":2");
}

#[test]
fn imported_and_module_place_errors() {
    // Imported binding: segmented assign and bare method are read-only.
    assert_eq!(
        project_err("imported-assign", "from a import items\nitems[0] = 9\n"),
        "err:immutable:cannot mutate imported binding 'items' (read-only):2"
    );
    assert_eq!(
        project_err("imported-method", "from a import items\nitems.append(2)\n"),
        "err:immutable:cannot mutate imported binding 'items' (read-only):2"
    );
    // Module namespace value: final-segment assign reports cannot-assign.
    assert_eq!(
        project_err("module-assign", "import a\na.x = 9\n"),
        "err:immutable:module 'a' is read-only: cannot assign '.x':2"
    );
    // Mutating through a module member reports cannot-mutate for the
    // first key segment (taking precedence over the imported error).
    assert_eq!(
        project_err("module-mutate", "import a\na.items.append(9)\n"),
        "err:immutable:module 'a' is read-only: cannot mutate '.items':2"
    );
}