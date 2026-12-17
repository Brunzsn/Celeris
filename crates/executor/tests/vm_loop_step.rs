#![forbid(unsafe_code)]

//! #143 regression tests for the raw loop-step state: FOR_RANGE_NEXT and
//! FOR_NEXT keep plain-integer counters and a prepare-cached iterator
//! kind in the frame instead of round-tripping Value::Number registers.
//! Every semantic the old encode/decode round-trip had must survive:
//! negative/empty/extreme ranges, count caps, nested and sequential
//! re-preparation, break/continue/finally/throw/return, snapshot
//! iteration under mutation, async suspension/resumption inside loops,
//! the loop back-edge cancellation safepoint, host iterators, and
//! collector roots for a suspended loop snapshot.

use levitas_core::host::{HostContext, HostDescriptor, HostError, HostType, NativeModule, NativeResult};
use levitas_core::{Arity, Value};
use levitas_executor::Interpreter;
use levitas_syntax::{lexer, parser};
use std::cell::Cell;
use std::rc::Rc;

fn parse(src: &str) -> Vec<levitas_syntax::ast::Stmt> {
    let toks = lexer::lex(src).expect("lex");
    parser::parse(toks).expect("parse")
}

fn run_vm(src: &str) -> String {
    let stmts = parse(src);
    let fmt = |res: Result<Option<Value>, levitas_core::RuntimeError>| match res {
        Ok(Some(v)) => format!("ok:{}", v.repr()),
        Ok(None) => "ok:none".to_string(),
        Err(e) => format!("err:{}:{}:{}", e.kind(), e.msg(), e.line()),
    };
    let mut vm = Interpreter::new();
    vm.register_bundled_modules().expect("bundled modules");
    fmt(vm.run_repl(&stmts))
}

fn check(name: &str, src: &str, expected: &str) {
    let actual = run_vm(src);
    assert_eq!(actual, expected, "case {name}:\nsource:\n{src}");
}

#[test]
fn range_loop_raw_state_semantics() {
    // Negative steps, including a step that does not divide the span.
    check(
        "range_negative_step_uneven",
        "r=[]\nfor i in range(10,-10,-3) { r.append(i) }\nr",
        "ok:[10, 7, 4, 1, -2, -5, -8]",
    );
    check(
        "range_negative_step_exact",
        "r=[]\nfor i in range(5,0,-2) { r.append(i) }\nr",
        "ok:[5, 3, 1]",
    );
    check(
        "range_positive_step_uneven",
        "r=[]\nfor i in range(0,10,3) { r.append(i) }\nr",
        "ok:[0, 3, 6, 9]",
    );
    check(
        "range_oversized_step_single",
        "r=[]\nfor i in range(0,100,1000) { r.append(i) }\nr",
        "ok:[0]",
    );
    // Zero/empty ranges in both directions retain the prior binding.
    check(
        "range_empty_positive_retains",
        "i=9\nr=[]\nfor i in range(3,1) { r.append(i) }\n[r,i]",
        "ok:[[], 9]",
    );
    check(
        "range_empty_equal_bounds_retains",
        "i=9\nr=[]\nfor i in range(3,3) { r.append(i) }\nfor i in range(3,3,-1) { r.append(i) }\n[r,i]",
        "ok:[[], 9]",
    );
    check(
        "range_empty_negative_stop_retains",
        "i=-4\nr=[]\nfor i in range(-3) { r.append(i) }\n[r,i]",
        "ok:[[], -4]",
    );
    // After a non-empty loop the variable retains its last value.
    check(
        "range_last_value_retained_global",
        "i=99\ns=0\nfor i in range(4) { s += i }\n[s,i]",
        "ok:[6, 3]",
    );
    check(
        "range_last_value_retained_local",
        "function f(){ i=99\ns=0\nfor i in range(5,0,-2) { s += i }\nreturn [s,i] }\nf()",
        "ok:[9, 1]",
    );
    // Assigning the loop variable in the body never perturbs the
    // sequence: the working counter is not the variable's storage.
    check(
        "range_body_assignment_does_not_perturb",
        "r=[]\nfor i in range(4) { r.append(i)\n i = 99 }\n[r,i]",
        "ok:[[0, 1, 2, 3], 99]",
    );
    check(
        "range_body_assignment_does_not_perturb_local",
        "function f(){ r=[]\nfor i in range(3) { r.append(i)\n i = i + 100 }\nreturn [r,i] }\nf()",
        "ok:[[0, 1, 2], 102]",
    );
    // Extremes: mx is i64::MAX built without overflowing an
    // intermediate; the final advance must not wrap into a phantom
    // extra iteration and the first advances must not overflow.
    check(
        "range_near_i64_max",
        "mx = 4611686018427387903 * 2 + 1\nr=[]\nfor i in range(mx - 2, mx) { r.append(i) }\nr == [mx - 2, mx - 1]",
        "ok:true",
    );
    check(
        "range_near_i64_min",
        "mx = 4611686018427387903 * 2 + 1\nr=[]\nfor i in range(-mx, -mx + 2) { r.append(i) }\nr == [-mx, -mx + 1]",
        "ok:true",
    );
    check(
        "range_single_at_i64_max",
        "mx = 4611686018427387903 * 2 + 1\nr=[]\nfor i in range(mx - 1, mx) { r.append(i) }\nr == [mx - 1]",
        "ok:true",
    );
    // The prepare-time count cap is unchanged.
    check(
        "range_count_cap_error",
        "function f(){ try { for i in range(10000001) { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"value\", \"range() is too large\"]",
    );
    check(
        "range_zero_step_error",
        "function f(){ try { for i in range(3,2,0) { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"value\", \"range() step must not be zero\"]",
    );
}

