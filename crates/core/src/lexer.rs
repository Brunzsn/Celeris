use crate::value::Number;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Number(Number),
    Str(String),
    FunctionKw,
    If,
    Elif,
    Else,
    While,
    For,
    In,
    Return,
    Break,
    Continue,
    Try,
    Catch,
    Finally,
    Throw,
    TrueLit,
    FalseLit,
    NoneLit,
    Plus,
    Minus,
    Star,
    StarStar,
    Slash,
    Percent,
    Amp,
    Pipe,
    Caret,
    Tilde,
    Shl,
    Shr,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndKw,
    OrKw,
    NotKw,
    Assign,
    Arrow,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    StarStarEq,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Dot,
    Semi,
    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone)]
pub struct LexError {
    pub msg: String,
    pub line: usize,
    pub col: usize,
    pub is_eof: bool,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.msg)
    }
}
impl std::error::Error for LexError {}

pub fn describe(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Ident(name) => format!("identifier '{}'", name),
        TokenKind::Number(n) => format!("number '{}'", crate::value::format_number(*n)),
        TokenKind::Str(_) => "string".to_string(),
        TokenKind::FunctionKw => "'function'".to_string(),
        TokenKind::If => "'if'".to_string(),
        TokenKind::Elif => "'elif'".to_string(),
        TokenKind::Else => "'else'".to_string(),
        TokenKind::While => "'while'".to_string(),
        TokenKind::For => "'for'".to_string(),
        TokenKind::In => "'in'".to_string(),
        TokenKind::Return => "'return'".to_string(),
        TokenKind::Break => "'break'".to_string(),
        TokenKind::Continue => "'continue'".to_string(),
        TokenKind::Try => "'try'".to_string(),
        TokenKind::Catch => "'catch'".to_string(),
        TokenKind::Finally => "'finally'".to_string(),
        TokenKind::Throw => "'throw'".to_string(),

        TokenKind::TrueLit => "'true'".to_string(),
        TokenKind::FalseLit => "'false'".to_string(),
        TokenKind::NoneLit => "'none'".to_string(),
        TokenKind::Arrow => "'=>'".to_string(),
        TokenKind::AndKw => "'and'".to_string(),
        TokenKind::OrKw => "'or'".to_string(),
        TokenKind::NotKw => "'not'".to_string(),
        TokenKind::Eof => "end of input".to_string(),
        _ => format!("{:?}", kind),
    }
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
}

