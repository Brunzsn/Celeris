//! Parallel isolates (SPEC 10.7): `std.isolate.spawn` runs work on its
//! own OS thread with a fresh interpreter, and results cross back
//! through a thread-safe insertion queue into the parent isolate's
//! FIFO scheduler. No threads exist until the first spawn, and a
//! synchronous/no-isolate script never starts one (SPEC 13.3).
//!
//! Program sharing: immutable compiled protos are sent to the child
//! thread as plain-data `SharedProto` snapshots and rebuilt as local
//! `Rc<Proto>` values there, preserving proto ids/code identity
//! while sharing no heap state (see `vm::bytecode`).
//!
//! Embedding intercept (SPEC 10.6): `IsolateSpawner` replaces thread
//! creation. The default spawner creates one dedicated OS thread per
//! live isolate and joins it when the child root drains. A custom
//! spawner may reject creation with a `HostError`; `std.isolate.spawn`
//! then fails atomically (no isolate, no task handle attached).


use super::vm::{SharedProto, TaskKind, TaskState};
use super::{Interpreter, StdioHandle};
use levitas_core::error::{err_kind, RuntimeError};
use levitas_core::host::{
    Arity, AsyncNativeFn, HostAsyncDriver, HostDescriptor, HostError, NativeExport, NativeFn,
    NativeInitFn, NativeModule, NativeResult,
};
use levitas_core::transfer::{
    DefaultTransferResolver, EnumTypeKey, HostTransferSnapshot, NativeFunctionIdentity, RecordTypeKey,
    TransferNode, TransferResolver, TransferSnapshot, VmFunctionIdentity,
};
use levitas_core::value::{Captures, EnumTypeVal, RecordTypeVal, Value, VmFunctionVal};
use levitas_core::{
    materialize_snapshot_internal_edges, register_snapshot_internal_edges,
    release_snapshot_internal_edges, ChannelGraph,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;


mod child;
mod events;
mod spawn;

pub(crate) use child::*;
pub(crate) use events::*;

/// Join handle for one isolate thread, returned by an
/// `IsolateSpawner`. Joining waits for the child isolate's root scope
/// to drain and its thread to exit.
pub struct IsolateJoinHandle {
    inner: Option<JoinHandle<()>>,
}

impl IsolateJoinHandle {
    pub fn new(handle: JoinHandle<()>) -> Self {
        IsolateJoinHandle { inner: Some(handle) }
    }
    pub fn join(mut self) {
        if let Some(handle) = self.inner.take() {
            let _ = handle.join();
        }
    }
}

/// Factory/intercept for isolate OS threads (SPEC 10.6/10.7).
/// Implementations create the thread that runs one child isolate and
/// return a handle the parent joins after the child's outcome is
/// delivered. Rejecting with `Err(HostError)` fails the spawn
/// atomically: no isolate is created and no task handle is attached.
pub trait IsolateSpawner: Send + Sync {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<IsolateJoinHandle, HostError>;
    fn name(&self) -> &str {
        "custom-isolate-spawner"
    }
}

/// The default spawner: one dedicated OS thread per live isolate,
/// created lazily on spawn and joined when the isolate completes.
#[derive(Debug, Default, Clone, Copy)]
pub struct DedicatedThreadIsolateSpawner;

impl DedicatedThreadIsolateSpawner {
    pub fn new() -> Self {
        DedicatedThreadIsolateSpawner
    }
    pub fn as_arc() -> Arc<dyn IsolateSpawner> {
        Arc::new(DedicatedThreadIsolateSpawner)
    }
}

impl IsolateSpawner for DedicatedThreadIsolateSpawner {
    fn spawn_isolate_thread(
        &self,
        job: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<IsolateJoinHandle, HostError> {
        std::thread::Builder::new()
            .name("levitas-isolate".to_string())
            .spawn(job)
            .map(IsolateJoinHandle::new)
            .map_err(|_| HostError::host("failed to create isolate thread"))
    }
    fn name(&self) -> &str {
        "dedicated-thread"
    }
}