#[test]
fn nested_and_sequential_loops_reprepare_state() {
    // The inner loop re-prepares (same register base, same state slot)
    // on every outer iteration, and a different-kind loop then reuses
    // that base: each prepare must fully replace the prior state.
    check(
        "nested_inner_reprepare_each_outer",
        "r=[]\nfor a in range(3) {\n for b in range(3) { r.append([a,b]) }\n for x in [\"p\", \"q\"] { r.append(x) }\n}\nr",
        "ok:[[0, 0], [0, 1], [0, 2], \"p\", \"q\", [1, 0], [1, 1], [1, 2], \"p\", \"q\", [2, 0], [2, 1], [2, 2], \"p\", \"q\"]",
    );
    // Inner break/continue do not disturb the outer counter, and an
    // outer continue after the inner loop still advances the outer.
    check(
        "nested_inner_break_continue_outer_intact",
        "r=[]\nfor a in range(3) {\n for b in range(5) {\n  if b == 2 { continue }\n  if b == 4 { break }\n  r.append(a * 10 + b)\n }\n if a == 1 { continue }\n r.append(90 + a)\n}\nr",
        "ok:[0, 1, 3, 90, 10, 11, 13, 20, 21, 23, 92]",
    );
    // Deeply nested mixed kinds: range inside list inside range.
    check(
        "nested_mixed_kinds",
        "r=[]\nfor a in range(2) {\n for xs in [[1, 2], [3]] {\n  for x in xs { r.append(a * 100 + x) }\n }\n}\nr",
        "ok:[1, 2, 3, 101, 102, 103]",
    );
    // Sequential loops of every kind back to back.
    check(
        "sequential_all_kinds",
        "r=[]\nmk={\"a\": 1}\nfor i in range(2) { r.append(i) }\nfor x in [7, 8] { r.append(x) }\nfor k in mk { r.append(k) }\nfor v in b\"xy\" { r.append(v) }\nfor ch in \"z\" { r.append(ch) }\nr",
        "ok:[0, 1, 7, 8, \"a\", 120, 121, \"z\"]",
    );
    // Pattern-binding (non-direct) loops use the result register path.
    check(
        "loop_pattern_binding",
        "r=[]\nfor [a, b] in [[1, 2], [3, 4]] { r.append(a + b) }\n[r, a, b]",
        "ok:[[3, 7], 3, 4]",
    );
}

