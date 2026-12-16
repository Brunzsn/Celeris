//! lang-bench: median cold-start / runtime / peak-memory comparison
//! of the same algorithms implemented in Python, Bun (TypeScript) and Levitas.
//!
//! Cold start is measured separately on each runtime's `coldstart/startup.*`
//! script: median time from process spawn to the first printed line, after
//! typical initial setup (standard-library imports, constants, helper and
//! type definitions, and parsing a small config). It is a time-to-first-print
//! metric, not process exit time, and the startup script does real work before
//! printing rather than being empty or a bare print.
//!
//! Method: `--warmup` untimed end-to-end runs first (hot OS/loader caches),
//! then `--runs` timed fresh-process repetitions; reported end-to-end and
//! peak-memory numbers are medians across those repetitions. Separately,
//! each script's in-process `--warm` mode does its own warm-up calls and
//! then times repeated calls (at least 30 iterations and 300ms, capped at
//! 1000 iterations / 3000ms), reporting the median iteration time as
//! `warm_ms`, which excludes interpreter startup entirely.
//! Stdout of every run is compared across runtimes; a disagreement or a
//! non-zero exit makes the harness exit non-zero.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Runtime {
    Python,
    Bun,
    Levitas,
}

impl Runtime {
    fn label(self) -> &'static str {
        match self {
            Runtime::Python => "Python",
            Runtime::Bun => "Bun",
            Runtime::Levitas => "Levitas",
        }
    }
    fn ext(self) -> &'static str {
        match self {
            Runtime::Python => "py",
            Runtime::Bun => "ts",
            Runtime::Levitas => "lv",
        }
    }
    fn command(self, exe: &Path, script: &Path, extra: &[&str]) -> (PathBuf, Vec<PathBuf>) {
        let mut args: Vec<PathBuf> = match self {
            Runtime::Python | Runtime::Levitas => vec![script.to_path_buf()],
            Runtime::Bun => vec![PathBuf::from("run"), script.to_path_buf()],
        };
        args.extend(extra.iter().map(PathBuf::from));
        (exe.to_path_buf(), args)
    }
}

#[derive(Debug, Default)]
struct Config {
    runs: usize,
    warmup: usize,
    warm_runs: usize,
    warm: bool,
    filter: Option<String>,
    bench_dir: Option<PathBuf>,
    python: Option<PathBuf>,
    bun: Option<PathBuf>,
    lv: Option<PathBuf>,
    list: bool,
}

const USAGE: &str = "\
lang-bench — median cold-start / time / peak-memory benchmark

Usage: lang-bench [OPTIONS]

Options:
  --runs <n>         timed end-to-end repetitions per algorithm (default 5)
  --warmup <n>       untimed warm-up process runs before timed ones (default 2)
  --warm-runs <n>    in-process warm benchmark runs per algorithm (default 1)
  --no-warm          skip the in-process warm benchmark (warm_ms column)
  --filter <text>    only run algorithms whose name contains <text>
  --list             list detected runtimes and algorithms, then exit
  --python <path>    Python executable (default: python / python3 from PATH)
  --bun <path>       Bun executable (default: bun from PATH)
  --lv <path>        Levitas executable (default: repo target/release,
                     then target/debug, then PATH)
  --bench-dir <path> directory containing algorithms/ and coldstart/
  -h, --help         show this help

Examples:
  cargo run --release -p lang-bench
  cargo run --release -p lang-bench -- --runs 9 --filter sieve
";

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", USAGE);
        return 0;
    }
    let config = match parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}\n\n{}", e, USAGE);
            return 2;
        }
    };
    match execute(&config) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {}", e);
            2
        }
    }
}

