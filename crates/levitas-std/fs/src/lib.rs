#![forbid(unsafe_code)]

//! Bundled native module `std.fs` (SPEC 10.5): filesystem access with
//! path helpers, text/binary whole-file operations, directory operations,
//! local file handles, streaming line/chunk iterator host values, and the
//! standard-error output gap. Every filesystem failure is an ordinary
//! catchable error (kind `"io"`); argument errors follow the host API's
//! checked-conversion rules (kind `"type"`/`"value"`). File handles and
//! their iterators are local host values (not transferable across
//! isolates/channels, SPEC 10.6) and release their OS file when the last
//! handle (or an explicit `close()`) drops.

use levitas_core::host::{
    Arity, HostContext, HostDescriptor, HostError, HostType, NativeModule, NativeResult,
};
use levitas_core::value::{Number, Value};
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

fn io_error(op: &str, path: &str, err: std::io::Error) -> HostError {
    HostError::io(format!("{} '{}': {}", op, path, err))
}

fn closed_file_error(path: &str) -> HostError {
    HostError::host(format!("file '{}' is closed", path))
}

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

/// Convert a value under the integer rule (SPEC 5.7): exact integers over
/// the full i64 range and finite integral floats are accepted; other
/// numbers fail `must be an integer`, non-numbers fail
/// `must be a number, got TYPE`. The result must be >= `minimum` and fit
/// in usize.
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

// ---- path helpers ---------------------------------------------------------

/// Valid UTF-8 borrows the caller's slice and copies it once into the
/// result String moved into Value::str; the lossy conversion (one
/// owned String) runs only for non-UTF-8 OS strings. Path components
/// and extensions returned by std borrow the input path, so no
/// intermediate String/Cow copy is needed on the valid path.
fn os_str_value(part: &OsStr) -> Value {
    match part.to_str() {
        Some(text) => Value::str(text),
        None => Value::str_owned(part.to_string_lossy().into_owned()),
    }
}

fn join_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    // One argument: PathBuf::from(arg) round-trips to the identical
    // string, so share the caller's Rc<str> with no allocation.
    if args.len() == 1 {
        string_arg(&args[0], "join", "argument")?;
        return Ok(args[0].clone());
    }
    // Pre-size to an upper bound on the final length: the total input
    // bytes plus one separator byte per push. A push adds at most one
    // separator; an absolute (or Windows prefixed/rooted) component
    // replaces the prefix but its bytes are already counted, so the
    // buffer never reallocates. All pushes keep PathBuf::push
    // semantics exactly (no hand-built joining).
    let mut capacity = args.len().saturating_sub(1);
    for arg in args {
        capacity = capacity.saturating_add(string_arg(arg, "join", "argument")?.len());
    }
    let mut initial = OsString::with_capacity(capacity);
    initial.push(string_arg(&args[0], "join", "argument")?);
    let mut out = PathBuf::from(initial);
    for arg in &args[1..] {
        out.push(string_arg(arg, "join", "argument")?);
    }
    // Every input is a valid-UTF-8 &str and push adds only
    // separators, so into_string succeeds and reuses the PathBuf
    // buffer as a temporary String, which str_owned then copies
    // into the exact-fit Rc<str> box (buffer + box = 2 allocations
    // in total, with no PathBuf growth). The lossy arm is
    // unreachable from &str inputs but preserves the previous
    // lossy behaviour for any non-UTF-8 OS string.
    match out.into_os_string().into_string() {
        Ok(text) => Ok(Value::str_owned(text)),
        Err(os) => Ok(Value::str_owned(os.to_string_lossy().into_owned())),
    }
}

fn basename_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "basename", "argument")?;
    match Path::new(path).components().next_back() {
        Some(Component::Normal(part)) => match part.to_str() {
            // Components borrow subslices of the input &str; equal
            // pointer + length proves the component is the whole
            // input (trailing-separator inputs such as "foo/" differ
            // in length), so the caller's Value can be shared.
            Some(name) if name.as_ptr() == path.as_ptr() && name.len() == path.len() => {
                Ok(args[0].clone())
            }
            Some(name) => Ok(Value::str(name)),
            None => Ok(os_str_value(part)),
        },
        Some(Component::ParentDir) => Ok(Value::str("..")),
        Some(Component::CurDir) => Ok(Value::str(".")),
        _ => Ok(Value::str("")),
    }
}

fn dirname_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "dirname", "argument")?;
    let p = Path::new(path);
    match p.parent() {
        Some(parent) => Ok(os_str_value(parent.as_os_str())),
        None if p.has_root() => Ok(Value::str(path)),
        None => Ok(Value::str("")),
    }
}

