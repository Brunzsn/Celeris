#![forbid(unsafe_code)]

//! Integration tests for dynamic native plugin loading through the embedding
//! API (SPEC 10.8).

use levitas::Interpreter;
use std::cell::RefCell;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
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

/// Build (once) and locate the fixture cdylib. Cargo test does not emit a
/// cdylib artifact for a workspace member by itself, so the test invokes the
/// workspace build for the fixture package on demand.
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
            "levitas-plugin-embed-{}-{}-{}",
            std::process::id(),
            name,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("create temp project");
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
        std::fs::copy(fixture_library(), dest).expect("copy fixture plugin");
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Default)]
struct CaptureWriter {
    buf: Rc<RefCell<Vec<u8>>>,
}

impl CaptureWriter {
    fn text(&self) -> String {
        String::from_utf8(self.buf.borrow().clone()).expect("utf8 output")
    }
}

impl Write for CaptureWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn embedder_dynamic_plugins_are_opt_in_and_resolve_from_search_dirs() {
    let project = TempProject::new("optin");
    project.install_fixture("lvtestplugin");

    // Default embedded interpreter: dynamic plugins are disabled.
    let mut disabled = Interpreter::builder()
        .project_root(&project.dir)
        .build()
        .expect("build default interpreter");
    let err = disabled
        .run_source("import lvtestplugin\n")
        .expect_err("plugins are opt-in for embedders");
    assert!(err.message().contains("module 'lvtestplugin' not found"), "{}", err.message());

    // Explicit opt-in with a relative search dir resolved against the project root.
    let out = CaptureWriter::default();
    let mut enabled = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .build()
        .expect("build plugin-enabled interpreter");
    enabled
        .run_source(
            "import lvtestplugin\n\
             from lvtestplugin import add\n\
             print(lvtestplugin.VERSION)\n\
             print(add(2, 3))\n\
             print(lvtestplugin.greet())\n\
             print(lvtestplugin.greet(\"Ada\"))\n\
             print(lvtestplugin.sum_list([1, 2, 3]))\n\
             print(lvtestplugin.make_pair(7))\n",
        )
        .expect("run with plugin");
    assert_eq!(
        out.text(),
        "1.2.3\n5\nhello, world\nhello, Ada\n6\n{\"key\": 7}\n"
    );
}

#[test]
fn embedder_plugin_errors_panics_callbacks_and_type_checks() {
    let project = TempProject::new("errors");
    project.install_fixture("lvtestplugin");
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .build()
        .expect("build interpreter");
    interp
        .run_source(
            "import lvtestplugin\n\
             try { lvtestplugin.fail() } catch e { print(e.kind + \"|\" + e.message) }\n\
             try { lvtestplugin.add(\"x\", 2) } catch e { print(e.kind + \"|\" + e.message) }\n\
             try { lvtestplugin.add(1) } catch e { print(e.kind + \"|\" + e.message) }\n\
             try { lvtestplugin.panic_export() } catch e { print(e.kind + \"|\" + e.message) }\n\
             f = function(x) { return x * 10 }\n\
             print(lvtestplugin.call_with_script(f, 4))\n\
             bad = function() { return 1 / 0 }\n\
             try { lvtestplugin.call_with_script(bad) } catch e { print(e.kind + \"|\" + e.message) }\n",
        )
        .expect("run error script");
    assert_eq!(
        out.text(),
        "value|plugin failure\n\
         type|expected integer, got string\n\
         arity|add() expects 2 argument(s), got 1\n\
         host|native plugin panicked\n\
         40\n\
         zero_division|division by zero\n"
    );
}

#[test]
fn embedder_source_module_shadows_plugin_of_same_name() {
    let project = TempProject::new("shadow");
    project.install_fixture("lvtestplugin");
    project.write("lvtestplugin.lv", "x = 99\n");
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .build()
        .expect("build interpreter");
    interp
        .run_source("import lvtestplugin\nprint(lvtestplugin.x)\n")
        .expect("source mapping wins over plugin search");
    assert_eq!(out.text(), "99\n");
}

