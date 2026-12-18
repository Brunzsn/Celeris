#![forbid(unsafe_code)]

//! `std.process` through the CLI binary (SPEC 10.5): the CLI enables the
//! bundled module; direct-argv execution, shell opt-in, stdin capture,
//! environment/cwd options, binary stdout, timeouts, spawning with streaming
//! pipes, wait/kill/drop, and executable lookup all run against the real
//! `lv` executable as a cross-platform child process.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-stdprocess-cli-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp project");
        TempProject { dir }
    }
    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, contents).expect("write file");
        path
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn lv_path(path: &Path) -> String {
    let mut out = String::from("\"");
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn run_cli(file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lv"))
        .arg(file)
        .output()
        .expect("run lv")
}

fn run_cli_with_env(file: &Path, key: &str, value: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lv"))
        .arg(file)
        .env(key, value)
        .output()
        .expect("run lv")
}

fn assert_ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "lv exited with {:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn cli_direct_argv_and_no_shell() {
    let project = TempProject::new("argv");
    let lv = env!("CARGO_BIN_EXE_lv");
    let helper = project.write("echo_args.lv", "print(args())\n");
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
r = process.run({lv}, [{helper}, "a b", "$HOME", "a&b", "", "two words"])
print(r.exit_code)
print(r.success)
print(r.stdout.decode().trim())
print(r.stderr.decode() == "")
r2 = process.run({lv}, {{"args": [{helper}, "map-option"]}})
print(r2.stdout.decode().trim())
"#,
            lv = lv_path(Path::new(lv)),
            helper = lv_path(&helper)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "0",
            "true",
            "[\"a b\", \"$HOME\", \"a&b\", \"\", \"two words\"]",
            "true",
            "[\"map-option\"]"
        ]
    );
}

#[test]
fn cli_run_capture_env_cwd_stdin_and_errors() {
    let project = TempProject::new("options");
    let lv = env!("CARGO_BIN_EXE_lv");
    let sub = project.dir.join("subdir");
    std::fs::create_dir_all(&sub).expect("subdir");
    let io_helper = project.write(
        "io_helper.lv",
        r#"import std.env
import std.fs
print("out-line")
fs.stderr("err-line")
print("cwd:" + fs.basename(fs.cwd()))
print("var:" + (env.get("LEVITAS_PROC_VAR", "missing")))
print("seed:" + (env.get("LEVITAS_PROC_SEED", "missing")))
print("has_path:" + string(env.has("PATH")))
exit(7)
"#,
    );
    let stdin_helper = project.write(
        "stdin_helper.lv",
        r#"n = integer(args()[0])
for i in range(n) {
  print("got:" + input())
}
"#,
    );
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
lv = {lv}
io = {io_helper}
stdin_helper = {stdin_helper}
sub = {sub}
r = process.run(lv, [io], {{"cwd": sub, "env": {{"LEVITAS_PROC_VAR": "overlay", "LEVITAS_PROC_SEED": "override"}}}})
print([type(r), r.exit_code, r.signal, r.success, r.timed_out, type(r.stdout), type(r.stderr)])
print(r.stdout.decode().trim())
print(r.stderr.decode().trim())
r2 = process.run(lv, [io], {{"cwd": sub, "clear_env": true, "env": {{"LEVITAS_PROC_VAR": "only"}}}})
print(r2.exit_code)
print(r2.stdout.decode().trim())
r3 = process.run(lv, [stdin_helper, "2"], {{"stdin": "alpha\nbeta\n"}})
print(r3.stdout.decode().trim())
r4 = process.run(lv, [stdin_helper, "1"], {{"stdin": bytes("gamma\n")}})
print(r4.stdout.decode().trim())
r5 = process.run(lv, [stdin_helper, "1"], {{"stdin": none}})
print(r5.stdout.decode().trim())
seen = []
try {{ process.run("levitas-no-such-executable-9a1") }} catch e {{ seen.append(e.kind) }}
try {{ process.run(lv, [io], {{"cwd": "definitely-missing-dir-xyz"}}) }} catch e {{ seen.append(e.kind) }}
try {{ process.spawn("levitas-no-such-executable-9a1") }} catch e {{ seen.append(e.kind) }}
print(seen)
"#,
            lv = lv_path(Path::new(lv)),
            io_helper = lv_path(&io_helper),
            stdin_helper = lv_path(&stdin_helper),
            sub = lv_path(&sub),
        ),
    );
    let out = run_cli_with_env(&entry, "LEVITAS_PROC_SEED", "from-parent");
    let stdout = assert_ok(&out);
    assert!(
        stdout.starts_with("[\"ProcessResult\", 7, none, false, false, \"bytes\", \"bytes\"]\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("out-line\ncwd:subdir\nvar:overlay\nseed:override\nhas_path:true\nerr-line\n7\nout-line\ncwd:subdir\nvar:only\nseed:missing\nhas_path:false"),
        "{stdout}"
    );
    assert!(stdout.contains("got:alpha\ngot:beta"), "{stdout}");
    assert!(stdout.contains("got:gamma"), "{stdout}");
    assert!(stdout.contains("got:\n"), "{stdout}");
    assert!(stdout.trim_end().ends_with("[\"io\", \"io\", \"io\"]"), "{stdout}");
}

