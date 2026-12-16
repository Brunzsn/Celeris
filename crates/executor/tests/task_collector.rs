#![forbid(unsafe_code)]

//! Scoped cycle collector extended to task handles (SPEC 10.5/10.7):
//! task-result/frame/awaiter cycles through cells are reclaimed,
//! active/suspended tasks are never collected, completed outcomes
//! live only while a handle is reachable, the task registry evicts
//! completed runtimes instead of leaking them for the interpreter
//! lifetime, and shared-handle-free scripts pay zero collector cost.

use levitas_core::host::{HostContext, HostType, NativeModule, NativeResult};
use levitas_core::{Arity, ChannelShared, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

static DROPS: AtomicUsize = AtomicUsize::new(0);
static COUNTER: AtomicUsize = AtomicUsize::new(0);
static SHARED_CHANNEL: Mutex<Option<Arc<ChannelShared>>> = Mutex::new(None);

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

struct DropBox {
    #[allow(dead_code)]
    id: i64,
}

impl Drop for DropBox {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

fn make_dropbox_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let id = if args.is_empty() { 0 } else { args[0].as_i64()? };
    let desc = HostType::<DropBox>::new("dropbox").display(|b: &DropBox| format!("<dropbox {}>", b.id)).build()?;
    desc.wrap(DropBox { id })
}

fn drop_count_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(DROPS.load(Ordering::SeqCst) as i64))
}

fn make_shared_channel_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let shared = Arc::new(ChannelShared::new(77));
    *SHARED_CHANNEL.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());
    Ok(Value::channel_with_shared(shared))
}

fn shared_channel_count() -> usize {
    SHARED_CHANNEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(Arc::strong_count)
        .unwrap_or(0)
}

fn tcoll_module() -> NativeModule {
    NativeModule::new("myapp.tcoll")
        .function("make_dropbox", Arity::Range(0, Some(1)), make_dropbox_fn)
        .function("drop_count", Arity::Exact(0), drop_count_fn)
        .function("make_shared_channel", Arity::Exact(0), make_shared_channel_fn)
}

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("levitas-tcoll-{}-{}-{}", std::process::id(), name, n));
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

fn repl_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(tcoll_module()).expect("tcoll module");
    interp
}

fn run_ok(interp: &mut Interpreter, src: &str) {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run");
}

fn run_value(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect("script should run").expect("expected trailing value")
}

fn drops() -> usize {
    DROPS.load(Ordering::SeqCst)
}

#[test]
fn task_result_cell_cycle_is_reclaimed() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
async function f() { return [holder, make_dropbox()] }
t = f()
r = await t
holder.set(t)
t = none
r = none
holder = none
"#);
    assert_eq!(drops(), 0, "cycle must be garbage-but-not-yet-collected");
    assert_eq!(interp.collect_scoped_cycles(), 2, "one cell + one task reclaimed");
    assert_eq!(drops(), 1, "dropbox inside the task outcome must drop");
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn unstarted_frame_register_cell_cycle_is_reclaimed() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
async function worker(c, h) { return none }
c = cell(none)
t = worker(c, make_dropbox())
c.set([t])
t = none
c = none
"#);
    assert_eq!(drops(), 0);
    assert_eq!(interp.collect_scoped_cycles(), 2, "cell + unstarted task");
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn unstarted_scope_invoke_args_cell_cycle_is_reclaimed() {
    let _guard = serial_lock();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from std.task import scope
c = cell(none)
t = scope(type, c)
c.set(t)
t = none
c = none
"#);
    assert_eq!(interp.collect_scoped_cycles(), 2, "cell + unstarted scope task cycle");
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn suspended_cycle_is_never_collected_then_reclaimed() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
from std.cell import cell
from myapp.tcoll import make_dropbox, drop_count
async function cyc(holder) {
    h = make_dropbox()
    c = cell(none)
    c.set([c, holder.get(), h])
    await yield_now()
    return none
}
async function main() {
    holder = cell(none)
    t = cyc(holder)
    holder.set(t)
    spawn(t)
    t = none
    await yield_now()
    for i in range(40) { x = cell(none) }
    mid = drop_count()
    await yield_now()
    await yield_now()
    holder = none
    for i in range(40) { y = cell(none) }
    return [mid, drop_count()]
}
await main()
"#);
    assert_eq!(v.repr(), "[0, 1]", "suspended cycle must survive mid-run sweeps, then be reclaimed");
    // A final manual sweep reclaims any remaining completed handles
    // (e.g. main's own task); nothing may be left registered after it.
    let _ = interp.collect_scoped_cycles();
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn awaiter_and_target_cycle_is_reclaimed() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
async function target() { return [holder.get(), make_dropbox()] }
async function waiter(t) { return await t }
async function main() {
    t1 = target()
    t2 = waiter(t1)
    holder.set(t2)
    r = await t2
    t1 = none
    t2 = none
    r = none
    return type(r)
}
await main()
holder = none
"#);
    assert_eq!(drops(), 0);
    assert_eq!(interp.collect_scoped_cycles(), 3, "holder cell + target + waiter");
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_task_count(), 0);
    assert_eq!(interp.live_cell_count(), 0);
}