fn parse_args(args: &[String]) -> Result<Config, String> {
    let mut config = Config { runs: 5, warmup: 2, warm_runs: 1, warm: true, ..Default::default() };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let take_value = |name: &str, i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("missing value for {}", name))
        };
        match arg.as_str() {
            "--runs" => {
                let v = take_value("--runs", &mut i)?;
                config.runs = v.parse::<usize>().map_err(|_| format!("--runs expects a number, got '{}'", v))?;
                if config.runs == 0 {
                    return Err("--runs must be at least 1".to_string());
                }
            }
            "--warmup" => {
                let v = take_value("--warmup", &mut i)?;
                config.warmup = v.parse::<usize>().map_err(|_| format!("--warmup expects a number, got '{}'", v))?;
            }
            "--warm-runs" => {
                let v = take_value("--warm-runs", &mut i)?;
                config.warm_runs = v.parse::<usize>().map_err(|_| format!("--warm-runs expects a number, got '{}'", v))?;
                if config.warm_runs == 0 {
                    return Err("--warm-runs must be at least 1".to_string());
                }
            }
            "--no-warm" => config.warm = false,
            "--filter" => config.filter = Some(take_value("--filter", &mut i)?),
            "--list" => config.list = true,
            "--python" => config.python = Some(PathBuf::from(take_value("--python", &mut i)?)),
            "--bun" => config.bun = Some(PathBuf::from(take_value("--bun", &mut i)?)),
            "--lv" => config.lv = Some(PathBuf::from(take_value("--lv", &mut i)?)),
            "--bench-dir" => config.bench_dir = Some(PathBuf::from(take_value("--bench-dir", &mut i)?)),
            other => return Err(format!("unknown argument '{}'", other)),
        }
        i += 1;
    }
    Ok(config)
}

