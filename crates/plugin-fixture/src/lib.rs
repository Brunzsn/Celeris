//! Test fixture plugin used by the dynamic native plugin integration tests
//! (SPEC 10.8). Built as a cdylib producing lvtestplugin.dll /
//! liblvtestplugin.so / liblvtestplugin.dylib.

use levitas_plugin::{
    arity, export_module, AsyncNativeResult, AsyncNativeStart, Callback, Context, Error, HostOp,
    HostOpContext, HostType, NativeResult, Poll, Value,
};
use std::any::Any;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---- sync exports ----------------------------------------------------------

fn add(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let a = args[0].as_int()?;
    let b = args[1].as_int()?;
    Ok(Value::int(a + b))
}

fn greet(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let name = if args.is_empty() {
        "world".to_string()
    } else {
        args[0].as_str()?.to_string()
    };
    Ok(Value::str(&format!("hello, {}", name)))
}

fn echo(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    Ok(args[0].clone())
}

fn sum_list(_ctx: &mut Context, args: &[Value]) -> NativeResult {
    let items = args[0].as_list()?;
    let mut total: i64 = 0;
    for item in items {
        total += item.as_int()?;
    }
    Ok(Value::int(total))
}

fn make_pair(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.map(vec![(Value::str("key"), args[0].clone())])
}

fn call_with_script(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &args[1..])
}

fn fail(_ctx: &mut Context, _args: &[Value]) -> NativeResult {
    Err(Error::new("value", "plugin failure"))
}

fn panic_export(_ctx: &mut Context, _args: &[Value]) -> NativeResult {
    panic!("fixture plugin panic");
}

fn version(_ctx: &mut Context) -> NativeResult {
    Ok(Value::str("1.2.3"))
}

// ---- async exports ---------------------------------------------------------

struct ThreadValueOp {
    value: i64,
    started: bool,
    done: Arc<AtomicBool>,
}

impl ThreadValueOp {
    fn new(value: i64) -> Self {
        ThreadValueOp { value, started: false, done: Arc::new(AtomicBool::new(false)) }
    }
}

impl HostOp for ThreadValueOp {
    fn poll(&mut self, context: &HostOpContext) -> Poll<NativeResult> {
        if !self.started {
            self.started = true;
            let done = self.done.clone();
            let waker = context.waker();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(2));
                done.store(true, Ordering::SeqCst);
                waker.wake();
            });
        }
        if self.done.load(Ordering::SeqCst) {
            Poll::Ready(Ok(Value::int(self.value)))
        } else {
            Poll::Pending
        }
    }
}

fn async_double(_ctx: &mut Context, args: &[Value]) -> AsyncNativeResult {
    let n = args[0].as_int()?;
    Ok(AsyncNativeStart::ready(Value::int(n * 2)))
}

fn async_later(_ctx: &mut Context, args: &[Value]) -> AsyncNativeResult {
    let n = args[0].as_int()?;
    Ok(AsyncNativeStart::Pending(Box::new(ThreadValueOp::new(n + 1))))
}

// ---- host values: local counter with methods, property, async method ------

struct Counter {
    value: RefCell<i64>,
}

fn counter_type() -> HostType<Counter> {
    HostType::new("counter")
        .display(counter_display)
        .read_only_method("get", arity::exact(0), counter_get)
        .mutating_method("add", arity::exact(1), counter_add)
        .property("value", counter_property)
        .async_method("later", arity::exact(0), counter_later)
}

fn counter_display(c: &Counter) -> String {
    format!("counter({})", *c.value.borrow())
}

fn counter_get(_ctx: &mut Context, c: &Counter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}

fn counter_add(_ctx: &mut Context, c: &Counter, args: &[Value]) -> NativeResult {
    let delta = args[0].as_int()?;
    let mut value = c.value.borrow_mut();
    *value += delta;
    Ok(Value::int(*value))
}

fn counter_property(_ctx: &mut Context, c: &Counter) -> NativeResult {
    Ok(Value::int(*c.value.borrow()))
}

fn counter_later(_ctx: &mut Context, c: &Counter, _args: &[Value]) -> AsyncNativeResult {
    let next = *c.value.borrow() + 1;
    Ok(AsyncNativeStart::Pending(Box::new(ThreadValueOp::new(next))))
}

fn new_counter(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let start = if args.is_empty() { 0 } else { args[0].as_int()? };
    ctx.wrap_host(Counter { value: RefCell::new(start) })
}

