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
use levitas_core::value::{Number, RecordTypeVal, RecordVal, Value};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

// ---- validation helpers ---------------------------------------------------

fn string_arg<'a>(value: &'a Value, func: &str, what: &str) -> Result<&'a str, HostError> {
    match value {
        Value::Str(s) => Ok(&**s),
        other => Err(HostError::type_error(format!(
            "{}() {} must be a string, got {}",
            func,
            what,
            other.type_name()
        ))),
    }
}

fn bytes_arg<'a>(value: &'a Value, func: &str, what: &str) -> Result<&'a [u8], HostError> {
    match value {
        Value::Bytes(data) => Ok(data.as_slice()),
        other => Err(HostError::type_error(format!(
            "{}() {} must be bytes, got {}",
            func,
            what,
            other.type_name()
        ))),
    }
}

fn validate_no_nul(text: &str, func: &str, what: &str) -> Result<(), HostError> {
    if text.contains('\0') {
        return Err(HostError::value(format!(
            "{}() {} must not contain a NUL character",
            func, what
        )));
    }
    Ok(())
}

fn program_arg<'a>(value: &'a Value, func: &str, what: &str) -> Result<&'a str, HostError> {
    let program = string_arg(value, func, what)?;
    if program.is_empty() {
        return Err(HostError::value(format!(
            "{}() {} must not be empty",
            func, what
        )));
    }
    validate_no_nul(program, func, what)?;
    Ok(program)
}

/// Convert a value under the integer rule (SPEC 5.7): exact integers over
/// the full i64 range and finite integral floats are accepted. The result
/// must be >= `minimum` and fit in usize.
fn integer_arg(
    value: &Value,
    func: &str,
    what: &str,
    minimum: i64,
) -> Result<usize, HostError> {
    let n = match value {
        Value::Number(Number::Int(i)) => *i,
        Value::Number(Number::Float(f)) => {
            if !f.is_finite()
                || f.fract() != 0.0
                || *f < -9223372036854775808.0
                || *f >= 9223372036854775808.0
            {
                return Err(HostError::type_error(format!(
                    "{}() {} must be an integer",
                    func, what
                )));
            }
            *f as i64
        }
        other => {
            return Err(HostError::type_error(format!(
                "{}() {} must be a number, got {}",
                func,
                what,
                other.type_name()
            )));
        }
    };
    if n < minimum {
        let msg = if minimum > 0 {
            format!("{}() {} must be positive", func, what)
        } else {
            format!("{}() {} must not be negative", func, what)
        };
        return Err(HostError::value(msg));
    }
    usize::try_from(n).map_err(|_| HostError::value(format!("{}() {} is too large", func, what)))
}

fn timeout_arg(value: &Value, func: &str) -> Result<u64, HostError> {
    let ms = match value {
        Value::Number(Number::Int(i)) => *i,
        Value::Number(Number::Float(f)) => {
            if !f.is_finite()
                || f.fract() != 0.0
                || *f < -9223372036854775808.0
                || *f >= 9223372036854775808.0
            {
                return Err(HostError::type_error(format!(
                    "{}() timeout_ms must be an integer",
                    func
                )));
            }
            *f as i64
        }
        other => {
            return Err(HostError::type_error(format!(
                "{}() timeout_ms must be a number, got {}",
                func,
                other.type_name()
            )));
        }
    };
    if ms < 0 {
        return Err(HostError::value(format!(
            "{}() timeout_ms must not be negative",
            func
        )));
    }
    Ok(ms as u64)
}

fn validate_env_name(name: &str, func: &str) -> Result<(), HostError> {
    if name.is_empty() {
        return Err(HostError::value(format!(
            "{}() option 'env' name must not be empty",
            func
        )));
    }
    if name.contains('=') {
        return Err(HostError::value(format!(
            "{}() option 'env' name must not contain '='",
            func
        )));
    }
    if name.contains('\0') {
        return Err(HostError::value(format!(
            "{}() option 'env' name must not contain a NUL character",
            func
        )));
    }
    Ok(())
}

fn validate_env_value(value: &str, func: &str) -> Result<(), HostError> {
    if value.contains('\0') {
        return Err(HostError::value(format!(
            "{}() option 'env' value must not contain a NUL character",
            func
        )));
    }
    Ok(())
}

// ---- options --------------------------------------------------------------

#[derive(Debug, Default)]
struct CommonOptions {
    cwd: Option<String>,
    env: Option<Vec<(String, String)>>,
    clear_env: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdioMode {
    Pipe,
    Inherit,
    Null,
}

#[derive(Debug)]
struct ParsedOptions {
    args: Vec<String>,
    common: CommonOptions,
    stdin_data: Option<Vec<u8>>,
    timeout_ms: Option<u64>,
    check: bool,
    stdin_mode: StdioMode,
    stdout_mode: StdioMode,
    stderr_mode: StdioMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptMode {
    Run,
    Shell,
    Spawn,
}

fn map_pairs<'a>(
    value: &'a Value,
    func: &str,
    what: &str,
) -> Result<&'a Vec<(Value, Value)>, HostError> {
    match value {
        Value::Map(_) => value
            .map_pairs()
            .map_err(|e| HostError::type_error(e)),
        other => Err(HostError::type_error(format!(
            "{}() {} must be a map, got {}",
            func,
            what,
            other.type_name()
        ))),
    }
}

