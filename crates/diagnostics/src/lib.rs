#![forbid(unsafe_code)]

//! Shared tooling diagnostics: byte spans, source mapping, and diagnostic
//! values used by syntax, analysis, lint, fmt, and the CLI.

use std::fmt;

/// A byte range `[start, end)` in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Span { start, end }
    }

    pub const fn point(offset: usize) -> Self {
        Span { start: offset, end: offset }
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Smallest span covering both inputs.
    pub fn merge(self, other: Span) -> Span {
        Span::new(self.start.min(other.start), self.end.max(other.end))
    }
}

/// Severity of a tooling diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }

    pub fn is_error(self) -> bool {
        self == Severity::Error
    }
}

/// A secondary source location attached to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub span: Span,
    pub message: Option<String>,
}

impl Label {
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Label { span, message: Some(message.into()) }
    }

    pub fn plain(span: Span) -> Self {
        Label { span, message: None }
    }
}

/// A single source edit (used by machine-applicable lint fixes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub span: Span,
    pub replacement: String,
}

impl TextEdit {
    pub fn replace(span: Span, replacement: impl Into<String>) -> Self {
        TextEdit { span, replacement: replacement.into() }
    }
}

/// A suggested fix, attached to a diagnostic. Applying fixes is a tooling
/// policy; diagnostics only describe the edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub message: String,
    pub edits: Vec<TextEdit>,
}

impl Fix {
    pub fn new(message: impl Into<String>, edits: Vec<TextEdit>) -> Self {
        Fix { message: message.into(), edits }
    }
}

/// Line/column mapping for one source text. Offsets are byte offsets;
/// lines and columns are 1-based, and columns count Unicode scalar values
/// (matching the lexer and the rest of the tooling).
#[derive(Debug, Clone)]
pub struct SourceMap<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> SourceMap<'a> {
    pub fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0];
        for (i, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(i + 1);
            }
        }
        SourceMap { source, line_starts }
    }

    pub fn source(&self) -> &'a str {
        self.source
    }

    /// Convert a byte offset to 1-based `(line, column)`.
    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.source.len());
        let line_idx = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col = self.source[line_start..offset].chars().count() + 1;
        (line_idx + 1, col)
    }

    /// Convert 1-based `(line, column)` to a byte offset. Out-of-range
    /// positions clamp to the end of the requested line (or source length).
    pub fn offset(&self, line: usize, col: usize) -> usize {
        if line == 0 {
            return 0;
        }
        let idx = (line - 1).min(self.line_starts.len().saturating_sub(1));
        let start = self.line_starts[idx];
        let end = self.line_starts.get(idx + 1).copied().unwrap_or(self.source.len());
        let line_end = if end > start && self.source.as_bytes()[end - 1] == b'\n' {
            end - 1
        } else {
            end
        };
        let text = &self.source[start..line_end];
        let mut byte = start;
        if col > 1 {
            for (i, ch) in text.chars().enumerate() {
                if i + 1 >= col {
                    break;
                }
                byte += ch.len_utf8();
            }
        }
        byte
    }

    /// A zero-width span at a 1-based line/column.
    pub fn span_at(&self, line: usize, col: usize) -> Span {
        Span::point(self.offset(line, col))
    }

    /// A zero-width span at the start of a 1-based line.
    pub fn line_start(&self, line: usize) -> Span {
        Span::point(self.offset(line, 1))
    }

    /// Slice source text covered by a span, clamped to the source bounds.
    pub fn text(&self, span: Span) -> &'a str {
        let start = span.start.min(self.source.len());
        let end = span.end.clamp(start, self.source.len());
        &self.source[start..end]
    }

    /// Convert a span to 1-based `(line, column)`.
    pub fn span_line_col(&self, span: Span) -> (usize, usize) {
        self.line_col(span.start)
    }
}