fn extension_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "extension", "argument")?;
    match Path::new(path).extension() {
        Some(ext) => Ok(os_str_value(ext)),
        None => Ok(Value::str("")),
    }
}

// ---- whole-file operations ------------------------------------------------

fn read_text_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "read_text", "argument")?;
    let text = std::fs::read_to_string(path)
        .map_err(|e| io_error("cannot read", path, e))?;
    Ok(Value::str_owned(text))
}

fn write_text_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "write_text", "path")?;
    let text = string_arg(&args[1], "write_text", "text")?;
    std::fs::write(path, text.as_bytes()).map_err(|e| io_error("cannot write", path, e))?;
    Ok(Value::None)
}

fn append_text_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "append_text", "path")?;
    let text = string_arg(&args[1], "append_text", "text")?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| io_error("cannot append to", path, e))?;
    file.write_all(text.as_bytes())
        .map_err(|e| io_error("cannot append to", path, e))?;
    Ok(Value::None)
}

fn read_bytes_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "read_bytes", "argument")?;
    let data = std::fs::read(path).map_err(|e| io_error("cannot read", path, e))?;
    Ok(Value::bytes(data))
}

fn write_bytes_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "write_bytes", "path")?;
    let data = bytes_arg(&args[1], "write_bytes", "data")?;
    std::fs::write(path, data).map_err(|e| io_error("cannot write", path, e))?;
    Ok(Value::None)
}

fn append_bytes_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "append_bytes", "path")?;
    let data = bytes_arg(&args[1], "append_bytes", "data")?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| io_error("cannot append to", path, e))?;
    file.write_all(data)
        .map_err(|e| io_error("cannot append to", path, e))?;
    Ok(Value::None)
}

// ---- directory and path operations ---------------------------------------

fn exists_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "exists", "argument")?;
    Ok(Value::Bool(Path::new(path).exists()))
}

fn remove_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "remove", "argument")?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| io_error("cannot remove", path, e))?;
    let result = if metadata.is_dir() {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    };
    result.map_err(|e| io_error("cannot remove", path, e))?;
    Ok(Value::None)
}

fn rename_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let from = string_arg(&args[0], "rename", "from path")?;
    let to = string_arg(&args[1], "rename", "to path")?;
    std::fs::rename(from, to)
        .map_err(|e| HostError::io(format!("cannot rename '{}' to '{}': {}", from, to, e)))?;
    Ok(Value::None)
}

fn list_dir_impl(path: &str, func: &str) -> NativeResult {
    let entries = std::fs::read_dir(path)
        .map_err(|e| HostError::io(format!("{}() cannot list '{}': {}", func, path, e)))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|e| HostError::io(format!("{}() cannot list '{}': {}", func, path, e)))?;
        // file_name() is an owned OsString: into_string reuses its
        // buffer when valid UTF-8; lossy runs only on the fallback.
        names.push(match entry.file_name().into_string() {
            Ok(name) => name,
            Err(os) => os.to_string_lossy().into_owned(),
        });
    }
    names.sort();
    Ok(Value::list(names.into_iter().map(Value::str_owned).collect()))
}

fn list_dir_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "list_dir", "argument")?;
    list_dir_impl(path, "list_dir")
}

fn read_dir_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "read_dir", "argument")?;
    list_dir_impl(path, "read_dir")
}

fn mkdir_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "mkdir", "argument")?;
    std::fs::create_dir(path).map_err(|e| io_error("cannot create directory", path, e))?;
    Ok(Value::None)
}

fn mkdir_all_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "mkdir_all", "argument")?;
    std::fs::create_dir_all(path).map_err(|e| io_error("cannot create directory", path, e))?;
    Ok(Value::None)
}

fn cwd_fn(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    let dir = std::env::current_dir()
        .map_err(|e| HostError::io(format!("cannot get current directory: {}", e)))?;
    // Reuse the current_dir buffer as the result String; the
    // non-UTF-8 error (kind and message) is unchanged.
    match dir.into_os_string().into_string() {
        Ok(text) => Ok(Value::str_owned(text)),
        Err(_) => Err(HostError::io("current directory is not valid UTF-8")),
    }
}

// ---- standard error -------------------------------------------------------

fn stderr_fn(ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let parts: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
    let mut text = parts.join(" ");
    text.push('\n');
    ctx.write_stderr(&text)?;
    ctx.flush_stderr()?;
    Ok(Value::None)
}

// ---- file handles ---------------------------------------------------------

struct ModeFlags {
    readable: bool,
    writable: bool,
    create: bool,
    truncate: bool,
    append: bool,
}

