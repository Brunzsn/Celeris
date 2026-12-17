#![forbid(unsafe_code)]

//! Single-isolate async runtime (SPEC 6.7/10.7): lazy async calls, task
//! values and one-shot cached outcomes, await suspension/resumption,
//! the FIFO cooperative scheduler, `std.task.spawn`/`yield_now`,
//! structured ownership, top-level await, and reentrant synchronous
//! host calls. Cooperative cancellation, shielding, and the full
//! structured-scope rules live in `cancellation.rs`.

use levitas_core::host::{HostContext, NativeModule, NativeResult};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn call1_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}

fn call0_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[])
}

fn apply_cb_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let cb = ctx.callback(&args[0]);
    ctx.invoke(&cb, &[args[1].clone()])
}

fn rt_module() -> NativeModule {
    NativeModule::new("myapp.rt")
        .function("call1", Arity::Exact(2), call1_fn)
        .function("call0", Arity::Exact(1), call0_fn)
        .function("apply_cb", Arity::Exact(2), apply_cb_fn)
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-async-{}-{}-{}",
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

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn repl_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(rt_module()).expect("rt module");
    interp
}

fn eval(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

fn eval_repr(interp: &mut Interpreter, src: &str) -> String {
    eval(interp, src).repr()
}

fn eval_err(interp: &mut Interpreter, src: &str) -> RuntimeError {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("script should fail")
}

fn run_entry(name: &str, files: &[(&str, &str)]) -> (TempProject, Interpreter) {
    let project = TempProject::new(name);
    for (rel, contents) in files {
        project.write(rel, contents);
    }
    let mut interp = repl_interp();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    (project, interp)
}

#[test]
fn async_callable_forms_are_plain_functions_returning_tasks() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
async function named(a, b = 2) { return a + b }
byexpr = async function(x) { return x * 3 }
single = async x => x + 1
paren = async (a, b = 5) => a + b
function syncfn() { return 9 }
async function callssync() { return syncfn() + await named(1) }
t = named(1)
[type(named), type(byexpr), type(single), string(named), named == named.copy(), type(t), await named(1), await named(1, 10), await byexpr(4), await single(1), await paren(1), syncfn(), await callssync()]
"#,
    );
    assert_eq!(
        v,
        "[\"function\", \"function\", \"function\", \"<fn named>\", true, \"task\", 3, 11, 12, 2, 6, 9, 12]"
    );
}

#[test]
fn async_captures_and_named_recursion() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
function make() {
    v = 7
    f = async () => v
    v = 9
    return f
}
async function fact(n) {
    if n <= 1 { return 1 }
    return n * await fact(n - 1)
}
factexpr = async function f2(n) {
    if n <= 1 { return 1 }
    return n * await f2(n - 1)
}
[await make()(), await fact(5), await factexpr(4)]
"#,
    );
    assert_eq!(v, "[7, 120, 24]");
}

#[test]
fn lazy_call_defers_defaults_and_body_but_not_arguments() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.cell import cell
log = []
counter = cell(0)
function mark(v) { log.append(v); return v }
async function f(a, bad = mark("default"), also = mark("also")) {
    log.append("body")
    counter.set(counter.get() + 1)
    return [a, bad, also]
}
t = f(mark("arg"))
log.append("after-call")
mid = log.copy()
r = await t
[mid, r, log, counter.get()]
"#,
    );
    assert_eq!(
        v,
        "[[\"arg\", \"after-call\"], [\"arg\", \"default\", \"also\"], [\"arg\", \"after-call\", \"default\", \"also\", \"body\"], 1]"
    );
}

#[test]
fn supplied_arguments_skip_async_defaults() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
log = []
function mark(v) { log.append(v); return v }
async function f(a, bad = mark("default")) { log.append("body"); return [a, bad] }
t = f(1, "given")
r = await t
[log, r]
"#,
    );
    assert_eq!(v, "[[\"body\"], [1, \"given\"]]");
}