// ---- host values: iterator + close -----------------------------------------

struct Seq {
    items: Vec<i64>,
    pos: RefCell<usize>,
    closed: RefCell<bool>,
}

fn seq_type() -> HostType<Seq> {
    HostType::new("seq").iterator(seq_step).close(seq_close)
}

fn seq_step(s: &Seq) -> Result<Option<Value>, Error> {
    if *s.closed.borrow() {
        return Err(Error::host("seq is closed"));
    }
    let mut pos = s.pos.borrow_mut();
    if *pos >= s.items.len() {
        Ok(None)
    } else {
        let value = s.items[*pos];
        *pos += 1;
        Ok(Some(Value::int(value)))
    }
}

fn seq_close(s: &Seq) -> Result<(), Error> {
    *s.closed.borrow_mut() = true;
    Ok(())
}

fn make_seq(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let items = args[0].as_list()?;
    let mut numbers = Vec::with_capacity(items.len());
    for item in items {
        numbers.push(item.as_int()?);
    }
    ctx.wrap_host(Seq { items: numbers, pos: RefCell::new(0), closed: RefCell::new(false) })
}

// ---- host values: shared across isolates -----------------------------------

struct SharedCounter {
    value: Mutex<i64>,
}

fn shared_counter_type() -> HostType<SharedCounter> {
    HostType::new("shared_counter")
        .shared()
        .display(shared_display)
        .read_only_method("get", arity::exact(0), shared_get)
        .mutating_method("add", arity::exact(1), shared_add)
}

fn shared_display(c: &SharedCounter) -> String {
    format!("shared_counter({})", *c.value.lock().unwrap_or_else(|e| e.into_inner()))
}

fn shared_get(_ctx: &mut Context, c: &SharedCounter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*c.value.lock().unwrap_or_else(|e| e.into_inner())))
}

fn shared_add(_ctx: &mut Context, c: &SharedCounter, args: &[Value]) -> NativeResult {
    let delta = args[0].as_int()?;
    let mut value = c.value.lock().unwrap_or_else(|e| e.into_inner());
    *value += delta;
    Ok(Value::int(*value))
}

fn make_shared_counter(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let start = if args.is_empty() { 0 } else { args[0].as_int()? };
    ctx.wrap_host(SharedCounter { value: Mutex::new(start) })
}

// ---- host values: transfer policy ------------------------------------------

struct Tag {
    text: String,
}

fn tag_type() -> HostType<Tag> {
    HostType::new("tag")
        .display(tag_display)
        .read_only_method("text", arity::exact(0), tag_text)
        .transfer(tag_transfer, tag_restore)
}

fn tag_display(t: &Tag) -> String {
    format!("tag({})", t.text)
}

fn tag_text(_ctx: &mut Context, t: &Tag, _args: &[Value]) -> NativeResult {
    Ok(Value::str(&t.text))
}

fn tag_transfer(t: &Tag) -> Result<Arc<dyn Any + Send + Sync>, Error> {
    Ok(Arc::new(t.text.clone()))
}

fn tag_restore(payload: &dyn Any) -> Result<Tag, Error> {
    let text = payload
        .downcast_ref::<String>()
        .ok_or_else(|| Error::host("tag transfer payload has unexpected type"))?;
    Ok(Tag { text: text.clone() })
}

fn make_tag(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.wrap_host(Tag { text: args[0].as_str()?.to_string() })
}

// ---- host values: callbacks stored in state --------------------------------

struct CallbackHolder {
    callback: RefCell<Option<Callback>>,
}

fn callback_holder_type() -> HostType<CallbackHolder> {
    HostType::new("callback_holder").read_only_method("invoke", arity::exact(1), holder_invoke)
}

fn holder_invoke(ctx: &mut Context, holder: &CallbackHolder, args: &[Value]) -> NativeResult {
    let callback = holder
        .callback
        .borrow()
        .clone()
        .ok_or_else(|| Error::host("callback holder has no callback"))?;
    ctx.invoke(&callback, &[args[0].clone()])
}

fn make_callback_holder(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let callback = ctx.callback(&args[0])?;
    ctx.wrap_host(CallbackHolder { callback: RefCell::new(Some(callback)) })
}

// ---- host values: value equality + hash via map keys -----------------------

