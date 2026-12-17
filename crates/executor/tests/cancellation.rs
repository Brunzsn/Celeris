#![forbid(unsafe_code)]

//! Cooperative cancellation, shielding, and full structured scope
//! closing (SPEC 6.7 Cancellation / Shielding / Structured scope
//! closing, 10.5 `std.task`, 10.6 `check_cancelled`, 11.4): sticky
//! pending requests, delivery only at cancellation points and VM
//! safepoints, shield masking (including awaiting shielded tasks),
//! `scope`/`shield` adoption, unobserved-error teardown ordering,
//! cancellation during scope waiting, and finally overrides.

use levitas_core::host::{AsyncNativeStart, HostContext, HostError, NativeModule, NativeResult};
use std::sync::atomic::{AtomicUsize, Ordering};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};

fn check_fn(ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    ctx.check_cancelled()?;
    Ok(Value::Bool(true))
}

fn loop_check_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = args[0].as_i64().unwrap_or(0);
    for _ in 0..n {
        ctx.check_cancelled()?;
    }
    Ok(Value::int(n))
}

fn call1_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}

fn call1_check_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let value = ctx.call(&args[0], &[args[1].clone()])?;
    ctx.check_cancelled()?;
    Ok(value)
}

static ASYNC_READY_CALLS: AtomicUsize = AtomicUsize::new(0);

fn async_ready_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> Result<AsyncNativeStart, HostError> {
    ASYNC_READY_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(AsyncNativeStart::ready(args[0].clone()))
}

fn async_calls_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(ASYNC_READY_CALLS.load(Ordering::SeqCst) as i64))
}

fn rt_module() -> NativeModule {
    NativeModule::new("myapp.rt")
        .function("check", Arity::Exact(0), check_fn)
        .function("loop_check", Arity::Exact(1), loop_check_fn)
        .function("call1", Arity::Exact(2), call1_fn)
        .function("call1_check", Arity::Exact(2), call1_check_fn)
        .function("async_calls", Arity::Exact(0), async_calls_fn)
        .async_function("async_ready", Arity::Exact(1), async_ready_fn)
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(rt_module()).expect("rt module");
    interp
}

fn eval_repr(interp: &mut Interpreter, src: &str) -> String {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
        .repr()
}

fn eval_err(interp: &mut Interpreter, src: &str) -> RuntimeError {
    let stmts = parse(src);
    interp.run_repl(&stmts).expect_err("script should fail")
}

#[test]
fn cancel_argument_type_errors_and_unstarted_never_runs() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn
log = []
msgs = []
function mark(v) { log.append(v); return v }
async function w(a, d = mark("default")) { log.append("body"); return a }
try { cancel(5) } catch e { msgs.append(e.kind + "|" + e.message) }
try { cancel("s") } catch e { msgs.append(e.kind + "|" + e.message) }
t = w(1)
r = cancel(t)
outcome = ""
try { await t } catch e { outcome = e.kind + "|" + e.message }
outcome2 = ""
try { await t } catch e { outcome2 = e.kind + "|" + e.message }
try { spawn(t) } catch e { msgs.append(e.kind + "|" + e.message) }
again = cancel(t)
[r == none, again == none, outcome, outcome2, msgs, log]
"#,
    );
    assert_eq!(
        v,
        "[true, true, \"cancelled|task cancelled\", \"cancelled|task cancelled\", [\"type|std.task.cancel() argument must be a task, got number\", \"type|std.task.cancel() argument must be a task, got string\", \"task|task has already completed\"], []]"
    );
}

#[test]
fn cancel_is_idempotent_for_completed_and_running_tasks() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now, shield
async function quick() { return 5 }
async function victim() {
    try { await yield_now() } catch e { return e.kind }
    return "not-cancelled"
}
async function main() {
    out = []
    q = quick()
    out.append(await q)
    out.append(cancel(q) == none)
    out.append(cancel(q) == none)
    sh = shield(quick)
    out.append(await sh)
    out.append(cancel(sh) == none)
    v = victim()
    spawn(v)
    await yield_now()
    out.append(cancel(v) == none)
    out.append(cancel(v) == none)
    out.append(await v)
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[5, true, true, 5, true, true, true, \"cancelled\"]");
}

#[test]
fn suspended_at_yield_is_sticky_fresh_and_completes_normally_after_catching() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
async function victim() {
    h = holder.get()
    out = []
    try { await yield_now() } catch e { out.append("caught1:" + e.kind + ":" + e.message) }
    try { await yield_now() } catch e { out.append("caught2:" + e.kind + ":" + e.message) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    spawn(v)
    await yield_now()
    cancel(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"caught1:cancelled:task cancelled\", \"caught2:cancelled:task cancelled\"]"
    );
}

#[test]
fn suspended_await_wakes_cancelled_without_consuming_target() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
log = []
slow_holder = cell(none)
async function slow() {
    log.append("slow-start")
    await yield_now()
    log.append("slow-end")
    return 7
}
async function victim() {
    log.append("victim-start")
    try {
        r = await slow_holder.get()
        log.append("victim-got:" + string(r))
    } catch e {
        log.append("victim-caught:" + e.kind)
    }
    return "v-normal"
}
async function main() {
    s = slow()
    slow_holder.set(s)
    v = victim()
    spawn(s)
    spawn(v)
    await yield_now()
    cancel(v)
    r = await v
    return r
}
[await main(), await slow_holder.get(), log]
"#,
    );
    assert_eq!(
        v,
        "[\"v-normal\", 7, [\"slow-start\", \"victim-start\", \"slow-end\", \"victim-caught:cancelled\"]]"
    );
}

#[test]
fn loop_back_edge_safepoint_while() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
async function victim() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 { i = i + 1 }
    } catch e {
        out.append(e.kind + ":" + e.message + ":" + string(i))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "[\"cancelled:task cancelled:1\"]");
}

#[test]
fn loop_back_edge_safepoint_for() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
async function victim() {
    h = holder.get()
    out = []
    total = 0
    try {
        cancel(h)
        for x in [1, 2, 3] { total = total + x }
    } catch e {
        out.append(e.kind + ":" + string(total))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "[\"cancelled:1\"]");
}

#[test]
fn function_call_boundary_safepoint_and_async_creation_allowed() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
function helper() { log.append("helper-ran"); return 1 }
async function asyncfn() { log.append("async-ran"); return 2 }
async function victim() {
    h = holder.get()
    out = []
    try {
        cancel(h)
        x = helper()
        out.append("after-call")
    } catch e {
        out.append(e.kind + ":" + e.message)
    }
    t2 = asyncfn()
    out.append(type(t2))
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:task cancelled\", \"task\"], []]");
}

#[test]
fn host_context_call_sync_boundary_and_async_lazy() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
from myapp.rt import call1
holder = cell(none)
log = []
function syncfn(x) { log.append("sync-ran"); return x + 1 }
async function asyncfn(x) { log.append("async-ran"); return x }
async function victim() {
    h = holder.get()
    out = []
    t = call1(asyncfn, 1)
    out.append(type(t))
    cancel(h)
    try {
        r = call1(syncfn, 41)
        out.append("call:" + string(r))
    } catch e {
        out.append(e.kind + ":" + e.message)
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"task\", \"cancelled:task cancelled\"], []]");
}

#[test]
fn await_completed_is_not_a_cancellation_point() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
done_holder = cell(none)
async function quick() { return 5 }
async function victim() {
    h = holder.get()
    out = []
    cancel(h)
    r = await done_holder.get()
    out.append("got:" + string(r))
    return out
}
async function main() {
    q = quick()
    qr = await q
    done_holder.set(q)
    v = victim()
    holder.set(v)
    vr = await v
    return [qr, vr]
}
await main()
"#,
    );
    assert_eq!(v, "[5, [\"got:5\"]]");
}

#[test]
fn await_incomplete_while_pending_raises_before_starting_target() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function target() { log.append("target-ran"); return 9 }
async function victim() {
    h = holder.get()
    out = []
    cancel(h)
    t = target()
    try {
        r = await t
        out.append("awaited:" + string(r))
    } catch e {
        out.append(e.kind + ":" + e.message)
    }
    out.append(type(t))
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:task cancelled\", \"task\"], []]");
}