#[test]
fn async_defaults_read_earlier_params_and_captures() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
async function f(a, b = a + 1, c = b + 1) { return [a, b, c] }
function make() { v = 5; return async (a, b = a + v) => b }
[await f(1), await f(1, 10), await make()(3)]
"#,
    );
    assert_eq!(v, "[[1, 2, 3], [1, 10, 11], 8]");
}

#[test]
fn async_binding_errors_are_immediate_and_skip_defaults() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
log = []
msgs = []
function mark(v) { log.append(v); return v }
async function f(a, b = mark("dflt")) { log.append("body"); return a }
try { f() } catch e { msgs.append(e.kind + "|" + e.message) }
try { f(1, 2, 3) } catch e { msgs.append(e.kind + "|" + e.message) }
try { f(1, bogus = 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { f(1, a = 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { f(b = 2) } catch e { msgs.append(e.kind + "|" + e.message) }
g = async (a) => a
try { g() } catch e { msgs.append(e.kind + "|" + e.message) }
[msgs, log]
"#,
    );
    assert_eq!(
        v,
        "[[\"arity|function 'f' missing required argument(s): 'a'\", \"arity|function 'f' expects at most 2 argument(s), got 3\", \"arity|function 'f' got an unexpected keyword argument 'bogus'\", \"arity|function 'f' got multiple values for argument 'a'\", \"arity|function 'f' missing required argument(s): 'a'\", \"arity|function '<function>' missing required argument(s): 'a'\"], []]"
    );
}

#[test]
fn host_context_call_on_async_is_lazy_and_binds_immediately() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.rt import call1, call0
log = []
function mark(v) { log.append(v); return v }
async function f(a, b = mark("dflt")) { log.append("body"); return a }
t = call1(f, 3)
after = log.copy()
r = await t
[type(t), after, r, log]
"#,
    );
    assert_eq!(v, "[\"task\", [], 3, [\"dflt\", \"body\"]]");
    // A binding failure through the host bridge raises at the call.
    let v2 = eval_repr(
        &mut interp,
        r#"
msg = ""
try { call0(f) } catch e { msg = e.kind + "|" + e.message }
msg
"#,
    );
    assert_eq!(v2, "\"arity|function 'f' missing required argument(s): 'a'\"");
}

#[test]
fn await_outcomes_are_cached_and_errors_re_raise() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
log = []
async function ok() { log.append("ok-ran"); return 42 }
async function bad() { throw "boom" }
async function main() {
    out = []
    t = ok()
    out.append(await t)
    out.append(await t)
    try { await 5 } catch e { out.append(e.kind + "|" + e.message) }
    try { await "text" } catch e { out.append(e.kind + "|" + e.message) }
    t2 = bad()
    try { await t2 } catch e { out.append(e.kind + "|" + e.message) }
    try { await t2 } catch e { out.append(e.kind + "|" + e.message) }
    return out
}
[await main(), log]
"#,
    );
    assert_eq!(
        v,
        "[[42, 42, \"type|await expects a task, got number\", \"type|await expects a task, got string\", \"user|boom\", \"user|boom\"], [\"ok-ran\"]]"
    );
}

#[test]
fn awaiting_own_task_is_an_error_not_a_deadlock() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
holder = none
async function selfish() { return await holder }
holder = selfish()
msg = ""
try { await holder } catch e { msg = e.kind + "|" + e.message }
msg
"#,
    );
    assert_eq!(v, "\"task|task cannot await itself\"");
}

#[test]
fn multiple_awaiters_wake_fifo_with_the_same_outcome() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function produce() {
    log.append("produce-start")
    await yield_now()
    log.append("produce-end")
    return 7
}
async function waiter(name, t) {
    v = await t
    log.append(name + ":" + string(v))
    return name
}
async function main() {
    shared = produce()
    w1 = waiter("w1", shared)
    w2 = waiter("w2", shared)
    spawn(shared)
    spawn(w1)
    spawn(w2)
    await w1
    await w2
    return log
}
await main()
"#,
    );
    assert_eq!(v, "[\"produce-start\", \"produce-end\", \"w1:7\", \"w2:7\"]");
}

