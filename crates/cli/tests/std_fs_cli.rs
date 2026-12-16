#![forbid(unsafe_code)]

//! `std.fs` through the CLI binary (SPEC 10.5): bundled module is
//! enabled by the CLI and `std.fs.stderr` writes to process standard
//! error without touching standard output.

use std::path::PathBuf;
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
            "levitas-stdfs-cli-{}-{}-{}",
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
        std::fs::write(&path, contents).expect("write file");
        path
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_cli(file: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lv"))
        .arg(file)
        .output()
        .expect("run lv")
}

fn lv_path(path: &PathBuf) -> String {
    let mut out = String::from("\"");
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[test]
fn cli_run_std_fs_roundtrip_and_stderr_separation() {
    let project = TempProject::new("run");
    let data = project.dir.join("data.txt");
    let source = format!(
        r#"import std.fs
p = {}
fs.write_text(p, "hello")
print(fs.read_text(p))
fs.stderr("warn", 7)
"#,
        lv_path(&data)
    );
    let entry = project.write("main.lv", &source);
    let out = run_cli(&entry);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "warn 7\n");
    assert_eq!(std::fs::read_to_string(&data).unwrap(), "hello");
}
