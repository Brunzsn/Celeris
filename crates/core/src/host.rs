//! Rust host API: host values, native functions/modules, checked
//! conversions, and the HostContext bridge into the engine (SPEC 10.6).
//!
//! Native code depends only on this module and on Value. Reentrancy
//! rule: never hold a RefCell borrow guard of host state across a call
//! into the engine (call/invoke); copy out what is needed, release
//! the borrow, call, then re-borrow.

use crate::value::{Number, Value};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

/// Stable Levitas error kinds used by the host API (SPEC 6.2).
pub const KIND_HOST: &str = "host";
pub const KIND_IO: &str = "io";
pub const KIND_TYPE: &str = "type";
pub const KIND_VALUE: &str = "value";
pub const KIND_ARITY: &str = "arity";
pub const KIND_PARSE: &str = "parse";
pub const KIND_TASK: &str = "task";
pub const KIND_CHANNEL: &str = "channel";
pub const KIND_CANCELLED: &str = "cancelled";

/// An error crossing the native boundary. Returning it from a native
/// callable raises a catchable script error value with the same kind
/// and message, so an error produced by a script callee (via
/// HostContext::call) re-raises as an equal error value when returned
/// unchanged (SPEC 10.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    kind: String,
    message: String,
}

impl HostError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        HostError { kind: kind.into(), message: message.into() }
    }
    pub fn host(message: impl Into<String>) -> Self { Self::new(KIND_HOST, message) }
    pub fn io(message: impl Into<String>) -> Self { Self::new(KIND_IO, message) }
    pub fn type_error(message: impl Into<String>) -> Self { Self::new(KIND_TYPE, message) }
    pub fn value(message: impl Into<String>) -> Self { Self::new(KIND_VALUE, message) }
    pub fn arity(message: impl Into<String>) -> Self { Self::new(KIND_ARITY, message) }
    pub fn parse(message: impl Into<String>) -> Self { Self::new(KIND_PARSE, message) }
    pub fn task(message: impl Into<String>) -> Self { Self::new(KIND_TASK, message) }
    pub fn channel(message: impl Into<String>) -> Self { Self::new(KIND_CHANNEL, message) }
    pub fn cancelled(message: impl Into<String>) -> Self { Self::new(KIND_CANCELLED, message) }
    /// The cooperative-cancellation error (SPEC 6.7/10.6): kind
    /// `"cancelled"`, message `task cancelled`.
    pub fn task_cancelled() -> Self { Self::cancelled("task cancelled") }

    pub fn kind(&self) -> &str { &self.kind }
    pub fn message(&self) -> &str { &self.message }
    pub fn to_value(&self) -> Value { Value::error(self.kind.clone(), self.message.clone()) }

    pub fn from_error_value(value: &Value) -> Option<HostError> {
        match value {
            Value::Error(payload) => Some(HostError::new(payload.kind.clone(), payload.message.clone())),
            _ => None,
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}
impl std::error::Error for HostError {}

impl From<crate::error::RuntimeError> for HostError {
    fn from(e: crate::error::RuntimeError) -> Self {
        HostError::new(e.kind, e.msg)
    }
}

pub type NativeResult = Result<Value, HostError>;

/// Declared argument count of a native callable (SPEC 7.1/8/10.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arity {
    Exact(usize),
    Range(usize, Option<usize>),
    Any,
}

impl Arity {
    pub fn exact(n: usize) -> Arity { Arity::Exact(n) }
    pub fn allows(&self, n: usize) -> bool {
        match *self {
            Arity::Exact(k) => n == k,
            Arity::Range(min, Some(max)) => n >= min && n <= max,
            Arity::Range(min, None) => n >= min,
            Arity::Any => true,
        }
    }
    pub fn describe(&self) -> String {
        match *self {
            Arity::Exact(n) => n.to_string(),
            Arity::Range(min, Some(max)) => (min..=max).map(|n| n.to_string()).collect::<Vec<_>>().join(" or "),
            Arity::Range(min, None) => format!("at least {}", min),
            Arity::Any => "any number of".to_string(),
        }
    }
    pub fn validate(&self) -> Result<(), HostError> {
        if let Arity::Range(min, Some(max)) = *self {
            if max < min {
                return Err(HostError::host(format!("invalid arity range: minimum {} is greater than maximum {}", min, max)));
            }
        }
        Ok(())
    }
    pub fn check(&self, name: &str, got: usize) -> Result<(), HostError> {
        if self.allows(got) {
            Ok(())
        } else {
            Err(HostError::arity(format!("{}() expects {} argument(s), got {}", name, self.describe(), got)))
        }
    }
}