fn parse_mode(mode: &str) -> Option<ModeFlags> {
    let flags = match mode {
        "r" => ModeFlags { readable: true, writable: false, create: false, truncate: false, append: false },
        "w" => ModeFlags { readable: false, writable: true, create: true, truncate: true, append: false },
        "a" => ModeFlags { readable: false, writable: true, create: true, truncate: false, append: true },
        "r+" => ModeFlags { readable: true, writable: true, create: false, truncate: false, append: false },
        "w+" => ModeFlags { readable: true, writable: true, create: true, truncate: true, append: false },
        "a+" => ModeFlags { readable: true, writable: true, create: true, truncate: false, append: true },
        _ => return None,
    };
    Some(flags)
}

struct FileState {
    file: Option<File>,
    readable: bool,
    writable: bool,
    buf: Vec<u8>,
    pos: usize,
}

struct FileInner {
    path: String,
    state: RefCell<FileState>,
}

impl FileInner {
    fn open(path: &str, mode: &str) -> Result<Rc<FileInner>, HostError> {
        let flags = parse_mode(mode)
            .ok_or_else(|| HostError::value(format!("open() invalid mode '{}'", mode)))?;
        let mut options = OpenOptions::new();
        options.read(flags.readable).write(flags.writable);
        if flags.create {
            options.create(true);
        }
        if flags.truncate {
            options.truncate(true);
        }
        if flags.append {
            options.append(true);
        }
        let file = options
            .open(path)
            .map_err(|e| io_error("cannot open", path, e))?;
        Ok(Rc::new(FileInner {
            path: path.to_string(),
            state: RefCell::new(FileState {
                file: Some(file),
                readable: flags.readable,
                writable: flags.writable,
                buf: Vec::new(),
                pos: 0,
            }),
        }))
    }
}