fn parse_args(func: &str, value: &Value) -> Result<Vec<String>, HostError> {
    match value {
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let text: &str = match item {
                    Value::Str(s) => s,
                    other => {
                        return Err(HostError::type_error(format!(
                            "{}() args[{}] must be a string, got {}",
                            func,
                            i,
                            other.type_name()
                        )));
                    }
                };
                validate_no_nul(text, func, &format!("args[{}]", i))?;
                out.push(text.to_owned());
            }
            Ok(out)
        }
        other => Err(HostError::type_error(format!(
            "{}() args must be a list, got {}",
            func,
            other.type_name()
        ))),
    }
}

fn parse_stdio_mode(func: &str, key: &str, value: &Value) -> Result<StdioMode, HostError> {
    let text: &str = match value {
        Value::Str(s) => s,
        other => {
            return Err(HostError::type_error(format!(
                "{}() option '{}' must be a string, got {}",
                func,
                key,
                other.type_name()
            )));
        }
    };
    match text {
        "pipe" => Ok(StdioMode::Pipe),
        "inherit" => Ok(StdioMode::Inherit),
        "null" => Ok(StdioMode::Null),
        _ => Err(HostError::value(format!(
            "{}() option '{}' must be \"pipe\", \"inherit\", or \"null\"",
            func, key
        ))),
    }
}

fn parse_options(
    func: &str,
    options: Option<&Value>,
    mode: OptMode,
    positional_args: bool,
) -> Result<ParsedOptions, HostError> {
    let mut parsed = ParsedOptions {
        args: Vec::new(),
        common: CommonOptions::default(),
        stdin_data: None,
        timeout_ms: None,
        check: false,
        stdin_mode: StdioMode::Pipe,
        stdout_mode: StdioMode::Pipe,
        stderr_mode: StdioMode::Pipe,
    };
    let Some(options) = options else {
        return Ok(parsed);
    };
    let pairs = map_pairs(options, func, "options")?;
    for (key_value, value) in pairs {
        let key: &str = match key_value {
            Value::Str(s) => s,
            other => {
                return Err(HostError::type_error(format!(
                    "{}() option names must be strings, got {}",
                    func,
                    other.type_name()
                )));
            }
        };
        match key {
            "args" if mode != OptMode::Shell => {
                if positional_args {
                    return Err(HostError::value(format!(
                        "{}() args cannot be given both positionally and in options",
                        func
                    )));
                }
                parsed.args = parse_args(func, value)?;
            }
            "cwd" => {
                let cwd = string_arg(value, func, "option 'cwd'")?;
                if cwd.is_empty() {
                    return Err(HostError::value(format!(
                        "{}() option 'cwd' must not be empty",
                        func
                    )));
                }
                validate_no_nul(cwd, func, "option 'cwd'")?;
                parsed.common.cwd = Some(cwd.to_owned());
            }
            "env" => {
                let pairs = map_pairs(value, func, "option 'env'")?;
                let mut env = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let name: &str = match k {
                        Value::Str(s) => s,
                        other => {
                            return Err(HostError::type_error(format!(
                                "{}() option 'env' keys must be strings, got {}",
                                func,
                                other.type_name()
                            )));
                        }
                    };
                    validate_env_name(name, func)?;
                    let text: &str = match v {
                        Value::Str(s) => s,
                        other => {
                            return Err(HostError::type_error(format!(
                                "{}() option 'env' value for '{}' must be a string, got {}",
                                func,
                                name,
                                other.type_name()
                            )));
                        }
                    };
                    validate_env_value(text, func)?;
                    env.push((name.to_owned(), text.to_owned()));
                }
                parsed.common.env = Some(env);
            }
            "clear_env" => match value {
                Value::Bool(flag) => parsed.common.clear_env = *flag,
                other => {
                    return Err(HostError::type_error(format!(
                        "{}() option 'clear_env' must be a bool, got {}",
                        func,
                        other.type_name()
                    )));
                }
            },
            "stdin" => match mode {
                OptMode::Run | OptMode::Shell => {
                    parsed.stdin_data = match value {
                        Value::None => None,
                        Value::Str(s) => Some(s.as_bytes().to_vec()),
                        Value::Bytes(data) => Some(data.as_ref().clone()),
                        other => {
                            return Err(HostError::type_error(format!(
                                "{}() option 'stdin' must be a string, bytes, or none, got {}",
                                func,
                                other.type_name()
                            )));
                        }
                    };
                }
                OptMode::Spawn => {
                    parsed.stdin_mode = parse_stdio_mode(func, "stdin", value)?;
                }
            },
            "stdout" if mode == OptMode::Spawn => {
                parsed.stdout_mode = parse_stdio_mode(func, "stdout", value)?;
            }
            "stderr" if mode == OptMode::Spawn => {
                parsed.stderr_mode = parse_stdio_mode(func, "stderr", value)?;
            }
            "timeout_ms" if mode != OptMode::Spawn => {
                parsed.timeout_ms = Some(timeout_arg(value, func)?);
            }
            "check" if mode != OptMode::Spawn => match value {
                Value::Bool(flag) => parsed.check = *flag,
                other => {
                    return Err(HostError::type_error(format!(
                        "{}() option 'check' must be a bool, got {}",
                        func,
                        other.type_name()
                    )));
                }
            },
            _ => {
                return Err(HostError::value(format!(
                    "{}() unknown option '{}'",
                    func, key
                )));
            }
        }
    }
    Ok(parsed)
}

fn configure_command(command: &mut Command, common: &CommonOptions) {
    if let Some(cwd) = &common.cwd {
        command.current_dir(cwd);
    }
    if common.clear_env {
        command.env_clear();
    }
    if let Some(env) = &common.env {
        for (name, value) in env {
            command.env(name, value);
        }
    }
}

