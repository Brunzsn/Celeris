//! Process lifecycle: handles, spawning, waiting/killing, drain threads, run/shell/wait-with-output, and pid.

use super::*;

pub(crate) struct ProcessState {
    pub(crate) child: Option<Child>,
    pub(crate) status: Option<ProcessStatusData>,
}

pub(crate) struct ProcessInner {
    pub(crate) program: String,
    pub(crate) pid: u32,
    pub(crate) state: RefCell<ProcessState>,
    pub(crate) stdin: Option<Arc<ProcessInputShared>>,
    pub(crate) stdout: Option<Arc<ProcessOutputShared>>,
    pub(crate) stderr: Option<Arc<ProcessOutputShared>>,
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

pub(crate) struct ProcessHandle {
    pub(crate) inner: Rc<ProcessInner>,
}

pub(crate) fn process_display(handle: &ProcessHandle) -> String {
    format!("<process {}>", handle.inner.program)
}

pub(crate) fn process_eq(a: &ProcessHandle, b: &ProcessHandle) -> bool {
    Rc::ptr_eq(&a.inner, &b.inner)
}

pub(crate) fn process_hash(handle: &ProcessHandle) -> u64 {
    Rc::as_ptr(&handle.inner) as usize as u64
}

pub(crate) fn process_pid_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    Ok(Value::int(i64::from(handle.inner.pid)))
}

pub(crate) fn process_stdin_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stdin {
        Some(inner) => input_descriptor()?.wrap(ProcessInputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

pub(crate) fn process_stdout_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stdout {
        Some(inner) => output_descriptor()?.wrap(ProcessOutputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

pub(crate) fn process_stderr_prop(_ctx: &mut dyn HostContext, handle: &ProcessHandle) -> NativeResult {
    match &handle.inner.stderr {
        Some(inner) => output_descriptor()?.wrap(ProcessOutputHandle {
            inner: inner.clone(),
        }),
        None => Ok(Value::None),
    }
}

pub(crate) enum WaitOutcome {
    Exited(ExitStatus, bool),
    Cancelled(ExitStatus, HostError),
}

/// Poll the child so timeouts and cooperative cancellation are delivered
/// without blocking indefinitely in an uninterruptible OS wait. Fast exits
/// are observed with a short yield spin; longer waits sleep 1 ms per poll.
pub(crate) fn wait_child(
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

pub(crate) fn wait_process(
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

pub(crate) fn kill_process(inner: &ProcessInner) -> Result<(), HostError> {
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

pub(crate) fn process_wait_fn(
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

pub(crate) fn process_kill_fn(
    _ctx: &mut dyn HostContext,
    handle: &ProcessHandle,
    _args: &[Value],
) -> NativeResult {
    kill_process(&handle.inner)?;
    Ok(Value::None)
}

/// Drain a piped output stream (if any) on a helper thread. Output that was
/// not configured as a pipe yields no bytes.
pub(crate) fn spawn_drain(
    shared: Option<Arc<ProcessOutputShared>>,
) -> Option<thread::JoinHandle<Result<Vec<u8>, HostError>>> {
    shared.map(|shared| thread::spawn(move || drain_output_shared(&shared)))
}

pub(crate) fn join_drain(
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

pub(crate) fn collect_process_result(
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

pub(crate) fn process_wait_with_output_fn(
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

pub(crate) fn run_to_completion(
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

pub(crate) fn invocation_parts<'a>(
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

pub(crate) fn run_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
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

pub(crate) fn shell_command(shell_command: &str) -> Command {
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

pub(crate) fn shell_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let command_text = program_arg(&args[0], "shell", "command")?;
    let options = if args.len() > 1 { Some(&args[1]) } else { None };
    let parsed = parse_options("shell", options, OptMode::Shell, false)?;
    let mut cmd = shell_command(command_text);
    configure_command(&mut cmd, &parsed.common);
    let label = format!("shell command '{}'", command_text);
    run_to_completion(ctx, "shell", &label, &mut cmd, &parsed)
}

pub(crate) fn spawn_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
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

pub(crate) fn pid_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(i64::from(std::process::id())))
}
