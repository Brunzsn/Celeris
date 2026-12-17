#![forbid(unsafe_code)]

//! #152 regression tests: statement/loop-boundary temp clearing and
//! the cycle/cancellation safepoint gates.
//!
//! Temp clearing must drop exactly the slots a statement/loop body
//! could write (never live locals, loop blocks, or enclosing temps),
//! at the same boundaries as the former clear-to-frame-end code, and
//! the collector/cancellation safepoints fused into those boundaries
//! must fire exactly when due:
//! - a discarded temp holding a host value drops it at its statement
//!   boundary (observed with a drop-counting host type placed in
//!   *high* element temps, so a later call overwriting the base temp
//!   slot cannot mask a missed clear),
//! - cell cycles held only by a discarded loop temp are collected
//!   periodically inside the loop (the armed collector gate),
//! - cancellation still delivers at while back-edges, direct
//!   `continue`, and after a `continue` lexically inside `finally`
//!   (which itself overrides pending cancellation),
//! - try/finally and async suspension neither lose nor prematurely
//!   drop temps that are still live.

use levitas_core::host::{HostContext, HostDescriptor, HostType, NativeModule, NativeResult};
use levitas_core::{Arity, RuntimeError, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

static DROPS: AtomicUsize = AtomicUsize::new(0);

fn serial_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

struct DropBox {
    id: i64,
}

impl Drop for DropBox {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

fn dropbox_display(b: &DropBox) -> String {
    format!("<dropbox {}>", b.id)
}

fn make_dropbox_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let id = if args.is_empty() { 0 } else { args[0].as_i64()? };
    let desc = HostType::<DropBox>::new("dropbox").display(dropbox_display).build()?;
    desc.wrap(DropBox { id })
}

fn drop_count_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(DROPS.load(Ordering::SeqCst) as i64))
}

fn tempdrop_module() -> NativeModule {
    let desc: Rc<HostDescriptor> = HostType::<DropBox>::new("dropbox")
        .display(dropbox_display)
        .build()
        .expect("dropbox descriptor");
    NativeModule::new("myapp.tempdrop")
        .function("make_dropbox", Arity::Range(0, Some(1)), make_dropbox_fn)
        .function("drop_count", Arity::Exact(0), drop_count_fn)
        .host_type(desc)
}

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let toks = lexer::lex(src).expect("lex");
    parser::parse(toks).expect("parse")
}

fn interp() -> Interpreter {
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("bundled modules");
    vm.register_native_module(tempdrop_module()).expect("tempdrop module");
    vm
}

fn run(src: &str) -> (Interpreter, String) {
    let stmts = parse(src);
    let mut vm = interp();
    let fmt = |res: Result<Option<Value>, RuntimeError>| match res {
        Ok(Some(v)) => format!("ok:{}", v.repr()),
        Ok(None) => "ok:none".to_string(),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    };
    let out = fmt(vm.run_repl(&stmts));
    (vm, out)
}

fn check(name: &str, src: &str, expected: &str) {
    let (_vm, actual) = run(src);
    assert_eq!(actual, expected, "case {name}:\nsource:\n{src}");
}

#[test]
fn statement_boundary_drops_temps_in_high_slots() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // The discarded list's element temps sit above the list dest
    // temp (the slot a following call would overwrite first), so
    // `drop_count()` can only read 3 if the statement-boundary clear
    // covered the whole written range before it.
    check(
        "expr_stmt_high_temps",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n [make_dropbox(), make_dropbox(), make_dropbox()]\n a = drop_count()\n return a\n}\nf()",
        "ok:3",
    );
    DROPS.store(0, Ordering::SeqCst);
    check(
        "single_temp_stmt",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n make_dropbox()\n a = drop_count()\n return a\n}\nf()",
        "ok:1",
    );
}

#[test]
fn loop_bottom_clear_drops_previous_iteration_temps() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // Each iteration discards a two-element list as its last
    // statement; the fused bottom clear must drop both (including
    // the high element temp) before the next iteration reads the
    // counter. This pins the trailing-clear range fused into
    // FOR_RANGE_NEXT, not just the loop-exit wrapper clear.
    check(
        "range_loop_counts",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n counts = []\n for i in range(3) {\n  n = drop_count()\n  counts.append(n)\n  [make_dropbox(), make_dropbox()]\n }\n return counts\n}\nf()",
        "ok:[0, 2, 4]",
    );
    // Same drop timing through a while loop's per-statement clears
    // plus OP_LOOP_JUMP (no fused meta clear there).
    DROPS.store(0, Ordering::SeqCst);
    check(
        "while_loop_counts",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n counts = []\n i = 0\n while i < 3 {\n  n = drop_count()\n  counts.append(n)\n  [make_dropbox(), make_dropbox()]\n  i = i + 1\n }\n return counts\n}\nf()",
        "ok:[0, 2, 4]",
    );
    // List-for bottom path (FOR_NEXT) drops the same way.
    DROPS.store(0, Ordering::SeqCst);
    check(
        "list_loop_counts",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n counts = []\n for x in [10, 20, 30] {\n  n = drop_count()\n  counts.append(n)\n  make_dropbox()\n }\n return counts\n}\nf()",
        "ok:[0, 1, 2]",
    );
}

