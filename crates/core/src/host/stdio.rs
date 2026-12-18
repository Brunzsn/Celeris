//! ScriptStdio implementations and process/boxed standard I/O.

/// Configurable standard I/O for a script run (SPEC 10.6): the handles
/// behind the 'print'/'input' builtins, 'std.fs.stderr', and other
/// standard-library I/O. The CLI uses the process handles; embedders may
/// supply in-memory buffers or callbacks instead. The stderr methods have
/// defaults that write to the process standard error so existing custom
/// implementations keep compiling without change.
pub trait ScriptStdio {
    fn read_line(&mut self, buf: &mut String) -> Result<usize, std::io::Error>;
    fn write(&mut self, text: &str) -> Result<(), std::io::Error>;
    fn flush(&mut self) -> Result<(), std::io::Error>;
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        std::io::stderr().write_all(text.as_bytes())
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        std::io::stderr().flush()
    }
}

/// 'ScriptStdio' backed by the process stdin/stdout/stderr (the CLI default).
pub struct ProcessStdio {
    stdin: std::io::Stdin,
    stdout: std::io::Stdout,
    stderr: std::io::Stderr,
}

impl ProcessStdio {
    pub fn new() -> Self {
        ProcessStdio {
            stdin: std::io::stdin(),
            stdout: std::io::stdout(),
            stderr: std::io::stderr(),
        }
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
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stderr.write_all(text.as_bytes())
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        self.stderr.flush()
    }
}

/// 'ScriptStdio' over caller-supplied reader/writer handles. The reader
/// is buffered once for the lifetime of this object, so successive
/// 'read_line' calls never lose buffered input. Standard error is
/// optionally backed by a supplied writer, otherwise the process stderr
/// is used.
pub struct BoxedStdio {
    input: std::io::BufReader<Box<dyn std::io::Read>>,
    output: Box<dyn std::io::Write>,
    error: Option<Box<dyn std::io::Write>>,
}

impl BoxedStdio {
    pub fn new(input: Box<dyn std::io::Read>, output: Box<dyn std::io::Write>) -> Self {
        BoxedStdio { input: std::io::BufReader::new(input), output, error: None }
    }

    /// Supply the standard-error writer for this handle (SPEC 10.6).
    pub fn with_error(mut self, error: Box<dyn std::io::Write>) -> Self {
        self.error = Some(error);
        self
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
    fn write_stderr(&mut self, text: &str) -> Result<(), std::io::Error> {
        use std::io::Write;
        match &mut self.error {
            Some(error) => error.write_all(text.as_bytes()),
            None => std::io::stderr().write_all(text.as_bytes()),
        }
    }
    fn flush_stderr(&mut self) -> Result<(), std::io::Error> {
        use std::io::Write;
        match &mut self.error {
            Some(error) => error.flush(),
            None => std::io::stderr().flush(),
        }
    }
}
