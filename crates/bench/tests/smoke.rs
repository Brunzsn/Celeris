use levitas_analysis::collect_bindings;
use levitas_bench::{frontend_sources, parse_program, run_case, script_cases};
use levitas_executor::vm::compiler::{ModuleContext, RootOptions, compile_program};
use levitas_stdlib::is_builtin;
use levitas_syntax::{lexer, parse_source, parse_tool, parser};
use std::collections::HashMap;
use std::path::Path;

fn collect_fixture_scripts(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let entry = entry.expect("read dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_fixture_scripts(&path, base, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("lv") {
            let relative = path.strip_prefix(base).expect("relative fixture path");
            let relative = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push(relative);
        }
    }
}

#[test]
fn every_fixture_script_is_referenced() {
    let mut expected: Vec<String> = script_cases()
        .iter()
        .map(|case| format!("{}/{}.lv", case.group, case.name))
        .collect();
    expected.sort();
    assert_eq!(
        expected.len(),
        expected
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        "duplicate script case names"
    );

    let scripts_dir = levitas_bench::fixtures_dir().join("scripts");
    let mut actual = Vec::new();
    collect_fixture_scripts(&scripts_dir, &scripts_dir, &mut actual);
    actual.sort();
    assert_eq!(
        actual, expected,
        "fixtures under fixtures/scripts must match script_cases() one-to-one"
    );
}

#[test]
fn every_script_case_runs() {
    let cases = script_cases();
    assert!(
        cases.len() > 100,
        "expected an exhaustive suite, got {}",
        cases.len()
    );
    for case in cases {
        eprintln!("checking {}/{}", case.group, case.name);
        run_case(&case);
    }
}

#[test]
fn frontend_sources_lex_parse_analyze_and_compile() {
    let src = frontend_sources();
    for (name, source) in [
        ("small", src.small.as_str()),
        ("medium", src.medium.as_str()),
        ("large", src.large.as_str()),
        ("grammar", src.grammar.as_str()),
        ("comments", src.comments.as_str()),
        ("literals", src.literals.as_str()),
    ] {
        eprintln!("checking frontend source {name}");
        let tokens = lexer::lex(source).unwrap_or_else(|e| panic!("{name} lex failed: {e}"));
        parser::parse(tokens).unwrap_or_else(|e| panic!("{name} parse tokens failed: {e}"));
        let stmts =
            parse_source(source).unwrap_or_else(|e| panic!("{name} parse source failed: {e}"));
        let parsed_tool =
            parse_tool(source).unwrap_or_else(|e| panic!("{name} parse tool failed: {e}"));
        assert_eq!(parsed_tool.stmts.len(), stmts.len());
        let analysis = levitas_analysis::analyze(&stmts, is_builtin);
        assert!(analysis.undefined.iter().all(|v| !v.name.is_empty()));
        let mut globals = HashMap::new();
        for (index, name) in collect_bindings(&stmts).into_iter().enumerate() {
            if let Ok(slot) = u16::try_from(index) {
                globals.insert(name, slot);
            }
        }
        let ctx = ModuleContext {
            globals,
            imports: Default::default(),
            dynamic: false,
        };
        compile_program(&stmts, &ctx, RootOptions::default(), 0)
            .unwrap_or_else(|e| panic!("{name} compile failed: {}", e.msg));
    }
    let grammar_stmts = parse_program(&src.grammar);
    let mut interp = levitas_bench::quiet_interpreter(None);
    interp
        .run_parsed_source(&grammar_stmts, "grammar")
        .expect("grammar source should execute");
}