pub type NativeFn = fn(&mut dyn HostContext, &[Value]) -> NativeResult;
pub type NativeInitFn = fn(&mut dyn HostContext) -> Result<Vec<NativeExport>, HostError>;

/// The only window from native code back into the engine (SPEC 10.6).
pub trait HostContext {
    fn call(&mut self, callee: &Value, args: &[Value]) -> NativeResult;
    fn callback(&mut self, callee: &Value) -> Callback;
    fn invoke(&mut self, callback: &Callback, args: &[Value]) -> NativeResult;
    /// Let the engine track a newly created std.cell handle in its live-cell
    /// registry so the scoped Cell-rooted cycle collector (SPEC 10.5) can
    /// reclaim unreachable cycles through it. The engine overrides this;
    /// the default is a no-op for contexts without a collector.
    fn register_cell(&mut self, _cell: &Value) {}
    /// Start an unstarted task as an owned child of the currently
    /// executing task (SPEC 6.7 `std.task.spawn`): the engine attaches
    /// it and appends it to the isolate FIFO ready queue, returning the
    /// same handle. The default errors so minimal HostContext
    /// implementations keep working; the engine overrides this.
    fn task_spawn(&mut self, _task: &Value) -> NativeResult {
        Err(HostError::host("std.task.spawn is not available in this host context"))
    }
    /// Create the unstarted lazy task behind `std.task.yield_now()`
    /// (SPEC 6.7): awaiting it requeues the awaiting task at the ready
    /// tail. The default errors; the engine overrides this.
    fn task_yield_now(&mut self) -> NativeResult {
        Err(HostError::host("std.task.yield_now is not available in this host context"))
    }
    /// Report whether cooperative cancellation is currently deliverable
    /// to the executing task (SPEC 6.7/10.6 `check_cancelled`): `Ok(())`
    /// when no request is pending or the task is shielded, and
    /// `Err(HostError)` (kind `"cancelled"`, message `task cancelled`)
    /// when an unmasked request is pending. Long-running synchronous
    /// native functions call this at safe points and return the error.
    /// The default is `Ok(())` for contexts without cancellation; the
    /// engine overrides this with the current task's sticky state.
    fn check_cancelled(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    /// Record a sticky cooperative cancellation request on a task and
    /// all its owned descendants (SPEC 6.7 `std.task.cancel`): the
    /// engine records the request through `vm_cancel_task_tree`,
    /// returning `none`; a direct request on an unstarted task
    /// completes it cancelled without running it. The default errors
    /// so minimal HostContext implementations keep working; the
    /// engine overrides this.
    fn task_cancel(&mut self, _task: &Value) -> NativeResult {
        Err(HostError::host("std.task.cancel is not available in this host context"))
    }
    /// Create an unstarted structured-scope task bound to `callable`
    /// and positional `args` (SPEC 6.7 `std.task.scope`/`std.task.shield`):
    /// `shielded` is true for `shield`, false for `scope`. The engine
    /// overrides this; the default errors.
    fn task_scope(&mut self, _callable: &Value, _args: &[Value], _shielded: bool) -> NativeResult {
        Err(HostError::host("std.task.scope is not available in this host context"))
    }
    fn interpreter_id(&self) -> u64;
    /// Write text to the interpreter's configured standard output
    /// (SPEC 10.6 embedding standard I/O). The default discards output so
    /// minimal HostContext implementations keep working; the engine
    /// overrides this with the configured handles.
    fn write_stdout(&mut self, _text: &str) -> Result<(), HostError> { Ok(()) }
    /// Flush the interpreter's configured standard output. Default: no-op.
    fn flush_stdout(&mut self) -> Result<(), HostError> { Ok(()) }
    /// Read one line (including any trailing newline) from the
    /// interpreter's configured standard input into 'buf', returning the
    /// number of bytes read (0 at EOF). Default: immediate EOF.
    fn read_line(&mut self, _buf: &mut String) -> Result<usize, HostError> { Ok(0) }
}

/// Configurable standard I/O for a script run (SPEC 10.6): the handles
/// behind the 'print' and 'input' builtins and standard-library I/O.
/// The CLI uses the process handles; embedders may supply in-memory
/// buffers or callbacks instead.
pub trait ScriptStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error>;
    fn write(&mut self, text: &str) -> Result<(), std::io::Error>;
    fn flush(&mut self) -> Result<(), std::io::Error>;
}

