#![forbid(unsafe_code)]

//! std.channel runtime (SPEC 10.7, 10.5, 6.7, 7.1): construction
//! errors, lazy send/receive operation tasks, rendezvous and bounded
//! FIFO semantics, close/drain, transfer snapshots (a fresh copy of
//! cells even in one isolate), cancellation/shielding integration,
//! scope interaction, and channel-graph lifecycle hooks.

use levitas_core::host::{HostContext, HostDescriptor, HostError, HostType, NativeModule, NativeResult};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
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

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> TempProject {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "levitas-channels-{}-{}-{}",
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

#[test]
fn constructor_errors_exact_and_value_semantics() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
msgs = []
try { channel("x") } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(1.5) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(-1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(cap = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(none) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(true) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel([]) } catch e { msgs.append(e.kind + "|" + e.message) }
rendezvous = channel()
zero = channel(0)
bounded = channel(2)
floatint = channel(2.0)
m = {}
m[rendezvous] = "hit"
truthy = "falsy"
if rendezvous { truthy = "truthy" }
[type(rendezvous), string(rendezvous), truthy, rendezvous == rendezvous.copy(), rendezvous.copy() == rendezvous, rendezvous == bounded, rendezvous == zero, type(bounded), type(floatint), m[rendezvous.copy()], msgs]
"##,
    );
    assert_eq!(
        v,
        r#"["channel", "<channel>", "truthy", true, true, false, false, "channel", "channel", "hit", ["type|channel() capacity must be a number, got string", "type|channel() capacity must be an integer", "value|channel() capacity must not be negative", "arity|channel() expects 0 or 1 argument(s), got 2", "arity|native function std.channel.channel() does not accept keyword arguments", "type|channel() capacity must be a number, got none", "type|channel() capacity must be a number, got bool", "type|channel() capacity must be a number, got list"]]"#
    );
}

#[test]
fn method_arity_keyword_unknown_and_attribute_errors() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
ch = channel(1)
msgs = []
try { ch.foo() } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.length() } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.send() } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.send(1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.receive(1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.close(1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.send(v = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.receive(x = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.close(x = 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.copy(1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { y = ch.send } catch e { msgs.append(e.kind + "|" + e.message) }
try { y2 = ch.foo } catch e { msgs.append(e.kind + "|" + e.message) }
try { ch.sort() } catch e { msgs.append(e.kind + "|" + e.message) }
[type(ch.send(1)), type(ch.receive()), msgs]
"##,
    );
    assert_eq!(
        v,
        r#"["task", "task", ["type|channel has no method 'foo'", "type|channel has no method 'length'", "arity|send() expects 1 argument(s), got 0", "arity|send() expects 1 argument(s), got 2", "arity|receive() expects 0 argument(s), got 1", "arity|close() expects 0 argument(s), got 1", "arity|send() does not accept keyword arguments", "arity|receive() does not accept keyword arguments", "arity|close() does not accept keyword arguments", "arity|copy() expects 0 argument(s), got 1", "type|channel has no attribute 'send' (methods must be called)", "type|channel has no attribute 'foo' (methods must be called)", "type|sort() must be called on a list, got channel"]]"#
    );
}

#[test]
fn rendezvous_lazy_tasks_and_argument_evaluation_order() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn
log = []
function mark(v) { log.append(v); return v }
holder = channel()
function make_ch() { log.append("recv"); return holder }
ch = channel(1)
await ch.send(1)
t = ch.send(2)
midtype = type(t)
r1 = await ch.receive()
await t
r2 = await ch.receive()
order_task = make_ch().send(mark("arg"))
order_mid = log.copy()
spawn(order_task)
opair = await holder.receive()
odone = await order_task
[r1, r2, midtype, order_mid, opair, odone == none]
"##,
    );
    assert_eq!(
        v,
        r#"[[true, 1], [true, 2], "task", ["arg", "recv"], [true, "arg"], true]"#
    );
}

#[test]
fn send_snapshot_is_built_when_the_task_starts() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.cell import cell
from std.task import spawn
ch = channel(1)
c = cell(1)
t = ch.send(c)
c.set(2)
spawn(t)
pair = await ch.receive()
[pair[0], pair[1].get(), pair[1] == c, c.get()]
"##,
    );
    // The call evaluated the argument (the cell handle); the
    // transfer snapshot is built when the send task executes, so
    // the copy sees the value as of task start -- and is still an
    // independent cell in the receiver.
    assert_eq!(v, r#"[true, 2, false, 2]"#);
}

#[test]
fn bounded_fifo_multiple_senders_receivers_and_awaiters() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn, yield_now
ch = channel(1)
log = []
async function sender(v) { await ch.send(v); log.append("s:" + string(v)) }
async function receiver(tag) { pair = await ch.receive(); log.append(tag + ":" + string(pair[1])); return pair[1] }
async function share(t) { return await t }
async function main() {
    spawn(sender(1))
    spawn(sender(2))
    spawn(sender(3))
    await yield_now()
    await yield_now()
    r1 = receiver("r1")
    r2 = receiver("r2")
    r3 = receiver("r3")
    spawn(r1)
    spawn(r2)
    spawn(r3)
    v1 = await r1
    v2 = await r2
    v3 = await r3
    ch2 = channel(1)
    await ch2.send(9)
    rt = ch2.receive()
    s1 = share(rt)
    s2 = share(rt)
    spawn(s1)
    spawn(s2)
    p1 = await s1
    p2 = await s2
    return [v1, v2, v3, log, p1, p2, p1 == p2]
}
await main()
"##,
    );
    assert_eq!(
        v,
        r#"[1, 2, 3, ["s:1", "r1:1", "r2:2", "r3:3", "s:2", "s:3"], [true, 9], [true, 9], true]"#
    );
}

