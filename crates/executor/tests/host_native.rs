#![forbid(unsafe_code)]

use levitas_core::host::{
    HostContext, HostDescriptor, HostError, HostType, MethodKind, NativeExport, NativeModule,
    NativeResult,
};
use levitas_core::{Arity, RuntimeError, TransferSnapshot, Value};
use levitas_syntax::{lexer, parser};
use levitas_executor::Interpreter;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::any::Any;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

static TOUCHES: AtomicUsize = AtomicUsize::new(0);
static INIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static FAIL_INIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static DROPS: AtomicUsize = AtomicUsize::new(0);
static CLOSE_FAIL_CALLS: AtomicUsize = AtomicUsize::new(0);

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
}

// ---- counter host type ---------------------------------------------------

struct Counter {
    value: RefCell<i64>,
    callback: RefCell<Option<levitas_core::Callback>>,
    fail_close: bool,
}

fn counter_display(c: &Counter) -> String {
    format!("<counter {}>", c.value.borrow())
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
    let n = args[0].as_i64()?;
    let mut v = c.value.borrow_mut();
    *v += n;
    Ok(Value::int(*v))
}
fn counter_set(_ctx: &mut dyn HostContext, c: &Counter, args: &[Value]) -> NativeResult {
    *c.value.borrow_mut() = args[0].as_i64()?;
    Ok(Value::None)
}
fn counter_fail(_ctx: &mut dyn HostContext, _c: &Counter, _args: &[Value]) -> NativeResult {
    Err(HostError::io("counter boom"))
}
fn counter_drive(ctx: &mut dyn HostContext, c: &Counter, args: &[Value]) -> NativeResult {
    let callee = args[0].clone();
    let current = *c.value.borrow();
    ctx.call(&callee, &[Value::int(current)])
}
fn counter_store_callback(ctx: &mut dyn HostContext, c: &Counter, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    *c.callback.borrow_mut() = Some(cb);
    Ok(Value::None)
}
fn counter_invoke_stored(ctx: &mut dyn HostContext, c: &Counter, _args: &[Value]) -> NativeResult {
    let cb = c.callback.borrow().clone();
    match cb {
        Some(cb) => ctx.invoke(&cb, &[]),
        None => Err(HostError::host("no callback stored")),
    }
}
fn counter_value_prop(_ctx: &mut dyn HostContext, c: &Counter) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}
fn counter_close(c: &Counter) -> Result<(), HostError> {
    if c.fail_close {
        CLOSE_FAIL_CALLS.fetch_add(1, Ordering::SeqCst);
        Err(HostError::io("close failed"))
    } else {
        Ok(())
    }
}

fn counter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<Counter>::new("counter")
        .display(counter_display)
        .read_only_method("get", Arity::Exact(0), counter_get)
        .mutating_method("inc", Arity::Exact(0), counter_inc)
        .method("add", Arity::Exact(1), MethodKind::Mutating, counter_add)
        .mutating_method("set", Arity::Exact(1), counter_set)
        .read_only_method("fail", Arity::Exact(0), counter_fail)
        .read_only_method("drive", Arity::Exact(1), counter_drive)
        .mutating_method("store_callback", Arity::Exact(1), counter_store_callback)
        .read_only_method("invoke_stored", Arity::Exact(0), counter_invoke_stored)
        .property("value", counter_value_prop)
        .close(counter_close)
        .build()
}

// ---- shared / transfer host types (SPEC 10.6 transfer policies) ----------

struct SharedCounterEv {
    value: Mutex<i64>,
}
fn shared_ev_display(c: &SharedCounterEv) -> String { format!("<evsharedcounter {}>", c.value.lock().unwrap()) }
fn shared_ev_get(_ctx: &mut dyn HostContext, c: &SharedCounterEv, _args: &[Value]) -> NativeResult { Ok(Value::int(*c.value.lock().unwrap())) }
fn shared_ev_inc(_ctx: &mut dyn HostContext, c: &SharedCounterEv, _args: &[Value]) -> NativeResult {
    let mut v = c.value.lock().unwrap();
    *v += 1;
    Ok(Value::int(*v))
}
fn shared_ev_value_prop(_ctx: &mut dyn HostContext, c: &SharedCounterEv) -> NativeResult { Ok(Value::int(*c.value.lock().unwrap())) }
fn shared_ev_close(_c: &SharedCounterEv) -> Result<(), HostError> { Ok(()) }
fn shared_counter_ev_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<SharedCounterEv>::new("evsharedcounter")
        .shared()
        .display(shared_ev_display)
        .read_only_method("get", Arity::Exact(0), shared_ev_get)
        .mutating_method("inc", Arity::Exact(0), shared_ev_inc)
        .property("value", shared_ev_value_prop)
        .close(shared_ev_close)
        .build()
}
fn make_shared_counter_ev_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    shared_counter_ev_descriptor()?.wrap_shared(SharedCounterEv { value: Mutex::new(n) })
}

struct TransferCounterEv {
    value: RefCell<i64>,
}
fn transfer_ev_get(_ctx: &mut dyn HostContext, c: &TransferCounterEv, _args: &[Value]) -> NativeResult { Ok(Value::int(*c.value.borrow())) }
fn transfer_ev_set(_ctx: &mut dyn HostContext, c: &TransferCounterEv, args: &[Value]) -> NativeResult {
    *c.value.borrow_mut() = args[0].as_i64()?;
    Ok(Value::None)
}
fn transfer_ev_transfer(c: &TransferCounterEv) -> Result<Arc<dyn Any + Send + Sync>, HostError> {
    Ok(Arc::new(*c.value.borrow()))
}
fn transfer_ev_restore(payload: &dyn Any) -> Result<TransferCounterEv, HostError> {
    let v = payload.downcast_ref::<i64>().ok_or_else(|| HostError::host("transfer payload has unexpected type"))?;
    Ok(TransferCounterEv { value: RefCell::new(*v) })
}
fn transfer_counter_ev_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<TransferCounterEv>::new("evtransfercounter")
        .display(|c: &TransferCounterEv| format!("<evtransfercounter {}>", c.value.borrow()))
        .read_only_method("get", Arity::Exact(0), transfer_ev_get)
        .mutating_method("set", Arity::Exact(1), transfer_ev_set)
        .transfer(transfer_ev_transfer, transfer_ev_restore)
        .build()
}
fn make_transfer_counter_ev_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    transfer_counter_ev_descriptor()?.wrap(TransferCounterEv { value: RefCell::new(n) })
}

fn counter_value(n: i64, fail_close: bool) -> NativeResult {
    counter_descriptor()?.wrap(Counter {
        value: RefCell::new(n),
        callback: RefCell::new(None),
        fail_close,
    })
}

// ---- value-equality box ---------------------------------------------------

struct NumBox {
    v: i64,
}
fn box_eq(a: &NumBox, b: &NumBox) -> bool { a.v == b.v }
fn box_hash(b: &NumBox) -> u64 { b.v as u64 }
fn box_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<NumBox>::new("box").value_equality(box_eq, box_hash).build()
}