/// 'ScriptStdio' backed by the process stdin/stdout (the CLI default).
pub struct ProcessStdio {
    stdin: std::io::Stdin,
    stdout: std::io::Stdout,
}

impl ProcessStdio {
    pub fn new() -> Self {
        ProcessStdio { stdin: std::io::stdin(), stdout: std::io::stdout() }
    }
}

impl Default for ProcessStdio {
    fn default() -> Self { Self::new() }
}

impl ScriptStdio for ProcessStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error> {
        self.stdin.read_line(buf)
    }
    fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stdout.write_all(text.as_bytes())
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stdout.flush()
    }
}

/// 'ScriptStdio' over caller-supplied reader/writer handles. The reader
/// is buffered once for the lifetime of this object, so successive
/// 'read_line' calls never lose buffered input.
pub struct BoxedStdio {
    input: std::io::BufReader<Box<dyn std::io::Read>>,
    output: Box<dyn std::io::Write>,
}

impl BoxedStdio {
    pub fn new(input: Box<dyn std::io::Read>, output: Box<dyn std::io::Write>) -> Self {
        BoxedStdio { input: std::io::BufReader::new(input), output }
    }

    /// 'ScriptStdio' over the process stdin/stdout.
    pub fn process() -> Self {
        BoxedStdio::new(Box::new(std::io::stdin()), Box::new(std::io::stdout()))
    }
}

impl ScriptStdio for BoxedStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error> {
        use std::io::BufRead;
        self.input.read_line(buf)
    }
    fn write(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.output.write_all(text.as_bytes())
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.output.flush()
    }
}

pub type CallbackScope = RefCell<HashMap<u64, Value>>;

#[derive(Debug, Clone)]
pub struct Callback {
    scope: Weak<CallbackScope>,
    interpreter_id: u64,
    id: u64,
}

impl Callback {
    #[doc(hidden)]
    pub fn scope_owned(scope: Weak<CallbackScope>, interpreter_id: u64, id: u64) -> Callback {
        Callback { scope, interpreter_id, id }
    }
    pub fn interpreter_id(&self) -> u64 { self.interpreter_id }
    pub fn resolve(&self) -> Result<Value, HostError> {
        let scope = self.scope.upgrade().ok_or_else(|| HostError::host("callback scope is no longer alive"))?;
        let map = scope.borrow();
        map.get(&self.id).cloned().ok_or_else(|| HostError::host("callback scope is no longer alive"))
    }
}

fn expected_err(expected: &str, value: &Value) -> HostError {
    HostError::type_error(format!("expected {}, got {}", expected, value.type_name()))
}

