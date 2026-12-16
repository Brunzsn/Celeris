#![forbid(unsafe_code)]

use levitas_core::host::{Arity, HostContext, HostError, NativeModule, NativeResult};
use levitas_core::value::{Number, Value};

/// Construct a new std.channel channel: channel([capacity]) -> channel
/// (SPEC 10.7). Omitted or 0 capacity is a rendezvous channel; a
/// positive integer is a bounded FIFO buffer; there are no unbounded
/// channels. Construction errors are exact (SPEC 11.4).
///
/// The engine creates and registers the shared handle through
/// HostContext::channel_new (its first external reference counts
/// toward the channel graph); this descriptor only validates.
fn channel_ctor(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let capacity = match args.first() {
        None => 0usize,
        Some(Value::Number(Number::Int(n))) => {
            if *n < 0 {
                return Err(HostError::value("channel() capacity must not be negative"));
            }
            *n as usize
        }
        Some(Value::Number(n)) => match n.to_i64() {
            Some(v) if v >= 0 => v as usize,
            Some(_) => return Err(HostError::value("channel() capacity must not be negative")),
            None => return Err(HostError::type_error("channel() capacity must be an integer")),
        },
        Some(other) => {
            return Err(HostError::type_error(format!(
                "channel() capacity must be a number, got {}",
                other.type_name()
            )));
        }
    };
    ctx.channel_new(capacity)
}

/// The bundled std.channel native module (SPEC 10.5/10.7). Registration
/// via NativeModule is lazy: nothing is materialized until first import,
/// like the other bundled modules in bundled_modules().
pub fn std_channel_module() -> NativeModule {
    NativeModule::new("std.channel").function("channel", Arity::Range(0, Some(1)), channel_ctor)
}