/// Put a Unix child in its own process group so a timeout or kill can take
/// down the whole process tree (including grandchildren such as the
/// `sleep` spawned by `sh -c`). No-op on Windows.
fn isolate_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// Ask the OS to terminate the child's process tree. This is best-effort and
/// deliberately avoids a third-party dependency; direct `kill` via `Child`
/// remains the authoritative fallback. On Unix the child was started with
/// `process_group(0)`, so its PID is the process-group id. On Windows
/// `taskkill /T` walks the descendant tree. Without this, killing a shell
/// would leave grandchildren alive holding stdout/stderr pipes open and make
/// reader threads hang.
fn kill_process_tree(child: &mut Child) -> std::io::Result<()> {
    let pid = child.id();
    #[cfg(windows)]
    let tree_killed = {
        let taskkill = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("taskkill.exe"))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from("taskkill"));
        Command::new(taskkill)
            .arg("/F")
            .arg("/T")
            .arg("/PID")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };
    #[cfg(unix)]
    let tree_killed = {
        let kill_path = if Path::new("/bin/kill").is_file() {
            Some(PathBuf::from("/bin/kill"))
        } else if Path::new("/usr/bin/kill").is_file() {
            Some(PathBuf::from("/usr/bin/kill"))
        } else {
            None
        };
        kill_path
            .and_then(|kill| {
                Command::new(kill)
                    .arg("-KILL")
                    .arg(format!("-{}", pid))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok()
            })
            .map(|status| status.success())
            .unwrap_or(false)
    };
    #[cfg(not(any(windows, unix)))]
    let tree_killed = false;
    match child.kill() {
        Ok(()) => Ok(()),
        Err(_) if tree_killed => Ok(()),
        Err(e) => Err(e),
    }
}

/// Kill the child's process tree and reap the direct child. Reports an OS
/// error instead of blocking in `wait` when termination could not be
/// requested (the caller may still observe a natural exit via `try_wait`).
fn kill_and_wait(child: &mut Child, program: &str) -> Result<ExitStatus, HostError> {
    if let Err(e) = kill_process_tree(child) {
        if let Ok(Some(status)) = child.try_wait() {
            return Ok(status);
        }
        return Err(HostError::io(format!(
            "cannot kill '{}': {}",
            program, e
        )));
    }
    child
        .wait()
        .map_err(|e| HostError::io(format!("cannot wait for '{}': {}", program, e)))
}

fn stdio_for(mode: StdioMode) -> Stdio {
    match mode {
        StdioMode::Pipe => Stdio::piped(),
        StdioMode::Inherit => Stdio::inherit(),
        StdioMode::Null => Stdio::null(),
    }
}

// ---- process result records ----------------------------------------------

thread_local! {
    static PROCESS_RESULT_TYPE: Rc<RecordTypeVal> = Rc::new(RecordTypeVal::new(
        "ProcessResult",
        ["exit_code", "signal", "success", "timed_out", "stdout", "stderr"]
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
    ));
    static PROCESS_STATUS_TYPE: Rc<RecordTypeVal> = Rc::new(RecordTypeVal::new(
        "ProcessStatus",
        ["exit_code", "signal", "success", "timed_out"]
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
    ));
}

#[derive(Clone)]
struct ProcessStatusData {
    exit_code: Option<i32>,
    signal: Option<i32>,
    success: bool,
    timed_out: bool,
}

struct ProcessResultData {
    status: ProcessStatusData,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn optional_int_value(value: Option<i32>) -> Value {
    match value {
        Some(n) => Value::int(i64::from(n)),
        None => Value::None,
    }
}

fn process_status_value(status: &ProcessStatusData) -> Value {
    PROCESS_STATUS_TYPE.with(|typ| {
        Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![
                optional_int_value(status.exit_code),
                optional_int_value(status.signal),
                Value::Bool(status.success),
                Value::Bool(status.timed_out),
            ],
        }))
    })
}

fn process_result_value(result: &ProcessResultData) -> Value {
    PROCESS_RESULT_TYPE.with(|typ| {
        Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![
                optional_int_value(result.status.exit_code),
                optional_int_value(result.status.signal),
                Value::Bool(result.status.success),
                Value::Bool(result.status.timed_out),
                Value::bytes(result.stdout.clone()),
                Value::bytes(result.stderr.clone()),
            ],
        }))
    })
}

fn status_from_exit(status: &ExitStatus, timed_out: bool) -> ProcessStatusData {
    let mut exit_code = status.code();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let mut success = status.success();
    if timed_out {
        // A timed-out wait always kills the child; normalize the status so
        // scripts do not depend on the platform's artificial kill exit code.
        exit_code = None;
        success = false;
    }
    ProcessStatusData {
        exit_code,
        signal,
        success,
        timed_out,
    }
}

fn check_failure(
    status: &ProcessStatusData,
    label: &str,
    timeout_ms: Option<u64>,
) -> Result<(), HostError> {
    if status.success {
        return Ok(());
    }
    let message = if status.timed_out {
        format!(
            "{} timed out after {} ms",
            label,
            timeout_ms.unwrap_or(0)
        )
    } else if let Some(code) = status.exit_code {
        format!("{} exited with status {}", label, code)
    } else if let Some(signal) = status.signal {
        format!("{} terminated by signal {}", label, signal)
    } else {
        format!("{} failed without an exit status", label)
    };
    Err(HostError::new("process", message))
}

// ---- stream state ---------------------------------------------------------

