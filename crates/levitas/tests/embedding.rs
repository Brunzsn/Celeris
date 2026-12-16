#![forbid(unsafe_code)]

//! Integration tests for the public embedding API (SPEC 10.6).

use levitas::{
    Arity, AsyncNativeStart, BoxedStdio, Callback, DedicatedThreadIsolateSpawner, ErrorReport,
    HostAsyncDriver, HostContext, HostDescriptor, HostError, HostOp, HostOpContext, HostType,
    HostWaker, Interpreter, InterpreterBuilder, IsolateJoinHandle, IsolateSpawner, LazyTimerDriver,
    MethodKind, NativeModule, NativeResult, Number, Poll, ScriptStdio, Value,
};
use std::cell::{Cell, RefCell};
use std::io::{self, Cursor, Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-embed-{}-{}-{}",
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
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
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
    flushes: Rc<Cell<usize>>,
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
        self.flushes.set(self.flushes.get() + 1);
        Ok(())
    }
}

struct FailReader;
impl Read for FailReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "boom"))
    }
}

struct FailWriter;
impl Write for FailWriter {
    fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "writer boom"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn captured() -> (InterpreterBuilder, CaptureWriter) {
    let out = CaptureWriter::default();
    (Interpreter::builder().output(out.clone()), out)
}

// ---- native test functions ---------------------------------------------

fn add_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args[0].as_i64()? + args[1].as_i64()?))
}
fn inc_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args[0].as_i64()? + 1))
}
fn apply_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}

fn calc_module() -> NativeModule {
    NativeModule::new("myapp.calc")
        .function("add", Arity::exact(2), add_fn)
        .constant("answer", Value::int(42))
}

// ---- host types ----------------------------------------------------------

struct Counter {
    value: RefCell<i64>,
}
fn counter_get(_ctx: &mut dyn HostContext, c: &Counter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn counter_inc(_ctx: &mut dyn HostContext, c: &Counter, _args: &[Value]) -> NativeResult {
    let mut v = c.value.borrow_mut();
    *v += 1;
    Ok(Value::int(*v))
}
fn counter_add(_ctx: &mut dyn HostContext, c: &Counter, args: &[Value]) -> NativeResult {
    let mut v = c.value.borrow_mut();
    *v += args[0].as_i64()?;
    Ok(Value::int(*v))
}
fn counter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<Counter>::new("counter")
        .read_only_method("get", Arity::exact(0), counter_get)
        .mutating_method("inc", Arity::exact(0), counter_inc)
        .mutating_method("add", Arity::exact(1), counter_add)
        .build()
}
fn make_counter(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    counter_descriptor()?.wrap(Counter {
        value: RefCell::new(args[0].as_i64()?),
    })
}

struct Seq {
    cur: Cell<i64>,
    end: i64,
}
fn seq_step(s: &Seq) -> Result<Option<Value>, HostError> {
    let cur = s.cur.get();
    if cur < s.end {
        s.cur.set(cur + 1);
        Ok(Some(Value::int(cur)))
    } else {
        Ok(None)
    }
}
fn seq_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<Seq>::new("seq").iterator(seq_step).build()
}
fn make_seq(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    seq_descriptor()?.wrap(Seq {
        cur: Cell::new(0),
        end: args[0].as_i64()?,
    })
}

fn hosts_module() -> NativeModule {
    NativeModule::new("myapp.hosts")
        .function("counter", Arity::exact(1), make_counter)
        .function("seq", Arity::exact(1), make_seq)
        .function("apply", Arity::exact(2), apply_fn)
}

// ---- callback capture ----------------------------------------------------

thread_local! {
    static CAPTURED_CB: RefCell<Option<Callback>> = const { RefCell::new(None) };
}
fn store_cb(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    CAPTURED_CB.with(|c| *c.borrow_mut() = Some(cb));
    Ok(Value::None)
}
fn invoke_stored(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let cb = CAPTURED_CB.with(|c| c.borrow().clone());
    match cb {
        Some(cb) => ctx.invoke(&cb, &[]),
        None => Err(HostError::host("no callback stored")),
    }
}
fn cb_module() -> NativeModule {
    NativeModule::new("myapp.cb")
        .function("store_cb", Arity::exact(1), store_cb)
        .function("invoke_stored", Arity::exact(0), invoke_stored)
}

// ---- entry points: source/file -------------------------------------------

#[test]
fn run_source_prints_to_configured_output() {
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build");
    interp
        .run_source("print(\"hi\", 40 + 2)\nprint(\"type\", type(1.5))\n")
        .expect("run");
    assert_eq!(out.text(), "hi 42\ntype number\n");
}

#[test]
fn default_interpreter_new_runs_quiet_source() {
    let mut interp = Interpreter::new();
    assert_eq!(interp.project_root(), std::env::current_dir().expect("cwd").as_path());
    interp.run_source("x = 1\n").expect("run");
}

#[test]
fn args_are_seen_by_script() {
    let (builder, out) = captured();
    let mut interp = builder.args(["hello", "world"]).build().expect("build");
    interp.run_source("print(args())\n").expect("run");
    assert_eq!(out.text(), "[\"hello\", \"world\"]\n");
}

#[test]
fn run_file_discovers_project_root_and_passes_args() {
    let project = TempProject::new("runfile-root");
    project.write("levitas.toml", "");
    project.write("util.lv", "v = 77\n");
    project.write("sub/main.lv", "import util\nprint(util.v)\nprint(args())\n");
    let (builder, out) = captured();
    let mut interp = builder.args(["x"]).build().expect("build");
    interp.run_file(project.path("sub/main.lv")).expect("run file");
    assert_eq!(out.text(), "77\n[\"x\"]\n");
}

#[test]
fn run_file_read_error_report() {
    let missing = std::env::temp_dir().join("levitas-embed-definitely-missing-xyz.lv");
    let _ = std::fs::remove_file(&missing);
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp.run_file(&missing).expect_err("read must fail");
    assert_eq!(err.kind(), "io");
    assert_eq!(err.line(), 0);
    assert!(err.message().starts_with(&format!("cannot read '{}':", missing.display())), "{}", err.message());
    assert!(err.render().starts_with("Error: cannot read '"), "{}", err.render());
}

#[test]
fn project_root_setting_resolves_file_imports_from_source() {
    let project = TempProject::new("root-source");
    project.write("util.lv", "v = 55\n");
    let (builder, out) = captured();
    let mut interp = builder.project_root(&project.dir).build().expect("build");
    interp
        .run_source("from util import v\nprint(v)\n")
        .expect("run");
    assert_eq!(out.text(), "55\n");
}

// ---- stdio ----------------------------------------------------------------