#[test]
fn iteration_snapshots_and_mutation_all_kinds() {
    // List: appends and pops during iteration are invisible to the
    // snapshot; the source ends mutated.
    check(
        "list_snapshot_append_pop",
        "xs=[1,2,3]\nr=[]\nfor x in xs { r.append(x)\n xs.append(9)\n xs.pop() }\n[r,xs]",
        "ok:[[1, 2, 3], [1, 2, 3]]",
    );
    check(
        "list_snapshot_reassign_var",
        "xs=[1,2,3]\nr=[]\nfor x in xs { r.append(x)\n xs=[9] }\n[r,xs]",
        "ok:[[1, 2, 3], [9]]",
    );
    // Map: inserting keys and even rebinding the variable during
    // iteration keeps the snapshot keys and order.
    check(
        "map_snapshot_insert_and_rebind",
        "m={\"a\":1, \"b\":2}\nr=[]\nfor k in m { r.append(k)\n m[\"z\"]=26\n m={\"q\":0} }\n[r,m]",
        "ok:[[\"a\", \"b\"], {\"q\": 0}]",
    );
    // Bytes: append and rebind during iteration.
    check(
        "bytes_snapshot_mutation",
        "b=b\"ab\"\nr=[]\nfor v in b { r.append(v)\n b.append(65)\n b=b\"zz\" }\n[r,b]",
        "ok:[[97, 98], b\"zz\"]",
    );
    // String: rebinding during iteration keeps stepping the original
    // by Unicode scalar (multi-byte chars advance the byte index).
    check(
        "string_snapshot_unicode_scalars",
        "s=\"aé😀b\"\nr=[]\nfor ch in s { r.append(ch)\n s=\"z\" }\n[r == [\"a\", \"é\", \"😀\", \"b\"], s]",
        "ok:[true, \"z\"]",
    );
    check(
        "string_unicode_iteration",
        "r=[]\nfor ch in \"é😀\" { r.append(ch) }\nr == [\"é\", \"😀\"]",
        "ok:true",
    );
    // Empty containers of every kind retain the prior binding.
    check(
        "empty_containers_retain_bindings",
        "a=9\nb=9\nc=9\nd=9\nem={}\nfor v in [] { a=0 }\nfor v in em { b=0 }\nfor v in \"\" { c=0 }\nfor v in b\"\" { d=0 }\n[a,b,c,d]",
        "ok:[9, 9, 9, 9]",
    );
    // Non-iterable values keep the prepare-time type error.
    check(
        "non_iterable_type_error",
        "function f(){ try { for x in 5 { } } catch e { return [e.kind, e.message] } }\nf()",
        "ok:[\"type\", \"cannot iterate over number\"]",
    );
}

#[test]
fn loop_control_finally_throw_return() {
    // finally runs on continue/break paths inside the loop body, and
    // the raw counter still advances exactly once per iteration.
    check(
        "finally_with_break_continue",
        "function f() {\n log=[]\n for i in range(5) {\n  try {\n   if i == 1 { continue }\n   if i == 3 { break }\n   log.append(i)\n  } finally { log.append(i * 10) }\n }\n return log\n}\nf()",
        "ok:[0, 0, 10, 2, 20, 30]",
    );
    // A throw caught inside the body does not lose the loop position:
    // the next iteration is the following value.
    check(
        "catch_inside_body_continues_iteration",
        "r=[]\nfor i in range(5) {\n try {\n  if i == 2 { throw \"boom\" }\n  r.append(i)\n } catch e { r.append(90 + i) }\n}\nr",
        "ok:[0, 1, 92, 3, 4]",
    );
    // Return from inside a loop runs the enclosing finally once and
    // exits the function (no further iteration).
    check(
        "return_inside_loop_with_finally",
        "log=[]\nfunction f() {\n try {\n  for i in range(10) {\n   if i == 2 { return i }\n   log.append(i)\n  }\n } finally { log.append(99) }\n return -1\n}\nr=f()\n[r, log]",
        "ok:[2, [0, 1, 99]]",
    );
    // An error escaping the loop propagates after finally, and the
    // loop variable retains the value of the failing iteration.
    check(
        "error_escaping_loop_finally",
        "log=[]\nfunction f() {\n try {\n  for x in [7, 8, 9] {\n   if x == 8 { throw \"bad\" }\n   log.append(x)\n  }\n } catch e { return [x, e.kind] } finally { log.append(55) }\n return [-1, \"none\"]\n}\nr=f()\n[r, log]",
        "ok:[[8, \"user\"], [7, 55]]",
    );
}