struct InputState {
    writer: Option<ChildStdin>,
    closed: bool,
}

struct ProcessInputShared {
    state: Mutex<InputState>,
}

struct ProcessOutputShared {
    label: &'static str,
    state: Mutex<OutputState>,
}

enum OutputReader {
    Stdout(ChildStdout),
    Stderr(ChildStderr),
}

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            OutputReader::Stdout(reader) => reader.read(buf),
            OutputReader::Stderr(reader) => reader.read(buf),
        }
    }
}

struct OutputState {
    reader: Option<OutputReader>,
    closed: bool,
    buf: Vec<u8>,
    pos: usize,
}

fn lock_input(shared: &ProcessInputShared) -> MutexGuard<'_, InputState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_output(shared: &ProcessOutputShared) -> MutexGuard<'_, OutputState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn input_closed_error() -> HostError {
    HostError::host("process stdin is closed")
}

fn output_closed_error(label: &str) -> HostError {
    HostError::host(format!("process {} is closed", label))
}

fn io_stream_error(op: &str, label: &str, err: std::io::Error) -> HostError {
    HostError::io(format!("cannot {} process {}: {}", op, label, err))
}

fn close_input_shared(shared: &ProcessInputShared) {
    let mut state = lock_input(shared);
    state.closed = true;
    state.writer.take();
}

fn close_output_shared(shared: &ProcessOutputShared) {
    let mut state = lock_output(shared);
    state.closed = true;
    state.reader.take();
    state.buf.clear();
    state.pos = 0;
}

impl OutputState {
    fn read_up_to(&mut self, label: &str, max: Option<usize>) -> Result<Vec<u8>, HostError> {
        let mut out = Vec::new();
        if self.pos < self.buf.len() {
            let available = self.buf.len() - self.pos;
            let take = match max {
                Some(m) => m.min(available),
                None => available,
            };
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
        }
        if let Some(m) = max {
            if out.len() >= m {
                return Ok(out);
            }
        }
        let want = max.map(|m| m - out.len());
        if want == Some(0) {
            return Ok(out);
        }
        let reader = match self.reader.as_mut() {
            Some(reader) => reader,
            None => return Ok(out),
        };
        match want {
            None => {
                reader
                    .read_to_end(&mut out)
                    .map_err(|e| io_stream_error("read", label, e))?;
            }
            Some(mut left) => {
                let mut chunk = [0u8; 8192];
                while left > 0 {
                    let want_now = left.min(chunk.len());
                    let n = reader
                        .read(&mut chunk[..want_now])
                        .map_err(|e| io_stream_error("read", label, e))?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&chunk[..n]);
                    left -= n;
                }
            }
        }
        Ok(out)
    }

    fn read_line_bytes(&mut self, label: &str) -> Result<Option<Vec<u8>>, HostError> {
        let mut line = Vec::new();
        loop {
            if self.pos >= self.buf.len() {
                self.buf.clear();
                self.pos = 0;
                let mut chunk = [0u8; 8192];
                let n = match self.reader.as_mut() {
                    Some(reader) => reader
                        .read(&mut chunk)
                        .map_err(|e| io_stream_error("read", label, e))?,
                    None => {
                        if line.is_empty() {
                            return Ok(None);
                        }
                        break;
                    }
                };
                if n == 0 {
                    if line.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                self.buf.extend_from_slice(&chunk[..n]);
            }
            let start = self.pos;
            if let Some(i) = self.buf[start..].iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&self.buf[start..start + i + 1]);
                self.pos = start + i + 1;
                break;
            } else {
                line.extend_from_slice(&self.buf[start..]);
                self.pos = self.buf.len();
            }
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        Ok(Some(line))
    }
}

fn decode_utf8(label: &str, bytes: Vec<u8>) -> Result<String, HostError> {
    String::from_utf8(bytes).map_err(|_| {
        HostError::io(format!(
            "cannot read process {}: stream did not contain valid UTF-8",
            label
        ))
    })
}

fn drain_output_shared(shared: &Arc<ProcessOutputShared>) -> Result<Vec<u8>, HostError> {
    let label = shared.label;
    let mut state = lock_output(shared);
    if state.closed {
        return Ok(Vec::new());
    }
    state.read_up_to(label, None)
}

// ---- stream host values ---------------------------------------------------

struct ProcessInputHandle {
    inner: Arc<ProcessInputShared>,
}

struct ProcessOutputHandle {
    inner: Arc<ProcessOutputShared>,
}

struct ProcessLinesIter {
    inner: Arc<ProcessOutputShared>,
}

struct ProcessChunksIter {
    inner: Arc<ProcessOutputShared>,
    size: usize,
}

fn input_display(handle: &ProcessInputHandle) -> String {
    let _ = handle;
    "<process stdin>".to_string()
}

fn output_display(handle: &ProcessOutputHandle) -> String {
    format!("<process {}>", handle.inner.label)
}

fn input_eq(a: &ProcessInputHandle, b: &ProcessInputHandle) -> bool {
    Arc::ptr_eq(&a.inner, &b.inner)
}

fn input_hash(handle: &ProcessInputHandle) -> u64 {
    Arc::as_ptr(&handle.inner) as usize as u64
}

fn output_eq(a: &ProcessOutputHandle, b: &ProcessOutputHandle) -> bool {
    Arc::ptr_eq(&a.inner, &b.inner)
}

fn output_hash(handle: &ProcessOutputHandle) -> u64 {
    Arc::as_ptr(&handle.inner) as usize as u64
}

