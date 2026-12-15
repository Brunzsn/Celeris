#![forbid(unsafe_code)]

//! Cooperative cancellation, shielding, and full structured scope
//! closing (SPEC 6.7 Cancellation / Shielding / Structured scope
//! closing, 10.5 `std.task`, 10.6 `check_cancelled`, 11.4): sticky
//! pending requests, delivery only at cancellation points and VM
//! safepoints, shield masking (including awaiting shielded tasks),
//! `scope`/`shield` adoption, unobserved-error teardown ordering,
//! cancellation during scope waiting, and finally overrides.

use levitas_core::host::{HostContext, NativeModule, NativeResult};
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

fn rt_module() -> NativeModule {
    NativeModule::new("myapp.rt")
        .function("check", Arity::Exact(0), check_fn)
        .function("loop_check", Arity::Exact(1), loop_check_fn)
        .function("call1", Arity::Exact(2), call1_fn)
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
fn direct_cancel_of_unstarted_shield_completes_cancelled() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r#"
from std.task import cancel, shield
log = []
async function body() { log.append("ran"); return 1 }
t = shield(body)
cancel(t)
outcome = ""
try { await t } catch e { outcome = e.kind + "|" + e.message }
[outcome, log]
"#,
    );
    assert_eq!(v, "[\"cancelled|task cancelled\", []]");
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
    assert_eq!(err.kind, "cancelled");
    assert_eq!(err.msg, "task cancelled");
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