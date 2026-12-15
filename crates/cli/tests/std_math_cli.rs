#![forbid(unsafe_code)]

//! `std.math` through the release CLI binary (SPEC 10.5): the CLI enables
//! all bundled modules; `import std.math` and `from std.math import ...`
//! both work, the `std` segment never resolves to a file, and unknown
//! `std.*` modules stay not found.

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
            "celeris-stdmath-cli-{}-{}-{}",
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

fn run_cli(args: &[&str], stdin_data: Option<&str>) -> Output {
    let exe = env!("CARGO_BIN_EXE_celeris");
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn celeris");
    if let Some(data) = stdin_data {
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(data.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait celeris")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn cli_run_import_and_from_import_std_math_over_std_file() {
    let project = TempProject::new("run");
    // Decoy file: the std segment must resolve to the native registry.
    project.write("std/math.cel", "v = 999\npi = 0\n");
    project.write(
        "main.cel",
        "import std.math\nfrom std.math import idiv, divmod, floor, ceil, round, pi, e\nprint(math.pi)\nprint(pi)\nprint(e)\nprint(idiv(-7, 2))\nprint(divmod(-7, 2))\n[q, r] = divmod(7, -2)\nprint(q)\nprint(r)\nprint(floor(2.5))\nprint(ceil(2.5))\nprint(round(-2.5))\nprint(string(math.idiv))\nprint(type(math.idiv))\nprint(string(math))\n",
    );
    let entry = project.entry();
    let out = run_cli(&[entry.to_str().expect("path")], None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out).lines().collect::<Vec<_>>(),
        [
            "3.141592653589793",
            "3.141592653589793",
            "2.718281828459045",
            "-4",
            "[-4, 1]",
            "-4",
            "-1",
            "2",
            "3",
            "-3",
            "<native std.math.idiv>",
            "function",
            "<module std.math>",
        ]
    );
}

#[test]
fn cli_run_subcommand_also_enables_std_math() {
    let project = TempProject::new("runsub");
    project.write(
        "main.cel",
        "from std.math import round\nprint(round(2.5))\nprint(round(-2.5))\n",
    );
    let entry = project.entry();
    let out = run_cli(&["run", entry.to_str().expect("path")], None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out).lines().collect::<Vec<_>>(), ["3", "-3"]);
}

#[test]
fn cli_unknown_std_module_and_missing_export_are_load_errors() {
    let project = TempProject::new("unknown");
    project.write("main.cel", "print(\"before\")\nimport std.nothere\n");
    let entry = project.entry();
    let out = run_cli(&[entry.to_str().expect("path")], None);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "", "no user code runs before load completes");
    assert!(
        stderr(&out).contains("module 'std.nothere' not found"),
        "{}",
        stderr(&out)
    );

    let project2 = TempProject::new("missingexport");
    project2.write("main.cel", "from std.math import sin\nprint(sin(1))\n");
    let entry2 = project2.entry();
    let out2 = run_cli(&[entry2.to_str().expect("path")], None);
    assert_eq!(out2.status.code(), Some(1));
    assert!(
        stderr(&out2).contains("module 'std.math' has no exported name 'sin'"),
        "{}",
        stderr(&out2)
    );

    let project3 = TempProject::new("noextra");
    project3.write("main.cel", "import std.math\nprint(std.math.sqrt(4))\n");
    // `std` alone is not a binding; use the namespace binding instead.
    project3.write("main.cel", "import std.math\nprint(math.sqrt(4))\n");
    let entry3 = project3.entry();
    let out3 = run_cli(&[entry3.to_str().expect("path")], None);
    assert_eq!(out3.status.code(), Some(1));
    assert!(
        stderr(&out3).contains("module 'std.math' has no exported name 'sqrt'"),
        "{}",
        stderr(&out3)
    );
}

#[test]
fn cli_repl_imports_std_math() {
    let project = TempProject::new("repl");
    let root = project.dir.to_str().expect("root").to_string();
    let input =
        "from std.math import idiv, divmod\nprint(idiv(-7, 2))\nprint(divmod(7, -2))\nexit\n";
    let out = run_cli(&["repl", "--root", &root], Some(input));
    assert!(out.status.success(), "stderr={}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("-4"), "stdout: {text}");
    assert!(text.contains("[-4, -1]"), "stdout: {text}");
}