#[test]
fn spawn_inherited_cancel_at_start_skips_defaults_and_body() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn
from std.cell import cell
holder = cell(none)
log = []
function mark(v) { log.append(v); return v }
async function child(a, d = mark("child-default")) { log.append("child-body"); return a }
async function parent() {
    h = holder.get()
    out = []
    cancel(h)
    t = child(1)
    spawn(t)
    try {
        r = await t
        out.append("got:" + string(r))
    } catch e {
        out.append(e.kind + ":" + e.message)
    }
    return out
}
async function main() {
    p = parent()
    holder.set(p)
    r = await p
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:task cancelled\"], []]");
}

#[test]
fn recursive_propagation_wakes_suspended_descendants() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function grandchild() {
    log.append("g-start")
    try { await yield_now(); log.append("g-after") } catch e { log.append("g-caught:" + e.kind) }
    return "g-val"
}
async function child() {
    log.append("c-start")
    try { r = await grandchild(); log.append("c-got:" + r) } catch e { log.append("c-caught:" + e.kind) }
    return "c-val"
}
async function owner() {
    log.append("o-start")
    try { r = await child(); log.append("o-got:" + r) } catch e { log.append("o-caught:" + e.kind) }
    return "o-val"
}
async function main() {
    o = owner()
    holder.set(o)
    spawn(o)
    await yield_now()
    await yield_now()
    await yield_now()
    cancel(o)
    r = await o
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"o-val\", [\"o-start\", \"c-start\", \"g-start\", \"g-caught:cancelled\", \"o-caught:cancelled\", \"c-caught:cancelled\"]]"
    );
}

#[test]
fn pending_before_close_loses_race_and_cancelled_descendants_do_not_fail_owners() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
function mark(v) { log.append(v); return v }
async function grandchild(d = mark("g-default")) { log.append("g-body"); return 1 }
async function child() {
    log.append("c-start")
    g = grandchild()
    spawn(g)
    try { await yield_now(); log.append("c-after") } catch e { log.append("c-caught:" + e.kind) }
    return "c-val"
}
async function owner() {
    c = child()
    spawn(c)
    h = holder.get()
    cancel(h)
    try { await yield_now(); log.append("o-after") } catch e { log.append("o-caught:" + e.kind) }
    return "o-val"
}
async function main() {
    o = owner()
    holder.set(o)
    r = await o
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"o-val\", [\"o-caught:cancelled\", \"c-start\", \"c-caught:cancelled\"]]"
    );
}

#[test]
fn finally_runs_on_cancellation_and_propagates() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    try { cancel(h); await yield_now() } finally { log.append("fin") }
    return "unreached"
}
async function main() {
    v = victim()
    holder.set(v)
    outcome = ""
    try { await v } catch e { outcome = e.kind + ":" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, "[\"cancelled:task cancelled\", [\"fin\"]]");
}

#[test]
fn finally_error_overrides_pending_cancellation() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, yield_now
from std.cell import cell
holder = cell(none)
async function victim() {
    h = holder.get()
    try { cancel(h); await yield_now() } finally { throw "finally-boom" }
    return "unreached"
}
async function main() {
    v = victim()
    holder.set(v)
    outcome = ""
    try { await v } catch e { outcome = e.kind + ":" + e.message }
    return outcome
}
await main()
"#,
    );
    assert_eq!(v, "\"user:finally-boom\"");
}

#[test]
fn finally_return_and_break_override_pending_cancellation() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, yield_now
from std.cell import cell
holder = cell(none)
async function victim_return() {
    h = holder.get()
    try { cancel(h); await yield_now(); return 1 } finally { return 2 }
}
async function victim_break() {
    h = holder.get()
    i = 0
    while i < 3 {
        i = i + 1
        try { cancel(h); await yield_now() } finally { break }
    }
    return i
}
async function victim_continue() {
    h = holder.get()
    out = []
    for x in [1, 2, 3] {
        try { cancel(h); await yield_now() } finally { continue }
        out.append("after-try:" + string(x))
    }
    return out
}
async function main() {
    out = []
    v = victim_return()
    holder.set(v)
    out.append(await v)
    v2 = victim_break()
    holder.set(v2)
    out.append(await v2)
    v3 = victim_continue()
    holder.set(v3)
    out.append(await v3)
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[2, 1, []]");
}

#[test]
fn shield_masks_cancellation_and_discards_pending_at_completion() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function inner() {
    log.append("inner-start")
    y = await yield_now()
    log.append(string(y == none))
    log.append("inner-end")
    return 3
}
async function shielded_body() { return await inner() }
async function main() {
    sh = shield(shielded_body)
    spawn(sh)
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[3, [\"inner-start\", \"true\", \"inner-end\"]]");
}

#[test]
fn awaiting_shielded_is_not_interrupting_then_next_point_raises() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup-start")
    await yield_now()
    log.append("cleanup-end")
    return 8
}
async function victim() {
    h = holder.get()
    out = []
    sh = shield(cleanup)
    cancel(h)
    try {
        r = await sh
        out.append("shield-result:" + string(r))
    } catch e {
        out.append("unexpected:" + e.kind)
    }
    try { await yield_now(); out.append("yielded-again") } catch e { out.append("next:" + e.kind) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"shield-result:8\", \"next:cancelled\"], [\"cleanup-start\", \"cleanup-end\"]]"
    );
}

#[test]
fn awaiting_shielded_error_delivers_normally_then_next_point_raises() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
async function bad() {
    await yield_now()
    throw "shield-boom"
}
async function victim() {
    h = holder.get()
    out = []
    sh = shield(bad)
    cancel(h)
    try { await sh } catch e { out.append("shield-err:" + e.kind + ":" + e.message) }
    try { await yield_now() } catch e { out.append("next:" + e.kind) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "[\"shield-err:user:shield-boom\", \"next:cancelled\"]");
}

#[test]
fn shield_spawned_by_pending_owner_runs() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn
from std.cell import cell
holder = cell(none)
log = []
function mark(v) { log.append(v); return v }
async function cleanup(d = mark("default")) { log.append("cleanup-body"); return 4 }
async function parent() {
    h = holder.get()
    out = []
    cancel(h)
    sh = shield(cleanup)
    spawn(sh)
    try {
        r = await sh
        out.append("got:" + string(r))
    } catch e {
        out.append("err:" + e.kind)
    }
    return out
}
async function main() {
    p = parent()
    holder.set(p)
    r = await p
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"got:4\"], [\"default\", \"cleanup-body\"]]");
}

#[test]
fn shield_descendants_inherit_through_spawn() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function child() {
    log.append("child-start")
    await yield_now()
    log.append("child-end")
    return 2
}
async function body() {
    c = child()
    spawn(c)
    await yield_now()
    log.append("body-after-yield")
    return await c
}
async function main() {
    sh = shield(body)
    spawn(sh)
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[2, [\"child-start\", \"body-after-yield\", \"child-end\"]]");
}

#[test]
fn shielded_ordinary_error_propagates_despite_pending() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
async function bad() {
    await yield_now()
    throw "shield-boom"
}
async function main() {
    sh = shield(bad)
    spawn(sh)
    await yield_now()
    cancel(sh)
    outcome = ""
    try { await sh } catch e { outcome = e.kind + ":" + e.message }
    return outcome
}
await main()
"#,
    );
    assert_eq!(v, "\"user:shield-boom\"");
}

#[test]
fn scope_adoption_sync_async_wrapper_builtin_native_and_completed() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import scope, yield_now
from myapp.rt import check
log = []
function mark(v) { log.append(v); return v }
async function asyncfn(a, b = mark(2)) { log.append("async-body"); return a + b }
function syncfn(a) { log.append("sync-body"); return a * 3 }
function wrapper() { return asyncfn(1, 5) }
function passthrough(x) { return x }
async function quick() { return 5 }
async function main() {
    out = []
    out.append(await scope(asyncfn, 10))
    out.append(await scope(syncfn, 7))
    out.append(await scope(wrapper))
    out.append(await scope(string, 42))
    out.append(await scope(check))
    out.append(await scope(yield_now) == none)
    q = quick()
    await q
    out.append(await scope(passthrough, q))
    out.append(await scope(x => x * 2, 21))
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[12, 21, 6, \"42\", true, true, 5, 42], [2, \"async-body\", \"sync-body\", \"async-body\"]]"
    );
}

#[test]
fn scope_adoption_errors_propagate() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import scope
async function badasync() { throw "async-boom" }
function badsync() { throw "sync-boom" }
function wrapper() { return badasync() }
async function main() {
    out = []
    try { await scope(badasync) } catch e { out.append(e.kind + ":" + e.message) }
    try { await scope(badsync) } catch e { out.append(e.kind + ":" + e.message) }
    try { await scope(wrapper) } catch e { out.append(e.kind + ":" + e.message) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, "[\"user:async-boom\", \"user:sync-boom\", \"user:async-boom\"]");
}