fn input_write_bytes(
    _ctx: &mut dyn HostContext,
    handle: &ProcessInputHandle,
    data: &[u8],
) -> Result<(), HostError> {
    let mut state = lock_input(&handle.inner);
    if state.closed {
        return Err(input_closed_error());
    }
    let writer = match state.writer.as_mut() {
        Some(writer) => writer,
        None => return Err(input_closed_error()),
    };
    writer
        .write_all(data)
        .map_err(|e| io_stream_error("write to", "stdin", e))
}

fn input_write_text(
    _ctx: &mut dyn HostContext,
    handle: &ProcessInputHandle,
    args: &[Value],
) -> NativeResult {
    let text = string_arg(&args[0], "write_text", "argument")?;
    input_write_bytes(_ctx, handle, text.as_bytes())?;
    Ok(Value::None)
}

fn input_write_bytes_fn(
    _ctx: &mut dyn HostContext,
    handle: &ProcessInputHandle,
    args: &[Value],
) -> NativeResult {
    let data = bytes_arg(&args[0], "write_bytes", "argument")?;
    input_write_bytes(_ctx, handle, data)?;
    Ok(Value::None)
}

fn input_flush(_ctx: &mut dyn HostContext, handle: &ProcessInputHandle, _args: &[Value]) -> NativeResult {
    let mut state = lock_input(&handle.inner);
    if state.closed {
        return Err(input_closed_error());
    }
    let writer = match state.writer.as_mut() {
        Some(writer) => writer,
        None => return Err(input_closed_error()),
    };
    writer
        .flush()
        .map_err(|e| io_stream_error("flush", "stdin", e))?;
    Ok(Value::None)
}

fn input_close(handle: &ProcessInputHandle) -> Result<(), HostError> {
    close_input_shared(&handle.inner);
    Ok(())
}

fn output_check_open<'a>(
    state: &'a mut OutputState,
    label: &str,
) -> Result<&'a mut OutputState, HostError> {
    if state.closed {
        return Err(output_closed_error(label));
    }
    Ok(state)
}

fn output_read(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    args: &[Value],
) -> NativeResult {
    let max = if args.is_empty() {
        None
    } else {
        Some(integer_arg(&args[0], "read", "count", 0)?)
    };
    let label = handle.inner.label;
    let mut state = lock_output(&handle.inner);
    output_check_open(&mut state, label)?;
    let bytes = state.read_up_to(label, max)?;
    Ok(Value::bytes(bytes))
}

fn output_read_bytes(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    _args: &[Value],
) -> NativeResult {
    let label = handle.inner.label;
    let mut state = lock_output(&handle.inner);
    output_check_open(&mut state, label)?;
    let bytes = state.read_up_to(label, None)?;
    Ok(Value::bytes(bytes))
}

fn output_read_text(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    _args: &[Value],
) -> NativeResult {
    let label = handle.inner.label;
    let mut state = lock_output(&handle.inner);
    output_check_open(&mut state, label)?;
    let bytes = state.read_up_to(label, None)?;
    drop(state);
    Ok(Value::str_owned(decode_utf8(label, bytes)?))
}

fn output_read_line(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    _args: &[Value],
) -> NativeResult {
    let label = handle.inner.label;
    let mut state = lock_output(&handle.inner);
    output_check_open(&mut state, label)?;
    let line = state.read_line_bytes(label)?;
    drop(state);
    match line {
        Some(bytes) => Ok(Value::str_owned(decode_utf8(label, bytes)?)),
        None => Ok(Value::None),
    }
}

fn output_lines(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    _args: &[Value],
) -> NativeResult {
    lines_descriptor()?.wrap(ProcessLinesIter {
        inner: handle.inner.clone(),
    })
}

fn output_chunks(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    args: &[Value],
) -> NativeResult {
    let size = integer_arg(&args[0], "chunks", "size", 1)?;
    chunks_descriptor()?.wrap(ProcessChunksIter {
        inner: handle.inner.clone(),
        size,
    })
}

fn output_close(handle: &ProcessOutputHandle) -> Result<(), HostError> {
    close_output_shared(&handle.inner);
    Ok(())
}

fn lines_step(iter: &ProcessLinesIter) -> Result<Option<Value>, HostError> {
    let label = iter.inner.label;
    let mut state = lock_output(&iter.inner);
    if state.closed {
        return Err(output_closed_error(label));
    }
    match state.read_line_bytes(label)? {
        Some(bytes) => Ok(Some(Value::str_owned(decode_utf8(label, bytes)?))),
        None => Ok(None),
    }
}

fn lines_close(iter: &ProcessLinesIter) -> Result<(), HostError> {
    close_output_shared(&iter.inner);
    Ok(())
}

fn chunks_step(iter: &ProcessChunksIter) -> Result<Option<Value>, HostError> {
    let label = iter.inner.label;
    let mut state = lock_output(&iter.inner);
    if state.closed {
        return Err(output_closed_error(label));
    }
    let bytes = state.read_up_to(label, Some(iter.size))?;
    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::bytes(bytes)))
    }
}

fn chunks_close(iter: &ProcessChunksIter) -> Result<(), HostError> {
    close_output_shared(&iter.inner);
    Ok(())
}

// ---- process handle -------------------------------------------------------

struct ProcessState {
    child: Option<Child>,
    status: Option<ProcessStatusData>,
}

struct ProcessInner {
    program: String,
    pid: u32,
    state: RefCell<ProcessState>,
    stdin: Option<Arc<ProcessInputShared>>,
    stdout: Option<Arc<ProcessOutputShared>>,
    stderr: Option<Arc<ProcessOutputShared>>,
}