#[test]
fn embedder_disabled_plugin_never_probes_corrupt_library_without_import() {
    let project = TempProject::new("lazy");
    project.write("src/lvtestplugin.dll", "not a real library");
    project.write("main.lv", "print(7)\n");
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .build()
        .expect("build interpreter");
    // No import of lvtestplugin: the corrupt candidate is never opened.
    interp.run_file(project.dir.join("main.lv")).expect("run script without plugin import");
    assert_eq!(out.text(), "7\n");
}

#[test]
fn embedder_plugin_functions_and_imports_transfer_to_child_isolates() {
    let project = TempProject::new("isolate");
    project.install_fixture("lvtestplugin");
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .enable_bundled_module("std.isolate")
        .thread_safe_stdio(Box::new(levitas::ProcessStdio::new()))
        .build()
        .expect("build isolate-enabled interpreter");
    interp
        .run_source(
            "import lvtestplugin\n\
             from lvtestplugin import add\n\
             from std.isolate import spawn\n\
             async function by_import(x) { return [add(x, 1), lvtestplugin.VERSION] }\n\
             async function by_value(f, x) { return f(x, 2) }\n\
             r1 = await spawn(by_import, 41)\n\
             r2 = await spawn(by_value, add, 40)\n",
        )
        .expect("run isolates with plugin");
    let r1 = interp.get_global("r1").expect("r1 bound");
    let r2 = interp.get_global("r2").expect("r2 bound");
    assert_eq!(r1.repr(), "[42, \"1.2.3\"]");
    assert_eq!(r2.repr(), "42");
}

#[test]
fn embedder_plugin_async_host_types_and_context_bridge() {
    let project = TempProject::new("full");
    project.install_fixture("lvtestplugin");
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .build()
        .expect("build interpreter");
    interp
        .run_source(
            "import lvtestplugin\n\
             print(await lvtestplugin.async_double(21))\n\
             print(await lvtestplugin.async_later(41))\n\
             c = lvtestplugin.new_counter(5)\n\
             print(type(c), c, c.get(), c.value)\n\
             print(c.add(3), c.get(), c.value, await c.later())\n\
             print(lvtestplugin.host_ref_counter(c))\n\
             try { lvtestplugin.host_ref_counter(lvtestplugin.make_tag(\"x\")) } catch e { print(e.kind + \"|\" + e.message) }\n\
             seq = lvtestplugin.make_seq([1, 2, 3])\n\
             vals = []\n\
             for x in seq { vals.append(x) }\n\
             print(vals)\n\
             seq.close()\n\
             try { seq.next() } catch e { print(e.kind + \"|\" + e.message) }\n\
             s = lvtestplugin.make_shared_counter(10)\n\
             print(s, s.add(5), s.get())\n\
             t = lvtestplugin.make_tag(\"abc\")\n\
             print(t, t.text())\n\
             p1 = lvtestplugin.make_point(1, 2)\n\
             p2 = lvtestplugin.make_point(1, 2)\n\
             m = {}\n\
             m[p1] = \"point\"\n\
             print(p1 == p2, p1 != p2, m[p2])\n\
             h = lvtestplugin.make_callback_holder(function(x) { return x + 1 })\n\
             print(h.invoke(41))\n\
             cell = lvtestplugin.make_cell(10)\n\
             print(lvtestplugin.cell_add(cell, 5), cell)\n\
             print(await lvtestplugin.yield_now())\n\
             async function worker(x) { await lvtestplugin.yield_now(); return x + 1 }\n\
             print(await lvtestplugin.spawn_worker(worker, 41))\n\
             async function scoped(x) { return x * 2 }\n\
             print(await lvtestplugin.make_scope(scoped, 21))\n\
             print(await lvtestplugin.make_shield(scoped, 21))\n\
             ch = lvtestplugin.make_channel(1)\n\
             await ch.send(9)\n\
             print(await ch.receive())\n\
             print(await lvtestplugin.yield_now())\n\
             async function worker(x) { await lvtestplugin.yield_now(); return x + 1 }\n\
             print(await lvtestplugin.spawn_worker(worker, 41))\n\
             async function scoped(x) { return x * 2 }\n\
             print(await lvtestplugin.make_scope(scoped, 21))\n\
             print(await lvtestplugin.make_shield(scoped, 21))\n",
        )
        .expect("run full plugin feature script");
    assert_eq!(
        out.text(),
        "42\n\
         42\n\
         host counter(5) 5 5\n\
         8 8 8 9\n\
         8\n\
         type|expected host value of type 'counter', got host\n\
         [1, 2, 3]\n\
         host|host value of type 'seq' is closed\n\
         shared_counter(15) 15 15\n\
         tag(abc) abc\n\
         true false point\n\
         42\n\
         15 <cell>\n\
         none\n\
         42\n\
         42\n\
         42\n\
         [true, 9]\n\
         none\n\
         42\n\
         42\n\
         42\n"
    );
}

