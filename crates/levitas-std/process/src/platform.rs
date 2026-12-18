//! Command configuration, process-group/tree termination, executable discovery, and platform helpers.

use super::*;

pub(crate) fn configure_command(command: &mut Command, common: &CommonOptions) {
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
pub(crate) fn isolate_process_group(command: &mut Command) {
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
pub(crate) fn kill_process_tree(child: &mut Child) -> std::io::Result<()> {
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
pub(crate) fn kill_and_wait(child: &mut Child, program: &str) -> Result<ExitStatus, HostError> {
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

pub(crate) fn stdio_for(mode: StdioMode) -> Stdio {
    match mode {
        StdioMode::Pipe => Stdio::piped(),
        StdioMode::Inherit => Stdio::inherit(),
        StdioMode::Null => Stdio::null(),
    }
}

pub(crate) fn candidate_is_executable(path: &Path) -> bool {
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

pub(crate) fn path_has_separator(program: &str) -> bool {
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
pub(crate) fn windows_extensions() -> Vec<String> {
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

pub(crate) fn find_executable_in_dir(dir: &Path, program: &str) -> Option<PathBuf> {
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

pub(crate) fn find_executable(program: &str) -> Option<PathBuf> {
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

pub(crate) fn which_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let program = program_arg(&args[0], "which", "program")?;
    match find_executable(program) {
        None => Ok(Value::None),
        Some(path) => match path.into_os_string().into_string() {
            Ok(text) => Ok(Value::str_owned(text)),
            Err(_) => Err(HostError::io("executable path is not valid UTF-8")),
        },
    }
}