#[test]
fn scope_and_shield_first_argument_errors_and_arity_at_start() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, shield
log = []
msgs = []
function mark(v) { log.append(v); return v }
async function needs(a) { return a }
async function af(a, d = mark("dflt")) { log.append("body"); return a }
try { scope(needs, a = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { scope(5) } catch e { msgs.append(e.kind + "|" + e.message) }
try { scope("x") } catch e { msgs.append(e.kind + "|" + e.message) }
try { shield(none) } catch e { msgs.append(e.kind + "|" + e.message) }
try { shield([]) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await scope(needs) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await shield(needs, 1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
t = scope(af, 3)
cancel(t)
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
kw = await scope(() => needs(a = 3))
[msgs, log, kw]
"#,
    );
    assert_eq!(
        v,
        "[[\"arity|native function std.task.scope() does not accept keyword arguments\", \"type|std.task.scope() first argument must be callable, got number\", \"type|std.task.scope() first argument must be callable, got string\", \"type|std.task.shield() first argument must be callable, got none\", \"type|std.task.shield() first argument must be callable, got list\", \"arity|function 'needs' missing required argument(s): 'a'\", \"arity|function 'needs' expects at most 1 argument(s), got 2\", \"cancelled|task cancelled\"], [], 3]"
    );
}

#[test]
fn direct_cancel_of_unstarted_shield_records_request_masked_and_runs() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function body() {
    log.append("ran")
    await yield_now()
    log.append("after-yield")
    return 1
}
t = shield(body)
r = cancel(t)
outcome = ""
try { outcome = await t } catch e { outcome = e.kind + "|" + e.message }
t2 = shield(body)
cancel(t2)
spawn(t2)
outcome2 = ""
try { outcome2 = await t2 } catch e { outcome2 = e.kind + "|" + e.message }
[r == none, outcome, outcome2, log]
"#,
    );
    assert_eq!(
        v,
        "[true, 1, 1, [\"ran\", \"after-yield\", \"ran\", \"after-yield\"]]"
    );
}

#[test]
fn scope_task_drains_children_spawned_by_callable() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import scope, spawn
log = []
async function child() { log.append("child-ran"); return 1 }
function syncbody() {
    t = child()
    spawn(t)
    log.append("syncbody-ran")
    return 9
}
async function asyncbody() {
    c = child()
    spawn(c)
    log.append("asyncbody-ran")
    return 11
}
function wrapper2() {
    t = child()
    spawn(t)
    return t
}
async function main() {
    out = []
    out.append(await scope(syncbody))
    out.append(await scope(asyncbody))
    out.append(await scope(wrapper2))
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[9, 11, 1], [\"syncbody-ran\", \"child-ran\", \"asyncbody-ran\", \"child-ran\", \"child-ran\"]]"
    );
}

#[test]
fn scope_close_unobserved_arriving_while_closing_cancels_remaining_at_points() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function fail() { throw "first-error" }
async function looper() {
    log.append("looper-start")
    try { await yield_now(); log.append("looper-after") } catch e { log.append("looper-caught:" + e.kind) }
    return 1
}
async function ok() { log.append("ok-ran"); return 2 }
async function main() {
    spawn(fail())
    spawn(looper())
    spawn(ok())
    log.append("main-body")
    return "main-value"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(
        v,
        "[\"user:first-error\", [\"main-body\", \"looper-start\", \"looper-caught:cancelled\", \"ok-ran\"]]"
    );
}

#[test]
fn scope_close_unobserved_existing_at_close_cancels_remaining() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function fail() { throw "early-error" }
async function looper() {
    log.append("l-start")
    try { await yield_now(); await yield_now(); log.append("l-after") } catch e { log.append("l-caught:" + e.kind) }
    return 1
}
async function main() {
    spawn(fail())
    spawn(looper())
    await yield_now()
    await yield_now()
    log.append("main-body")
    return "v"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(
        v,
        "[\"user:early-error\", [\"l-start\", \"main-body\", \"l-caught:cancelled\"]]"
    );
}

#[test]
fn scope_close_earliest_unobserved_is_ownership_order() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
async function failafter(msg) {
    await yield_now()
    throw msg
}
async function main() {
    spawn(failafter("first-attached"))
    spawn(failafter("second-attached"))
    await yield_now()
    await yield_now()
    await yield_now()
    return "v"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
outcome
"#,
    );
    assert_eq!(v, "\"user:first-attached\"");
}

#[test]
fn abnormal_completion_original_error_wins_over_teardown_errors() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
log = []
async function looper() {
    log.append("looper-start")
    try { await yield_now(); log.append("looper-after") } catch e { log.append("looper-caught:" + e.kind) }
    return 1
}
async function failchild() { log.append("failchild-ran"); throw "teardown-error" }
async function main() {
    spawn(looper())
    spawn(failchild())
    log.append("main-body")
    throw "original-error"
}
outcome = ""
try { await main() } catch e { outcome = e.kind + ":" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(
        v,
        "[\"user:original-error\", [\"main-body\", \"looper-start\", \"looper-caught:cancelled\", \"failchild-ran\"]]"
    );
}

#[test]
fn cancellation_during_scope_waiting_switches_to_cancelled() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
owner_holder = cell(none)
log = []
async function child() {
    log.append("child-start")
    try { await yield_now(); log.append("child-after") } catch e { log.append("child-caught:" + e.kind) }
    return 1
}
async function owner() {
    c = child()
    spawn(c)
    log.append("owner-body")
    return "owner-value"
}
async function canceller() {
    await yield_now()
    cancel(owner_holder.get())
    log.append("canceller-did-cancel")
    return none
}
async function main() {
    o = owner()
    owner_holder.set(o)
    x = canceller()
    spawn(o)
    spawn(x)
    outcome = ""
    try { r = await o; outcome = "ok:" + r } catch e { outcome = e.kind + ":" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"cancelled:task cancelled\", [\"owner-body\", \"child-start\", \"canceller-did-cancel\", \"child-caught:cancelled\"]]"
    );
}

#[test]
fn check_cancelled_host_context_pending_and_shielded() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
from myapp.rt import check, loop_check
holder = cell(none)
async function victim() {
    h = holder.get()
    out = []
    try { r = check(); out.append("before:" + string(r)) } catch e { out.append("before-err:" + e.kind) }
    cancel(h)
    try { r = check(); out.append("after-ok:" + string(r)) } catch e { out.append("after:" + e.kind + ":" + e.message) }
    try { n = loop_check(100); out.append("loop:" + string(n)) } catch e { out.append("loop:" + e.kind) }
    return out
}
async function checker() {
    out = []
    try { r = check(); out.append("shield-check:" + string(r)) } catch e { out.append("shield-check-err:" + e.kind) }
    try { n = loop_check(5); out.append("shield-loop:" + string(n)) } catch e { out.append("shield-loop-err:" + e.kind) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    vr = await v
    sh = shield(checker)
    spawn(sh)
    await yield_now()
    cancel(sh)
    cr = await sh
    return [vr, cr]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"before:true\", \"after:cancelled:task cancelled\", \"loop:cancelled\"], [\"shield-check:true\", \"shield-loop:5\"]]"
    );
}

#[test]
fn root_uncaught_cancellation_is_an_ordinary_runtime_error() {
    let mut interp = interp();
    let err = eval_err(
        &mut interp,
        "from std.task import cancel, yield_now\nfrom std.cell import cell\nholder = cell(none)\nasync function victim() { cancel(holder.get()); await yield_now() }\nv = victim()\nholder.set(v)\nawait v\n",
    );
    assert_eq!(err.kind(), "cancelled");
    assert_eq!(err.msg(), "task cancelled");
}

#[test]
fn sort_keyback_call_boundary_delivers_cancellation() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
function keyback(x) {
    log.append("key:" + string(x))
    cancel(holder.get())
    return x
}
async function victim() {
    xs = [3, 1, 2]
    try {
        xs.sort(keyback)
        log.append("sorted-done")
    } catch e {
        log.append("caught:" + e.kind)
    }
    return [xs, log]
}
async function main() {
    v = victim()
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "[[3, 1, 2], [\"key:3\", \"caught:cancelled\"]]");
}

