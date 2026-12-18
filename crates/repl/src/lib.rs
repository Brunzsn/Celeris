use levitas_core::Value;
use levitas_syntax::ast::Stmt;
use levitas_executor::Interpreter;
use std::io::Write;

/// Run the interactive REPL until EOF or `exit`/`quit`.
pub fn run(version: &str) -> i32 {
    run_with_root(version, None)
}

/// Run the REPL with an explicit project root override (`--root`); without
/// one the project root is the process working directory at startup (§9.7).
pub fn run_with_root(version: &str, root: Option<std::path::PathBuf>) -> i32 {
    run_with_root_plugins(version, root, true)
}

/// Run the REPL with an explicit project root and dynamic native plugin policy
/// (SPEC 10.8: the official CLI enables plugins by default; `--no-plugins`
/// disables resolution against `<project-root>/src/`).
pub fn run_with_root_plugins(version: &str, root: Option<std::path::PathBuf>, plugins_enabled: bool) -> i32 {
    println!("lv {} - type 'exit' to quit, multi-line blocks are joined automatically", version);
    let mut interp = Interpreter::new();
    // The CLI enables all bundled modules (SPEC 10.6), including in the REPL.
    // Lazy std timer driver (SPEC 10.5/13.3): thread starts only when
    // a std.time.sleep wakeup is scheduled; joining happens on drop.
    interp.set_host_async_driver(Some(std::sync::Arc::new(levitas_core::LazyTimerDriver::new())));
    if let Err(e) = interp.register_bundled_modules() {
        eprintln!("Error: {}", e);
        return 1;
    }
    match root {
        Some(root) => interp.set_project_root(root),
        None => {
            if let Ok(cwd) = std::env::current_dir() {
                interp.set_project_root(cwd);
            }
        }
    }
    if plugins_enabled {
        interp.set_dynamic_plugin_loading(true);
        interp.add_plugin_search_dir(std::path::PathBuf::from("src"));
    }
    let stdin = std::io::stdin();
    let mut buffer = String::new();
    let mut prompt = "lv> ";
    loop {
        print!("{}", prompt);
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match stdin.read_line(&mut line) {
            Ok(0) => {
                println!();
                return 0;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("Error: failed to read input: {}", e);
                return 1;
            }
        }
        buffer.push_str(&line);
        if buffer.trim().is_empty() {
            buffer.clear();
            prompt = "lv> ";
            continue;
        }
        if buffer.trim() == "exit" || buffer.trim() == "quit" {
            return 0;
        }
        match parse_source_full(&buffer) {
            Ok(stmts) => {
                buffer.clear();
                prompt = "lv> ";
                match interp.run_repl(&stmts) {
                    Ok(Some(value)) if !matches!(value, Value::None) => println!("{}", value.repr()),
                    Ok(_) => {}
                    Err(e) => eprintln!("Error: {}", e.msg()),
                }
            }
            Err((msg, is_eof)) => {
                if is_eof {
                    prompt = "... ";
                } else {
                    buffer.clear();
                    prompt = "lv> ";
                    eprintln!("Error: {}", msg);
                }
            }
        }
    }
}

fn parse_source_full(source: &str) -> Result<Vec<Stmt>, (String, bool)> {
    levitas_syntax::parse_source(source).map_err(|e| (e.to_string(), e.is_eof))
}

#[cfg(test)]
mod tests {
    use super::parse_source_full;

    /// The REPL prompts for continuation (`... `) exactly when the lex/parse
    /// error is flagged `is_eof`, so these assertions pin that behavior for
    /// formatted strings (deficiency D1).
    #[test]
    fn unterminated_interpolation_at_eof_requests_continuation() {
        let (_, is_eof) = parse_source_full("x = f\"{1 + 2").unwrap_err();
        assert!(is_eof, "EOF inside an interpolation must request continuation");
        let (_, is_eof) = parse_source_full("x = f\"abc").unwrap_err();
        assert!(is_eof, "EOF in literal text must request continuation");
        // EOF inside a nested plain string is also an EOF continuation case.
        let (_, is_eof) = parse_source_full("x = f\"{ \"abc").unwrap_err();
        assert!(is_eof);
    }

    #[test]
    fn unterminated_interpolation_at_closing_quote_does_not_continue() {
        let (_, is_eof) = parse_source_full("x = f\"{1 + 2\"").unwrap_err();
        assert!(!is_eof, "a closing quote is a definite error, not continuation");
        // A complete formatted string parses (no continuation either way).
        assert!(parse_source_full("x = f\"{1 + 2}\"").is_ok());
    }
    #[test]
    fn newline_terminated_statements_and_continuations() {
        assert!(parse_source_full("x = f\"{1 + 2}\"\nprint(x)\n").is_ok());
        assert!(parse_source_full("f\" x \"\n.strip()\n").is_ok());
        let (_, is_eof) = parse_source_full("x = 1 +\n").unwrap_err();
        assert!(is_eof, "trailing operator must request continuation");
        let (_, is_eof) = parse_source_full("a = 1\n+ a\n").unwrap_err();
        assert!(!is_eof, "leading operator is a definite error");
    }}