#[test]
fn close_drains_wakes_and_is_idempotent() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn, yield_now
out = []
ch = channel(2)
await ch.send(1)
await ch.send(2)
out.append(ch.close() == none)
out.append(ch.close() == none)
out.append(await ch.receive())
out.append(await ch.receive())
out.append(await ch.receive())
try { await ch.send(3) } catch e { out.append(e.kind + "|" + e.message) }
ch2 = channel()
async function recv2() { return await ch2.receive() }
rt = recv2()
spawn(rt)
await yield_now()
await yield_now()
await yield_now()
ch2.close()
out.append(await rt)
ch3 = channel(1)
await ch3.send("a")
async function send2() { await ch3.send("b") }
st = send2()
spawn(st)
await yield_now()
await yield_now()
await yield_now()
ch3.close()
try { await st } catch e { out.append(e.kind + "|" + e.message) }
out.append(await ch3.receive())
out.append(await ch3.receive())
function make() { return channel(1) }
temp_ret = make().close()
async function closer() {
    cch = channel()
    f = () => cch.close()
    r = f()
    pair = await cch.receive()
    return [r == none, pair]
}
out.append(temp_ret == none)
out.append(await closer())
out
"##,
    );
    assert_eq!(
        v,
        r#"[true, true, [true, 1], [true, 2], [false, none], "channel|send on closed channel", [false, none], "channel|send on closed channel", [true, "a"], [false, none], true, [true, [false, none]]]"#
    );
}

#[test]
fn transfer_copies_cells_cycles_closures_channels_and_records() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.cell import cell
from std.task import spawn
record Point { x, y }
async function main() {
    ch = channel(2)
    c = cell(10)
    s = ch.send([c, c])
    spawn(s)
    pair = await ch.receive()
    got = pair[1]
    got[0].set(99)
    cell_results = [got[0].get(), got[1].get(), got[0] == got[1], got[0] == c, c.get()]
    cyc = cell(none)
    lst = [cyc]
    cyc.set(lst)
    s2 = ch.send(cyc)
    spawn(s2)
    pair2 = await ch.receive()
    gotc = pair2[1]
    cycle_results = [gotc == cyc, gotc.get()[0] == gotc]
    base = cell(100)
    inc = () => base.get() + 1
    s3 = ch.send(inc)
    spawn(s3)
    pair3 = await ch.receive()
    gotf = pair3[1]
    base.set(900)
    closure_results = [gotf(), base.get(), gotf == inc]
    s4 = ch.send(string)
    spawn(s4)
    pair4 = await ch.receive()
    builtin_results = [pair4[1](42)]
    inner = channel(1)
    s5 = ch.send(inner)
    spawn(s5)
    pair5 = await ch.receive()
    gotch = pair5[1]
    await gotch.send("x")
    innerpair = await gotch.receive()
    channel_results = [gotch == inner, innerpair]
    p = Point { x: 1, y: 2 }
    s6 = ch.send(p)
    spawn(s6)
    pair6 = await ch.receive()
    record_results = [pair6[1].x, pair6[1].y, pair6[1] == p, type(pair6[1])]
    return [cell_results, cycle_results, closure_results, builtin_results, channel_results, record_results]
}
await main()
"##,
    );
    assert_eq!(
        v,
        r#"[[99, 99, true, false, 10], [false, true], [101, 900, false], ["42"], [true, [true, "x"]], [1, 2, true, "Point"]]"#
    );
}
#[test]
fn channel_transfer_many_record_and_enum_types_rebind_to_destination() {
    // Structural scaling (issue #62): 128 distinct record types and
    // 128 distinct enum types (256 total) cross a channel message in
    // one transfer. Record/enum equality is allocation identity
    // (Rc::ptr_eq on the type), so whole-list equality against
    // freshly constructed destination values proves every received
    // type rebound to the destination allocation through the
    // hash-keyed registry. No timing assertion (flaky); at this size
    // the former quadratic registry build and per-node linear
    // resolver scans would each perform 256*256 comparisons.
    let mut interp = interp();
    let mut decls = String::new();
    let mut values = String::new();
    for i in 0..128 {
        decls.push_str(&format!("record R{i} {{ x, y }}\n"));
        decls.push_str(&format!("enum E{i} {{ A, B {{ x }} }}\n"));
        if i > 0 {
            values.push_str(", ");
        }
        values.push_str(&format!("R{i} {{ x: {i}, y: {i} }}"));
        values.push_str(", ");
        if i % 2 == 0 {
            values.push_str(&format!("E{i}.A"));
        } else {
            values.push_str(&format!("E{i}.B {{ x: {i} }}"));
        }
    }
    let src = format!(
        "from std.channel import channel\nfrom std.task import spawn\n{decls}function make_all() {{ return [{values}] }}\nasync function main() {{\n    ch = channel(1)\n    s = ch.send(make_all())\n    spawn(s)\n    pair = await ch.receive()\n    got = pair[1]\n    exp = make_all()\n    return [got == exp, got[0].x, got[2].x]\n}}\nawait main()\n"
    );
    let v = eval_repr(&mut interp, &src);
    assert_eq!(v, "[true, 0, 1]");
}
#[test]
fn channel_transfer_duplicate_alias_and_enum_name_edges() {
    // Duplicate alias: PointAlias holds the same record type value as
    // Point, so both received type values are the one destination
    // allocation (RecordType equality is Rc identity). Same
    // variants, different enum names: E1 and E2 stay distinct types
    // even with equal variant names and field values.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn
record Point { x, y }
PointAlias = Point
enum E1 { A, B { x } }
enum E2 { A, B { x } }
async function main() {
    ch = channel(1)
    payload = [Point, PointAlias, Point { x: 1, y: 2 }, E1.B { x: 1 }, E2.B { x: 1 }]
    s = ch.send(payload)
    spawn(s)
    pair = await ch.receive()
    got = pair[1]
    exp = [Point, PointAlias, Point { x: 1, y: 2 }, E1.B { x: 1 }, E2.B { x: 1 }]
    return [got == exp, got[0] == got[1], got[3] == got[4]]
}
await main()
"##,
    );
    assert_eq!(v, "[true, true, false]");
}
#[test]
fn channel_transfer_enum_same_name_different_variants_stay_distinct() {
    // Modules c and d each declare a distinct enum named Kind with
    // different variants. Received values must rebind by the full
    // canonical key (name + variants/fields), not by name alone.
    let project = TempProject::new("channel-enum-same-name");
    project.write(
        "c.lv",
        "enum Kind { A }\nfunction make() { return Kind.A }\n",
    );
    project.write(
        "d.lv",
        "enum Kind { A, B }\nfunction make() { return Kind.B }\n",
    );
    project.write(
        "main.lv",
        "import c\nimport d\nfrom std.channel import channel\nfrom std.task import spawn\nasync function main() {\n    ch = channel(1)\n    s = ch.send([c.make(), d.make()])\n    spawn(s)\n    pair = await ch.receive()\n    got = pair[1]\n    return [got == [c.Kind.A, d.Kind.B], got[0] == d.Kind.A]\n}\nresult = await main()\n",
    );
    let mut interp = interp();
    interp
        .run_entry_file(&project.entry())
        .expect("entry should run");
    let result = interp.get_global("result").expect("result global");
    assert_eq!(result.repr(), "[true, false]");
}