#[test]
fn mutual_task_cell_cycles_through_containers_records_enums_closures() {
    let _guard = serial_lock();
    let shapes: &[(&str, &str)] = &[
        (
            "listsape",
            r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
c = cell(none)
h = make_dropbox()
async function prod() { return [c, h] }
t = prod()
holder.set(t)
c.set(t)
r = await t
t = none
r = none
c = none
h = none
holder = none
"#,
        ),
        (
            "mapsape",
            r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
c = cell(none)
h = make_dropbox()
async function prod() { return {"cell": c, "h": h} }
t = prod()
holder.set(t)
c.set(t)
r = await t
t = none
r = none
c = none
h = none
holder = none
"#,
        ),
        (
            "recordsape",
            r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
record Node { next, tag }
holder = cell(none)
c = cell(none)
h = make_dropbox()
async function prod() { return Node { next: c, tag: h } }
t = prod()
holder.set(t)
c.set(t)
r = await t
t = none
r = none
c = none
h = none
holder = none
"#,
        ),
        (
            "enumsape",
            r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
enum Box { Wrap { cellv, hv } }
holder = cell(none)
c = cell(none)
h = make_dropbox()
async function prod() { return Box.Wrap { cellv: c, hv: h } }
t = prod()
holder.set(t)
c.set(t)
r = await t
t = none
r = none
c = none
h = none
holder = none
"#,
        ),
        (
            "closuresape",
            r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
async function prod() {
    lc = cell(none)
    hh = make_dropbox()
    f = function() { return lc }
    lc.set([f, hh, holder.get()])
    return f
}
t = prod()
holder.set(t)
r = await t
t = none
r = none
holder = none
"#,
        ),
    ];
    for (name, src) in shapes {
        DROPS.store(0, Ordering::SeqCst);
        let mut interp = repl_interp();
        run_ok(&mut interp, src);
        assert_eq!(drops(), 0, "{} must be garbage-but-not-yet-collected", name);
        let reclaimed = interp.collect_scoped_cycles();
        assert!(reclaimed >= 2, "{} reclaimed at least the cell and the task, got {}", name, reclaimed);
        assert_eq!(drops(), 1, "{} host must drop on collection", name);
        assert_eq!(interp.live_cell_count(), 0, "{}", name);
        assert_eq!(interp.live_task_count(), 0, "{}", name);
    }
}

#[test]
fn completed_task_alias_keeps_cached_outcome_until_handle_dropped() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from myapp.tcoll import make_dropbox
async function prod() { return make_dropbox() }
t = prod()
r = await t
alias = t
t = none
r = none
"#);
    assert_eq!(drops(), 0);
    assert_eq!(interp.collect_scoped_cycles(), 0, "alias keeps the completed task alive");
    assert_eq!(drops(), 0);
    assert_eq!(interp.live_task_count(), 1);
    let v = run_value(&mut interp, "[type(await alias), await alias == await alias]");
    assert_eq!(v.repr(), "[\"host\", true]");
    run_ok(&mut interp, "alias = none\n");
    assert_eq!(interp.collect_scoped_cycles(), 1);
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn reachable_through_capture_keeps_task_and_cell_alive() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
h = make_dropbox()
async function prod() { return [holder, h] }
function make() {
    t = prod()
    holder.set(t)
    return function() { return t }
}
f = make()
"#);
    assert_eq!(interp.collect_scoped_cycles(), 0, "captured task + holder cell cycle is reachable");
    assert_eq!(drops(), 0);
    let v = run_value(&mut interp, "[f() == f(), type(await f())]");
    assert_eq!(v.repr(), "[true, \"list\"]");
    run_ok(&mut interp, "f = none\nholder = none\nh = none\n");
    let reclaimed = interp.collect_scoped_cycles();
    assert!(reclaimed >= 2, "got {}", reclaimed);
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn reachable_from_module_env_keeps_task_alive() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let project = TempProject::new("moduleenv");
    project.write("lib.lv", r#"
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
async function prod() { return [holder, make_dropbox()] }
t = prod()
r = await t
holder.set(t)
"#);
    project.write("main.lv", "import lib\nm = lib\n");
    let mut interp = repl_interp();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    assert_eq!(drops(), 0, "module-env cycle must survive the end-of-entry sweep");
    assert_eq!(interp.collect_scoped_cycles(), 0);
    assert!(interp.live_task_count() >= 1, "module task still registered");
    assert!(interp.live_cell_count() >= 1, "module holder cell still registered");
    let v = run_value(&mut interp, "type(await m.t)");
    assert_eq!(v.repr(), "\"list\"");
}