#[test]
fn many_waiters_on_one_blocker_wake_fifo_53() {
    // #53 scaling: W tasks await one incomplete blocker. Each
    // registration is hash membership + tail append (no scan of the
    // existing waiters), and completion drains the waiters in
    // registration order. Each waiter also awaits the same target a
    // second time (the completed-cached path) without disturbing
    // that order. Deterministic structural size, no timing assert.
    const W: usize = 2000;
    let mut src = String::from(
        r#"
from std.task import spawn, yield_now
log = []
async function blocker() {
    await yield_now()
    await yield_now()
    return 7
}
async function waiter(t, i) {
    v = await t
    v2 = await t
    log.append(i)
    return v + v2 + i
}
async function main() {
    shared = blocker()
    spawn(shared)
    handles = []
    for i in range("#,
    );
    src.push_str(&W.to_string());
    src.push_str(
        r#") {
        handles.append(spawn(waiter(shared, i)))
    }
    total = 0
    for h in handles {
        total += await h
    }
    return [total, log]
}
await main()
"#,
    );
    let mut interp = repl_interp();
    let v = eval_repr(&mut interp, &src);
    let expected_log = (0..W).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    let expected_total: i64 = (0..W as i64).sum::<i64>() + 14 * W as i64;
    assert_eq!(v, format!("[{expected_total}, [{expected_log}]]"));
}

#[test]
fn scope_adoption_and_await_waiters_share_one_blocker_53() {
    // #53: the adoption registration path (scope wrapper adopting the
    // shared task) and the plain await path register on the same
    // incomplete target; one completion wakes both, in registration
    // order, with the same cached outcome.
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, scope, yield_now
log = []
async function blocker() {
    await yield_now()
    await yield_now()
    return 7
}
function passthrough(t) { return t }
async function waiter(name, t) {
    v = await t
    log.append(name)
    return v
}
async function main() {
    shared = blocker()
    spawn(shared)
    a = waiter("a", shared)
    spawn(a)
    s = scope(passthrough, shared)
    spawn(s)
    b = waiter("b", shared)
    spawn(b)
    ra = await a
    rs = await s
    rb = await b
    return [ra, rs, rb, log]
}
await main()
"#,
    );
    assert_eq!(v, "[7, 7, 7, [\"a\", \"b\"]]");
}

#[test]
fn spawn_returns_same_handle_continues_parent_and_checks_state() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
async function w() { return 1 }
async function main() {
    out = []
    try { spawn(5) } catch e { out.append(e.kind + "|" + e.message) }
    try { spawn("s") } catch e { out.append(e.kind + "|" + e.message) }
    t = w()
    same = spawn(t)
    out.append(same == t)
    try { spawn(t) } catch e { out.append(e.kind + "|" + e.message) }
    v = await t
    try { spawn(t) } catch e { out.append(e.kind + "|" + e.message) }
    out.append(v)
    return out
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"type|std.task.spawn() argument must be a task, got number\", \"type|std.task.spawn() argument must be a task, got string\", true, \"task|task has already started\", \"task|task has already completed\", 1]"
    );
}

#[test]
fn spawn_from_sync_helper_attaches_to_the_running_task() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
log = []
async function child() { log.append("child-ran"); return 3 }
function spawner(t) { return spawn(t) }
async function main() {
    log.append("before-spawn")
    handle = child()
    same = spawner(handle) == handle
    log.append("after-spawn")
    v = await handle
    return [same, v, log]
}
await main()
"#,
    );
    assert_eq!(v, "[true, 3, [\"before-spawn\", \"after-spawn\", \"child-ran\"]]");
}