#[test]
fn input_uses_configured_reader_with_prompt_flush() {
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .input(Cursor::new(b"alice\nbob\n".to_vec()))
        .output(out.clone())
        .build()
        .expect("build");
    interp
        .run_source("a = input(\"Name? \")\nb = input()\nprint(a)\nprint(b)\nprint(length(a))\n")
        .expect("run");
    assert_eq!(out.text(), "Name? alice\nbob\n5\n");
    assert!(out.flushes.get() >= 1, "prompt must be flushed before reading");
}

#[test]
fn input_eof_returns_empty_string() {
    let out = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .input(Cursor::new(Vec::<u8>::new()))
        .output(out.clone())
        .build()
        .expect("build");
    interp.run_source("print(input())\nprint(\"done\")\n").expect("run");
    assert_eq!(out.text(), "\ndone\n");
}

#[test]
fn input_read_error_is_catchable_io_error() {
    let (builder, out) = captured();
    let mut interp = builder.input(FailReader).build().expect("build");
    interp
        .run_source("try { x = input() } catch e { print(e.kind); print(e.message) }\n")
        .expect("run");
    assert_eq!(out.text(), "io\ninput() failed: boom\n");
}

#[test]
fn print_write_error_is_uncaught_io_report_not_panic() {
    let mut interp = Interpreter::builder()
        .output(FailWriter)
        .build()
        .expect("build");
    let err = interp.run_source("print(\"x\")\n").expect_err("print must fail");
    assert_eq!(err.kind(), "io");
    assert_eq!(err.message(), "print() failed: writer boom");
    assert_eq!(err.render(), "Error: line 1: print() failed: writer boom");
}

#[test]
fn stdio_method_supplies_both_handles() {
    let out = CaptureWriter::default();
    let stdio = BoxedStdio::new(
        Box::new(Cursor::new(b"zed\n".to_vec())),
        Box::new(out.clone()),
    );
    let mut interp = Interpreter::builder()
        .stdio(Box::new(stdio))
        .build()
        .expect("build");
    interp.run_source("print(input())\n").expect("run");
    assert_eq!(out.text(), "zed\n");
}

#[test]
fn error_output_captures_std_fs_stderr() {
    let out = CaptureWriter::default();
    let err = CaptureWriter::default();
    let mut interp = Interpreter::builder()
        .output(out.clone())
        .error_output(err.clone())
        .enable_bundled_module("std.fs")
        .build()
        .expect("build");
    interp
        .run_source("import std.fs\nprint(\"ok\")\nfs.stderr(\"bad\", 1)\n")
        .expect("run");
    assert_eq!(out.text(), "ok\n");
    assert_eq!(err.text(), "bad 1\n");
}

// ---- bundled module selection ---------------------------------------------

fn fake_bundled() -> (NativeModule, NativeModule) {
    (
        NativeModule::new("std.fakea")
            .constant("v", Value::int(1))
            .function("inc", Arity::exact(1), inc_fn),
        NativeModule::new("std.fakeb").constant("v", Value::int(2)),
    )
}

#[test]
fn bundled_default_is_none_sandboxed() {
    let (a, b) = fake_bundled();
    let (builder, out) = captured();
    let mut interp = builder
        .register_bundled_module(a)
        .register_bundled_module(b)
        .build()
        .expect("build");
    // Only builtins exist: even registered bundled modules are not enabled.
    interp.run_source("print(1 + 1)\n").expect("builtins work");
    assert_eq!(out.text(), "2\n");
    let err = interp
        .run_source("import std.fakea\n")
        .expect_err("unenabled bundled module must not resolve");
    assert_eq!(err.kind(), "io");
    assert!(err.message().contains("module 'std.fakea' not found"), "{}", err.message());
}

#[test]
fn bundled_subset_enables_only_named_modules() {
    let (a, b) = fake_bundled();
    let (builder, out) = captured();
    let mut interp = builder
        .register_bundled_module(a)
        .register_bundled_module(b)
        .bundled_modules(levitas::BundledModules::subset(["std.fakea"]))
        .build()
        .expect("build");
    interp
        .run_source("import std.fakea\nprint(fakea.v)\nprint(fakea.inc(41))\n")
        .expect("subset member resolves");
    assert_eq!(out.text(), "1\n42\n");
    let err = interp
        .run_source("import std.fakeb\n")
        .expect_err("non-selected bundled module must not resolve");
    assert!(err.message().contains("module 'std.fakeb' not found"), "{}", err.message());
}

#[test]
fn bundled_all_enables_every_registered_module() {
    let (a, b) = fake_bundled();
    let (builder, out) = captured();
    let mut interp = builder
        .register_bundled_module(a)
        .register_bundled_module(b)
        .enable_all_bundled_modules()
        .build()
        .expect("build");
    interp
        .run_source("import std.fakea\nimport std.fakeb\nprint(fakea.v)\nprint(fakeb.v)\n")
        .expect("all bundled resolve");
    assert_eq!(out.text(), "1\n2\n");
}

#[test]
fn bundled_enable_bundled_module_chains() {
    let (a, _b) = fake_bundled();
    let (builder, out) = captured();
    let mut interp = builder
        .register_bundled_module(a)
        .enable_bundled_module("std.fakea")
        .build()
        .expect("build");
    interp.run_source("from std.fakea import v\nprint(v)\n").expect("run");
    assert_eq!(out.text(), "1\n");
}

#[test]
fn bundled_unknown_subset_name_fails_build() {
    let (a, _b) = fake_bundled();
    let builder = Interpreter::builder()
        .register_bundled_module(a)
        .bundled_modules(levitas::BundledModules::subset(["std.nope"]));
    let err = builder.build().expect_err("unknown bundled name must fail");
    assert!(err.message().contains("unknown bundled module 'std.nope'"), "{}", err.message());
    assert!(err.message().contains("std.fakea"), "{}", err.message());
}

#[test]
fn bundled_registry_is_lazy_until_imported() {
    // A bundled module whose init hook records execution must not run
    // at build/registration time, only on first import.
    static INIT_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn lazy_init(_ctx: &mut dyn HostContext) -> Result<Vec<levitas::NativeExport>, HostError> {
        INIT_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(vec![levitas::NativeExport::constant("v", Value::int(9))])
    }
    let module = NativeModule::new("std.lazyfake").init(lazy_init);
    let (builder, out) = captured();
    let mut interp = builder
        .register_bundled_module(module)
        .enable_all_bundled_modules()
        .build()
        .expect("build");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), 0, "no init at build");
    interp.run_source("x = 1\n").expect("run without import");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), 0, "no init without import");
    interp.run_source("import std.lazyfake\nprint(lazyfake.v)\n").expect("import");
    assert_eq!(out.text(), "9\n");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), 1, "init once on first import");
}

// ---- native module registration -------------------------------------------

