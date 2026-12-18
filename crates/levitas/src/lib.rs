#![forbid(unsafe_code)]

//! Public embedding API for the Levitas interpreter (SPEC 10.6).
//!
//! An interpreter is created through 'InterpreterBuilder', which selects
//! bundled standard-library modules (none by default, a subset, or all),
//! registers additional native modules, sets script arguments ('args()'),
//! provides standard I/O for 'print'/'input', and sets the project root
//! for imports. Entry points run a source string or a file, or load a
//! module by name. 'call_function' calls a Levitas function value from
//! Rust. All of this is a thin layer over the executor and the host
//! contract in 'levitas-core'; there are no external dependencies.
//!
//! Async host operations (SPEC 10.6): 'InterpreterBuilder'
//! accepts an optional host async-operation driver/reactor
//! ('host_async_driver'); the executor bridge hands it to pending
//! 'HostOp's and wakes suspended tasks through it. No threads or
//! background work start at build time, and the default (no driver)
//! runs synchronous scripts exactly as before (SPEC 13.3). The
//! std-only 'LazyTimerDriver' backs 'std.time.sleep' and creates its
//! thread only when a sleep is first scheduled.
//!
//! Dynamic native plugins (SPEC 10.8) are disabled by default for embedded
//! interpreters: 'InterpreterBuilder::plugin_search_dir' / 'plugin_search_dirs'
//! append ordered search directories and opt in, while 'dynamic_plugins(bool)'
//! controls the policy explicitly. The official CLI opts in with the
//! project-root-relative 'src' directory.

use levitas_core::error::RuntimeError;
use levitas_syntax::ast::Stmt;
pub use levitas_core::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub use levitas_core::error::IResult;
pub use levitas_core::host::{
    ready_host_op, Arity, AsyncHostMethodFn, AsyncNativeFn, AsyncNativeStart, BoxedHostOp,
    BoxedStdio, Callback, HostAsyncDriver, HostContext, HostDescriptor, HostError, HostType, LazyTimerDriver,
    HostValue, MethodKind, NativeExport, NativeModule, NativeResult, ProcessStdio, ReadyHostOp,
    ScriptStdio,
};
/// Async poll result (SPEC 10.6); also exported as 'Poll'.
pub use levitas_core::host::Poll;
pub use levitas_core::host::{HostOp, HostOpContext, HostWaker, WakeHandler};
pub use levitas_executor::{DedicatedThreadIsolateSpawner, IsolateJoinHandle, IsolateSpawner};
use std::sync::Arc;
pub use levitas_core::value::Number;

/// An uncaught-error report from a run entry point (SPEC 10.6/11.1).
/// Carries the error 'kind', 'message', and source location. Display
/// renders the SPEC 11.1 forms: parse errors as 'PATH: line:col: msg',
/// runtime errors as 'Error: line N: msg' ('Error: msg' for line 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorReport {
    pub kind: String,
    pub message: String,
    pub line: usize,
    pub column: usize,
    pub path: Option<String>,
}

impl ErrorReport {
    pub fn new(
        kind: impl Into<String>,
        message: impl Into<String>,
        line: usize,
        column: usize,
        path: Option<String>,
    ) -> Self {
        ErrorReport {
            kind: kind.into(),
            message: message.into(),
            line,
            column,
            path,
        }
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    pub fn line(&self) -> usize {
        self.line
    }
    pub fn column(&self) -> usize {
        self.column
    }
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// Render as in SPEC 11.1 (file wrapper output for file runs).
    pub fn render(&self) -> String {
        // Lex/parse position errors carry a column; runtime errors
        // whose kind is merely "parse" (e.g. from std.json) have
        // column 0 and render in the runtime 'Error: line N:' form.
        if self.kind == "parse" && self.line > 0 && self.column > 0 {
            format!(
                "{}:{}:{}: {}",
                self.path.as_deref().unwrap_or("<source>"),
                self.line,
                self.column,
                self.message
            )
        } else if self.line > 0 {
            format!("Error: line {}: {}", self.line, self.message)
        } else {
            format!("Error: {}", self.message)
        }
    }

    fn from_runtime(e: RuntimeError) -> Self {
        if e.kind() == "parse" && let Some((path, line, column, message)) = split_parse_prefix(e.msg()) {
            let (kind, _msg, _line) = e.into_parts();
            return ErrorReport {
                kind,
                message,
                line,
                column,
                path: Some(path),
            };
        }
        let (kind, message, line) = e.into_parts();
        ErrorReport {
            kind,
            message,
            line,
            column: 0,
            path: None,
        }
    }
}

impl std::fmt::Display for ErrorReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.render())
    }
}
impl std::error::Error for ErrorReport {}