#[test]
fn transfer_rejections_are_atomic_task_errors() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
import std.math
ch = channel(1)
async function quick() { return 1 }
t = quick()
msgs = []
st = ch.send(t)
msgs.append(type(st))
try { await st } catch e { msgs.append(e.kind + "|" + e.message) }
try { await ch.send([t]) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await ch.send(math) } catch e { msgs.append(e.kind + "|" + e.message) }
await ch.send(5)
[await ch.receive(), msgs]
"##,
    );
    assert_eq!(
        v,
        r#"[[true, 5], ["task", "value|cannot transfer task across isolate boundary", "value|cannot transfer task across isolate boundary", "value|cannot transfer module namespace across isolate boundary"]]"#
    );
}

#[test]
fn cancellation_of_unstarted_and_inherited_operations_never_commits() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import cancel, spawn
from std.cell import cell
holder = cell(none)
log = []
ch = channel(1)
s = ch.send(1)
cancel(s)
try { await s } catch e { log.append("send:" + e.kind + ":" + e.message) }
r = ch.receive()
cancel(r)
try { await r } catch e { log.append("recv:" + e.kind + ":" + e.message) }
await ch.send(2)
log.append(await ch.receive())
async function parent() {
    log.append("parent-start")
    cancel(holder.get())
    t = ch.send(9)
    spawn(t)
    try { await t } catch e { log.append("inherited:" + e.kind) }
    return "parent-done"
}
p = parent()
holder.set(p)
log.append(await p)
await ch.send(3)
log.append(await ch.receive())
log
"##,
    );
    assert_eq!(
        v,
        r#"["send:cancelled:task cancelled", "recv:cancelled:task cancelled", [true, 2], "parent-start", "inherited:cancelled", "parent-done", [true, 3]]"#
    );
}

#[test]
fn cancellation_while_waiting_sender_and_receiver_loses_nothing() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import cancel, spawn, yield_now
log = []
ch = channel(1)
await ch.send(1)
async function sender2() {
    try { await ch.send(2); return "sent2" } catch e { return "err:" + e.kind + ":" + e.message }
}
s2 = sender2()
spawn(s2)
await yield_now()
await yield_now()
await yield_now()
cancel(s2)
log.append(await s2)
log.append(await ch.receive())
await ch.send(3)
log.append(await ch.receive())
rch = channel()
async function receiver3() {
    try { pair = await rch.receive(); return "got:" + string(pair[1]) } catch e { return "err:" + e.kind + ":" + e.message }
}
r3 = receiver3()
spawn(r3)
await yield_now()
await yield_now()
await yield_now()
cancel(r3)
log.append(await r3)
async function sender7() { await rch.send(7) }
s7 = sender7()
spawn(s7)
log.append(await rch.receive())
log.append(await s7)
log
"##,
    );
    assert_eq!(
        v,
        r#"["err:cancelled:task cancelled", [true, 1], [true, 3], "err:cancelled:task cancelled", [true, 7], none]"#
    );
}

#[test]
fn shielded_channel_wait_is_masked_and_persistent_cancellation_reapplies() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import cancel, shield, spawn, yield_now
log = []
ch = channel()
async function recvbody() { pair = await ch.receive(); log.append("body-got:" + string(pair[1])); return pair }
async function sender() { await ch.send(7) }
async function main() {
    sh = shield(recvbody)
    spawn(sh)
    await yield_now()
    await yield_now()
    await yield_now()
    await yield_now()
    cancel(sh)
    st = sender()
    spawn(st)
    pair = await sh
    await st
    return pair
}
[await main(), log]
"##,
    );
    assert_eq!(v, r#"[[true, 7], ["body-got:7"]]"#);
    let mut interp_b = { let mut fresh = Interpreter::new(); fresh.register_bundled_modules().expect("bundled modules"); fresh };
    let v2 = eval_repr(
        &mut interp_b,
        r##"
from std.channel import channel
from std.task import cancel, spawn, yield_now
from std.cell import cell
holder2 = cell(none)
ch2 = channel(1)
async function victim() {
    h = holder2.get()
    out = []
    cancel(h)
    try { await yield_now() } catch e { out.append("yield:" + e.kind) }
    try { await ch2.receive() } catch e { out.append("recv:" + e.kind + ":" + e.message) }
    return out
}
async function main2() {
    v = victim()
    holder2.set(v)
    spawn(v)
    r = await v
    await ch2.send(5)
    pair = await ch2.receive()
    return [r, pair]
}
await main2()
"##,
    );
    assert_eq!(
        v2,
        r#"[["yield:cancelled", "recv:cancelled:task cancelled"], [true, 5]]"#
    );
}

#[test]
fn scope_close_propagates_unobserved_send_on_closed() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn
ch = channel(1)
ch.close()
async function badsender() { await ch.send(1) }
async function main() { spawn(badsender()); return "main-val" }
outcome = ""
try { await main() } catch e { outcome = e.kind + "|" + e.message }
async function observed() {
    try { await ch.send(2) } catch e { return "seen:" + e.kind + ":" + e.message }
    return "unreached"
}
[outcome, await observed()]
"##,
    );
    assert_eq!(
        v,
        r#"["channel|send on closed channel", "seen:channel:send on closed channel"]"#
    );
}