#[test]
fn registered_native_module_imports_and_calls() {
    let (builder, out) = captured();
    let mut interp = builder.native_module(calc_module()).build().expect("build");
    interp
        .run_source(
            "import myapp.calc\nprint(calc.add(20, 22))\nprint(calc.answer)\nprint(type(calc.add))\nprint(calc.add)\nfrom myapp.calc import add\nprint(add(1, 2))\n",
        )
        .expect("run");
    assert_eq!(out.text(), "42\n42\nfunction\n<native myapp.calc.add>\n3\n");
}

#[test]
fn native_registration_rejects_std_and_duplicates_at_build() {
    let err = Interpreter::builder()
        .native_module(NativeModule::new("std.evil"))
        .build()
        .expect_err("std registration must fail");
    assert!(err.message().contains("'std' is reserved"), "{}", err.message());

    let err = Interpreter::builder()
        .native_module(calc_module())
        .native_module(calc_module())
        .build()
        .expect_err("duplicate registration must fail");
    assert!(err.message().contains("already registered"), "{}", err.message());
}

#[test]
fn native_registry_takes_precedence_over_filesystem() {
    let project = TempProject::new("native-first");
    project.write("myapp/calc.lv", "answer = 999\n");
    let (builder, out) = captured();
    let mut interp = builder
        .project_root(&project.dir)
        .native_module(calc_module())
        .build()
        .expect("build");
    interp
        .run_source("import myapp.calc\nprint(calc.answer)\n")
        .expect("run");
    assert_eq!(out.text(), "42\n", "registered native module wins over the file");
}

#[test]
fn script_calls_function_through_native_apply() {
    let (builder, out) = captured();
    let mut interp = builder.native_module(hosts_module()).build().expect("build");
    interp
        .run_source(
            "import myapp.hosts\nfunction double(x) { return x * 2 }\nprint(hosts.apply(double, 21))\n",
        )
        .expect("run");
    assert_eq!(out.text(), "42\n");
}

// ---- host values, iterators, callbacks ------------------------------------

#[test]
fn host_value_methods_work_through_embedding() {
    let (builder, out) = captured();
    let mut interp = builder.native_module(hosts_module()).build().expect("build");
    interp
        .run_source(
            "import myapp.hosts\nc = hosts.counter(10)\nprint(c.get())\nc.inc()\nprint(c.add(5))\nprint(type(c))\nprint(c.get())\n",
        )
        .expect("run");
    assert_eq!(out.text(), "10\n16\nhost\n16\n");
}

#[test]
fn host_iterator_drives_for_loop() {
    let (builder, out) = captured();
    let mut interp = builder.native_module(hosts_module()).build().expect("build");
    interp
        .run_source(
            "import myapp.hosts\nfor x in hosts.seq(3) { print(x) }\nprint(hosts.seq(2).next())\n",
        )
        .expect("run");
    assert_eq!(out.text(), "0\n1\n2\n[true, 0]\n");
}

#[test]
fn callback_invokes_while_alive_and_is_host_error_after_interpreter_dropped() {
    // Same interpreter: stored callback invokes fine.
    let cb = {
        let (builder, out) = captured();
        let mut interp = builder.native_module(cb_module()).build().expect("build");
        interp
            .run_source(
                "import myapp.cb\ncb.store_cb(function() { return 42 })\nprint(cb.invoke_stored())\n",
            )
            .expect("run");
        assert_eq!(out.text(), "42\n");
        CAPTURED_CB.with(|c| c.borrow().clone()).expect("callback stored")
    };
    // Defining interpreter dropped above: the weak scope is gone.
    let err = cb.resolve().expect_err("callback scope is gone");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("no longer alive"), "{}", err.message());

    // Through a new interpreter the callback is a catchable host error.
    let (builder, out) = captured();
    let mut interp2 = builder.native_module(cb_module()).build().expect("build");
    interp2
        .run_source(
            "import myapp.cb\ntry { print(cb.invoke_stored()) } catch e { print(e.kind); print(e.message) }\n",
        )
        .expect("run");
    assert_eq!(out.text(), "host\ncallback belongs to a different interpreter\n");
}

// ---- load_module ------------------------------------------------------------

#[test]
fn load_module_by_name_returns_namespace_and_exports() {
    let project = TempProject::new("loadmod");
    project.write("base.lv", "v = 100\n");
    project.write(
        "mod.lv",
        "import base\nfunction double(x) { return x * 2 + base.v }\nanswer = 21\n_priv = 1\n",
    );
    let (builder, _out) = captured();
    let mut interp = builder.project_root(&project.dir).build().expect("build");
    let ns = interp.load_module("mod").expect("load");
    assert_eq!(ns.type_name(), "module");
    assert_eq!(format!("{}", ns), "<module mod>");
    assert_eq!(interp.get_module_export(&ns, "answer").expect("answer"), Value::int(21));
    let double = interp.get_module_export(&ns, "double").expect("double");
    assert_eq!(interp.call_function(&double, &[Value::int(1)]).expect("call"), Value::int(102));

    let err = interp.get_module_export(&ns, "nope").expect_err("missing export");
    assert_eq!(err.kind(), "key");
    assert_eq!(err.message(), "module 'mod' has no exported name 'nope'");
    let err = interp.get_module_export(&ns, "_priv").expect_err("private export");
    assert_eq!(err.message(), "name '_priv' in module 'mod' is private");
}

#[test]
fn load_module_native_and_missing_and_invalid() {
    let (builder, _out) = captured();
    let mut interp = builder.native_module(calc_module()).build().expect("build");
    let ns = interp.load_module("myapp.calc").expect("load native");
    assert_eq!(format!("{}", ns), "<module myapp.calc>");
    let add = interp.get_module_export(&ns, "add").expect("add");
    assert_eq!(
        interp.call_function(&add, &[Value::int(2), Value::int(3)]).expect("call"),
        Value::int(5)
    );

    let err = interp.load_module("nope").expect_err("missing module must fail");
    assert_eq!(err.kind(), "io");
    assert!(err.message().contains("module 'nope' not found"), "{}", err.message());
    assert!(err.render().starts_with("Error: module 'nope' not found"), "{}", err.render());

    for bad in ["", "a..b", ".a", "a.", "1abc"] {
        let err = interp.load_module(bad).expect_err("invalid name must fail");
        assert_eq!(err.kind(), "value", "name {:?}", bad);
        assert_eq!(err.message(), format!("invalid module name '{}'", bad));
    }
}

#[test]
fn load_module_initializes_once() {
    let project = TempProject::new("loadonce");
    project.write("counted.lv", "print(\"init-counted\")\nv = 3\n");
    let (builder, out) = captured();
    let mut interp = builder.project_root(&project.dir).build().expect("build");
    interp.load_module("counted").expect("first load");
    interp.load_module("counted").expect("second load");
    interp.run_source("import counted\nprint(counted.v)\n").expect("run");
    assert_eq!(out.text(), "init-counted\n3\n");
}

