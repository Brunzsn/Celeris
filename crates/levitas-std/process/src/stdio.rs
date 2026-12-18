//! Process stdin/stdout/stderr host handles, shared IO state, readers/iterators, and stream operations.

use super::*;

pub(crate) struct InputState {
    pub(crate) writer: Option<ChildStdin>,
    pub(crate) closed: bool,
}

pub(crate) struct ProcessInputShared {
    pub(crate) state: Mutex<InputState>,
}

pub(crate) struct ProcessOutputShared {
    pub(crate) label: &'static str,
    pub(crate) state: Mutex<OutputState>,
}

pub(crate) enum OutputReader {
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

pub(crate) struct OutputState {
    pub(crate) reader: Option<OutputReader>,
    pub(crate) closed: bool,
    pub(crate) buf: Vec<u8>,
    pub(crate) pos: usize,
}

pub(crate) fn lock_input(shared: &ProcessInputShared) -> MutexGuard<'_, InputState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn lock_output(shared: &ProcessOutputShared) -> MutexGuard<'_, OutputState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn input_closed_error() -> HostError {
    HostError::host("process stdin is closed")
}

pub(crate) fn output_closed_error(label: &str) -> HostError {
    HostError::host(format!("process {} is closed", label))
}

pub(crate) fn io_stream_error(op: &str, label: &str, err: std::io::Error) -> HostError {
    HostError::io(format!("cannot {} process {}: {}", op, label, err))
}

pub(crate) fn close_input_shared(shared: &ProcessInputShared) {
    let mut state = lock_input(shared);
    state.closed = true;
    state.writer.take();
}

pub(crate) fn close_output_shared(shared: &ProcessOutputShared) {
    let mut state = lock_output(shared);
    state.closed = true;
    state.reader.take();
    state.buf.clear();
    state.pos = 0;
}

impl OutputState {
    pub(crate) fn read_up_to(&mut self, label: &str, max: Option<usize>) -> Result<Vec<u8>, HostError> {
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

    pub(crate) fn read_line_bytes(&mut self, label: &str) -> Result<Option<Vec<u8>>, HostError> {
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

pub(crate) fn decode_utf8(label: &str, bytes: Vec<u8>) -> Result<String, HostError> {
    String::from_utf8(bytes).map_err(|_| {
        HostError::io(format!(
            "cannot read process {}: stream did not contain valid UTF-8",
            label
        ))
    })
}

pub(crate) fn drain_output_shared(shared: &Arc<ProcessOutputShared>) -> Result<Vec<u8>, HostError> {
    let label = shared.label;
    let mut state = lock_output(shared);
    if state.closed {
        return Ok(Vec::new());
    }
    state.read_up_to(label, None)
}

pub(crate) struct ProcessInputHandle {
    pub(crate) inner: Arc<ProcessInputShared>,
}

pub(crate) struct ProcessOutputHandle {
    pub(crate) inner: Arc<ProcessOutputShared>,
}

pub(crate) struct ProcessLinesIter {
    pub(crate) inner: Arc<ProcessOutputShared>,
}

pub(crate) struct ProcessChunksIter {
    pub(crate) inner: Arc<ProcessOutputShared>,
    pub(crate) size: usize,
}

pub(crate) fn input_display(handle: &ProcessInputHandle) -> String {
    let _ = handle;
    "<process stdin>".to_string()
}

pub(crate) fn output_display(handle: &ProcessOutputHandle) -> String {
    format!("<process {}>", handle.inner.label)
}

pub(crate) fn input_eq(a: &ProcessInputHandle, b: &ProcessInputHandle) -> bool {
    Arc::ptr_eq(&a.inner, &b.inner)
}

pub(crate) fn input_hash(handle: &ProcessInputHandle) -> u64 {
    Arc::as_ptr(&handle.inner) as usize as u64
}

pub(crate) fn output_eq(a: &ProcessOutputHandle, b: &ProcessOutputHandle) -> bool {
    Arc::ptr_eq(&a.inner, &b.inner)
}

pub(crate) fn output_hash(handle: &ProcessOutputHandle) -> u64 {
    Arc::as_ptr(&handle.inner) as usize as u64
}

pub(crate) fn input_write_bytes(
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

pub(crate) fn input_write_text(
    _ctx: &mut dyn HostContext,
    handle: &ProcessInputHandle,
    args: &[Value],
) -> NativeResult {
    let text = string_arg(&args[0], "write_text", "argument")?;
    input_write_bytes(_ctx, handle, text.as_bytes())?;
    Ok(Value::None)
}

pub(crate) fn input_write_bytes_fn(
    _ctx: &mut dyn HostContext,
    handle: &ProcessInputHandle,
    args: &[Value],
) -> NativeResult {
    let data = bytes_arg(&args[0], "write_bytes", "argument")?;
    input_write_bytes(_ctx, handle, data)?;
    Ok(Value::None)
}

pub(crate) fn input_flush(_ctx: &mut dyn HostContext, handle: &ProcessInputHandle, _args: &[Value]) -> NativeResult {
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

pub(crate) fn input_close(handle: &ProcessInputHandle) -> Result<(), HostError> {
    close_input_shared(&handle.inner);
    Ok(())
}

pub(crate) fn output_check_open<'a>(
    state: &'a mut OutputState,
    label: &str,
) -> Result<&'a mut OutputState, HostError> {
    if state.closed {
        return Err(output_closed_error(label));
    }
    Ok(state)
}

pub(crate) fn output_read(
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

pub(crate) fn output_read_bytes(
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

pub(crate) fn output_read_text(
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

pub(crate) fn output_read_line(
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

pub(crate) fn output_lines(
    _ctx: &mut dyn HostContext,
    handle: &ProcessOutputHandle,
    _args: &[Value],
) -> NativeResult {
    lines_descriptor()?.wrap(ProcessLinesIter {
        inner: handle.inner.clone(),
    })
}

pub(crate) fn output_chunks(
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

pub(crate) fn output_close(handle: &ProcessOutputHandle) -> Result<(), HostError> {
    close_output_shared(&handle.inner);
    Ok(())
}

pub(crate) fn lines_step(iter: &ProcessLinesIter) -> Result<Option<Value>, HostError> {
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

pub(crate) fn lines_close(iter: &ProcessLinesIter) -> Result<(), HostError> {
    close_output_shared(&iter.inner);
    Ok(())
}

pub(crate) fn chunks_step(iter: &ProcessChunksIter) -> Result<Option<Value>, HostError> {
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

pub(crate) fn chunks_close(iter: &ProcessChunksIter) -> Result<(), HostError> {
    close_output_shared(&iter.inner);
    Ok(())
}