/// A source-located diagnostic emitted by syntax, analysis, lint, or fmt.
///
/// Human-readable wording is non-contractual; the optional `code` is the
/// stable identifier callers can key on. Positions are byte spans resolved
/// through a [`SourceMap`] at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: Option<&'static str>,
    pub span: Span,
    pub message: String,
    /// Additional labelled locations (empty for simple diagnostics).
    pub labels: Vec<Label>,
    /// Optional machine-applicable fix (reserved for fix-capable rules).
    pub fix: Option<Fix>,
}

impl Diagnostic {
    pub fn error(code: Option<&'static str>, span: Span, message: impl Into<String>) -> Self {
        Diagnostic {
            severity: Severity::Error,
            code,
            span,
            message: message.into(),
            labels: Vec::new(),
            fix: None,
        }
    }

    pub fn warning(code: Option<&'static str>, span: Span, message: impl Into<String>) -> Self {
        Diagnostic {
            severity: Severity::Warning,
            code,
            span,
            message: message.into(),
            labels: Vec::new(),
            fix: None,
        }
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    pub fn with_label(mut self, label: Label) -> Self {
        self.labels.push(label);
        self
    }

    pub fn with_fix(mut self, fix: Fix) -> Self {
        self.fix = Some(fix);
        self
    }

    pub fn line_col(&self, source: &SourceMap<'_>) -> (usize, usize) {
        source.span_line_col(self.span)
    }

    /// Render as `PATH:LINE:COL: [severity[code]: ]MESSAGE`.
    pub fn render(&self, path: &str, source: &SourceMap<'_>) -> String {
        let (line, col) = self.line_col(source);
        match self.code {
            Some(code) => format!(
                "{}:{}:{}: {}[{}]: {}",
                path,
                line,
                col,
                self.severity.as_str(),
                code,
                self.message
            ),
            None => format!(
                "{}:{}:{}: {}: {}",
                path,
                line,
                col,
                self.severity.as_str(),
                self.message
            ),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(f, "{}[{}]: {}", self.severity.as_str(), code, self.message),
            None => write!(f, "{}: {}", self.severity.as_str(), self.message),
        }
    }
}

impl std::error::Error for Diagnostic {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_merges_and_measures() {
        let a = Span::new(2, 5);
        let b = Span::new(7, 9);
        assert_eq!(a.len(), 3);
        assert_eq!(a.merge(b), Span::new(2, 9));
        assert!(Span::point(4).is_empty());
    }

    #[test]
    fn source_map_maps_offsets_and_unicode_columns() {
        let source = "a = 1\nprint(\"hé\")\nlast";
        let map = SourceMap::new(source);
        assert_eq!(map.line_col(0), (1, 1));
        assert_eq!(map.line_col(5), (1, 6));
        assert_eq!(map.line_col(6), (2, 1));
        let print_line = source.find("print").unwrap();
        assert_eq!(map.line_col(print_line), (2, 1));
        let e_acute = source.find('é').unwrap();
        let (line, col) = map.line_col(e_acute);
        assert_eq!(line, 2);
        assert_eq!(col, 9);
        assert_eq!(map.offset(line, col), e_acute);
        assert_eq!(map.span_at(2, 1), Span::point(print_line));
        assert_eq!(source.len(), map.source().len());
    }

    #[test]
    fn diagnostic_render_includes_severity_and_code() {
        let source = "x = 1\n";
        let map = SourceMap::new(source);
        let diag = Diagnostic::warning(Some("demo"), Span::new(0, 1), "example");
        assert_eq!(
            diag.render("main.cel", &map),
            "main.cel:1:1: warning[demo]: example"
        );
        let err = Diagnostic::error(None, Span::point(6), "boom");
        assert_eq!(err.render("main.cel", &map), "main.cel:2:1: error: boom");
        let diag = diag
            .with_label(Label::new(Span::new(0, 1), "here"))
            .with_fix(Fix::new("replace", vec![TextEdit::replace(Span::new(0, 1), "y")]));
        assert_eq!(diag.labels.len(), 1);
        assert!(diag.fix.is_some());
    }
}