// ---- error reports ----------------------------------------------------------

#[test]
fn lex_error_report_has_path_line_column() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp.run_source("x = \"abc").expect_err("lex must fail");
    assert_eq!(err.kind(), "parse");
    assert_eq!(err.line(), 1);
    assert!(err.column() >= 1);
    assert_eq!(err.path(), Some("<source>"));
    assert!(err.render().starts_with("<source>:1:"), "{}", err.render());
    assert!(err.message().contains("unterminated string"), "{}", err.message());
}

#[test]
fn parse_error_report_file_wrapper_form() {
    let project = TempProject::new("parsefile");
    project.write("main.lv", "x = \n");
    let entry = project.path("main.lv");
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp.run_file(&entry).expect_err("parse must fail");
    assert_eq!(err.kind(), "parse");
    assert_eq!(err.line(), 2);
    assert_eq!(err.column(), 1);
    assert_eq!(err.path(), Some(entry.display().to_string()).as_deref());
    assert!(err.render().starts_with(&format!("{}:2:1: ", entry.display())), "{}", err.render());
    assert!(err.message().contains("expected expression"), "{}", err.message());
}

#[test]
fn runtime_error_reports_line_kind_message() {
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp
        .run_source("x = 1\ny = 1 / 0\n")
        .expect_err("runtime must fail");
    assert_eq!(err.kind(), "zero_division");
    assert_eq!(err.line(), 2);
    assert_eq!(err.message(), "division by zero");
    assert_eq!(err.render(), "Error: line 2: division by zero");
    assert_eq!(out.text(), "");
}

#[test]
fn line_zero_runtime_error_report() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp.run_source("return 1\n").expect_err("return outside function");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.line(), 0);
    assert_eq!(err.render(), "Error: 'return' outside a function");
}

#[test]
fn module_not_found_and_dependency_parse_reports() {
    let project = TempProject::new("loaderrs");
    project.write("bad.lv", "x = \n");
    let (builder, out) = captured();
    let mut interp = builder.project_root(&project.dir).build().expect("build");

    let err = interp.run_source("import nope.mod\n").expect_err("missing module");
    assert_eq!(err.kind(), "io");
    let expected = project.dir.join("nope").join("mod.lv");
    assert_eq!(
        err.message(),
        format!("module 'nope.mod' not found (expected {})", expected.display())
    );

    let err = interp
        .run_source("print(\"before\")\nimport bad\n")
        .expect_err("dependency parse error");
    assert_eq!(err.kind(), "parse");
    assert_eq!(err.path(), Some(project.path("bad.lv").display().to_string()).as_deref());
    assert!(err.render().starts_with(&format!("{}:2:1: ", project.path("bad.lv").display())), "{}", err.render());
    assert_eq!(out.text(), "", "load errors abort before any user code runs");
}

#[test]
fn uncaught_error_kinds_are_preserved() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp.run_source("print(nope)\n").expect_err("undefined variable");
    assert_eq!(err.kind(), "undefined");
    assert_eq!(err.message(), "undefined variable 'nope'");
    assert_eq!(err.render(), "Error: line 1: undefined variable 'nope'");

    let err = interp.run_source("throw \"boom\"\n").expect_err("throw");
    assert_eq!(err.kind(), "user");
    assert_eq!(err.message(), "boom");
}

// ---- call_function ------------------------------------------------------------

#[test]
fn call_function_positional_and_defaults() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    interp
        .run_source(
            "function add(a, b = 10) { return a + b }\nfunction greet(name, punct = \"!\") { return \"hi \" + name + punct }\n",
        )
        .expect("run");
    let add = interp.get_global("add").expect("add global");
    assert_eq!(interp.call_function(&add, &[Value::int(5)]).expect("default b"), Value::int(15));
    assert_eq!(
        interp.call_function(&add, &[Value::int(5), Value::int(1)]).expect("both"),
        Value::int(6)
    );
    let greet = interp.get_global("greet").expect("greet global");
    assert_eq!(
        interp.call_function(&greet, &[Value::str("ada")]).expect("default punct"),
        Value::str("hi ada!")
    );
}

#[test]
fn call_function_arity_and_type_errors_preserve_kind_and_message() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    interp
        .run_source("function add(a, b = 10) { return a + b }\n")
        .expect("run");
    let add = interp.get_global("add").expect("add");

    let err = interp.call_function(&add, &[]).expect_err("missing required");
    assert_eq!(err.kind(), "arity");
    assert_eq!(err.message(), "function 'add' missing required argument(s): 'a'");

    let err = interp
        .call_function(&add, &[Value::int(1), Value::int(2), Value::int(3)])
        .expect_err("too many");
    assert_eq!(err.kind(), "arity");
    assert_eq!(err.message(), "function 'add' expects at most 2 argument(s), got 3");

    let err = interp.call_function(&Value::int(42), &[]).expect_err("non-callable");
    assert_eq!(err.kind(), "type");
    assert!(err.message().starts_with("cannot call value of type"), "{}", err.message());
}

#[test]
fn call_function_script_errors_cross_as_host_error_with_original_kind() {
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    interp
        .run_source("function boom() { return 1 / 0 }\nfunction bad() { return nope }\n")
        .expect("run");
    let boom = interp.get_global("boom").expect("boom");
    let err = interp.call_function(&boom, &[]).expect_err("division by zero");
    assert_eq!(err.kind(), "zero_division");
    assert_eq!(err.message(), "division by zero");

    let bad = interp.get_global("bad").expect("bad");
    let err = interp.call_function(&bad, &[]).expect_err("undefined");
    assert_eq!(err.kind(), "undefined");
    assert_eq!(err.message(), "undefined variable 'nope'");
}

