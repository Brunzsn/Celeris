#![forbid(unsafe_code)]

//! Minimal native module and host values used by the host-interop benches.

use levitas_core::host::{
    Arity, HostContext, HostError, HostType, NativeModule, NativeResult,
};
use levitas_core::Value;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

fn add_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    Ok(Value::int(args[0].as_i64()? + args[1].as_i64()?))
}

fn apply_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    ctx.call(&args[0], &[args[1].clone()])
}

fn fail_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Err(HostError::host("host boom"))
}

struct Counter {
    value: RefCell<i64>,
}

fn counter_display(counter: &Counter) -> String {
    format!("<counter {}>", *counter.value.borrow())
}

fn counter_get(_ctx: &mut dyn HostContext, counter: &Counter, _args: &[Value]) -> NativeResult {
    Ok(Value::int(*counter.value.borrow()))
}

fn counter_add(_ctx: &mut dyn HostContext, counter: &Counter, args: &[Value]) -> NativeResult {
    let n = args[0].as_i64()?;
    let mut value = counter.value.borrow_mut();
    *value += n;
    Ok(Value::int(*value))
}

fn counter_inc(_ctx: &mut dyn HostContext, counter: &Counter, _args: &[Value]) -> NativeResult {
    let mut value = counter.value.borrow_mut();
    *value += 1;
    Ok(Value::int(*value))
}

fn counter_value(_ctx: &mut dyn HostContext, counter: &Counter) -> NativeResult {
    Ok(Value::int(*counter.value.borrow()))
}

fn counter_descriptor() -> Result<Rc<levitas_core::HostDescriptor>, HostError> {
    HostType::<Counter>::new("counter")
        .display(counter_display)
        .read_only_method("get", Arity::exact(0), counter_get)
        .mutating_method("add", Arity::exact(1), counter_add)
        .mutating_method("inc", Arity::exact(0), counter_inc)
        .property("value", counter_value)
        .build()
}

fn make_counter_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    counter_descriptor()?.wrap(Counter {
        value: RefCell::new(args[0].as_i64()?),
    })
}

struct Seq {
    cur: Cell<i64>,
    end: i64,
}

fn seq_step(seq: &Seq) -> Result<Option<Value>, HostError> {
    let cur = seq.cur.get();
    if cur < seq.end {
        seq.cur.set(cur + 1);
        Ok(Some(Value::int(cur)))
    } else {
        Ok(None)
    }
}

fn make_seq_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let desc = HostType::<Seq>::new("seq").iterator(seq_step).build()?;
    desc.wrap(Seq {
        cur: Cell::new(0),
        end: args[0].as_i64()?,
    })
}

/// Native module 'bench.host' used by the host-interop benchmark scripts.
pub fn bench_host_module() -> NativeModule {
    NativeModule::new("bench.host")
        .function("add", Arity::exact(2), add_fn)
        .function("apply", Arity::exact(2), apply_fn)
        .function("fail", Arity::exact(0), fail_fn)
        .function("counter", Arity::exact(1), make_counter_fn)
        .function("seq", Arity::exact(1), make_seq_fn)
}
