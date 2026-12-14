#![forbid(unsafe_code)]

mod ast;
mod interpreter;
mod lexer;
mod parser;
mod value;

use interpreter::Interpreter;
use std::io::Write;

const VERSION: &str = "0.1.0";

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    match args.len() {
        1 => repl(),
        2 if args[1] == "--help" || args[1] == "-h" => {
            println!("celeris {} - a small interpreted language (value semantics, copy-on-write)\n", VERSION);
            println!("Usage:");
            println!("  celeris <file.cel> [args...]   run a Celeris program (extra args available via args())");
            println!("  celeris              start the interactive REPL");
            println!("  celeris --version    print the version");
            0
        }
        2 if args[1] == "--version" || args[1] == "-V" => { println!("celeris {}", VERSION); 0 }
        2 => run_file(&args[1], Vec::new()),
        _ if args[1] != "--help" && args[1] != "-h" && args[1] != "--version" && args[1] != "-V" => {
            run_file(&args[1], args[2..].to_vec())
        }
        _ => {
            eprintln!("usage: celeris [file.cel [args...] | --help | --version]");
            2
        }
    }
}

fn parse_source(source: &str) -> Result<Vec<ast::Stmt>, String> {
    let tokens = lexer::lex(source).map_err(|e| e.to_string())?;
    parser::parse(tokens).map_err(|e| e.to_string())
}

fn parse_source_full(source: &str) -> Result<Vec<ast::Stmt>, (String, bool)> {
    let tokens = lexer::lex(source).map_err(|e| (e.to_string(), e.is_eof))?;
    parser::parse(tokens).map_err(|e| (e.to_string(), e.is_eof))
}

fn run_file(path: &str, script_args: Vec<String>) -> i32 {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => { eprintln!("Error: cannot read '{}': {}", path, e); return 1; }
    };
    let stmts = match parse_source(&source) {
        Ok(s) => s,
        Err(e) => { eprintln!("{}: {}", path, e); return 1; }
    };
    let mut interp = Interpreter::new();
    interp.set_script_args(script_args);
    match interp.run(&stmts) {
        Ok(()) => 0,
        Err(e) => { eprintln!("Error: {}", e); 1 }
    }
}

fn repl() -> i32 {
    println!("celeris {} - type 'exit' to quit, multi-line blocks are joined automatically", VERSION);
    let mut interp = Interpreter::new();
    let stdin = std::io::stdin();
    let mut buffer = String::new();
    let mut prompt = "celeris> ";
    loop {
        print!("{}", prompt);
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match stdin.read_line(&mut line) {
            Ok(0) => { println!(); return 0; }
            Ok(_) => {}
            Err(e) => { eprintln!("Error: failed to read input: {}", e); return 1; }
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
                    Ok(Some(value)) if !matches!(value, value::Value::None) => println!("{}", value.repr()),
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