impl Value {
    pub fn as_i64(&self) -> Result<i64, HostError> {
        match self {
            Value::Number(Number::Int(i)) => Ok(*i),
            other => Err(expected_err("integer", other)),
        }
    }
    pub fn as_f64(&self) -> Result<f64, HostError> {
        match self {
            Value::Number(n) => Ok(n.as_f64()),
            other => Err(expected_err("number", other)),
        }
    }
    pub fn as_bool(&self) -> Result<bool, HostError> {
        match self {
            Value::Bool(b) => Ok(*b),
            other => Err(expected_err("bool", other)),
        }
    }
    pub fn as_str(&self) -> Result<&str, HostError> {
        match self {
            Value::Str(s) => Ok(s.as_str()),
            other => Err(expected_err("string", other)),
        }
    }
    pub fn as_string(&self) -> Result<String, HostError> { Ok(self.as_str()?.to_string()) }
    pub fn as_bytes(&self) -> Result<&[u8], HostError> {
        match self {
            Value::Bytes(data) => Ok(data.as_slice()),
            other => Err(expected_err("bytes", other)),
        }
    }
    pub fn as_bytes_vec(&self) -> Result<Vec<u8>, HostError> { Ok(self.as_bytes()?.to_vec()) }
    pub fn as_list_slice(&self) -> Result<&[Value], HostError> {
        match self {
            Value::List(items) => Ok(items.as_slice()),
            other => Err(expected_err("list", other)),
        }
    }
    pub fn as_list(&self) -> Result<Vec<Value>, HostError> { Ok(self.as_list_slice()?.to_vec()) }
    pub fn as_map_slice(&self) -> Result<&[(Value, Value)], HostError> {
        match self {
            Value::Map(pairs) => Ok(pairs.as_slice()),
            other => Err(expected_err("map", other)),
        }
    }
    pub fn as_map(&self) -> Result<Vec<(Value, Value)>, HostError> { Ok(self.as_map_slice()?.to_vec()) }
    pub fn checked_map(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> {
        Value::map(pairs)
    }
}

pub fn to_i64(value: &Value) -> Result<i64, HostError> { value.as_i64() }
pub fn to_f64(value: &Value) -> Result<f64, HostError> { value.as_f64() }
pub fn to_bool(value: &Value) -> Result<bool, HostError> { value.as_bool() }
pub fn to_string(value: &Value) -> Result<String, HostError> { value.as_string() }
pub fn to_bytes(value: &Value) -> Result<Vec<u8>, HostError> { value.as_bytes_vec() }
pub fn to_list(value: &Value) -> Result<Vec<Value>, HostError> { value.as_list() }
pub fn to_map(value: &Value) -> Result<Vec<(Value, Value)>, HostError> { value.as_map() }
pub fn map_value(pairs: Vec<(Value, Value)>) -> Result<Value, HostError> { Value::checked_map(pairs) }

const KEYWORDS: &[&str] = &[
    "function", "if", "else", "while", "for", "in", "return", "break", "continue",
    "true", "false", "none", "and", "or", "not", "record", "try", "catch",
    "finally", "throw", "enum", "match", "elif", "import", "from", "as",
];

pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn is_valid_export_name(name: &str) -> bool {
    is_valid_identifier(name) && !KEYWORDS.contains(&name)
}

fn is_valid_dotted_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_valid_export_name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    ReadOnly,
    Mutating,
}

pub type HostMethodFn<T> = fn(&mut dyn HostContext, &T, &[Value]) -> NativeResult;
pub type HostPropertyFn<T> = fn(&mut dyn HostContext, &T) -> NativeResult;
pub type HostDisplayFn<T> = fn(&T) -> String;
pub type HostEqFn<T> = fn(&T, &T) -> bool;
pub type HostHashFn<T> = fn(&T) -> u64;
pub type HostStepFn<T> = fn(&T) -> Result<Option<Value>, HostError>;
pub type HostCloseFn<T> = fn(&T) -> Result<(), HostError>;