#[test]
fn channel_graph_hooks_release_and_sweep() {
    let mut interp = interp();
    assert_eq!(eval_repr(&mut interp, "1 + 1"), "2");
    assert_eq!(interp.cell_sweep_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
    let chval = eval(
        &mut interp,
        "from std.channel import channel\nch = channel(1)\nch",
    );
    assert_eq!(chval.as_channel_shared().map(|s| s.external_ref_count()), Some(1));
    let pair = eval_repr(
        &mut interp,
        "await ch.send(ch)\np = await ch.receive()\n[p[0], p[1] == ch]",
    );
    assert_eq!(pair, "[true, true]");
    assert_eq!(chval.as_channel_shared().map(|s| s.external_ref_count()), Some(2));
    eval_repr(&mut interp, "ch.close()");
    assert_eq!(interp.collect_channel_graph().channels_swept, 0);
    let mut interp2 = { let mut fresh = Interpreter::new(); fresh.register_bundled_modules().expect("bundled modules"); fresh };
    let held = eval(
        &mut interp2,
        r##"
from std.channel import channel
from std.cell import cell
async function make() {
    c = cell(none)
    cc = channel(1)
    lst = [c, cc, cc]
    c.set(lst)
    await cc.send(cc)
    return cc
}
held = await make()
held
"##,
    );
    // Creation external (1) plus the queued self-snapshot internal
    // edge (not yet converted: no receive happened in make()).
    let shared = held.as_channel_shared().expect("channel value");
    assert_eq!(shared.external_ref_count(), 1);
    assert_eq!(interp2.live_channel_count(), 1);
    // The garbage cell cycle is swept, but live aliases (the module
    // global and this Rust handle) keep the wrapper externally
    // alive: the sweep tally must NOT release or sweep it (#32
    // tracked-wrapper model: release exactly once, at wrapper
    // death, when no holder outside the garbage remains).
    interp2.collect_scoped_cycles();
    assert_eq!(shared.external_ref_count(), 1);
    assert!(!shared.is_swept());
    // Drop every live alias: the next sweep releases the wrapper's
    // one counted reference and graph-sweeps the channel,
    // dropping its queued self-snapshot deterministically.
    interp2.run_repl(&parse("held = none")).expect("drop alias");
    drop(held);
    interp2.collect_scoped_cycles();
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
    assert_eq!(interp2.live_channel_count(), 0);
    assert_eq!(interp2.channel_graph().registered_count(), 0);
}

#[test]
fn repeated_channel_lifecycle_leaks_nothing() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
async function stress() {
    i = 0
    while i < 60 {
        c = channel(1)
        await c.send(i)
        p = await c.receive()
        if p[1] != i { throw "mismatch" }
        await c.send(c)
        q = await c.receive()
        if q[1] != c { throw "self mismatch" }
        i = i + 1
    }
    return none
}
await stress()
"##,
    );
    assert_eq!(v, "none");
    interp.collect_scoped_cycles();
    interp.collect_channel_graph();
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

#[test]
fn plainly_dropped_self_referential_channel_releases_and_prunes() {
    // A channel whose only remaining reference is its own queued
    // snapshot: the wrapper dies plainly (frame locals dropped),
    // the prune releases its external reference, and the guarded
    // sweep drops the queued self-message and unregisters it.
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
async function make() {
    cc = channel(1)
    await cc.send(cc)
    return none
}
await make()
"##,
    );
    assert_eq!(v, "none");
    let report = interp.collect_channel_graph();
    assert_eq!(report.channels_swept, 1);
    assert_eq!(report.buffered_dropped, 1);
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

#[test]
fn entry_file_imported_channel_binding() {
    let project = TempProject::new("imported-channel");
    project.write(
        "mod.lv",
        "from std.channel import channel\nshared = channel(1)\n",
    );
    project.write(
        "main.lv",
        "import mod\nfrom mod import shared\nout = []\nawait shared.send(3)\nout.append(await shared.receive())\nout.append(shared.close() == none)\nout.append(await shared.receive())\nout.append(await mod.shared.receive())\nresult = out\n",
    );
    let mut interp = interp();
    interp.run_entry_file(&project.entry()).expect("entry should run");
    assert_eq!(
        eval_repr(&mut interp, "result"),
        "[[true, 3], true, [false, none], [false, none]]"
    );
}

#[test]
fn root_uncaught_channel_error_keeps_kind_and_message() {
    let mut interp = interp();
    let stmts = parse(
        "from std.channel import channel\nch = channel(1)\nawait ch.send(1)\nch.close()\nawait ch.send(2)\n",
    );
    let err: RuntimeError = interp
        .run_repl(&stmts)
        .expect_err("script should fail");
    assert_eq!(err.kind(), "channel");
    assert_eq!(err.msg(), "send on closed channel");
}

// ---- failing-restore Transfer host (B2) ---------------------------------------

struct FlakyBox {
    value: std::cell::RefCell<i64>,
}

struct FlakyPayload {
    value: i64,
    failures_left: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

fn flaky_get(_ctx: &mut dyn HostContext, b: &FlakyBox, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*b.value.borrow()))
}

fn flaky_transfer(b: &FlakyBox) -> Result<std::sync::Arc<dyn std::any::Any + Send + Sync>, HostError> {
    Ok(std::sync::Arc::new(FlakyPayload {
        value: *b.value.borrow(),
        failures_left: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
    }))
}

fn flaky_restore(payload: &dyn std::any::Any) -> Result<FlakyBox, HostError> {
    let p = payload
        .downcast_ref::<FlakyPayload>()
        .ok_or_else(|| HostError::host("bad flaky payload"))?;
    let remaining = p.failures_left.load(Ordering::SeqCst);
    if remaining > 0 {
        p.failures_left.store(remaining - 1, Ordering::SeqCst);
        return Err(HostError::host("restore boom"));
    }
    Ok(FlakyBox { value: std::cell::RefCell::new(p.value) })
}