// ---- sequence iterator ----------------------------------------------------

struct Seq {
    items: Vec<Value>,
    pos: Cell<usize>,
    steps: Cell<i64>,
    fail_at: Option<usize>,
}
fn seq_step(s: &Seq) -> Result<Option<Value>, HostError> {
    s.steps.set(s.steps.get() + 1);
    let pos = s.pos.get();
    if s.fail_at == Some(pos) {
        return Err(HostError::io("seq failed at step"));
    }
    if pos >= s.items.len() {
        return Ok(None);
    }
    s.pos.set(pos + 1);
    Ok(Some(s.items[pos].clone()))
}
fn seq_steps(_ctx: &mut dyn HostContext, s: &Seq, _args: &[Value]) -> NativeResult {
    Ok(Value::int(s.steps.get()))
}
fn seq_close(_s: &Seq) -> Result<(), HostError> { Ok(()) }
fn seq_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<Seq>::new("seq")
        .read_only_method("steps", Arity::Exact(0), seq_steps)
        .iterator(seq_step)
        .close(seq_close)
        .build()
}
fn seq_value(items: Vec<Value>, fail_at: Option<usize>) -> NativeResult {
    seq_descriptor()?.wrap(Seq { items, pos: Cell::new(0), steps: Cell::new(0), fail_at })
}

// ---- sort-named host methods ---------------------------------------------

struct PairSorter {
    calls: Cell<i64>,
    last: RefCell<Vec<Value>>,
}
fn pair_sort_fn(_ctx: &mut dyn HostContext, s: &PairSorter, args: &[Value]) -> NativeResult {
    let a = args[0].as_i64()?;
    let b = args[1].as_i64()?;
    s.calls.set(s.calls.get() + 1);
    let pair = vec![Value::int(a), Value::int(b)];
    *s.last.borrow_mut() = pair.clone();
    Ok(Value::list(pair))
}
fn pair_calls_fn(_ctx: &mut dyn HostContext, s: &PairSorter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(s.calls.get()))
}
fn pair_last_fn(_ctx: &mut dyn HostContext, s: &PairSorter, _args: &[Value]) -> NativeResult {
    Ok(Value::list(s.last.borrow().clone()))
}
fn pair_sorter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<PairSorter>::new("pairsorter")
        .mutating_method("sort", Arity::Exact(2), pair_sort_fn)
        .read_only_method("calls", Arity::Exact(0), pair_calls_fn)
        .read_only_method("last", Arity::Exact(0), pair_last_fn)
        .build()
}

struct ZeroSorter {
    calls: Cell<i64>,
}
fn zero_sort_fn(_ctx: &mut dyn HostContext, s: &ZeroSorter, _args: &[Value]) -> NativeResult {
    s.calls.set(s.calls.get() + 1);
    Ok(Value::str("zero"))
}
fn zero_calls_fn(_ctx: &mut dyn HostContext, s: &ZeroSorter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(s.calls.get()))
}
fn zero_sorter_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ZeroSorter>::new("zerosorter")
        .mutating_method("sort", Arity::Exact(0), zero_sort_fn)
        .read_only_method("calls", Arity::Exact(0), zero_calls_fn)
        .build()
}
fn make_pair_sorter_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    pair_sorter_descriptor()?.wrap(PairSorter { calls: Cell::new(0), last: RefCell::new(Vec::new()) })
}
fn make_zero_sorter_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    zero_sorter_descriptor()?.wrap(ZeroSorter { calls: Cell::new(0) })
}

// ---- drop-tracked types -----------------------------------------------------

struct DropBox {
    #[allow(dead_code)]
    v: i64,
}
impl Drop for DropBox {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}
struct DropSeq {
    items: Vec<Value>,
    pos: Cell<usize>,
    fail_at: Option<usize>,
}
impl Drop for DropSeq {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}
fn dropseq_step(s: &DropSeq) -> Result<Option<Value>, HostError> {
    let pos = s.pos.get();
    if s.fail_at == Some(pos) {
        return Err(HostError::io("dropseq failed"));
    }
    if pos >= s.items.len() {
        return Ok(None);
    }
    s.pos.set(pos + 1);
    Ok(Some(s.items[pos].clone()))
}

// ---- captured callback slot --------------------------------------------------

thread_local! {
    static CAPTURED: RefCell<Option<levitas_core::Callback>> = RefCell::new(None);
}

// ---- native functions --------------------------------------------------------

fn add_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let a = args[0].as_i64()?;
    let b = args[1].as_i64()?;
    a.checked_add(b).map(Value::int).ok_or_else(|| HostError::value("integer overflow"))
}
fn make_counter_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    counter_value(n, false)
}
fn make_failing_close_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    counter_value(9, true)
}
fn make_box_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let v = args[0].as_i64()?;
    box_descriptor()?.wrap(NumBox { v })
}
fn make_seq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    seq_value(args[0].as_list()?, None)
}
fn make_fail_seq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    seq_value(args[0].as_list()?, Some(2))
}
fn apply1_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}
fn apply0_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[])
}
fn capture_callback_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    CAPTURED.with(|cell| *cell.borrow_mut() = Some(cb));
    Ok(Value::None)
}
fn invoke_captured_fn(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let cb = CAPTURED.with(|cell| cell.borrow().clone());
    match cb {
        Some(cb) => ctx.invoke(&cb, &[]),
        None => Err(HostError::host("no callback captured")),
    }
}
fn to_int_strict_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_i64().map(Value::int)
}
fn to_float_strict_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_f64().map(Value::float)
}
fn to_bool_strict_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_bool().map(Value::Bool)
}
fn to_text_strict_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_string().map(Value::str_owned)
}
fn to_bytes_strict_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_bytes_vec().map(Value::bytes)
}
fn list_len_checked_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    args[0].as_list().map(|items| Value::int(items.len() as i64))
}
fn make_nan_map_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Value::checked_map(vec![(Value::float(f64::NAN), Value::int(1))])
}
fn make_num_map_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Value::checked_map(vec![
        (Value::int(1), Value::str("int")),
        (Value::float(1.0), Value::str("float")),
    ])
}
fn fail_io_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Err(HostError::io("disk boom"))
}
fn touch_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    TOUCHES.fetch_add(1, Ordering::SeqCst);
    Ok(Value::None)
}
fn drop_count_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(DROPS.load(Ordering::SeqCst) as i64))
}
fn count_args_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args.len() as i64))
}
fn ping_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::str("pong"))
}
fn hidden_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(1))
}
fn make_dropbox_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    HostType::<DropBox>::new("dropbox").build()?.wrap(DropBox { v: 1 })
}
fn make_drop_seq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let desc = HostType::<DropSeq>::new("dropseq").iterator(dropseq_step).build()?;
    desc.wrap(DropSeq { items: args[0].as_list()?, pos: Cell::new(0), fail_at: None })
}
fn make_drop_fail_seq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let desc = HostType::<DropSeq>::new("dropseq").iterator(dropseq_step).build()?;
    desc.wrap(DropSeq { items: args[0].as_list()?, pos: Cell::new(0), fail_at: Some(1) })
}

