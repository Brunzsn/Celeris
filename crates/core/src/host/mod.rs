//! Rust host API: host values, native functions/modules, checked
//! conversions, and the HostContext bridge into the engine (SPEC 10.6).
//!
//! Native code depends only on this module and on Value. Reentrancy
//! rule: never hold a RefCell borrow guard of host state across a call
//! into the engine (call/invoke); copy out what is needed, release
//! the borrow, call, then re-borrow.
//!
//! Async host operations (SPEC 10.6 "Call contract", 6.7, 10.7): an
//! async native callable's producer runs on the calling isolate's
//! thread when its lazy task starts. It validates/converts its
//! arguments to owned host data, then either returns an immediately
//! ready result or a pending owned `HostOp`. The runtime polls the
//! operation on the isolate thread; the operation's waker
//! (`HostWaker`) is `Send + Sync` and may be triggered from any
//! thread to append the owning task to the ready queue. A `HostOp`
//! must not call back into the engine from `poll`/`cancel` (its
//! context is engine-neutral and carries no `HostContext`), must
//! not hold `RefCell`/`Mutex` guards across a `Pending` return,
//! and must not retain strong `Value` handles after the producer
//! returns `Pending`. Cancellation is delivered (when unmasked and
//! unshielded) by the runtime calling `cancel`, dropping the
//! operation, and resuming the task with the `"cancelled"` error.
//! The executor suspension bridge polls operations on the isolate thread
//! and `std.time.sleep` is backed by `LazyTimerDriver` below.


use crate::value::{Number, Value};
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;


mod async_op;
mod context;
mod conversions;
mod descriptors;
mod error;
mod native;
mod stdio;
mod timer;

