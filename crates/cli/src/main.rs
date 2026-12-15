#![forbid(unsafe_code)]

use celeris_core::ast::Stmt;
use celeris_diagnostics::Severity;
use celeris_executor::Interpreter;
use std::path::{Path, PathBuf};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return celeris_repl::run(VERSION);
    }
    match args[0].as_str() {
        "--help" | "-h" => {
            if args.len() > 1 {
                usage_error();
                2
            } else {
                print_help();
                0
            }
        }
        "--version" | "-V" => {
            if args.len() > 1 {
                usage_error();
                2
            } else {
                println!("celeris {}", VERSION);
                0
            }
        }
        "help" => {
            if args.len() > 1 {
                usage_error();
                2
            } else {
                print_help();
                0
            }
        }
        "version" => {
            if args.len() > 1 {
                usage_error();
                2
            } else {
                println!("celeris {}", VERSION);
                0
            }
        }
        "run" => cmd_run(&args[1..]),
        "repl" => cmd_repl(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "lint" => cmd_lint(&args[1..]),
        "test" => cmd_test(&args[1..]),
        "fmt" => cmd_fmt(&args[1..]),
        first if first.starts_with('-') && first != "-" => {
            usage_error();
            2
        }
        first => run_file(Path::new(first), args[1..].to_vec(), None),
    }
}

fn print_help() {
    println!("celeris {} - a small interpreted language (value semantics, copy-on-write)\n", VERSION);
    println!("Usage:");
    println!("  celeris                              start the interactive REPL");
    println!("  celeris <file.cel> [args...]         run a Celeris program");
    println!("  celeris run [--root DIR] [--] <file.cel> [args...]");
    println!("  celeris repl [--root DIR]");
    println!("  celeris check [--root DIR] [paths...]");
    println!("  celeris lint [--root DIR] [paths...]");
    println!("  celeris test [--root DIR] [paths...] [--filter PATTERN]");
    println!("  celeris fmt [--root DIR] [--check] [paths...]");
    println!("  celeris --help | -h");
    println!("  celeris --version | -V");
}

fn usage_error() {
    eprintln!(
        "usage: celeris [run|repl|check|lint|test|fmt] ... | celeris <file.cel> [args...] | --help | --version"
    );
}

fn missing_value(flag: &str) -> i32 {
    eprintln!("error: missing value for '{}'", flag);
    usage_error();
    2
}

fn unknown_option(option: &str) -> i32 {
    eprintln!("error: unknown option '{}'", option);
    usage_error();
    2
}

fn parse_source(source: &str) -> Result<Vec<Stmt>, String> {
    let tokens = celeris_core::lexer::lex(source).map_err(|e| e.to_string())?;
    celeris_core::parser::parse(tokens).map_err(|e| e.to_string())
}

fn run_file(path: &Path, script_args: Vec<String>, root_override: Option<PathBuf>) -> i32 {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: cannot read '{}': {}", path.display(), e);
            return 1;
        }
    };
    let stmts = match parse_source(&source) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}: {}", path.display(), e);
            return 1;
        }
    };
    let mut interp = Interpreter::new();
    // The CLI enables all bundled standard-library modules (SPEC 10.6).
    // Registration is descriptor-only; modules materialize lazily.
    if let Err(e) = interp.register_all_bundled_modules() {
        eprintln!("Error: {}", e);
        return 1;
    }
    interp.set_script_args(script_args);
    if let Some(root) = root_override {
        interp.set_project_root(root);
    }
    let has_imports = stmts.iter().any(|s| matches!(s.kind, celeris_core::ast::StmtKind::Import { .. } | celeris_core::ast::StmtKind::FromImport { .. }));
    let result = if has_imports {
        interp.run_parsed_entry(path, &stmts)
    } else {
        interp.run(&stmts)
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {}", e);
            1
        }
    }
}

fn cmd_run(rest: &[String]) -> i32 {
    let mut file: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut root: Option<PathBuf> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            "--" => {
                i += 1;
                if i >= rest.len() {
                    usage_error();
                    return 2;
                }
                file = Some(rest[i].clone());
                script_args = rest[i + 1..].to_vec();
                break;
            }
            arg if arg.starts_with('-') && arg != "-" => return unknown_option(arg),
            arg => {
                file = Some(arg.to_string());
                script_args = rest[i + 1..].to_vec();
                break;
            }
        }
        i += 1;
    }
    let Some(file) = file else {
        usage_error();
        return 2;
    };
    run_file(Path::new(&file), script_args, root)
}

fn cmd_repl(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            arg => return unknown_option(arg),
        }
        i += 1;
    }
    celeris_repl::run_with_root(VERSION, root)
}

fn resolve_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(root) = explicit {
        return root;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir = Some(cwd.as_path());
        while let Some(d) = dir {
            if d.join("celeris.toml").is_file() {
                return d.to_path_buf();
            }
            dir = d.parent();
        }
        return cwd;
    }
    PathBuf::from(".")
}

fn collect_cel_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name.starts_with('.') || name == "target" {
                continue;
            }
            collect_cel_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("cel") {
            out.push(path);
        }
    }
}