impl FileState {
    fn read_line_bytes(&mut self, path: &str) -> Result<Option<Vec<u8>>, HostError> {
        if self.file.is_none() {
            return Err(closed_file_error(path));
        }
        if !self.readable {
            return Err(HostError::io(format!("file '{}' is not open for reading", path)));
        }
        let mut line = Vec::new();
        loop {
            if self.pos >= self.buf.len() {
                self.buf.clear();
                self.pos = 0;
                let mut chunk = [0u8; 8192];
                let n = match self.file.as_mut() {
                    Some(file) => file
                        .read(&mut chunk)
                        .map_err(|e| io_error("cannot read", path, e))?,
                    None => return Err(closed_file_error(path)),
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

    fn read_up_to(&mut self, path: &str, max: Option<usize>) -> Result<Vec<u8>, HostError> {
        if self.file.is_none() {
            return Err(closed_file_error(path));
        }
        if !self.readable {
            return Err(HostError::io(format!("file '{}' is not open for reading", path)));
        }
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
        let file = match self.file.as_mut() {
            Some(file) => file,
            None => return Err(closed_file_error(path)),
        };
        match want {
            None => {
                file.read_to_end(&mut out)
                    .map_err(|e| io_error("cannot read", path, e))?;
            }
            Some(mut left) => {
                let mut chunk = [0u8; 8192];
                while left > 0 {
                    let want_now = left.min(chunk.len());
                    let n = file
                        .read(&mut chunk[..want_now])
                        .map_err(|e| io_error("cannot read", path, e))?;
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

    fn write_all_bytes(&mut self, path: &str, data: &[u8]) -> Result<(), HostError> {
        if self.file.is_none() {
            return Err(closed_file_error(path));
        }
        if !self.writable {
            return Err(HostError::io(format!("file '{}' is not open for writing", path)));
        }
        let unread = self.buf.len() - self.pos;
        if unread > 0 {
            if let Some(file) = self.file.as_mut() {
                file.seek(SeekFrom::Current(-(unread as i64)))
                    .map_err(|e| io_error("cannot write", path, e))?;
            }
        }
        self.buf.clear();
        self.pos = 0;
        let file = match self.file.as_mut() {
            Some(file) => file,
            None => return Err(closed_file_error(path)),
        };
        file.write_all(data)
            .map_err(|e| io_error("cannot write", path, e))?;
        Ok(())
    }

    fn flush_file(&mut self, path: &str) -> Result<(), HostError> {
        let file = match self.file.as_mut() {
            Some(file) => file,
            None => return Err(closed_file_error(path)),
        };
        file.flush().map_err(|e| io_error("cannot flush", path, e))
    }
}

fn close_inner(inner: &FileInner) -> Result<(), HostError> {
    let mut state = inner.state.borrow_mut();
    if let Some(file) = state.file.take() {
        drop(file);
    }
    state.buf.clear();
    state.pos = 0;
    Ok(())
}

fn decode_utf8(path: &str, bytes: Vec<u8>) -> Result<String, HostError> {
    String::from_utf8(bytes).map_err(|_| {
        HostError::io(format!(
            "cannot read '{}': stream did not contain valid UTF-8",
            path
        ))
    })
}

struct FileHandle {
    inner: Rc<FileInner>,
}

fn file_display(file: &FileHandle) -> String {
    format!("<file {}>", file.inner.path)
}

fn file_path_prop(_ctx: &mut dyn HostContext, file: &FileHandle) -> NativeResult {
    Ok(Value::str(&file.inner.path))
}

fn file_read(_ctx: &mut dyn HostContext, file: &FileHandle, args: &[Value]) -> NativeResult {
    let max = if args.is_empty() {
        None
    } else {
        Some(integer_arg(&args[0], "read", "count", 0)?)
    };
    let mut state = file.inner.state.borrow_mut();
    let bytes = state.read_up_to(&file.inner.path, max)?;
    drop(state);
    Ok(Value::bytes(bytes))
}

fn file_read_text(_ctx: &mut dyn HostContext, file: &FileHandle, _args: &[Value]) -> NativeResult {
    let mut state = file.inner.state.borrow_mut();
    let bytes = state.read_up_to(&file.inner.path, None)?;
    drop(state);
    let text = decode_utf8(&file.inner.path, bytes)?;
    Ok(Value::str_owned(text))
}

fn file_read_bytes(_ctx: &mut dyn HostContext, file: &FileHandle, _args: &[Value]) -> NativeResult {
    let mut state = file.inner.state.borrow_mut();
    let bytes = state.read_up_to(&file.inner.path, None)?;
    drop(state);
    Ok(Value::bytes(bytes))
}

fn file_read_line(_ctx: &mut dyn HostContext, file: &FileHandle, _args: &[Value]) -> NativeResult {
    let mut state = file.inner.state.borrow_mut();
    let line = state.read_line_bytes(&file.inner.path)?;
    drop(state);
    match line {
        Some(bytes) => Ok(Value::str_owned(decode_utf8(&file.inner.path, bytes)?)),
        None => Ok(Value::None),
    }
}

fn file_write_text(_ctx: &mut dyn HostContext, file: &FileHandle, args: &[Value]) -> NativeResult {
    let text = string_arg(&args[0], "write_text", "argument")?;
    let mut state = file.inner.state.borrow_mut();
    state.write_all_bytes(&file.inner.path, text.as_bytes())?;
    Ok(Value::None)
}

fn file_write_bytes(_ctx: &mut dyn HostContext, file: &FileHandle, args: &[Value]) -> NativeResult {
    let data = bytes_arg(&args[0], "write_bytes", "argument")?.to_vec();
    let mut state = file.inner.state.borrow_mut();
    state.write_all_bytes(&file.inner.path, &data)?;
    Ok(Value::None)
}

fn file_flush(_ctx: &mut dyn HostContext, file: &FileHandle, _args: &[Value]) -> NativeResult {
    let mut state = file.inner.state.borrow_mut();
    state.flush_file(&file.inner.path)?;
    Ok(Value::None)
}

fn file_lines(_ctx: &mut dyn HostContext, file: &FileHandle, _args: &[Value]) -> NativeResult {
    lines_descriptor()?.wrap(LinesIter {
        inner: file.inner.clone(),
    })
}

fn file_chunks(_ctx: &mut dyn HostContext, file: &FileHandle, args: &[Value]) -> NativeResult {
    let size = integer_arg(&args[0], "chunks", "size", 1)?;
    chunks_descriptor()?.wrap(ChunksIter {
        inner: file.inner.clone(),
        size,
    })
}

fn file_close(file: &FileHandle) -> Result<(), HostError> {
    close_inner(&file.inner)
}

// ---- streaming iterators --------------------------------------------------

struct LinesIter {
    inner: Rc<FileInner>,
}

struct ChunksIter {
    inner: Rc<FileInner>,
    size: usize,
}

fn lines_step(iter: &LinesIter) -> Result<Option<Value>, HostError> {
    let mut state = iter.inner.state.borrow_mut();
    let line = state.read_line_bytes(&iter.inner.path)?;
    drop(state);
    match line {
        Some(bytes) => Ok(Some(Value::str_owned(decode_utf8(&iter.inner.path, bytes)?))),
        None => Ok(None),
    }
}

fn lines_close(iter: &LinesIter) -> Result<(), HostError> {
    close_inner(&iter.inner)
}

fn chunks_step(iter: &ChunksIter) -> Result<Option<Value>, HostError> {
    let mut state = iter.inner.state.borrow_mut();
    let bytes = state.read_up_to(&iter.inner.path, Some(iter.size))?;
    drop(state);
    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::bytes(bytes)))
    }
}

fn chunks_close(iter: &ChunksIter) -> Result<(), HostError> {
    close_inner(&iter.inner)
}

// ---- host descriptors -----------------------------------------------------

fn build_file_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<FileHandle>::new("file")
        .display(file_display)
        .property("path", file_path_prop)
        .mutating_method("read", Arity::Range(0, Some(1)), file_read)
        .mutating_method("read_text", Arity::Exact(0), file_read_text)
        .mutating_method("read_bytes", Arity::Exact(0), file_read_bytes)
        .mutating_method("read_line", Arity::Exact(0), file_read_line)
        .mutating_method("write_text", Arity::Exact(1), file_write_text)
        .mutating_method("write_bytes", Arity::Exact(1), file_write_bytes)
        .mutating_method("flush", Arity::Exact(0), file_flush)
        .mutating_method("lines", Arity::Exact(0), file_lines)
        .mutating_method("chunks", Arity::Exact(1), file_chunks)
        .close(file_close)
        .build()
}

fn build_lines_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<LinesIter>::new("lines")
        .iterator(lines_step)
        .close(lines_close)
        .build()
}

fn build_chunks_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    HostType::<ChunksIter>::new("chunks")
        .iterator(chunks_step)
        .close(chunks_close)
        .build()
}

fn file_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_file_descriptor()
}

fn lines_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_lines_descriptor()
}

