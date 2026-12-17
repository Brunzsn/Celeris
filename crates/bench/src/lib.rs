#![forbid(unsafe_code)]

//! Shared helpers for the internal Levitas criterion benchmark crate.

pub mod cases;
pub mod host;

use levitas_core::host::{HostAsyncDriver, LazyTimerDriver, ScriptStdio};
use levitas_executor::Interpreter;
use levitas_syntax::ast::Stmt;
use std::io;
use std::path::PathBuf;

pub use cases::{script_cases, ScriptCase};

/// Generated source samples used by the front-end (lexer/parser/analysis/
/// compiler) benchmarks.
pub struct Sources {
    pub small: String,
    pub medium: String,
    pub large: String,
    pub grammar: String,
    pub comments: String,
    pub literals: String,
}

pub fn feature_source(repetitions: usize) -> String {
    let mut source = String::from(
        "record Point { x, y }\nenum Shape { Circle { radius }, Rect { width, height }, Empty }\n",
    );
    for i in 0..repetitions {
        source.push_str(&format!(
            r#"
function f{i}(a, b = 1, c = 2) {{
  total = 0
  for k in range(8) {{
    if k % 2 == 0 {{ total += a + b * k }} elif k == 3 {{ total -= c }} else {{ total += 1 }}
  }}
  xs = [1, 2, 3, 4]
  m = {{"a": total, "b": c}}
  text = f"f{i}={{total}}"
  data = b"abc\x00"
  slice = xs[1:3]
  point = Point {{ x: total, y: c }}
  shape = Shape.Circle {{ radius: total }}
  return total + length(xs) + length(m) + length(text) + length(data) + length(slice) + point.x + length(type(shape))
}}
async function af{i}(x) {{
  y = await x
  return y + {i}
}}
"#
        ));
    }
    if repetitions > 0 {
        source.push_str("value = f0(1)\nfuture = af0(value)\nsettled = await future\n");
    }
    source
}

pub fn frontend_sources() -> Sources {
    let mut comments = String::new();
    for i in 0..250 {
        comments.push_str(&format!(
            "// line comment {i}: the quick brown fox\n/* block /* nested */ comment {i} */\nvalue_{i} = {i} + 1\n"
        ));
    }
    let mut literals = String::new();
    for i in 0..200 {
        literals.push_str(&format!(
            "s{i} = \"text {i} \\n \\t \\\" quoted\"\nb{i} = b\"bytes {i} \\x00 \\xff\"\nf{i} = f\"value={i} plus {{{{braces}}}}\"\nn{i} = {i}.5e+2\n"
        ));
    }
    let grammar = String::from(
        r#"
record Point { x, y }
enum Expr { Num { value }, Add { left, right }, Neg { operand } }
function eval_expr(e) {
  return match e {
    Expr.Num { value } => value
    Expr.Add { left, right } => eval_expr(left) + eval_expr(right)
    Expr.Neg { operand } => -eval_expr(operand)
  }
}
function classify(x, low = 0, high = 10) {
  if x < low { return "low" } elif x > high { return "high" } else { return "mid" }
}
function demo(a, b) {
  try {
    p = Point { x: a, y: b }
    m = {"k": [1, 2, 3], "p": p}
    f = (x, y = 2) => x * y + m.k[0]
    xs = [1, 2, 3, 4, 5]
    ys = xs[1:4:1]
    text = f"sum={f(a, b)} p={p.x}"
    data = b"abc\x00\xff"
    if length(text) > 0 and not false { return [p, text, data, ys] }
  } catch e {
    return [e.kind, e.message]
  } finally {
    z = 1
  }
}
tree = Expr.Add { left: Expr.Num { value: 1 }, right: Expr.Neg { operand: Expr.Num { value: 2 } } }
result = [eval_expr(tree), classify(5), demo(1, 2)]
async function later(x) {
  return await x
}
async_id = async x => await x
top = await later(1)
"#,
    );
    Sources {
        small: feature_source(1),
        medium: feature_source(20),
        large: feature_source(200),
        grammar,
        comments,
        literals,
    }
}

/// Directory containing benchmark fixture projects.
pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// Thread-safe silent stdio: EOF input and discarded stdout/stderr. Being
/// `Send` lets benchmark scripts spawn child isolates that inherit it.
struct SinkStdio;

impl ScriptStdio for SinkStdio {
    fn read_line(&mut self, _buf: &mut String) -> io::Result<usize> {
        Ok(0)
    }
    fn write(&mut self, _text: &str) -> io::Result<()> {
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn write_stderr(&mut self, _text: &str) -> io::Result<()> {
        Ok(())
    }
    fn flush_stderr(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Fresh interpreter configured like the CLI (bundled modules enabled, the
/// benchmark host module registered, quiet thread-safe stdio, and a lazy
/// std timer driver for `std.time.sleep`).
///
/// Constructing this is intentionally outside the timed routine in script
/// benchmarks; the script loop itself is what is measured.
pub fn quiet_interpreter(root: Option<&str>) -> Interpreter {
    let mut interp = Interpreter::new();
    interp
        .register_bundled_modules()
        .expect("bundled std modules must register");
    interp
        .register_native_module(host::bench_host_module())
        .expect("bench.host must register");
    interp.set_stdio_send(Box::new(SinkStdio));
    let driver: std::sync::Arc<dyn HostAsyncDriver> =
        std::sync::Arc::new(LazyTimerDriver::new());
    interp.set_host_async_driver(Some(driver));
    if let Some(rel) = root {
        interp.set_project_root(fixtures_dir().join(rel));
    }
    interp
}

/// Parse source, panicking with a readable message on syntax errors.
pub fn parse_program(source: &str) -> Vec<Stmt> {
    levitas_syntax::parse_source(source).unwrap_or_else(|e| {
        panic!("benchmark source failed to parse at {}:{}: {}\n--- source ---\n{}", e.line, e.col, e.message, source)
    })
}

/// Run one script case once in a fresh interpreter.
pub fn run_case(case: &ScriptCase) {
    let stmts = parse_program(case.source);
    let mut interp = quiet_interpreter(case.root);
    interp
        .run_parsed_source(&stmts, case.name)
        .unwrap_or_else(|e| panic!("benchmark '{}' failed: {}\n--- source ---\n{}", case.name, e.msg(), case.source));
}