#[test]
fn call_function_on_async_returns_unstarted_task_without_running_body() {
    let (builder, out) = captured();
    let mut interp = builder.enable_all_bundled_modules().build().expect("build");
    interp
        .run_source(
            "from std.task import spawn\nasync function af(a, b = 10) { print(\"af-body\", a + b); return a + b }\nfunction spawn_it(t) { spawn(t); return none }\n",
        )
        .expect("run");
    let af = interp.get_global("af").expect("af global");
    // Binding checks run immediately through the embedding boundary...
    let err = interp.call_function(&af, &[]).expect_err("missing required");
    assert_eq!(err.kind(), "arity");
    assert_eq!(err.message(), "function 'af' missing required argument(s): 'a'");
    // ...but the body (and the default) do not run: the call itself
    // returns an unstarted task handle.
    let task = interp.call_function(&af, &[Value::int(5)]).expect("async call");
    assert_eq!(task.type_name(), "task");
    assert_eq!(format!("{}", task), "<task>");
    assert_eq!(out.text(), "", "async body must not run at call time");
    // The embedding await_task entry point drives the unstarted task
    // to completion, running deferred defaults and body exactly once.
    let result = interp.await_task(&task).expect("await task");
    assert_eq!(result, Value::int(15));
    assert_eq!(out.text(), "af-body 15\n");
    // Awaiting the completed task again returns the cached result
    // without running the body again.
    let cached = interp.await_task(&task).expect("cached result");
    assert_eq!(cached, Value::int(15));
    assert_eq!(out.text(), "af-body 15\n");
    // A task produced through the script helper still drives via spawn
    // and drains its owned scope as before.
    let task2 = interp.call_function(&af, &[Value::int(7)]).expect("second async call");
    let spawn_it = interp.get_global("spawn_it").expect("spawn_it global");
    let driven = interp.call_function(&spawn_it, &[task2]).expect("drive");
    assert_eq!(driven, Value::None);
    assert_eq!(out.text(), "af-body 15\naf-body 17\n");
}

#[test]
fn run_source_top_level_await_and_std_task() {
    let (builder, _out) = captured();
    let mut interp = builder.enable_all_bundled_modules().build().expect("build");
    interp
        .run_source(
            "from std.task import spawn, yield_now\nlog = []\nasync function worker(name) { log.append(name + \"1\"); await yield_now(); log.append(name + \"2\") }\na = worker(\"a\")\nb = worker(\"b\")\nspawn(a)\nspawn(b)\nawait yield_now()\nlog.append(\"root-after-yield\")\nawait a\nawait b\n",
        )
        .expect("run with top-level await and std.task");
    let log = interp.get_global("log").expect("log global");
    assert_eq!(log.repr(), "[\"a1\", \"b1\", \"root-after-yield\", \"a2\", \"b2\"]");
}
#[test]
fn call_function_builtins_and_host_methods() {
    let (builder, _out) = captured();
    let mut interp = builder.native_module(hosts_module()).build().expect("build");
    // Builtin callable by name value.
    let length = Value::Builtin("length".to_string());
    assert_eq!(
        interp
            .call_function(&length, &[Value::list(vec![Value::int(1), Value::int(2)])])
            .expect("builtin"),
        Value::int(2)
    );
    // Script-side: host method and builtin invoked from script code.
    interp
        .run_source("import myapp.hosts\nc = hosts.counter(3)\nprint(c.inc())\nprint(length([1, 2, 3]))\n")
        .expect("run");
}

// ---- interpreter identity -----------------------------------------------------

#[test]
fn cross_interpreter_function_call_is_host_error() {
    let (builder_a, _out_a) = captured();
    let mut a = builder_a.build().expect("build a");
    a.run_source("function f(x = 7) { return x }\n").expect("run a");
    let f = a.get_global("f").expect("f");

    let (builder_b, _out_b) = captured();
    let mut b = builder_b.build().expect("build b");
    let err = b.call_function(&f, &[Value::int(1)]).expect_err("cross-interpreter call must fail");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "cannot call function from a different interpreter");

    // The defining interpreter can still call it.
    assert_eq!(a.call_function(&f, &[]).expect("own call"), Value::int(7));
}

#[test]
fn retained_function_after_interpreter_dropped_is_host_error_not_uaf() {
    let f = {
        let mut a = Interpreter::builder().build().expect("build a");
        a.run_source("function kept() { return 7 }\n").expect("run a");
        a.get_global("kept").expect("kept")
    };
    // 'a' is dropped here; the retained value must be inert but safe.
    assert_eq!(f.type_name(), "function");
    assert_eq!(format!("{}", f), "<fn kept>");
    assert!(f == f.clone());

    let mut b = Interpreter::builder().build().expect("build b");
    let err = b.call_function(&f, &[]).expect_err("dropped interpreter function must fail");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "cannot call function from a different interpreter");
}

#[test]
fn script_calling_foreign_function_is_catchable_host_error() {
    let mut a = Interpreter::builder().build().expect("build a");
    a.run_source("function foreign() { return 1 }\n").expect("run a");
    let foreign = a.get_global("foreign").expect("foreign");

    let (builder_b, out_b) = captured();
    let holder = NativeModule::new("myapp.holder").constant("foreign", foreign);
    let mut b = builder_b.native_module(holder).build().expect("build b");
    b.run_source(
        "import myapp.holder\ntry { holder.foreign() } catch e { print(e.kind); print(e.message) }\n",
    )
    .expect("run b");
    assert_eq!(out_b.text(), "host\ncannot call function from a different interpreter\n");
}

#[test]
fn cross_interpreter_native_function_and_module_are_host_errors() {
    let mut a = Interpreter::builder()
        .native_module(calc_module())
        .build()
        .expect("build a");
    let ns = a.load_module("myapp.calc").expect("load");
    let add = a.get_module_export(&ns, "add").expect("add");

    let mut b = Interpreter::builder().build().expect("build b");
    let err = b
        .call_function(&add, &[Value::int(1), Value::int(2)])
        .expect_err("cross-interpreter native call must fail");
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("different interpreter"), "{}", err.message());

    let err = b.get_module_export(&ns, "add").expect_err("cross-interpreter module must fail");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "module belongs to a different interpreter");
}

#[test]
fn cross_interpreter_same_module_namespaces_are_host_errors() {
    // Both interpreters load the same native module at the same arena slot/id
    // and have identical module identity strings; ownership must still reject
    // the foreign namespace instead of resolving against the wrong interpreter.
    let mut a = Interpreter::builder()
        .native_module(calc_module())
        .build()
        .expect("build a");
    let mut b = Interpreter::builder()
        .native_module(calc_module())
        .build()
        .expect("build b");
    let ns_a = a.load_module("myapp.calc").expect("load a");
    let ns_b = b.load_module("myapp.calc").expect("load b");
    assert_ne!(ns_a, ns_b, "namespaces from different interpreters must not be equal");
    let err = b
        .get_module_export(&ns_a, "add")
        .expect_err("foreign namespace must fail");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "module belongs to a different interpreter");
    assert!(b.get_module_export(&ns_b, "add").is_ok());
}

#[test]
fn load_module_after_run_file_uses_discovered_root() {
    let project = TempProject::new("load-after-run");
    project.write("levitas.toml", "");
    project.write("util.lv", "v = 5\n");
    project.write("sub/main.lv", "import util\nprint(util.v)\n");
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build");
    interp.run_file(project.path("sub/main.lv")).expect("run file");
    assert_eq!(out.text(), "5\n");
    let ns = interp.load_module("util").expect("load util via discovered root");
    assert_eq!(interp.get_module_export(&ns, "v").expect("v"), Value::int(5));
    let err = interp.get_module_export(&Value::int(1), "v").expect_err("not a module");
    assert_eq!(err.kind(), "type");
}

