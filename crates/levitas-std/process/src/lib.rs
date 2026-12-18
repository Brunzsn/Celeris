#![forbid(unsafe_code)]

//! Bundled native module `std.process` (SPEC 10.5): running other programs
//! as separate OS processes.
//!
//! The module separates the two common scripting needs:
//!
//! - `run(program, args?, options?)` and `shell(command, options?)` run a
//!   process to completion and return a `ProcessResult` record with captured
//!   stdout/stderr as `bytes`. Output capture uses concurrent reader threads
//!   and an optional stdin writer thread, so large streams cannot deadlock
//!   on full OS pipes.
//! - `spawn(program, args?, options?)` returns a local `process` host value
//!   with optional pipe streams for interactive use. Dropping the last
//!   process handle kills and reaps a still-running child.
//!
//! Programs are started with a direct argv and no shell by default; `shell`
//! is the explicit opt-in for shell command strings. Process and stream
//! handles are local host values (not transferable across isolates or
//! channels). All blocking waits poll the child so cooperative task
//! cancellation is delivered promptly and kills/reaps the child.

use levitas_core::host::{
    Arity, HostContext, HostDescriptor, HostError, HostType, NativeModule, NativeResult,
};
use levitas_core::value::{Number, RecordVal, Value};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

// ---- validation helpers ---------------------------------------------------


mod options;
mod platform;
mod process;
mod stdio;
mod values;

use options::*;
use platform::*;
use process::*;
use stdio::*;
use values::*;

fn build_process_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ProcessHandle>::new("process")
        .display(process_display)
        .value_equality(process_eq, process_hash)
        .property("pid", process_pid_prop)
        .property("stdin", process_stdin_prop)
        .property("stdout", process_stdout_prop)
        .property("stderr", process_stderr_prop)
        .mutating_method("wait", Arity::Range(0, Some(1)), process_wait_fn)
        .mutating_method("kill", Arity::Exact(0), process_kill_fn)
        .mutating_method(
            "wait_with_output",
            Arity::Range(0, Some(1)),
            process_wait_with_output_fn,
        )
        .build()
}

fn process_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_process_descriptor()
}

fn build_input_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ProcessInputHandle>::new("process_input")
        .display(input_display)
        .value_equality(input_eq, input_hash)
        .mutating_method("write_text", Arity::Exact(1), input_write_text)
        .mutating_method("write_bytes", Arity::Exact(1), input_write_bytes_fn)
        .mutating_method("flush", Arity::Exact(0), input_flush)
        .close(input_close)
        .build()
}

fn input_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_input_descriptor()
}

fn build_output_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ProcessOutputHandle>::new("process_output")
        .display(output_display)
        .value_equality(output_eq, output_hash)
        .mutating_method("read", Arity::Range(0, Some(1)), output_read)
        .mutating_method("read_bytes", Arity::Exact(0), output_read_bytes)
        .mutating_method("read_text", Arity::Exact(0), output_read_text)
        .mutating_method("read_line", Arity::Exact(0), output_read_line)
        .mutating_method("lines", Arity::Exact(0), output_lines)
        .mutating_method("chunks", Arity::Exact(1), output_chunks)
        .close(output_close)
        .build()
}

fn output_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_output_descriptor()
}

fn build_lines_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ProcessLinesIter>::new("process_lines")
        .iterator(lines_step)
        .close(lines_close)
        .build()
}

fn lines_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_lines_descriptor()
}

fn build_chunks_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ProcessChunksIter>::new("process_chunks")
        .iterator(chunks_step)
        .close(chunks_close)
        .build()
}

fn chunks_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_chunks_descriptor()
}

