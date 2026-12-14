use celeris_core::ast::Stmt;
use celeris_core::{lexer, parser, Value};
use celeris_executor::Interpreter;
use std::io::Write;

/// Run the interactive REPL until EOF or `exit`/`quit`.
pub fn run(version: &str) -> i32 {
    run_with_root(version, None)
}

/// Run the REPL with an explicit project root override (`--root`); without
/// one the project root is the process working directory at startup (§9.7).
pub fn run_with_root(version: &str, root: Option<std::path::PathBuf>) -> i32 {
    println!("celeris {} - type 'exit' to quit, multi-line blocks are joined automatically", version);
    let mut interp = Interpreter::new();
    match root {
        Some(root) => interp.set_project_root(root),
        None => {
            if let Ok(cwd) = std::env::current_dir() {
                interp.set_project_root(cwd);
            }
        }
    }
    let stdin = std::io::stdin();
    let mut buffer = String::new();
    let mut prompt = "celeris> ";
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
            prompt = "celeris> ";
            continue;
        }
        if buffer.trim() == "exit" || buffer.trim() == "quit" {
            return 0;
        }
        match parse_source_full(&buffer) {
            Ok(stmts) => {
                buffer.clear();
                prompt = "celeris> ";
                match interp.run_repl(&stmts) {
                    Ok(Some(value)) if !matches!(value, Value::None) => println!("{}", value.repr()),
                    Ok(_) => {}
                    Err(e) => eprintln!("Error: {}", e),
                }
            }
            Err((msg, is_eof)) => {
                if is_eof {
                    prompt = "... ";
                } else {
                    buffer.clear();
                    prompt = "celeris> ";
                    eprintln!("Error: {}", msg);
                }
            }
        }
    }
}

fn parse_source_full(source: &str) -> Result<Vec<Stmt>, (String, bool)> {
    let tokens = lexer::lex(source).map_err(|e| (e.to_string(), e.is_eof))?;
    parser::parse(tokens).map_err(|e| (e.to_string(), e.is_eof))
}