#[test]
fn nested_sync_helper_loop_safepoint() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
function loophelper() {
    cancel(holder.get())
    i = 0
    try {
        while i < 100 { i = i + 1 }
    } catch e {
        return e.kind + ":" + string(i)
    }
    return "no-cancel"
}
async function victim() { return loophelper() }
async function main() {
    v = victim()
    holder.set(v)
    return await v
}
await main()
"#,
    );
    assert_eq!(v, "\"cancelled:1\"");
}

#[test]
fn cancel_while_suspended_awaiting_shielded_does_not_interrupt() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup-start")
    await yield_now()
    log.append("cleanup-end")
    return 8
}
async function victim() {
    out = []
    sh = shield(cleanup)
    try {
        r = await sh
        out.append("shield:" + string(r))
    } catch e {
        out.append("unexpected:" + e.kind)
    }
    try { await yield_now() } catch e { out.append("next:" + e.kind) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    spawn(v)
    await yield_now()
    cancel(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"shield:8\", \"next:cancelled\"], [\"cleanup-start\", \"cleanup-end\"]]"
    );
}

#[test]
fn shielded_owner_cancelling_during_scope_wait_still_completes_normally() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
shield_holder = cell(none)
async function child() {
    await yield_now()
    return 1
}
async function ownerbody() {
    c = child()
    spawn(c)
    return "owner-val"
}
async function canceller() {
    await yield_now()
    cancel(shield_holder.get())
    return none
}
async function main() {
    sh = shield(ownerbody)
    shield_holder.set(sh)
    x = canceller()
    spawn(sh)
    spawn(x)
    r = await sh
    return r
}
await main()
"#,
    );
    assert_eq!(v, "\"owner-val\"");
}

#[test]
fn abnormal_close_cancel_during_wait_keeps_original_error() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
owner_holder = cell(none)
log = []
async function child() {
    log.append("child-start")
    try { await yield_now(); await yield_now(); log.append("child-after") } catch e { log.append("child-caught:" + e.kind) }
    return 1
}
async function owner() {
    c = child()
    spawn(c)
    throw "original-error"
}
async function canceller() {
    await yield_now()
    cancel(owner_holder.get())
    return none
}
async function main() {
    o = owner()
    owner_holder.set(o)
    x = canceller()
    spawn(o)
    spawn(x)
    outcome = ""
    try { await o } catch e { outcome = e.kind + ":" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[\"user:original-error\", [\"child-start\", \"child-caught:cancelled\"]]"
    );
}

#[test]
fn continue_in_try_crossing_finally_safepoints_at_dispatch_while() {
    // Regression: a `continue` in a try body crossing its finally
    // resumes at the loop header through OP_DISPATCH_FINALLY, bypassing
    // the loop-body OP_LOOP_JUMP. The dispatch resume is a loop
    // back-edge and must safepoint (bounded loop: without the check
    // this ran all 100 iterations and completed normally).
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 {
            i = i + 1
            try { continue } finally { log.append("fin:" + string(i)) }
        }
    } catch e {
        out.append(e.kind + ":" + string(i))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:1\"], [\"fin:1\"]]");
}

#[test]
fn continue_in_try_crossing_finally_safepoints_at_dispatch_for() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    out = []
    total = 0
    try {
        cancel(h)
        for x in [1, 2, 3, 4, 5] {
            total = total + x
            try { continue } finally { log.append("fin:" + string(x)) }
        }
    } catch e {
        out.append(e.kind + ":" + string(total))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:1\"], [\"fin:1\"]]");
}

#[test]
fn continue_in_catch_crossing_finally_safepoints_at_dispatch() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 {
            i = i + 1
            try { throw "skip-me" } catch e { continue } finally { log.append("fin:" + string(i)) }
        }
    } catch e {
        out.append(e.kind + ":" + string(i))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"cancelled:1\"], [\"fin:1\"]]");
}

#[test]
fn continue_crossing_nested_finallys_safepoints_only_at_final_dispatch() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 {
            i = i + 1
            try {
                try { continue } finally { log.append("inner-fin:" + string(i)) }
            } finally { log.append("outer-fin:" + string(i)) }
        }
    } catch e {
        out.append(e.kind + ":" + string(i))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        "[[\"cancelled:1\"], [\"inner-fin:1\", \"outer-fin:1\"]]"
    );
}

#[test]
fn continue_inside_finally_crossing_outer_finally_still_overrides() {
    // The continue is lexically inside the inner finally body, so it
    // overrides pending cancellation (SPEC 6.7) even though it crosses
    // the outer finally: the outer dispatch must not safepoint it.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function victim() {
    h = holder.get()
    i = 0
    while i < 3 {
        i = i + 1
        try {
            try { cancel(h); await yield_now() } finally { continue }
        } finally { log.append("outer-fin:" + string(i)) }
    }
    return i
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[3, [\"outer-fin:1\", \"outer-fin:2\", \"outer-fin:3\"]]");
}

#[test]
fn continue_crossing_finally_in_shielded_task_is_masked() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function body() {
    // Suspend twice *inside* the shield so the cancellation below
    // is recorded while the shielded task is alive and masked, not
    // after it has already run to completion (the previous form
    // cancelled a completed task and proved nothing about the
    // dispatch safepoint).
    await yield_now()
    await yield_now()
    i = 0
    while i < 3 {
        i = i + 1
        try { continue } finally { log.append("fin:" + string(i)) }
    }
    return i
}
async function main() {
    sh = shield(body)
    spawn(sh)
    await yield_now()
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[3, [\"fin:1\", \"fin:2\", \"fin:3\"]]");
}

#[test]
fn cancel_from_another_task_then_continue_through_finally_safepoints() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    await yield_now()
    return 8
}
async function victim() {
    out = []
    sh = shield(cleanup)
    r = await sh
    out.append("resumed:" + string(r))
    i = 0
    try {
        while i < 100 {
            i = i + 1
            try { continue } finally { log.append("fin:" + string(i)) }
        }
    } catch e {
        out.append(e.kind + ":" + string(i))
    }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    spawn(v)
    await yield_now()
    cancel(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, "[[\"resumed:8\", \"cancelled:1\"], [\"fin:1\"]]");
}

#[test]
fn awaiting_an_already_spawned_yield_now_task() {
    // A yield_now task that was explicitly spawned (so it is a
    // running owned child, not the inline YieldDirect fast path)
    // still completes with none; awaiting it twice re-reads the
    // cached outcome, and adopting it through scope works too.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, spawn, yield_now
from std.cell import cell
holder = cell(none)
function wrapper_spawn_yield() {
    y = yield_now()
    spawn(y)
    return y
}
async function victim_spawned_yield() {
    h = holder.get()
    out = []
    cancel(h)
    y = yield_now()
    spawn(y)
    try { await y } catch e { out.append("spawned:" + e.kind + ":" + e.message) }
    return [out, y]
}
async function main() {
    out = []
    y = yield_now()
    out.append(spawn(y) == y)
    out.append(await y == none)
    out.append(await y == none)
    out.append(await scope(wrapper_spawn_yield) == none)
    out.append(await yield_now() == none)
    v = victim_spawned_yield()
    holder.set(v)
    vr = await v
    ymsg = ""
    try { await vr[1] } catch e { ymsg = e.kind + "|" + e.message }
    return [out, vr[0], ymsg]
}
await main()
"#,
    );
    assert_eq!(
        v,
        r##"[[true, true, true, true, true], ["spawned:cancelled:task cancelled"], "cancelled|task cancelled"]"##
    );
}

#[test]
fn multiple_awaiters_on_error_and_cancelled_tasks() {
    // Every awaiter receives the same cached error. Waiters that are
    // not the owner catching it does not clear the owner's scope
    // obligation for the error; a cancelled cached outcome never
    // fails its owner at scope close.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
log = []
async function bad() {
    await yield_now()
    throw "shared-boom"
}
async function waiter(name, t) {
    try { await t; return name + ":no-error" } catch e {
        log.append(name + ":" + e.kind + ":" + e.message)
        return name
    }
}
async function main_error() {
    t = bad()
    spawn(t)
    w1 = waiter("w1", t)
    spawn(w1)
    w2 = waiter("w2", t)
    spawn(w2)
    a = await w1
    b = await w2
    return [a, b, "main-done"]
}
outcome = ""
try { await main_error() } catch e { outcome = e.kind + "|" + e.message }
async function never_runs() { return 1 }
async function main_cancelled() {
    t = never_runs()
    cancel(t)
    w1 = waiter("c1", t)
    spawn(w1)
    w2 = waiter("c2", t)
    spawn(w2)
    a = await w1
    b = await w2
    return [a, b, "main-ok"]
}
r = await main_cancelled()
[outcome, r, log]
"#,
    );
    assert_eq!(
        v,
        r##"["user|shared-boom", ["c1", "c2", "main-ok"], ["w1:user:shared-boom", "w2:user:shared-boom", "c1:cancelled:task cancelled", "c2:cancelled:task cancelled"]]"##
    );
}