impl From<RuntimeError> for ErrorReport {
    fn from(e: RuntimeError) -> Self {
        Self::from_runtime(e)
    }
}

/// Split an executor parse-error message of the form
/// 'PATH:line:col: message' (as produced for dependency files during
/// static loading) into its parts. Returns None when the message does
/// not have that shape.
fn split_parse_prefix(msg: &str) -> Option<(String, usize, usize, String)> {
    let bytes = msg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' && i > 0 {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b':' {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > j + 1 && k + 1 < bytes.len() && bytes[k] == b':' && bytes[k + 1] == b' ' {
                    let line: usize = msg[i + 1..j].parse().ok()?;
                    let column: usize = msg[j + 1..k].parse().ok()?;
                    if line > 0 && column > 0 {
                        return Some((
                            msg[..i].to_string(),
                            line,
                            column,
                            msg[k + 2..].to_string(),
                        ));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Which bundled standard-library modules a builder enables
/// (SPEC 10.5/10.6). The bundled registry is extensible: modules
/// register themselves in 'levitas_stdlib::bundled_modules()', and
/// 'All' enables every module currently in the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundledModules {
    /// No bundled modules; only builtins (and any registered native
    /// modules) exist. This is the builder default.
    None,
    /// Every bundled module in the registry.
    All,
    /// Exactly the named bundled modules.
    Subset(Vec<String>),
}

impl BundledModules {
    pub fn subset(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        BundledModules::Subset(names.into_iter().map(|n| n.into()).collect())
    }
}

/// Failure to build an interpreter (unknown bundled module selection,
/// duplicate or invalid native module registration, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildError {
    message: String,
}

impl BuildError {
    pub fn message(&self) -> &str {
        &self.message
    }
}
impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for BuildError {}
impl From<String> for BuildError {
    fn from(message: String) -> Self {
        BuildError { message }
    }
}

/// Descriptors for the bundled 'std.*' modules compiled into this
/// runtime. Registration is lazy: nothing is materialized until a
/// module is both enabled on a builder and imported by a script.
pub fn bundled_modules() -> Vec<NativeModule> {
    levitas_stdlib::bundled_modules()
}

/// Names of the bundled modules available for selection.
pub fn bundled_module_names() -> Vec<String> {
    levitas_stdlib::bundled_module_names()
}

/// Builder for an embedding 'Interpreter' (SPEC 10.6). Capability-based
/// sandboxing: by default no bundled modules are enabled, so with no
/// modules enabled or registered only builtins exist.
pub struct InterpreterBuilder {
    bundled_registry: Vec<NativeModule>,
    bundled: BundledModules,
    native_modules: Vec<NativeModule>,
    script_args: Vec<String>,
    project_root: Option<PathBuf>,
    dynamic_plugins: bool,
    plugin_search_dirs: Vec<PathBuf>,
    input: Option<Box<dyn Read>>,
    output: Option<Box<dyn Write>>,
    error_output: Option<Box<dyn Write>>,
    stdio: Option<Box<dyn ScriptStdio>>,
    thread_safe_stdio: Option<Box<dyn ScriptStdio + Send>>,
    host_async_driver: Option<Arc<dyn HostAsyncDriver>>,
    isolate_spawner: Option<Arc<dyn IsolateSpawner>>,
}

impl Default for InterpreterBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl InterpreterBuilder {
    pub fn new() -> Self {
        InterpreterBuilder {
            bundled_registry: bundled_modules(),
            bundled: BundledModules::None,
            native_modules: Vec::new(),
            script_args: Vec::new(),
            project_root: None,
            dynamic_plugins: false,
            plugin_search_dirs: Vec::new(),
            input: None,
            output: None,
            error_output: None,
            stdio: None,
            thread_safe_stdio: None,
            host_async_driver: None,
            isolate_spawner: None,
        }
    }