fn flaky_descriptor() -> Result<std::rc::Rc<HostDescriptor>, HostError> {
    HostType::<FlakyBox>::new("flakybox")
        .read_only_method("get", Arity::exact(0), flaky_get)
        .transfer(flaky_transfer, flaky_restore)
        .build()
}

fn make_flaky(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let n = if args.is_empty() { 0 } else { args[0].as_i64()? };
    flaky_descriptor()?.wrap(FlakyBox { value: std::cell::RefCell::new(n) })
}

fn flaky_module() -> NativeModule {
    NativeModule::new("myapp.flaky")
        .function("make", Arity::exact(1), make_flaky)
        .host_type(flaky_descriptor().expect("flaky descriptor"))
}

fn interp_with_flaky() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(flaky_module()).expect("flaky module");
    interp
}

#[test]
fn failed_materialization_never_loses_the_message() {
    // The first materialization of the queued snapshot fails in the
    // host Transfer restore; the receive errors WITHOUT consuming:
    // the message stays queued, unconverted and in order, and the
    // next receive delivers it intact.
    let mut interp = interp_with_flaky();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from myapp.flaky import make
ch = channel(1)
await ch.send(make(41))
msgs = []
try { await ch.receive() } catch e { msgs.append(e.kind + "|" + e.message) }
pair = await ch.receive()
[pair[0], pair[1].get(), msgs]
"##,
    );
    assert_eq!(v, r#"[true, 41, ["host|restore boom"]]"#);
    // Exactly one wrapper tracked for ch (no leaked/duplicated
    // accounting from the failed attempt), still registered.
    assert_eq!(interp.live_channel_count(), 1);
    assert_eq!(interp.channel_graph().registered_count(), 1);
}

#[test]
fn failed_materialization_on_waiting_receiver_requeues_front() {
    // Receiver already waiting when the send commits: delivery
    // converts edges in the core pump, materialization then fails,
    // and the snapshot is front-requeued with exact edge rollback
    // for the next receiver.
    let mut interp = interp_with_flaky();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn, yield_now
from myapp.flaky import make
ch = channel()
async function receiver() {
    try { return await ch.receive() } catch e { return e.kind + "|" + e.message }
}
res = receiver()
spawn(res)
await yield_now()
await yield_now()
await yield_now()
await ch.send(make(7))
first = await res
pair = await ch.receive()
[first, pair[0], pair[1].get()]
"##,
    );
    assert_eq!(v, r#"["host|restore boom", true, 7]"#);
}


#[test]
fn committed_operation_is_not_retroactively_cancelled() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import cancel, spawn
from std.cell import cell
holder = cell(none)
ch = channel()
rt = ch.receive()
holder.set(rt)
async function sender() {
    await ch.send(41)
    cancel(holder.get())
    return "sender-done"
}
async function main() {
    spawn(rt)
    st = sender()
    spawn(st)
    pair = await rt
    rest = await st
    return [pair, rest]
}
await main()
"##,
    );
    assert_eq!(v, r#"[[true, 41], "sender-done"]"#);
}

#[test]
fn channel_receivers_through_container_places() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
record Holder { ch }
chs = [channel(1)]
await chs[0].send("list")
p1 = await chs[0].receive()
m = {"c": channel(1)}
await m.c.send("map")
p2 = await m.c.receive()
h = Holder { ch: channel(1) }
await h.ch.send("record")
p3 = await h.ch.receive()
[p1, p2, p3]
"##,
    );
    assert_eq!(v, r#"[[true, "list"], [true, "map"], [true, "record"]]"#);
}

#[test]
fn waiting_on_empty_open_channel_deadlocks_without_spinning() {
    let mut interp = interp();
    let stmts = parse("from std.channel import channel\nch = channel()\nawait ch.receive()\n");
    let err: RuntimeError = interp
        .run_repl(&stmts)
        .expect_err("script should fail");
    assert_eq!(err.kind(), "task");
    assert_eq!(err.msg(), "deadlock: no ready tasks");
}

#[test]
fn many_distinct_local_channel_waits_deadlock() {
    // Structural scaling guard (#59): W tasks suspended on W distinct
    // purely-local channels. The blocked-wait check dedupes channels
    // by allocation pointer in a hash map, so reaching the deadlock
    // outcome is linear in W; a missed external holder would hang
    // instead of reporting the ordinary deadlock.
    let mut interp = interp();
    let stmts = parse(
        r##"
from std.channel import channel
from std.task import spawn
async function recv(c) { return await c.receive() }
tasks = []
i = 0
while i < 512 {
    c = channel()
    t = recv(c)
    spawn(t)
    tasks.append(t)
    i = i + 1
}
await tasks[0]
"##,
    );
    let err: RuntimeError = interp
        .run_repl(&stmts)
        .expect_err("script should fail");
    assert_eq!(err.kind(), "task");
    assert_eq!(err.msg(), "deadlock: no ready tasks");
}

#[test]
fn cross_isolate_channel_send_receive_close_cancel_and_functions() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
from std.task import cancel, yield_now
async function child_recv(c) { return await c.receive() }
async function child_send(c, v) { await c.send(v); return "sent" }
async function child_call(c) { pair = await c.receive(); return pair[1](21) }
async function child_make_fn(c) { g = (x) => x + 100; await c.send(g); return "made" }
function seven(x) { return x * 7 }
async function main() {
    out = []
    ch = channel(1)
    t1 = spawn(child_recv, ch)
    t2 = spawn(child_send, ch, 41)
    same_handle = ch == ch.copy()
    out.append(await t2)
    out.append(await t1)
    ch2 = channel()
    t3 = spawn(child_recv, ch2)
    await yield_now()
    ch2.close()
    out.append(await t3)
    ch3 = channel()
    t4 = spawn(child_recv, ch3)
    await yield_now()
    cancel(t4)
    try { await t4; out.append("not-cancelled") } catch e { out.append(e.kind + "|" + e.message) }
    ch4 = channel(1)
    t5 = spawn(child_call, ch4)
    await ch4.send(seven)
    out.append(await t5)
    ch5 = channel(1)
    t6 = spawn(child_make_fn, ch5)
    pair5 = await ch5.receive()
    out.append(pair5[1](1))
    out.append(await t6)
    out.append(same_handle)
    return out
}
await main()
"##,
    );
    assert_eq!(
        v,
        r#"["sent", [true, 41], [false, none], "cancelled|task cancelled", 147, 101, "made", true]"#
    );
}