#[test]
fn fifo_order_for_spawn_and_yield_now() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function worker(name) {
    log.append(name + "1")
    await yield_now()
    log.append(name + "2")
}
async function main() {
    a = worker("a")
    b = worker("b")
    spawn(a)
    spawn(b)
    log.append("main-yield")
    await yield_now()
    log.append("main-after-yield")
    await a
    await b
    return log
}
await main()
"#,
    );
    assert_eq!(v, "[\"main-yield\", \"a1\", \"b1\", \"main-after-yield\", \"a2\", \"b2\"]");
}

#[test]
fn yield_now_tasks_are_lazy_and_resolve_none() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
import std.task
async function main() {
    a = await task.yield_now()
    b = await task.yield_now()
    return [a == none, b == none, type(task.yield_now())]
}
await main()
"#,
    );
    assert_eq!(v, "[true, true, \"task\"]");
}

#[test]
fn cancellation_slice_apis_are_registered() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
import std.task
[type(task.scope), type(task.shield), type(task.cancel), type(task.spawn), type(task.yield_now)]
"#,
    );
    assert_eq!(v, "[\"function\", \"function\", \"function\", \"function\", \"function\"]");
}

#[test]
fn await_resumes_across_loops_calls_match_and_guards() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
async function id(x) { return x }
async function combine(a, b) { return a + b }
async function main() {
    sum = 0
    for i in [1, 2, 3] { sum = sum + await id(i) }
    total = await combine(await id(10), await id(32))
    choice = match await id(4) {
        4 => "four"
        _ => "other"
    }
    guarded = match await id(7) {
        x if await id(true) => "guarded"
        _ => "plain"
    }
    n = 0
    while n < 3 { n = n + await id(1) }
    return [sum, total, choice, guarded, n]
}
await main()
"#,
    );
    assert_eq!(v, "[6, 42, \"four\", \"guarded\", 3]");
}

#[test]
fn await_inside_try_catch_and_finally() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
async function flaky() { throw "kaput" }
async function ok() { return 5 }
async function main() {
    out = []
    try { await flaky() } catch e { out.append("caught:" + e.message) } finally { out.append("fin") }
    try { await flaky() } catch e { out.append("caught2") } finally { x = await ok(); out.append("fin-await:" + string(x)) }
    try { try { await flaky() } finally { await ok(); out.append("inner-fin") } } catch e { out.append("outer:" + e.message) }
    try { y = await ok(); out.append("try:" + string(y)) } finally { out.append("fin-normal") }
    return out
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"caught:kaput\", \"fin\", \"caught2\", \"fin-await:5\", \"inner-fin\", \"outer:kaput\", \"try:5\", \"fin-normal\"]"
    );
}

#[test]
fn scope_close_waits_children_then_propagates_earliest_unobserved_error() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
log = []
async function fail(msg) { throw msg }
async function ok() { log.append("ok-ran"); return 5 }
async function main() {
    spawn(fail("first-error"))
    spawn(ok())
    spawn(fail("second-error"))
    log.append("main-body-done")
    return "main-value"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(v, "[\"user:first-error\", [\"main-body-done\", \"ok-ran\"]]");
}

#[test]
fn owner_await_observes_child_error_so_scope_close_passes() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
async function fail(msg) { throw msg }
async function main() {
    t = fail("seen-error")
    try { await t } catch e { return "caught:" + e.message }
    return "unreached"
}
await main()
"#,
    );
    assert_eq!(v, "\"caught:seen-error\"");
}

#[test]
fn non_owner_await_does_not_clear_the_owners_obligation() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
async function fail2(msg) { throw msg }
async function observer(t) {
    try { await t } catch e { return "other-saw-it" }
    return "?"
}
async function main() {
    t = fail2("still-pending")
    spawn(t)
    o = observer(t)
    spawn(o)
    r = await o
    return r
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
outcome
"#,
    );
    assert_eq!(v, "\"user:still-pending\"");
}