#[test]
fn import_free_run_file_sets_entry_dir_root_for_load_module() {
    // No imports in the entry file: per SPEC 9.2 no manifest probes run,
    // and the entry file's directory is the project-root fallback. A
    // follow-up load_module must resolve under that root, not the cwd.
    let project = TempProject::new("importfree-root");
    project.write("levitas.toml", "");
    project.write("sub/main.lv", "print(\"main\")\n");
    project.write("sub/util.lv", "v = 33\n");
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build");
    interp.run_file(project.path("sub/main.lv")).expect("run file");
    assert_eq!(out.text(), "main\n");
    assert_eq!(interp.project_root().file_name().and_then(|s| s.to_str()), Some("sub"));
    let ns = interp.load_module("util").expect("load util under entry dir root");
    assert_eq!(interp.get_module_export(&ns, "v").expect("v"), Value::int(33));
}

#[test]
fn repeated_run_source_is_fresh_entry_module_import_free() {
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build");
    interp
        .run_source("x = 41\nfunction f() { return x }\nprint(x)\n")
        .expect("first run");
    assert_eq!(out.text(), "41\n");
    assert!(interp.get_global("f").is_some());

    // Second import-free run starts from a fresh entry module: the
    // previous run's globals must not leak into it.
    let err = interp.run_source("print(x)\n").expect_err("x must not leak across runs");
    assert_eq!(err.kind(), "undefined");
    assert_eq!(err.message(), "undefined variable 'x'");
    assert!(interp.get_global("x").is_none(), "entry globals cleared per run");
    assert!(interp.get_global("f").is_none(), "entry functions cleared per run");

    // The interpreter remains usable afterwards.
    interp.run_source("print(2)\n").expect("third run");
    assert_eq!(out.text(), "41\n2\n");
}

#[test]
fn repeated_run_source_is_fresh_entry_module_with_imports() {
    let project = TempProject::new("fresh-imports");
    project.write("util.lv", "v = 55\n");
    let (builder, out) = captured();
    let mut interp = builder.project_root(&project.dir).build().expect("build");
    interp.run_source("from util import v\nprint(v)\n").expect("first run");
    assert_eq!(out.text(), "55\n");
    let err = interp.run_source("print(v)\n").expect_err("import binding must not leak across runs");
    assert_eq!(err.kind(), "undefined");
    assert_eq!(err.message(), "undefined variable 'v'");
    assert!(interp.get_global("v").is_none());
}

#[test]
fn bundled_std_math_default_rejects_subset_and_all_enable() {
    assert!(
        levitas::bundled_module_names().iter().any(|n| n == "std.math"),
        "registry must include std.math, got {:?}",
        levitas::bundled_module_names()
    );
    // Default (none): capability sandboxing rejects std.math.
    let (builder, _out) = captured();
    let mut interp = builder.build().expect("build");
    let err = interp
        .run_source("import std.math\n")
        .expect_err("std.math must not resolve by default");
    assert_eq!(err.kind(), "io");
    assert!(err.message().contains("module 'std.math' not found"), "{}", err.message());

    // Subset selection enables exactly std.math.
    let (builder, out) = captured();
    let mut interp = builder
        .bundled_modules(levitas::BundledModules::subset(["std.math"]))
        .build()
        .expect("build subset");
    interp
        .run_source("import std.math\nprint(math.idiv(7, 2))\nprint(math.floor(2.7))\nprint(math.pi > 3.14)\n")
        .expect("std.math subset run");
    assert_eq!(out.text(), "3\n2\ntrue\n");

    // Enable-all picks the real bundled registry up too.
    let (builder, out) = captured();
    let mut interp = builder.enable_all_bundled_modules().build().expect("build all");
    interp
        .run_source("from std.math import idiv\nprint(idiv(-7, 2))\n")
        .expect("std.math all run");
    assert_eq!(out.text(), "-4\n");
}

#[test]
fn runtime_parse_kind_error_renders_as_runtime_not_position() {
    // A native runtime failure with kind "parse" is not a lex/parse
    // position error: it renders as 'Error: line N: ...' (SPEC 11.1).
    let (builder, _out) = captured();
    let mut interp = builder.enable_all_bundled_modules().build().expect("build");
    let err = interp
        .run_source("from std.json import parse\nx = parse(\"{bad\")\n")
        .expect_err("json parse failure");
    assert_eq!(err.kind(), "parse");
    assert_eq!(err.line(), 2);
    assert_eq!(err.column(), 0);
    assert!(err.render().starts_with("Error: line 2: "), "{}", err.render());
    assert!(err.message().contains("expected string key"), "{}", err.message());
}

#[test]
fn number_values_round_trip_through_call_function() {
    let mut interp = Interpreter::builder().build().expect("build");
    interp
        .run_source("function id(x) { return x }\nfunction half(x) { return x / 2 }\n")
        .expect("run");
    let id = interp.get_global("id").expect("id");
    assert_eq!(
        interp.call_function(&id, &[Value::Number(Number::Float(2.5))]).expect("id"),
        Value::float(2.5)
    );
    let half = interp.get_global("half").expect("half");
    assert_eq!(
        interp.call_function(&half, &[Value::int(7)]).expect("half"),
        Value::float(3.5)
    );
    let err_report: ErrorReport = interp.run_source("x = \n").expect_err("parse");
    assert_eq!(err_report.kind(), "parse");
}
#[test]
fn builder_bundled_selection_includes_std_cell() {
    // All bundled modules: std.cell works alongside std.math/std.json.
    let mut all = Interpreter::builder()
        .enable_all_bundled_modules()
        .build()
        .expect("build all");
    all.run_source(
        "from std.cell import cell\nfrom std.math import idiv\nfrom std.json import parse\nc = cell(idiv(-7, 2))\nd = parse(\"[1]\")\nfunction getc() { return c.get() }\n",
    )
    .expect("run all");
    let getc = all.get_global("getc").expect("getc");
    assert_eq!(all.call_function(&getc, &[]).expect("call getc"), Value::int(-4));

    // Subset: only std.cell enabled; std.math stays not-found.
    let mut sub = Interpreter::builder()
        .enable_bundled_module("std.cell")
        .build()
        .expect("build subset");
    sub.run_source("from std.cell import cell\nfunction make() { return cell(41).get() }\n")
        .expect("run subset");
    let make = sub.get_global("make").expect("make");
    assert_eq!(sub.call_function(&make, &[]).expect("call make"), Value::int(41));
    assert!(sub.run_source("import std.math\n").is_err());

    // None (default): std.cell is not-found like any other std module.
    let mut none = Interpreter::builder().build().expect("build none");
    assert!(none.run_source("import std.cell\n").is_err());
}