fn execute(config: &Config) -> Result<i32, String> {
    let bench_dir = find_bench_dir(config.bench_dir.as_deref())?;
    let algorithms = discover_algorithms(&bench_dir, config.filter.as_deref())?;
    if algorithms.is_empty() {
        return Err("no algorithms found (check --bench-dir / --filter)".to_string());
    }

    let runtimes: Vec<(Runtime, PathBuf)> = [
        (Runtime::Python, resolve_python(config)),
        (Runtime::Bun, resolve_bun(config)),
        (Runtime::Levitas, resolve_lv(config, &bench_dir)),
    ]
    .into_iter()
    .filter_map(|(kind, exe)| exe.map(|p| (kind, p)))
    .collect();

    println!("bench dir : {}", display_path(&bench_dir));
    println!("runs      : {} timed end-to-end repetitions (medians reported)", config.runs);
    println!("warmup    : {} untimed process runs per algorithm/runtime before timing", config.warmup);
    println!("cold      : median spawn-to-first-print time of coldstart/startup.<ext> after typical setup");
    if config.warm {
        println!("warm      : {} in-process warm run(s) per algorithm/runtime (script-internal median)", config.warm_runs);
    }
    for (kind, exe) in &runtimes {
        println!("{:<10}: {}", kind.label(), display_path(exe));
    }
    for kind in [Runtime::Python, Runtime::Bun, Runtime::Levitas] {
        if !runtimes.iter().any(|(k, _)| *k == kind) {
            println!("{:<10}: not found, skipped", kind.label());
        }
    }
    println!("algorithms: {}", algorithms.join(", "));
    if config.list {
        return Ok(0);
    }
    if runtimes.is_empty() {
        return Err("no runtimes found (python / bun / lv)".to_string());
    }

    // Cold start: median process spawn-to-first-print time of a startup
    // script that performs typical initial setup before printing.
    let mut cold_start: HashMap<Runtime, Option<f64>> = HashMap::new();
    let mut startup_outputs: BTreeSet<String> = BTreeSet::new();
    let mut startup_failed = false;
    for (kind, exe) in &runtimes {
        let script = bench_dir.join("coldstart").join(format!("startup.{}", kind.ext()));
        if !script.is_file() {
            startup_failed = true;
            eprintln!("error: missing cold-start script {}", display_path(&script));
            cold_start.insert(*kind, None);
            continue;
        }
        // Warm the OS loader/caches first; "cold" here means a fresh
        // interpreter process, not a cold operating-system cache.
        for _ in 0..config.warmup {
            let _ = run_once(kind, exe, &script, &[]);
        }
        let mut samples = Vec::new();
        for _ in 0..config.runs {
            match run_once(kind, exe, &script, &[]) {
                Ok(sample) if sample.success => {
                    startup_outputs.insert(sample.stdout.trim().to_string());
                    match sample.first_output_ms {
                        Some(first_ms) => samples.push(first_ms),
                        None => {
                            startup_failed = true;
                            eprintln!("error: {} cold-start script produced no stdout", kind.label());
                        }
                    }
                }
                Ok(sample) => {
                    startup_failed = true;
                    eprintln!("error: {} cold-start run failed: {}", kind.label(), sample.stderr.trim());
                }
                Err(e) => {
                    startup_failed = true;
                    eprintln!("error: {} cold-start: {}", kind.label(), e);
                }
            }
        }
        if samples.is_empty() {
            startup_failed = true;
            eprintln!("error: {} cold-start produced no successful timed samples", kind.label());
        }
        cold_start.insert(*kind, median(samples));
    }
    if startup_outputs.len() > 1 {
        startup_failed = true;
        eprintln!("error: cold-start outputs disagree across runtimes: {:?}", startup_outputs);
    }

    println!();
    println!(
        "{:<18} {:<9} {:>10} {:>10} {:>10} {:>10} {:>9}  {}",
        "algorithm", "runtime", "cold(ms)", "total(ms)", "net(ms)", "warm(ms)", "peak(MiB)", "status"
    );

    let mut failures = 0usize;
    let mut verified = 0usize;
    for name in &algorithms {
        let mut outputs: BTreeSet<String> = BTreeSet::new();
        let mut algorithm_failed = false;

        for (kind, exe) in &runtimes {
            let script = bench_dir.join("algorithms").join(format!("{}.{}", name, kind.ext()));
            if !script.is_file() {
                print_row(name, kind, None, None, None, None, None, "MISSING SCRIPT");
                algorithm_failed = true;
                continue;
            }

            // Warm-up: untimed end-to-end runs so loader/JIT/filesystem
            // caches are hot before the timed repetitions start.
            for _ in 0..config.warmup {
                match run_once(kind, exe, &script, &[]) {
                    Ok(sample) if sample.success => {}
                    Ok(sample) => {
                        algorithm_failed = true;
                        eprintln!("error: {} {} warmup exited unsuccessfully: {}", name, kind.label(), sample.stderr.trim());
                    }
                    Err(e) => {
                        algorithm_failed = true;
                        eprintln!("error: {} {} warmup: {}", name, kind.label(), e);
                    }
                }
            }

            let mut times = Vec::new();
            let mut peaks = Vec::new();
            let mut first_output: Option<String> = None;
            for _ in 0..config.runs {
                match run_once(kind, exe, &script, &[]) {
                    Ok(sample) if sample.success => {
                        times.push(sample.duration_ms);
                        if let Some(peak) = sample.peak_mb {
                            peaks.push(peak);
                        }
                        if first_output.is_none() {
                            first_output = Some(sample.stdout.trim().to_string());
                        }
                    }
                    Ok(sample) => {
                        algorithm_failed = true;
                        eprintln!("error: {} {} exited unsuccessfully: {}", name, kind.label(), sample.stderr.trim());
                    }
                    Err(e) => {
                        algorithm_failed = true;
                        eprintln!("error: {} {}: {}", name, kind.label(), e);
                    }
                }
            }

            if let Some(output) = &first_output {
                outputs.insert(output.clone());
            }

            // In-process warm benchmark: the script itself warms up, then
            // times repeated calls and prints the median as `warm_ms <n>`.
            let mut warm_samples = Vec::new();
            if config.warm {
                for _ in 0..config.warm_runs {
                    match run_once(kind, exe, &script, &["--warm"]) {
                        Ok(sample) if sample.success => {
                            let lines: Vec<&str> = sample.stdout.lines().filter(|l| !l.trim().is_empty()).collect();
                            let parsed = lines.last().and_then(|last| last.trim().strip_prefix("warm_ms ")).and_then(|v| v.trim().parse::<f64>().ok());
                            match parsed {
                                Some(warm_ms) if lines.len() >= 2 => {
                                    warm_samples.push(warm_ms);
                                    outputs.insert(lines[..lines.len() - 1].join("\n"));
                                }
                                _ => {
                                    algorithm_failed = true;
                                    eprintln!("error: {} {} warm run did not report 'warm_ms <n>': {:?}", name, kind.label(), sample.stdout.trim());
                                }
                            }
                        }
                        Ok(sample) => {
                            algorithm_failed = true;
                            eprintln!("error: {} {} warm run exited unsuccessfully: {}", name, kind.label(), sample.stderr.trim());
                        }
                        Err(e) => {
                            algorithm_failed = true;
                            eprintln!("error: {} {} warm run: {}", name, kind.label(), e);
                        }
                    }
                }
            }

            let total = median(times);
            let net = match (total, cold_start.get(kind).copied().flatten()) {
                (Some(t), Some(c)) => Some((t - c).max(0.0)),
                _ => None,
            };
            print_row(name, kind, cold_start.get(kind).copied().flatten(), total, net, median(warm_samples), median(peaks), "OK");
        }

        if outputs.len() > 1 {
            algorithm_failed = true;
            eprintln!("error: {} outputs disagree across runtimes: {:?}", name, outputs);
        }
        if algorithm_failed {
            failures += 1;
        } else {
            verified += 1;
        }
    }

    println!();
    if failures > 0 {
        println!("FAILED: {}/{} algorithms had errors or mismatched output", failures, algorithms.len());
        Ok(1)
    } else if startup_failed {
        println!("FAILED: cold-start benchmark had errors or mismatched output");
        Ok(1)
    } else {
        println!("OK: {}/{} algorithms agree across all runtimes", verified, algorithms.len());
        Ok(0)
    }
}