struct Point {
    x: i64,
    y: i64,
}

fn point_type() -> HostType<Point> {
    HostType::new("point")
        .display(point_display)
        .value_equality(point_eq, point_hash)
        .read_only_method("x", arity::exact(0), point_x)
}

fn point_display(p: &Point) -> String {
    format!("({}, {})", p.x, p.y)
}

fn point_eq(a: &Point, b: &Point) -> bool {
    a.x == b.x && a.y == b.y
}

fn point_hash(p: &Point) -> u64 {
    let mut h = p.x as u64;
    h = h.wrapping_mul(31).wrapping_add(p.y as u64);
    h
}

fn point_x(_ctx: &mut Context, p: &Point, _args: &[Value]) -> NativeResult {
    Ok(Value::int(p.x))
}

fn make_point(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let x = args[0].as_int()?;
    let y = args[1].as_int()?;
    ctx.wrap_host(Point { x, y })
}

// ---- cells -----------------------------------------------------------------

fn make_cell(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.cell(args[0].clone())
}

fn cell_add(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let current = ctx.cell_get(&args[0])?.as_int()?;
    let delta = args[1].as_int()?;
    let next = current + delta;
    ctx.cell_set(&args[0], Value::int(next))?;
    Ok(Value::int(next))
}


// ---- extra HostContext bridge wrappers ------------------------------------

fn yield_now(ctx: &mut Context, _args: &[Value]) -> NativeResult {
    ctx.task_yield_now()
}

fn spawn_worker(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let task = ctx.call(&args[0], &args[1..])?;
    ctx.task_spawn(&task)
}

fn cancel_task(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.task_cancel(&args[0])
}

fn make_channel(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let capacity = if args.is_empty() { 0 } else { args[0].as_int()? as usize };
    ctx.channel_new(capacity)
}

fn make_scope(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.task_scope(&args[0], &args[1..], false)
}

fn make_shield(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.task_scope(&args[0], &args[1..], true)
}

fn make_isolate(ctx: &mut Context, args: &[Value]) -> NativeResult {
    ctx.isolate_spawn(&args[0], &args[1..])
}

fn read_input(ctx: &mut Context, _args: &[Value]) -> NativeResult {
    Ok(Value::str(&ctx.read_line()?))
}

fn host_ref_counter(ctx: &mut Context, args: &[Value]) -> NativeResult {
    let counter = ctx.host_ref::<Counter>(&args[0])?;
    Ok(Value::int(*counter.value.borrow()))
}

export_module! {
    name = "lvtestplugin",
    functions = {
        "add" => arity::exact(2) => add,
        "greet" => arity::range(0, Some(1)) => greet,
        "echo" => arity::exact(1) => echo,
        "sum_list" => arity::exact(1) => sum_list,
        "make_pair" => arity::exact(1) => make_pair,
        "call_with_script" => arity::range(1, None) => call_with_script,
        "fail" => arity::any() => fail,
        "panic_export" => arity::any() => panic_export,
        "new_counter" => arity::range(0, Some(1)) => new_counter,
        "make_seq" => arity::exact(1) => make_seq,
        "make_shared_counter" => arity::range(0, Some(1)) => make_shared_counter,
        "make_tag" => arity::exact(1) => make_tag,
        "make_callback_holder" => arity::exact(1) => make_callback_holder,
        "make_point" => arity::exact(2) => make_point,
        "make_cell" => arity::exact(1) => make_cell,
        "cell_add" => arity::exact(2) => cell_add,
        "yield_now" => arity::any() => yield_now,
        "spawn_worker" => arity::range(1, None) => spawn_worker,
        "cancel_task" => arity::exact(1) => cancel_task,
        "make_channel" => arity::range(0, Some(1)) => make_channel,
        "make_scope" => arity::range(1, None) => make_scope,
        "make_shield" => arity::range(1, None) => make_shield,
        "make_isolate" => arity::range(1, None) => make_isolate,
        "read_input" => arity::any() => read_input,
        "host_ref_counter" => arity::exact(1) => host_ref_counter,
    },
    async_functions = {
        "async_double" => arity::exact(1) => async_double,
        "async_later" => arity::exact(1) => async_later,
    },
    constants = {
        "VERSION" => version,
    },
    host_types = [
        counter_type,
        seq_type,
        shared_counter_type,
        tag_type,
        callback_holder_type,
        point_type,
    ],
}