#[test]
fn cross_isolate_parent_blocked_on_receive_wakes_on_child_send() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
async function child_send(c, v) { await c.send(v); return "sent" }
async function main() {
    ch = channel()
    t = spawn(child_send, ch, 99)
    pair = await ch.receive()
    done = await t
    return [pair, done]
}
await main()
"##,
    );
    assert_eq!(v, r#"[[true, 99], "sent"]"#);
}







#[test]
fn constructor_edge_capacities_exact_errors_and_behavior() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn, yield_now
msgs = []
try { channel(1e30) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(-2.0) } catch e { msgs.append(e.kind + "|" + e.message) }
try { channel(-0.5) } catch e { msgs.append(e.kind + "|" + e.message) }
huge = channel(9223372036854775807)
log = []
nz = channel(-0.0)
async function nzsend() { await nz.send(1); log.append("nz-sent") }
nzt = nzsend(); spawn(nzt)
await yield_now(); await yield_now(); await yield_now()
mid = log.copy()
nzpair = await nz.receive()
nzdone = await nzt
fch = channel(2.0)
await fch.send(1)
await fch.send(2)
flog = []
async function third() { await fch.send(3); flog.append("third-sent"); return "third-done" }
tt = third(); spawn(tt)
await yield_now(); await yield_now(); await yield_now()
fmid = flog.copy()
p1 = await fch.receive()
tres = await tt
p2 = await fch.receive()
p3 = await fch.receive()
[msgs, type(huge), mid, nzpair, nzdone == none, log, fmid, p1, tres, p2, p3]
"##,
    );
    assert_eq!(
        v,
        r#"[["type|channel() capacity must be an integer", "value|channel() capacity must not be negative", "type|channel() capacity must be an integer"], "channel", [], [true, 1], true, ["nz-sent"], [], [true, 1], "third-done", [true, 2], [true, 3]]"#
    );
}

#[test]
fn channel_methods_on_namespace_temporaries_and_captured_bindings() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
import std.channel as sc
out = []
tmp = sc.channel(1)
await tmp.send("ns")
out.append(await tmp.receive())
function outer() {
    cch = channel(1)
    go = () => cch.send("cap")
    back = () => cch.receive()
    closer = () => cch.close()
    return [go, back, closer]
}
pf = outer()
await pf[0]()
out.append(await pf[1]())
out.append(pf[2]() == none)
out.append(await pf[1]())
msgs = []
try { sc.channel(1).foo() } catch e { msgs.append(e.kind + "|" + e.message) }
try { sc.channel(1).send(x=1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { sc.channel(1).receive(1) } catch e { msgs.append(e.kind + "|" + e.message) }
out.append(sc.channel(1).close() == none)
out.append(type(sc.channel(1).send(1)))
out.append(type(sc.channel(1).receive()))
[out, msgs]
"##,
    );
    assert_eq!(
        v,
        r#"[[[true, "ns"], [true, "cap"], true, [false, none], true, "task", "task"], ["type|channel has no method 'foo'", "arity|send() does not accept keyword arguments", "arity|receive() expects 0 argument(s), got 1"]]"#
    );
}

#[test]
fn cross_isolate_channel_functions_resolve_destination_module_envs() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
from std.cell import cell
G = 1000
box = cell(0)
function addg(x) { return x + G }
function bump() { box.set(box.get() + 1); return box.get() }
async function child_read(c) {
    pair = await c.receive(); f = pair[1]
    return [f(1), f == addg]
}
async function child_bump(c) {
    pair = await c.receive(); bf = pair[1]
    r1 = bf(); r2 = bf()
    await c.send(bf)
    return [r1, r2, box.get()]
}
async function main() {
    ch = channel(1)
    t = spawn(child_read, ch)
    await ch.send(addg)
    ra = await t
    ch2 = channel(1)
    t2 = spawn(child_bump, ch2)
    await ch2.send(bump)
    cres = await t2
    pf = (await ch2.receive())[1]
    pr = pf()
    return [ra, cres, pr, box.get(), pf == bump, addg(1)]
}
await main()
"##,
    );
    // Parent -> child: the received handle IS the child's copied
    // module binding and reads the child's G copy. Child -> parent:
    // bump mutates only the child's copied cell (reaching 2 there);
    // back in the parent the same binding mutates the parent's own
    // cell from 0 to 1.
    assert_eq!(v, r#"[[1001, true], [1, 2, 2], 1, 1, true, 1001]"#);
}

#[test]
fn cross_isolate_imported_module_functions_resolve_both_directions() {
    let project = TempProject::new("channel-imported-fn");
    project.write(
        "helper.lv",
        "from std.cell import cell\nHG = 500\ncellbox = cell(0)\nfunction addh(x) { return x + HG }\nfunction bump_h() { cellbox.set(cellbox.get() + 1); return cellbox.get() }\nfunction get_h() { return cellbox.get() }\n",
    );
    project.write(
        "main.lv",
        r##"
from std.channel import channel
from std.isolate import spawn
import helper
HG = 7
async function child(c) {
    hf = (await c.receive())[1]
    bf = (await c.receive())[1]
    b1 = bf(); b2 = bf()
    await c.send([hf, helper.addh, helper.HG, bf])
    return [hf(1), hf == helper.addh, bf == helper.bump_h, b1, b2, helper.get_h(), helper.HG]
}
async function main() {
    ch = channel(2)
    t = spawn(child, ch)
    await ch.send(helper.addh)
    await ch.send(helper.bump_h)
    cres = await t
    back = (await ch.receive())[1]
    pr = back[3]()
    helper_cell = helper.get_h()
    result = [cres, back[0] == back[1], back[0](2), back[2], pr, helper_cell, helper.HG, helper.addh(1)]
    return result
}
mainres = await main()
"##,
    );
    let mut interp = interp();
    interp
        .run_entry_file(&project.entry())
        .expect("entry should run");
    let v = eval_repr(&mut interp, "mainres");
    // The helper functions read the helper module's own globals in
    // whichever isolate executes them (HG 500, not the entry's 7):
    // the child's bump_h advances only the child's copied cell to 2,
    // the parent's copy starts from 0 and reaches 1.
    assert_eq!(
        v,
        r#"[[501, true, true, 1, 2, 2, 500], true, 502, 500, 1, 1, 500, 501]"#
    );
}