// ---- async host-operation driver configuration (SPEC 10.6) ---------------

#[derive(Clone, Default)]
struct FakeDriver {
    calls: Arc<Mutex<Vec<String>>>,
}

impl HostAsyncDriver for FakeDriver {
    fn name(&self) -> &str {
        "fake-levitas-driver"
    }
    fn register_waker(&self, waker: &HostWaker) -> Result<(), HostError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("register:{}", waker.identity() != 0));
        Ok(())
    }
    fn schedule_wake(&self, delay: Duration, _waker: HostWaker) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(format!("schedule:{}", delay.as_millis()));
        Ok(())
    }
    fn unregister_waker(&self, _waker: &HostWaker) {
        self.calls.lock().unwrap().push("unregister".to_string());
    }
}

#[test]
fn builder_host_async_driver_default_none_and_configured() {
    // Default: no driver, no startup work needed for sync scripts.
    let (builder, out) = captured();
    let mut interp = builder.build().expect("build default");
    assert!(!interp.has_host_async_driver());
    assert!(interp.host_async_driver().is_none());
    interp.run_source("print(\"sync ok\")\n").expect("sync run");
    assert_eq!(out.text(), "sync ok\n");
    assert!(!Interpreter::new().has_host_async_driver());

    // Configured via Arc<dyn HostAsyncDriver>: surfaced, named, usable.
    let fake = FakeDriver::default();
    let calls = fake.calls.clone();
    let (builder, out2) = captured();
    let mut interp = builder
        .host_async_driver(Arc::new(fake))
        .build()
        .expect("build with driver");
    assert!(interp.has_host_async_driver());
    let driver = interp.host_async_driver().expect("driver surfaced");
    assert_eq!(driver.name(), "fake-levitas-driver");
    driver.register_waker(&HostWaker::noop()).expect("register");
    driver.schedule_wake(Duration::from_millis(5), HostWaker::noop()).expect("schedule");
    driver.unregister_waker(&HostWaker::noop());
    assert_eq!(
        calls.lock().unwrap().clone(),
        vec!["register:true".to_string(), "schedule:5".to_string(), "unregister".to_string()]
    );
    // Sync scripts still run unchanged with a driver configured.
    interp.run_source("print(\"with driver\")\n").expect("sync run with driver");
    assert_eq!(out2.text(), "with driver\n");
}

#[test]
fn builder_host_async_driver_generic_and_clear() {
    let fake = FakeDriver::default();
    let calls = fake.calls.clone();
    let interp = Interpreter::builder()
        .with_host_async_driver(fake)
        .build()
        .expect("build generic");
    assert!(interp.has_host_async_driver());
    assert_eq!(interp.host_async_driver().expect("driver").name(), "fake-levitas-driver");
    assert!(calls.lock().unwrap().is_empty());

    let cleared = Interpreter::builder()
        .host_async_driver(Arc::new(FakeDriver::default()))
        .clear_host_async_driver()
        .build()
        .expect("build cleared");
    assert!(!cleared.has_host_async_driver());
    assert!(cleared.host_async_driver().is_none());
}

// ---- async native materialization and lazy execution ----------------------

static ASYNC_PRODUCER_CALLS: AtomicUsize = AtomicUsize::new(0);

struct LaterOp {
    owned: i64,
}
impl HostOp for LaterOp {
    fn poll(&mut self, _context: &HostOpContext) -> Poll<NativeResult> {
        Poll::Ready(Ok(Value::int(self.owned)))
    }
}

fn later_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    ASYNC_PRODUCER_CALLS.fetch_add(1, Ordering::SeqCst);
    let owned = args[0].as_i64()?;
    Ok(AsyncNativeStart::Pending(Box::new(LaterOp { owned })))
}

fn ping_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(7))
}

fn asyncmod_module() -> NativeModule {
    NativeModule::new("myapp.asyncmod")
        .async_function("later", Arity::exact(1), later_fn)
        .function("ping", Arity::exact(0), ping_fn)
}

#[test]
fn async_native_materializes_lazy_task_and_producer_runs_at_start() {
    ASYNC_PRODUCER_CALLS.store(0, Ordering::SeqCst);
    let (builder, out) = captured();
    let mut interp = builder
        .native_module(asyncmod_module())
        .build()
        .expect("build with async module");

    // Metadata/materialization through the Rust embedding surface.
    let ns = interp.load_module("myapp.asyncmod").expect("load asyncmod");
    let later = interp.get_module_export(&ns, "later").expect("later export");
    assert_eq!(later.type_name(), "function");
    assert_eq!(later.repr(), "<native myapp.asyncmod.later>");
    match &later {
        Value::NativeFunction(nf) => {
            assert!(nf.is_async());
            assert_eq!(nf.arity, Arity::exact(1));
        }
        other => panic!("expected native function, got {}", other.type_name()),
    }

    // call_function: arity is checked at the call site; a well-formed
    // call returns a new unstarted lazy task, producer not yet run.
    let err = interp.call_function(&later, &[]).unwrap_err();
    assert_eq!(err.kind(), "arity");
    assert_eq!(err.message(), "later() expects 1 argument(s), got 0");
    let task = interp.call_function(&later, &[Value::int(41)]).expect("async call returns a task");
    assert_eq!(task.type_name(), "task");
    assert_eq!(ASYNC_PRODUCER_CALLS.load(Ordering::SeqCst), 0, "producer must not run outside task start");

    // Script surface: import, type/display, sync exports unaffected;
    // calling returns a lazy task, awaiting runs the producer once.
    interp
        .run_source(
            "import myapp.asyncmod\nprint(type(asyncmod.later))\nprint(asyncmod.later)\n             t = asyncmod.later(41)\nprint(type(t))\nprint(await t)\n             try { asyncmod.later() } catch e { print(e.kind); print(e.message) }\n             print(asyncmod.ping())\n",
        )
        .expect("run asyncmod script");
    let text = out.text();
    assert!(text.starts_with("function\n<native myapp.asyncmod.later>\ntask\n41\n"), "{}", text);
    assert!(text.contains("arity\nlater() expects 1 argument(s), got 0\n"), "{}", text);
    assert!(text.ends_with("7\n"), "{}", text);
    assert_eq!(ASYNC_PRODUCER_CALLS.load(Ordering::SeqCst), 1, "producer runs once, at task start");
}

struct AsyncThing {
    value: i64,
}

fn thing_fetch(_ctx: &mut dyn HostContext, t: &AsyncThing, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    let owned = t.value + args[0].as_i64()?;
    Ok(AsyncNativeStart::Pending(Box::new(LaterOp { owned })))
}

fn make_async_thing(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    HostType::<AsyncThing>::new("async_thing")
        .async_method("fetch", Arity::exact(1), thing_fetch)
        .build()?
        .wrap(AsyncThing { value: 10 })
}