fn lazy_init_hook(_ctx: &mut dyn HostContext) -> Result<Vec<NativeExport>, HostError> {
    INIT_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(vec![
        NativeExport::function("ping", Arity::Exact(0), ping_fn),
        NativeExport::constant("answer", Value::int(42)),
        NativeExport::constant("_secret", Value::int(1)),
    ])
}
fn failing_init_hook(_ctx: &mut dyn HostContext) -> Result<Vec<NativeExport>, HostError> {
    FAIL_INIT_CALLS.fetch_add(1, Ordering::SeqCst);
    Err(HostError::host("init boom"))
}

fn test_module() -> NativeModule {
    NativeModule::new("myapp.test")
        .function("add", Arity::Exact(2), add_fn)
        .function("make_counter", Arity::Range(0, Some(1)), make_counter_fn)
        .function("make_failing_close", Arity::Exact(0), make_failing_close_fn)
        .function("make_shared_counter_ev", Arity::Range(0, Some(1)), make_shared_counter_ev_fn)
        .function("make_transfer_counter_ev", Arity::Range(0, Some(1)), make_transfer_counter_ev_fn)
        .function("make_box", Arity::Exact(1), make_box_fn)
        .function("make_seq", Arity::Exact(1), make_seq_fn)
        .function("make_fail_seq", Arity::Exact(1), make_fail_seq_fn)
        .function("apply1", Arity::Exact(2), apply1_fn)
        .function("apply0", Arity::Exact(1), apply0_fn)
        .function("capture_callback", Arity::Exact(1), capture_callback_fn)
        .function("invoke_captured", Arity::Exact(0), invoke_captured_fn)
        .function("to_int_strict", Arity::Exact(1), to_int_strict_fn)
        .function("to_float_strict", Arity::Exact(1), to_float_strict_fn)
        .function("to_bool_strict", Arity::Exact(1), to_bool_strict_fn)
        .function("to_text_strict", Arity::Exact(1), to_text_strict_fn)
        .function("to_bytes_strict", Arity::Exact(1), to_bytes_strict_fn)
        .function("list_len_checked", Arity::Exact(1), list_len_checked_fn)
        .function("make_nan_map", Arity::Exact(0), make_nan_map_fn)
        .function("make_num_map", Arity::Exact(0), make_num_map_fn)
        .function("fail_io", Arity::Exact(0), fail_io_fn)
        .function("touch", Arity::Exact(0), touch_fn)
        .function("drop_count", Arity::Exact(0), drop_count_fn)
        .function("make_dropbox", Arity::Exact(0), make_dropbox_fn)
        .function("make_drop_seq", Arity::Exact(1), make_drop_seq_fn)
        .function("make_drop_fail_seq", Arity::Exact(1), make_drop_fail_seq_fn)
        .function("make_pair_sorter", Arity::Exact(0), make_pair_sorter_fn)
        .function("make_zero_sorter", Arity::Exact(0), make_zero_sorter_fn)
        .function("count_args", Arity::Range(1, None), count_args_fn)
        .constant("answer", Value::int(42))
        .constant("_secret", Value::int(99))
        .function("_hidden", Arity::Exact(0), hidden_fn)
        .constant("exported_counter", counter_value(7, false).expect("valid counter"))
        .host_type(counter_descriptor().expect("valid counter descriptor"))
        .host_type(box_descriptor().expect("valid box descriptor"))
        .host_type(seq_descriptor().expect("valid seq descriptor"))
        .host_type(pair_sorter_descriptor().expect("valid pair sorter descriptor"))
        .host_type(zero_sorter_descriptor().expect("valid zero sorter descriptor"))
        .host_type(shared_counter_ev_descriptor().expect("valid shared counter descriptor"))
        .host_type(transfer_counter_ev_descriptor().expect("valid transfer counter descriptor"))
}

fn lazy_module() -> NativeModule {
    NativeModule::new("myapp.lazy").init(lazy_init_hook)
}
fn failing_module() -> NativeModule {
    NativeModule::new("myapp.failmod").init(failing_init_hook)
}

// ---- harness -----------------------------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-host-{}-{}-{}", std::process::id(), name, n));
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

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn repl_interp(name: &str) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    let mut interp = Interpreter::new();
    interp.register_native_module(test_module()).expect("register test module");
    interp.set_project_root(project.dir.clone());
    (project, interp)
}

fn run_value(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run").expect("expected trailing value")
}

fn run_err(interp: &mut Interpreter, src: &str) -> RuntimeError {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("script should fail")
}

// ---- tests -------------------------------------------------------------------

#[test]
fn host_value_basics_display_type_truthy_copy_identity_and_map_key() {
    let (_p, mut interp) = repl_interp("basics");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(5)
alias = h
m = {}
m[h] = "found"
[type(h), string(h), boolean(h), h == alias, h == h.copy(), make_counter(5) == h, m[h], h.value]
"#);
    assert_eq!(v.repr(), "[\"host\", \"<counter 5>\", true, true, true, false, \"found\", 5]");
}