fn collect_test_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name.starts_with('.') || name == "target" {
                continue;
            }
            collect_test_files(&path, out);
        } else if name.ends_with("_test.cel") {
            out.push(path);
        }
    }
}

fn gather_files(paths: &[String], root: &Path, test_only: bool) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    if paths.is_empty() {
        let base = if test_only && root.join("tests").is_dir() {
            root.join("tests")
        } else {
            root.to_path_buf()
        };
        if test_only {
            collect_test_files(&base, &mut out);
        } else {
            collect_cel_files(&base, &mut out);
        }
    } else {
        for raw in paths {
            let path = PathBuf::from(raw);
            if !path.exists() {
                return Err(format!("path does not exist: '{}'", raw));
            }
            if path.is_dir() {
                if test_only {
                    collect_test_files(&path, &mut out);
                } else {
                    collect_cel_files(&path, &mut out);
                }
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn cmd_check(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            "--" => {
                paths.extend(rest[i + 1..].iter().cloned());
                break;
            }
            arg if arg.starts_with('-') && arg != "-" => return unknown_option(arg),
            arg => paths.push(arg.to_string()),
        }
        i += 1;
    }
    let root = resolve_root(root);
    let files = match gather_files(&paths, &root, false) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("error: {}", e);
            return 2;
        }
    };
    let mut failed = false;
    for file in files {
        let display = file.display().to_string();
        let source = match std::fs::read_to_string(&file) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {}", display, e);
                failed = true;
                continue;
            }
        };
        let diagnostics = celeris_check::check_source(&source);
        for diagnostic in &diagnostics {
            eprintln!("{}", diagnostic.render(&display));
        }
        if celeris_check::has_errors(&diagnostics) {
            failed = true;
        }
    }
    if failed { 1 } else { 0 }
}

fn cmd_lint(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut deny_warnings = false;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            "--deny-warnings" => deny_warnings = true,
            "--" => {
                paths.extend(rest[i + 1..].iter().cloned());
                break;
            }
            arg if arg.starts_with('-') && arg != "-" => return unknown_option(arg),
            arg => paths.push(arg.to_string()),
        }
        i += 1;
    }
    let root = resolve_root(root);
    let files = match gather_files(&paths, &root, false) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("error: {}", e);
            return 2;
        }
    };
    let mut failed = false;
    for file in files {
        let display = file.display().to_string();
        let source = match std::fs::read_to_string(&file) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {}", display, e);
                failed = true;
                continue;
            }
        };
        let diagnostics = celeris_lint::lint_source(&source);
        for diagnostic in &diagnostics {
            eprintln!("{}", diagnostic.render(&display));
            if diagnostic.severity == Severity::Error || (deny_warnings && diagnostic.severity == Severity::Warning) {
                failed = true;
            }
        }
    }
    if failed { 1 } else { 0 }
}

fn cmd_test(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut filter: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            "--filter" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--filter");
                }
                filter = Some(rest[i].clone());
            }
            "--" => {
                paths.extend(rest[i + 1..].iter().cloned());
                break;
            }
            arg if arg.starts_with('-') && arg != "-" => return unknown_option(arg),
            arg => paths.push(arg.to_string()),
        }
        i += 1;
    }
    let root = resolve_root(root);
    let files = match gather_files(&paths, &root, true) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("error: {}", e);
            return 2;
        }
    };
    if files.is_empty() {
        eprintln!("error: no tests found");
        return 1;
    }
    let report = celeris_test::run_files(&files, filter.as_deref());
    for outcome in &report.outcomes {
        if outcome.passed {
            println!("ok   {}", outcome.name);
        } else {
            println!("FAIL {}", outcome.name);
            if let Some(error) = &outcome.error {
                eprintln!("     {}", error);
            }
        }
    }
    println!();
    println!("{} passed, {} failed", report.passed(), report.failed());
    if report.total() == 0 || !report.all_passed() { 1 } else { 0 }
}

fn cmd_fmt(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut check_only = false;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                i += 1;
                if i >= rest.len() {
                    return missing_value("--root");
                }
                root = Some(PathBuf::from(&rest[i]));
            }
            "--check" => check_only = true,
            "--" => {
                paths.extend(rest[i + 1..].iter().cloned());
                break;
            }
            arg if arg.starts_with('-') && arg != "-" => return unknown_option(arg),
            arg => paths.push(arg.to_string()),
        }
        i += 1;
    }
    let root = resolve_root(root);
    let files = match gather_files(&paths, &root, false) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("error: {}", e);
            return 2;
        }
    };
    let mut failed = false;
    let mut would_change = false;
    for file in files {
        let display = file.display().to_string();
        let source = match std::fs::read_to_string(&file) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {}", display, e);
                failed = true;
                continue;
            }
        };
        match celeris_fmt::format_source(&source) {
            Ok(formatted) => {
                if formatted != source {
                    if check_only {
                        println!("{}", display);
                        would_change = true;
                    } else if let Err(e) = std::fs::write(&file, formatted) {
                        eprintln!("Error: cannot write '{}': {}", display, e);
                        failed = true;
                    }
                }
            }
            Err(diagnostic) => {
                eprintln!("{}", diagnostic.render(&display));
                failed = true;
            }
        }
    }
    if failed || (check_only && would_change) { 1 } else { 0 }
}
