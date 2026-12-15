#![forbid(unsafe_code)]

pub mod error;
pub mod host;
pub mod ops;
pub mod value;

pub use error::{IResult, RuntimeError};
pub use host::{
    Arity, BoxedStdio, Callback, HostContext, HostDescriptor, HostError, HostMethodFn,
    HostMethodInfo, HostPropertyFn, HostType, HostValue, MethodKind, NativeExport, NativeFnVal,
    NativeModule, NativeResult, ProcessStdio, ScriptStdio,
};
pub use value::{CellVal, EnumTypeVal, EnumVal, EnumVariantVal, ErrorVal, FunctionVal, ModuleVal, Number, RecordTypeVal, RecordVal, Value, VmFunctionVal};