impl Drop for ProcessInner {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        let Some(mut child) = state.child.take() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = kill_and_wait(&mut child, &self.program);
            }
        }
    }
}

struct ProcessHandle {
    inner: Rc<ProcessInner>,
}

fn process_display(handle: &ProcessHandle) -> String {
    format!("<process {}>", handle.inner.program)
}

fn process_eq(a: &ProcessHandle, b: &ProcessHandle) -> bool {
    Rc::ptr_eq(&a.inner, &b.inner)
}

fn process_hash(handle: &ProcessHandle) -> u64 {
    Rc::as_ptr(&handle.inner) as usize as u64
}

fn process_pid_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    Ok(Value::int(i64::from(handle.inner.pid)))
}

fn process_stdin_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stdin {
        Some(inner) => input_descriptor()?.wrap(ProcessInputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

fn process_stdout_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stdout {
        Some(inner) => output_descriptor()?.wrap(ProcessOutputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

fn process_stderr_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stderr {
        Some(inner) => output_descriptor()?.wrap(ProcessOutputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

enum WaitOutcome {
    Exited(ExitStatus, bool),
    Cancelled(ExitStatus, HostError),
}

/// Poll the child so timeouts and cooperative cancellation are delivered
/// without blocking indefinitely in an uninterruptible OS wait. Fast exits
/// are observed with a short yield spin; longer waits sleep 1 ms per poll.
fn wait_child(
    ctx: &mut dyn HostContext,
    child: &mut Child,
    timeout_ms: Option<u64>,
    program: &str,
) -> Result<WaitOutcome, HostError> {
    let start = Instant::now();
    let timeout = timeout_ms.map(Duration::from_millis);
    let mut spins = 0u32;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(WaitOutcome::Exited(status, false)),
            Ok(None) => {}
            Err(e) => {
                return Err(HostError::io(format!(
                    "cannot wait for '{}': {}",
                    program, e
                )));
            }
        }
        if let Err(cancelled) = ctx.check_cancelled() {
            let status = kill_and_wait(child, program)?;
            return Ok(WaitOutcome::Cancelled(status, cancelled));
        }
        if let Some(limit) = timeout {
            if start.elapsed() >= limit {
                let status = kill_and_wait(child, program)?;
                return Ok(WaitOutcome::Exited(status, true));
            }
        }
        if spins < 20 {
            spins += 1;
            thread::yield_now();
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_process(
    ctx: &mut dyn HostContext,
    inner: &ProcessInner,
    timeout_ms: Option<u64>,
) -> Result<ProcessStatusData, HostError> {
    {
        let state = inner.state.borrow();
        if let Some(status) = &state.status {
            return Ok(status.clone());
        }
    }
    let program = inner.program.clone();
    let outcome = {
        let mut state = inner.state.borrow_mut();
        if let Some(status) = &state.status {
            return Ok(status.clone());
        }
        let Some(child) = state.child.as_mut() else {
            return Err(HostError::host("process handle has no child state"));
        };
        wait_child(ctx, child, timeout_ms, &program)?
    };
    let mut state = inner.state.borrow_mut();
    match outcome {
        WaitOutcome::Exited(exit_status, timed_out) => {
            let info = status_from_exit(&exit_status, timed_out);
            state.status = Some(info.clone());
            state.child = None;
            Ok(info)
        }
        WaitOutcome::Cancelled(exit_status, cancelled) => {
            let info = status_from_exit(&exit_status, false);
            state.status = Some(info);
            state.child = None;
            Err(cancelled)
        }
    }
}

fn kill_process(inner: &ProcessInner) -> Result<(), HostError> {
    let program = inner.program.clone();
    let mut state = inner.state.borrow_mut();
    if state.status.is_some() {
        return Ok(());
    }
    let Some(child) = state.child.as_mut() else {
        return Ok(());
    };
    match child.try_wait() {
        Ok(Some(exit_status)) => {
            state.status = Some(status_from_exit(&exit_status, false));
            state.child = None;
            return Ok(());
        }
        Ok(None) => {}
        Err(e) => {
            return Err(HostError::io(format!(
                "cannot wait for '{}': {}",
                program, e
            )));
        }
    }
    // kill_and_wait handles the try_wait-vs-kill race when the child exited
    // between the check above and the kill request.
    match kill_and_wait(child, &program) {
        Ok(exit_status) => {
            state.status = Some(status_from_exit(&exit_status, false));
            state.child = None;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn process_wait_fn(
    ctx: &mut dyn HostContext,
    handle: &ProcessHandle,
    args: &[Value],
) -> NativeResult {
    let timeout_ms = if args.is_empty() {
        None
    } else {
        Some(timeout_arg(&args[0], "wait")?)
    };
    let status = wait_process(ctx, &handle.inner, timeout_ms)?;
    Ok(process_status_value(&status))
}

fn process_kill_fn(
    _ctx: &mut dyn HostContext,
    handle: &ProcessHandle,
    _args: &[Value],
) -> NativeResult {
    kill_process(&handle.inner)?;
    Ok(Value::None)
}

/// Drain a piped output stream (if any) on a helper thread. Output that was
/// not configured as a pipe yields no bytes.
fn spawn_drain(
    shared: Option<Arc<ProcessOutputShared>>,
) -> Option<thread::JoinHandle<Result<Vec<u8>, HostError>>> {
    shared.map(|shared| thread::spawn(move || drain_output_shared(&shared)))
}

fn join_drain(
    handle: Option<thread::JoinHandle<Result<Vec<u8>, HostError>>>,
    label: &str,
) -> Result<Vec<u8>, HostError> {
    match handle {
        None => Ok(Vec::new()),
        Some(handle) => match handle.join() {
            Ok(result) => result,
            Err(_) => Err(HostError::host(format!(
                "process {} reader thread panicked",
                label
            ))),
        },
    }
}

fn collect_process_result(
    ctx: &mut dyn HostContext,
    inner: &ProcessInner,
    timeout_ms: Option<u64>,
) -> Result<ProcessResultData, HostError> {
    if let Some(stdin) = &inner.stdin {
        close_input_shared(stdin);
    }
    let stdout_thread = spawn_drain(inner.stdout.clone());
    let stderr_thread = spawn_drain(inner.stderr.clone());
    let wait_result = wait_process(ctx, inner, timeout_ms);
    let stdout_result = join_drain(stdout_thread, "stdout");
    let stderr_result = join_drain(stderr_thread, "stderr");
    let status = wait_result?;
    let stdout = stdout_result?;
    let stderr = stderr_result?;
    Ok(ProcessResultData {
        status,
        stdout,
        stderr,
    })
}

fn process_wait_with_output_fn(
    ctx: &mut dyn HostContext,
    handle: &ProcessHandle,
    args: &[Value],
) -> NativeResult {
    let timeout_ms = if args.is_empty() {
        None
    } else {
        Some(timeout_arg(&args[0], "wait_with_output")?)
    };
    let result = collect_process_result(ctx, &handle.inner, timeout_ms)?;
    Ok(process_result_value(&result))
}

// ---- running commands -----------------------------------------------------

fn run_to_completion(
    ctx: &mut dyn HostContext,
    func: &str,
    label: &str,
    cmd: &mut Command,
    opts: &ParsedOptions,
) -> NativeResult {
    ctx.check_cancelled()?;
    let input = opts.stdin_data.clone();
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate_process_group(cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| HostError::io(format!("{}() cannot run {}: {}", func, label, e)))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let writer = match (stdin, input) {
        (Some(mut pipe), Some(data)) => Some(thread::spawn(move || -> std::io::Result<()> {
            pipe.write_all(&data)?;
            pipe.flush()
        })),
        (Some(_), None) => None,
        _ => None,
    };
    let stdout_reader = stdout.map(|mut reader| {
        thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            Ok(buf)
        })
    });
    let stderr_reader = stderr.map(|mut reader| {
        thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            Ok(buf)
        })
    });

    let mut wait_error: Option<HostError> = None;
    let mut status_data: Option<ProcessStatusData> = None;
    match wait_child(ctx, &mut child, opts.timeout_ms, label) {
        Ok(WaitOutcome::Exited(exit_status, timed_out)) => {
            status_data = Some(status_from_exit(&exit_status, timed_out));
        }
        Ok(WaitOutcome::Cancelled(exit_status, cancelled)) => {
            status_data = Some(status_from_exit(&exit_status, false));
            wait_error = Some(cancelled);
        }
        Err(e) => {
            let _ = kill_and_wait(&mut child, label);
            wait_error = Some(e);
        }
    }

    let writer_result = match writer {
        None => Ok(()),
        Some(handle) => match handle.join() {
            // A child may legitimately exit (or be timed out and killed)
            // without consuming all stdin; a failed write to its closed pipe
            // is not a run failure.
            Ok(Ok(())) | Ok(Err(_)) => Ok(()),
            Err(_) => Err(HostError::host(format!(
                "{}() stdin writer thread panicked",
                func
            ))),
        },
    };
    let stdout_result = match stdout_reader {
        None => Ok(Vec::new()),
        Some(handle) => match handle.join() {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(e)) => Err(HostError::io(format!(
                "{}() cannot read {} stdout: {}",
                func, label, e
            ))),
            Err(_) => Err(HostError::host(format!(
                "{}() stdout reader thread panicked",
                func
            ))),
        },
    };
    let stderr_result = match stderr_reader {
        None => Ok(Vec::new()),
        Some(handle) => match handle.join() {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(e)) => Err(HostError::io(format!(
                "{}() cannot read {} stderr: {}",
                func, label, e
            ))),
            Err(_) => Err(HostError::host(format!(
                "{}() stderr reader thread panicked",
                func
            ))),
        },
    };

    if let Some(error) = wait_error {
        return Err(error);
    }
    let status = status_data
        .ok_or_else(|| HostError::host(format!("{}() process ended without a status", func)))?;
    let stdout = stdout_result?;
    let stderr = stderr_result?;
    writer_result?;
    let result = ProcessResultData {
        status,
        stdout,
        stderr,
    };
    if opts.check {
        check_failure(&result.status, label, opts.timeout_ms)?;
    }
    Ok(process_result_value(&result))
}

fn invocation_parts<'a>(
    func: &str,
    args: &'a [Value],
    program_what: &str,
) -> Result<(&'a str, Option<&'a Value>, Option<&'a Value>), HostError> {
    let program = program_arg(&args[0], func, program_what)?;
    let (positional_args, options) = if args.len() == 1 {
        (None, None)
    } else if args.len() == 2 {
        if matches!(args[1], Value::Map(_)) {
            (None, Some(&args[1]))
        } else {
            (Some(&args[1]), None)
        }
    } else {
        (Some(&args[1]), args.get(2))
    };
    Ok((program, positional_args, options))
}

fn run_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let (program, positional_args, options) = invocation_parts("run", args, "program")?;
    let mut parsed = parse_options("run", options, OptMode::Run, positional_args.is_some())?;
    if let Some(value) = positional_args {
        parsed.args = parse_args("run", value)?;
    }
    let mut cmd = Command::new(program);
    cmd.args(&parsed.args);
    configure_command(&mut cmd, &parsed.common);
    let label = format!("'{}'", program);
    run_to_completion(ctx, "run", &label, &mut cmd, &parsed)
}

fn shell_command(shell_command: &str) -> Command {
    #[cfg(windows)]
    {
        let shell = std::env::var_os("COMSPEC")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "cmd.exe".into());
        let mut cmd = Command::new(shell);
        cmd.arg("/C").arg(shell_command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(shell_command);
        cmd
    }
}

fn shell_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let command_text = program_arg(&args[0], "shell", "command")?;
    let options = if args.len() > 1 { Some(&args[1]) } else { None };
    let parsed = parse_options("shell", options, OptMode::Shell, false)?;
    let mut cmd = shell_command(command_text);
    configure_command(&mut cmd, &parsed.common);
    let label = format!("shell command '{}'", command_text);
    run_to_completion(ctx, "shell", &label, &mut cmd, &parsed)
}

fn spawn_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let (program, positional_args, options) = invocation_parts("spawn", args, "program")?;
    let mut parsed = parse_options("spawn", options, OptMode::Spawn, positional_args.is_some())?;
    if let Some(value) = positional_args {
        parsed.args = parse_args("spawn", value)?;
    }
    ctx.check_cancelled()?;
    let mut cmd = Command::new(program);
    cmd.args(&parsed.args);
    configure_command(&mut cmd, &parsed.common);
    cmd.stdin(stdio_for(parsed.stdin_mode))
        .stdout(stdio_for(parsed.stdout_mode))
        .stderr(stdio_for(parsed.stderr_mode));
    isolate_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| HostError::io(format!("spawn() cannot spawn '{}': {}", program, e)))?;
    let pid = child.id();
    let stdin = child.stdin.take().map(|writer| {
        Arc::new(ProcessInputShared {
            state: Mutex::new(InputState {
                writer: Some(writer),
                closed: false,
            }),
        })
    });
    let stdout = child.stdout.take().map(|reader| {
        Arc::new(ProcessOutputShared {
            label: "stdout",
            state: Mutex::new(OutputState {
                reader: Some(OutputReader::Stdout(reader)),
                closed: false,
                buf: Vec::new(),
                pos: 0,
            }),
        })
    });
    let stderr = child.stderr.take().map(|reader| {
        Arc::new(ProcessOutputShared {
            label: "stderr",
            state: Mutex::new(OutputState {
                reader: Some(OutputReader::Stderr(reader)),
                closed: false,
                buf: Vec::new(),
                pos: 0,
            }),
        })
    });
    let inner = Rc::new(ProcessInner {
        program: program.to_owned(),
        pid,
        state: RefCell::new(ProcessState {
            child: Some(child),
            status: None,
        }),
        stdin,
        stdout,
        stderr,
    });
    process_descriptor()?.wrap(ProcessHandle { inner })
}