fn print_row(algorithm: &str, kind: &Runtime, cold: Option<f64>, total: Option<f64>, net: Option<f64>, warm: Option<f64>, peak: Option<f64>, status: &str) {
    let fmt_ms = |v: Option<f64>| match v {
        Some(v) => format!("{:.1}", v),
        None => "-".to_string(),
    };
    println!(
        "{:<18} {:<9} {:>10} {:>10} {:>10} {:>10} {:>9}  {}",
        algorithm,
        kind.label(),
        fmt_ms(cold),
        fmt_ms(total),
        fmt_ms(net),
        fmt_ms(warm),
        match peak {
            Some(v) => format!("{:.1}", v),
            None => "-".to_string(),
        },
        status
    );
}

fn discover_algorithms(bench_dir: &Path, filter: Option<&str>) -> Result<Vec<String>, String> {
    let dir = bench_dir.join("algorithms");
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ["py", "ts", "lv"].contains(&ext) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if filter.map(|f| stem.contains(f)).unwrap_or(true) {
                    names.insert(stem.to_string());
                }
            }
        }
    }
    Ok(names.into_iter().collect())
}

fn find_bench_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let acceptable = |p: &Path| p.join("algorithms").is_dir() && p.join("coldstart").is_dir();
    if let Some(path) = explicit {
        if acceptable(path) {
            return Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        }
        return Err(format!("{} does not contain algorithms/ and coldstart/", path.display()));
    }
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        starts.push(exe);
    }
    for start in starts {
        let mut dir: Option<&Path> = Some(start.as_path());
        while let Some(d) = dir {
            if acceptable(d) {
                return Ok(std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()));
            }
            dir = d.parent();
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if acceptable(&manifest) {
        return Ok(manifest);
    }
    Err("could not find bench directory (looked from the working directory and the executable); use --bench-dir".to_string())
}

