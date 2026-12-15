#![forbid(unsafe_code)]

//! End-to-end tests for bundled std.json through the CLI binary
//! (SPEC 10.5/10.6): the CLI enables all bundled modules in file mode.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "celeris-std-json-cli-{}-{}-{}",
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
        self.dir.join("main.cel")
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_celeris"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run celeris")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn cli_both_import_forms_spec_example_and_native_precedence() {
    let project = TempProject::new("forms");
    // A filesystem std/json.cel decoy must lose to the bundled module.
    project.write(
        "std/json.cel",
        "function parse(t) { return 999 }\nfunction stringify(v) { return \"decoy\" }\n",
    );
    project.write(
        "main.cel",
        "import std.json\nfrom std.json import parse, stringify\nrecord Point { x, y }\ndata = parse('{\"name\": \"ada\", \"scores\": [1, 2.5, null]}')\nprint(data.name)\nprint(data.scores)\nprint(json.parse(\"true\"))\nprint(stringify(Point { x: 1, y: 2 }))\nprint(string(json))\n",
    );
    let out = run_cli(&[project.entry().to_str().expect("path")]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out).lines().collect::<Vec<_>>(),
        [
            "ada",
            "[1, 2.5, none]",
            "true",
            "{\"x\":1,\"y\":2}",
            "<module std.json>"
        ]
    );
}

#[test]
fn cli_try_catch_exposes_error_kinds() {
    let project = TempProject::new("trycatch");
    project.write(
        "main.cel",
        "from std.json import parse, stringify\ntry { parse(\"[1,\") } catch e { print(e.kind); print(e.message) }\ntry { parse(42) } catch e { print(e.kind) }\ntry { stringify(b\"x\") } catch e { print(e.kind) }\ntry { parse() } catch e { print(e.kind + \": \" + e.message) }\ntry { stringify(v = 1) } catch e { print(e.kind + \": \" + e.message) }\nprint(\"done\")\n",
    );
    let out = run_cli(&[project.entry().to_str().expect("path")]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "parse", "{}", text);
    assert!(lines[1].contains("line 1, column"), "{}", text);
    assert_eq!(lines[2], "type", "{}", text);
    assert_eq!(lines[3], "value", "{}", text);
    assert_eq!(
        lines[4], "arity: parse() expects 1 argument(s), got 0",
        "{}",
        text
    );
    assert_eq!(
        lines[5], "arity: native function std.json.stringify() does not accept keyword arguments",
        "{}",
        text
    );
    assert_eq!(lines[6], "done", "{}", text);
}

#[test]
fn cli_uncaught_parse_error_exits_1_with_position() {
    let project = TempProject::new("uncaught");
    project.write(
        "main.cel",
        "from std.json import parse\nx = parse(\"{bad\")\nprint(x)\n",
    );
    let out = run_cli(&[project.entry().to_str().expect("path")]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(err.contains("Error: line 2:"), "{}", err);
    assert!(err.contains("at line 1, column "), "{}", err);
}

#[test]
fn cli_deep_nesting_is_catchable_never_a_crash() {
    let project = TempProject::new("deep");
    project.write(
        "main.cel",
        "from std.json import parse, stringify\ns = \"\"\nfor i in range(300) { s = s + \"[\" }\ntry { parse(s) } catch e { print(e.kind + \": \" + e.message) }\nv = 0\nfor i in range(257) { v = [v] }\ntry { stringify(v) } catch e { print(e.kind + \": \" + e.message) }\nprint(\"done\")\n",
    );
    let out = run_cli(&[project.entry().to_str().expect("path")]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("parse: JSON nesting is too deep (limit 256)"),
        "{}",
        text
    );
    assert!(
        text.contains("value: JSON nesting is too deep (limit 256)"),
        "{}",
        text
    );
    assert!(text.ends_with("done\n"), "{}", text);
}

#[test]
fn cli_run_subcommand_enables_bundled_modules() {
    let project = TempProject::new("run-subcommand");
    project.write(
        "main.cel",
        "import std.json as js\nprint(js.stringify(js.parse(\"[1,2.0,null]\")))\n",
    );
    let out = run_cli(&["run", project.entry().to_str().expect("path")]);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out).trim(), "[1,2.0,null]");
}

fn run_cli_stdin(args: &[&str], stdin_data: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_celeris"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn celeris");
    {
        let stdin = child.stdin.as_mut().expect("repl stdin");
        stdin.write_all(stdin_data.as_bytes()).expect("write stdin");
    }
    child.wait_with_output().expect("wait celeris")
}

#[test]
fn repl_noarg_and_subcommand_import_std_json_both_forms() {
    // Both REPL entry points (`celeris` with no args and `celeris repl`)
    // must expose bundled std.json (SPEC 10.6: the CLI enables all).
    let input = "from std.json import parse, stringify\nprint(parse(\"[1, 2.5]\"))\nimport std.json\nprint(json.stringify({\"a\": 1}))\nprint(parse == json.parse)\nprint(stringify(parse(\"{\\\"x\\\": 1}\")))\nexit\n";
    let project = TempProject::new("repl-json");
    for args in [
        vec![],
        vec!["repl", "--root", project.dir.to_str().expect("root")],
    ] {
        let out = run_cli_stdin(&args, input);
        assert!(
            out.status.success(),
            "args={:?} stderr={}",
            args,
            stderr(&out)
        );
        let text = stdout(&out);
        assert!(text.contains("[1, 2.5]"), "args={:?} stdout={}", args, text);
        assert!(
            text.contains("{\"a\":1}"),
            "args={:?} stdout={}",
            args,
            text
        );
        assert!(
            text.contains("{\"x\":1}"),
            "args={:?} stdout={}",
            args,
            text
        );
        assert!(
            !stderr(&out).contains("not found"),
            "stderr={}",
            stderr(&out)
        );
    }
}

#[test]
fn repl_also_exposes_std_math() {
    let project = TempProject::new("repl-math");
    let out = run_cli_stdin(
        &["repl", "--root", project.dir.to_str().expect("root")],
        "from std.math import idiv\nprint(idiv(-7, 2))\nimport std.math\nprint(math.floor(2.7))\nprint(math.divmod(7, -2))\nexit\n",
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("-4"), "stdout={}", text);
    assert!(text.contains("[-4, -1]"), "stdout={}", text);
}