#[test]
fn many_completed_tasks_are_evicted_and_loop_stays_bounded() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from myapp.tcoll import make_dropbox, drop_count
async function prod(i) { return make_dropbox() }
async function main() {
    for i in range(100) {
        t = prod(i)
        r = await t
        t = none
        r = none
    }
    return drop_count()
}
await main()
"#);
    let during = v.as_i64().expect("drop count");
    assert!(during >= 80, "safepoints must bound completed-task garbage during the loop, got {}", during);
    assert_eq!(interp.live_task_count(), 0, "all completed runtimes evicted once handles are gone");
    assert_eq!(drops(), 100);
}

#[test]
fn owner_child_bookkeeping_pruned_but_child_outcome_survives_via_handle() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from std.task import spawn
from myapp.tcoll import make_dropbox, drop_count
async function child(i) { return make_dropbox() }
async function main() {
    for i in range(50) {
        t = child(i)
        spawn(t)
        r = await t
        t = none
        r = none
    }
    return drop_count()
}
await main()
"#);
    let during = v.as_i64().expect("drop count");
    assert!(during >= 35, "spawned children must be pruned/evicted during the loop, got {}", during);
    assert_eq!(interp.live_task_count(), 0);
    assert_eq!(drops(), 50);

    let mut interp2 = repl_interp();
    let v2 = run_value(&mut interp2, r#"
from std.task import spawn, yield_now
bag = []
async function bad() { throw "childboom" }
async function main() {
    t = bad()
    bag.append(t)
    spawn(t)
    await yield_now()
    await yield_now()
    return 1
}
msg = ""
try { await main() } catch e { msg = e.message }
child = bag[0]
cmsg = ""
try { await child } catch e { cmsg = e.message }
[msg, cmsg, child == bag[0]]
"#);
    assert_eq!(v2.repr(), "[\"childboom\", \"childboom\", true]");
    run_ok(&mut interp2, "bag = []\nchild = none\n");
    assert!(interp2.collect_scoped_cycles() >= 1);
    assert_eq!(interp2.live_task_count(), 0);
}

#[test]
fn channel_leaf_in_garbage_cycle_releases_shared_ref() {
    let _guard = serial_lock();
    *SHARED_CHANNEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.tcoll import make_shared_channel
c = cell(none)
ch = make_shared_channel()
c.set([c, ch])
c = none
ch = none
"#);
    // Static observer + isolate channel-tracking registry Arc +
    // the swept cell's interior wrapper (SPEC 10.7 tracking).
    assert_eq!(shared_channel_count(), 3, "static + tracking registry + swept cell interior");
    assert_eq!(interp.collect_scoped_cycles(), 1);
    assert_eq!(shared_channel_count(), 1, "sweep released the local channel handle");
}

