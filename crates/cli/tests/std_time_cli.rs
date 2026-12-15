#![forbid(unsafe_code)]

//! `std.time` through the CLI binary (SPEC 10.5/13.3): the CLI enables
//! all bundled modules and supplies the lazy std timer driver, so
//! `await sleep(ms)` works and synchronous scripts are unaffected.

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
            "levitas-stdtime-cli-{}-{}-{}",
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

fn run_cli(args: &[&str], stdin_data: Option<&str>) -> Output {
    let exe = env!("CARGO_BIN_EXE_lv");
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn lv");
    if let Some(data) = stdin_data {
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(data.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait lv")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn cli_run_std_time_sleep_and_unix() {
    let project = TempProject::new("run");
    project.write(
        "main.lv",
        "import std.time\nprint(type(time.sleep))\nprint(string(time.sleep))\nprint(time.unix() > 0)\nprint(time.unix_ms() > 0)\nawait time.sleep(20)\nprint(\"slept\")\n",
    );
    let entry = project.entry();
    let out = run_cli(&[entry.to_str().expect("path")], None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out).lines().collect::<Vec<_>>(),
        ["function", "<native std.time.sleep>", "true", "true", "slept"]
    );
}

#[test]
fn cli_run_sync_script_without_sleep() {
    let project = TempProject::new("sync");
    project.write("main.lv", "print(1 + 1)\n");
    let entry = project.entry();
    let out = run_cli(&[entry.to_str().expect("path")], None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "2\n");
}

#[test]
fn cli_repl_std_time_sleep_and_multi_name_imports() {
    // Both REPL entry points wire the lazy timer driver; several
    // names imported in one REPL input all bind (regression pin for
    // the multi-name from-import REPL quirk) across later inputs.
    let input = "from std.math import pi, e\nprint(pi)\nprint(e)\nfrom std.time import sleep, unix_ms\nprint(type(sleep))\nawait sleep(5)\nprint(unix_ms() > 0)\nexit\n";
    let out = run_cli(&[], Some(input));
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("lv 0.1.0"), "{text}");
    assert!(text.contains("3.141592653589793"), "{text}");
    assert!(text.contains("2.718281828459045"), "{text}");
    assert!(text.contains("function"), "{text}");
    assert!(text.contains("true"), "{text}");
    assert_eq!(stderr(&out), "");
}

#[test]
fn cli_test_runs_std_time_sleep() {
    let project = TempProject::new("test");
    project.write(
        "time_test.lv",
        "from std.time import sleep, unix\nawait sleep(5)\nif unix() <= 0 { x = 1 / 0 }\nprint(\"ran\")\n",
    );
    let entry = project.dir.join("time_test.lv");
    let out = run_cli(&["test", entry.to_str().expect("path")], None);
    assert!(out.status.success(), "stdout={} stderr={}", stdout(&out), stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("ok"), "{text}");
    assert!(text.contains("time_test"), "{text}");
    assert!(text.contains("1 passed, 0 failed"), "{text}");
}