#[test]
fn async_suspension_inside_loops_resumes_state() {
    // Suspension (await yield_now) inside range, list, and string
    // loops: frames leave and re-enter the VM stack between steps,
    // and the prepared state must resume at the exact next item.
    check(
        "async_loops_yield_each_iteration",
        "from std.task import yield_now\nasync function main() {\n r=[]\n for i in range(4) { await yield_now()\n  r.append(i) }\n for x in [\"a\", \"b\"] { await yield_now()\n  r.append(x) }\n for ch in \"xy\" { await yield_now()\n  r.append(ch) }\n return r\n}\nawait main()",
        "ok:[0, 1, 2, 3, \"a\", \"b\", \"x\", \"y\"]",
    );
    // Mutating the source after resuming from suspension still does
    // not leak into the snapshot being stepped.
    check(
        "async_loop_mutation_after_resume",
        "from std.task import yield_now\nasync function main() {\n xs=[1,2,3]\n r=[]\n for x in xs { await yield_now()\n  r.append(x)\n  xs.append(9)\n  xs[0]=0 }\n return [r,xs]\n}\nawait main()",
        "ok:[[1, 2, 3], [0, 2, 3, 9, 9, 9]]",
    );
    // Nested loops with suspension in the inner loop: the inner
    // re-prepare and the outer counter both survive suspension.
    check(
        "async_nested_loops",
        "from std.task import yield_now\nasync function main() {\n r=[]\n for a in range(3) {\n  for b in range(2) { await yield_now()\n   r.append(a * 10 + b) }\n }\n return r\n}\nawait main()",
        "ok:[0, 1, 10, 11, 20, 21]",
    );
    // Awaiting a completed task inside a loop body.
    check(
        "async_await_completed_task_in_loop",
        "from std.task import yield_now\nasync function two() { return 2 }\nasync function main() {\n t = two()\n s=0\n for i in range(3) { s += await t + i }\n return s\n}\nawait main()",
        "ok:9",
    );
}

#[test]
fn loop_backedge_safepoint_still_delivers_at_for_next() {
    // A pending cancellation recorded before the loop is delivered at
    // the first bottom-of-loop FOR_RANGE_NEXT (after one body run),
    // exactly as the old blended clear+safepoint+step did.
    check(
        "range_backedge_safepoint",
        "from std.task import cancel\nfrom std.cell import cell\nholder = cell(none)\nfunction loophelper() {\n cancel(holder.get())\n seen=[]\n try { for i in range(100) { seen.append(i) } } catch e { return [e.kind, seen, i] }\n return \"no-cancel\"\n}\nasync function victim() { return loophelper() }\nasync function main() {\n v = victim()\n holder.set(v)\n return await v\n}\nawait main()",
        "ok:[\"cancelled\", [0], 0]",
    );
    check(
        "list_backedge_safepoint",
        "from std.task import cancel\nfrom std.cell import cell\nholder = cell(none)\nfunction loophelper() {\n cancel(holder.get())\n seen=[]\n try { for x in [10, 20, 30] { seen.append(x) } } catch e { return [e.kind, seen, x] }\n return \"no-cancel\"\n}\nasync function victim() { return loophelper() }\nasync function main() {\n v = victim()\n holder.set(v)\n return await v\n}\nawait main()",
        "ok:[\"cancelled\", [10], 10]",
    );
}

// ---- host iterator (kind cached at prepare) -------------------------------

struct LoopSeq {
    items: Vec<Value>,
    pos: Cell<usize>,
    steps: Cell<i64>,
    fail_at: Option<usize>,
}

fn loopseq_step(s: &LoopSeq) -> Result<Option<Value>, HostError> {
    s.steps.set(s.steps.get() + 1);
    let pos = s.pos.get();
    if s.fail_at == Some(pos) {
        return Err(HostError::io("loopseq failed at step"));
    }
    if pos >= s.items.len() {
        return Ok(None);
    }
    s.pos.set(pos + 1);
    Ok(Some(s.items[pos].clone()))
}

fn loopseq_steps(_ctx: &mut dyn HostContext, s: &LoopSeq, _args: &[Value]) -> NativeResult {
    Ok(Value::int(s.steps.get()))
}

fn loopseq_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LoopSeq>::new("loopseq")
        .read_only_method("steps", Arity::Exact(0), loopseq_steps)
        .iterator(loopseq_step)
        .build()
}

fn loopseq_value(items: Vec<Value>, fail_at: Option<usize>) -> NativeResult {
    loopseq_descriptor()?.wrap(LoopSeq {
        items,
        pos: Cell::new(0),
        steps: Cell::new(0),
        fail_at,
    })
}

fn make_loopseq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    loopseq_value(args[0].as_list()?, None)
}

fn make_fail_loopseq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    loopseq_value(args[0].as_list()?, Some(1))
}

fn loopseq_module() -> NativeModule {
    NativeModule::new("myapp.loopseq")
        .function("make_seq", Arity::Exact(1), make_loopseq_fn)
        .function("make_fail_seq", Arity::Exact(1), make_fail_loopseq_fn)
}