#[test]
fn unobserved_child_error_survives_child_eviction() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    // The child handle is a dropped temporary (stored nowhere) and the
    // owner never awaits it, so its error is unobserved. The junk loop
    // forces scoped sweeps that evict the completed child runtime
    // (proven by bag[0] == 1: the child's cell cycle was collected)
    // before the owner closes; the owner must still fail with the
    // child's error, recorded as plain strings in its owned-child entry.
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
from std.cell import cell
from myapp.tcoll import make_dropbox, drop_count
bag = []
async function bad(c) {
    c.set([c, make_dropbox()])
    throw "childboom"
}
async function main() {
    c = cell(none)
    t = bad(c)
    spawn(t)
    t = none
    c = none
    await yield_now()
    await yield_now()
    for i in range(40) { x = cell(none) }
    bag.append(drop_count())
    return 1
}
msg = ""
try { await main() } catch e { msg = e.kind + "|" + e.message }
[msg, bag[0]]
"#);
    assert_eq!(v.repr(), "[\"user|childboom\", 1]");
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn observed_child_error_does_not_fail_owner_after_eviction() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from std.task import spawn
from std.cell import cell
async function bad() { throw "seen" }
async function main() {
    t = bad()
    spawn(t)
    msg = ""
    try { await t } catch e { msg = e.message }
    t = none
    for i in range(40) { x = cell(none) }
    return [msg, 42]
}
await main()
"#);
    assert_eq!(v.repr(), "[\"seen\", 42]");
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn earliest_unobserved_child_error_wins_after_evictions() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
from std.cell import cell
async function bad1() { throw "first" }
async function bad2() { throw "second" }
async function main() {
    a = bad1()
    spawn(a)
    a = none
    b = bad2()
    spawn(b)
    b = none
    await yield_now()
    await yield_now()
    for i in range(40) { x = cell(none) }
    return 1
}
msg = ""
try { await main() } catch e { msg = e.kind + "|" + e.message }
msg
"#);
    assert_eq!(v.repr(), "\"user|first\"");
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn retained_tasks_appended_to_list_do_not_resweep_full_heap() {
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
async function work(x) { return x }
tasks = []
for i in range(1000) { tasks.append(work(i)) }
length(tasks)
"#);
    assert_eq!(v, Value::int(1000));
    assert_eq!(interp.live_task_count(), 1000, "every retained task stays registered");
    // Deterministic #51 scaling bound: full sweeps are
    // geometrically spaced and total discovered nodes stay
    // linear in the retained count, not quadratic.
    assert!(interp.scoped_sweep_count() <= 24, "full sweeps: {}", interp.scoped_sweep_count());
    assert!(interp.nursery_sweep_count() > 0, "nursery sweeps must engage for large heaps");
    let visited = interp.scoped_collector_nodes_visited();
    assert!(visited <= 30_000, "nodes visited {visited} must stay linear for 1000 retained tasks");
}

#[test]
fn nursery_owner_barrier_child_awaiting_channel_survives_and_completes() {
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
cells = []
for i in range(300) { cells.append(cell(i)) }
"#);
    let nursery_before = interp.nursery_sweep_count();
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
from std.channel import channel
async function child(ch, ch2, out) {
    r = await ch.receive()
    out.set(r[1])
    await ch2.send(out.get())
    return out.get()
}
chs = channel(1)
chs2 = channel(1)
out = cell(-1)
t = child(chs, chs2, out)
spawn(t)
t = none
out = none
await yield_now()
for i in range(300) { cells.append(cell(i)) }
await chs.send(42)
r2 = await chs2.receive()
r2[1]
"#);
    assert_eq!(v, Value::int(42), "suspended dropped-handle child survived nursery sweeps and completed");
    assert!(interp.nursery_sweep_count() > nursery_before, "nursery sweeps ran while the child was suspended");
}

#[test]
fn nursery_waiter_barrier_suspended_main_child_survives_and_completes() {
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
cells = []
for i in range(300) { cells.append(cell(i)) }
"#);
    let nursery_before = interp.nursery_sweep_count();
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
from std.channel import channel
async function child(ch, ch2, out) {
    r = await ch.receive()
    out.set(r[1])
    await ch2.send(out.get())
    return out.get()
}
async function main(ch, ch2, out) { return await child(ch, ch2, out) }
chs = channel(1)
chs2 = channel(1)
out = cell(-1)
mt = main(chs, chs2, out)
spawn(mt)
mt = none
out = none
await yield_now()
for i in range(300) { cells.append(cell(i)) }
await chs.send(43)
r2 = await chs2.receive()
r2[1]
"#);
    assert_eq!(v, Value::int(43), "child awaited by the suspended main task survived nursery sweeps and completed");
    assert!(interp.nursery_sweep_count() > nursery_before, "nursery sweeps ran while main was suspended awaiting the child");
}