#[test]
fn temp_clearing_never_clobbers_live_locals_or_loop_block() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    check(
        "live_locals_across_clears",
        "function f() {\n xs = []\n s = 0\n for i in range(5) { xs.append(i * i)\n  s = s + xs[i] }\n return [s, xs, i]\n}\nf()",
        "ok:[30, [0, 1, 4, 9, 16], 4]",
    );
    check(
        "nested_loops_outer_temp_live",
        "function f() {\n r = []\n for a in range(3) {\n  for b in range(3) { r.append(a * 10 + b) }\n  r.append(99)\n }\n return r\n}\nf()",
        "ok:[0, 1, 2, 99, 10, 11, 12, 99, 20, 21, 22, 99]",
    );
    // Mutating the iterated list in the body still steps the
    // prepare-time snapshot (loop block above the body base).
    check(
        "snapshot_under_mutation",
        "function f() {\n xs = [1, 2, 3]\n r = []\n for x in xs { r.append(x)\n  xs.append(9) }\n return [r, xs]\n}\nf()",
        "ok:[[1, 2, 3], [1, 2, 3, 9, 9, 9]]",
    );
}

#[test]
fn cell_cycles_held_only_by_loop_temps_are_collected_in_loop() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // Each iteration's discarded return temp is the cycle's last
    // non-cycle holder: the bottom clear drops it, and the armed
    // safepoint (16 creations) sweeps the cycle and its dropbox.
    // Collection must already have bounded the garbage mid-loop,
    // not only at the forced sweep after the run.
    let (mut vm, out) = run(
        "from std.cell import cell\nfrom myapp.tempdrop import make_dropbox\nfunction make_cycle() {\n c = cell(make_dropbox())\n c.set([c])\n return c\n}\nfunction f() {\n for i in range(40) {\n  make_cycle()\n }\n return none\n}\nf()",
    );
    assert_eq!(out, "ok:none");
    let dropped = DROPS.load(Ordering::SeqCst);
    assert!(dropped >= 24, "automatic in-loop collection must bound garbage, dropped={dropped}");
    let live = vm.live_cell_count();
    assert!(live <= 16, "uncollected cycles must stay bounded, live={live}");
    let reclaimed = vm.collect_scoped_cycles();
    assert_eq!(reclaimed, live);
    assert_eq!(DROPS.load(Ordering::SeqCst), 40, "every cycle dropbox drops exactly once");
    assert_eq!(vm.live_cell_count(), 0);
}

#[test]
fn cell_free_loops_pay_zero_collector_cost() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    let (vm, out) = run("xs = []\nfor i in range(1000) { xs.append(i) }\nxs.length()");
    assert_eq!(out, "ok:1000");
    assert_eq!(vm.cell_sweep_count(), 0);
    assert_eq!(vm.nursery_sweep_count(), 0);
    assert_eq!(vm.scoped_collector_nodes_visited(), 0);
}

fn cancel_case(name: &str, helper_body: &str, expected: &str) {
    let src = format!(
        "from std.task import cancel\nfrom std.cell import cell\nholder = cell(none)\nfunction loophelper() {{\n cancel(holder.get())\n seen = []\n {}\n return \"no-cancel\"\n}}\nasync function victim() {{ return loophelper() }}\nasync function main() {{\n v = victim()\n holder.set(v)\n return await v\n}}\nawait main()",
        helper_body
    );
    check(name, &src, expected);
}

#[test]
fn cancellation_delivers_at_while_and_continue_backedges() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // While back-edge (OP_LOOP_JUMP): the gate bool is on (a request
    // was recorded), so delivery happens after the first iteration.
    cancel_case(
        "while_backedge",
        "n = 0\n try { while n < 100 { n = n + 1 } } catch e { return [e.kind, n] }",
        "ok:[\"cancelled\", 1]",
    );
    // Direct continue inside the body (FOR_RANGE_NEXT safepoint
    // meta): delivery before the second item is appended.
    cancel_case(
        "for_continue_backedge",
        "try { for i in range(100) { if i == 0 { continue }\n  seen.append(i) } } catch e { return [e.kind, seen, i] }",
        "ok:[\"cancelled\", [], 0]",
    );
}

#[test]
fn finally_continue_overrides_then_bottom_backedge_delivers() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // Iteration 0 ends via `continue` lexically inside `finally`,
    // which overrides the pending request (no delivery, loop
    // advances). Iteration 1 falls through normally, so the bottom
    // back-edge safepoint delivers there.
    cancel_case(
        "finally_continue_then_bottom",
        "try {\n  for i in range(5) {\n   seen.append(i)\n   try { throw \"x\" } catch e { } finally { if i == 0 { continue } }\n  }\n } catch e { return [e.kind, seen, i] }",
        "ok:[\"cancelled\", [0, 1], 1]",
    );
}