#[test]
fn value_equality_box_uses_eq_and_hash_as_map_key() {
    let (_p, mut interp) = repl_interp("boxeq");
    let v = run_value(&mut interp, r#"
from myapp.test import make_box
a = make_box(3)
b = make_box(3)
c = make_box(4)
m = {a: "x"}
m[c] = "y"
[a == b, a == c, {make_box(1): "lit"}[make_box(1)], m[b], m.length(), {a: 1} == {b: 1}]
"#);
    assert_eq!(v.repr(), "[true, false, \"lit\", \"x\", 2, true]");
}

#[test]
fn value_equality_without_hash_is_rejected() {
    let e = HostType::<NumBox>::new("box").equality(box_eq).build().unwrap_err();
    assert_eq!(e.kind(), "host");
    assert!(e.message().contains("without a hash"), "{}", e.message());
    let e2 = HostType::<NumBox>::new("box").hash(box_hash).build().unwrap_err();
    assert!(e2.message().contains("without a hash") || e2.message().contains("equality"), "{}", e2.message());
    // Descriptor wrap with the wrong concrete type is an error, not a panic.
    let desc = counter_descriptor().unwrap();
    let e3 = desc.wrap(NumBox { v: 1 }).unwrap_err();
    assert_eq!(e3.kind(), "host");
    assert!(e3.message().contains("does not match"), "{}", e3.message());
}

#[test]
fn readonly_and_mutating_methods_and_property() {
    let (_p, mut interp) = repl_interp("methods");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(5)
a = h.inc()
b = h.add(10)
h.set(2)
[a, b, h.get(), h.value]
"#);
    assert_eq!(v.repr(), "[6, 16, 2, 2]");
}

#[test]
fn mutating_host_methods_work_on_captured_imported_namespace_and_temporaries() {
    let (_p, mut interp) = repl_interp("shared");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter, exported_counter
import myapp.test as m
function make() { h = make_counter(1)
return () => h.inc() }
f = make()
imported_before = exported_counter.inc()
temp_result = make_counter(5).inc()
namespace_after = m.exported_counter.get()
[f(), f(), imported_before, temp_result, exported_counter.get(), namespace_after]
"#);
    assert_eq!(v.repr(), "[2, 3, 8, 6, 8, 8]");
}

#[test]
fn unknown_method_arity_and_keyword_errors() {
    let (_p, mut interp) = repl_interp("methoderrs");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(1)
seen = []
try { h.nope() } catch e { seen = seen + [e.kind, e.message] }
try { h.get(1) } catch e { seen = seen + [e.kind, e.message] }
try { h.get(x = 1) } catch e { seen = seen + [e.kind, e.message] }
try { h.add() } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(
        v.repr(),
        "[\"type\", \"host has no method 'nope'\", \"arity\", \"get() expects 0 argument(s), got 1\", \"arity\", \"get() does not accept keyword arguments\", \"arity\", \"add() expects 1 argument(s), got 0\"]"
    );
}

#[test]
fn property_reads_opt_in_and_missing_property_errors() {
    let (_p, mut interp) = repl_interp("props");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(4)
seen = []
try { x = h.get } catch e { seen = seen + [e.kind, e.message] }
try { y = h.nope } catch e { seen = seen + [e.kind, e.message] }
h.inc()
[seen, h.value]
"#);
    assert_eq!(
        v.repr(),
        "[[\"type\", \"host has no attribute 'get' (methods must be called)\", \"type\", \"host has no attribute 'nope' (methods must be called)\"], 5]"
    );
}

#[test]
fn close_semantics_ok_repeated_close_and_alias_errors() {
    let (_p, mut interp) = repl_interp("closeok");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(3)
alias = h
h.close()
seen = []
try { alias.get() } catch e { seen = seen + [e.kind, e.message] }
try { p = alias.value } catch e { seen = seen + [e.kind, e.message] }
r = h.close()
[seen, r, type(h), string(h)]
"#);
    assert_eq!(
        v.repr(),
        "[[\"host\", \"host value of type 'counter' is closed\", \"host\", \"host value of type 'counter' is closed\"], none, \"host\", \"<counter 3>\"]"
    );
}

#[test]
fn close_failure_still_closes_and_repeated_close_does_not_recall() {
    let _guard = serial_lock();
    let before = CLOSE_FAIL_CALLS.load(Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("closefail");
    let v = run_value(&mut interp, r#"
from myapp.test import make_failing_close
h = make_failing_close()
seen = []
try { h.close() } catch e { seen = seen + [e.kind, e.message] }
r = h.close()
try { h.get() } catch e { seen = seen + [e.kind, e.message] }
[seen, r]
"#);
    assert_eq!(
        v.repr(),
        "[[\"io\", \"close failed\", \"host\", \"host value of type 'counter' is closed\"], none]"
    );
    assert_eq!(CLOSE_FAIL_CALLS.load(Ordering::SeqCst), before + 1);
}

#[test]
fn type_without_close_has_no_close_method() {
    let (_p, mut interp) = repl_interp("noclose");
    let v = run_value(&mut interp, r#"
from myapp.test import make_box
b = make_box(1)
seen = []
try { b.close() } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(v.repr(), "[\"type\", \"host has no method 'close'\"]");
}

#[test]
fn drop_releases_resource_when_last_handle_drops() {
    let _guard = serial_lock();
    let before = DROPS.load(Ordering::SeqCst);
    let (project, mut interp) = repl_interp("droprelease");
    let v = run_value(&mut interp, r#"
from myapp.test import make_dropbox
b = make_dropbox()
type(b)
"#);
    assert_eq!(v.repr(), "\"host\"");
    assert_eq!(DROPS.load(Ordering::SeqCst), before, "handle still held by interpreter global");
    drop(interp);
    assert_eq!(DROPS.load(Ordering::SeqCst), before + 1, "last handle drop must release the resource");
    drop(project);
}

#[test]
fn reentrancy_callback_calls_back_into_same_handle_without_panic() {
    let (_p, mut interp) = repl_interp("reenter");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(10)
function cb(n) { h.inc()
return h.value + n }
r = h.drive(cb)
[r, h.get()]
"#);
    assert_eq!(v.repr(), "[21, 11]");
}

#[test]
fn host_context_call_defaults_and_error_crossing_preserves_kind_message() {
    let (_p, mut interp) = repl_interp("callcross");
    let v = run_value(&mut interp, r#"
from myapp.test import apply1
function plus(a, b = 100) { return a + b }
function boom(x) { throw "kaboom" }
seen = []
try { apply1(boom, 1) } catch e { seen = seen + [e.kind, e.message] }
caught = none
try { apply1(boom, 2) } catch e { caught = e }
try { throw caught } catch e2 { again = e2 }
[apply1(plus, 5), seen, caught == again]
"#);
    assert_eq!(v.repr(), "[105, [\"user\", \"kaboom\"], true]");
}

#[test]
fn callback_stored_in_host_object_invokes_script_closure() {
    let (_p, mut interp) = repl_interp("storedcb");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(0)
box = [40]
function cb() { box[0] += 1
return box[0] }
h.store_callback(cb)
a = h.invoke_stored()
b = h.invoke_stored()
[a, b, box]
"#);
    assert_eq!(v.repr(), "[41, 42, [42]]");
}

#[test]
fn callback_error_crosses_back_through_invoke() {
    let (_p, mut interp) = repl_interp("cberr");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(0)
function boom() { throw "stored boom" }
h.store_callback(boom)
seen = []
try { h.invoke_stored() } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(v.repr(), "[\"user\", \"stored boom\"]");
}

#[test]
fn callback_after_interpreter_gone_is_host_error() {
    let (_p, mut interp) = repl_interp("cbgone");
    let v = run_value(&mut interp, r#"
from myapp.test import capture_callback, invoke_captured
function cb() { return 42 }
capture_callback(cb)
invoke_captured()
"#);
    assert_eq!(v.repr(), "42");
    drop(interp);
    drop(_p);
    let (_p2, mut interp2) = repl_interp("cbgone2");
    let v2 = run_value(&mut interp2, r#"
from myapp.test import invoke_captured
seen = []
try { invoke_captured() } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(v2.repr(), "[\"host\", \"callback belongs to a different interpreter\"]");
}

#[test]
fn shared_host_value_aliasing_and_close_across_aliases() {
    let (_p, mut interp) = repl_interp("evshared");
    let v = run_value(&mut interp, r#"
from myapp.test import make_shared_counter_ev
h = make_shared_counter_ev(5)
alias = h.copy()
h.inc()
alias.inc()
seen = []
alias.close()
try { h.get() } catch e { seen = seen + [e.kind, e.message] }
again = alias.close()
[alias == h, string(h), seen, again]
"#);
    assert_eq!(v.repr(), "[true, \"<evsharedcounter 7>\", [\"host\", \"host value of type 'evsharedcounter' is closed\"], none]");
}

#[test]
fn transfer_host_value_snapshot_independence_from_executor_value() {
    let (_p, mut interp) = repl_interp("evtransfer");
    let source = run_value(&mut interp, "from myapp.test import make_transfer_counter_ev\nmake_transfer_counter_ev(3)");
    let counter_of = |v: &Value| match v {
        Value::Host(h) => h.downcast_ref::<TransferCounterEv>().expect("transfer counter").value.borrow().clone(),
        other => panic!("expected host, got {}", other.type_name()),
    };
    let snap = TransferSnapshot::from_value(&source).expect("snapshot");
    let dest1 = snap.materialize_default().expect("materialize 1");
    assert_eq!(counter_of(&dest1), 3);
    match &dest1 {
        Value::Host(h) => *h.downcast_ref::<TransferCounterEv>().expect("dest").value.borrow_mut() = 9,
        _ => panic!("expected host"),
    }
    assert_eq!(counter_of(&source), 3, "source unaffected by destination mutation");
    let dest2 = snap.materialize_default().expect("materialize 2");
    assert_eq!(counter_of(&dest2), 3, "repeated materialize produces a fresh independent copy");
}

#[test]
fn shared_host_value_snapshot_aliases_same_resource_from_executor_value() {
    let (_p, mut interp) = repl_interp("evsharedsnap");
    let source = run_value(&mut interp, "from myapp.test import make_shared_counter_ev\nmake_shared_counter_ev(4)");
    let snap = TransferSnapshot::from_value(&source).expect("snapshot");
    assert_eq!(snap.shared_host_handles().len(), 1);
    let dest = snap.materialize_default().expect("materialize");
    assert_eq!(dest, source);
    match &dest {
        Value::Host(h) => *h.downcast_ref::<SharedCounterEv>().expect("dest").value.lock().unwrap() = 44,
        _ => panic!("expected host"),
    }
    let source_value = match &source {
        Value::Host(h) => *h.downcast_ref::<SharedCounterEv>().expect("source").value.lock().unwrap(),
        _ => panic!("expected host"),
    };
    assert_eq!(source_value, 44, "shared destination and source are the same resource");
}

#[test]
fn iterator_next_pairs_sticky_exhaustion_and_none_element() {
    let (_p, mut interp) = repl_interp("iternext");
    let v = run_value(&mut interp, r#"
from myapp.test import make_seq
it = make_seq([none, 7])
a = it.next()
b = it.next()
c = it.next()
d = it.next()
seen = []
try { it.next(1) } catch e { seen = seen + [e.kind, e.message] }
[a, b, c, d, it.steps(), seen, string(it)]
"#);
    assert_eq!(
        v.repr(),
        "[[true, none], [true, 7], [false, none], [false, none], 3, [\"arity\", \"next() expects 0 argument(s), got 1\"], \"<host seq>\"]"
    );
}

#[test]
fn iterator_for_is_lazy_one_step_per_iteration_no_prefetch_on_break() {
    let (_p, mut interp) = repl_interp("iterlazy");
    let v = run_value(&mut interp, r#"
from myapp.test import make_seq
it = make_seq([10, 20, 30, 40])
seen = []
for x in it { seen = seen + [x]
if x == 20 { break } }
[seen, it.steps()]
"#);
    assert_eq!(v.repr(), "[[10, 20], 2]");
}

#[test]
fn iterator_for_alias_advance_inside_body_consumes_same_position() {
    let (_p, mut interp) = repl_interp("iteralias");
    let v = run_value(&mut interp, r#"
from myapp.test import make_seq
it = make_seq([1, 2, 3, 4])
seen = []
for x in it { seen = seen + [x]
pair = it.next()
if pair[0] { seen = seen + pair } }
[seen, it.steps()]
"#);
    assert_eq!(v.repr(), "[[1, true, 2, 3, true, 4], 5]");
}

#[test]
fn iterator_for_error_propagates_catchable_finally_runs_and_handle_released() {
    let _guard = serial_lock();
    let before = DROPS.load(Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("iterfail");
    let v = run_value(&mut interp, r#"
from myapp.test import make_drop_fail_seq, drop_count
seen = []
fin = false
try { for x in make_drop_fail_seq([1, 2, 3]) { seen = seen + [x] } } catch e { seen = seen + [e.kind, e.message] } finally { fin = true }
[seen, fin, drop_count()]
"#);
    assert_eq!(v.repr(), format!("[[1, \"io\", \"dropseq failed\"], true, {}]", before + 1));
}

#[test]
fn iterator_drop_on_loop_completion_releases_temporary_handle() {
    let _guard = serial_lock();
    let before = DROPS.load(Ordering::SeqCst);
    let (_p, mut interp) = repl_interp("iterdrop");
    let v = run_value(&mut interp, r#"
from myapp.test import make_drop_seq, drop_count
seen = []
for x in make_drop_seq([5, 6]) { seen = seen + [x] }
[seen, drop_count()]
"#);
    assert_eq!(v.repr(), format!("[[5, 6], {}]", before + 1));
}

#[test]
fn closed_iterator_next_and_for_are_errors_not_done() {
    let (_p, mut interp) = repl_interp("iterclosed");
    let v = run_value(&mut interp, r#"
from myapp.test import make_seq
it = make_seq([1])
it.close()
seen = []
try { it.next() } catch e { seen = seen + [e.kind, e.message] }
try { for x in it { seen = seen + ["bad"] } } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(
        v.repr(),
        "[\"host\", \"host value of type 'seq' is closed\", \"host\", \"host value of type 'seq' is closed\"]"
    );
}

#[test]
fn non_iterator_host_rejects_iteration_length_enumerate_index_slice_and_ordering() {
    let (_p, mut interp) = repl_interp("hostreject");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(5)
seen = []
try { for x in h { seen = seen + ["bad"] } } catch e { seen = seen + [e.kind, e.message] }
try { n = length(h) } catch e { seen = seen + [e.kind, e.message] }
try { n = enumerate(h) } catch e { seen = seen + [e.kind, e.message] }
try { n = h[0] } catch e { seen = seen + [e.kind, e.message] }
try { n = h[0:1] } catch e { seen = seen + [e.kind, e.message] }
try { n = h < h } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(
        v.repr(),
        "[\"type\", \"cannot iterate over host\", \"type\", \"length() of <counter 5> (type host)\", \"type\", \"enumerate() expects a list, string, map or bytes, got host\", \"type\", \"cannot index <counter 5> (type host)\", \"type\", \"cannot slice <counter 5> (type host)\", \"type\", \"cannot compare host and host\"]"
    );
}

#[test]
fn conversions_fail_with_type_kind_and_succeed_without_coercion() {
    let (_p, mut interp) = repl_interp("conversions");
    let v = run_value(&mut interp, r#"
from myapp.test import to_int_strict, to_float_strict, to_bool_strict, to_text_strict, to_bytes_strict, list_len_checked
seen = []
try { to_int_strict(1.0) } catch e { seen = seen + [e.kind, e.message] }
try { to_int_strict("x") } catch e { seen = seen + [e.kind, e.message] }
try { to_float_strict("x") } catch e { seen = seen + [e.kind, e.message] }
try { to_bool_strict(1) } catch e { seen = seen + [e.kind, e.message] }
try { to_text_strict(1) } catch e { seen = seen + [e.kind, e.message] }
try { to_bytes_strict("x") } catch e { seen = seen + [e.kind, e.message] }
try { list_len_checked(1) } catch e { seen = seen + [e.kind, e.message] }
[to_int_strict(3), to_float_strict(2), to_bool_strict(true), to_text_strict("hi"), string(to_bytes_strict(b"hi")), list_len_checked([1, 2]), seen]
"#);
    assert_eq!(
        v.repr(),
        "[3, 2, true, \"hi\", \"b\\\"hi\\\"\", 2, [\"type\", \"expected integer, got number\", \"type\", \"expected integer, got string\", \"type\", \"expected number, got string\", \"type\", \"expected bool, got number\", \"type\", \"expected string, got number\", \"type\", \"expected bytes, got string\", \"type\", \"expected list, got number\"]]"
    );
}

#[test]
fn checked_map_construction_rejects_nan_keys_and_identifies_numeric_keys() {
    let (_p, mut interp) = repl_interp("checkedmap");
    let v = run_value(&mut interp, r#"
from myapp.test import make_nan_map, make_num_map
seen = []
try { make_nan_map() } catch e { seen = seen + [e.kind, e.message] }
m = make_num_map()
[seen, m.length(), m[1], m[1.0]]
"#);
    assert_eq!(v.repr(), "[[\"value\", \"cannot use NaN as a map key\"], 1, \"float\", \"float\"]");
}

#[test]
fn native_function_display_identity_arity_and_keyword_rejection() {
    let (_p, mut interp) = repl_interp("nativefn");
    let v = run_value(&mut interp, r#"
import myapp.test as m
from myapp.test import add
f = m.add
seen = []
try { m.add(1) } catch e { seen = seen + [e.kind, e.message] }
try { add(1, 2, bogus = 3) } catch e { seen = seen + [e.kind, e.message] }
[type(add), string(add), m.add == add, f == add, add(2, 3), seen]
"#);
    assert_eq!(
        v.repr(),
        "[\"function\", \"<native myapp.test.add>\", true, true, 5, [\"arity\", \"add() expects 2 argument(s), got 1\", \"arity\", \"native function myapp.test.add() does not accept keyword arguments\"]]"
    );
}

#[test]
fn native_function_range_arity_open_ended() {
    let (_p, mut interp) = repl_interp("rangearity");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter, count_args
seen = []
try { make_counter(1, 2) } catch e { seen = seen + [e.kind, e.message] }
try { count_args() } catch e { seen = seen + [e.kind, e.message] }
[seen, count_args(1, 2, 3), make_counter().get()]
"#);
    assert_eq!(
        v.repr(),
        "[[\"arity\", \"make_counter() expects 0 or 1 argument(s), got 2\", \"arity\", \"count_args() expects at least 1 argument(s), got 0\"], 3, 0]"
    );
}

#[test]
fn native_module_exports_are_frozen_and_private_names_hidden() {
    let (_p, mut interp) = repl_interp("frozen");
    let v = run_value(&mut interp, r#"
import myapp.test as m
from myapp.test import answer
seen = []
try { m.answer = 9 } catch e { seen = seen + [e.kind, e.message] }
try { s = m._secret } catch e { seen = seen + [e.kind, e.message] }
try { m._hidden() } catch e { seen = seen + [e.kind, e.message] }
[answer, seen]
"#);
    assert_eq!(
        v.repr(),
        "[42, [\"immutable\", \"module 'myapp.test' is read-only: cannot assign '.answer'\", \"value\", \"name '_secret' in module 'myapp.test' is private\", \"value\", \"name '_hidden' in module 'myapp.test' is private\"]]"
    );
    // A bare assignment to the imported name in a later REPL input is the
    // runtime read-only error (inside the importing script itself the
    // static import-collision scan reports it at load time instead).
    let v2 = run_value(&mut interp, r#"
seen = []
try { answer = 9 } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(v2.repr(), "[\"immutable\", \"cannot assign to imported binding 'answer'\"]");
}

#[test]
fn registration_validation_rejects_std_duplicates_and_bad_names() {
    let mut interp = Interpreter::new();
    let e = interp.register_native_module(NativeModule::new("std")).unwrap_err();
    assert!(e.contains("'std' is reserved"), "{}", e);
    let e = interp.register_native_module(NativeModule::new("std.foo")).unwrap_err();
    assert!(e.contains("'std' is reserved"), "{}", e);
    interp.register_native_module(test_module()).expect("first registration");
    let e = interp.register_native_module(test_module()).unwrap_err();
    assert!(e.contains("already registered"), "{}", e);

    for bad in ["myapp.", "myapp..x", "9bad", "", ".myapp", "my-app"] {
        let e = interp.register_native_module(NativeModule::new(bad)).unwrap_err();
        assert!(e.contains("invalid native module name"), "{} -> {}", bad, e);
    }
    let dup = NativeModule::new("myapp.dup")
        .function("add", Arity::Exact(2), add_fn)
        .constant("add", Value::int(1));
    let e = interp.register_native_module(dup).unwrap_err();
    assert!(e.contains("duplicate export 'add'"), "{}", e);
    for bad_export in ["a-b", "9x", "if", "with space"] {
        let m = NativeModule::new("myapp.bad").constant(bad_export, Value::int(1));
        let e = interp.register_native_module(m).unwrap_err();
        assert!(e.contains("invalid export name"), "{} -> {}", bad_export, e);
    }
    let bad_arity = NativeModule::new("myapp.badarity").function("f", Arity::Range(2, Some(1)), add_fn);
    let e = interp.register_native_module(bad_arity).unwrap_err();
    assert!(e.contains("invalid arity"), "{}", e);
}

#[test]
fn lazy_init_not_run_until_import_once_per_interpreter() {
    let _guard = serial_lock();
    let before = INIT_CALLS.load(Ordering::SeqCst);
    let project = TempProject::new("lazyinit");
    let mut interp = Interpreter::new();
    interp.register_native_module(lazy_module()).expect("register lazy");
    interp.set_project_root(project.dir.clone());
    let v = run_value(&mut interp, "1 + 1");
    assert_eq!(v.repr(), "2");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), before, "init must not run before import");

    let v = run_value(&mut interp, r#"
import myapp.lazy as l
[l.ping(), l.answer]
"#);
    assert_eq!(v.repr(), "[\"pong\", 42]");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), before + 1);

    let v = run_value(&mut interp, r#"
import myapp.lazy as l2
l2.ping()
"#);
    assert_eq!(v.repr(), "\"pong\"");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), before + 1, "second import in same interpreter must not re-init");

    drop(interp);
    let mut interp2 = Interpreter::new();
    interp2.register_native_module(lazy_module()).expect("register lazy 2");
    interp2.set_project_root(project.dir.clone());
    let v = run_value(&mut interp2, r#"
import myapp.lazy as l3
l3.ping()
"#);
    assert_eq!(v.repr(), "\"pong\"");
    assert_eq!(INIT_CALLS.load(Ordering::SeqCst), before + 2, "new interpreter initializes once more");
}

#[test]
fn lazy_init_failure_aborts_before_importer_body_runs() {
    let _guard = serial_lock();
    let touches_before = TOUCHES.load(Ordering::SeqCst);
    let fails_before = FAIL_INIT_CALLS.load(Ordering::SeqCst);
    let project = TempProject::new("initfail");
    project.write("main.lv", "from myapp.test import touch\nimport myapp.failmod\ntouch()\nresult = 1\n");
    let mut interp = Interpreter::new();
    interp.register_native_module(test_module()).expect("register test");
    interp.register_native_module(failing_module()).expect("register failing");
    let err = interp.run_entry_file(&project.entry()).expect_err("init failure must abort loading");
    assert_eq!(err.kind(), "host", "{}", err);
    assert!(err.msg().contains("init boom"), "{}", err.msg());
    assert_eq!(TOUCHES.load(Ordering::SeqCst), touches_before, "importer body must not run");
    assert_eq!(FAIL_INIT_CALLS.load(Ordering::SeqCst), fails_before + 1);
}

#[test]
fn registry_takes_precedence_over_file_and_file_modules_still_work() {
    let project = TempProject::new("precedence");
    project.write("myapp/test.lv", "v = 999\nfunction val() { return 999 }\n");
    project.write("helper.lv", "function seven() { return 7 }\n");
    project.write("main.lv", "import myapp.test\nimport helper\nresult = [test.answer, test.add(40, 2), helper.seven()]\n");
    let mut interp = Interpreter::new();
    interp.register_native_module(test_module()).expect("register native");
    interp.run_entry_file(&project.entry()).expect("entry should run");
    let v = run_value(&mut interp, "result");
    assert_eq!(v.repr(), "[42, 42, 7]");
}

#[test]
fn from_import_private_and_missing_native_exports_are_load_errors() {
    let project = TempProject::new("privload");
    project.write("main.lv", "from myapp.test import _secret\nresult = 1\n");
    let mut interp = Interpreter::new();
    interp.register_native_module(test_module()).expect("register");
    let err = interp.run_entry_file(&project.entry()).expect_err("private from-import must fail");
    assert!(err.msg().contains("name '_secret' in module 'myapp.test' is private"), "{}", err.msg());

    let project2 = TempProject::new("missload");
    project2.write("main.lv", "from myapp.test import nope\nresult = 1\n");
    let mut interp2 = Interpreter::new();
    interp2.register_native_module(test_module()).expect("register");
    let err2 = interp2.run_entry_file(&project2.entry()).expect_err("missing from-import must fail");
    assert!(err2.msg().contains("module 'myapp.test' has no exported name 'nope'"), "{}", err2.msg());
}

#[test]
fn unregistered_and_std_modules_are_not_found() {
    let project = TempProject::new("notfound");
    let mut interp = Interpreter::new();
    interp.set_project_root(project.dir.clone());
    let e = run_err(&mut interp, "import std.math\n");
    assert_eq!(e.kind(), "io");
    assert!(e.msg().contains("module 'std.math' not found"), "{}", e.msg());

    let project2 = TempProject::new("notfound2");
    let mut interp2 = Interpreter::new();
    interp2.set_project_root(project2.dir.clone());
    let e2 = run_err(&mut interp2, "import nope.mod\n");
    assert_eq!(e2.kind(), "io");
    assert!(e2.msg().contains("module 'nope.mod' not found"), "{}", e2.msg());
}

#[test]
fn native_module_function_error_is_catchable_with_kind() {
    let (_p, mut interp) = repl_interp("fnerr");
    let v = run_value(&mut interp, r#"
from myapp.test import fail_io, make_counter
h = make_counter(1)
seen = []
try { fail_io() } catch e { seen = seen + [e.kind, e.message] }
try { h.fail() } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(v.repr(), "[\"io\", \"disk boom\", \"io\", \"counter boom\"]");
}
#[test]
fn host_sort_method_declared_arity_exact_two_dispatches_and_checks() {
    let (_p, mut interp) = repl_interp("hostsort2");
    let v = run_value(&mut interp, r#"
from myapp.test import make_pair_sorter
h = make_pair_sorter()
r = h.sort(3, 4)
temp = make_pair_sorter().sort(5, 6)
function make() { s = make_pair_sorter()
return () => s.sort(8, 9) }
f = make()
captured = f()
seen = []
try { h.sort(1) } catch e { seen = seen + [e.kind, e.message] }
try { h.sort(1, 2, 3) } catch e { seen = seen + [e.kind, e.message] }
try { h.sort(3, bogus = 4) } catch e { seen = seen + [e.kind, e.message] }
[r, temp, h.calls(), h.last(), captured, seen]
"#);
    assert_eq!(
        v.repr(),
        "[[3, 4], [5, 6], 1, [3, 4], [8, 9], [\"arity\", \"sort() expects 2 argument(s), got 1\", \"arity\", \"sort() expects 2 argument(s), got 3\", \"arity\", \"sort() does not accept keyword arguments\"]]"
    );
}

#[test]
fn host_sort_method_declared_arity_exact_zero_dispatches_and_checks() {
    let (_p, mut interp) = repl_interp("hostsort0");
    let v = run_value(&mut interp, r#"
from myapp.test import make_zero_sorter
h = make_zero_sorter()
r = h.sort()
seen = []
try { h.sort(1, 2) } catch e { seen = seen + [e.kind, e.message] }
try { h.sort(bogus = 1) } catch e { seen = seen + [e.kind, e.message] }
[r, h.calls(), seen]
"#);
    assert_eq!(
        v.repr(),
        "[\"zero\", 1, [\"arity\", \"sort() expects 0 argument(s), got 2\", \"arity\", \"sort() does not accept keyword arguments\"]]"
    );
}

#[test]
fn host_without_sort_method_reports_no_method_for_any_arity() {
    let (_p, mut interp) = repl_interp("hostsortnone");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter
h = make_counter(1)
seen = []
try { h.sort() } catch e { seen = seen + [e.kind, e.message] }
try { h.sort(1) } catch e { seen = seen + [e.kind, e.message] }
try { h.sort(1, 2) } catch e { seen = seen + [e.kind, e.message] }
seen
"#);
    assert_eq!(
        v.repr(),
        "[\"type\", \"host has no method 'sort'\", \"type\", \"host has no method 'sort'\", \"type\", \"host has no method 'sort'\"]"
    );
}

#[test]
fn host_sort_evaluation_order_args_first_then_receiver_once() {
    let (_p, mut interp) = repl_interp("hostsortorder");
    let v = run_value(&mut interp, r#"
from myapp.test import make_pair_sorter
log = []
function track(x) { log.append(x)
return x }
function make_sorter() { log.append("receiver")
return make_pair_sorter() }
r = make_sorter().sort(track(3), track(4))
sorters = [make_pair_sorter()]
function idx() { log.append("idx")
return 0 }
function arg() { log.append("arg")
return 1 }
r2 = sorters[idx()].sort(arg(), 4)
[log, r, r2, sorters[0].calls()]
"#);
    assert_eq!(v.repr(), "[[3, 4, \"receiver\", \"arg\", \"idx\"], [3, 4], [1, 4], 1]");
}

#[test]
fn list_sort_behavior_unchanged_after_host_sort_fix() {
    let (_p, mut interp) = repl_interp("listsortunchanged");
    let v = run_value(&mut interp, r#"
xs = [3, 1, 2]
xs.sort()
desc = [1, 2, 3]
desc.sort((x) => 0 - x)
temp_result = [2, 1].sort()
seen = []
try { xs.sort(1, 2) } catch e { seen = seen + [e.kind, e.message] }
try { (xs).sort(1, 2) } catch e { seen = seen + [e.kind, e.message] }
try { xs.sort(key = 1) } catch e { seen = seen + [e.kind, e.message] }
try { s = "abc".sort() } catch e { seen = seen + [e.kind, e.message] }
[xs, desc, temp_result, seen]
"#);
    assert_eq!(
        v.repr(),
        "[[1, 2, 3], [3, 2, 1], none, [\"arity\", \"sort() expects 0 or 1 argument(s), got 2\", \"arity\", \"sort() expects 0 or 1 argument(s), got 2\", \"arity\", \"sort() does not accept keyword arguments\", \"type\", \"sort() must be called on a list, got string\"]]"
    );
}

#[test]
fn host_values_in_record_fields_methods_equality_and_map_keys() {
    let (_p, mut interp) = repl_interp("hostrecord");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter, make_box
record Holder { h, n }
c = make_counter(5)
p = Holder { h: c, n: 1 }
inc_result = p.h.inc()
p2 = Holder { h: c, n: 1 }
p3 = Holder { h: make_counter(6), n: 1 }
b1 = Holder { h: make_box(3), n: 2 }
b2 = Holder { h: make_box(3), n: 2 }
m = {}
m[p] = "rec"
m[b1] = "boxrec"
seen = []
try { bad = {Holder { h: c, n: float("NaN") }: 1} } catch e { seen = seen + [e.kind, e.message] }
[inc_result, p.h.get(), p == p2, p == p3, b1 == b2, m[p2], m[b2], seen, string(p)]
"#);
    assert_eq!(
        v.repr(),
        "[6, 6, true, false, true, \"rec\", \"boxrec\", [\"value\", \"cannot use NaN as a map key\"], \"Holder { h: <counter 6>, n: 1 }\"]"
    );
}

#[test]
fn host_values_in_enum_fields_match_binding_and_equality() {
    let (_p, mut interp) = repl_interp("hostenum");
    let v = run_value(&mut interp, r#"
from myapp.test import make_counter, make_box
enum Wrap { Box { h }, Empty }
c = make_counter(10)
w = Wrap.Box { h: c }
same = Wrap.Box { h: c }
other = Wrap.Box { h: make_counter(10) }
boxw = Wrap.Box { h: make_box(1) }
boxw2 = Wrap.Box { h: make_box(1) }
r = match w { Wrap.Box { h } => h.inc() Wrap.Empty => 0 }
m = {}
m[w] = "enumkey"
[boxw == boxw2, w == same, w == other, r, c.get(), m[Wrap.Box { h: c }], string(w), type(w)]
"#);
    assert_eq!(
        v.repr(),
        "[true, true, false, 11, 11, \"enumkey\", \"Wrap.Box { h: <counter 11> }\", \"Wrap\"]"
    );
}

#[test]
fn host_iterator_stored_in_record_field_iterates_lazily_in_for() {
    let (_p, mut interp) = repl_interp("hostiterfield");
    let v = run_value(&mut interp, r#"
from myapp.test import make_seq
record Holder { it }
p = Holder { it: make_seq([8, 9, 10]) }
seen = []
for x in p.it { seen = seen + [x]
break }
[seen, p.it.steps()]
"#);
    assert_eq!(v.repr(), "[[8], 1]");
}

#[test]
fn file_module_exported_host_handle_mutates_through_namespace_and_import() {
    let project = TempProject::new("filehost");
    project.write("a.lv", "from myapp.test import make_counter\nshared = make_counter(20)\n");
    project.write("main.lv", "import a\nfrom a import shared\na.shared.inc()\nresult = [shared.get(), a.shared.get(), shared == a.shared]\n");
    let mut interp = Interpreter::new();
    interp.register_native_module(test_module()).expect("register native");
    interp.run_entry_file(&project.entry()).expect("entry should run");
    let v = run_value(&mut interp, "result");
    assert_eq!(v.repr(), "[21, 21, true]");
}

#[test]
fn native_small_arg_slices() {
    let _guard = serial_lock();
    // #153 OP_CALL native arm: zero to five supplied arguments
    // reach the native function as exactly that slice (sized
    // storage up to four, the pre-sized Vec fallback beyond);
    // arity is checked at the call site before the function runs.
    let (_p, mut interp) = repl_interp("smallargs153");
    let v = run_value(
        &mut interp,
        r#"
from myapp.test import count_args
from myapp.test import touch
from myapp.test import add
[count_args(1), count_args(1, 2), count_args(1, 2, 3), count_args(1, 2, 3, 4), count_args(1, 2, 3, 4, 5), touch(), add(20, 22)]
"#,
    );
    assert_eq!(v.repr(), "[1, 2, 3, 4, 5, none, 42]");

    // Each rejected call runs on a fresh interpreter so the import
    // binding and the call sit on known lines (import:1, call:2).
    let err = |src: &str| {
        let (_p, mut interp) = repl_interp("smallargs153err");
        let e = run_err(&mut interp, src);
        format!("err:{}:{}:{}", e.kind(), e.msg(), e.line())
    };
    assert_eq!(
        err("from myapp.test import add\nadd(1)"),
        "err:arity:add() expects 2 argument(s), got 1:2"
    );
    assert_eq!(
        err("from myapp.test import add\nadd(1, 2, 3)"),
        "err:arity:add() expects 2 argument(s), got 3:2"
    );
    assert_eq!(
        err("from myapp.test import touch\ntouch(1)"),
        "err:arity:touch() expects 0 argument(s), got 1:2"
    );
    assert_eq!(
        err("from myapp.test import count_args\ncount_args()"),
        "err:arity:count_args() expects at least 1 argument(s), got 0:2"
    );
    assert_eq!(
        err("from myapp.test import add\nadd(a=1, b=2)"),
        "err:arity:native function myapp.test.add() does not accept keyword arguments:2"
    );
}