#[test]
fn grandchild_channel_functions_resolve_to_child_and_grandparent() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
G = 1000
function addg(x) { return x + G }
async function grandchild(c) { await c.send(addg); return "gc-done" }
async function child_self(c) {
    gt = spawn(grandchild, c)
    pair = await c.receive()
    return [pair[1](5), await gt, pair[1] == addg]
}
async function child_to_parent(c) {
    gt = spawn(grandchild, c)
    return await gt
}
async function main() {
    ch1 = channel(1)
    t1 = spawn(child_self, ch1)
    r1 = await t1
    ch2 = channel(1)
    t2 = spawn(child_to_parent, ch2)
    pair = await ch2.receive()
    r2 = [pair[1](5), pair[1] == addg, await t2]
    return [r1, r2]
}
await main()
"##,
    );
    assert_eq!(v, r#"[[1005, "gc-done", true], [1005, true, "gc-done"]]"#);
}

#[test]
fn cross_isolate_close_cancel_and_shield_wake_waiting_senders() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
from std.task import cancel, shield, spawn as tspawn, yield_now
async function sender(c, val) {
    try { await c.send(val); return "sent" } catch e { return e.kind + "|" + e.message }
}
async function spawn_sender(c) { t = spawn(sender, c, 9); return await t }
async function main() {
    out = []
    ch = channel()
    t = spawn(sender, ch, 9)
    c2 = channel(1); await c2.send(1); c2.close()
    t2 = spawn(sender, c2, 9)
    r2 = await t2
    ch.close()
    r1 = await t
    drained = await ch.receive()
    out.append([r1, r2, drained])
    ch3 = channel()
    t3 = spawn(sender, ch3, 1)
    t4 = spawn(sender, ch3, 2)
    await yield_now()
    cancel(t3)
    cr = "not-cancelled"
    try { await t3 } catch e { cr = e.kind + "|" + e.message }
    pair = await ch3.receive()
    sr = await t4
    out.append([cr, pair, sr])
    ch4 = channel()
    st = shield(spawn_sender, ch4)
    tspawn(st)
    cancel(st)
    spair = await ch4.receive()
    sres = await st
    out.append([spair, sres])
    return out
}
await main()
"##,
    );
    assert_eq!(
        v,
        r#"[["channel|send on closed channel", "channel|send on closed channel", [false, none]], ["cancelled|task cancelled", [true, 2], "sent"], [[true, 9], "sent"]]"#
    );
}

#[test]
fn cross_isolate_transfer_failures_are_atomic_in_both_directions() {
    let mut interp = interp_with_flaky();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.isolate import spawn
from std.task import yield_now
from myapp.flaky import make
async function receiver(c) {
    msgs = []
    try { await c.receive() } catch e { msgs.append(e.kind + "|" + e.message) }
    pair = await c.receive()
    return [msgs, pair[0], pair[1].get()]
}
async function bad_sender(c) {
    dummy = yield_now()
    msgs = []
    try { await c.send(dummy) } catch e { msgs.append(e.kind + "|" + e.message) }
    await c.send(44)
    return msgs
}
async function main() {
    out = []
    chw = channel()
    tw = spawn(receiver, chw)
    await chw.send(make(7))
    out.append(await tw)
    chb = channel(1)
    await chb.send(make(11))
    tb = spawn(receiver, chb)
    out.append(await tb)
    chs = channel(1)
    ts = spawn(bad_sender, chs)
    pair = await chs.receive()
    sres = await ts
    out.append([pair, sres])
    return out
}
await main()
"##,
    );
    // Waiting-receiver and buffered-peek materialization failures in
    // the child lose nothing: the first receive errors, the second
    // delivers the same message intact. A build-side transfer
    // failure in the child enqueues nothing; the next good send is
    // the first thing received.
    assert_eq!(
        v,
        r#"[[["host|restore boom"], true, 7], [["host|restore boom"], true, 11], [[true, 44], ["value|cannot transfer task across isolate boundary"]]]"#
    );
}

#[test]
fn cross_isolate_channel_cycle_releases_everything_on_drop() {
    let mut interp = interp();
    let vals = eval(
        &mut interp,
        "from std.channel import channel\nfrom std.isolate import spawn\na = channel(1)\nb = channel(1)\n[a, b]",
    );
    let (a_shared, b_shared) = match &vals {
        Value::List(items) => (
            items[0].as_channel_shared().expect("a channel").clone(),
            items[1].as_channel_shared().expect("b channel").clone(),
        ),
        other => panic!("expected [a, b] list, got {:?}", other),
    };
    let weak_a = std::sync::Arc::downgrade(&a_shared);
    let weak_b = std::sync::Arc::downgrade(&b_shared);
    let v = eval_repr(
        &mut interp,
        r##"
from std.cell import cell
async function child(x, y) {
    cx = cell(y)
    await x.send(cx)
    await y.send(() => x)
    return "cycled"
}
async function main() { t = spawn(child, a, b); return await t }
await main()
"##,
    );
    assert_eq!(v, "\"cycled\"");
    // The child completed and its interpreter dropped; the queued
    // snapshots still form the a <-> b cycle (a's queue holds a cell
    // containing b, b's queue holds a closure capturing a), kept
    // alive only by the parent's two globals.
    assert_eq!(a_shared.external_ref_count(), 1);
    assert_eq!(b_shared.external_ref_count(), 1);
    assert_eq!(a_shared.internal_ref_count(), 1);
    assert_eq!(b_shared.internal_ref_count(), 1);
    assert!(!a_shared.is_swept() && !b_shared.is_swept());
    assert_eq!(interp.live_channel_count(), 2);

    // Dropping every remaining alias (script globals, then the
    // host-held list) and running the safepoints releases each
    // external reference exactly once and sweeps the whole cycle:
    // no registry entry, no strong reference, no count leaks.
    eval_repr(&mut interp, "a = none\nb = none\n1");
    drop(vals);
    interp.collect_scoped_cycles();
    interp.collect_channel_graph();
    assert!(a_shared.is_swept() && b_shared.is_swept());
    assert_eq!(a_shared.external_ref_count(), 0);
    assert_eq!(b_shared.external_ref_count(), 0);
    assert_eq!(a_shared.internal_ref_count(), 0);
    assert_eq!(b_shared.internal_ref_count(), 0);
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
    drop(a_shared);
    drop(b_shared);
    assert!(weak_a.upgrade().is_none(), "channel a leaked a strong ref");
    assert!(weak_b.upgrade().is_none(), "channel b leaked a strong ref");
}