#[test]
fn abnormal_completion_preserves_the_original_error_after_waiting() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
log = []
async function fail(msg) { log.append("child-ran"); throw msg }
async function main() {
    spawn(fail("child-error"))
    throw "original"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(v, "[\"user:original\", [\"child-ran\"]]");
}

#[test]
fn normal_completion_waits_for_live_children_before_completing() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
log = []
async function slow() { log.append("slow-ran"); return 1 }
async function main() {
    spawn(slow())
    log.append("main-body")
    return "returned"
}
out = await main()
[out, log]
"#,
    );
    assert_eq!(v, "[\"returned\", [\"main-body\", \"slow-ran\"]]");
}

#[test]
fn many_unawaited_children_under_one_owner_complete_38() {
    // Issue #38 repro pattern, scaled in debug: thousands of
    // unawaited trivial children under one owner, then a yield.
    // The pre-fix owner bookkeeping rescanned the children list on
    // every attach/completion/observe, so this took ~n^2 time
    // (30k children took 61.8s in release). The bound below is a
    // generous regression guard only (same style as the other
    // scaling tests in this repo); the deterministic assertions are
    // the completion count and the sum of every child index, which
    // together prove every child ran exactly once, plus bounded
    // live-task bookkeeping afterwards.
    for n in [2000usize, 8000] {
        // Fresh interpreter per size: re-running the same imports in
        // one REPL session would rebind `spawn`/`yield_now`.
        let mut interp = repl_interp();
        let src = r#"
from std.task import spawn, yield_now
log = []
async function quick(i) { log.append(i); return i }
async function main() {
    for i in range(__N__) { spawn(quick(i)) }
    await yield_now()
    return "done"
}
outcome = await main()
total = 0
for x in log { total += x }
[outcome, log.length(), total]
"#
        .replace("__N__", &n.to_string());
        let started = Instant::now();
        let v = eval_repr(&mut interp, &src);
        let elapsed = started.elapsed();
        let expected_sum = n * (n - 1) / 2;
        assert_eq!(v, format!("[\"done\", {}, {}]", n, expected_sum));
        assert!(
            elapsed < Duration::from_secs(20),
            "unawaited children must complete in linear time, n={n} took {elapsed:?}"
        );
        // Completed child runtimes are not retained by the owner:
        // dropped temporaries are evicted, so the registry stays
        // bounded instead of holding n completed entries.
        let live = interp.live_task_count();
        assert!(live < 10, "completed children must be pruned/evicted, n={n} live={live}");
    }
}

#[test]
fn unobserved_error_chosen_by_attachment_not_completion_order_38() {
    // Both error children complete while the owner body is still
    // suspended (on the gate), the second-attached one first. When
    // the body then finishes, scope close must report the error of
    // the first-attached child, not the first to complete (#38
    // indexed selection preserves attachment order).
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function slow_fail() {
    await yield_now()
    await yield_now()
    log.append("slow-ran")
    throw "first-attached"
}
async function fast_fail() { log.append("fast-ran"); throw "second-attached" }
async function gate() {
    await yield_now()
    await yield_now()
    await yield_now()
    return 1
}
async function main() {
    spawn(slow_fail())
    spawn(fast_fail())
    await gate()
    log.append("main-body-done")
    return "main-value"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(
        v,
        "[\"user:first-attached\", [\"fast-ran\", \"slow-ran\", \"main-body-done\"]]"
    );
}

#[test]
fn observing_completed_child_error_clears_scope_obligation_38() {
    // The error child completes (unobserved) while the owner is
    // suspended; the owner's later await delivers and observes it,
    // releasing the completed entry, so scope close then passes.
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
async function fail() { throw "seen-error" }
async function main() {
    t = fail()
    spawn(t)
    await yield_now()
    await yield_now()
    caught = ""
    try { await t } catch e { caught = e.message }
    return caught
}
await main()
"#,
    );
    assert_eq!(v, "\"seen-error\"");
}