type ErasedMethodFn = Rc<dyn Fn(&mut dyn HostContext, &dyn Any, &[Value]) -> NativeResult>;
type ErasedPropertyFn = Rc<dyn Fn(&mut dyn HostContext, &dyn Any) -> NativeResult>;
type ErasedDisplayFn = Rc<dyn Fn(&dyn Any) -> String>;
type ErasedEqFn = Rc<dyn Fn(&dyn Any, &dyn Any) -> bool>;
type ErasedHashFn = Rc<dyn Fn(&dyn Any) -> u64>;
type ErasedStepFn = Rc<dyn Fn(&dyn Any) -> Result<Option<Value>, HostError>>;
type ErasedCloseFn = Rc<dyn Fn(&dyn Any) -> Result<(), HostError>>;

#[derive(Clone)]
struct ErasedMethod {
    name: String,
    arity: Arity,
    kind: MethodKind,
    func: ErasedMethodFn,
}

#[derive(Clone)]
struct ErasedProperty {
    name: String,
    func: ErasedPropertyFn,
}

#[derive(Debug, Clone)]
pub struct HostMethodInfo {
    pub name: String,
    pub arity: Arity,
    pub kind: MethodKind,
}

pub struct HostDescriptor {
    name: String,
    type_id: TypeId,
    display: Option<ErasedDisplayFn>,
    methods: Vec<ErasedMethod>,
    properties: Vec<ErasedProperty>,
    eq: Option<ErasedEqFn>,
    hash: Option<ErasedHashFn>,
    step: Option<ErasedStepFn>,
    close: Option<ErasedCloseFn>,
}

impl std::fmt::Debug for HostDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostDescriptor")
            .field("name", &self.name)
            .field("methods", &self.methods.iter().map(|m| m.name.as_str()).collect::<Vec<_>>())
            .field("is_iterator", &self.step.is_some())
            .field("has_close", &self.close.is_some())
            .finish()
    }
}

impl HostDescriptor {
    pub fn name(&self) -> &str { &self.name }
    pub fn is_iterator(&self) -> bool { self.step.is_some() }
    pub fn has_close(&self) -> bool { self.close.is_some() }
    pub fn has_value_equality(&self) -> bool { self.eq.is_some() }
    pub fn method(&self, name: &str) -> Option<HostMethodInfo> {
        self.methods.iter().find(|m| m.name == name).map(|m| HostMethodInfo {
            name: m.name.clone(),
            arity: m.arity,
            kind: m.kind,
        })
    }
    pub fn method_names(&self) -> Vec<String> {
        self.methods.iter().map(|m| m.name.clone()).collect()
    }
    pub fn wrap<T: 'static>(self: &Rc<Self>, value: T) -> Result<Value, HostError> {
        if TypeId::of::<T>() != self.type_id {
            return Err(HostError::host(format!(
                "host type descriptor '{}' does not match the value type",
                self.name
            )));
        }
        Ok(Value::Host(Rc::new(HostValue {
            descriptor: self.clone(),
            state: Box::new(value),
            closed: Cell::new(false),
            exhausted: Cell::new(false),
        })))
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.eq.is_some() != self.hash.is_some() {
            return Err(format!(
                "host type '{}' declares value equality without a hash function",
                self.name
            ));
        }
        Ok(())
    }
    fn display_of(&self, state: &dyn Any) -> String {
        match &self.display {
            Some(f) => f(state),
            None => format!("<host {}>", self.name),
        }
    }
}

pub struct HostValue {
    descriptor: Rc<HostDescriptor>,
    state: Box<dyn Any>,
    closed: Cell<bool>,
    exhausted: Cell<bool>,
}

impl std::fmt::Debug for HostValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostValue")
            .field("type", &self.descriptor.name)
            .field("closed", &self.closed.get())
            .finish_non_exhaustive()
    }
}

