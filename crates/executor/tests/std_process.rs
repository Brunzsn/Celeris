#![forbid(unsafe_code)]

//! Bundled `std.process` (SPEC 10.5): namespace/validation rules, direct-argv
//! execution with captured bytes output, shell opt-in, timeouts, executable
//! lookup, and streaming child handles. The CLI test binary covers deeper
//! interactive cases using the `lv` binary itself as a cross-platform child.

use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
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
            "levitas-stdprocess-{}-{}-{}",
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

fn fresh_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp
}

fn eval(interp: &mut Interpreter, src: &str) -> Value {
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

fn lv_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn lv_list(items: &[&str]) -> String {
    let inner: Vec<String> = items.iter().map(|item| lv_string(item)).collect();
    format!("[{}]", inner.join(", "))
}

/// A command that prints `out` on stdout, `err` on stderr, and exits 7.
fn output_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "echo out& echo err 1>&2& exit /b 7".to_string(),
            ],
        )
    }
    #[cfg(not(windows))]
    {
        (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "printf out; printf err >&2; exit 7".to_string(),
            ],
        )
    }
}

fn exit_command(code: i32) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), format!("exit /b {}", code)],
        )
    }
    #[cfg(not(windows))]
    {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), format!("exit {}", code)],
        )
    }
}

fn long_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "ping -n 8 127.0.0.1 > NUL".to_string(),
            ],
        )
    }
    #[cfg(not(windows))]
    {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), "sleep 8".to_string()],
        )
    }
}

fn lines_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "echo one& echo two& exit /b 4".to_string(),
            ],
        )
    }
    #[cfg(not(windows))]
    {
        (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "printf 'one\\ntwo\\n'; exit 4".to_string(),
            ],
        )
    }
}

fn run_errors(header: &str, snippets: &[&str]) -> Vec<(String, String)> {
    let mut interp = fresh_interp();
    run_ok(&mut interp, header);
    let mut src = String::from("seen = []\n");
    for snippet in snippets {
        src.push_str(&format!(
            "try {{ {snippet} }} catch e {{ seen.append([e.kind, e.message]) }}\n"
        ));
    }
    src.push_str("seen\n");
    let value = eval(&mut interp, &src);
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::List(pair) => match (pair.first(), pair.get(1)) {
                    (Some(Value::Str(k)), Some(Value::Str(m))) => {
                        ((**k).to_owned(), (**m).to_owned())
                    }
                    _ => panic!("expected [kind, message], got {}", item.repr()),
                },
                _ => panic!("expected pair, got {}", item.repr()),
            })
            .collect(),
        other => panic!("expected list, got {}", other.repr()),
    }
}

fn kinds_and_messages(pairs: &[(String, String)]) -> Vec<(&str, &str)> {
    pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect()
}

