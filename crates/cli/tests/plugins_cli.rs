#![forbid(unsafe_code)]

//! CLI integration tests for dynamic native plugin loading (SPEC 10.8).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn plugin_filename(module: &str) -> String {
    if cfg!(windows) {
        format!("{module}.dll")
    } else if cfg!(target_os = "macos") {
        format!("lib{module}.dylib")
    } else {
        format!("lib{module}.so")
    }
}

fn fixture_library() -> PathBuf {
    static ARTIFACT: OnceLock<PathBuf> = OnceLock::new();
    ARTIFACT
        .get_or_init(|| {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir.parent().expect("crates").parent().expect("workspace").to_path_buf();
            let exe = std::env::current_exe().expect("current test exe");
            let profile_dir = exe
                .ancestors()
                .skip(1)
                .find(|ancestor| {
                    matches!(
                        ancestor.file_name().and_then(|name| name.to_str()),
                        Some("debug") | Some("release")
                    )
                })
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| {
                    let fallback = if cfg!(debug_assertions) { "debug" } else { "release" };
                    let base = std::env::var_os("CARGO_TARGET_DIR")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| workspace_root.join("target"));
                    base.join(fallback)
                });
            let target_root = profile_dir.parent().expect("target root").to_path_buf();
            let profile = profile_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("debug")
                .to_string();
            let artifact = profile_dir.join(plugin_filename("lvtestplugin"));
            if !artifact.is_file() {
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let mut cmd = Command::new(cargo);
                cmd.arg("build")
                    .arg("-p")
                    .arg("levitas-plugin-fixture")
                    .current_dir(&workspace_root)
                    .env("CARGO_TARGET_DIR", &target_root);
                if profile == "release" {
                    cmd.arg("--release");
                }
                let status = cmd.status().expect("run cargo build for fixture plugin");
                assert!(status.success(), "fixture plugin build failed");
            }
            assert!(artifact.is_file(), "fixture artifact missing: {}", artifact.display());
            artifact
        })
        .clone()
}

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-plugin-cli-{}-{}-{}",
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
    fn install_fixture(&self, module_name: &str) {
        let dest = self.dir.join("src").join(plugin_filename(module_name));
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).expect("create src");
        }
        std::fs::copy(fixture_library(), dest).expect("copy fixture plugin");
    }
    fn write_fixture_bytes(&self, rel: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::copy(fixture_library(), path).expect("copy fixture bytes");
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_cli(args: &[&str], cwd: &Path, stdin_data: Option<&str>) -> Output {
    let exe = env!("CARGO_BIN_EXE_lv");
    let mut command = Command::new(exe);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn lv");
    if let Some(data) = stdin_data {
        child.stdin.as_mut().expect("stdin").write_all(data.as_bytes()).expect("write stdin");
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
fn cli_loads_plugins_from_project_src_by_default_and_honors_no_plugins() {
    let project = TempProject::new("default");
    project.write("main.lv", "import lvtestplugin\nprint(lvtestplugin.add(20, 22))\n");
    project.install_fixture("lvtestplugin");

    // Explicit run command: enabled by default.
    let out = run_cli(&["run", "main.lv"], &project.dir, None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "42\n");

    // 0.1.0-compatible shorthand: enabled by default.
    let out = run_cli(&["main.lv"], &project.dir, None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "42\n");

    // --no-plugins opts out for the shorthand and for run.
    let out = run_cli(&["--no-plugins", "main.lv"], &project.dir, None);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("module 'lvtestplugin' not found"), "{}", stderr(&out));

    let out = run_cli(&["run", "--no-plugins", "main.lv"], &project.dir, None);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("module 'lvtestplugin' not found"), "{}", stderr(&out));

    // Search dir is project-root relative, never CWD: running from elsewhere
    // with an absolute entry path still finds <entry-root>/src.
    let entry = project.dir.join("main.lv");
    let elsewhere = std::env::temp_dir();
    let out = run_cli(&[entry.to_str().expect("entry path")], &elsewhere, None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "42\n");
}

#[test]
fn cli_plugin_errors_are_catchable_and_panics_become_host_errors() {
    let project = TempProject::new("errors");
    project.install_fixture("lvtestplugin");
    project.write(
        "main.lv",
        "import lvtestplugin\n\
         try { lvtestplugin.fail() } catch e { print(e.kind + \"|\" + e.message) }\n\
         try { lvtestplugin.panic_export() } catch e { print(e.kind + \"|\" + e.message) }\n\
         f = function(x) { return x + 1 }\n\
         print(lvtestplugin.call_with_script(f, 41))\n",
    );
    let out = run_cli(&["run", "main.lv"], &project.dir, None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "value|plugin failure\nhost|native plugin panicked\n42\n");
}

#[test]
fn cli_plugin_load_and_descriptor_errors_abort_before_user_code() {
    // Corrupt library file.
    let project = TempProject::new("badlib");
    project.write("main.lv", "print(\"before\")\nimport lvtestplugin\n");
    project.write("src/lvtestplugin.dll", "definitely not a shared library");
    let out = run_cli(&["run", "main.lv"], &project.dir, None);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(
        stderr(&out).contains("cannot load native module 'lvtestplugin'"),
        "{}",
        stderr(&out)
    );

    // Library built for lvtestplugin but imported under another name.
    let project = TempProject::new("mismatch");
    project.write("main.lv", "print(\"before\")\nimport other\n");
    project.write_fixture_bytes(&format!("src/{}", plugin_filename("other")));
    let out = run_cli(&["run", "main.lv"], &project.dir, None);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(
        stderr(&out).contains("native module 'other' descriptor declares module name 'lvtestplugin'"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn cli_test_runner_enables_plugins_by_default_and_accepts_no_plugins() {
    let project = TempProject::new("runner");
    project.install_fixture("lvtestplugin");
    project.write("sample_test.lv", "import lvtestplugin\nprint(lvtestplugin.add(1, 2))\n");
    let out = run_cli(&["test", "--root", project.dir.to_str().expect("root")], &project.dir, None);
    assert!(out.status.success(), "stdout={} stderr={}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("3"), "stdout={}", stdout(&out));

    let out = run_cli(
        &["test", "--no-plugins", "--root", project.dir.to_str().expect("root")],
        &project.dir,
        None,
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!stdout(&out).contains("3"), "stdout={}", stdout(&out));
}

#[test]
fn repl_imports_plugins_by_default_and_honors_no_plugins() {
    let project = TempProject::new("repl");
    project.install_fixture("lvtestplugin");
    let out = run_cli(
        &["repl"],
        &project.dir,
        Some("import lvtestplugin\nprint(lvtestplugin.add(4, 5))\nexit\n"),
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert!(stdout(&out).contains("9"), "stdout={}", stdout(&out));

    let out = run_cli(
        &["repl", "--no-plugins"],
        &project.dir,
        Some("import lvtestplugin\nexit\n"),
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert!(stderr(&out).contains("module 'lvtestplugin' not found"), "{}", stderr(&out));
}

#[test]
fn cli_plugin_async_exports_and_host_types_work_end_to_end() {
    let project = TempProject::new("async-host");
    project.install_fixture("lvtestplugin");
    project.write(
        "main.lv",
        "import lvtestplugin\n\
         print(await lvtestplugin.async_double(21))\n\
         print(await lvtestplugin.async_later(41))\n\
         c = lvtestplugin.new_counter(5)\n\
         print(c, c.add(3), c.value, await c.later())\n\
         print(lvtestplugin.make_tag(\"x\").text())\n\
         print(await lvtestplugin.make_scope(function() { return 7 }))\n",
    );
    let mut out = run_cli(&["run", "main.lv"], &project.dir, None);
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "42\n42\ncounter(8) 8 8 9\nx\n7\n"
    );

    // Opting out still blocks plugins even when they provide async/host types.
    out = run_cli(&["run", "--no-plugins", "main.lv"], &project.dir, None);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("module 'lvtestplugin' not found"), "{}", stderr(&out));
}