impl HostValue {
    pub fn descriptor(&self) -> &Rc<HostDescriptor> { &self.descriptor }
    pub fn type_name(&self) -> &str { &self.descriptor.name }
    pub fn is_closed(&self) -> bool { self.closed.get() }
    pub fn is_exhausted(&self) -> bool { self.exhausted.get() }
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> { self.state.downcast_ref::<T>() }
    pub fn state(&self) -> &dyn Any { &*self.state }
    pub fn display_string(&self) -> String { self.descriptor.display_of(&*self.state) }
    pub fn hash_value(&self) -> Option<u64> {
        self.descriptor.hash.as_ref().map(|h| h(&*self.state))
    }
    pub(crate) fn values_equal_to(&self, other: &HostValue) -> bool {
        if self.descriptor.type_id != other.descriptor.type_id || self.descriptor.name != other.descriptor.name {
            return false;
        }
        match (&self.descriptor.eq, &other.descriptor.eq) {
            (Some(eq), Some(_)) => eq(&*self.state, &*other.state),
            _ => false,
        }
    }
    fn closed_error(&self) -> HostError {
        HostError::host(format!("host value of type '{}' is closed", self.descriptor.name))
    }
    pub fn call_method(&self, ctx: &mut dyn HostContext, method: &str, args: &[Value]) -> NativeResult {
        let desc = &self.descriptor;
        if method == "close" && desc.has_close() {
            Arity::Exact(0).check("close", args.len())?;
            if self.closed.get() {
                return Ok(Value::None);
            }
            let result = match &desc.close {
                Some(f) => f(&*self.state),
                None => unreachable!("has_close checked above"),
            };
            self.closed.set(true);
            return result.map(|_| Value::None);
        }
        if method == "next" && desc.is_iterator() {
            Arity::Exact(0).check("next", args.len())?;
            return match self.step()? {
                Some(v) => Ok(Value::list(vec![Value::Bool(true), v])),
                None => Ok(Value::list(vec![Value::Bool(false), Value::None])),
            };
        }
        let Some(m) = desc.methods.iter().find(|m| m.name == method) else {
            return Err(HostError::type_error(format!("host has no method '{}'", method)));
        };
        m.arity.check(method, args.len())?;
        if self.closed.get() {
            return Err(self.closed_error());
        }
        (m.func)(ctx, &*self.state, args)
    }
    pub fn property(&self, ctx: &mut dyn HostContext, name: &str) -> NativeResult {
        if self.closed.get() {
            return Err(self.closed_error());
        }
        match self.descriptor.properties.iter().find(|p| p.name == name) {
            Some(p) => (p.func)(ctx, &*self.state),
            None => Err(HostError::type_error(format!(
                "host has no attribute '{}' (methods must be called)",
                name
            ))),
        }
    }
    pub fn has_property(&self, name: &str) -> bool {
        self.descriptor.properties.iter().any(|p| p.name == name)
    }
    pub fn step(&self) -> Result<Option<Value>, HostError> {
        if self.closed.get() {
            return Err(self.closed_error());
        }
        if self.exhausted.get() {
            return Ok(None);
        }
        let step = match &self.descriptor.step {
            Some(s) => s,
            None => return Err(HostError::type_error("host value is not an iterator")),
        };
        let result = step(&*self.state)?;
        if result.is_none() {
            self.exhausted.set(true);
        }
        Ok(result)
    }
}

pub struct HostType<T> {
    name: String,
    display: Option<HostDisplayFn<T>>,
    methods: Vec<(String, Arity, MethodKind, HostMethodFn<T>)>,
    properties: Vec<(String, HostPropertyFn<T>)>,
    eq: Option<HostEqFn<T>>,
    hash: Option<HostHashFn<T>>,
    step: Option<HostStepFn<T>>,
    close: Option<HostCloseFn<T>>,
}

