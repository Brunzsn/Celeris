#![forbid(unsafe_code)]

//! Celeris syntax front end: source text to a typed AST, with byte spans,
//! tooling trivia (comments/whitespace), and a unified parse entry point.
//!
//! This crate is the single syntax authority for the runtime and all tools.
//! The lexer/parser implementation is shared; runtime mode builds only the
//! compact token/AST data it needs, while tool mode also preserves trivia.

pub mod ast;
pub mod lexer;
pub mod number;
pub mod parser;

pub use celeris_diagnostics::Span;
pub use number::Number;

use ast::Stmt;
use std::fmt;

/// Which phase rejected a source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxPhase {
    Lex,
    Parse,
}

/// A lex or parse failure with its source location and byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub phase: SyntaxPhase,
    pub message: String,
    pub line: usize,
    pub col: usize,
    pub span: Span,
    pub is_eof: bool,
}

impl SyntaxError {
    pub fn from_lex(err: lexer::LexError) -> Self {
        SyntaxError {
            phase: SyntaxPhase::Lex,
            message: err.msg,
            line: err.line,
            col: err.col,
            span: err.span,
            is_eof: err.is_eof,
        }
    }

    pub fn from_parse(err: parser::ParseError) -> Self {
        SyntaxError {
            phase: SyntaxPhase::Parse,
            message: err.msg,
            line: err.line,
            col: err.col,
            span: err.span,
            is_eof: err.is_eof,
        }
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.message)
    }
}

impl std::error::Error for SyntaxError {}

impl From<lexer::LexError> for SyntaxError {
    fn from(err: lexer::LexError) -> Self {
        SyntaxError::from_lex(err)
    }
}

impl From<parser::ParseError> for SyntaxError {
    fn from(err: parser::ParseError) -> Self {
        SyntaxError::from_parse(err)
    }
}

/// A parsed tooling file: the AST plus the lossless token/trivia streams from
/// the same pass. Formatting and directive/comment-aware lint rules consume
/// this without re-lexing.
#[derive(Debug, Clone)]
pub struct ParsedSource {
    pub stmts: Vec<Stmt>,
    pub lexed: lexer::Lexed,
}

impl ParsedSource {
    /// Source text of a comment/trivia span (helper for future directives).
    pub fn trivia_text<'a>(&self, source: &'a str, span: Span) -> &'a str {
        source.get(span.start..span.end).unwrap_or("")
    }
}

/// Runtime-mode parse: tokens without trivia, then AST.
pub fn parse_source(source: &str) -> Result<Vec<Stmt>, SyntaxError> {
    let tokens = lexer::lex(source).map_err(SyntaxError::from)?;
    parser::parse(tokens).map_err(SyntaxError::from)
}

/// Tool-mode parse: keeps comments/whitespace alongside the AST.
pub fn parse_tool(source: &str) -> Result<ParsedSource, SyntaxError> {
    let lexed = lexer::lex_with_trivia(source).map_err(SyntaxError::from)?;
    let stmts = parser::parse(lexed.tokens.clone()).map_err(SyntaxError::from)?;
    Ok(ParsedSource { stmts, lexed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeris_diagnostics::{SourceMap, Span};

    #[test]
    fn lexer_tokens_carry_spans_and_tooling_keeps_trivia() {
        let source = "x = 1 // note\n  y = 2";
        let plain = lexer::lex(source).expect("lex");
        assert!(!plain.is_empty());
        for token in &plain {
            assert!(token.span.start <= token.span.end);
            assert!(token.span.end <= source.len());
        }
        let first = &plain[0];
        assert_eq!(&source[first.span.start..first.span.end], "x");
        let last_non_eof = &plain[plain.len() - 2];
        assert_eq!(&source[last_non_eof.span.start..last_non_eof.span.end], "2");

        let lexed = lexer::lex_with_trivia(source).expect("lex with trivia");
        let comments: Vec<_> = lexed.comments().collect();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].kind, lexer::TriviaKind::LineComment);
        assert_eq!(&source[comments[0].span.start..comments[0].span.end], "// note");
        // Tokens and trivia together cover every non-EOF byte of the source.
        let mut covered = vec![false; source.len()];
        for t in lexed.trivia.iter().map(|t| t.span).chain(lexed.tokens.iter().filter(|t| !matches!(t.kind, lexer::TokenKind::Eof)).map(|t| t.span)) {
            for b in covered.iter_mut().take(t.end).skip(t.start) {
                *b = true;
            }
        }
        assert!(covered.into_iter().all(|b| b));
    }

    #[test]
    fn parse_tool_exposes_ast_and_comments() {
        let source = "// leading\nx = 1\n";
        let parsed = parse_tool(source).expect("parse tool");
        assert_eq!(parsed.stmts.len(), 1);
        let comment = parsed.lexed.comments().next().expect("comment");
        assert_eq!(parsed.trivia_text(source, comment.span), "// leading");
    }

    #[test]
    fn syntax_errors_have_byte_spans() {
        let source = "x = 1\nprint(\n";
        let err = parse_source(source).unwrap_err();
        assert_eq!(err.phase, SyntaxPhase::Parse);
        assert_eq!((err.line, err.col), (3, 1));
        let map = SourceMap::new(source);
        assert_eq!(map.span_line_col(err.span), (3, 1));
        assert_eq!(err.span, Span::point(source.len()));

        let bad = "x = \"unterminated";
        let err = parse_source(bad).unwrap_err();
        assert_eq!(err.phase, SyntaxPhase::Lex);
        assert!(err.span.start < err.span.end);
        assert!(err.span.end <= bad.len());
        assert_eq!(map.span_line_col(Span::point(0)), (1, 1));
    }
}