#[test]
fn namespace_exports_and_read_only_rules() {
    let mut interp = fresh_interp();
    let value = eval(
        &mut interp,
        "import std.process\nfrom std.process import run as run2, spawn as spawn2\n[type(process), string(process), type(process.run), string(process.run), type(process.shell), string(process.shell), type(process.spawn), string(process.spawn), type(process.which), string(process.which), type(process.pid), string(process.pid), process.run == run2, process.spawn == spawn2]\n",
    );
    assert_eq!(
        value.repr(),
        "[\"module\", \"<module std.process>\", \"function\", \"<native std.process.run>\", \"function\", \"<native std.process.shell>\", \"function\", \"<native std.process.spawn>\", \"function\", \"<native std.process.which>\", \"function\", \"<native std.process.pid>\", true, true]"
    );

    let pairs = run_errors(
        "import std.process",
        &[
            "process.run = 1",
            "x = process.nosuch",
            "x = process._hidden",
            "x = process.all",
            "x = process.unset",
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(seen[0].0, "immutable");
    assert!(
        seen[0].1.contains("module 'std.process' is read-only"),
        "{:?}",
        seen[0]
    );
    assert_eq!(seen[1].0, "key");
    assert!(seen[1].1.contains("no exported name 'nosuch'"), "{:?}", seen[1]);
    assert_eq!(seen[2], ("value", "name '_hidden' in module 'std.process' is private"));
    assert_eq!(seen[3].0, "key");
    assert_eq!(seen[4].0, "key");
}

#[test]
fn validation_errors_are_catchable_and_typed() {
    let pairs = run_errors(
        "import std.process",
        &[
            r#"x = process.run(1)"#,
            r#"x = process.run("")"#,
            r#"x = process.run("cmd\0")"#,
            r#"x = process.run("cmd", "arg")"#,
            r#"x = process.run("cmd", [1])"#,
            r#"x = process.run("cmd", ["a\0b"])"#,
            r#"x = process.run("cmd", {}, 1)"#,
            r#"x = process.run("cmd", [], {"nope": 1})"#,
            r#"x = process.run("cmd", [], {"cwd": 1})"#,
            r#"x = process.run("cmd", [], {"cwd": ""})"#,
            r#"x = process.run("cmd", [], {"clear_env": 1})"#,
            r#"x = process.run("cmd", [], {"env": []})"#,
            r#"x = process.run("cmd", [], {"env": {"K": 1}})"#,
            r#"x = process.run("cmd", [], {"env": {"A=B": "v"}})"#,
            r#"x = process.run("cmd", [], {"env": {"K": "a\0b"}})"#,
            r#"x = process.run("cmd", [], {"stdin": 1})"#,
            r#"x = process.run("cmd", [], {"timeout_ms": -1})"#,
            r#"x = process.run("cmd", [], {"timeout_ms": 1.5})"#,
            r#"x = process.run("cmd", [], {"check": 1})"#,
            r#"x = process.run("cmd", ["a"], {"args": ["b"]})"#,
            r#"x = process.run("cmd", [], {"stdout": "pipe"})"#,
            r#"x = process.shell("")"#,
            r#"x = process.shell("echo hi", [])"#,
            r#"x = process.spawn("cmd", [], {"stdout": "weird"})"#,
            r#"x = process.spawn("cmd", [], {"timeout_ms": 1})"#,
            r#"x = process.which(1)"#,
            r#"x = process.which("")"#,
            r#"x = process.pid(1)"#,
            r#"process.run(program = "cmd")"#,
            r#"process.pid(x = 1)"#,
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(
        seen,
        [
            ("type", "run() program must be a string, got number"),
            ("value", "run() program must not be empty"),
            ("value", "run() program must not contain a NUL character"),
            ("type", "run() args must be a list, got string"),
            ("type", "run() args[0] must be a string, got number"),
            ("value", "run() args[0] must not contain a NUL character"),
            ("type", "run() options must be a map, got number"),
            ("value", "run() unknown option 'nope'"),
            ("type", "run() option 'cwd' must be a string, got number"),
            ("value", "run() option 'cwd' must not be empty"),
            ("type", "run() option 'clear_env' must be a bool, got number"),
            ("type", "run() option 'env' must be a map, got list"),
            ("type", "run() option 'env' value for 'K' must be a string, got number"),
            ("value", "run() option 'env' name must not contain '='"),
            ("value", "run() option 'env' value must not contain a NUL character"),
            ("type", "run() option 'stdin' must be a string, bytes, or none, got number"),
            ("value", "run() timeout_ms must not be negative"),
            ("type", "run() timeout_ms must be an integer"),
            ("type", "run() option 'check' must be a bool, got number"),
            ("value", "run() args cannot be given both positionally and in options"),
            ("value", "run() unknown option 'stdout'"),
            ("value", "shell() command must not be empty"),
            ("type", "shell() options must be a map, got list"),
            ("value", "spawn() option 'stdout' must be \"pipe\", \"inherit\", or \"null\""),
            ("value", "spawn() unknown option 'timeout_ms'"),
            ("type", "which() program must be a string, got number"),
            ("value", "which() program must not be empty"),
            ("arity", "pid() expects 0 argument(s), got 1"),
            ("arity", "native function std.process.run() does not accept keyword arguments"),
            ("arity", "native function std.process.pid() does not accept keyword arguments"),
        ]
    );
}

#[test]
fn arity_errors() {
    let pairs = run_errors(
        "import std.process",
        &[
            "x = process.run()",
            "x = process.run(\"a\", [], {}, 1)",
            "x = process.shell()",
            "x = process.shell(\"a\", {}, 1)",
            "x = process.spawn()",
            "x = process.spawn(\"a\", [], {}, 1)",
            "x = process.which()",
            "x = process.which(\"a\", \"b\")",
            "x = process.pid(1)",
        ],
    );
    let seen = kinds_and_messages(&pairs);
    assert_eq!(
        seen,
        [
            ("arity", "run() expects 1 or 2 or 3 argument(s), got 0"),
            ("arity", "run() expects 1 or 2 or 3 argument(s), got 4"),
            ("arity", "shell() expects 1 or 2 argument(s), got 0"),
            ("arity", "shell() expects 1 or 2 argument(s), got 3"),
            ("arity", "spawn() expects 1 or 2 or 3 argument(s), got 0"),
            ("arity", "spawn() expects 1 or 2 or 3 argument(s), got 4"),
            ("arity", "which() expects 1 argument(s), got 0"),
            ("arity", "which() expects 1 argument(s), got 2"),
            ("arity", "pid() expects 0 argument(s), got 1"),
        ]
    );
}

#[test]
fn run_captures_bytes_status_and_supports_check() {
    let (program, args) = output_command();
    let mut src = String::from("import std.process\n");
    src.push_str(&format!(
        "r = process.run({}, {})\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    ));
    src.push_str(
        "[type(r), r.exit_code, r.signal, r.success, r.timed_out, type(r.stdout), r.stdout.decode(), type(r.stderr), r.stderr.decode()]\n",
    );
    let mut interp = fresh_interp();
    let value = eval(&mut interp, &src);
    let rendered = value.repr();
    let expected_stdout = if cfg!(windows) { "out\r\n" } else { "out" };
    let expected_stderr = if cfg!(windows) { "err \r\n" } else { "err" };
    assert_eq!(
        rendered,
        format!(
            "[\"ProcessResult\", 7, none, false, false, \"bytes\", {}, \"bytes\", {}]",
            lv_string(expected_stdout),
            lv_string(expected_stderr)
        )
    );

    // check: true raises a catchable kind "process" error on non-zero exit.
    let with_check = format!(
        "import std.process\nseen = []\ntry {{ process.run({}, {}, {{\"check\": true}}) }} catch e {{ seen.append([e.kind, e.message]) }}\nseen\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp2 = fresh_interp();
    let err = eval(&mut interp2, &with_check);
    match err {
        Value::List(items) => match items.first() {
            Some(Value::List(pair)) => {
                assert_eq!(pair[0], Value::str("process"));
                assert!(string_of(&pair[1]).contains("exited with status 7"));
            }
            other => panic!("expected pair, got {:?}", other),
        },
        other => panic!("expected list, got {}", other.repr()),
    }

    // A zero exit is success and check: true does not raise.
    let (ok_program, ok_args) = exit_command(0);
    let ok_src = format!(
        "import std.process\nr = process.run({}, {}, {{\"check\": true}})\n[r.success, r.exit_code, r.timed_out]\n",
        lv_string(&ok_program),
        lv_list(&ok_args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp3 = fresh_interp();
    // Passing positional args plus options works when options do not repeat args.
    assert_eq!(eval(&mut interp3, &ok_src).repr(), "[true, 0, false]");
}

fn string_of(value: &Value) -> String {
    match value {
        Value::Str(s) => (**s).to_owned(),
        other => panic!("expected string, got {}", other.repr()),
    }
}

#[test]
fn shell_opt_in_and_timeout_kill() {
    #[cfg(windows)]
    let (command, expected_out, expected_err, code) =
        ("echo hi& echo oops 1>&2& exit /b 5", "hi\r\n", "oops \r\n", 5);
    #[cfg(not(windows))]
    let (command, expected_out, expected_err, code) =
        ("printf hi; printf oops >&2; exit 5", "hi", "oops", 5);
    let mut src = format!(
        "import std.process\nr = process.shell({})\n[r.exit_code, r.success, r.timed_out, r.stdout.decode(), r.stderr.decode()]\n",
        lv_string(command)
    );
    let mut interp = fresh_interp();
    let value = eval(&mut interp, &src);
    assert_eq!(
        value.repr(),
        format!(
            "[{}, false, false, {}, {}]",
            code,
            lv_string(expected_out),
            lv_string(expected_err)
        )
    );

    // Timeout returns a result with timed_out true, no exit code, and kills.
    let (program, args) = long_command();
    let mut interp2 = fresh_interp();
    let timeout_src = format!(
        "import std.process\nt0 = now()\nr = process.run({}, {}, {{\"timeout_ms\": 80}})\nt1 = now()\n[r.timed_out, r.success, r.exit_code, r.signal, t1 - t0 < 4000]\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let value = eval(&mut interp2, &timeout_src);
    match value {
        Value::List(items) => {
            assert_eq!(items[0], Value::Bool(true));
            assert_eq!(items[1], Value::Bool(false));
            assert_eq!(items[2], Value::None);
            assert_eq!(items[4], Value::Bool(true), "timeout must return promptly");
        }
        other => panic!("expected list, got {}", other.repr()),
    }
    src.clear();
}

#[test]
fn which_pid_and_lookup_edges() {
    let mut interp = fresh_interp();
    let shell_name = if cfg!(windows) { "cmd" } else { "sh" };
    let src = format!(
        "import std.process\nw = process.which({})\nm = process.which(\"levitas-no-such-executable-7f3a\")\np = process.pid()\n[type(w), w != none, m, p > 0]\n",
        lv_string(shell_name)
    );
    let value = eval(&mut interp, &src);
    match value {
        Value::List(items) => {
            assert_eq!(items[0], Value::str("string"));
            assert_eq!(items[1], Value::Bool(true));
            assert_eq!(items[2], Value::None);
            assert_eq!(items[3], Value::Bool(true));
        }
        other => panic!("expected list, got {}", other.repr()),
    }
}

#[test]
fn spawn_streaming_wait_and_wait_with_output() {
    let (program, args) = lines_command();
    let mut src = String::from("import std.process\n");
    src.push_str(&format!(
        "p = process.spawn({}, {})\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    ));
    src.push_str(
        "same = [p == p.copy(), type(p), type(p.stdout), p.stdout == p.stdout, p.pid > 0, p.stdin != none]\n         l1 = p.stdout.read_line()\nl2 = p.stdout.read_line()\nl3 = p.stdout.read_line()\n         st = p.wait()\n[p.stdout, l1, l2, l3, type(st), st.exit_code, st.success, st.timed_out, same, string(p)]\n",
    );
    let mut interp = fresh_interp();
    let value = eval(&mut interp, &src);
    match value {
        Value::List(items) => {
            assert_eq!(string_of(&items[1]), "one");
            assert_eq!(string_of(&items[2]), "two");
            // The third line read hits EOF and reports none.
            assert_eq!(items[3], Value::None);
            assert_eq!(items[4], Value::str("ProcessStatus"));
            assert_eq!(items[5], Value::int(4));
            assert_eq!(items[6], Value::Bool(false));
            assert_eq!(items[7], Value::Bool(false));
        }
        other => panic!("expected list, got {}", other.repr()),
    }

    // wait_with_output on a fresh spawned child closes stdin, drains both
    // pipes concurrently, and returns a ProcessResult.
    let mut src2 = String::from("import std.process\n");
    src2.push_str(&format!(
        "p = process.spawn({}, {})\nr = p.wait_with_output()\n[type(r), r.exit_code, r.success, r.timed_out, r.stdout.decode(), r.stderr.decode()]\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    ));
    let mut interp2 = fresh_interp();
    let value2 = eval(&mut interp2, &src2);
    let expected_out = if cfg!(windows) { "one\r\ntwo\r\n" } else { "one\ntwo\n" };
    match value2 {
        Value::List(items) => {
            assert_eq!(items[0], Value::str("ProcessResult"));
            assert_eq!(items[1], Value::int(4));
            assert_eq!(items[2], Value::Bool(false));
            assert_eq!(items[3], Value::Bool(false));
            assert_eq!(string_of(&items[4]), expected_out);
            assert_eq!(string_of(&items[5]), "");
        }
        other => panic!("expected list, got {}", other.repr()),
    }

    // Explicitly piping stdout and stderr to inherited/null modes yields
    // none for those stream properties.
    let (exit_program, exit_args) = exit_command(0);
    let mut src3 = format!(
        "import std.process\np = process.spawn({}, {}, {{\"stdin\": \"null\", \"stdout\": \"null\", \"stderr\": \"null\"}})\nst = p.wait()\n[p.stdin, p.stdout, p.stderr, st.exit_code, st.success]\n",
        lv_string(&exit_program),
        lv_list(&exit_args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp3 = fresh_interp();
    let value3 = eval(&mut interp3, &src3);
    assert_eq!(value3.repr(), "[none, none, none, 0, true]");
    src3.clear();
}

#[test]
fn spawn_kill_wait_timeout_and_closed_handles() {
    let (program, args) = long_command();
    let src = format!(
        "import std.process\np = process.spawn({}, {})\np.kill()\np.kill()\nst = p.wait()\n[st.success, st.timed_out, st.exit_code, st.signal]\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp = fresh_interp();
    let value = eval(&mut interp, &src);
    match value {
        Value::List(items) => {
            assert_eq!(items[0], Value::Bool(false));
            assert_eq!(items[1], Value::Bool(false));
            // Unix reports a signal and no code; Windows reports a nonzero code.
            assert!(items[2] != Value::int(0) || items[3] != Value::None);
        }
        other => panic!("expected list, got {}", other.repr()),
    }

    // wait(timeout_ms) kills and reports timed_out.
    let mut src2 = format!(
        "import std.process\nt0 = now()\np = process.spawn({}, {})\nst = p.wait(80)\nt1 = now()\n[st.timed_out, st.success, st.exit_code, t1 - t0 < 4000]\n",
        lv_string(&program),
        lv_list(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp2 = fresh_interp();
    let value2 = eval(&mut interp2, &src2);
    match value2 {
        Value::List(items) => {
            assert_eq!(items[0], Value::Bool(true));
            assert_eq!(items[1], Value::Bool(false));
            assert_eq!(items[2], Value::None);
            assert_eq!(items[3], Value::Bool(true));
        }
        other => panic!("expected list, got {}", other.repr()),
    }
    src2.clear();

    // Operations on a closed stream handle raise kind "host"; close is idempotent.
    let (exit_program, exit_args) = exit_command(0);
    let mut src3 = format!(
        "import std.process\np = process.spawn({}, {})\ninp = p.stdin\nout = p.stdout\nout.close()\ninp.close()\ninp.close()\nseen = []\ntry {{ out.read_text() }} catch e {{ seen.append([e.kind, string(e)]) }}\ntry {{ inp.write_text(\"x\") }} catch e {{ seen.append([e.kind, string(e)]) }}\nseen\n",
        lv_string(&exit_program),
        lv_list(&exit_args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
    );
    let mut interp3 = fresh_interp();
    let value3 = eval(&mut interp3, &src3);
    match value3 {
        Value::List(items) => {
            assert_eq!(items.len(), 2);
            for item in items.iter() {
                match item {
                    Value::List(pair) => {
                        assert_eq!(pair[0], Value::str("host"));
                        assert!(!string_of(&pair[1]).is_empty());
                    }
                    other => panic!("expected pair, got {}", other.repr()),
                }
            }
        }
        other => panic!("expected list, got {}", other.repr()),
    }
    src3.clear();
}

#[test]
fn bare_interpreter_does_not_find_std_process() {
    let project = TempProject::new("bare");
    project.write("std/process.lv", "v = 999\nrun = 0\n");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    let stmts = parse("import std.process\n");
    let e = interp.run_repl(&stmts).expect_err("std.process must not resolve");
    assert_eq!(e.kind(), "io");
    assert!(e.msg().contains("module 'std.process' not found"), "{}", e.msg());
}

#[test]
fn bundled_registration_is_lazy_and_enables_std_process() {
    let project = TempProject::new("entry");
    project.write("std/process.lv", "v = 999\nrun = 0\n");
    project.write(
        "main.lv",
        "import std.process\nfrom std.process import run, spawn, pid\nresult = [process.run == run, process.spawn == spawn, process.pid == pid, type(process), string(process)]\n",
    );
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
    assert_eq!(
        v.repr(),
        "[true, true, true, \"module\", \"<module std.process>\"]"
    );
    // Registration alone does not install script bindings.
    let mut fresh = Interpreter::new();
    fresh.register_bundled_modules().expect("register bundled");
    let stmts = parse("process\n");
    let e = fresh.run_repl(&stmts).expect_err("process is not a builtin");
    assert_eq!(e.kind(), "undefined");
}