impl<T: 'static> HostType<T> {
    pub fn new(name: impl Into<String>) -> Self {
        HostType {
            name: name.into(),
            display: None,
            methods: Vec::new(),
            properties: Vec::new(),
            eq: None,
            hash: None,
            step: None,
            close: None,
        }
    }
    pub fn display(mut self, f: HostDisplayFn<T>) -> Self { self.display = Some(f); self }
    pub fn method(mut self, name: impl Into<String>, arity: Arity, kind: MethodKind, f: HostMethodFn<T>) -> Self {
        self.methods.push((name.into(), arity, kind, f));
        self
    }
    pub fn read_only_method(self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.method(name, arity, MethodKind::ReadOnly, f)
    }
    pub fn mutating_method(self, name: impl Into<String>, arity: Arity, f: HostMethodFn<T>) -> Self {
        self.method(name, arity, MethodKind::Mutating, f)
    }
    pub fn property(mut self, name: impl Into<String>, f: HostPropertyFn<T>) -> Self {
        self.properties.push((name.into(), f));
        self
    }
    pub fn value_equality(mut self, eq: HostEqFn<T>, hash: HostHashFn<T>) -> Self {
        self.eq = Some(eq);
        self.hash = Some(hash);
        self
    }
    pub fn equality(mut self, eq: HostEqFn<T>) -> Self { self.eq = Some(eq); self }
    pub fn hash(mut self, hash: HostHashFn<T>) -> Self { self.hash = Some(hash); self }
    pub fn identity_equality(mut self) -> Self { self.eq = None; self.hash = None; self }
    pub fn iterator(mut self, step: HostStepFn<T>) -> Self { self.step = Some(step); self }
    pub fn close(mut self, f: HostCloseFn<T>) -> Self { self.close = Some(f); self }
    pub fn build(self) -> Result<Rc<HostDescriptor>, HostError> {
        if self.name.is_empty() {
            return Err(HostError::host("host type name must not be empty"));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for (name, arity, _, _) in &self.methods {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!("invalid method name '{}' in host type '{}'", name, self.name)));
            }
            if name == "copy" {
                return Err(HostError::host(format!(
                    "host type '{}' cannot declare method 'copy' (copy() is the any-value method)",
                    self.name
                )));
            }
            if !seen.insert(name.as_str()) {
                return Err(HostError::host(format!("host type '{}' declares duplicate method '{}'", self.name, name)));
            }
            arity.validate().map_err(|e| HostError::host(format!("invalid arity for method '{}' in host type '{}': {}", name, self.name, e.message())))?;
        }
        let mut seen_props: HashSet<&str> = HashSet::new();
        for (name, _) in &self.properties {
            if !is_valid_export_name(name) {
                return Err(HostError::host(format!("invalid property name '{}' in host type '{}'", name, self.name)));
            }
            if !seen_props.insert(name.as_str()) {
                return Err(HostError::host(format!("host type '{}' declares duplicate property '{}'", self.name, name)));
            }
        }
        if self.eq.is_some() != self.hash.is_some() {
            return Err(HostError::host(format!(
                "host type '{}' declares value equality without a hash function",
                self.name
            )));
        }
        let display = self.display.map(|f| {
            Rc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => "<host>".to_string(),
            }) as ErasedDisplayFn
        });
        let methods = self.methods.into_iter().map(|(name, arity, kind, f)| ErasedMethod {
            name,
            arity,
            kind,
            func: Rc::new(move |ctx: &mut dyn HostContext, state: &dyn Any, args: &[Value]| {
                match state.downcast_ref::<T>() {
                    Some(t) => f(ctx, t, args),
                    None => Err(HostError::host("host value has unexpected type")),
                }
            }),
        }).collect();
        let properties = self.properties.into_iter().map(|(name, f)| ErasedProperty {
            name,
            func: Rc::new(move |ctx: &mut dyn HostContext, state: &dyn Any| {
                match state.downcast_ref::<T>() {
                    Some(t) => f(ctx, t),
                    None => Err(HostError::host("host value has unexpected type")),
                }
            }),
        }).collect();
        let eq = self.eq.map(|f| {
            Rc::new(move |a: &dyn Any, b: &dyn Any| match (a.downcast_ref::<T>(), b.downcast_ref::<T>()) {
                (Some(x), Some(y)) => f(x, y),
                _ => false,
            }) as ErasedEqFn
        });
        let hash = self.hash.map(|f| {
            Rc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => 0,
            }) as ErasedHashFn
        });
        let step = self.step.map(|f| {
            Rc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedStepFn
        });
        let close = self.close.map(|f| {
            Rc::new(move |state: &dyn Any| match state.downcast_ref::<T>() {
                Some(t) => f(t),
                None => Err(HostError::host("host value has unexpected type")),
            }) as ErasedCloseFn
        });
        Ok(Rc::new(HostDescriptor {
            name: self.name,
            type_id: TypeId::of::<T>(),
            display,
            methods,
            properties,
            eq,
            hash,
            step,
            close,
        }))
    }
    pub fn wrap(self, value: T) -> Result<Value, HostError> {
        self.build()?.wrap(value)
    }
}