fn probe(exe: &Path) -> bool {
    Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn resolve_python(config: &Config) -> Option<PathBuf> {
    if let Some(p) = &config.python {
        return Some(p.clone());
    }
    let candidates: &[&str] = if cfg!(windows) { &["python"] } else { &["python3", "python"] };
    candidates.iter().map(PathBuf::from).find(|p| probe(p))
}

fn resolve_bun(config: &Config) -> Option<PathBuf> {
    if let Some(p) = &config.bun {
        return Some(p.clone());
    }
    // On Windows `bun` is often an npm shim (.cmd/.ps1) that CreateProcess
    // cannot run directly, so prefer a real bun.exe: on PATH first, then the
    // usual install locations (npm global install, ~/.bun/bin).
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        candidates.push(PathBuf::from("bun.exe"));
        if let Ok(appdata) = std::env::var("APPDATA") {
            candidates.push(PathBuf::from(appdata).join("npm").join("node_modules").join("bun").join("bin").join("bun.exe"));
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        candidates.push(PathBuf::from(home).join(".bun").join("bin").join(if cfg!(windows) { "bun.exe" } else { "bun" }));
    }
    candidates.push(PathBuf::from("bun"));
    if cfg!(windows) {
        candidates.push(PathBuf::from("bun.cmd"));
    }
    candidates.into_iter().find(|p| p.is_file() || probe(p))
}

fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

fn resolve_lv(config: &Config, bench_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = &config.lv {
        return Some(p.clone());
    }
    let exe_name = if cfg!(windows) { "lv.exe" } else { "lv" };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in bench_dir.ancestors() {
        candidates.push(dir.join("target").join("release").join(exe_name));
        candidates.push(dir.join("target").join("debug").join(exe_name));
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let p = PathBuf::from("lv");
    if probe(&p) { Some(p) } else { None }
}

struct Sample {
    duration_ms: f64,
    first_output_ms: Option<f64>,
    peak_mb: Option<f64>,
    stdout: String,
    stderr: String,
    success: bool,
}

fn run_once(kind: &Runtime, exe: &Path, script: &Path, extra: &[&str]) -> Result<Sample, String> {
    let (program, args) = kind.command(exe, script, extra);
    let mut command = Command::new(&program);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let start = Instant::now();
    let mut child: Child = command.spawn().map_err(|e| format!("failed to start {}: {}", program.display(), e))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture stdout for {}", program.display()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| format!("failed to capture stderr for {}", program.display()))?;
    let stdout_reader = std::thread::spawn(move || read_stdout(stdout_pipe, start));
    let stderr_reader = std::thread::spawn(move || read_to_string_lossy(stderr_pipe));

    let mut peak_mb: Option<f64> = None;
    let status = loop {
        if let Some(peak) = peak_memory_mb(&child) {
            peak_mb = Some(peak_mb.map_or(peak, |current: f64| current.max(peak)));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => return Err(format!("waiting for {} failed: {}", program.display(), e)),
        }
    };
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

    let (stdout, first_output_ms) = stdout_reader
        .join()
        .map_err(|_| format!("stdout reader for {} panicked", program.display()))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| format!("stderr reader for {} panicked", program.display()))?;

    Ok(Sample {
        duration_ms,
        first_output_ms,
        peak_mb,
        stdout,
        stderr,
        success: status.success(),
    })
}

fn read_stdout(mut stream: impl Read, start: Instant) -> (String, Option<f64>) {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut first_output_ms = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                if first_output_ms.is_none() && chunk[..n].contains(&b'\n') {
                    first_output_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&data).into_owned(), first_output_ms)
}

fn read_to_string_lossy(mut stream: impl Read) -> String {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

// ---- peak memory (Windows: PROCESS_MEMORY_COUNTERS_EX.PeakWorkingSetSize) ----

#[cfg(windows)]
fn peak_memory_mb(child: &Child) -> Option<f64> {
    use std::os::windows::io::AsRawHandle;
    platform::peak_working_set_mb(child.as_raw_handle())
}

#[cfg(not(windows))]
fn peak_memory_mb(_child: &Child) -> Option<f64> {
    None
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(process: *mut c_void, counters: *mut ProcessMemoryCountersEx, size: u32) -> i32;
    }

    pub fn peak_working_set_mb(handle: std::os::windows::io::RawHandle) -> Option<f64> {
        unsafe {
            let mut counters: ProcessMemoryCountersEx = std::mem::zeroed();
            counters.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
            if GetProcessMemoryInfo(handle, &mut counters, counters.cb) == 0 {
                return None;
            }
            Some(counters.peak_working_set_size as f64 / (1024.0 * 1024.0))
        }
    }
}