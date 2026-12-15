#![forbid(unsafe_code)]

//! `std.time` (SPEC 10.5): wall-clock `unix`/`unix_ms`, async
//! `sleep(ms)` backed by a host timer operation, cancellation of a
//! pending sleep, argument validation, and the lazy timer driver
//! (no thread until a sleep is actually scheduled, SPEC 13.3).

use levitas_core::host::{HostAsyncDriver, LazyTimerDriver};
use levitas_core::Value;
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect("parse")
}

fn with_driver() -> (Interpreter, Arc<LazyTimerDriver>) {
    let driver = Arc::new(LazyTimerDriver::new());
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.set_host_async_driver(Some(driver.clone() as Arc<dyn HostAsyncDriver>));
    (interp, driver)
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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_secs() as i64
}

#[test]
fn unix_and_unix_ms_are_wall_clock_integers() {
    let (mut interp, _driver) = with_driver();
    let before = now_unix();
    let v = eval_repr(
        &mut interp,
        r#"
import std.time
[time.unix(), time.unix_ms(), type(time.unix()), type(time.unix_ms())]
"#,
    );
    let after = now_unix();
    // Parse the rendered list loosely: check types and rough values.
    assert!(v.contains("\"number\""), "{v}");
    // unix() result appears verbatim in the repr as a bare integer.
    let in_range = (before..=after).any(|s| v.contains(&format!(", {s},")) || v.contains(&format!("[{s},")) || v.contains(&format!(", {s}]")));
    assert!(in_range, "unix value in [{before}, {after}]: {v}");
    assert!(v.contains("number"), "{v}");
}

#[test]
fn sleep_waits_and_thread_starts_lazily() {
    let (mut interp, driver) = with_driver();
    // Synchronous script: no thread, no scheduled wakeups.
    eval(&mut interp, "1 + 1");
    assert!(!driver.thread_started(), "no timer thread for sync scripts");
    assert_eq!(driver.pending_wakes(), 0);

    let start = Instant::now();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
await sleep(30)
"done"
"#,
    );
    let elapsed = start.elapsed();
    assert_eq!(v, "\"done\"");
    assert!(elapsed >= Duration::from_millis(20), "sleep returned early: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "sleep overshot: {elapsed:?}");
    assert!(driver.thread_started(), "timer thread started on first sleep");
    assert_eq!(driver.pending_wakes(), 0, "wakeup consumed after firing");
}

#[test]
fn sleep_zero_completes_without_a_timer_thread() {
    let (mut interp, driver) = with_driver();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
[await sleep(0), await sleep(0.0)]
"#,
    );
    assert_eq!(v, "[none, none]");
    assert!(!driver.thread_started(), "zero sleep needs no thread");
}

#[test]
fn concurrent_sleeps_complete_in_deadline_order() {
    let (mut interp, driver) = with_driver();
    let start = Instant::now();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
from std.task import spawn
log = []
async function nap(label, ms) {
    await sleep(ms)
    log.append(label)
    return label
}
long = nap("long", 120)
short = nap("short", 10)
spawn(long)
spawn(short)
await long
await short
log
"#,
    );
    let elapsed = start.elapsed();
    assert_eq!(v, "[\"short\", \"long\"]");
    assert!(elapsed >= Duration::from_millis(90), "long sleep cut short: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(driver.pending_wakes(), 0);
}

#[test]
fn cancelling_a_pending_sleep_cancels_the_timer() {
    let (mut interp, driver) = with_driver();
    let start = Instant::now();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
from std.task import spawn, cancel, yield_now
t = sleep(3000)
spawn(t)
await yield_now()
await yield_now()
cancel(t)
msgs = []
try { await t } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    let elapsed = start.elapsed();
    assert_eq!(v, "[\"cancelled|task cancelled\"]");
    assert!(elapsed < Duration::from_secs(2), "sleep was not cancelled promptly: {elapsed:?}");
    assert_eq!(driver.pending_wakes(), 0, "timer wakeup unregistered on cancellation");
}

#[test]
fn sleep_argument_validation_and_arity_messages() {
    let (mut interp, _driver) = with_driver();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
msgs = []
try { sleep() } catch e { msgs.append(e.kind + "|" + e.message) }
try { sleep(1, 2) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep("x") } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(true) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(0 - 1) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(0 - 0.5) } catch e { msgs.append(e.kind + "|" + e.message) }
inf = 1e308 * 10.0
try { await sleep(inf) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(inf - inf) } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(
        v,
        "[\"arity|sleep() expects 1 argument(s), got 0\", \"arity|sleep() expects 1 argument(s), got 2\", \"type|sleep() argument must be a number, got string\", \"type|sleep() argument must be a number, got bool\", \"value|sleep() argument must not be negative\", \"value|sleep() argument must not be negative\", \"value|sleep() argument must be finite\", \"value|sleep() argument must be finite\"]"
    );
}

#[test]
fn oversized_sleep_is_a_catchable_error_not_a_panic() {
    let (mut interp, _driver) = with_driver();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
msgs = []
try { await sleep(9223372036854775807) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(1e22) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(1e30) } catch e { msgs.append(e.kind + "|" + e.message) }
try { await sleep(1e308) } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(
        v,
        "[\"value|sleep() argument is too large\", \"value|sleep() argument is too large\", \"value|sleep() argument is too large\", \"value|sleep() argument is too large\"]"
    );
}

#[test]
fn sleep_zero_and_fractional_boundaries_complete() {
    let (mut interp, _driver) = with_driver();
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
[await sleep(0), await sleep(0.0), await sleep(-0.0), await sleep(0.5), await sleep(1)]
"#,
    );
    assert_eq!(v, "[none, none, none, none, none]");
}
#[test]
fn sleep_without_a_driver_fails_with_a_clear_host_error() {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    let v = eval_repr(
        &mut interp,
        r#"
from std.time import sleep
msgs = []
try { await sleep(1) } catch e { msgs.append(e.kind + "|" + e.message) }
msgs
"#,
    );
    assert_eq!(v, "[\"host|no host async driver configured for this interpreter\"]");
}

#[test]
fn std_time_type_display_and_frozen_namespace() {
    let (mut interp, _driver) = with_driver();
    let v = eval_repr(
        &mut interp,
        r#"
import std.time
msgs = []
try { time.sleep = 1 } catch e { msgs.append(e.kind) }
[type(time.sleep), string(time.sleep), type(time.unix), type(time.unix_ms), msgs]
"#,
    );
    assert!(
        v.starts_with("[\"function\", \"<native std.time.sleep>\", \"function\", \"function\", ["),
        "{v}"
    );
    assert!(!v.ends_with("[]]"), "namespace assignment must be rejected: {v}");
}