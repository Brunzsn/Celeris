use levitas_diagnostics::Diagnostic;

/// Format one Levitas source file.
///
/// Formatting is a pure syntax consumer: it validates through the tooling
/// parse path (which retains trivia for the future full-fidelity CST
/// formatter) and never runs semantic analysis, resolver, or evaluation.
///
/// The current layout pass is conservative and semantics-preserving: it
/// normalizes line endings to LF, strips trailing whitespace, collapses runs
/// of blank lines, and ensures a single trailing newline. Canonical layout
/// over the lossless syntax tree is incremental future work.
pub fn format_source(source: &str) -> Result<String, Diagnostic> {
    levitas_syntax::parse_tool(source)
        .map_err(|e| Diagnostic::error(Some("syntax"), e.span, e.message))?;
    Ok(normalize(source))
}

fn normalize(source: &str) -> String {
    let lf = source.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for line in lf.split('\n') {
        let stripped = line.trim_end_matches([' ', '\t']).to_string();
        if stripped.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(stripped);
        }
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_whitespace_and_is_idempotent() {
        let source = "\r\n\r\nx = 1   \r\n\r\n\r\nprint(x)\t\r\n\r\n";
        let formatted = format_source(source).expect("format");
        assert_eq!(formatted, "x = 1\n\nprint(x)\n");
        assert_eq!(format_source(&formatted).expect("format again"), formatted);
    }

    #[test]
    fn rejects_invalid_syntax() {
        assert!(format_source("function {").is_err());
    }

    #[test]
    fn accepts_and_preserves_async_syntax() {
        for source in [
            "async function f() { return await t }\n",
            "f = async (a, b = 1) => await a\n",
            "async x => await x\n",
            "x = await\nt\n",
        ] {
            assert_eq!(format_source(source).expect("format"), source, "{source:?}");
        }
        assert!(format_source("function f() { return await t }").is_err());
        assert!(format_source("async = 1").is_err());
    }

    #[test]
    fn accepts_formatted_strings() {
        let source = "name = \"ada\"\nprint(f\"Hello, {name}!\")\n";
        assert_eq!(format_source(source).expect("format"), source);
        assert!(format_source("x = f\"{}\"").is_err());
    }
}
