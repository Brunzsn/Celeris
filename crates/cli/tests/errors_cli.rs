use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn write_source(name: &str, source: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("celeris_errors_{}_{}.cel", std::process::id(), name));
    std::fs::write(&path, source).expect("write temp source");
    path
}

fn run_source(name: &str, source: &str) -> (PathBuf, Output) {
    let path = write_source(name, source);
    let output = Command::new(env!("CARGO_BIN_EXE_celeris"))
        .arg(&path)
        .output()
        .expect("run celeris");
    (path, output)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn uncaught_runtime_error_in_file_mode_prints_line_and_exits_1() {
    let (_path, output) = run_source("line", "x = 1\ny = 1 / 0\n");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "Error: line 2: division by zero\n");
}

#[test]
fn uncaught_line_zero_error_prints_no_line_prefix() {
    let (_path, output) = run_source("linezero", "return 1\n");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "Error: 'return' outside a function\n");
}

#[test]
fn uncaught_throw_in_file_mode_prints_line_and_message() {
    let (_path, output) = run_source("throw", "throw \"boom\"\n");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "Error: line 1: boom\n");
}

#[test]
fn caught_try_catch_finally_prints_in_order() {
    let source = "try { print(\"t\"); x = 1 / 0 } catch e { print(\"c\") } finally { print(\"f\") }\n";
    let (_path, output) = run_source("order", source);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "t\nc\nf\n");
    assert_eq!(stderr(&output), "");
}

#[test]
fn parse_error_is_not_caught_by_try() {
    let source = "try { x = } catch e { print(\"caught\") }\n";
    let (path, output) = run_source("parse", source);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(err.contains("expected expression"), "stderr: {}", err);
    assert!(err.starts_with(&format!("{}:", path.display())), "stderr: {}", err);
}

#[test]
fn lex_error_is_not_caught_by_try() {
    let source = "try { x = \"unterminated } catch e { print(\"caught\") }\n";
    let (_path, output) = run_source("lex", source);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(err.contains("unterminated string"), "stderr: {}", err);
}

#[test]
fn exit_is_not_caught_and_finally_does_not_run() {
    let source = "try { exit(3) } catch e { print(\"caught\") } finally { print(\"fin\") }\n";
    let (_path, output) = run_source("exit", source);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(stdout(&output), "");
}

#[test]
fn repl_prints_message_without_line_and_continues_after_error() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_celeris"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn repl");
    {
        let stdin = child.stdin.as_mut().expect("repl stdin");
        stdin.write_all(b"1 / 0\n40 + 2\n").expect("write repl input");
    }
    let output = child.wait_with_output().expect("wait repl");
    assert_eq!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert_eq!(err, "Error: division by zero\n");
    let out = stdout(&output);
    assert!(out.contains("42"), "stdout: {}", out);
}

#[test]
fn repl_runs_multiline_try_catch() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_celeris"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn repl");
    {
        let stdin = child.stdin.as_mut().expect("repl stdin");
        stdin
            .write_all(b"try {\n1 / 0\n} catch e {\nprint(e.kind)\n}\n")
            .expect("write repl input");
    }
    let output = child.wait_with_output().expect("wait repl");
    assert_eq!(output.status.code(), Some(0));
    let out = stdout(&output);
    assert!(out.contains("zero_division"), "stdout: {}", out);
}