fn host_interp() -> Interpreter {
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    interp.register_native_module(loopseq_module()).expect("register loopseq module");
    interp
}

fn host_run(interp: &mut Interpreter, src: &str) -> Value {
    let stmts = parse(src);
    interp
        .run_repl(&stmts)
        .expect("script should run")
        .expect("expected trailing value")
}

#[test]
fn host_iterator_kind_cached_at_prepare() {
    // Full pass: one step per item plus the final exhaustion step.
    let mut interp = host_interp();
    let v = host_run(
        &mut interp,
        r#"
from myapp.loopseq import make_seq
it = make_seq([10, 20, 30])
seen = []
for x in it { seen = seen + [x] }
[seen, it.steps()]
"#,
    );
    assert_eq!(v.repr(), "[[10, 20, 30], 4]");

    // Lazy: break does not prefetch the next item.
    let mut interp = host_interp();
    let v = host_run(
        &mut interp,
        r#"
from myapp.loopseq import make_seq
it = make_seq([10, 20, 30, 40])
seen = []
for x in it { seen = seen + [x]
if x == 20 { break } }
[seen, it.steps()]
"#,
    );
    assert_eq!(v.repr(), "[[10, 20], 2]");

    // Advancing the same host iterator from inside the body consumes
    // the shared position (the cached kind must not snapshot it).
    let mut interp = host_interp();
    let v = host_run(
        &mut interp,
        r#"
from myapp.loopseq import make_seq
it = make_seq([1, 2, 3, 4])
seen = []
for x in it { seen = seen + [x]
pair = it.next()
if pair[0] { seen = seen + pair } }
[seen, it.steps()]
"#,
    );
    assert_eq!(v.repr(), "[[1, true, 2, 3, true, 4], 5]");

    // A step error propagates catchably, runs finally, and stops.
    let mut interp = host_interp();
    let v = host_run(
        &mut interp,
        r#"
from myapp.loopseq import make_fail_seq
seen = []
fin = false
try { for x in make_fail_seq([1, 2, 3]) { seen = seen + [x] } } catch e { seen = seen + [e.kind, e.message] } finally { fin = true }
[seen, fin]
"#,
    );
    assert_eq!(v.repr(), "[[1, \"io\", \"loopseq failed at step\"], true]");
}

#[test]
fn suspended_loop_snapshot_remains_a_collector_root() {
    // The iterated list exists ONLY as the loop snapshot in the
    // suspended task's frame: the loop variable is rebound to none
    // before suspending and the factory frame has returned. While
    // the task is suspended at the channel receive inside the loop,
    // nursery sweeps driven by the main task must leave the cyclic
    // cells in that snapshot alone (frame registers are collector
    // roots, scanned for suspended task frames exactly as for live
    // ones); after the loop finishes and the frame is recycled the
    // cycle is collectable garbage. All of this runs in one batch
    // because a REPL batch ending with a suspended spawned task is
    // a scheduler deadlock by design.
    let mut interp = Interpreter::new();
    interp.register_bundled_modules().expect("bundled modules");
    let nursery_before = interp.nursery_sweep_count();
    let v = host_run(
        &mut interp,
        r#"
from std.cell import cell
from std.task import spawn, yield_now
from std.channel import channel
log = []
gate = channel(1)
function make_pair() {
  a = cell(none)
  b = cell(none)
  xs = [a, b]
  a.set(xs)
  b.set(xs)
  return xs
}
async function body() {
  for x in make_pair() {
    x = none
    await gate.receive()
    log.append("resumed")
  }
  return log
}
async function main() {
  t = spawn(body())
  await yield_now()
  await yield_now()
  cells = []
  for i in range(300) { cells.append(cell(i)) }
  log.append("swept")
  await gate.send(1)
  await gate.send(2)
  r = await t
  return [r, cells.length()]
}
await main()
"#,
    );
    assert_eq!(v.repr(), "[[\"swept\", \"resumed\", \"resumed\"], 300]");
    assert!(
        interp.nursery_sweep_count() > nursery_before,
        "nursery sweeps ran while the body task was suspended at receive"
    );
    assert_eq!(
        interp.live_cell_count(),
        2,
        "cyclic snapshot cells survive (leaked) until a sweep after the loop finished"
    );
    assert_eq!(interp.collect_cell_cycles(), 2);
    assert_eq!(interp.live_cell_count(), 0);
}