pub use async_op::*;
pub use context::*;
pub use conversions::*;
pub use descriptors::*;
pub use error::*;
pub use native::*;
pub use stdio::*;
pub use timer::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arity_describe_and_check() {
        assert_eq!(Arity::Exact(2).describe(), "2");
        assert_eq!(Arity::Range(0, Some(1)).describe(), "0 or 1");
        assert_eq!(Arity::Range(1, Some(3)).describe(), "1 or 2 or 3");
        assert_eq!(Arity::Range(1, None).describe(), "at least 1");
        assert!(Arity::Exact(1).allows(1) && !Arity::Exact(1).allows(0));
        assert!(Arity::Range(1, None).allows(99));
        assert!(Arity::Any.allows(0));
        let e = Arity::Exact(2).check("add", 1).unwrap_err();
        assert_eq!(e.kind(), "arity");
        assert_eq!(e.message(), "add() expects 2 argument(s), got 1");
        let e2 = Arity::Range(1, None).check("f", 0).unwrap_err();
        assert_eq!(e2.message(), "f() expects at least 1 argument(s), got 0");
        assert!(Arity::Range(3, Some(1)).validate().is_err());
    }

    #[test]
    fn conversions_are_checked() {
        assert_eq!(Value::int(-5).as_i64().unwrap(), -5);
        let e = Value::float(1.0).as_i64().unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "expected integer, got number");
        assert_eq!(Value::str("x").as_i64().unwrap_err().message(), "expected integer, got string");
        assert_eq!(Value::int(3).as_f64().unwrap(), 3.0);
        assert_eq!(Value::float(2.5).as_f64().unwrap(), 2.5);
        assert!(Value::Bool(true).as_bool().unwrap());
        assert_eq!(Value::str("hi").as_str().unwrap(), "hi");
        assert_eq!(Value::bytes(vec![1, 2]).as_bytes_vec().unwrap(), vec![1, 2]);
        assert_eq!(Value::str("a").as_bytes().unwrap_err().kind(), "type");
        assert_eq!(Value::list(vec![Value::int(1)]).as_list().unwrap().len(), 1);
        assert_eq!(Value::int(1).as_list().unwrap_err().message(), "expected list, got number");
        let he = HostError::from_error_value(&Value::error("io", "disk")).unwrap();
        assert_eq!(he.kind(), "io");
        assert_eq!(he.message(), "disk");
        assert_eq!(he.to_value(), Value::error("io", "disk"));
        assert!(HostError::from_error_value(&Value::int(1)).is_none());
    }

    #[test]
    fn checked_map_rejects_nan_and_identifies_numeric_keys() {
        let e = Value::checked_map(vec![(Value::float(f64::NAN), Value::int(1))]).unwrap_err();
        assert_eq!(e.message(), "cannot use NaN as a map key");
        let e2 = Value::checked_map(vec![(Value::list(vec![Value::float(f64::NAN)]), Value::int(1))]).unwrap_err();
        assert_eq!(e2.message(), "cannot use NaN as a map key");
        let m = Value::checked_map(vec![
            (Value::int(1), Value::str("a")),
            (Value::float(1.0), Value::str("b")),
        ]).unwrap();
        assert_eq!(m.repr(), "{1: \"b\"}");
    }

    #[test]
    fn poll_and_ready_op_unit() {
        assert!(Poll::<i32>::Pending.is_pending());
        assert_eq!(Poll::Ready(1).ready(), Some(1));
        let ctx = HostOpContext::new(HostWaker::noop());
        let mut op = ReadyHostOp::ready(Value::int(3));
        assert_eq!(op.poll(&ctx), Poll::Ready(Ok(Value::int(3))));
        let w1 = HostWaker::noop();
        let w2 = w1.clone();
        assert!(w1.same_handler(&w2));
        let w3 = HostWaker::noop();
        assert!(!w3.same_handler(&w1));
    }

    #[test]
    fn task_channel_cancelled_kinds_and_constructors() {
        assert_eq!(KIND_TASK, "task");
        assert_eq!(KIND_CHANNEL, "channel");
        assert_eq!(KIND_CANCELLED, "cancelled");
        let e = HostError::task("task has already started");
        assert_eq!(e.kind(), "task");
        assert_eq!(e.message(), "task has already started");
        assert_eq!(e.to_value(), Value::error("task", "task has already started"));
        let e = HostError::channel("send on closed channel");
        assert_eq!(e.kind(), "channel");
        assert_eq!(e.message(), "send on closed channel");
        let e = HostError::cancelled("task cancelled");
        assert_eq!(e.kind(), "cancelled");
        assert_eq!(e.message(), "task cancelled");
        let e = HostError::task_cancelled();
        assert_eq!(e.kind(), "cancelled");
        assert_eq!(e.message(), "task cancelled");
        assert_eq!(HostError::value("x").kind(), "value");
        assert_eq!(HostError::type_error("x").kind(), "type");
    }

    struct MinimalCtx;

    impl HostContext for MinimalCtx {
        fn call(&mut self, _callee: &Value, _args: &[Value]) -> NativeResult {
            Err(HostError::host("unused"))
        }
        fn callback(&mut self, _callee: &Value) -> Callback {
            let scope = Rc::new(RefCell::new(HashMap::new()));
            Callback::scope_owned(Rc::downgrade(&scope), 0, 0)
        }
        fn invoke(&mut self, _callback: &Callback, _args: &[Value]) -> NativeResult {
            Err(HostError::host("unused"))
        }
        fn interpreter_id(&self) -> u64 {
            1
        }
    }

    #[test]
    fn default_check_cancelled_is_ok() {
        // Contexts without a task engine keep the trait default
        // (SPEC 10.6): no pending request is deliverable.
        let mut ctx = MinimalCtx;
        assert!(ctx.check_cancelled().is_ok());
        assert!(ctx.task_cancel(&Value::task(1)).is_err());
        assert!(ctx.task_scope(&Value::None, &[], false).is_err());
    }

    struct ManyState {
        value: i64,
    }
    fn many_sync(_ctx: &mut dyn HostContext, s: &ManyState, _args: &[Value]) -> NativeResult {
        Ok(Value::int(s.value))
    }
    fn many_async(
        _ctx: &mut dyn HostContext,
        s: &ManyState,
        _args: &[Value],
    ) -> Result<AsyncNativeStart, HostError> {
        Ok(AsyncNativeStart::ready(Value::int(s.value + 1)))
    }
    fn many_prop(_ctx: &mut dyn HostContext, s: &ManyState) -> NativeResult {
        Ok(Value::int(s.value))
    }
    fn many_close(_s: &ManyState) -> Result<(), HostError> {
        Ok(())
    }

    #[test]
    fn host_descriptor_indexed_lookup_scales_and_preserves_order_and_errors() {
        // Acceptance (#67): lookup cost must be independent of the
        // total method/property count. Deterministic structural
        // proof: every name maps directly to its vector position in
        // the index built at build() time, including the last of 512
        // methods / 256 properties, so dispatch never scans by count.
        const SYNC: usize = 256;
        const ASYNC: usize = 256;
        const PROPS: usize = 256;
        let mut builder = HostType::<ManyState>::new("many");
        for i in 0..SYNC {
            builder = builder.read_only_method(format!("m{i:04}"), Arity::exact(0), many_sync);
        }
        for i in 0..ASYNC {
            builder = builder.async_method(format!("a{i:04}"), Arity::exact(0), many_async);
        }
        for i in 0..PROPS {
            builder = builder.property(format!("p{i:04}"), many_prop);
        }
        let desc = builder.close(many_close).build().expect("descriptor");

        assert_eq!(desc.method_index.len(), SYNC + ASYNC);
        assert_eq!(desc.property_index.len(), PROPS);
        for i in 0..SYNC {
            let name = format!("m{i:04}");
            assert_eq!(desc.method_index.get(&name), Some(&i), "{name}");
            assert_eq!(desc.methods[i].name, name);
        }
        for i in 0..ASYNC {
            let name = format!("a{i:04}");
            assert_eq!(desc.method_index.get(&name), Some(&(SYNC + i)), "{name}");
            assert_eq!(desc.methods[SYNC + i].name, name);
        }
        let last_async = format!("a{:04}", ASYNC - 1);
        assert_eq!(desc.method_index.get(&last_async), Some(&(SYNC + ASYNC - 1)));
        for i in 0..PROPS {
            let name = format!("p{i:04}");
            assert_eq!(desc.property_index.get(&name), Some(&i), "{name}");
        }
        // Cloning a descriptor shares the index instead of rebuilding it.
        let cloned = desc.clone();
        assert!(Arc::ptr_eq(&desc.method_index, &cloned.method_index));
        assert!(Arc::ptr_eq(&desc.property_index, &cloned.property_index));

        // Introspection order is the declaration order (vectors kept).
        let expected_methods: Vec<String> = (0..SYNC)
            .map(|i| format!("m{i:04}"))
            .chain((0..ASYNC).map(|i| format!("a{i:04}")))
            .collect();
        assert_eq!(desc.method_names(), expected_methods);
        let expected_async: Vec<String> = (0..ASYNC).map(|i| format!("a{i:04}")).collect();
        assert_eq!(desc.async_method_names(), expected_async);

        // Classification through the index, first and last entries.
        assert_eq!(desc.method_kind("m0000"), Some(MethodKind::ReadOnly));
        assert_eq!(desc.method_kind(&last_async), Some(MethodKind::Async));
        assert_eq!(desc.method_kind("nope"), None);
        assert!(desc.is_async_method(&last_async));
        assert!(!desc.is_async_method("m0000"));
        assert!(!desc.is_async_method("nope"));
        let info = desc.method(&last_async).expect("last async info");
        assert_eq!(info.name, last_async);
        assert_eq!(info.arity, Arity::exact(0));
        assert_eq!(info.kind, MethodKind::Async);
        assert!(desc.method("nope").is_none());

        let value = desc.wrap(ManyState { value: 7 }).expect("wrap");
        let host = match &value {
            Value::Host(h) => h.clone(),
            other => panic!("expected host, got {}", other.type_name()),
        };
        let mut ctx = MinimalCtx;

        // Hot dispatch uses references: first and last sync methods.
        assert_eq!(host.call_method(&mut ctx, "m0000", &[]).expect("first"), Value::int(7));
        let last_sync = format!("m{:04}", SYNC - 1);
        assert_eq!(host.call_method(&mut ctx, &last_sync, &[]).expect("last sync"), Value::int(7));
        assert!(host.has_property("p0000"));
        assert!(host.has_property(&format!("p{:04}", PROPS - 1)));
        assert!(!host.has_property("nope"));
        assert_eq!(host.property(&mut ctx, &format!("p{:04}", PROPS - 1)).expect("last prop"), Value::int(7));

        // Exact errors on the indexed paths.
        let e = host.call_method(&mut ctx, "nope", &[]).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "host has no method 'nope'");
        let e = host.call_method(&mut ctx, &last_sync, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        assert_eq!(e.message(), format!("{last_sync}() expects 0 argument(s), got 1"));
        let e = host.property(&mut ctx, "nope").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "host has no attribute 'nope' (methods must be called)");

        // Async paths: one indexed lookup per entry point.
        let e = host.call_method(&mut ctx, &last_async, &[]).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert!(e.message().contains("cannot be called synchronously"), "{}", e.message());
        assert!(host.check_async_method_call(&last_async, 0).is_ok());
        assert_eq!(host.check_async_method_call_if_async(&last_async, 0), Ok(true));
        assert_eq!(host.check_async_method_call_if_async("m0000", 0), Ok(false));
        assert_eq!(host.check_async_method_call_if_async("nope", 99), Ok(false));
        let e = host.check_async_method_call_if_async(&last_async, 1).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.check_async_method_call("m0000", 0).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert!(e.message().contains("is not async"), "{}", e.message());
        match host.start_async_method(&mut ctx, &last_async, &[]).expect("start last async") {
            AsyncNativeStart::Ready(r) => assert_eq!(r.expect("ready value"), Value::int(8)),
            _ => panic!("expected ready async start"),
        }
        let e = host.start_async_method(&mut ctx, "m0000", &[]).unwrap_err();
        assert!(e.message().contains("is not async"), "{}", e.message());

        // Validation order after close: arity before closed (sync and
        // async), closed before property/missing-attribute, and the
        // single-lookup async classifier leaves sync dispatch to
        // call_method (Ok(false), no closed error of its own).
        assert_eq!(host.call_method(&mut ctx, "close", &[]).expect("close"), Value::None);
        let e = host.call_method(&mut ctx, &last_sync, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.call_method(&mut ctx, &last_sync, &[]).unwrap_err();
        assert_eq!(e.kind(), "host");
        assert_eq!(e.message(), "host value of type 'many' is closed");
        let e = host.start_async_method(&mut ctx, &last_async, &[Value::int(1)]).unwrap_err();
        assert_eq!(e.kind(), "arity");
        let e = host.start_async_method(&mut ctx, &last_async, &[]).unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
        let e = host.property(&mut ctx, "nope").unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
        assert_eq!(host.check_async_method_call_if_async("m0000", 0), Ok(false));
        let e = host.check_async_method_call_if_async(&last_async, 0).unwrap_err();
        assert_eq!(e.message(), "host value of type 'many' is closed");
    }
}