#[test]
fn cancelling_owner_with_many_children_cancels_them_all_38() {
    // Cancellation traversal over one owner's many live children:
    // every started child observes the cancellation at its yield
    // point, and the owner completes cancelled. Exercises the
    // indexed incomplete-children collection on the cancel path
    // (#38) at scale.
    let mut interp = repl_interp();
    let started = Instant::now();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now, cancel
from std.cell import cell
holder = cell(none)
started = []
cancelled = []
async function child(i) {
    started.append(i)
    try { await yield_now(); await yield_now() } catch e { cancelled.append(i); return -1 }
    return i
}
async function owner() {
    for i in range(2000) { spawn(child(i)) }
    await yield_now()
    await yield_now()
    return "owner-done"
}
async function canceller() {
    await yield_now()
    await yield_now()
    cancel(holder.get())
}
h = owner()
holder.set(h)
spawn(canceller())
outcome = ""
try { await h } catch e { outcome = e.kind + "|" + e.message }
[outcome, started.length(), cancelled.length()]
"#,
    );
    assert_eq!(v, "[\"cancelled|task cancelled\", 2000, 2000]");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "cancelling many children must stay linear, took {:?}",
        started.elapsed()
    );
}

#[test]
fn completed_child_outcome_stays_cached_through_the_handle() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn
log = []
async function worker() { log.append("worker-ran"); return 9 }
async function main() {
    t = worker()
    spawn(t)
    return t
}
h = await main()
a = await h
b = await h
[a, b, log]
"#,
    );
    assert_eq!(v, "[9, 9, [\"worker-ran\"]]");
}

#[test]
fn reentrant_host_calls_work_around_awaits() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from myapp.rt import call1, apply_cb
log = []
function inc(x) { return x + 1 }
async function ainc(x) { log.append("ainc-body"); return x + 10 }
async function tick() { return none }
async function main() {
    r1 = call1(inc, 41)
    t = call1(ainc, 1)
    after_call = log.copy()
    r2 = await t
    await tick()
    r3 = apply_cb(inc, 1)
    xs = [3, 1, 2]
    ys = xs.copy()
    function keyback(x) { return -call1(inc, x) }
    ys.sort(keyback)
    return [r1, after_call, r2, r3, ys]
}
await main()
"#,
    );
    assert_eq!(v, "[42, [], 11, 2, [3, 2, 1]]");
}

#[test]
fn root_uncaught_error_keeps_kind_message_and_line() {
    let mut interp = repl_interp();
    let err = eval_err(
        &mut interp,
        "async function bad() {\n    throw \"boom\"\n}\nawait bad()\n",
    );
    assert_eq!(err.kind(), "user");
    assert_eq!(err.msg(), "boom");
    assert_eq!(err.line(), 2);
}

#[test]
fn top_level_await_in_run_and_repl_persistence() {
    // `run` path: top-level await drives to completion.
    let mut interp = repl_interp();
    let stmts = parse(
        "log = []\nasync function id(x) { log.append(x); return x }\na = await id(1)\nb = await id(2)\n",
    );
    interp.run(&stmts).expect("run should complete");
    assert_eq!(eval_repr(&mut interp, "log"), "[1, 2]");

    // REPL path: globals and async functions persist across inputs.
    let mut interp = repl_interp();
    let first = parse("async function id(x) { return x }\nval = await id(3)\n");
    let got = interp.run_repl(&first).expect("first input runs");
    assert_eq!(got, None);
    assert_eq!(eval_repr(&mut interp, "val + await id(4)"), "7");
}