#[derive(Debug)]
pub struct NativeFnVal {
    pub module: String,
    pub name: String,
    pub arity: Arity,
    pub func: NativeFn,
    pub interpreter_id: u64,
}

impl NativeFnVal {
    pub fn qualified_name(&self) -> String { format!("{}.{}", self.module, self.name) }
    pub fn display(&self) -> String { format!("<native {}>", self.qualified_name()) }
}

#[derive(Debug, Clone)]
pub enum NativeExport {
    Function { name: String, arity: Arity, func: NativeFn },
    Constant { name: String, value: Value },
}

impl NativeExport {
    pub fn function(name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        NativeExport::Function { name: name.into(), arity, func }
    }
    pub fn constant(name: impl Into<String>, value: Value) -> Self {
        NativeExport::Constant { name: name.into(), value }
    }
    pub fn name(&self) -> &str {
        match self {
            NativeExport::Function { name, .. } => name,
            NativeExport::Constant { name, .. } => name,
        }
    }
}

pub fn validate_exports(module_name: &str, exports: &[NativeExport]) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for export in exports {
        let name = export.name();
        if !is_valid_export_name(name) {
            return Err(format!("invalid export name '{}' in native module '{}'", name, module_name));
        }
        if !seen.insert(name) {
            return Err(format!("duplicate export '{}' in native module '{}'", name, module_name));
        }
        if let NativeExport::Function { arity, .. } = export {
            arity.validate().map_err(|e| format!("invalid arity for export '{}' in native module '{}': {}", name, module_name, e.message()))?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct NativeModule {
    name: String,
    exports: Vec<NativeExport>,
    host_types: Vec<Rc<HostDescriptor>>,
    init: Option<NativeInitFn>,
}

impl std::fmt::Debug for NativeModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeModule")
            .field("name", &self.name)
            .field("exports", &self.exports.iter().map(|e| e.name()).collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl NativeModule {
    pub fn new(name: impl Into<String>) -> Self {
        NativeModule { name: name.into(), exports: Vec::new(), host_types: Vec::new(), init: None }
    }
    pub fn function(mut self, name: impl Into<String>, arity: Arity, func: NativeFn) -> Self {
        self.exports.push(NativeExport::function(name, arity, func));
        self
    }
    pub fn constant(mut self, name: impl Into<String>, value: Value) -> Self {
        self.exports.push(NativeExport::constant(name, value));
        self
    }
    pub fn export(mut self, export: NativeExport) -> Self {
        self.exports.push(export);
        self
    }
    pub fn host_type(mut self, descriptor: Rc<HostDescriptor>) -> Self {
        self.host_types.push(descriptor);
        self
    }
    pub fn init(mut self, hook: NativeInitFn) -> Self {
        self.init = Some(hook);
        self
    }
    pub fn name(&self) -> &str { &self.name }
    pub fn exports(&self) -> &[NativeExport] { &self.exports }
    pub fn host_types(&self) -> &[Rc<HostDescriptor>] { &self.host_types }
    pub fn init_hook(&self) -> Option<NativeInitFn> { self.init }
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_dotted_name(&self.name) {
            return Err(format!(
                "invalid native module name '{}': expected a dotted name made of identifiers",
                self.name
            ));
        }
        validate_exports(&self.name, &self.exports)?;
        for desc in &self.host_types {
            desc.validate()?;
        }
        Ok(())
    }
    pub fn build(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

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
}