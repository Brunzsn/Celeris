#![forbid(unsafe_code)]

//! Isolate-local channel-handle collection (SPEC 10.7): channel
//! values are opaque leaves to the scoped collector, their wrapper
//! external references are released exactly once when the last local
//! holder dies (local-cycle sweep or plain-drop prune), live aliases
//! keep channels externally referenced, safepoints in long loops
//! bound the leak, and interpreters sharing one channel graph sweep
//! cross-isolate channel cycles at their safepoints. Test-only
//! native injection creates real channels in the script heap; guest
//! std.channel operations are intentionally not used here.

use levitas_core::host::{HostContext, HostError, NativeModule, NativeResult};
use levitas_core::{Arity, ChannelGraph, ChannelShared, TransferSnapshot, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

static COUNTER: AtomicUsize = AtomicUsize::new(0);
static CREATED: Mutex<Vec<Arc<ChannelShared>>> = Mutex::new(Vec::new());

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

fn make_channel_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst) as u64 + 1;
    let shared = Arc::new(ChannelShared::new_with_capacity(id, 1));
    CREATED.lock().unwrap_or_else(|e| e.into_inner()).push(shared.clone());
    Ok(Value::channel_with_shared(shared))
}

/// Returns a bare `cell(channel)`: exercises the epoch-gated bare-cell
/// interior scan on the native-return path (the wrapper inside the
/// cell must be tracked even though the return root is a cell).
fn make_boxed_channel_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst) as u64 + 1;
    let shared = Arc::new(ChannelShared::new_with_capacity(id, 1));
    CREATED.lock().unwrap_or_else(|e| e.into_inner()).push(shared.clone());
    Ok(Value::cell(Value::channel_with_shared(shared)))
}

/// Stores a *fresh, untracked* wrapper for the first created channel
/// inside the given cell (plus the cell itself): the wrapper was
/// never noted/adopted by any interpreter, so its garbage death must
/// never decrement the channel's external count.
fn wrap_existing_in_cell_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let shared = CREATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .first()
        .cloned()
        .ok_or_else(|| HostError::value("no channel created yet"))?;
    let untracked = Value::channel_with_shared(shared);
    match &args[0] {
        Value::Cell(cell) => {
            cell.set(Value::list(vec![args[0].clone(), untracked]));
            Ok(Value::None)
        }
        other => Err(HostError::value(format!("expected cell, got {}", other.type_name()))),
    }
}

fn swept_count_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
    Ok(Value::int(created.iter().filter(|c| c.is_swept()).count() as i64))
}

fn ccoll_module() -> NativeModule {
    NativeModule::new("myapp.ccoll")
        .function("make_channel", Arity::Exact(0), make_channel_fn)
        .function("make_boxed_channel", Arity::Exact(0), make_boxed_channel_fn)
        .function("wrap_existing_in_cell", Arity::Exact(1), wrap_existing_in_cell_fn)
        .function("swept_count", Arity::Exact(0), swept_count_fn)
}

fn reset_created() {
    CREATED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    COUNTER.store(0, Ordering::SeqCst);
}

fn created_len() -> usize {
    CREATED.lock().unwrap_or_else(|e| e.into_inner()).len()
}

fn created_at(index: usize) -> Arc<ChannelShared> {
    CREATED.lock().unwrap_or_else(|e| e.into_inner())[index].clone()
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn repl_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(ccoll_module()).expect("native module");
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

#[test]
fn garbage_cycle_holding_channel_releases_external_once_and_sweeps() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.ccoll import make_channel
c = cell(none)
ch = make_channel()
c.set([c, ch, ch])
c = none
ch = none
"#);
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1, "creation handle counted");
    assert!(!shared.is_swept());
    // Static observer + isolate tracking registry + wrapper's Arc
    // + this test's own clone.
    assert_eq!(Arc::strong_count(&shared), 4);
    assert_eq!(interp.live_channel_count(), 1);

    assert!(interp.collect_scoped_cycles() >= 1, "cell cycle reclaimed");
    assert_eq!(shared.external_ref_count(), 0, "released exactly once despite duplicate slots");
    assert!(shared.is_swept(), "graph sweep at the scoped safepoint");
    assert_eq!(Arc::strong_count(&shared), 2, "static observer + this test's clone");
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