#[test]
fn cli_non_utf8_stdout_captured_as_bytes() {
    let project = TempProject::new("bytes");
    let raw = project.dir.join("raw.bin");
    std::fs::write(&raw, [0xff, 0x00, 0xfe, 0x41]).expect("write raw");
    #[cfg(windows)]
    let producer = format!(
        "process.run(\"cmd.exe\", [\"/C\", \"type\", {}])",
        lv_path(&raw)
    );
    #[cfg(not(windows))]
    let producer = format!(
        "process.run(\"/bin/cat\", [{}])",
        lv_path(&raw)
    );
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
r = {producer}
print([type(r.stdout), r.stdout == bytes([255, 0, 254, 65]), r.stderr == bytes(""), r.exit_code, r.success])
"#,
            producer = producer
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    assert_eq!(stdout.trim(), "[\"bytes\", true, true, 0, true]");
}

#[test]
fn cli_shell_opt_in_and_check() {
    let project = TempProject::new("shell");
    #[cfg(windows)]
    let command = "echo hi& echo oops 1>&2& exit /b 5";
    #[cfg(not(windows))]
    let command = "printf hi; printf oops >&2; exit 5";
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
r = process.shell({command})
print([r.exit_code, r.success, r.timed_out, r.stdout.decode().trim(), r.stderr.decode().trim()])
seen = []
try {{ process.shell({command}, {{"check": true}}) }} catch e {{ seen.append([e.kind, string(e).contains("exited with status 5")]) }}
print(seen)
"#,
            command = lv_path_string(command)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, ["[5, false, false, \"hi\", \"oops\"]", "[[\"process\", true]]"]);
}

fn lv_path_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[test]
fn cli_timeouts_kill_drop_and_spawn_wait_limits() {
    let project = TempProject::new("timeout");
    let lv = env!("CARGO_BIN_EXE_lv");
    let sleeper = project.write("sleep.lv", "from std.time import sleep\nawait sleep(10000)\n");
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
lv = {lv}
sleeper = {sleeper}
t0 = now()
r = process.run(lv, [sleeper], {{"timeout_ms": 80}})
t1 = now()
print([r.timed_out, r.success, r.exit_code, r.signal, r.stdout == bytes(""), r.stderr == bytes(""), t1 - t0 < 4000])
seen = []
try {{ process.run(lv, [sleeper], {{"timeout_ms": 80, "check": true}}) }} catch e {{ seen.append([e.kind, string(e).contains("timed out")]) }}
print(seen)
t2 = now()
p = process.spawn(lv, [sleeper])
p.kill()
st = p.wait()
p2 = process.spawn(lv, [sleeper])
p2 = none
t3 = now()
print([st.success, st.timed_out, st.exit_code, t3 - t2 < 4000])
p3 = process.spawn(lv, [sleeper])
st3 = p3.wait(80)
print([st3.timed_out, st3.success, st3.exit_code])
p4 = process.spawn(lv, [sleeper])
r4 = p4.wait_with_output(80)
print([r4.timed_out, r4.success, r4.exit_code, r4.stdout == bytes(""), r4.stderr == bytes("")])
"#,
            lv = lv_path(Path::new(lv)),
            sleeper = lv_path(&sleeper)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "[true, false, none, none, true, true, true]");
    assert_eq!(lines[1], "[[\"process\", true]]");
    assert_eq!(
        lines[2],
        if cfg!(windows) {
            "[false, false, 1, true]"
        } else {
            "[false, false, none, true]"
        }
    );
    assert_eq!(lines[3], "[true, false, none]");
    assert_eq!(lines[4], "[true, false, none, true, true]");
}