    /// Select which bundled standard-library modules are enabled:
    /// none, a subset by name, or all.
    pub fn bundled_modules(mut self, selection: BundledModules) -> Self {
        self.bundled = selection;
        self
    }

    /// Enable one bundled module by name (e.g. 'std.math').
    pub fn enable_bundled_module(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        match &mut self.bundled {
            BundledModules::None => self.bundled = BundledModules::Subset(vec![name]),
            BundledModules::All => {}
            BundledModules::Subset(names) => {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        self
    }

    /// Enable every bundled module in the registry.
    pub fn enable_all_bundled_modules(mut self) -> Self {
        self.bundled = BundledModules::All;
        self
    }

    /// Disable all bundled modules (the default).
    pub fn disable_bundled_modules(mut self) -> Self {
        self.bundled = BundledModules::None;
        self
    }

    /// Add a bundled ('std.*') module descriptor to this builder's
    /// registry. This is the runtime/stdlib integration point (and the
    /// way tests supply bundled-module fixtures); embedder modules go
    /// through 'native_module', which rejects the reserved 'std' name.
    /// Selection by name/'All' then applies to the added descriptor.
    pub fn register_bundled_module(mut self, module: NativeModule) -> Self {
        self.bundled_registry.push(module);
        self
    }

    /// Register an additional native module (host API). Registration is
    /// validated at 'build' time; 'std'/'std.*' names and duplicates
    /// are rejected there.
    pub fn native_module(mut self, module: NativeModule) -> Self {
        self.native_modules.push(module);
        self
    }

    /// Alias for 'native_module'.
    pub fn register_native_module(self, module: NativeModule) -> Self {
        self.native_module(module)
    }

    /// Set the script arguments exposed to the script as 'args()'.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.script_args = args.into_iter().map(|a| a.into()).collect();
        self
    }

    /// Alias for 'args'.
    pub fn script_args(self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args(args)
    }

    /// Set the project root for module imports (SPEC 9.2).
    pub fn project_root(mut self, root: impl AsRef<Path>) -> Self {
        self.project_root = Some(root.as_ref().to_path_buf());
        self
    }

    /// Enable or disable dynamic native plugin loading (SPEC 10.8).
    /// Embedded interpreters disable it by default; import resolution falls
    /// back to plugin search directories only when enabled and a matching
    /// library file is supplied.
    pub fn dynamic_plugins(mut self, enabled: bool) -> Self {
        self.dynamic_plugins = enabled;
        self
    }

    /// Opt in to dynamic native plugin loading (disabled by default).
    pub fn enable_dynamic_plugins(self) -> Self {
        self.dynamic_plugins(true)
    }

    /// Opt out of dynamic native plugin loading.
    pub fn disable_dynamic_plugins(self) -> Self {
        self.dynamic_plugins(false)
    }

    /// Append one ordered plugin search directory and opt in to dynamic
    /// plugin loading. Relative directories resolve against the interpreter's
    /// project root; absolute directories are used as supplied (SPEC 10.8).
    pub fn plugin_search_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.plugin_search_dirs.push(dir.as_ref().to_path_buf());
        self.dynamic_plugins = true;
        self
    }

    /// Append ordered plugin search directories and opt in to dynamic plugin
    /// loading. Relative entries resolve against the project root.
    pub fn plugin_search_dirs<I, P>(mut self, dirs: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        self.plugin_search_dirs.extend(dirs.into_iter().map(|d| d.as_ref().to_path_buf()));
        self.dynamic_plugins = true;
        self
    }

    /// Clear configured plugin search directories (dynamic loading policy is
    /// unchanged).
    pub fn clear_plugin_search_dirs(mut self) -> Self {
        self.plugin_search_dirs.clear();
        self
    }

    /// Provide the standard input handle used by 'input'.
    pub fn input(mut self, reader: impl Read + 'static) -> Self {
        self.input = Some(Box::new(reader));
        self
    }

    /// Provide the standard output handle used by 'print'.
    pub fn output(mut self, writer: impl Write + 'static) -> Self {
        self.output = Some(Box::new(writer));
        self
    }