#[test]
fn nursery_evicts_young_task_cell_cycle_without_forced_collect() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
cells = []
for i in range(300) { cells.append(cell(i)) }
"#);
    let nursery_before = interp.nursery_sweep_count();
    let v = run_value(&mut interp, r#"
from myapp.tcoll import make_dropbox, drop_count
async function victim(h) { return h }
h = make_dropbox()
t = victim(h)
c = cell(none)
c.set([c, t])
h = none
t = none
c = none
for i in range(32) { cells.append(cell(i)) }
drop_count()
"#);
    assert_eq!(v, Value::int(1), "nursery evicted the young task cycle and dropped its host value");
    assert!(interp.nursery_sweep_count() > nursery_before, "nursery sweep ran (no forced collect in this test)");
    assert_eq!(drops(), 1);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn nursery_evictable_owner_check_is_constant_per_candidate() {
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
cells = []
for i in range(300) { cells.append(cell(i)) }
"#);
    let v = run_value(&mut interp, r#"
from std.task import spawn, yield_now
async function bad() { throw "childboom" }
async function main() {
    for i in range(400) {
        t = bad()
        spawn(t)
        t = none
        await yield_now()
    }
    for i in range(32) { cells.append(cell(i)) }
    return 1
}
msg = ""
try { await main() } catch e { msg = e.kind + "|" + e.message }
msg
"#);
    assert_eq!(v.repr(), "\"user|childboom\"");
    let evaluations = interp.nursery_evictable_evaluations();
    let steps = interp.nursery_evictable_owner_steps();
    assert!(evaluations >= 100, "evictable checks exercised on dropped-handle completed children: {evaluations}");
    assert!(steps <= evaluations, "owner/waiter work per evictable check must be O(1), not an owner-children scan: steps={steps} evaluations={evaluations}");
}

#[test]
fn no_shared_handles_pays_zero_collector_cost() {
    let mut interp = repl_interp();
    let v = run_value(&mut interp, "xs = [1, 2, 3]\nxs.append(4)\nxs.length()");
    assert_eq!(v, Value::int(4));
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(interp.scoped_sweep_count(), 0);
    assert_eq!(interp.live_cell_count(), 0);
    assert_eq!(interp.live_task_count(), 0);
    assert_eq!(interp.collect_cell_cycles(), 0);
    assert_eq!(interp.collect_scoped_cycles(), 0);
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(interp.scoped_sweep_count(), 0);

    // Defining (not calling) an async function creates no task.
    let v = run_value(&mut interp, "async function f() { return 1 }\ntype(f)");
    assert_eq!(v.repr(), "\"function\"");
    assert_eq!(interp.scoped_sweep_count(), 0);
    assert_eq!(interp.live_task_count(), 0);
}

#[test]
fn cancelled_task_cycles_stress_is_reclaimed() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
from myapp.tcoll import make_dropbox, drop_count
async function cyc(c, h) {
    await yield_now()
    return h
}
async function main() {
    ok = 0
    for i in range(40) {
        c = cell(none)
        t = cyc(c, make_dropbox())
        c.set([c, t])
        cancel(t)
        kind = ""
        try { await t } catch e { kind = e.kind }
        if kind == "cancelled" { ok = ok + 1 }
        t = none
        c = none
    }
    return [ok, drop_count()]
}
await main()
"#);
    assert_eq!(v.repr(), "[40, 40]", "every cancelled frame dropbox drops during the loop");
    let _ = interp.collect_scoped_cycles();
    assert_eq!(drops(), 40);
    assert_eq!(interp.live_task_count(), 0);
    assert_eq!(interp.live_cell_count(), 0);

    DROPS.store(0, Ordering::SeqCst);
    let mut interp2 = repl_interp();
    run_ok(&mut interp2, r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
from myapp.tcoll import make_dropbox
holder = cell(none)
async function victim() {
    h = make_dropbox()
    c = cell(none)
    c.set([c, holder.get()])
    try { await yield_now(); await yield_now() } catch e { return [c, h, e.kind] }
    return [c, h, "ran"]
}
t = victim()
holder.set(t)
spawn(t)
await yield_now()
await yield_now()
cancel(t)
r = await t
holder = none
t = none
r = none
"#);
    assert_eq!(drops(), 0, "cancelled result cycle is garbage-but-not-yet-collected");
    let reclaimed = interp2.collect_scoped_cycles();
    assert!(reclaimed >= 2, "holder cell + victim cell + task reclaimed, got {}", reclaimed);
    assert_eq!(drops(), 1);
    assert_eq!(interp2.live_task_count(), 0);
    assert_eq!(interp2.live_cell_count(), 0);
}