fn chunks_descriptor() -> Result<Rc<HostDescriptor>, HostError> {
    build_chunks_descriptor()
}

// ---- module exports -------------------------------------------------------

fn open_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "open", "argument")?;
    let mode = if args.len() > 1 {
        string_arg(&args[1], "open", "mode")?
    } else {
        "r"
    };
    let inner = FileInner::open(path, mode)?;
    file_descriptor()?.wrap(FileHandle { inner })
}

fn lines_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "lines", "argument")?;
    let inner = FileInner::open(path, "r")?;
    lines_descriptor()?.wrap(LinesIter { inner })
}

fn chunks_fn(_ctx: &mut dyn HostContext, args: &[Value]) -> NativeResult {
    let path = string_arg(&args[0], "chunks", "argument")?;
    let size = integer_arg(&args[1], "chunks", "size", 1)?;
    let inner = FileInner::open(path, "r")?;
    chunks_descriptor()?.wrap(ChunksIter { inner, size })
}

pub fn std_fs_module() -> NativeModule {
    let file_desc = build_file_descriptor().expect("std.fs file host descriptor must be valid");
    let lines_desc = build_lines_descriptor().expect("std.fs lines host descriptor must be valid");
    let chunks_desc =
        build_chunks_descriptor().expect("std.fs chunks host descriptor must be valid");
    NativeModule::new("std.fs")
        .function("join", Arity::Range(1, None), join_fn)
        .function("basename", Arity::Exact(1), basename_fn)
        .function("dirname", Arity::Exact(1), dirname_fn)
        .function("extension", Arity::Exact(1), extension_fn)
        .function("read_text", Arity::Exact(1), read_text_fn)
        .function("write_text", Arity::Exact(2), write_text_fn)
        .function("append_text", Arity::Exact(2), append_text_fn)
        .function("read_bytes", Arity::Exact(1), read_bytes_fn)
        .function("write_bytes", Arity::Exact(2), write_bytes_fn)
        .function("append_bytes", Arity::Exact(2), append_bytes_fn)
        .function("exists", Arity::Exact(1), exists_fn)
        .function("remove", Arity::Exact(1), remove_fn)
        .function("rename", Arity::Exact(2), rename_fn)
        .function("list_dir", Arity::Exact(1), list_dir_fn)
        .function("read_dir", Arity::Exact(1), read_dir_fn)
        .function("mkdir", Arity::Exact(1), mkdir_fn)
        .function("mkdir_all", Arity::Exact(1), mkdir_all_fn)
        .function("cwd", Arity::Exact(0), cwd_fn)
        .function("open", Arity::Range(1, Some(2)), open_fn)
        .function("lines", Arity::Exact(1), lines_fn)
        .function("chunks", Arity::Exact(2), chunks_fn)
        .function("stderr", Arity::Any, stderr_fn)
        .host_type(file_desc)
        .host_type(lines_desc)
        .host_type(chunks_desc)
}
