#![forbid(unsafe_code)]

pub mod error;
pub mod host;
pub mod ops;
pub mod transfer;
pub mod value;

pub use error::{IResult, RuntimeError};
pub use host::{
    Arity, BoxedStdio, Callback, HostContext, HostDescriptor, HostError, HostMethodFn,
    HostMethodInfo, HostPropertyFn, HostRestoreFn, HostTransferFn, HostType, HostValue, MethodKind,
    NativeExport, NativeFnVal, SharedHostHandle, TransferPolicy,
    NativeModule, NativeResult, ProcessStdio, ScriptStdio,
};
pub use transfer::{
    CANNOT_TRANSFER_HOST_MESSAGE, CANNOT_TRANSFER_MODULE_MESSAGE, CANNOT_TRANSFER_TASK_MESSAGE,
    DefaultTransferResolver, EnumTypeKey, HostTransferSnapshot, NativeFunctionIdentity, NodeId,
    TransferredHostPayload,
    RecordTypeKey, TransferNode, TransferResolver, TransferSnapshot, VmFunctionIdentity,
};
pub use value::{CellVal, ChannelShared, ChannelVal, EnumTypeVal, EnumVal, EnumVariantVal, ErrorVal, ModuleVal, Number, RecordTypeVal, RecordVal, TaskVal, Value, VmFunctionVal};