#[test]
fn closed_buffered_and_live_waiter_keep_channels_alive_until_release() {
    let mut interp = interp();
    // Closed-with-buffered-messages: alive while externally held.
    let held = eval(
        &mut interp,
        "from std.channel import channel\nch = channel(2)\nawait ch.send(1)\nawait ch.send(2)\nch.close()\nch",
    );
    let shared = held.as_channel_shared().expect("held channel").clone();
    interp
        .run_repl(&parse("ch = none"))
        .expect("drop script global");
    let report = interp.collect_channel_graph();
    assert_eq!(report.channels_swept, 0);
    assert!(!shared.is_swept());
    assert_eq!(shared.external_ref_count(), 1, "host-held wrapper roots it");
    assert_eq!(shared.queued_count(), 2);
    assert_eq!(interp.live_channel_count(), 1);
    drop(held);
    // The completed REPL root still caches the held value as its
    // outcome (one wrapper clone survives the host drop); the scoped
    // safepoint clears that completed task, which releases the last
    // external reference and sweeps the closed channel with its two
    // buffered messages still queued.
    let first = interp.collect_channel_graph();
    assert_eq!(first.channels_swept, 0);
    interp.collect_scoped_cycles();
    assert!(shared.is_swept());
    assert_eq!(shared.queued_count(), 0);
    assert_eq!(shared.external_ref_count(), 0);
    assert_eq!(interp.live_channel_count(), 0);

    // Live waiter: the channel survives losing its script global
    // while a receiver task is suspended on it (held via the cell),
    // the waiter observes close, and only then does everything
    // release.
    let v = eval(
        &mut interp,
        r##"
from std.cell import cell
from std.task import spawn, yield_now
holder = cell(none)
async function recv(c) { return await c.receive() }
async function main() {
    ch = channel()
    holder.set(ch)
    rt = recv(holder.get())
    spawn(rt)
    await yield_now(); await yield_now(); await yield_now()
    ch = none
    closed = holder.get().close()
    pair = await rt
    return [pair, closed == none, holder.get()]
}
await main()
"##,
    );
    let (pair, closed_ok, waited_shared) = match &v {
        Value::List(items) => (
            items[0].repr(),
            items[1].repr(),
            items[2]
                .as_channel_shared()
                .expect("waited channel")
                .clone(),
        ),
        other => panic!("expected waiter result list, got {:?}", other),
    };
    assert_eq!(pair, "[false, none]");
    assert_eq!(closed_ok, "true");
    assert_eq!(waited_shared.waiting_receiver_count(), 0);
    assert_eq!(interp.live_channel_count(), 1, "holder cell still roots it");
    assert!(!waited_shared.is_swept());

    eval_repr(&mut interp, "holder = none\n1");
    drop(v);
    interp.collect_scoped_cycles();
    interp.collect_channel_graph();
    assert!(waited_shared.is_swept());
    assert_eq!(waited_shared.external_ref_count(), 0);
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

#[test]
fn repeated_cross_isolate_channel_cycles_leak_nothing() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.cell import cell
from std.isolate import spawn
async function child(x, y) {
    cx = cell(y)
    await x.send(cx)
    await y.send(() => x)
    return none
}
async function once() {
    a = channel(1)
    b = channel(1)
    t = spawn(child, a, b)
    await t
    return none
}
async function main() {
    for i in range(16) { await once() }
    return "done"
}
await main()
"##,
    );
    assert_eq!(v, "\"done\"");
    interp.collect_scoped_cycles();
    interp.collect_channel_graph();
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

/// #157 regression: rendezvous receivers queued FIFO receive
/// messages in registration order (channel waiter registry stays
/// accurate when wake/enqueue go through cached runtime handles
/// and the per-task queued flag).
#[test]
fn scheduler_157_channel_receivers_wake_fifo() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import spawn, yield_now
ch = channel()
async function recv() { return await ch.receive() }
async function main() {
    r1 = recv()
    spawn(r1)
    r2 = recv()
    spawn(r2)
    r3 = recv()
    spawn(r3)
    await yield_now()
    await ch.send(10)
    await ch.send(20)
    await ch.send(30)
    return [await r1, await r2, await r3]
}
await main()
"##,
    );
    assert_eq!(v, "[[true, 10], [true, 20], [true, 30]]");
}

/// #157 regression: cancelling a task suspended on a channel
/// receive removes its waiter without consuming a message; a
/// later receiver still gets the next send intact, and the
/// cancelled receiver reports the cancellation error.
#[test]
fn scheduler_157_cancel_channel_waiter_consumes_no_message() {
    let mut interp = interp();
    let v = eval_repr(
        &mut interp,
        r##"
from std.channel import channel
from std.task import cancel, spawn, yield_now
ch = channel()
async function recv() { return await ch.receive() }
async function main() {
    r = recv()
    spawn(r)
    await yield_now()
    cancel(r)
    outcome = ""
    try { await r } catch e { outcome = e.kind }
    r2 = recv()
    spawn(r2)
    await yield_now()
    await ch.send(77)
    pair = await r2
    return [outcome, pair]
}
await main()
"##,
    );
    assert_eq!(v, "[\"cancelled\", [true, 77]]");
}