impl Lexer {
    fn peek(&self) -> Option<char> { self.chars.get(self.pos).copied() }
    fn peek_next(&self) -> Option<char> { self.chars.get(self.pos + 1).copied() }
    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch == '\n' { self.line += 1; self.col = 1; } else { self.col += 1; }
        Some(ch)
    }
    fn error(&self, msg: impl Into<String>) -> LexError {
        LexError { msg: msg.into(), line: self.line, col: self.col, is_eof: false }
    }
    fn token(&self, kind: TokenKind, line: usize, col: usize) -> Token { Token { kind, line, col } }

    fn skip_ws_and_comments(&mut self) -> Result<(), LexError> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => { self.bump(); }
                Some('/') if self.peek_next() == Some('/') => {
                    while let Some(c) = self.peek() { if c == '\n' { break; } self.bump(); }
                }
                Some('/') if self.peek_next() == Some('*') => {
                    let start_line = self.line; let start_col = self.col;
                    self.bump(); self.bump();
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek() {
                            None => return Err(LexError { msg: "unterminated block comment".to_string(), line: start_line, col: start_col, is_eof: true }),
                            Some('/') if self.peek_next() == Some('*') => { self.bump(); self.bump(); depth += 1; }
                            Some('*') if self.peek_next() == Some('/') => { self.bump(); self.bump(); depth -= 1; }
                            Some(_) => { self.bump(); }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn lex_string(&mut self, quote: char) -> Result<String, LexError> {
        self.bump(); // opening quote
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(LexError { msg: "unterminated string".to_string(), line: self.line, col: self.col, is_eof: true }),
                Some(c) if c == quote => return Ok(out),
                Some('\n') => return Err(self.error("unterminated string (newline in string)")),
                Some('\\') => {
                    match self.bump() {
                        None => return Err(LexError { msg: "unterminated string".to_string(), line: self.line, col: self.col, is_eof: true }),
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some('0') => out.push('\0'),
                        Some('\\') => out.push('\\'),
                        Some('"') => out.push('"'),
                        Some('\'') => out.push('\''),
                        Some(other) => return Err(self.error(format!("unknown escape sequence '\\{}'", other))),
                    }
                }
                Some(c) => out.push(c),
            }
        }
    }

    fn lex_number(&mut self) -> Result<Number, String> {
        let mut text = String::new();
        let mut is_float = false;
        while let Some(c) = self.peek() { if c.is_ascii_digit() { text.push(c); self.bump(); } else { break; } }
        if self.peek() == Some('.') && self.peek_next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            is_float = true;
            text.push(self.bump().unwrap());
            while let Some(c) = self.peek() { if c.is_ascii_digit() { text.push(c); self.bump(); } else { break; } }
        }
        // Exponent is only consumed when digits actually follow (so 1e stays 1 + ident e).
        let exp_start = self.pos;
        let has_exp_digits = {
            let mut i = exp_start + 1;
            if matches!(self.chars.get(i), Some('+') | Some('-')) { i += 1; }
            self.chars.get(i).map(|c| c.is_ascii_digit()).unwrap_or(false)
        };
        if matches!(self.peek(), Some('e') | Some('E')) && has_exp_digits {
            is_float = true;
            text.push(self.bump().unwrap());
            if matches!(self.peek(), Some('+') | Some('-')) { text.push(self.bump().unwrap()); }
            while let Some(c) = self.peek() { if c.is_ascii_digit() { text.push(c); self.bump(); } else { break; } }
        }
        if is_float {
            Ok(Number::Float(text.parse::<f64>().unwrap_or(0.0)))
        } else {
            text.parse::<i64>().map(Number::Int).map_err(|_| "integer literal out of range".to_string())
        }
    }
}