#[test]
fn cancelled_middle_waiter_removed_and_survivors_wake_fifo_53() {
    // #53: cancelling a waiter suspended on an incomplete blocker
    // unlinks exactly that waiter (middle of the registration order);
    // the survivors keep their relative order and wake FIFO when the
    // blocker later completes, while the cancelled waiter raises at
    // its await and never receives the blocker's outcome.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.task import spawn, cancel, yield_now
from std.channel import channel
log = []
gate = channel()
ready = channel(3)
bholder = none
async function blocker() {
    got = await gate.receive()
    return 9
}
async function waiter(name, t) {
    await ready.send(name)
    try {
        v = await t
        log.append(name + ":" + string(v))
        return name + "-done"
    } catch e {
        log.append(name + ":" + e.kind)
        return name + "-cancelled"
    }
}
async function main() {
    bholder = blocker()
    spawn(bholder)
    w1 = waiter("w1", bholder)
    spawn(w1)
    w2 = waiter("w2", bholder)
    spawn(w2)
    w3 = waiter("w3", bholder)
    spawn(w3)
    s1 = await ready.receive()
    s2 = await ready.receive()
    s3 = await ready.receive()
    cancel(w2)
    await yield_now()
    await gate.send(9)
    r1 = await w1
    r2 = await w2
    r3 = await w3
    return [[s1[1], s2[1], s3[1]], [r1, r2, r3], log]
}
await main()
"##,
    );
    assert_eq!(
        v,
        r##"[["w1", "w2", "w3"], ["w1-done", "w2-cancelled", "w3-done"], ["w2:cancelled", "w1:9", "w3:9"]]"##
    );
}

#[test]
fn non_owner_completed_await_does_not_clear_then_owner_observes() {
    // Explicit §6.7 observation across both delivery paths: a
    // non-owner awaiting the *completed* cached error receives it
    // but the owner's obligation remains (first main fails); when
    // the owner later awaits the same completed handle itself, the
    // obligation clears (second main passes). The suspended-await
    // path is covered in async_runtime.rs.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import spawn, yield_now
async function bad() { throw "still-mine" }
async function observer(t) {
    try { await t } catch e { return "other-saw:" + e.message }
    return "?"
}
async function main_unobserved() {
    t = bad()
    spawn(t)
    await yield_now()
    await yield_now()
    o = observer(t)
    spawn(o)
    r = await o
    return r
}
outcome1 = ""
try { await main_unobserved() } catch e { outcome1 = e.kind + "|" + e.message }
async function main_observed() {
    t = bad()
    spawn(t)
    await yield_now()
    await yield_now()
    o = observer(t)
    spawn(o)
    r = await o
    seen = ""
    try { await t } catch e { seen = e.kind + "|" + e.message }
    return [r, seen, "owner-ok"]
}
r2 = await main_observed()
[outcome1, r2]
"#,
    );
    assert_eq!(
        v,
        r##"["user|still-mine", ["other-saw:still-mine", "user|still-mine", "owner-ok"]]"##
    );
}

#[test]
fn fresh_cancellation_at_each_point_and_completed_await_is_not_a_point() {
    // After one caught cancellation the sticky request raises a
    // fresh "cancelled" error at every later unmasked point (yield,
    // async-call boundary target, loop back-edge, sync call
    // boundary, check_cancelled), while a completed error await, a
    // no-check native return, a builtin call, a method call, and a
    // completed value await are not points. The body then completes
    // normally (cooperative cancellation loses the race).
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, yield_now
from std.cell import cell
from myapp.rt import check, loop_check
holder = cell(none)
done_bad = cell(none)
done_ok = cell(none)
log = []
async function bad() { throw "done-boom" }
async function ok() { return 5 }
function helper() { log.append("helper-ran"); return 1 }
async function target() { log.append("target-ran"); return 9 }
async function victim() {
    h = holder.get()
    out = []
    cancel(h)
    try { await done_bad.get() } catch e { out.append("bad:" + e.kind + ":" + e.message) }
    try { await yield_now() } catch e { out.append("yield:" + e.kind) }
    try { x = helper(); out.append("helper-ran") } catch e { out.append("call:" + e.kind) }
    t = target()
    try { await t; out.append("target-ran") } catch e { out.append("await:" + e.kind) }
    i = 0
    try { while i < 100 { i = i + 1 } } catch e { out.append("loop:" + e.kind + ":" + string(i)) }
    try { r = check(); out.append("check-ok") } catch e { out.append("check:" + e.kind + ":" + e.message) }
    try { n = loop_check(0); out.append("native:" + string(n)) } catch e { out.append("native-err:" + e.kind) }
    out.append("builtin:" + string(42))
    out.append("method-ran")
    try { r2 = await done_ok.get(); out.append("ok:" + string(r2)) } catch e { out.append("ok-err:" + e.kind) }
    return out
}
async function main() {
    b = bad()
    seen = ""
    try { await b } catch e { seen = e.message }
    done_bad.set(b)
    o = ok()
    ov = await o
    done_ok.set(o)
    v = victim()
    holder.set(v)
    vr = await v
    return [seen, ov, vr, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        r##"["done-boom", 5, ["bad:user:done-boom", "yield:cancelled", "call:cancelled", "await:cancelled", "loop:cancelled:1", "check:cancelled:task cancelled", "native:0", "builtin:42", "method-ran", "ok:5"], []]"##
    );
}

#[test]
fn loop_condition_for_iterable_and_method_awaits_are_points() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
done_false = cell(none)
log = []
async function cond_true() { log.append("cond-ran"); return true }
async function cond_false() { return false }
async function list_task() { log.append("list-ran"); return [1, 2] }
async function victim() {
    h = holder.get()
    out = []
    cancel(h)
    try { while await cond_true() { out.append("in-loop") } } catch e { out.append("while:" + e.kind) }
    try { for x in await list_task() { out.append("in-for") } } catch e { out.append("for:" + e.kind) }
    try { out.append(await cond_true()) } catch e { out.append("arg:" + e.kind) }
    lt = list_task()
    try { (await lt).append(9); out.append("recv-ran") } catch e { out.append("recv:" + e.kind) }
    try {
        while await done_false.get() { out.append("never") }
        out.append("cond-false-passed")
    } catch e { out.append("cond-false-err:" + e.kind) }
    return out
}
async function main() {
    df = cond_false()
    dv = await df
    done_false.set(df)
    v = victim()
    holder.set(v)
    vr = await v
    return [dv, vr, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        r##"[false, ["while:cancelled", "for:cancelled", "arg:cancelled", "recv:cancelled", "cond-false-passed"], []]"##
    );
}

#[test]
fn finally_await_shield_overrides_and_unshielded_await_replaces() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup-start")
    await yield_now()
    log.append("cleanup-end")
    return none
}
async function victim_return() {
    h = holder.get()
    try { cancel(h); await yield_now(); return 1 } finally { await shield(cleanup); return 2 }
    return 3
}
async function victim_break() {
    h = holder.get()
    i = 0
    while i < 3 {
        i = i + 1
        try { cancel(h); await yield_now() } finally { await shield(cleanup); break }
    }
    return i
}
async function victim_continue() {
    h = holder.get()
    n = 0
    for x in [1, 2, 3] {
        n = n + 1
        try { cancel(h); await yield_now() } finally { await shield(cleanup); continue }
        n = 100
    }
    return n
}
async function victim_unshielded_finally() {
    h = holder.get()
    try { cancel(h); return 1 } finally { await yield_now(); return 2 }
    return 3
}
async function victim_continue_through() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 {
            i = i + 1
            try { continue } finally { await shield(cleanup) }
        }
    } catch e { out.append(e.kind + ":" + string(i)) }
    return out
}
async function victim_break_through() {
    h = holder.get()
    i = 0
    cancel(h)
    while i < 100 {
        i = i + 1
        try { break } finally { await shield(cleanup) }
    }
    return i
}
async function main() {
    out = []
    v = victim_return()
    holder.set(v)
    out.append(await v)
    v = victim_break()
    holder.set(v)
    out.append(await v)
    v = victim_continue()
    holder.set(v)
    out.append(await v)
    v = victim_unshielded_finally()
    holder.set(v)
    msg = ""
    try { await v } catch e { msg = e.kind + "|" + e.message }
    out.append(msg)
    v = victim_continue_through()
    holder.set(v)
    out.append(await v)
    v = victim_break_through()
    holder.set(v)
    out.append(await v)
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(
        v,
        r##"[[2, 1, 3, "cancelled|task cancelled", ["cancelled:1"], 1], ["cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end"]]"##
    );
}

