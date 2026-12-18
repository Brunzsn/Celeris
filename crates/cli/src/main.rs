#![forbid(unsafe_code)]

use levitas_diagnostics::{Severity, SourceMap};
use std::path::{Path, PathBuf};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return levitas_repl::run(VERSION);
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
                println!("lv {}", VERSION);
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
                println!("lv {}", VERSION);
                0
            }
        }
        "run" => cmd_run(&args[1..]),
        "repl" => cmd_repl(&args[1..]),
        "lint" => cmd_lint(&args[1..]),
        "test" => cmd_test(&args[1..]),
        "fmt" => cmd_fmt(&args[1..]),
        "disasm" => cmd_disasm(&args[1..]),
        "--no-plugins" => {
            if args.len() < 2 {
                usage_error();
                2
            } else {
                run_file(Path::new(&args[1]), args[2..].to_vec(), None, false)
            }
        }
        first if first.starts_with('-') && first != "-" => {
            usage_error();
            2
        }
        first => run_file(Path::new(first), args[1..].to_vec(), None, true),
    }
}

fn print_help() {
    println!("lv {} - a small interpreted language (value semantics, copy-on-write)\n", VERSION);
    println!("Usage:");
    println!("  lv                                   start the interactive REPL");
    println!("  lv [--no-plugins] <file.lv> [args...] run a Levitas program");
    println!("  lv run [--root DIR] [--no-plugins] [--] <file.lv> [args...]");
    println!("  lv repl [--root DIR] [--no-plugins]");
    println!("  lv lint [--root DIR] [paths...]");
    println!("  lv test [--root DIR] [--no-plugins] [paths...] [--filter PATTERN]");
    println!("  lv fmt [--root DIR] [--check] [paths...]");
    println!("  lv disasm [--root DIR] [paths...] (diagnostic bytecode dump)");
    println!("  lv --help | -h");
    println!("  lv --version | -V");
}

fn usage_error() {
    eprintln!(
        "usage: lv [--no-plugins] <file.lv> [args...] | lv [run|repl|lint|test|fmt|disasm] ... | --help | --version"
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

fn run_file(path: &Path, script_args: Vec<String>, root_override: Option<PathBuf>, plugins_enabled: bool) -> i32 {
    // The CLI is an embedder of the public 'levitas' crate: it enables
    // every bundled module (via the stdlib bundled registry), passes
    // script arguments and the project root through
    // the builder, and renders uncaught errors as in SPEC 11.1 via the
    // embedding error report.
    let mut builder = levitas::Interpreter::builder()
        .enable_all_bundled_modules()
        // Lazy std timer driver (SPEC 10.5/13.3): creates its thread only
        // when a std.time.sleep (or other timer wakeup) is scheduled.
        .host_async_driver(std::sync::Arc::new(levitas::LazyTimerDriver::new()))
        .args(script_args);
    if plugins_enabled {
        // Official CLI default (SPEC 10.8): dynamic plugins resolve from
        // <project-root>/src/ (relative search dir resolved at lookup time).
        builder = builder.plugin_search_dir("src");
    } else {
        builder = builder.disable_dynamic_plugins();
    }
    if let Some(root) = root_override {
        builder = builder.project_root(root);
    }
    let mut interp = match builder.build() {
        Ok(interp) => interp,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 1;
        }
    };
    match interp.run_file(path) {
        Ok(()) => 0,
        Err(report) => {
            eprintln!("{}", report);
            1
        }
    }
}

fn cmd_run(rest: &[String]) -> i32 {
    let mut file: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut root: Option<PathBuf> = None;
    let mut plugins_enabled = true;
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
            "--no-plugins" => plugins_enabled = false,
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
    run_file(Path::new(&file), script_args, root, plugins_enabled)
}

fn cmd_repl(rest: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut plugins_enabled = true;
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
            "--no-plugins" => plugins_enabled = false,
            arg => return unknown_option(arg),
        }
        i += 1;
    }
    levitas_repl::run_with_root_plugins(VERSION, root, plugins_enabled)
}

fn resolve_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(root) = explicit {
        return root;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir = Some(cwd.as_path());
        while let Some(d) = dir {
            if d.join("levitas.toml").is_file() {
                return d.to_path_buf();
            }
            dir = d.parent();
        }
        return cwd;
    }
    PathBuf::from(".")
}

fn collect_lv_files(root: &Path, out: &mut Vec<PathBuf>) {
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
            collect_lv_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("lv") {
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
        } else if name.ends_with("_test.lv") {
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
            collect_lv_files(&base, &mut out);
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
                    collect_lv_files(&path, &mut out);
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

fn cmd_disasm(rest: &[String]) -> i32 {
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
    if paths.is_empty() {
        eprintln!("error: disasm needs at least one file");
        usage_error();
        return 2;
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
    for (file_idx, file) in files.iter().enumerate() {
        let display = file.display().to_string();
        let source = match std::fs::read_to_string(file) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("Error: cannot read '{}': {}", display, e);
                failed = true;
                continue;
            }
        };
        let stmts = match levitas_syntax::parse_source(&source) {
            Ok(stmts) => stmts,
            Err(e) => {
                eprintln!("error: {}:{}", display, e);
                failed = true;
                continue;
            }
        };
        let (protos, globals) =
            match levitas_executor::vm::disasm::compile_for_disassembly(&stmts) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {}: {}", display, e);
                    failed = true;
                    continue;
                }
            };
        if files.len() > 1 {
            if file_idx > 0 {
                println!();
            }
            println!("// ==== {} ====", display);
        }
        print!(
            "{}",
            levitas_executor::vm::disasm::disassemble_protos(&protos, &globals)
        );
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
        let source_map = SourceMap::new(&source);
        let diagnostics = levitas_lint::lint_source(&source);
        for diagnostic in &diagnostics {
            eprintln!("{}", diagnostic.render(&display, &source_map));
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
    let mut plugins_enabled = true;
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
            "--no-plugins" => plugins_enabled = false,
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
    let report = levitas_test::run_files_with_root_plugins(&files, filter.as_deref(), Some(&root), plugins_enabled);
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
        let source_map = SourceMap::new(&source);
        match levitas_fmt::format_source(&source) {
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
                eprintln!("{}", diagnostic.render(&display, &source_map));
                failed = true;
            }
        }
    }
    if failed || (check_only && would_change) { 1 } else { 0 }
}