#[test]
fn entry_top_level_await_and_dependency_top_level_await() {
    let (_project, mut interp) = run_entry(
        "dep-await",
        &[
            (
                "dep.lv",
                "from std.task import spawn\norder = []\nasync function worker() { order.append(\"worker\") }\nasync function awaited() { order.append(\"dep-awaited\"); return none }\nasync function double(x) { return x * 2 }\nspawn(worker())\norder.append(\"dep-before-await\")\nawait awaited()\norder.append(\"dep-after-await\")\nvalue = 41\n",
            ),
            (
                "main.lv",
                "import dep\nasync function fin() { return 100 }\nbase = await fin()\nresult = dep.order + [dep.value, base, await dep.double(21)]\n",
            ),
        ],
    );
    assert_eq!(
        eval_repr(&mut interp, "result"),
        "[\"dep-before-await\", \"worker\", \"dep-awaited\", \"dep-after-await\", 41, 100, 42]"
    );
}

#[test]
fn entry_script_top_level_await_without_modules() {
    let (_project, mut interp) = run_entry(
        "entry-await",
        &[(
            "main.lv",
            "async function id(x) { return x }\nresult = await id(3) + await id(4)\n",
        )],
    );
    assert_eq!(eval_repr(&mut interp, "result"), "7");
}

/// #157 regression: multiple waiters on one target wake in FIFO
/// registration order, and every waiter's cached outcome is the
/// target's own (registry accuracy across aliases of one handle).
/// The sole-target yield also forces every waiter through the
/// suspend/resume frame transfer in vm_run_slice.
#[test]
fn scheduler_157_fifo_waiter_wake_order_and_shared_target_outcome() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
from std.cell import cell
tholder = cell(none)
log = []
async function target() {
    await yield_now()
    log.append("target")
    return 42
}
async function waiter(id) {
    tt = tholder.get()
    v = await tt
    log.append(id)
    return v
}
async function main() {
    t = target()
    tholder.set(t)
    spawn(t)
    w1 = waiter(1)
    spawn(w1)
    w2 = waiter(2)
    spawn(w2)
    w3 = waiter(3)
    spawn(w3)
    return [await w1, await w2, await w3]
}
[await main(), log]
"#,
    );
    assert_eq!(v, "[[42, 42, 42], [\"target\", 1, 2, 3]]");
}

/// #157/#143 regression: raw loop state (range + list iteration,
/// nested loops) survives repeated await suspension/resumption,
/// and a long yield_now loop keeps requeueing at the tail (the
/// scheduler pop must clear queue membership or the second yield
/// would deadlock against a stale queued flag).
#[test]
fn scheduler_157_loop_state_survives_suspension_and_yield_requeues() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import yield_now
async function work() {
    total = 0
    for x in [10, 20, 30] {
        await yield_now()
        total += x
    }
    for i in range(3) {
        for y in [1, 2] {
            await yield_now()
            total += i * y
        }
    }
    for k in range(3, 0, -1) {
        await yield_now()
        total += k
    }
    yields = 0
    for n in range(300) {
        await yield_now()
        yields += 1
    }
    return [total, yields]
}
await work()
"#,
    );
    // (10+20+30) + (0*1+0*2+1*1+1*2+2*1+2*2) + (3+2+1) = 69 + 6;
    // plus 300 completed yields.
    assert_eq!(v, "[75, 300]");
}

/// #157 regression: many spawned tasks keep distinct registry
/// entries/outcomes when awaited in reverse completion-request
/// order, and the registry does not retain their runtimes once
/// the owning frame (and with it every handle) is gone.
#[test]
fn scheduler_157_many_tasks_registry_accuracy() {
    let mut interp = repl_interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
async function sq(i) {
    await yield_now()
    return i * i
}
async function main() {
    tasks = []
    for i in range(40) {
        t = sq(i)
        spawn(t)
        tasks.append(t)
    }
    out = []
    for j in range(39, -1, -1) {
        out.append(await tasks[j])
    }
    return out
}
await main()
"#,
    );
    let expected: Vec<String> = (0..40i64).rev().map(|i| (i * i).to_string()).collect();
    assert_eq!(v, format!("[{}]", expected.join(", ")));
    let live = interp.live_task_count();
    assert!(live < 10, "completed task runtimes must not accumulate in the registry, live={live}");
}