    /// Provide the standard error handle used by 'std.fs.stderr'
    /// (SPEC 10.6 standard I/O).
    pub fn error_output(mut self, writer: impl Write + 'static) -> Self {
        self.error_output = Some(Box::new(writer));
        self
    }

    /// Provide both standard handles at once (or a fully custom
    /// 'ScriptStdio'). Takes precedence over 'input'/'output'.
    pub fn stdio(mut self, stdio: Box<dyn ScriptStdio>) -> Self {
        self.stdio = Some(stdio);
        self
    }

    /// Provide thread-shareable stdio (SPEC 10.7): shared with child
    /// isolates spawned by scripts, so prints/inputs in children use
    /// the same handles (serialized per call). Takes precedence over
    /// 'stdio'/'input'/'output'.
    pub fn thread_safe_stdio(mut self, stdio: Box<dyn ScriptStdio + Send>) -> Self {
        self.thread_safe_stdio = Some(stdio);
        self
    }

    /// Supply the host async-operation driver/reactor used to drive
    /// pending host operations and wake tasks (SPEC 10.6 embedding
    /// configuration; the CLI/runtime hook for e.g. a lazy timer
    /// driver). The handle is forwarded to the executor; nothing is
    /// polled, spawned, or started at build time. The default is no
    /// driver, which is all synchronous scripts need (SPEC 13.3) and
    /// suffices for operations that complete via their waker or
    /// immediately; timer-backed operations such as 'std.time.sleep'
    /// need a driver such as 'LazyTimerDriver'.
    pub fn host_async_driver(mut self, driver: Arc<dyn HostAsyncDriver>) -> Self {
        self.host_async_driver = Some(driver);
        self
    }

    /// Convenience form of 'host_async_driver' taking the driver by
    /// value instead of as an 'Arc'.
    pub fn with_host_async_driver<D: HostAsyncDriver + 'static>(mut self, driver: D) -> Self {
        self.host_async_driver = Some(Arc::new(driver));
        self
    }

    /// Intercept isolate creation (SPEC 10.6/10.7): supply a spawner
    /// that creates the OS thread for each spawned isolate, may
    /// enforce limits, or may reject creation with a `HostError`
    /// (failing `std.isolate.spawn` atomically). Configuration only:
    /// no thread starts until a script spawns an isolate.
    pub fn isolate_spawner(mut self, spawner: Arc<dyn IsolateSpawner>) -> Self {
        self.isolate_spawner = Some(spawner);
        self
    }

    /// Convenience form taking the spawner by value instead of `Arc`.
    pub fn with_isolate_spawner<S: IsolateSpawner + 'static>(mut self, spawner: S) -> Self {
        self.isolate_spawner = Some(Arc::new(spawner));
        self
    }

    /// Remove a previously supplied isolate spawner (back to the
    /// default dedicated-thread spawner).
    pub fn clear_isolate_spawner(mut self) -> Self {
        self.isolate_spawner = None;
        self
    }

    /// Remove a previously supplied host async driver (back to the
    /// default no-driver configuration).
    pub fn clear_host_async_driver(mut self) -> Self {
        self.host_async_driver = None;
        self
    }

    /// Build the interpreter. Fails when a selected bundled module is
    /// not in the registry, or a native/bundled registration is invalid
    /// or duplicated.
    pub fn build(self) -> Result<Interpreter, BuildError> {
        let mut engine = levitas_executor::Interpreter::new();
        if let Some(root) = &self.project_root {
            engine.set_project_root(root.clone());
        }
        engine.set_script_args(self.script_args);
        let stdio: Box<dyn ScriptStdio> = match self.stdio {
            Some(s) => s,
            None => {
                if self.input.is_some() || self.output.is_some() || self.error_output.is_some() {
                    let input: Box<dyn Read> = match self.input {
                        Some(r) => r,
                        None => Box::new(std::io::stdin()),
                    };
                    let output: Box<dyn Write> = match self.output {
                        Some(w) => w,
                        None => Box::new(std::io::stdout()),
                    };
                    let mut boxed = BoxedStdio::new(input, output);
                    if let Some(error) = self.error_output {
                        boxed = boxed.with_error(error);
                    }
                    Box::new(boxed)
                } else {
                    Box::new(ProcessStdio::new())
                }
            }
        };
        if let Some(thread_safe) = self.thread_safe_stdio {
            engine.set_stdio_send(thread_safe);
        } else {
            engine.set_stdio(stdio);
        }
        engine.set_host_async_driver(self.host_async_driver.clone());
        engine.set_isolate_spawner(self.isolate_spawner.clone());
        engine.set_dynamic_plugin_loading(self.dynamic_plugins);
        engine.set_plugin_search_dirs(self.plugin_search_dirs);

        let enabled: Vec<String> = match &self.bundled {
            BundledModules::None => Vec::new(),
            BundledModules::All => self
                .bundled_registry
                .iter()
                .map(|m| m.name().to_string())
                .collect(),
            BundledModules::Subset(names) => {
                let mut enabled: Vec<String> = Vec::new();
                let available: Vec<&str> = self
                    .bundled_registry
                    .iter()
                    .map(|m| m.name())
                    .collect();
                for name in names {
                    if !available.contains(&name.as_str()) {
                        return Err(BuildError {
                            message: format!(
                                "unknown bundled module '{}' (available: {})",
                                name,
                                if available.is_empty() {
                                    "none".to_string()
                                } else {
                                    available.join(", ")
                                }
                            ),
                        });
                    }
                    if !enabled.contains(name) {
                        enabled.push(name.clone());
                    }
                }
                enabled
            }
        };
        for name in &enabled {
            let module = self
                .bundled_registry
                .iter()
                .find(|m| m.name() == name.as_str())
                .expect("enabled bundled module is in the registry")
                .clone();
            engine.register_bundled_module(module)?;
        }
        for module in self.native_modules {
            engine.register_native_module(module)?;
        }
        Ok(Interpreter { inner: engine })
    }
}