#[test]
fn live_alias_keeps_channel_external_until_plain_drop() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.ccoll import make_channel
c = cell(none)
ch = make_channel()
keep = ch
c.set([c, ch])
c = none
ch = none
"#);
    let shared = created_at(0);
    assert!(interp.collect_scoped_cycles() >= 1, "garbage cell reclaimed");
    assert_eq!(shared.external_ref_count(), 1, "live alias keep still roots the channel");
    assert!(!shared.is_swept());

    // Plain (non-cycle) drop: the wrapper dies, and the next
    // collection prune releases its reference and sweeps the graph.
    run_ok(&mut interp, "keep = none
");
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
    assert_eq!(Arc::strong_count(&shared), 2, "static observer + this test's clone");
}

#[test]
fn nested_holders_in_local_cycles_release_their_channels() {
    let _guard = serial_lock();
    let cases: Vec<(&str, &str)> = vec![
        ("map key", "h = {ch: 1}
"),
        ("record field", "record Holder { v }
h = Holder { v: ch }
"),
        ("enum field", "enum Wrap { One { v } }
h = Wrap.One { v: ch }
"),
        ("closure capture", "function capture(x) { return function() { return x } }
h = capture(ch)
"),
        ("map value in cell list", "h = {\"k\": ch}\n"),
    ];
    for (label, setup) in cases {
        reset_created();
        let mut interp = repl_interp();
        let src = format!(
            "from std.cell import cell
from myapp.ccoll import make_channel
c = cell(none)
ch = make_channel()
{setup}c.set([c, h])
c = none
ch = none
h = none
"
        );
        run_ok(&mut interp, &src);
        let shared = created_at(0);
        assert_eq!(shared.external_ref_count(), 1, "{label}: held by local cycle");
        assert!(interp.collect_scoped_cycles() >= 1, "{label}: cycle reclaimed");
        assert_eq!(shared.external_ref_count(), 0, "{label}: released on sweep");
        assert!(shared.is_swept(), "{label}: graph-swept");
        assert_eq!(interp.live_channel_count(), 0, "{label}");
    }
}

#[test]
fn long_loop_channel_cycles_are_bounded_by_safepoints() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    let swept_during = run_value(&mut interp, r#"
from std.cell import cell
from myapp.ccoll import make_channel, swept_count
for i in range(40) {
    ch = make_channel()
    c = cell(none)
    c.set([c, ch])
    c = none
    ch = none
}
swept_count()
"#);
    assert_eq!(created_len(), 40);
    let swept_during = swept_during.as_i64().expect("swept count int");
    assert!(swept_during >= 16, "safepoints swept before the loop ended, got {swept_during}");
    assert!(interp.scoped_sweep_count() >= 2, "scoped sweeps ran inside the loop");

    interp.collect_scoped_cycles();
    for i in 0..40 {
        let shared = created_at(i);
        assert_eq!(shared.external_ref_count(), 0, "channel {i} external leaked");
        assert!(shared.is_swept(), "channel {i} not swept");
    }
    assert_eq!(interp.live_channel_count(), 0);
    assert_eq!(interp.channel_graph().registered_count(), 0);
}

#[test]
fn retained_channels_appended_to_list_do_not_resweep_full_heap() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    let v = run_value(&mut interp, r#"
from myapp.ccoll import make_channel
chs = []
for i in range(1000) { chs.append(make_channel()) }
length(chs)
"#);
    assert_eq!(v, Value::int(1000));
    assert_eq!(created_len(), 1000);
    for index in [0usize, 500, 999] {
        assert_eq!(created_at(index).external_ref_count(), 1, "retained channel {index} stays externally referenced");
    }
    assert_eq!(interp.live_channel_count(), 1000);
    // Deterministic #51 scaling bound: nursery sweeps (young
    // wrappers only) carry the frequent trigger; full sweeps stay
    // geometrically spaced instead of scanning every retained
    // channel's wrappers every 16 creations.
    assert!(interp.nursery_sweep_count() > 0, "nursery sweeps must engage for large heaps");
    assert!(interp.scoped_sweep_count() <= 24, "full sweeps: {}", interp.scoped_sweep_count());
}

#[test]
fn young_cycle_holding_channel_releases_external_exactly_once_under_nursery() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
cells = []
for i in range(300) { cells.append(cell(i)) }
"#);
    run_ok(&mut interp, r#"
from myapp.ccoll import make_channel
ch = make_channel()
c = cell(none)
c.set([c, ch])
c = none
ch = none
"#);
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1, "held by the young local cycle");
    let nursery_before = interp.nursery_sweep_count();
    run_ok(&mut interp, r#"
for i in range(32) { cells.append(cell(i)) }
"#);
    assert!(interp.nursery_sweep_count() > nursery_before, "nursery sweep ran");
    assert_eq!(shared.external_ref_count(), 0, "nursery released the wrapper exactly once");
    assert!(shared.is_swept());
    assert_eq!(interp.live_channel_count(), 0);
    let _ = interp.collect_scoped_cycles();
    assert_eq!(shared.external_ref_count(), 0, "no double release at the forced sweep");
}

#[test]
fn plain_channel_drop_releases_without_any_cell() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from myapp.ccoll import make_channel
ch = make_channel()
ch = none
for i in range(20) { x = i }
"#);
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1, "below the safepoint threshold");
    assert_eq!(interp.collect_scoped_cycles(), 0, "no cells/tasks to reclaim");
    assert_eq!(shared.external_ref_count(), 0, "channel prune released it");
    assert!(shared.is_swept());
    assert_eq!(interp.live_channel_count(), 0);
}

#[test]
fn adopt_charges_and_releases_one_external_reference() {
    let _guard = serial_lock();
    let mut interp = Interpreter::new();
    let shared = Arc::new(ChannelShared::new_with_capacity(99, 1));
    assert!(shared.release_external_ref().reached_zero, "creator discharged");
    let wrapper = Value::channel_with_shared(shared.clone());
    interp.adopt_channel_value(&wrapper);
    assert_eq!(shared.external_ref_count(), 1, "adoption charged");
    assert_eq!(interp.live_channel_count(), 1);
    drop(wrapper);
    let report = interp.collect_channel_graph();
    assert_eq!(report.channels_swept, 1);
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
    assert_eq!(interp.live_channel_count(), 0);
}

#[test]
fn shared_graph_sweeps_cross_interpreter_cycle_at_safepoints() {
    let _guard = serial_lock();
    reset_created();
    let graph = Arc::new(ChannelGraph::new());
    let mut interp_a = Interpreter::new();
    let mut interp_b = Interpreter::new();
    interp_a.set_channel_graph(graph.clone());
    interp_b.set_channel_graph(graph.clone());

    let a = Arc::new(ChannelShared::new_with_capacity(61, 1));
    let b = Arc::new(ChannelShared::new_with_capacity(62, 1));
    graph.register(&a);
    graph.register(&b);
    // Fresh-creation references are the producers' charges; each
    // isolate notes its own wrapper (no double charge).
    let wrap_a = Value::channel_with_shared(a.clone());
    let wrap_b = Value::channel_with_shared(b.clone());
    interp_a.note_channel_value(&wrap_a);
    interp_b.note_channel_value(&wrap_b);
    drop(wrap_a);
    drop(wrap_b);

    // Cross-cycle through queued snapshots, as a channels runtime
    // would enqueue them.
    let hold_b = Value::list(vec![Value::channel_with_shared(b.clone())]);
    a.try_send(TransferSnapshot::from_value(&hold_b).expect("snap"), false).expect("a queues b");
    let hold_a = Value::list(vec![Value::channel_with_shared(a.clone())]);
    b.try_send(TransferSnapshot::from_value(&hold_a).expect("snap"), false).expect("b queues a");
    drop(hold_a);
    drop(hold_b);
    let weak_a = Arc::downgrade(&a);
    let weak_b = Arc::downgrade(&b);

    // A's wrapper died plainly; its safepoint releases A, but B is
    // still externally held by the other isolate, so the cycle marks.
    let report_a = interp_a.collect_channel_graph();
    assert_eq!(report_a.channels_swept, 0);
    assert!(!a.is_swept() && !b.is_swept());
    assert_eq!(a.external_ref_count(), 0);
    assert_eq!(b.external_ref_count(), 1);

    // B's safepoint releases the last external reference and the
    // shared graph sweeps the whole cross-isolate cycle.
    let report_b = interp_b.collect_channel_graph();
    assert_eq!(report_b.channels_swept, 2);
    assert!(a.is_swept() && b.is_swept());
    assert_eq!(graph.registered_count(), 0);
    drop(a);
    drop(b);
    assert!(weak_a.upgrade().is_none(), "a leaked a strong ref");
    assert!(weak_b.upgrade().is_none(), "b leaked a strong ref");
}

#[test]
fn channel_free_script_registers_nothing() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    assert!(
        interp.channel_graph_if_initialized().is_none(),
        "no graph before any channel exists"
    );
    run_ok(&mut interp, "xs = [1, 2, 3]\nxs.append(4)\n");
    assert_eq!(interp.live_channel_count(), 0);
    // The zero-cost gate (SPEC 10.7/13.3): a channel-free script
    // never initializes the channel graph, and explicitly collecting
    // on such an isolate sweeps nothing without initializing it.
    assert!(
        interp.channel_graph_if_initialized().is_none(),
        "channel-free script must not initialize the channel graph"
    );
    let report = interp.collect_channel_graph();
    assert_eq!(report.channels_swept, 0);
    assert_eq!(report.buffered_dropped, 0);
    assert!(
        interp.channel_graph_if_initialized().is_none(),
        "collecting a channel-free isolate must not initialize the graph"
    );
    assert_eq!(interp.scoped_sweep_count(), 0);
    assert_eq!(created_len(), 0);
}

#[test]
fn native_bare_cell_channel_is_tracked_and_released() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from myapp.ccoll import make_boxed_channel
boxed = make_boxed_channel()
boxed = none
"#);
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1, "creation charge");
    // The cell died plainly with its global, taking the tracked
    // wrapper with it. Counting live channels prunes dead wrappers
    // (releasing the charge and sweeping), which is what proves the
    // bare-cell interior was tracked: an untracked wrapper would
    // leave the external count at 1 forever.
    assert_eq!(interp.live_channel_count(), 0, "dead interior wrapper pruned");
    interp.collect_scoped_cycles();
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
    assert_eq!(interp.live_channel_count(), 0);
}

