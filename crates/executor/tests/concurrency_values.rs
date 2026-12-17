#![forbid(unsafe_code)]

//! Script-level value semantics for task/channel shared handles
//! (SPEC 4.1/4.3/4.4/4.7, 6.7, 10.7). The handles are constructed by a
//! test-only native module only; no script-visible constructors exist
//! until the later std.task/std.channel runtime slices.

use levitas_core::host::{HostContext, NativeModule, NativeResult};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn make_task_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::task(args[0].as_i64()? as u64))
}

fn make_channel_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::channel(args[0].as_i64()? as u64))
}

fn conc_module() -> NativeModule {
    NativeModule::new("myapp.conc")
        .function("make_task", Arity::Exact(1), make_task_fn)
        .function("make_channel", Arity::Exact(1), make_channel_fn)
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-conc-values-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp project");
        TempProject { dir }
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

fn repl_interp(name: &str) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("register bundled modules");
    interp
        .register_native_module(conc_module())
        .expect("register test module");
    interp.set_project_root(project.dir.clone());
    (project, interp)
}

const PRELUDE: &str =
    "from myapp.conc import make_task, make_channel\nt = make_task(7)\nch = make_channel(7)\n";

fn run_value(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

fn err_of(src: &str) -> (String, String) {
    let (_p, mut interp) = repl_interp("err");
    let stmts = parse(&format!("{}{}", PRELUDE, src));
    let e: RuntimeError = interp.run_repl(&stmts).expect_err("script should fail");
    let (kind, msg, _line) = e.into_parts();
    (kind, msg)
}

#[test]
fn task_and_channel_script_basics() {
    let (_p, mut interp) = repl_interp("basics");
    let v = run_value(
        &mut interp,
        &format!(
            r#"
{}alias = t
m = {{t: "tv", ch: "cv"}}
xs = [t]
ys = xs.copy()
[type(t), type(ch), string(t), string(ch), boolean(t), boolean(ch), t == alias, t == t.copy(), ch == ch.copy(), t == make_task(7), ch == make_channel(7), t == ch, m[t], m[ch], [t, ch], t in m, ch in m, ys[0] == t]
"#,
            PRELUDE
        ),
    );
    assert_eq!(
        v.repr(),
        "[\"task\", \"channel\", \"<task>\", \"<channel>\", true, true, true, true, true, false, false, false, \"tv\", \"cv\", [<task>, <channel>], true, true, true]"
    );
}

#[test]
fn task_and_channel_script_errors() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "y = t.foo",
            "type",
            "task has no attribute 'foo' (methods must be called)",
        ),
        (
            "y = ch.foo",
            "type",
            "channel has no attribute 'foo' (methods must be called)",
        ),
        ("y = t.foo()", "type", "task has no method 'foo'"),
        ("y = ch.foo()", "type", "channel has no method 'foo'"),
        ("y = length(t)", "type", "length() of <task> (type task)"),
        ("y = t[0]", "type", "cannot index <task> (type task)"),
        ("y = ch[0]", "type", "cannot index <channel> (type channel)"),
        ("y = t[0:1]", "type", "cannot slice <task> (type task)"),
        ("y = t + 1", "type", "cannot add task and number"),
        ("y = 1 + ch", "type", "cannot add number and channel"),
        ("y = t < 1", "type", "cannot compare task and number"),
        (
            "y = -t",
            "type",
            "operand of '-' must be a number, got task",
        ),
        (
            "y = t & 1",
            "type",
            "bitwise operand must be a number, got task",
        ),
        (
            "y = 1 in t",
            "type",
            "right side of 'in' must be a list, map, string or bytes, got task",
        ),
        (
            "for x in ch { y = x }",
            "type",
            "cannot iterate over channel",
        ),
        ("y = t()", "type", "cannot call value of type task (<task>)"),
        (
            "y = t.sort()",
            "type",
            "sort() must be called on a list, got task",
        ),
        (
            "xs = [t]\nxs.sort()",
            "type",
            "sort() keys must be all numbers, all strings, or all bytes",
        ),
        ("t.foo = 1", "type", "cannot assign '.foo' on task"),
        (
            "t[0] = 1",
            "type",
            "cannot assign index on <task> (type task)",
        ),
    ];
    for (src, kind, msg) in cases {
        assert_eq!(
            err_of(src),
            (kind.to_string(), msg.to_string()),
            "source: {}",
            src
        );
    }
}

#[test]
fn task_and_channel_json_errors_are_catchable_in_scripts() {
    let (_p, mut interp) = repl_interp("json");
    let v = run_value(
        &mut interp,
        &format!(
            r#"
{}from std.json import stringify
result = ""
try {{ stringify(t) }} catch e {{ result = e.kind + ": " + e.message }}
try {{ stringify(ch) }} catch e {{ result = result + "|" + e.kind + ": " + e.message }}
result
"#,
            PRELUDE
        ),
    );
    assert_eq!(
        v,
        Value::str("value: cannot serialize task as JSON|value: cannot serialize channel as JSON")
    );
}