fn parse_with_report(source: &str, display: &str) -> Result<Vec<Stmt>, ErrorReport> {
    levitas_syntax::parse_source(source).map_err(|e| ErrorReport {
        kind: "parse".to_string(),
        message: e.message,
        line: e.line,
        column: e.col,
        path: Some(display.to_string()),
    })
}

/// An embedding interpreter (SPEC 10.6). Created through
/// 'InterpreterBuilder'. Values produced by this interpreter (in
/// particular function values) remember its identity; see
/// 'call_function'.
pub struct Interpreter {
    inner: levitas_executor::Interpreter,
}

impl std::fmt::Debug for Interpreter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interpreter")
            .field("interpreter_id", &self.inner.interpreter_id())
            .finish_non_exhaustive()
    }
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

impl Interpreter {
    pub fn builder() -> InterpreterBuilder {
        InterpreterBuilder::new()
    }

    /// An interpreter with default configuration: no bundled modules,
    /// no native modules, process stdio, current directory as the
    /// project root.
    pub fn new() -> Self {
        InterpreterBuilder::new()
            .build()
            .expect("default interpreter configuration is always valid")
    }

    pub fn interpreter_id(&self) -> u64 {
        self.inner.interpreter_id()
    }

    /// The configured host async-operation driver, if any (default:
    /// none). Surfacing the default here lets embedders/tests verify
    /// configuration without running a script; the executor bridge
    /// hands the driver to pending 'HostOp's.
    pub fn host_async_driver(&self) -> Option<&Arc<dyn HostAsyncDriver>> {
        self.inner.host_async_driver()
    }

    pub fn has_host_async_driver(&self) -> bool {
        self.inner.has_host_async_driver()
    }

    /// The configured isolate spawner intercept, if any (default:
    /// the dedicated-thread spawner is used).
    pub fn isolate_spawner(&self) -> Option<&Arc<dyn IsolateSpawner>> {
        self.inner.isolate_spawner()
    }

    pub fn has_isolate_spawner(&self) -> bool {
        self.inner.has_isolate_spawner()
    }

    pub fn project_root(&self) -> &Path {
        self.inner.project_root()
    }

    /// Run a source string as the entry module in the project-root
    /// environment. Parse errors are reported against '<source>'.
    pub fn run_source(&mut self, source: &str) -> Result<(), ErrorReport> {
        self.run_source_named("<source>", source)
    }