#[test]
fn cli_spawn_streaming_lines_chunks_and_wait_with_output() {
    let project = TempProject::new("spawn");
    let lv = env!("CARGO_BIN_EXE_lv");
    let interactive = project.write(
        "interactive.lv",
        r#"import std.fs
a = input()
b = input()
print("first:" + a)
print("second:" + b)
fs.stderr("warn")
exit(3)
"#,
    );
    let lines_helper = project.write(
        "lines.lv",
        "print(\"l1\")\nprint(\"l2\")\nprint(\"l3\")\n",
    );
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
lv = {lv}
inter = {interactive}
lines = {lines_helper}
p = process.spawn(lv, [inter])
same = [type(p), string(p).starts_with("<process "), p == p.copy(), p.pid > 0, type(p.stdin), type(p.stdout), type(p.stderr), p.stdin == p.stdin, p.stdout == p.stdout]
p.stdin.write_text("one\n")
p.stdin.write_bytes(bytes("two\n"))
p.stdin.flush()
p.stdin.close()
p.stdin.close()
out = p.stdout.read_text()
p.stdout.close()
err = p.stderr.read_text()
st = p.wait()
print(same)
print(out.trim())
print(err.trim())
print([st.exit_code, st.success, st.timed_out, st.signal, type(st)])
print([p.wait().exit_code, p.kill()])
seen = []
try {{ p.stdin.write_text("x") }} catch e {{ seen.append([e.kind, string(e).contains("stdin")]) }}
try {{ p.stdout.read_text() }} catch e {{ seen.append([e.kind, string(e).contains("stdout")]) }}
print(seen)
p2 = process.spawn(lv, [inter])
p2.stdin.write_text("x\n")
p2.stdin.write_bytes(bytes("y\n"))
r = p2.wait_with_output()
print([type(r), r.exit_code, r.success, r.timed_out, r.stdout.decode().trim(), r.stderr.decode().trim()])
p3 = process.spawn(lv, [lines])
acc = []
for line in p3.stdout.lines() {{
  acc.append(line)
}}
st3 = p3.wait()
print([acc, st3.exit_code])
p4 = process.spawn(lv, [lines])
it = p4.stdout.chunks(4)
parts = []
while true {{
  pair = it.next()
  if not pair[0] {{ break }}
  parts.append(pair[1].decode())
}}
st4 = p4.wait()
print([parts, st4.exit_code])
"#,
            lv = lv_path(Path::new(lv)),
            interactive = lv_path(&interactive),
            lines_helper = lv_path(&lines_helper)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines[0],
        "[\"host\", true, true, true, \"host\", \"host\", \"host\", true, true]"
    );
    assert_eq!(lines[1], "first:one");
    assert_eq!(lines[2], "second:two");
    assert_eq!(lines[3], "warn");
    assert_eq!(lines[4], "[3, false, false, none, \"ProcessStatus\"]");
    assert_eq!(lines[5], "[3, none]");
    assert_eq!(
        lines[6],
        "[[\"host\", true], [\"host\", true]]"
    );
    assert_eq!(
        lines[7],
        "[\"ProcessResult\", 3, false, false, \"first:x\\nsecond:y\", \"warn\"]"
    );
    assert_eq!(lines[8], "[[\"l1\", \"l2\", \"l3\"], 0]");
    assert_eq!(lines[9], "[[\"l1\\nl\", \"2\\nl3\", \"\\n\"], 0]");
}

#[test]
fn cli_which_pid_and_validation_errors() {
    let project = TempProject::new("which");
    let lv = env!("CARGO_BIN_EXE_lv");
    let shell_name = if cfg!(windows) { "cmd" } else { "sh" };
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
lv = {lv}
print([process.which(lv) == lv, process.which({shell}) != none, process.which("levitas-no-such-executable-9a1") == none, process.pid() > 0])
seen = []
try {{ process.run("x", [], {{"check": "yes"}}) }} catch e {{ seen.append(e.kind) }}
try {{ process.spawn("x", [], {{"stdout": "weird"}}) }} catch e {{ seen.append(e.kind) }}
try {{ process.run("x", [], {{"args": ["a"], "nope": 1}}) }} catch e {{ seen.append(e.kind) }}
print(seen)
"#,
            lv = lv_path(Path::new(lv)),
            shell = lv_path_string(shell_name)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, ["[true, true, true, true]", "[\"type\", \"value\", \"value\"]"]);
}

#[test]
fn cli_run_captures_large_stdout_and_stderr_without_deadlock() {
    let project = TempProject::new("large");
    let lv = env!("CARGO_BIN_EXE_lv");
    let helper = project.write(
        "big.lv",
        r#"import std.fs
for i in range(3000) {
  print("0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
  fs.stderr("0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
}
"#,
    );
    let entry = project.write(
        "main.lv",
        &format!(
            r#"import std.process
r = process.run({lv}, [{helper}])
print([r.exit_code, r.success, length(r.stdout), length(r.stderr), r.stdout == r.stderr])
"#,
            lv = lv_path(Path::new(lv)),
            helper = lv_path(&helper)
        ),
    );
    let out = run_cli(&entry);
    let stdout = assert_ok(&out);
    assert_eq!(stdout.trim(), "[0, true, 189000, 189000, true]");
}