#[test]
fn embedder_plugin_read_line_bridge() {
    let project = TempProject::new("readline");
    project.install_fixture("lvtestplugin");
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .output(out.clone())
        .input(std::io::Cursor::new(b"hello line\n"))
        .build()
        .expect("build interpreter");
    interp
        .run_source("import lvtestplugin\nprint(lvtestplugin.read_input())\n")
        .expect("run read_line script");
    assert_eq!(out.text(), "hello line\n\n");
}

#[test]
fn embedder_plugin_isolate_shared_and_transfer_values() {
    let project = TempProject::new("isolate-values");
    project.install_fixture("lvtestplugin");
    let mut interp = Interpreter::builder()
        .project_root(&project.dir)
        .plugin_search_dir("src")
        .enable_bundled_module("std.isolate")
        .thread_safe_stdio(Box::new(levitas::ProcessStdio::new()))
        .build()
        .expect("build isolate interpreter");
    interp
        .run_source(
            "import lvtestplugin\n\
             from std.isolate import spawn\n\
             s = lvtestplugin.make_shared_counter(10)\n\
             async function child_shared(v) { v.add(5); return v.get() }\n\
             shared_result = await spawn(child_shared, s)\n\
             shared_after = s.get()\n\
             t = lvtestplugin.make_tag(\"payload\")\n\
             async function child_tag(v) { return v.text() }\n\
             transferred_result = await spawn(child_tag, t)\n\
             async function child_async(x) { return await lvtestplugin.async_later(x) }\n\
             async_result = await spawn(child_async, 41)\n\
             async function local_child(v) { return v.get() }\n\
             local_kind = \"none\"\n\
             try { await spawn(local_child, lvtestplugin.new_counter(1)) } catch e { local_kind = e.kind + \"|\" + e.message }\n\
             async function iso_worker(x) { return x + 2 }\n\
             iso_task = lvtestplugin.make_isolate(iso_worker, 40)\n\
             iso_result = await iso_task\n",
        )
        .expect("run isolate plugin script");
    assert_eq!(interp.get_global("shared_result").expect("shared_result").repr(), "15");
    assert_eq!(interp.get_global("shared_after").expect("shared_after").repr(), "15");
    assert_eq!(interp.get_global("transferred_result").expect("transferred_result").repr(), "\"payload\"");
    assert_eq!(interp.get_global("async_result").expect("async_result").repr(), "42");
    assert_eq!(interp.get_global("iso_result").expect("iso_result").repr(), "42");
    let local_err = interp.get_global("local_kind").expect("local_kind").repr();
    assert!(local_err.contains("cannot transfer host value"), "{}", local_err);
}