    /// Like 'run_source', naming the source 'name' in diagnostics.
    pub fn run_source_named(&mut self, name: &str, source: &str) -> Result<(), ErrorReport> {
        let stmts = parse_with_report(source, name)?;
        // Every run executes as a fresh entry module in the
        // project-root environment, regardless of whether the source
        // contains imports: entry globals from a previous run do not
        // leak into the next one. (Single-module sources still pay no
        // manifest probes; see the executor entry path.)
        self.inner
            .run_parsed_source(&stmts, name)
            .map_err(ErrorReport::from_runtime)
    }

    /// Run a file as the entry module in the project-root environment
    /// (project-root discovery per SPEC 9.2 unless overridden).
    pub fn run_file(&mut self, path: impl AsRef<Path>) -> Result<(), ErrorReport> {
        let path = path.as_ref();
        let display = path.display().to_string();
        let source = std::fs::read_to_string(path).map_err(|e| ErrorReport {
            kind: "io".to_string(),
            message: format!("cannot read '{}': {}", display, e),
            line: 0,
            column: 0,
            path: Some(display.clone()),
        })?;
        let stmts = parse_with_report(&source, &display)?;
        // Always the entry-module path: the entry file's directory is
        // the project-root fallback for import-free files (no manifest
        // probes, SPEC 9.2), and the result is remembered so follow-up
        // 'load_module' calls resolve under the same root.
        self.inner
            .run_parsed_entry(path, &stmts)
            .map_err(ErrorReport::from_runtime)
    }

    /// Load a module by dotted name, initializing it (and its
    /// dependencies) once, and return its namespace value.
    pub fn load_module(&mut self, name: &str) -> Result<Value, ErrorReport> {
        self.inner
            .load_module_by_name(name)
            .map_err(ErrorReport::from_runtime)
    }

    /// The entry module's binding for 'name', if any.
    pub fn get_global(&self, name: &str) -> Option<Value> {
        self.inner.get_global(name)
    }

    /// Read exported binding 'name' from a module namespace value.
    pub fn get_module_export(&self, module: &Value, name: &str) -> Result<Value, ErrorReport> {
        self.inner
            .module_export(module, name)
            .map_err(ErrorReport::from_runtime)
    }

    /// Call a Levitas function value from Rust with positional
    /// arguments only (SPEC 10.6). Omitted optional parameters take
    /// their defaults; script errors cross the boundary as 'HostError'
    /// with their original kind and message. Calling a value defined
    /// by a different interpreter (including a dropped one) returns a
    /// catchable 'host' error.
    pub fn call_function(&mut self, value: &Value, args: &[Value]) -> NativeResult {
        self.inner.call_function(value, args)
    }

    /// Await and drive a task value from Rust (SPEC 10.6 embedding
    /// API): starts an unstarted task, drives the isolate scheduler
    /// until the task and its owned scope complete, and returns its
    /// result or error as a catchable 'HostError'. Awaiting an
    /// already-completed task returns its cached outcome.
    pub fn await_task(&mut self, task: &Value) -> NativeResult {
        self.inner.await_task(task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_parse_prefix_plain_and_windows_paths() {
        let (path, line, col, msg) =
            split_parse_prefix("/tmp/proj/bad.lv:2:1: expected expression, found ...").unwrap();
        assert_eq!(path, "/tmp/proj/bad.lv");
        assert_eq!((line, col), (2, 1));
        assert_eq!(msg, "expected expression, found ...");
        let (path, line, col, msg) =
            split_parse_prefix(r"C:\proj\bad.lv:12:3: expected ')'").unwrap();
        assert_eq!(path, r"C:\proj\bad.lv");
        assert_eq!((line, col), (12, 3));
        assert_eq!(msg, "expected ')'");
        assert!(split_parse_prefix("module 'a.b' not found (expected x)").is_none());
        assert!(split_parse_prefix("division by zero").is_none());
    }

    #[test]
    fn render_matches_spec_11_1_forms() {
        let parse = ErrorReport::new("parse", "expected expression", 3, 5, Some("main.lv".into()));
        assert_eq!(parse.render(), "main.lv:3:5: expected expression");
        let runtime = ErrorReport::new("zero_division", "division by zero", 2, 0, None);
        assert_eq!(runtime.render(), "Error: line 2: division by zero");
        let line_zero = ErrorReport::new("value", "'return' outside a function", 0, 0, None);
        assert_eq!(line_zero.render(), "Error: 'return' outside a function");
    }
}