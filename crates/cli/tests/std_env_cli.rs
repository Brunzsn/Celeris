#![forbid(unsafe_code)]

//! `std.env` through the CLI binary (SPEC 10.5): the CLI enables the bundled
//! module, inherited environment variables are readable, and `set`/`remove`
//! mutate the child process environment. Mutations run in the child `lv`
//! process so the test runner's own environment is never modified.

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
            "levitas-stdenv-cli-{}-{}-{}",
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

fn run_cli_with_env(file: &PathBuf, envs: &[(&str, &str)], removed: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lv"));
    command.arg(file);
    for (key, value) in envs {
        command.env(key, value);
    }
    for key in removed {
        command.env_remove(key);
    }
    command.output().expect("run lv")
}

#[test]
fn cli_std_env_get_has_set_remove_and_vars_roundtrip() {
    let project = TempProject::new("roundtrip");
    let entry = project.write(
        "main.lv",
        r#"import std.env
print(env.get("LEVITAS_ENV_SEED"))
print(env.get("LEVITAS_ENV_SEED", "fallback"))
print(env.get("LEVITAS_ENV_EMPTY") == "")
print(env.get("LEVITAS_ENV_EMPTY", "fallback") == "")
print(env.get("LEVITAS_ENV_MISSING"))
print(env.get("LEVITAS_ENV_MISSING", "fallback"))
print(env.get("LEVITAS_ENV_MISSING", 42))
print(env.has("LEVITAS_ENV_SEED"))
print(env.has("LEVITAS_ENV_EMPTY"))
print(env.has("LEVITAS_ENV_MISSING"))
env.set("LEVITAS_ENV_DYNAMIC", "one")
print(env.get("LEVITAS_ENV_DYNAMIC"))
env.set("LEVITAS_ENV_DYNAMIC", "two")
print(env.get("LEVITAS_ENV_DYNAMIC"))
print(env.has("LEVITAS_ENV_DYNAMIC"))
print(env.remove("LEVITAS_ENV_DYNAMIC"))
print(env.remove("LEVITAS_ENV_DYNAMIC"))
print(env.has("LEVITAS_ENV_DYNAMIC"))
print(env.get("LEVITAS_ENV_DYNAMIC", "gone"))
env.set("LEVITAS_ENV_DYNAMIC", "")
print(env.get("LEVITAS_ENV_DYNAMIC") == "")
print(env.get("LEVITAS_ENV_DYNAMIC", "fallback") == "")
env.set("LEVITAS_ENV_UNICODE", "héllo 🌍")
print(env.get("LEVITAS_ENV_UNICODE"))
m = env.vars()
print(type(m))
print(m["LEVITAS_ENV_SEED"])
print(m.has("LEVITAS_ENV_EMPTY"))
print(m.has("LEVITAS_ENV_DYNAMIC"))
m.set("LEVITAS_ENV_LOCAL_ONLY", "x")
print(env.has("LEVITAS_ENV_LOCAL_ONLY"))
m.clear()
print(env.has("LEVITAS_ENV_SEED"))
"#,
    );
    let out = run_cli_with_env(
        &entry,
        &[
            ("LEVITAS_ENV_SEED", "seeded"),
            ("LEVITAS_ENV_EMPTY", ""),
        ],
        &[
            "LEVITAS_ENV_DYNAMIC",
            "LEVITAS_ENV_MISSING",
            "LEVITAS_ENV_UNICODE",
            "LEVITAS_ENV_LOCAL_ONLY",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = [
        "seeded",
        "seeded",
        "true",
        "true",
        "none",
        "fallback",
        "42",
        "true",
        "true",
        "false",
        "one",
        "two",
        "true",
        "true",
        "false",
        "false",
        "gone",
        "true",
        "true",
        "héllo 🌍",
        "map",
        "seeded",
        "true",
        "true",
        "false",
        "true",
    ];
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn cli_std_env_validation_errors_are_catchable() {
    let project = TempProject::new("errors");
    let entry = project.write(
        "main.lv",
        r#"import std.env
seen = []
try { env.get("") } catch e { seen.append(e.kind) }
try { env.set("A=B", "v") } catch e { seen.append(e.kind) }
try { env.set("LEVITAS_ENV_ERR", 1) } catch e { seen.append(e.kind) }
try { env.set("LEVITAS_ENV_ERR", "a\0b") } catch e { seen.append(e.kind) }
try { env.has(1) } catch e { seen.append(e.kind) }
print(seen)
print(env.has("LEVITAS_ENV_ERR"))
"#,
    );
    let out = run_cli_with_env(&entry, &[], &["LEVITAS_ENV_ERR"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        ["[\"value\", \"value\", \"type\", \"value\", \"type\"]", "false"]
    );
}