// ---- executable lookup ----------------------------------------------------

fn candidate_is_executable(path: &Path) -> bool {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

fn path_has_separator(program: &str) -> bool {
    if program.contains('/') {
        return true;
    }
    #[cfg(windows)]
    {
        program.contains('\\') || program.contains(':')
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn windows_extensions() -> Vec<String> {
    let raw = std::env::var_os("PATHEXT")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let mut extensions: Vec<String> = raw
        .split(';')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .map(|part| {
            if part.starts_with('.') {
                part.to_string()
            } else {
                format!(".{}", part)
            }
        })
        .collect();
    if extensions.is_empty() {
        extensions = vec![
            ".COM".to_string(),
            ".EXE".to_string(),
            ".BAT".to_string(),
            ".CMD".to_string(),
        ];
    }
    extensions
}

fn find_executable_in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // An explicit extension is tried verbatim; a bare name is resolved
        // through PATHEXT (and also tried verbatim as a fallback).
        let has_extension = Path::new(program).extension().is_some();
        if has_extension {
            let path = dir.join(program);
            if candidate_is_executable(&path) {
                return Some(path);
            }
        }
        for extension in windows_extensions() {
            let path = dir.join(format!("{}{}", program, extension));
            if candidate_is_executable(&path) {
                return Some(path);
            }
        }
        if !has_extension {
            let path = dir.join(program);
            if candidate_is_executable(&path) {
                return Some(path);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let path = dir.join(program);
        if candidate_is_executable(&path) {
            Some(path)
        } else {
            None
        }
    }
}

fn find_executable(program: &str) -> Option<PathBuf> {
    if path_has_separator(program) {
        let path = Path::new(program);
        if candidate_is_executable(path) {
            return Some(path.to_path_buf());
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            for extension in windows_extensions() {
                let candidate = PathBuf::from(format!("{}{}", program, extension));
                if candidate_is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = find_executable_in_dir(&dir, program) {
            return Some(found);
        }
    }
    None
}

fn which_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let program = program_arg(&args[0], "which", "program")?;
    match find_executable(program) {
        None => Ok(Value::None),
        Some(path) => match path.into_os_string().into_string() {
            Ok(text) => Ok(Value::str_owned(text)),
            Err(_) => Err(HostError::io("executable path is not valid UTF-8")),
        },
    }
}

fn pid_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(i64::from(std::process::id())))
}

// ---- host descriptors -----------------------------------------------------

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