#[test]
fn untracked_wrapper_in_garbage_does_not_release_external() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    run_ok(&mut interp, r#"
from std.cell import cell
from myapp.ccoll import make_channel, wrap_existing_in_cell
c = cell(none)
ch = make_channel()
keep = ch
wrap_existing_in_cell(c)
c = none
ch = none
"#);
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1, "only the tracked creation charge");
    assert!(interp.collect_scoped_cycles() >= 1, "cell cycle reclaimed");
    // The garbage held only an untracked wrapper for this channel:
    // releasing it would steal `keep`'s tracked reference.
    assert_eq!(shared.external_ref_count(), 1, "untracked garbage wrapper must not decrement");
    assert!(!shared.is_swept(), "still held by keep");

    run_ok(&mut interp, "keep = none\n");
    assert_eq!(interp.live_channel_count(), 0, "tracked wrapper pruned on death");
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
}

#[test]
fn interpreter_drop_releases_tracked_externals_and_sweeps() {
    let _guard = serial_lock();
    reset_created();
    let shared = {
        let mut interp = repl_interp();
        run_ok(&mut interp, r#"
from myapp.ccoll import make_channel
ch = make_channel()
"#);
        let shared = created_at(0);
        assert_eq!(shared.external_ref_count(), 1);
        assert_eq!(interp.live_channel_count(), 1);
        assert!(!shared.is_swept());
        shared
        // interp drops here without an explicit collect_channel_graph
    };
    assert_eq!(shared.external_ref_count(), 0, "Drop released the tracked wrapper");
    assert!(shared.is_swept(), "Drop swept the graph");
}

#[test]
fn host_held_wrapper_keeps_channel_until_host_drop_and_prunes() {
    let _guard = serial_lock();
    reset_created();
    let mut interp = repl_interp();
    // The host (test) retains the returned wrapper outside the
    // isolate after the script global is dropped: the wrapper is
    // still alive, so the prune must not release its reference.
    run_ok(
        &mut interp,
        "from myapp.ccoll import make_channel\nch = make_channel()\n",
    );
    let held = interp.get_global("ch").expect("host-held channel value");
    let shared = created_at(0);
    assert_eq!(shared.external_ref_count(), 1);
    run_ok(&mut interp, "ch = none\n");
    assert_eq!(interp.live_channel_count(), 1, "host-held wrapper is alive");
    assert_eq!(shared.external_ref_count(), 1);
    assert!(!shared.is_swept());
    drop(held);
    assert_eq!(
        interp.live_channel_count(),
        0,
        "host drop prunes the wrapper"
    );
    assert_eq!(shared.external_ref_count(), 0);
    assert!(shared.is_swept());
    assert_eq!(interp.channel_graph().registered_count(), 0);
}