pub fn lex(source: &str) -> Result<Vec<Token>, LexError> {
    let mut lx = Lexer { chars: source.chars().collect(), pos: 0, line: 1, col: 1 };
    let mut tokens = Vec::new();
    loop {
        lx.skip_ws_and_comments()?;
        let line = lx.line; let col = lx.col;
        let Some(ch) = lx.peek() else {
            tokens.push(lx.token(TokenKind::Eof, line, col));
            return Ok(tokens);
        };
        let kind = match ch {
            '(' => { lx.bump(); TokenKind::LParen }
            ')' => { lx.bump(); TokenKind::RParen }
            '[' => { lx.bump(); TokenKind::LBracket }
            ']' => { lx.bump(); TokenKind::RBracket }
            '{' => { lx.bump(); TokenKind::LBrace }
            '}' => { lx.bump(); TokenKind::RBrace }
            ',' => { lx.bump(); TokenKind::Comma }
            ':' => { lx.bump(); TokenKind::Colon }
            ';' => { lx.bump(); TokenKind::Semi }
            '.' if lx.peek_next().map(|c| c.is_ascii_digit()).unwrap_or(false) => TokenKind::Number(lx.lex_number().map_err(|msg| LexError { msg, line, col, is_eof: false })?),
            '.' => { lx.bump(); TokenKind::Dot }
            '+' => { lx.bump(); if lx.peek() == Some('=') { lx.bump(); TokenKind::PlusEq } else { TokenKind::Plus } }
            '-' => { lx.bump(); if lx.peek() == Some('=') { lx.bump(); TokenKind::MinusEq } else { TokenKind::Minus } }
            '%' => { lx.bump(); if lx.peek() == Some('=') { lx.bump(); TokenKind::PercentEq } else { TokenKind::Percent } }
            '*' => {
                lx.bump();
                if lx.peek() == Some('*') {
                    lx.bump();
                    if lx.peek() == Some('=') { lx.bump(); TokenKind::StarStarEq } else { TokenKind::StarStar }
                } else if lx.peek() == Some('=') { lx.bump(); TokenKind::StarEq } else { TokenKind::Star }
            }
            '/' => {
                lx.bump();
                if lx.peek() == Some('=') { lx.bump(); TokenKind::SlashEq } else { TokenKind::Slash }
            }
            '=' => {
                lx.bump();
                if lx.peek() == Some('=') { lx.bump(); TokenKind::EqEq }
                else if lx.peek() == Some('>') { lx.bump(); TokenKind::Arrow }
                else { TokenKind::Assign }
            }
            '!' => {
                if lx.peek_next() == Some('=') { lx.bump(); lx.bump(); TokenKind::NotEq }
                else { return Err(LexError { msg: "unexpected character '!' (use 'not' for negation, '!=' still works)".to_string(), line, col, is_eof: false }); }
            }
            '<' => { lx.bump(); if lx.peek() == Some('<') { lx.bump(); TokenKind::Shl } else if lx.peek() == Some('=') { lx.bump(); TokenKind::LtEq } else { TokenKind::Lt } }
            '>' => { lx.bump(); if lx.peek() == Some('>') { lx.bump(); TokenKind::Shr } else if lx.peek() == Some('=') { lx.bump(); TokenKind::GtEq } else { TokenKind::Gt } }
            '&' => { lx.bump(); TokenKind::Amp }
            '|' => { lx.bump(); TokenKind::Pipe }
            '^' => { lx.bump(); TokenKind::Caret }
            '~' => { lx.bump(); TokenKind::Tilde }
            '"' | '\'' => TokenKind::Str(lx.lex_string(ch)?),
            c if c.is_ascii_digit() => TokenKind::Number(lx.lex_number().map_err(|msg| LexError { msg, line, col, is_eof: false })?),
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(c) = lx.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' { name.push(c); lx.bump(); } else { break; }
                }
                match name.as_str() {
                    "function" => TokenKind::FunctionKw,
                    "and" => TokenKind::AndKw,
                    "or" => TokenKind::OrKw,
                    "not" => TokenKind::NotKw,
                    "if" => TokenKind::If,
                    "elif" => TokenKind::Elif,
                    "else" => TokenKind::Else,
                    "while" => TokenKind::While,
                    "for" => TokenKind::For,
                    "in" => TokenKind::In,
                    "return" => TokenKind::Return,
                    "break" => TokenKind::Break,
                    "continue" => TokenKind::Continue,
                    "try" => TokenKind::Try,
                    "catch" => TokenKind::Catch,
                    "finally" => TokenKind::Finally,
                    "throw" => TokenKind::Throw,
                    "true" => TokenKind::TrueLit,
                    "false" => TokenKind::FalseLit,
                    "none" => TokenKind::NoneLit,
                    _ => TokenKind::Ident(name),
                }
            }
            other => return Err(LexError { msg: format!("unexpected character '{}'", other), line, col, is_eof: false }),
        };
        tokens.push(lx.token(kind, line, col));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(source: &str) -> Vec<TokenKind> {
        lex(source).expect("lex").into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn integer_and_float_literals() {
        assert_eq!(kinds("42"), vec![TokenKind::Number(Number::Int(42)), TokenKind::Eof]);
        assert_eq!(kinds("9223372036854775807"), vec![TokenKind::Number(Number::Int(i64::MAX)), TokenKind::Eof]);
        assert_eq!(kinds("42.0"), vec![TokenKind::Number(Number::Float(42.0)), TokenKind::Eof]);
        assert_eq!(kinds(".5"), vec![TokenKind::Number(Number::Float(0.5)), TokenKind::Eof]);
        assert_eq!(kinds("1.5"), vec![TokenKind::Number(Number::Float(1.5)), TokenKind::Eof]);
        assert_eq!(kinds("1e3"), vec![TokenKind::Number(Number::Float(1000.0)), TokenKind::Eof]);
        assert_eq!(kinds("1e+3"), vec![TokenKind::Number(Number::Float(1000.0)), TokenKind::Eof]);
        assert_eq!(kinds("1e-2"), vec![TokenKind::Number(Number::Float(0.01)), TokenKind::Eof]);
        assert_eq!(kinds("1E2"), vec![TokenKind::Number(Number::Float(100.0)), TokenKind::Eof]);
        assert_eq!(kinds("1.5e2"), vec![TokenKind::Number(Number::Float(150.0)), TokenKind::Eof]);
    }

    #[test]
    fn number_literal_edge_lexing() {
        // 1. lexes as integer 1 followed by Dot (fraction needs a digit after the dot).
        assert_eq!(kinds("1."), vec![TokenKind::Number(Number::Int(1)), TokenKind::Dot, TokenKind::Eof]);
        // Exponent without digits is not consumed: 1e is 1 then identifier e.
        assert_eq!(kinds("1e"), vec![TokenKind::Number(Number::Int(1)), TokenKind::Ident("e".to_string()), TokenKind::Eof]);
        assert_eq!(kinds("1e+"), vec![TokenKind::Number(Number::Int(1)), TokenKind::Ident("e".to_string()), TokenKind::Plus, TokenKind::Eof]);
        // No separators: 1_000 is 1 then identifier _000.
        assert_eq!(kinds("1_000"), vec![TokenKind::Number(Number::Int(1)), TokenKind::Ident("_000".to_string()), TokenKind::Eof]);
    }

    #[test]
    fn integer_literal_out_of_range() {
        let err = lex("9223372036854775808").unwrap_err();
        assert_eq!(err.msg, "integer literal out of range");
        assert_eq!(err.line, 1);
        let err = lex("99999999999999999999999999").unwrap_err();
        assert_eq!(err.msg, "integer literal out of range");
        // Largest float literal is fine.
        assert_eq!(kinds("9223372036854775808.0"), vec![TokenKind::Number(Number::Float(9223372036854775808.0)), TokenKind::Eof]);
    }

    #[test]
    fn bitwise_operator_tokens() {
        assert_eq!(
            kinds("1 & 2 | 3 ^ 4 ~ 5 << 6 >> 7"),
            vec![
                TokenKind::Number(Number::Int(1)), TokenKind::Amp,
                TokenKind::Number(Number::Int(2)), TokenKind::Pipe,
                TokenKind::Number(Number::Int(3)), TokenKind::Caret,
                TokenKind::Number(Number::Int(4)), TokenKind::Tilde,
                TokenKind::Number(Number::Int(5)), TokenKind::Shl,
                TokenKind::Number(Number::Int(6)), TokenKind::Shr,
                TokenKind::Number(Number::Int(7)), TokenKind::Eof,
            ]
        );
        assert_eq!(kinds("a != b"), vec![TokenKind::Ident("a".to_string()), TokenKind::NotEq, TokenKind::Ident("b".to_string()), TokenKind::Eof]);
        let err = lex("a ! b").unwrap_err();
        assert!(err.msg.contains("use 'not' for negation"), "{}", err.msg);
    }

    #[test]
    fn elif_is_a_keyword_token_not_an_identifier() {
        let tokens = lex("elif").expect("lex");
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].kind, TokenKind::Elif);
        assert_eq!((tokens[0].line, tokens[0].col), (1, 1));
        assert_eq!(describe(&tokens[0].kind), "'elif'");
        assert_eq!(tokens[1].kind, TokenKind::Eof);
    }

    #[test]
    fn elif_token_position_after_newline() {
        let tokens = lex("}\nelif true {").expect("lex");
        let elif = &tokens[1];
        assert_eq!(elif.kind, TokenKind::Elif);
        assert_eq!((elif.line, elif.col), (2, 1));
    }

    #[test]
    fn identifiers_containing_elif_stay_identifiers() {
        for source in ["elifx", "myelif", "elif_", "elif1"] {
            let tokens = lex(source).expect("lex");
            assert_eq!(tokens[0].kind, TokenKind::Ident(source.to_string()), "{source}");
        }
    }
}