fn hostthings_module() -> NativeModule {
    NativeModule::new("myapp.hostthings").function("make", Arity::exact(0), make_async_thing)
}

#[test]
fn async_host_method_descriptor_and_lazy_task_call() {
    let desc = HostType::<AsyncThing>::new("async_thing")
        .async_method("fetch", Arity::exact(1), thing_fetch)
        .build()
        .expect("descriptor");
    assert_eq!(desc.method_kind("fetch"), Some(MethodKind::Async));
    assert!(desc.is_async_method("fetch"));
    assert_eq!(desc.async_method_names(), vec!["fetch".to_string()]);

    let (builder, out) = captured();
    let mut interp = builder.native_module(hostthings_module()).build().expect("build");
    interp
        .run_source(
            "import myapp.hostthings\nthing = hostthings.make()\nt = thing.fetch(1)\nprint(type(t))\nprint(await t)\n             try { thing.fetch() } catch e { print(e.kind); print(e.message) }\n",
        )
        .expect("run hostthings");
    let text = out.text();
    assert_eq!(text, "task\n11\narity\nfetch() expects 1 argument(s), got 0\n", "{}", text);
}

#[test]
fn builder_lazy_timer_driver_powers_std_time_sleep() {
    let (builder, out) = captured();
    let driver = Arc::new(LazyTimerDriver::new());
    assert!(!driver.thread_started(), "constructing the driver starts no thread");
    let mut interp = builder
        .enable_bundled_module("std.time")
        .host_async_driver(driver.clone() as Arc<dyn HostAsyncDriver>)
        .build()
        .expect("build with lazy timer driver");
    assert!(!driver.thread_started(), "building starts no thread");
    interp.run_source("print(1 + 1)\n").expect("sync script");
    assert!(!driver.thread_started(), "sync scripts start no timer thread");
    interp
        .run_source("import std.time\nprint(type(time.sleep))\nprint(time.unix() > 0)\nawait time.sleep(15)\nprint(\"slept\")\n")
        .expect("sleep script");
    assert_eq!(out.text(), "2\nfunction\ntrue\nslept\n");
    assert!(driver.thread_started(), "first sleep starts the timer thread");
    assert_eq!(driver.pending_wakes(), 0);
}

#[test]
fn builder_spawner_driver_and_thread_safe_stdio_compose_in_child_isolate() {
    struct SharedStdio {
        out: Arc<Mutex<Vec<u8>>>,
    }
    impl ScriptStdio for SharedStdio {
        fn read_line(&mut self, _buf: &mut String) -> Result<usize, io::Error> {
            Ok(0)
        }
        fn write(&mut self, text: &str) -> Result<(), io::Error> {
            self.out.lock().unwrap().extend_from_slice(text.as_bytes());
            Ok(())
        }
        fn flush(&mut self) -> Result<(), io::Error> {
            Ok(())
        }
    }
    struct RecordingSpawner {
        calls: Arc<AtomicUsize>,
    }
    impl IsolateSpawner for RecordingSpawner {
        fn spawn_isolate_thread(
            &self,
            job: Box<dyn FnOnce() + Send + 'static>,
        ) -> Result<IsolateJoinHandle, HostError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            DedicatedThreadIsolateSpawner::new().spawn_isolate_thread(job)
        }
        fn name(&self) -> &str {
            "recording-spawner"
        }
    }

    let out = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(LazyTimerDriver::new());
    let mut interp = Interpreter::builder()
        .enable_bundled_module("std.time")
        .enable_bundled_module("std.isolate")
        .thread_safe_stdio(Box::new(SharedStdio { out: out.clone() }))
        .host_async_driver(driver.clone() as Arc<dyn HostAsyncDriver>)
        .isolate_spawner(Arc::new(RecordingSpawner { calls: calls.clone() }))
        .build()
        .expect("build with spawner, driver, thread-safe stdio");
    assert_eq!(interp.isolate_spawner().expect("spawner surfaced").name(), "recording-spawner");
    assert!(interp.has_host_async_driver());

    // Synchronous work starts neither an isolate thread nor the timer.
    interp.run_source("print(1)\n").expect("sync script");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no isolate thread for a sync script");
    assert!(!driver.thread_started(), "no timer thread for a sync script");

    // The child isolate runs through the recording spawner, inherits
    // the lazy timer driver (its sleep wakes it) and the thread-safe
    // stdio (its print lands in the same buffer), and returns by value.
    interp
        .run_source(
            "from std.isolate import spawn\nfrom std.time import sleep\nasync function work(x) { print(\"child\"); await sleep(10); return x + 1 }\nt = spawn(work, 41)\nprint(await t)\n",
        )
        .expect("isolate sleep script");
    assert_eq!(String::from_utf8(out.lock().unwrap().clone()).expect("utf8"), "1\nchild\n42\n");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one isolate thread created");
    assert!(driver.thread_started(), "child sleep used the inherited lazy timer driver");
    assert_eq!(driver.pending_wakes(), 0);
}

#[test]
fn foreign_async_native_call_function_is_host_error_and_producer_never_runs() {
    static FOREIGN_PROD: AtomicUsize = AtomicUsize::new(0);
    fn foreign_later(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
        FOREIGN_PROD.fetch_add(1, Ordering::SeqCst);
        Ok(AsyncNativeStart::ready(Value::int(args[0].as_i64()?)))
    }
    FOREIGN_PROD.store(0, Ordering::SeqCst);
    let module = NativeModule::new("myapp.foreignasync")
        .async_function("later", Arity::exact(1), foreign_later);
    let (builder, out) = captured();
    let mut a = builder.native_module(module).build().expect("build a");
    let ns = a.load_module("myapp.foreignasync").expect("load in a");
    let later = a.get_module_export(&ns, "later").expect("later export");

    let mut b = Interpreter::builder().build().expect("build b");
    let err = b.call_function(&later, &[Value::int(1)]).unwrap_err();
    assert_eq!(err.kind(), "host");
    assert!(err.message().contains("different interpreter"), "{}", err.message());
    assert_eq!(FOREIGN_PROD.load(Ordering::SeqCst), 0, "foreign call never starts the producer");

    // The defining interpreter still calls it lazily and correctly.
    let task = a.call_function(&later, &[Value::int(3)]).expect("async call in a");
    assert_eq!(task.type_name(), "task");
    assert_eq!(FOREIGN_PROD.load(Ordering::SeqCst), 0, "still lazy until driven");
    a.run_source("import myapp.foreignasync\nprint(await foreignasync.later(3))\n").expect("run in a");
    assert_eq!(out.text(), "3\n");
    assert_eq!(FOREIGN_PROD.load(Ordering::SeqCst), 1);
}