#[test]
fn finally_and_throw_paths_preserve_temp_drop_timing() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // The discarded list drops at its statement boundary inside the
    // try, before break crosses the finally.
    check(
        "break_crossing_finally",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n log = []\n for i in range(5) {\n  try { [make_dropbox(), make_dropbox()]\n   break } finally { n = drop_count()\n   log.append(n) }\n }\n return log\n}\nf()",
        "ok:[2]",
    );
    DROPS.store(0, Ordering::SeqCst);
    // Throw after the discarding statement: catch and finally both
    // observe the already-dropped temps.
    check(
        "throw_catch_finally",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f() {\n log = []\n try { [make_dropbox(), make_dropbox()]\n  throw \"boom\" } catch e { log.append(drop_count()) } finally { log.append(drop_count()) }\n return log\n}\nf()",
        "ok:[2, 2]",
    );
    // A return value held by the try state stays alive through the
    // finally (its temp slot may be reused there, but the value is
    // owned by the pending return): the finally observes zero
    // drops, and the caller still holds the dropbox afterwards.
    DROPS.store(0, Ordering::SeqCst);
    let (vm, out) = run(
        "from myapp.tempdrop import make_dropbox, drop_count\nlog = []\nfunction f() {\n try { return make_dropbox() } finally { log.append(drop_count()) }\n}\nx = f()\n[log, drop_count()]",
    );
    assert_eq!(out, "ok:[[0], 0]");
    drop(vm);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1, "dropbox drops once the caller releases it");
}

#[test]
fn temps_live_across_await_suspension_drop_after_resume() {
    let _guard = serial_lock();
    DROPS.store(0, Ordering::SeqCst);
    // The two dropboxes sit in list-element temps while the third
    // element suspends the task; the frame (with those temps) is
    // saved and restored, and the statement-boundary clear after
    // resumption drops them — not before the await, not never.
    check(
        "await_inside_discarded_list",
        "from std.task import yield_now\nfrom myapp.tempdrop import make_dropbox, drop_count\nasync function f() {\n counts = []\n for i in range(2) {\n  [make_dropbox(), make_dropbox(), await yield_now()]\n  n = drop_count()\n  counts.append(n)\n }\n return counts\n}\nawait f()",
        "ok:[2, 4]",
    );
}

#[test]
fn param_default_temps_drop_at_first_falling_boundary() {
    let _guard = serial_lock();
    // #152 F1: a non-const default (`[db7, db8][1]`) writes the list
    // and its element temps above local_count during the prologue,
    // outside any statement. The bound param keeps db8 alive; db7
    // lives only in those temps. Legacy timing: db7 is still counted
    // live *during* the first body statements and drops at the first
    // falling boundary that emits a clear — not at frame teardown
    // (broken narrowed clear) and not before the body starts. The
    // `0` statement allocates only the base temp slot, below the
    // default list/element temps, so its own narrowed range cannot
    // drop db7 without the pre-body floor; reads around it pin the
    // timing (a following call reads drop_count with only the base
    // slot overwritten, so this cannot be masked).
    DROPS.store(0, Ordering::SeqCst);
    check(
        "default_temps_first_boundary",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f(a = [make_dropbox(7), make_dropbox(8)][1]) {\n n0 = drop_count()\n 0\n n = drop_count()\n return [n0, n, a]\n}\nf()",
        "ok:[0, 1, <dropbox 8>]",
    );
    // If the first body statement emits no clear (direct local
    // assignment, no temp), the floor must persist to the next
    // falling boundary instead of being discarded with that
    // statement: the `0` statement's boundary (own peak below the
    // default peak) is what drops db7, and `u` reads it afterwards.
    DROPS.store(0, Ordering::SeqCst);
    check(
        "default_floor_survives_templess_first_stmt",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f(a = [make_dropbox(7), make_dropbox(8)][1]) {\n s = 1\n 0\n u = drop_count()\n return [u, a]\n}\nf()",
        "ok:[1, <dropbox 8>]",
    );
    // An explicitly bound argument skips the default entirely: no
    // default temps exist, nothing drops, the argument is intact.
    DROPS.store(0, Ordering::SeqCst);
    check(
        "default_skipped_when_bound",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction f(a = [make_dropbox(7), make_dropbox(8)][1]) {\n n = drop_count()\n return [n, a]\n}\nf(make_dropbox(9))",
        "ok:[0, <dropbox 9>]",
    );
    // Same chokepoint for nested functions: an inner function's
    // default temps floor its own first boundary.
    DROPS.store(0, Ordering::SeqCst);
    check(
        "nested_function_default",
        "from myapp.tempdrop import make_dropbox, drop_count\nfunction outer() {\n function inner(a = [make_dropbox(7), make_dropbox(8)][1]) {\n  n0 = drop_count()\n  0\n  n = drop_count()\n  return [n0, n, a]\n }\n return inner()\n}\nouter()",
        "ok:[0, 1, <dropbox 8>]",
    );
    // Const defaults write no temps (OP_DEFAULT_CONST): no floor is
    // recorded and the values bind normally.
    check(
        "const_defaults",
        "function f(a = [1, 2], b = 40 + 2) { return [a, b] }\nf()",
        "ok:[[1, 2], 42]",
    );
}