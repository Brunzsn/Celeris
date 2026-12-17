//! Deterministic VM work-counter report (feature `vm-counters`).
//!
//! Every language script case runs twice in fresh interpreters; cases whose
//! counters differ between runs (scheduler/collector-order dependent) are
//! skipped so the report stays an exact regression signal. Outputs
//! `steps.md` and `steps.json` next to the allocation report.

#[cfg(feature = "vm-counters")]
mod enabled {
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use levitas_bench::{parse_program, quiet_interpreter, script_cases};
    use levitas_executor::vm::bytecode::opcode_name;
    use levitas_executor::vm::ExecCounters;
    use levitas_syntax::ast::Stmt;

    struct Row {
        benchmark: String,
        steps: u64,
        calls: u64,
        method_calls: u64,
        awaits: u64,
        opcodes: Vec<(&'static str, u64)>,
    }

    fn report_dir() -> PathBuf {
        if let Some(path) = std::env::var_os("CRITERION_HOME") {
            return PathBuf::from(path);
        }
        if let Some(path) = std::env::var_os("CARGO_TARGET_DIR") {
            return PathBuf::from(path).join("criterion");
        }
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("criterion")
    }

    fn counters_for(
        source: &str,
        stmts: &[Stmt],
        root: Option<&str>,
        name: &str,
    ) -> ExecCounters {
        let mut interp = quiet_interpreter(root);
        interp.reset_vm_counters();
        interp.run_parsed_source(stmts, name).unwrap_or_else(|e| {
            panic!(
                "step benchmark '{}' failed: {}\n--- source ---\n{}",
                name, e.msg(), source
            )
        });
        interp.vm_counters().clone()
    }

    fn same_counts(a: &ExecCounters, b: &ExecCounters) -> bool {
        a.steps == b.steps
            && a.calls == b.calls
            && a.method_calls == b.method_calls
            && a.awaits == b.awaits
            && a.opcodes == b.opcodes
    }

    fn collect_rows() -> (Vec<Row>, Vec<&'static str>) {
        let mut rows = Vec::new();
        let mut unstable = Vec::new();
        for case in script_cases() {
            let stmts = parse_program(case.source);
            let first = counters_for(case.source, &stmts, case.root, case.name);
            let second = counters_for(case.source, &stmts, case.root, case.name);
            if !same_counts(&first, &second) {
                unstable.push(case.name);
                continue;
            }
            let mut opcodes: Vec<(&'static str, u64)> = (0..=u8::MAX)
                .filter_map(|op| {
                    let count = first.opcodes[op as usize];
                    (count > 0).then(|| (opcode_name(op), count))
                })
                .collect();
            opcodes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            rows.push(Row {
                benchmark: format!("{}/{}", case.group, case.name),
                steps: first.steps,
                calls: first.calls,
                method_calls: first.method_calls,
                awaits: first.awaits,
                opcodes,
            });
        }
        rows.sort_by(|a, b| a.benchmark.cmp(&b.benchmark));
        (rows, unstable)
    }

    fn top_opcodes(row: &Row, limit: usize) -> String {
        let total = row.steps.max(1) as f64;
        row.opcodes
            .iter()
            .take(limit)
            .map(|(name, count)| {
                format!(
                    "{} {:.1}% ({})",
                    name,
                    *count as f64 / total * 100.0,
                    count
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn json_escape(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn write_reports(rows: &[Row], unstable: &[&str]) {
        let mut markdown = String::new();
        markdown.push_str(
            "| benchmark | steps | calls | method calls | awaits | top opcodes |\n",
        );
        markdown.push_str("| --- | ---: | ---: | ---: | ---: | --- |\n");
        for row in rows {
            writeln!(
                markdown,
                "| `{}` | {} | {} | {} | {} | {} |",
                row.benchmark,
                row.steps,
                row.calls,
                row.method_calls,
                row.awaits,
                top_opcodes(row, 6)
            )
            .expect("format step row");
        }

        let mut json = String::from("[\n");
        for (index, row) in rows.iter().enumerate() {
            let comma = if index + 1 < rows.len() { "," } else { "" };
            let opcodes = row
                .opcodes
                .iter()
                .map(|(name, count)| format!("\"{}\": {}", json_escape(name), count))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                json,
                "  {{\"benchmark\": \"{}\", \"steps\": {}, \"calls\": {}, \"method_calls\": {}, \"awaits\": {}, \"opcodes\": {{{}}}}}{comma}",
                json_escape(&row.benchmark),
                row.steps,
                row.calls,
                row.method_calls,
                row.awaits,
                opcodes
            )
            .expect("format step json");
        }
        json.push_str("]\n");

        let directory = report_dir();
        fs::create_dir_all(&directory).expect("create report directory");
        fs::write(directory.join("steps.md"), &markdown).expect("write steps.md");
        fs::write(directory.join("steps.json"), &json).expect("write steps.json");

        println!();
        println!("VM step report (deterministic instruction counts, one run per script)");
        if !unstable.is_empty() {
            println!(
                "Skipped {} case(s) with unstable counts: {}",
                unstable.len(),
                unstable.join(", ")
            );
        }
        println!();
        print!("{markdown}");
    }

    pub fn run() {
        let (rows, unstable) = collect_rows();
        write_reports(&rows, &unstable);
    }
}

#[cfg(feature = "vm-counters")]
fn main() {
    enabled::run();
}

#[cfg(not(feature = "vm-counters"))]
fn main() {
    eprintln!("the `steps` bench requires `--features vm-counters`");
    std::process::exit(1);
}