#[test]
fn scope_adoption_cancelled_before_start_leaves_returned_task_unstarted() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope
from std.cell import cell
holder = cell(none)
bag = []
log = []
async function adopted() { log.append("adopted-body"); return 9 }
function wrapper() {
    t = adopted()
    bag.append(t)
    cancel(holder.get())
    return t
}
async function main() {
    st = scope(wrapper)
    holder.set(st)
    outcome = ""
    try { await st } catch e { outcome = e.kind + "|" + e.message }
    adopted_result = await bag[0]
    return [outcome, adopted_result, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["cancelled|task cancelled", 9, ["adopted-body"]]"##);
}

#[test]
fn shield_adoption_of_returned_task_after_self_cancel_runs_it() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
bag = []
log = []
async function adopted() {
    log.append("adopted-start")
    await yield_now()
    log.append("adopted-end")
    return 7
}
function wrapper() {
    t = adopted()
    bag.append(t)
    cancel(holder.get())
    return t
}
async function main() {
    st = shield(wrapper)
    holder.set(st)
    r = await st
    return [r, log, await bag[0]]
}
await main()
"#,
    );
    assert_eq!(v, r##"[7, ["adopted-start", "adopted-end"], 7]"##);
}

#[test]
fn adoption_cancelled_while_suspended_adopting_running_task() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, spawn, yield_now
from std.cell import cell
holder = cell(none)
bag = []
log = []
async function adopted() {
    log.append("adopted-start")
    try { await yield_now(); log.append("adopted-after") } catch e { log.append("adopted-caught:" + e.kind) }
    return 5
}
function wrapper() {
    t = adopted()
    bag.append(t)
    return t
}
async function canceller(h) {
    await yield_now()
    cancel(h)
    return none
}
async function main() {
    st = scope(wrapper)
    holder.set(st)
    x = canceller(holder.get())
    spawn(x)
    outcome = ""
    try { await st } catch e { outcome = e.kind + "|" + e.message }
    adopted_outcome = await bag[0]
    return [outcome, adopted_outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["cancelled|task cancelled", 5, ["adopted-start", "adopted-caught:cancelled"]]"##);
}

#[test]
fn cancelled_await_does_not_observe_target_error_at_owner_close() {
    // The victim is cancelled while suspended awaiting its owned
    // child; the await delivers cancellation (caught), not the
    // child's later error. The child itself catches its yield
    // cancellation and then throws: that error is still unobserved
    // for the victim, so scope close replaces the victim's normal
    // return with the child error (§6.7 observation rule).
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function bad() {
    log.append("bad-start")
    try { await yield_now(); await yield_now(); log.append("bad-after") } catch e {
        log.append("bad-caught:" + e.kind)
        throw "child-error"
    }
    return "bad-normal"
}
async function victim() {
    out = []
    try { r = await bad(); out.append("got:" + string(r)) } catch e { out.append("caught:" + e.kind + ":" + e.message) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    spawn(v)
    await yield_now()
    await yield_now()
    cancel(v)
    outcome = ""
    try { r = await v; outcome = "ok:" + string(r) } catch e { outcome = e.kind + "|" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["user|child-error", ["bad-start", "bad-caught:cancelled"]]"##);
}

#[test]
fn pending_owner_spawned_scope_child_skips_callable_at_start() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, spawn
from std.cell import cell
holder = cell(none)
log = []
function body() { log.append("body-ran"); return 1 }
async function parent() {
    h = holder.get()
    out = []
    cancel(h)
    st = scope(body)
    spawn(st)
    try { await st } catch e { out.append("await:" + e.kind) }
    return [out, st]
}
async function main() {
    p = parent()
    holder.set(p)
    r = await p
    msg = ""
    try { await r[1] } catch e { msg = e.kind + "|" + e.message }
    return [r[0], msg, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[["await:cancelled"], "cancelled|task cancelled", []]"##);
}

#[test]
fn shield_grandchildren_attached_after_pending_inherit_shield() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function gc() {
    log.append("gc-start")
    await yield_now()
    log.append("gc-end")
    return 3
}
async function child() {
    log.append("child-start")
    await yield_now()
    await yield_now()
    log.append("child-after")
    r = await gc()
    log.append("child-got:" + string(r))
    return r + 1
}
async function body() {
    c = child()
    spawn(c)
    await yield_now()
    return await c
}
async function main() {
    sh = shield(body)
    spawn(sh)
    await yield_now()
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[4, ["child-start", "child-after", "gc-start", "gc-end", "child-got:3"]]"##);
}

#[test]
fn external_cancel_during_teardown_keeps_frozen_unobserved_error() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function fail() { throw "first-error" }
async function looper() {
    log.append("looper-start")
    try { await yield_now(); await yield_now(); log.append("looper-end") } catch e { log.append("looper-caught:" + e.kind) }
    return 1
}
async function owner() {
    spawn(fail())
    spawn(shield(looper))
    return "owner-value"
}
async function canceller(h) {
    await yield_now()
    cancel(h)
    return none
}
async function main() {
    o = owner()
    holder.set(o)
    x = canceller(holder.get())
    spawn(o)
    spawn(x)
    outcome = ""
    try { await o } catch e { outcome = e.kind + "|" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["user|first-error", ["looper-start", "looper-end"]]"##);
}

#[test]
fn nested_loop_safepoints_inner_and_outer_continue_through_finally() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
holder = cell(none)
log = []
async function victim_nested() {
    h = holder.get()
    out = []
    i = 0
    j = 0
    try {
        while i < 100 {
            i = i + 1
            while j < 100 {
                j = j + 1
                if j == 2 { cancel(h) }
                try { continue } finally { log.append("inner-fin:" + string(i) + ":" + string(j)) }
            }
            out.append("after-inner")
        }
    } catch e { out.append(e.kind + ":" + string(i) + ":" + string(j)) }
    return out
}
async function victim_outer() {
    h = holder.get()
    out = []
    i = 0
    try {
        while i < 100 {
            i = i + 1
            for x in [1, 2] { y = x }
            if i == 2 { cancel(h) }
            try { continue } finally { log.append("outer-fin:" + string(i)) }
        }
    } catch e { out.append(e.kind + ":" + string(i)) }
    return out
}
async function main() {
    out = []
    v = victim_nested()
    holder.set(v)
    out.append(await v)
    v = victim_outer()
    holder.set(v)
    out.append(await v)
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[[["cancelled:1:2"], ["cancelled:2"]], ["inner-fin:1:1", "inner-fin:1:2", "outer-fin:1", "outer-fin:2"]]"##);
}

#[test]
fn std_task_arity_keyword_and_callable_errors_are_exact() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, shield, spawn, yield_now
msgs = []
async function f() { return 1 }
try { scope() } catch e { msgs.append(e.kind + "|" + e.message) }
try { shield() } catch e { msgs.append(e.kind + "|" + e.message) }
try { spawn() } catch e { msgs.append(e.kind + "|" + e.message) }
try { cancel() } catch e { msgs.append(e.kind + "|" + e.message) }
try { yield_now(1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { spawn(none, none) } catch e { msgs.append(e.kind + "|" + e.message) }
try { cancel(none, none) } catch e { msgs.append(e.kind + "|" + e.message) }
t = f()
try { cancel(t, extra = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { yield_now(extra = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { scope(f()) } catch e { msgs.append(e.kind + "|" + e.message) }
try { shield(yield_now()) } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(
        v,
        r##"["arity|scope() expects at least 1 argument(s), got 0", "arity|shield() expects at least 1 argument(s), got 0", "arity|spawn() expects 1 argument(s), got 0", "arity|cancel() expects 1 argument(s), got 0", "arity|yield_now() expects 0 argument(s), got 1", "arity|spawn() expects 1 argument(s), got 2", "arity|cancel() expects 1 argument(s), got 2", "arity|native function std.task.cancel() does not accept keyword arguments", "arity|native function std.task.yield_now() does not accept keyword arguments", "type|std.task.scope() first argument must be callable, got task", "type|std.task.shield() first argument must be callable, got task"]"##
    );
}

#[test]
fn scope_and_shield_accept_builtin_and_native_callables() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import scope, shield
from std.math import idiv
from myapp.rt import check, loop_check
out = []
msgs = []
async function main() {
    out.append(await scope(idiv, 7, 2))
    out.append(await shield(string, 42))
    out.append(await scope(type, 1))
    out.append(await shield(abs, -5))
    out.append(await scope(loop_check, 3))
    out.append(await scope(check))
    try { await scope(string) } catch e { msgs.append(e.kind + "|" + e.message) }
    try { await scope(idiv, 1, 0) } catch e { msgs.append(e.kind + "|" + e.message) }
    try { await shield(idiv, 1) } catch e { msgs.append(e.kind + "|" + e.message) }
    return [out, msgs]
}
await main()
"#,
    );
    assert_eq!(
        v,
        r##"[[3, "42", "number", 5, 3, true], ["arity|string() expects 1 argument(s), got 0", "zero_division|division by zero", "arity|idiv() expects 2 argument(s), got 1"]]"##
    );
}

#[test]
fn repeated_cancelled_task_cycles_are_reclaimed_and_root_drains() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
log = []
async function child(c) {
    c.set([c])
    try { await yield_now() } catch e { return e.kind }
    return "ran"
}
async function main() {
    seen = []
    for i in range(40) {
        c = cell(none)
        t = child(c)
        spawn(t)
        cancel(t)
        r = await t
        seen.append(r)
        t = none
        c = none
        r = none
    }
    for i in range(40) {
        c = cell(none)
        t = child(c)
        spawn(t)
        await yield_now()
        cancel(t)
        r = await t
        seen.append(r)
        t = none
        c = none
        r = none
    }
    return seen
}
done = await main()
log = []
[done.length(), done[0], done[79], log]
"#,
    );
    assert_eq!(v, r##"[80, "cancelled", "cancelled", []]"##);
    let _ = interp.collect_scoped_cycles();
    assert_eq!(interp.live_task_count(), 0, "root scope drained: no live task leaks");
    assert_eq!(interp.live_cell_count(), 0, "cancelled-task cell cycles reclaimed");
}

#[test]
fn adoption_of_completed_task_delivers_inline_even_when_scope_pending() {
    // Adoption of an already-completed returned task is an inline
    // delivery, never a cancellation point: even though the wrapper
    // cancels the scope task before returning the completed handle,
    // the scope completes with the adopted value (or the adopted
    // error), not with the cancellation error.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope
from std.cell import cell
holder = cell(none)
done_ok = cell(none)
done_bad = cell(none)
async function ok() { return 5 }
async function bad() { throw "adopted-boom" }
function wrapper_ok() {
    cancel(holder.get())
    return done_ok.get()
}
function wrapper_bad() {
    cancel(holder.get())
    return done_bad.get()
}
async function main() {
    q = ok()
    qv = await q
    done_ok.set(q)
    b = bad()
    seen = ""
    try { await b } catch e { seen = e.message }
    done_bad.set(b)
    st = scope(wrapper_ok)
    holder.set(st)
    ok_result = await st
    st2 = scope(wrapper_bad)
    holder.set(st2)
    bad_msg = ""
    try { await st2 } catch e { bad_msg = e.kind + "|" + e.message }
    return [qv, seen, ok_result, bad_msg]
}
await main()
"#,
    );
    assert_eq!(v, r##"[5, "adopted-boom", 5, "user|adopted-boom"]"##);
}

#[test]
fn waiter_cancelled_after_target_completes_before_resuming_raises_at_await() {
    // The waiter suspended at its await before the target completed;
    // cancelling it while its wakeup is queued but before it resumes
    // still delivers cancellation at that await (the target outcome
    // stays cached and the owner can still read it afterwards).
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
async function slow() {
    await yield_now()
    return 7
}
async function waiter(t) {
    try { r = await t; return "waiter-got:" + string(r) } catch e { return "waiter-caught:" + e.kind + ":" + e.message }
}
async function canceller(h) {
    await yield_now()
    cancel(h)
    return none
}
async function main() {
    t = slow()
    w = waiter(t)
    holder.set(w)
    x = canceller(holder.get())
    spawn(t)
    spawn(w)
    spawn(x)
    wr = await w
    cached = await t
    return [wr, cached]
}
await main()
"#,
    );
    assert_eq!(v, r##"["waiter-caught:cancelled:task cancelled", 7]"##);
}

#[test]
fn shield_scope_close_propagates_unobserved_descendant_error() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function bad() {
    log.append("bad-start")
    await yield_now()
    await yield_now()
    throw "descendant-error"
}
async function body() {
    spawn(bad())
    await yield_now()
    return "body-value"
}
async function main() {
    sh = shield(body)
    spawn(sh)
    await yield_now()
    await yield_now()
    cancel(sh)
    outcome = ""
    try { await sh } catch e { outcome = e.kind + "|" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["user|descendant-error", ["bad-start"]]"##);
}

#[test]
fn shielded_waiter_catches_target_error_despite_pending() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function bad() {
    await yield_now()
    await yield_now()
    throw "target-boom"
}
async function body() {
    try { await bad() } catch e { return "caught:" + e.kind + ":" + e.message }
    return "no-error"
}
async function main() {
    sh = shield(body)
    holder.set(sh)
    spawn(sh)
    await yield_now()
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["caught:user:target-boom", []]"##);
}

#[test]
fn cancellation_during_close_with_shielded_child_still_cancels_owner() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function child() {
    log.append("child-start")
    await yield_now()
    await yield_now()
    log.append("child-end")
    return 1
}
async function owner() {
    spawn(shield(child))
    log.append("owner-body")
    return "owner-value"
}
async function canceller(h) {
    await yield_now()
    cancel(h)
    return none
}
async function main() {
    o = owner()
    holder.set(o)
    x = canceller(holder.get())
    spawn(o)
    spawn(x)
    outcome = ""
    try { await o } catch e { outcome = e.kind + "|" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["cancelled|task cancelled", ["owner-body", "child-start", "child-end"]]"##);
}

#[test]
fn inherited_pending_skips_channel_send_and_async_native_producer() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, spawn
from std.channel import channel
from std.cell import cell
from myapp.rt import async_calls, async_ready
holder = cell(none)
ch = channel(1)
async function parent_channel() {
    h = holder.get()
    out = []
    cancel(h)
    st = ch.send(42)
    spawn(st)
    try { await st } catch e { out.append("send-await:" + e.kind) }
    return [out, st]
}
async function parent_hostop() {
    h = holder.get()
    out = []
    cancel(h)
    ht = async_ready(5)
    spawn(ht)
    try { await ht } catch e { out.append("hostop-await:" + e.kind) }
    return [out, ht]
}
async function main() {
    before = async_calls()
    p = parent_channel()
    holder.set(p)
    pr = await p
    send_msg = ""
    try { await pr[1] } catch e { send_msg = e.kind + "|" + e.message }
    sent = await ch.send(7)
    pair = await ch.receive()
    mid = async_calls()
    p2 = parent_hostop()
    holder.set(p2)
    pr2 = await p2
    hostop_msg = ""
    try { await pr2[1] } catch e { hostop_msg = e.kind + "|" + e.message }
    after_spawn = async_calls()
    scoped = await scope(async_ready, 11)
    after_scope = async_calls()
    return [pr[0], send_msg, sent == none, pair, mid - before, pr2[0], hostop_msg, after_spawn - before, scoped, after_scope - before]
}
await main()
"#,
    );
    assert_eq!(v, r##"[["send-await:cancelled"], "cancelled|task cancelled", true, [true, 7], 0, ["hostop-await:cancelled"], "cancelled|task cancelled", 0, 11, 1]"##);
}

#[test]
fn return_through_shield_finally_and_shield_cleanup_error_in_finally() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup")
    await yield_now()
    return none
}
async function bad_cleanup() {
    await yield_now()
    throw "cleanup-boom"
}
async function victim_return_through() {
    h = holder.get()
    cancel(h)
    try { return 1 } finally { await shield(cleanup) }
    return 3
}
async function victim_finally_cleanup_throws() {
    h = holder.get()
    try { cancel(h); await yield_now() } finally { await shield(bad_cleanup) }
    return "unreached"
}
async function victim_catch_shield_then_fresh_point() {
    h = holder.get()
    out = []
    try { cancel(h); await yield_now() } catch e {
        out.append("caught:" + e.kind)
        await shield(cleanup)
        out.append("after-cleanup")
    }
    try { await yield_now() } catch e { out.append("fresh:" + e.kind) }
    return out
}
async function main() {
    out = []
    v = victim_return_through()
    holder.set(v)
    out.append(await v)
    v = victim_finally_cleanup_throws()
    holder.set(v)
    msg = ""
    try { await v } catch e { msg = e.kind + "|" + e.message }
    out.append(msg)
    v = victim_catch_shield_then_fresh_point()
    holder.set(v)
    out.append(await v)
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[[1, "user|cleanup-boom", ["caught:cancelled", "after-cleanup", "fresh:cancelled"]], ["cleanup", "cleanup"]]"##);
}

#[test]
fn scope_and_shield_cannot_adopt_themselves() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import scope, shield
from std.cell import cell
holder = cell(none)
function wrapper() { return holder.get() }
async function main() {
    out = []
    st = scope(wrapper)
    holder.set(st)
    try { await st } catch e { out.append("scope:" + e.kind + "|" + e.message) }
    st2 = shield(wrapper)
    holder.set(st2)
    try { await st2 } catch e { out.append("shield:" + e.kind + "|" + e.message) }
    return out
}
await main()
"#,
    );
    assert_eq!(v, r##"["scope:task|task cannot await itself", "shield:task|task cannot await itself"]"##);
}

#[test]
fn scope_adoption_of_shielded_returned_task_while_pending_runs_it() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope, shield, spawn, yield_now
from std.cell import cell
holder = cell(none)
sh_holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup-start")
    await yield_now()
    log.append("cleanup-end")
    return 8
}
function wrapper_running() {
    cancel(holder.get())
    return sh_holder.get()
}
function wrapper_unstarted() {
    cancel(holder.get())
    return shield(cleanup)
}
async function main() {
    out = []
    sh = shield(cleanup)
    sh_holder.set(sh)
    spawn(sh)
    st = scope(wrapper_running)
    holder.set(st)
    out.append(await st)
    st2 = scope(wrapper_unstarted)
    holder.set(st2)
    out.append(await st2)
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[[8, 8], ["cleanup-start", "cleanup-end", "cleanup-start", "cleanup-end"]]"##);
}

#[test]
fn scope_adoption_channel_send_commits_or_not_before_adoption() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, scope
from std.channel import channel
from std.cell import cell
holder = cell(none)
ch = channel(1)
function wrapper_send() { return ch.send(42) }
function wrapper_send_cancelled() {
    cancel(holder.get())
    return ch.send(43)
}
async function main() {
    out = []
    out.append(await scope(wrapper_send))
    out.append(await ch.receive())
    st = scope(wrapper_send_cancelled)
    holder.set(st)
    msg = ""
    try { await st } catch e { msg = e.kind + "|" + e.message }
    out.append(msg)
    sent = await ch.send(7)
    out.append(await ch.receive())
    return out
}
await main()
"#,
    );
    assert_eq!(v, r##"[none, [true, 42], "cancelled|task cancelled", [true, 7]]"##);
}

#[test]
fn sync_native_callback_cancels_observed_at_next_point_or_check() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel
from std.cell import cell
from myapp.rt import call1, call1_check
holder = cell(none)
log = []
function helper(x) {
    log.append("helper:" + string(x))
    cancel(holder.get())
    return x + 1
}
async function victim_plain() {
    out = []
    try {
        r = call1(helper, 41)
        out.append("native-returned:" + string(r))
        i = 0
        while i < 100 { i = i + 1 }
    } catch e { out.append(e.kind + ":" + string(i)) }
    return out
}
async function victim_check() {
    out = []
    try {
        r = call1_check(helper, 1)
        out.append("native-returned:" + string(r))
    } catch e { out.append("native-check:" + e.kind + ":" + e.message) }
    return out
}
async function main() {
    out = []
    v = victim_plain()
    holder.set(v)
    out.append(await v)
    v = victim_check()
    holder.set(v)
    out.append(await v)
    return [out, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[[["native-returned:42", "cancelled:1"], ["native-check:cancelled:task cancelled"]], ["helper:41", "helper:1"]]"##);
}

#[test]
fn catch_continue_through_shield_finally_safepoints_at_dispatch() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function cleanup() {
    log.append("cleanup")
    await yield_now()
    return none
}
async function victim() {
    h = holder.get()
    out = []
    i = 0
    try {
        cancel(h)
        while i < 100 {
            i = i + 1
            try { throw "skip-me" } catch e { continue } finally { await shield(cleanup) }
        }
    } catch e { out.append(e.kind + ":" + string(i)) }
    return out
}
async function main() {
    v = victim()
    holder.set(v)
    r = await v
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[["cancelled:1"], ["cleanup"]]"##);
}

#[test]
fn spawned_then_cancelled_before_first_slice_without_a_point_completes() {
    // §6.7 state distinction: cancel of an *unstarted* task completes
    // it cancelled without running defaults/body, and a child
    // *attached while* the owner is pending completes cancelled at
    // start (cancel_at_start, covered above). A task that was
    // already spawned (running) when the request lands is delivered
    // cancellation only at a cancellation point; with no point
    // before normal completion it loses the race and keeps its
    // value, exactly like a body that caught cancellation and then
    // reached completion without another point.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
async function literal(d = 1) { return d }
async function main() {
    out = []
    y0 = yield_now()
    cancel(y0)
    try { await y0 } catch e { out.append("unstarted-yield:" + e.kind) }
    t = literal()
    spawn(t)
    cancel(t)
    out.append(await t)
    y = yield_now()
    spawn(y)
    cancel(y)
    out.append(await y == none)
    return out
}
await main()
"#,
    );
    assert_eq!(v, r##"["unstarted-yield:cancelled", 1, true]"##);
}

#[test]
fn shielded_body_awaiting_spawned_yield_now_after_pending() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield, spawn, yield_now
log = []
async function body() {
    await yield_now()
    log.append("body-resumed")
    y = yield_now()
    spawn(y)
    r = await y
    log.append("yield-done")
    return r == none
}
async function main() {
    sh = shield(body)
    spawn(sh)
    await yield_now()
    await yield_now()
    cancel(sh)
    r = await sh
    return [r, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"[true, ["body-resumed", "yield-done"]]"##);
}

#[test]
fn uncaught_cancellation_at_await_wins_over_child_error_at_close() {
    // The victim is cancelled while suspended awaiting its owned
    // child and does not catch: its abnormal cancelled outcome is
    // frozen at scope close even though the child then throws its
    // own (unobserved) error during teardown.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder = cell(none)
log = []
async function bad() {
    log.append("bad-start")
    try { await yield_now(); await yield_now() } catch e {
        log.append("bad-caught:" + e.kind)
        throw "child-error"
    }
    return "bad-normal"
}
async function victim() {
    r = await bad()
    return "victim-got:" + string(r)
}
async function main() {
    v = victim()
    holder.set(v)
    spawn(v)
    await yield_now()
    await yield_now()
    cancel(v)
    outcome = ""
    try { await v } catch e { outcome = e.kind + "|" + e.message }
    return [outcome, log]
}
await main()
"#,
    );
    assert_eq!(v, r##"["cancelled|task cancelled", ["bad-start", "bad-caught:cancelled"]]"##);
}

/// #157 regression: cancelling a task suspended at an await wakes
/// it at that await (cached runtime handles in the wake path),
/// the cancellation error is delivered there, and the target's
/// own cached outcome is neither consumed nor corrupted by the
/// cancelled waiter's removal from its waiter list.
#[test]
fn scheduler_157_cancel_suspended_awaiter_preserves_target_outcome() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, spawn, yield_now
async function gate() {
    await yield_now()
    await yield_now()
    return 7
}
async function victim(g) {
    try { await g } catch e { return "caught:" + e.kind }
    return "not-caught"
}
async function main() {
    g = gate()
    spawn(g)
    v = victim(g)
    spawn(v)
    await yield_now()
    cancel(v)
    verdict = await v
    gate_result = await g
    return [verdict, gate_result]
}
await main()
"#,
    );
    assert_eq!(v, r##"["caught:cancelled", 7]"##);
}