/// Build the `std.process` native module descriptor (SPEC 10.5). Building
/// it runs no program, reads no environment, starts no thread, and performs
/// no process I/O; materialization is lazy on first import in the engine.
pub fn std_process_module() -> NativeModule {
    let process_desc =
        build_process_descriptor().expect("std.process process host descriptor must be valid");
    let input_desc =
        build_input_descriptor().expect("std.process input host descriptor must be valid");
    let output_desc =
        build_output_descriptor().expect("std.process output host descriptor must be valid");
    let lines_desc =
        build_lines_descriptor().expect("std.process lines host descriptor must be valid");
    let chunks_desc =
        build_chunks_descriptor().expect("std.process chunks host descriptor must be valid");
    NativeModule::new("std.process")
        .function("run", Arity::Range(1, Some(3)), run_fn)
        .function("shell", Arity::Range(1, Some(2)), shell_fn)
        .function("spawn", Arity::Range(1, Some(3)), spawn_fn)
        .function("which", Arity::Exact(1), which_fn)
        .function("pid", Arity::Exact(0), pid_fn)
        .host_type(process_desc)
        .host_type(input_desc)
        .host_type(output_desc)
        .host_type(lines_desc)
        .host_type(chunks_desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_shape() {
        let m = std_process_module();
        assert_eq!(m.name(), "std.process");
        assert!(m.init_hook().is_none());
        m.validate().unwrap();
        let names: Vec<&str> = m.exports().iter().map(|e| e.name()).collect();
        assert_eq!(names, ["run", "shell", "spawn", "which", "pid"]);
        let arities: Vec<Option<Arity>> = m.exports().iter().map(|e| e.arity()).collect();
        assert_eq!(
            arities,
            [
                Some(Arity::Range(1, Some(3))),
                Some(Arity::Range(1, Some(2))),
                Some(Arity::Range(1, Some(3))),
                Some(Arity::Exact(1)),
                Some(Arity::Exact(0)),
            ]
        );
        let host_names: Vec<&str> = m.host_types().iter().map(|d| d.name()).collect();
        assert_eq!(
            host_names,
            [
                "process",
                "process_input",
                "process_output",
                "process_lines",
                "process_chunks"
            ]
        );
        assert!(m.host_types().iter().all(|d| d.is_local()));
    }

    #[test]
    fn validation_rules_and_messages() {
        let e = program_arg(&Value::int(1), "run", "program").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "run() program must be a string, got number");
        let e = program_arg(&Value::str(""), "spawn", "program").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "spawn() program must not be empty");
        let e = program_arg(&Value::str("a\0b"), "shell", "command").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "shell() command must not contain a NUL character");

        let e = parse_args("run", &Value::int(1)).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "run() args must be a list, got number");
        let bad = Value::list(vec![Value::str("ok"), Value::int(2)]);
        let e = parse_args("spawn", &bad).unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "spawn() args[1] must be a string, got number");
        let nul = Value::list(vec![Value::str("a\0b")]);
        let e = parse_args("run", &nul).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "run() args[0] must not contain a NUL character");

        let e = parse_stdio_mode("spawn", "stdout", &Value::str("weird")).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(
            e.message(),
            "spawn() option 'stdout' must be \"pipe\", \"inherit\", or \"null\""
        );
        let e = timeout_arg(&Value::int(-1), "wait").unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "wait() timeout_ms must not be negative");
        let e = timeout_arg(&Value::Number(Number::Float(1.5)), "wait").unwrap_err();
        assert_eq!(e.kind(), "type");
        assert_eq!(e.message(), "wait() timeout_ms must be an integer");
    }

    #[test]
    fn options_validation() {
        let opts = Value::map(vec![
            (Value::str("cwd"), Value::str(".")),
            (Value::str("clear_env"), Value::Bool(true)),
            (Value::str("env"), Value::map(vec![(Value::str("K"), Value::str("V"))]).unwrap()),
            (Value::str("timeout_ms"), Value::int(5)),
            (Value::str("check"), Value::Bool(true)),
            (Value::str("stdin"), Value::bytes(vec![1, 2, 3])),
            (Value::str("args"), Value::list(vec![Value::str("a")])),
        ])
        .unwrap();
        let parsed = parse_options("run", Some(&opts), OptMode::Run, false).unwrap();
        assert_eq!(parsed.args, ["a"]);
        assert_eq!(parsed.common.cwd.as_deref(), Some("."));
        assert!(parsed.common.clear_env);
        assert_eq!(parsed.common.env.as_ref().unwrap().len(), 1);
        assert_eq!(parsed.timeout_ms, Some(5));
        assert!(parsed.check);
        assert_eq!(parsed.stdin_data.as_deref(), Some(&[1, 2, 3][..]));

        let both = Value::map(vec![(Value::str("args"), Value::list(vec![]))]).unwrap();
        let e = parse_options("run", Some(&both), OptMode::Run, true).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(
            e.message(),
            "run() args cannot be given both positionally and in options"
        );

        let unknown = Value::map(vec![(Value::str("nope"), Value::int(1))]).unwrap();
        let e = parse_options("run", Some(&unknown), OptMode::Run, false).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "run() unknown option 'nope'");

        let bad_env_name = Value::map(vec![(
            Value::str("env"),
            Value::map(vec![(Value::str("A=B"), Value::str("v"))]).unwrap(),
        )])
        .unwrap();
        let e = parse_options("run", Some(&bad_env_name), OptMode::Run, false).unwrap_err();
        assert_eq!(e.kind(), "value");
        assert_eq!(e.message(), "run() option 'env' name must not contain '='");

        let spawn_modes = Value::map(vec![
            (Value::str("stdin"), Value::str("inherit")),
            (Value::str("stdout"), Value::str("null")),
            (Value::str("stderr"), Value::str("pipe")),
        ])
        .unwrap();
        let parsed = parse_options("spawn", Some(&spawn_modes), OptMode::Spawn, false).unwrap();
        assert_eq!(parsed.stdin_mode, StdioMode::Inherit);
        assert_eq!(parsed.stdout_mode, StdioMode::Null);
        assert_eq!(parsed.stderr_mode, StdioMode::Pipe);
    }

    #[test]
    fn record_shapes_are_stable() {
        let status = ProcessStatusData {
            exit_code: Some(3),
            signal: None,
            success: false,
            timed_out: false,
        };
        let value = process_status_value(&status);
        assert_eq!(
            value.repr(),
            "ProcessStatus { exit_code: 3, signal: none, success: false, timed_out: false }"
        );
        let result = process_result_value(&ProcessResultData {
            status,
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
        });
        assert_eq!(value_eq_kind(&result), "ProcessResult");
        assert_eq!(result.record_field_position("stdout"), Some(4));
    }

    fn value_eq_kind(value: &Value) -> &str {
        value.type_name()
    }
}

