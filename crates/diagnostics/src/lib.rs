use std::fmt;

/// Severity of a tooling diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

/// A source-located diagnostic emitted by the tooling crates.
///
/// Human-readable wording is non-contractual; the optional `code` is the
/// stable identifier callers can key on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: Option<&'static str>,
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl Diagnostic {
    pub fn error(code: Option<&'static str>, line: usize, col: usize, message: impl Into<String>) -> Self {
        Diagnostic { severity: Severity::Error, code, line, col, message: message.into() }
    }

    pub fn warning(code: Option<&'static str>, line: usize, col: usize, message: impl Into<String>) -> Self {
        Diagnostic { severity: Severity::Warning, code, line, col, message: message.into() }
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// Render as `PATH:LINE:COL: [severity[code]: ]MESSAGE`.
    pub fn render(&self, path: &str) -> String {
        match self.code {
            Some(code) => format!(
                "{}:{}:{}: {}[{}]: {}",
                path,
                self.line,
                self.col,
                self.severity.as_str(),
                code,
                self.message
            ),
            None => format!(
                "{}:{}:{}: {}: {}",
                path,
                self.line,
                self.col,
                self.severity.as_str(),
                self.message
            ),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(f, "{}:{}: {}[{}]: {}", self.line, self.col, self.severity.as_str(), code, self.message),
            None => write!(f, "{}:{}: {}: {}", self.line, self.col, self.severity.as_str(), self.message),
        }
    }
}

impl std::error::Error for Diagnostic {}
