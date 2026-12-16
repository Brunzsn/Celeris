use crate::number::Number;
use levitas_diagnostics::Span;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Number(Number),
    Str(String),
    Bytes(Vec<u8>),
    FunctionKw,
    AsyncKw,
    AwaitKw,
    EnumKw,
    MatchKw,
    RecordKw,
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
    ImportKw,
    FromKw,
    AsKw,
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
    Newline,
    FStr(Vec<FStrPart>),
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FStrPart {
    Text(String),
    Expr {
        tokens: Vec<Token>,
        line: usize,
        col: usize,
        end_line: usize,
        end_col: usize,
        span: Span,
    },
    UnmatchedBrace { line: usize, col: usize, span: Span },
    Unterminated { line: usize, col: usize, span: Span, is_eof: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct LexError {
    pub msg: String,
    pub line: usize,
    pub col: usize,
    pub span: Span,
    pub is_eof: bool,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.msg)
    }
}
impl std::error::Error for LexError {}

/// Non-semantic source text retained by the tooling lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriviaKind {
    Whitespace,
    LineComment,
    BlockComment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trivia {
    pub kind: TriviaKind,
    pub span: Span,
}

/// Tooling lexer output: tokens plus the trivia between them. Tokens and
/// trivia together account for every byte of the source.
#[derive(Debug, Clone, Default)]
pub struct Lexed {
    pub tokens: Vec<Token>,
    pub trivia: Vec<Trivia>,
}

impl Lexed {
    pub fn comments(&self) -> impl Iterator<Item = &Trivia> {
        self.trivia.iter().filter(|t| matches!(t.kind, TriviaKind::LineComment | TriviaKind::BlockComment))
    }
}

pub fn describe(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Ident(name) => format!("identifier '{}'", name),
        TokenKind::Number(n) => format!("number '{}'", crate::number::format_number(*n)),
        TokenKind::Str(_) => "string".to_string(),
        TokenKind::Bytes(_) => "bytes".to_string(),
        TokenKind::FStr(_) => "formatted string".to_string(),
        TokenKind::FunctionKw => "'function'".to_string(),
        TokenKind::AsyncKw => "'async'".to_string(),
        TokenKind::AwaitKw => "'await'".to_string(),
        TokenKind::EnumKw => "'enum'".to_string(),
        TokenKind::MatchKw => "'match'".to_string(),
        TokenKind::RecordKw => "'record'".to_string(),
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
        TokenKind::ImportKw => "'import'".to_string(),
        TokenKind::FromKw => "'from'".to_string(),
        TokenKind::AsKw => "'as'".to_string(),
        TokenKind::Newline => "'newline'".to_string(),

        TokenKind::Eof => "end of input".to_string(),
        TokenKind::Star => "'*'".to_string(),
        TokenKind::Comma => "','".to_string(),
        TokenKind::LParen => "'('".to_string(),
        TokenKind::RParen => "')'".to_string(),
        TokenKind::Dot => "'.'".to_string(),
        _ => format!("{:?}", kind),
    }
}

enum InterpOutcome {
    Closed { tokens: Vec<Token>, end_line: usize, end_col: usize },
    UnterminatedQuote { tokens: Vec<Token> },
    UnterminatedEof { tokens: Vec<Token> },
}
/// Find the innermost unterminated-interpolation marker inside already-lexed
/// interpolation tokens (from nested formatted strings), if any. Used so an
/// outer interpolation that hits EOF/quote reports the innermost `{`.
fn find_unterminated_in_tokens(tokens: &[Token]) -> Option<(usize, usize, Span, bool)> {
    for tok in tokens {
        if let TokenKind::FStr(parts) = &tok.kind {
            if let Some(found) = find_unterminated_in_parts(parts) {
                return Some(found);
            }
        }
    }
    None
}

fn find_unterminated_in_parts(parts: &[FStrPart]) -> Option<(usize, usize, Span, bool)> {
    for part in parts {
        match part {
            FStrPart::Unterminated { line, col, span, is_eof } => return Some((*line, *col, *span, *is_eof)),
            FStrPart::Expr { tokens, .. } => {
                if let Some(found) = find_unterminated_in_tokens(tokens) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

#[inline]
fn is_ascii_ws_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> Lexer<'a> {
    #[inline]
    fn peek_byte(&self) -> Option<u8> { self.bytes.get(self.pos).copied() }
    #[inline]
    fn byte_at(&self, offset: usize) -> Option<u8> { self.bytes.get(offset).copied() }
    #[inline]
    fn char_at(&self, i: usize) -> Option<char> { self.src.get(i..).and_then(|s| s.chars().next()) }
    #[inline]
    fn bump_ascii(&mut self) {
        let b = self.bytes[self.pos];
        self.pos += 1;
        if b == b'\n' { self.line += 1; self.col = 1; } else { self.col += 1; }
    }
    #[inline]
    fn bump_char(&mut self) -> Option<char> {
        let b = *self.bytes.get(self.pos)?;
        if b < 0x80 {
            self.pos += 1;
            if b == b'\n' { self.line += 1; self.col = 1; } else { self.col += 1; }
            Some(b as char)
        } else {
            let ch = self.src[self.pos..].chars().next()?;
            self.pos += ch.len_utf8();
            if ch == '\n' { self.line += 1; self.col = 1; } else { self.col += 1; }
            Some(ch)
        }
    }
    fn error(&self, msg: impl Into<String>) -> LexError {
        LexError { msg: msg.into(), line: self.line, col: self.col, span: Span::point(self.pos), is_eof: false }
    }
    fn error_from(&self, line: usize, col: usize, start_pos: usize, msg: impl Into<String>, is_eof: bool) -> LexError {
        let end = self.pos.max(start_pos);
        LexError { msg: msg.into(), line, col, span: Span::new(start_pos, end), is_eof }
    }
    #[inline]
    fn token(&self, kind: TokenKind, line: usize, col: usize, start_pos: usize) -> Token {
        Token { kind, line, col, span: Span::new(start_pos, self.pos) }
    }

    fn skip_ws_and_comments(
        &mut self,
        tokens: &mut Vec<Token>,
        mut trivia: Option<&mut Vec<Trivia>>,
    ) -> Result<(), LexError> {
        loop {
            match self.peek_byte() {
                Some(b) if b < 0x80 && is_ascii_ws_byte(b) => {
                    // A real newline is a significant token (SPEC 3.1). Newlines
                    // inside block comments are consumed below without emitting one.
                    if b == b'\n' {
                        let start_pos = self.pos;
                        let (line, col) = (self.line, self.col);
                        self.bump_ascii();
                        tokens.push(self.token(TokenKind::Newline, line, col, start_pos));
                    } else {
                        let start_pos = self.pos;
                        while let Some(nb) = self.peek_byte() {
                            if nb == b'\n' { break; }
                            if nb < 0x80 {
                                if !is_ascii_ws_byte(nb) { break; }
                                self.bump_ascii();
                            } else {
                                let ch = self.char_at(self.pos).expect("valid char boundary");
                                if !ch.is_whitespace() { break; }
                                self.bump_char();
                            }
                        }
                        if let Some(trivia) = trivia.as_deref_mut() {
                            trivia.push(Trivia {
                                kind: TriviaKind::Whitespace,
                                span: Span::new(start_pos, self.pos),
                            });
                        }
                    }
                }
                Some(b) if b >= 0x80 => {
                    let ch = self.char_at(self.pos).expect("valid char boundary");
                    if !ch.is_whitespace() { return Ok(()); }
                    let start_pos = self.pos;
                    while let Some(ch) = self.char_at(self.pos) {
                        if ch == '\n' || !ch.is_whitespace() { break; }
                        self.bump_char();
                    }
                    if let Some(trivia) = trivia.as_deref_mut() {
                        trivia.push(Trivia {
                            kind: TriviaKind::Whitespace,
                            span: Span::new(start_pos, self.pos),
                        });
                    }
                }
                Some(b'/') if self.byte_at(self.pos + 1) == Some(b'/') => {
                    let start_pos = self.pos;
                    self.pos += 2;
                    self.col += 2;
                    while let Some(&cb) = self.bytes.get(self.pos) {
                        if cb == b'\n' { break; }
                        if cb < 0x80 { self.pos += 1; self.col += 1; } else { self.bump_char(); }
                    }
                    if let Some(trivia) = trivia.as_deref_mut() {
                        trivia.push(Trivia {
                            kind: TriviaKind::LineComment,
                            span: Span::new(start_pos, self.pos),
                        });
                    }
                }
                Some(b'/') if self.byte_at(self.pos + 1) == Some(b'*') => {
                    let start_pos = self.pos;
                    let start_line = self.line;
                    let start_col = self.col;
                    self.pos += 2;
                    self.col += 2;
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek_byte() {
                            None => return Err(self.error_from(start_line, start_col, start_pos, "unterminated block comment", true)),
                            Some(b'/') if self.byte_at(self.pos + 1) == Some(b'*') => { self.pos += 2; self.col += 2; depth += 1; }
                            Some(b'*') if self.byte_at(self.pos + 1) == Some(b'/') => { self.pos += 2; self.col += 2; depth -= 1; }
                            Some(b'\n') => { self.bump_ascii(); }
                            Some(cb) if cb < 0x80 => { self.bump_ascii(); }
                            Some(_) => { self.bump_char(); }
                        }
                    }
                    if let Some(trivia) = trivia.as_deref_mut() {
                        trivia.push(Trivia {
                            kind: TriviaKind::BlockComment,
                            span: Span::new(start_pos, self.pos),
                        });
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn lex_string(&mut self, quote: u8, start_pos: usize) -> Result<String, LexError> {
        self.bump_ascii(); // opening quote
        let content_start = self.pos;
        // Fast path: a string without escapes is just a slice copy.
        let mut i = content_start;
        let mut chars = 0usize;
        while let Some(&b) = self.bytes.get(i) {
            if b == quote {
                let out = self.src[content_start..i].to_string();
                self.pos = i + 1;
                self.col += chars + 1;
                return Ok(out);
            }
            if b == b'\\' || b == b'\n' { break; }
            if b < 0x80 {
                i += 1;
                chars += 1;
            } else {
                let ch = self.src[i..].chars().next().expect("valid char boundary");
                i += ch.len_utf8();
                chars += 1;
            }
        }
        let mut out = String::new();
        if i > content_start {
            out.push_str(&self.src[content_start..i]);
            self.pos = i;
            self.col += chars;
        }
        let quote_ch = quote as char;
        loop {
            match self.bump_char() {
                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated string", true)),
                Some(c) if c == quote_ch => return Ok(out),
                Some('\n') => return Err(self.error("unterminated string (newline in string)")),
                Some('\\') => {
                    match self.bump_char() {
                        None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated string", true)),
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

    fn lex_bytes(&mut self, start_pos: usize) -> Result<Vec<u8>, LexError> {
        self.bump_ascii(); // leading 'b'
        let quote = self.peek_byte().expect("quote after b checked by caller");
        self.bump_ascii();
        let mut out: Vec<u8> = Vec::new();
        let quote_ch = quote as char;
        loop {
            match self.bump_char() {
                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                Some(c) if c == quote_ch => return Ok(out),
                Some('\n') => return Err(self.error("unterminated bytes literal (newline in bytes literal)")),
                Some('\\') => {
                    match self.bump_char() {
                        None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                        Some('n') => out.push(b'\n'),
                        Some('t') => out.push(b'\t'),
                        Some('r') => out.push(b'\r'),
                        Some('0') => out.push(0),
                        Some('\\') => out.push(92),
                        Some('"') => out.push(b'"'),
                        Some('\'') => out.push(b'\''),
                        Some('x') => {
                            let hi = match self.bump_char() {
                                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                                Some(c) if c.is_ascii_hexdigit() => c,
                                Some(_) => return Err(self.error("invalid hex escape in bytes literal (expected two hex digits)")),
                            };
                            let lo = match self.bump_char() {
                                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                                Some(c) if c.is_ascii_hexdigit() => c,
                                Some(_) => return Err(self.error("invalid hex escape in bytes literal (expected two hex digits)")),
                            };
                            out.push((hi.to_digit(16).unwrap() * 16 + lo.to_digit(16).unwrap()) as u8);
                        }
                        Some(other) => return Err(self.error(format!("unknown escape sequence '\\{}'", other))),
                    }
                }
                Some(c) => {
                    if !c.is_ascii() {
                        return Err(self.error("non-ASCII character in bytes literal (use \\xNN escapes)"));
                    } else if !(' '..='~').contains(&c) {
                        return Err(self.error("control character in bytes literal (use an escape)"));
                    } else {
                        out.push(c as u8);
                    }
                }
            }
        }
    }

    fn formatted_newline_error(&mut self) -> LexError {
        let start_pos = self.pos;
        self.bump_ascii(); // the newline
        self.error_from(self.line, self.col, start_pos, "unterminated formatted string (newline in formatted string)", false)
    }

    fn formatted_eof_error(&self) -> LexError {
        LexError {
            msg: "unterminated formatted string".to_string(),
            line: self.line,
            col: self.col,
            span: Span::point(self.pos),
            is_eof: true,
        }
    }

    /// Whitespace/comment skipping inside an interpolation: a raw newline
    /// anywhere in a formatted string is a lex error.
    fn skip_ws_interp(&mut self) -> Result<(), LexError> {
        loop {
            match self.peek_byte() {
                Some(b'\n') => return Err(self.formatted_newline_error()),
                Some(b) if b < 0x80 && is_ascii_ws_byte(b) => { self.bump_ascii(); }
                Some(b) if b >= 0x80 => {
                    let ch = self.char_at(self.pos).expect("valid char boundary");
                    if ch.is_whitespace() { self.bump_char(); } else { return Ok(()); }
                }
                Some(b'/') if self.byte_at(self.pos + 1) == Some(b'/') => {
                    while let Some(&cb) = self.bytes.get(self.pos) {
                        if cb == b'\n' { break; }
                        if cb < 0x80 { self.pos += 1; self.col += 1; } else { self.bump_char(); }
                    }
                }
                Some(b'/') if self.byte_at(self.pos + 1) == Some(b'*') => {
                    let start_pos = self.pos;
                    let start_line = self.line;
                    let start_col = self.col;
                    self.pos += 2;
                    self.col += 2;
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek_byte() {
                            None => return Err(self.error_from(start_line, start_col, start_pos, "unterminated block comment", true)),
                            Some(b'\n') => return Err(self.formatted_newline_error()),
                            Some(b'/') if self.byte_at(self.pos + 1) == Some(b'*') => { self.pos += 2; self.col += 2; depth += 1; }
                            Some(b'*') if self.byte_at(self.pos + 1) == Some(b'/') => { self.pos += 2; self.col += 2; depth -= 1; }
                            Some(cb) if cb < 0x80 => { self.bump_ascii(); }
                            Some(_) => { self.bump_char(); }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    /// Whether the quote at the current position starts an inner string
    /// literal (rather than being the outer formatted string's closing
    /// quote). True only if that string closes on this line and a matching
    /// interpolation-closing `}` still follows it; otherwise the quote is
    /// the outer closer reached before the interpolation's `}`.
    fn quote_starts_inner_string(&self, quote: u8) -> bool {
        // Phase 1: find the candidate string's closing quote.
        let mut i = self.pos + 1;
        loop {
            match self.bytes.get(i).copied() {
                None | Some(b'\n') => return false,
                Some(b'\\') => {
                    i += 1;
                    match self.char_at(i) {
                        Some(ch) => i += ch.len_utf8(),
                        None => return false,
                    }
                }
                Some(b) if b == quote => { i += 1; break; }
                Some(b) if b < 0x80 => { i += 1; }
                Some(_) => {
                    let ch = self.char_at(i).expect("valid char boundary");
                    i += ch.len_utf8();
                }
            }
        }
        // Phase 2: scan the rest of the line (skipping nested strings and
        // tracking brackets) for the interpolation's closing `}`.
        let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
        while let Some(&c) = self.bytes.get(i) {
            match c {
                b'\n' => return false,
                b'"' | b'\'' => {
                    // Skip a nested string literal.
                    let q = c;
                    i += 1;
                    loop {
                        match self.bytes.get(i).copied() {
                            None | Some(b'\n') => return false,
                            Some(b'\\') => {
                                i += 1;
                                match self.char_at(i) {
                                    Some(ch) => i += ch.len_utf8(),
                                    None => return false,
                                }
                            }
                            Some(c2) if c2 == q => { i += 1; break; }
                            Some(b2) if b2 < 0x80 => { i += 1; }
                            Some(_) => {
                                let ch = self.char_at(i).expect("valid char boundary");
                                i += ch.len_utf8();
                            }
                        }
                    }
                }
                b'(' => { paren += 1; i += 1; }
                b')' => { if paren > 0 { paren -= 1; } i += 1; }
                b'[' => { bracket += 1; i += 1; }
                b']' => { if bracket > 0 { bracket -= 1; } i += 1; }
                b'{' => { brace += 1; i += 1; }
                b'}' => {
                    if paren == 0 && bracket == 0 && brace == 0 { return true; }
                    if brace > 0 { brace -= 1; }
                    i += 1;
                }
                b if b < 0x80 => { i += 1; }
                _ => {
                    let ch = self.char_at(i).expect("valid char boundary");
                    i += ch.len_utf8();
                }
            }
        }
        false
    }
    /// Lex the tokens of one interpolation body (the text after `{`).
    /// Stops at the matching top-level `}`, the closing outer quote, or EOF.
    fn lex_interp_tokens(&mut self, outer_quote: u8) -> Result<InterpOutcome, LexError> {
        let mut tokens: Vec<Token> = Vec::new();
        let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
        let mut prev_operand_end = false;
        loop {
            self.skip_ws_interp()?;
            let Some(ch) = self.peek_byte() else {
                return Ok(InterpOutcome::UnterminatedEof { tokens });
            };
            // A same-quote character where an operand just ended is the
            // outer closing quote reached before the interpolation's `}`
            // only when it does not start a (closed) inner string literal;
            // an inner string is matched as a string so that e.g. adjacent
            // string literals produce the normal expression parse error.
            if ch == outer_quote && prev_operand_end && !self.quote_starts_inner_string(ch) {
                self.bump_ascii();
                return Ok(InterpOutcome::UnterminatedQuote { tokens });
            }
            if ch == b'}' && paren == 0 && bracket == 0 && brace == 0 {
                let (end_line, end_col) = (self.line, self.col);
                self.bump_ascii();
                return Ok(InterpOutcome::Closed { tokens, end_line, end_col });
            }
            let tok = match self.lex_one_token() {
                Ok(tok) => tok,
                Err(e) => {
                    // A newline/EOF inside a nested plain string is still
                    // inside the formatted string: report the formatted
                    // string's own error (keeping the position).
                    let LexError { msg, line, col, span, is_eof } = e;
                    return Err(match msg.as_str() {
                        "unterminated string (newline in string)" => LexError {
                            msg: "unterminated formatted string (newline in formatted string)".to_string(),
                            line, col, span, is_eof: false,
                        },
                        "unterminated string" => LexError {
                            msg: "unterminated formatted string".to_string(),
                            line, col, span, is_eof: true,
                        },
                        _ => LexError { msg, line, col, span, is_eof },
                    });
                }
            };
            match &tok.kind {
                TokenKind::LParen => paren += 1,
                TokenKind::RParen => { if paren > 0 { paren -= 1; } }
                TokenKind::LBracket => bracket += 1,
                TokenKind::RBracket => { if bracket > 0 { bracket -= 1; } }
                TokenKind::LBrace => brace += 1,
                TokenKind::RBrace => { if brace > 0 { brace -= 1; } }
                _ => {}
            }
            prev_operand_end = matches!(
                tok.kind,
                TokenKind::Ident(_) | TokenKind::Number(_) | TokenKind::Str(_) | TokenKind::Bytes(_) | TokenKind::FStr(_)
                    | TokenKind::TrueLit | TokenKind::FalseLit | TokenKind::NoneLit
                    | TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace
            );
            tokens.push(tok);
        }
    }

    /// Lex a formatted string literal. The lexer is positioned on the `f`;
    /// the next character is the opening quote.
    fn lex_formatted_string(&mut self) -> Result<Vec<FStrPart>, LexError> {
        self.bump_ascii(); // 'f'
        let quote = self.peek_byte().expect("opening quote checked by caller");
        self.bump_ascii();
        let mut parts: Vec<FStrPart> = Vec::new();
        let mut literal = String::new();
        loop {
            match self.peek_byte() {
                None => return Err(self.formatted_eof_error()),
                Some(b'\n') => return Err(self.formatted_newline_error()),
                Some(b'\\') => {
                    self.bump_ascii();
                    match self.bump_char() {
                        None => return Err(self.formatted_eof_error()),
                        Some('n') => literal.push('\n'),
                        Some('t') => literal.push('\t'),
                        Some('r') => literal.push('\r'),
                        Some('0') => literal.push('\0'),
                        Some('\\') => literal.push('\\'),
                        Some('"') => literal.push('"'),
                        Some('\'') => literal.push('\''),
                        Some(other) => return Err(self.error(format!("unknown escape sequence '\\{}'", other))),
                    }
                }
                Some(b) if b == quote => {
                    self.bump_ascii();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    return Ok(parts);
                }
                Some(b'{') if self.byte_at(self.pos + 1) == Some(b'{') => {
                    self.pos += 2;
                    self.col += 2;
                    literal.push('{');
                }
                Some(b'{') => {
                    let open_pos = self.pos;
                    let (line, col) = (self.line, self.col);
                    self.bump_ascii();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    match self.lex_interp_tokens(quote)? {
                        InterpOutcome::Closed { tokens, end_line, end_col } => {
                            let span = Span::new(open_pos, self.pos);
                            parts.push(FStrPart::Expr { tokens, line, col, end_line, end_col, span });
                        }
                        InterpOutcome::UnterminatedQuote { tokens } => {
                            // Surface the innermost unterminated interpolation, if any.
                            let span = Span::new(open_pos, self.pos);
                            let (line, col, span, is_eof) = find_unterminated_in_tokens(&tokens).unwrap_or((line, col, span, false));
                            parts.push(FStrPart::Unterminated { line, col, span, is_eof });
                            return Ok(parts);
                        }
                        InterpOutcome::UnterminatedEof { tokens } => {
                            let span = Span::new(open_pos, self.pos);
                            let (line, col, span, is_eof) = find_unterminated_in_tokens(&tokens).unwrap_or((line, col, span, true));
                            parts.push(FStrPart::Unterminated { line, col, span, is_eof });
                            return Ok(parts);
                        }
                    }
                }
                Some(b'}') if self.byte_at(self.pos + 1) == Some(b'}') => {
                    self.pos += 2;
                    self.col += 2;
                    literal.push('}');
                }
                Some(b'}') => {
                    let brace_pos = self.pos;
                    let (line, col) = (self.line, self.col);
                    self.bump_ascii();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    let span = Span::new(brace_pos, self.pos);
                    parts.push(FStrPart::UnmatchedBrace { line, col, span });
                }
                Some(b) if b < 0x80 => { self.bump_ascii(); literal.push(b as char); }
                Some(_) => { let ch = self.bump_char().expect("valid char boundary"); literal.push(ch); }
            }
        }
    }

    fn lex_number(&mut self) -> Result<Number, String> {
        let start = self.pos;
        let mut is_float = false;
        let mut int_val: u64 = 0;
        let mut overflow = false;
        let take_digit = |lx: &mut Self, int_val: &mut u64, overflow: &mut bool| {
            let d = (lx.bytes[lx.pos] - b'0') as u64;
            lx.bump_ascii();
            if !*overflow {
                match int_val.checked_mul(10).and_then(|v| v.checked_add(d)) {
                    Some(v) => *int_val = v,
                    None => *overflow = true,
                }
            }
        };
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_digit() { take_digit(self, &mut int_val, &mut overflow); } else { break; }
        }
        if self.peek_byte() == Some(b'.') && self.byte_at(self.pos + 1).map(|b| b.is_ascii_digit()).unwrap_or(false) {
            is_float = true;
            self.bump_ascii();
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() { take_digit(self, &mut int_val, &mut overflow); } else { break; }
            }
        }
        // Exponent is only consumed when digits actually follow (so 1e stays 1 + ident e).
        let exp_start = self.pos;
        let has_exp_digits = {
            let mut i = exp_start + 1;
            if matches!(self.byte_at(i), Some(b'+') | Some(b'-')) { i += 1; }
            self.byte_at(i).map(|b| b.is_ascii_digit()).unwrap_or(false)
        };
        if matches!(self.peek_byte(), Some(b'e') | Some(b'E')) && has_exp_digits {
            is_float = true;
            self.bump_ascii();
            if matches!(self.peek_byte(), Some(b'+') | Some(b'-')) { self.bump_ascii(); }
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() { self.bump_ascii(); } else { break; }
            }
        }
        if is_float {
            Ok(Number::Float(self.src[start..self.pos].parse::<f64>().unwrap_or(0.0)))
        } else if overflow || int_val > i64::MAX as u64 {
            Err("integer literal out of range".to_string())
        } else {
            Ok(Number::Int(int_val as i64))
        }
    }
}

pub fn lex(source: &str) -> Result<Vec<Token>, LexError> {
    lex_impl(source, false).map(|lexed| lexed.tokens)
}

/// Tooling-mode lexing: keeps comments and whitespace as trivia so tools can
/// preserve/find them alongside the token stream.
pub fn lex_with_trivia(source: &str) -> Result<Lexed, LexError> {
    lex_impl(source, true)
}

fn lex_impl(source: &str, preserve_trivia: bool) -> Result<Lexed, LexError> {
    let mut lx = Lexer { src: source, bytes: source.as_bytes(), pos: 0, line: 1, col: 1 };
    let mut tokens = Vec::with_capacity(source.len() / 6 + 16);
    let mut trivia = Vec::new();
    loop {
        if preserve_trivia {
            lx.skip_ws_and_comments(&mut tokens, Some(&mut trivia))?;
        } else {
            loop {
                match lx.peek_byte() {
                    Some(b' ') | Some(b'\t') | Some(b'\r') | Some(0x0B) | Some(0x0C) => {
                        while let Some(wb) = lx.peek_byte() {
                            if wb < 0x80 && is_ascii_ws_byte(wb) && wb != b'\n' {
                                lx.bump_ascii();
                            } else {
                                break;
                            }
                        }
                    }
                    Some(b'\n') => {
                        let start_pos = lx.pos;
                        let (line, col) = (lx.line, lx.col);
                        lx.bump_ascii();
                        tokens.push(lx.token(TokenKind::Newline, line, col, start_pos));
                    }
                    Some(b'/') if matches!(lx.byte_at(lx.pos + 1), Some(b'/') | Some(b'*')) => {
                        lx.skip_ws_and_comments(&mut tokens, None)?;
                    }
                    Some(b) if b >= 0x80 => {
                        let before = lx.pos;
                        lx.skip_ws_and_comments(&mut tokens, None)?;
                        if lx.pos == before { break; }
                    }
                    _ => break,
                }
            }
        }
        let tok = lx.lex_one_token()?;
        let is_eof = matches!(tok.kind, TokenKind::Eof);
        tokens.push(tok);
        if is_eof { return Ok(Lexed { tokens, trivia }); }
    }
}

impl Lexer<'_> {
    fn lex_one_token(&mut self) -> Result<Token, LexError> {
        let line = self.line; let col = self.col;
        let start_pos = self.pos;
        let Some(ch) = self.peek_byte() else {
            return Ok(self.token(TokenKind::Eof, line, col, start_pos));
        };
        let kind = match ch {
            b'(' => { self.bump_ascii(); TokenKind::LParen }
            b')' => { self.bump_ascii(); TokenKind::RParen }
            b'[' => { self.bump_ascii(); TokenKind::LBracket }
            b']' => { self.bump_ascii(); TokenKind::RBracket }
            b'{' => { self.bump_ascii(); TokenKind::LBrace }
            b'}' => { self.bump_ascii(); TokenKind::RBrace }
            b',' => { self.bump_ascii(); TokenKind::Comma }
            b':' => { self.bump_ascii(); TokenKind::Colon }
            b';' => { self.bump_ascii(); TokenKind::Semi }
            b'.' if self.byte_at(self.pos + 1).map(|c| c.is_ascii_digit()).unwrap_or(false) => TokenKind::Number(match self.lex_number() { Ok(n) => n, Err(msg) => return Err(self.error_from(line, col, start_pos, msg, false)) }),
            b'.' => { self.bump_ascii(); TokenKind::Dot }
            b'+' => { self.bump_ascii(); if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::PlusEq } else { TokenKind::Plus } }
            b'-' => { self.bump_ascii(); if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::MinusEq } else { TokenKind::Minus } }
            b'%' => { self.bump_ascii(); if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::PercentEq } else { TokenKind::Percent } }
            b'*' => {
                self.bump_ascii();
                if self.peek_byte() == Some(b'*') {
                    self.bump_ascii();
                    if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::StarStarEq } else { TokenKind::StarStar }
                } else if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::StarEq } else { TokenKind::Star }
            }
            b'/' => {
                self.bump_ascii();
                if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::SlashEq } else { TokenKind::Slash }
            }
            b'=' => {
                self.bump_ascii();
                if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::EqEq }
                else if self.peek_byte() == Some(b'>') { self.bump_ascii(); TokenKind::Arrow }
                else { TokenKind::Assign }
            }
            b'!' => {
                if self.byte_at(self.pos + 1) == Some(b'=') { self.pos += 2; self.col += 2; TokenKind::NotEq }
                else {
                    return Err(LexError {
                        msg: "unexpected character '!' (use 'not' for negation, '!=' still works)".to_string(),
                        line,
                        col,
                        span: Span::new(start_pos, start_pos + 1),
                        is_eof: false,
                    });
                }
            }
            b'<' => { self.bump_ascii(); if self.peek_byte() == Some(b'<') { self.bump_ascii(); TokenKind::Shl } else if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::LtEq } else { TokenKind::Lt } }
            b'>' => { self.bump_ascii(); if self.peek_byte() == Some(b'>') { self.bump_ascii(); TokenKind::Shr } else if self.peek_byte() == Some(b'=') { self.bump_ascii(); TokenKind::GtEq } else { TokenKind::Gt } }
            b'&' => { self.bump_ascii(); TokenKind::Amp }
            b'|' => { self.bump_ascii(); TokenKind::Pipe }
            b'^' => { self.bump_ascii(); TokenKind::Caret }
            b'~' => { self.bump_ascii(); TokenKind::Tilde }
            b'b' if matches!(self.byte_at(self.pos + 1), Some(b'"') | Some(b'\'')) => TokenKind::Bytes(self.lex_bytes(start_pos)?),
            b'f' if matches!(self.byte_at(self.pos + 1), Some(b'"') | Some(b'\'')) => TokenKind::FStr(self.lex_formatted_string()?),
            b'"' | b'\'' => TokenKind::Str(self.lex_string(ch, start_pos)?),
            b if b.is_ascii_digit() => TokenKind::Number(match self.lex_number() { Ok(n) => n, Err(msg) => return Err(self.error_from(line, col, start_pos, msg, false)) }),
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = self.pos;
                let mut end = start + 1;
                while let Some(&nb) = self.bytes.get(end) {
                    if nb.is_ascii_alphanumeric() || nb == b'_' { end += 1; } else { break; }
                }
                let word = &self.src[start..end];
                self.pos = end;
                self.col += end - start;
                match word {
                    "function" => TokenKind::FunctionKw,
                    "async" => TokenKind::AsyncKw,
                    "await" => TokenKind::AwaitKw,
                    "enum" => TokenKind::EnumKw,
                    "match" => TokenKind::MatchKw,
                    "record" => TokenKind::RecordKw,
                    "and" => TokenKind::AndKw,
                    "or" => TokenKind::OrKw,
                    "not" => TokenKind::NotKw,
                    "import" => TokenKind::ImportKw,
                    "from" => TokenKind::FromKw,
                    "as" => TokenKind::AsKw,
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
                    _ => TokenKind::Ident(word.to_string()),
                }
            }
            _ => {
                let other = self.char_at(self.pos).unwrap_or('\u{FFFD}');
                return Err(LexError {
                    msg: format!("unexpected character '{}'", other),
                    line,
                    col,
                    span: Span::new(start_pos, start_pos + other.len_utf8()),
                    is_eof: false,
                });
            }
        };
        Ok(self.token(kind, line, col, start_pos))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn first_token(source: &str) -> TokenKind {
        lex(source).expect("lex ok")[0].kind.clone()
    }

    #[test]
    fn bytes_literal_double_and_single_quotes() {
        assert_eq!(first_token(r#"b"hi""#), TokenKind::Bytes(b"hi".to_vec()));
        assert_eq!(first_token(r"b'hi'"), TokenKind::Bytes(b"hi".to_vec()));
        assert_eq!(first_token(r#"b"""#), TokenKind::Bytes(vec![]));
    }

    #[test]
    fn bytes_literal_escapes_and_hex() {
        assert_eq!(
            first_token(r#"b"\n\t\r\0\\\"\'\x41\x7a\xFF\x00""#),
            TokenKind::Bytes(vec![10, 9, 13, 0, 92, 34, 39, 65, 122, 255, 0])
        );
        // Upper- and lower-case hex digits both work; \' and \" work in either quote style.
        assert_eq!(first_token(r#"b'\x4A\x6b\'"'"#), TokenKind::Bytes(vec![0x4A, 0x6B, 39, 34]));
    }

    #[test]
    fn identifier_b_is_ordinary_elsewhere() {
        assert_eq!(first_token("b"), TokenKind::Ident("b".to_string()));
        assert_eq!(first_token("b = 1"), TokenKind::Ident("b".to_string()));
        assert_eq!(first_token("bytes"), TokenKind::Ident("bytes".to_string()));
        let toks = lex("b \"hi\"").expect("lex ok");
        assert_eq!(toks[0].kind, TokenKind::Ident("b".to_string()));
        assert_eq!(toks[1].kind, TokenKind::Str("hi".to_string()));
    }

    #[test]
    fn bytes_literal_non_ascii_error() {
        let e = lex("b\"héllo\"").unwrap_err();
        assert_eq!(e.msg, "non-ASCII character in bytes literal (use \\xNN escapes)");
        assert!(!e.is_eof);
    }

    #[test]
    fn bytes_literal_control_error() {
        let e = lex("b\"a\tb\"").unwrap_err();
        assert_eq!(e.msg, "control character in bytes literal (use an escape)");
        assert!(!e.is_eof);
        let e = lex("b\"a\u{7f}b\"").unwrap_err();
        assert_eq!(e.msg, "control character in bytes literal (use an escape)");
    }

    #[test]
    fn bytes_literal_invalid_hex_and_unknown_escape() {
        for src in [r#"b"\xZZ""#, r#"b"\x4""#, r#"b"\x""#, r#"b"\xg1""#] {
            let e = lex(src).unwrap_err();
            assert_eq!(e.msg, "invalid hex escape in bytes literal (expected two hex digits)", "src={src}");
            assert!(!e.is_eof);
        }
        let e = lex(r#"b"\q""#).unwrap_err();
        assert_eq!(e.msg, "unknown escape sequence '\\q'");
        let e = lex(r#"b"\u1234""#).unwrap_err();
        assert_eq!(e.msg, "unknown escape sequence '\\u'");
    }

    #[test]
    fn bytes_literal_newline_and_eof_errors() {
        let e = lex("b\"abc\nprint(1)").unwrap_err();
        assert_eq!(e.msg, "unterminated bytes literal (newline in bytes literal)");
        assert!(!e.is_eof);
        for src in [r#"b"abc"#, r#"b"abc\"#] {
            let e = lex(src).unwrap_err();
            assert_eq!(e.msg, "unterminated bytes literal", "src={src}");
            assert!(e.is_eof, "src={src}");
        }
    }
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
    fn real_newlines_emit_newline_tokens() {
        assert_eq!(
            kinds("a\n\n\r\nb"),
            vec![
                TokenKind::Ident("a".to_string()),
                TokenKind::Newline,
                TokenKind::Newline,
                TokenKind::Newline,
                TokenKind::Ident("b".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn block_comment_newlines_emit_no_token() {
        assert_eq!(
            kinds("a /* outer /* inner\nstill */ comment\n*/ b"),
            vec![
                TokenKind::Ident("a".to_string()),
                TokenKind::Ident("b".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn line_comment_newline_is_a_real_newline() {
        assert_eq!(
            kinds("a // comment\nb"),
            vec![
                TokenKind::Ident("a".to_string()),
                TokenKind::Newline,
                TokenKind::Ident("b".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn leading_dot_number_is_not_a_dot_token() {
        assert_eq!(
            kinds("a\n.5\nb.\nc"),
            vec![
                TokenKind::Ident("a".to_string()),
                TokenKind::Newline,
                TokenKind::Number(Number::Float(0.5)),
                TokenKind::Newline,
                TokenKind::Ident("b".to_string()),
                TokenKind::Dot,
                TokenKind::Newline,
                TokenKind::Ident("c".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn unterminated_block_comment_is_eof() {
        let err = lex("a /* comment\n").unwrap_err();
        assert!(err.is_eof);
        assert_eq!(err.msg, "unterminated block comment");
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
        let elif = tokens.iter().find(|t| t.kind == TokenKind::Elif).expect("elif token");
        assert_eq!(elif.kind, TokenKind::Elif);
        assert_eq!((elif.line, elif.col), (2, 1));
    }

    #[test]
    fn async_and_await_are_keyword_tokens() {
        let tokens = lex("async await").expect("lex");
        assert_eq!(tokens[0].kind, TokenKind::AsyncKw);
        assert_eq!(tokens[1].kind, TokenKind::AwaitKw);
        assert_eq!(describe(&tokens[0].kind), "'async'");
        assert_eq!(describe(&tokens[1].kind), "'await'");
        let tokens = lex("x\nawait t").expect("lex");
        let await_tok = tokens.iter().find(|t| t.kind == TokenKind::AwaitKw).expect("await token");
        assert_eq!((await_tok.line, await_tok.col), (2, 1));
    }

    #[test]
    fn identifiers_containing_async_or_await_stay_identifiers() {
        for source in ["asyncx", "awaitx", "myasync", "myawait", "async_", "await1"] {
            let tokens = lex(source).expect("lex");
            assert_eq!(tokens[0].kind, TokenKind::Ident(source.to_string()), "{source}");
        }
    }

    #[test]
    fn identifiers_containing_elif_stay_identifiers() {
        for source in ["elifx", "myelif", "elif_", "elif1"] {
            let tokens = lex(source).expect("lex");
            assert_eq!(tokens[0].kind, TokenKind::Ident(source.to_string()), "{source}");
        }
    }

    #[test]
    fn unicode_strings_and_columns_are_byte_spanned() {
        let source = "x = \"héllo\" y";
        let tokens = lex(source).expect("lex");
        assert_eq!(tokens[2].kind, TokenKind::Str("héllo".to_string()));
        assert_eq!(&source[tokens[2].span.start..tokens[2].span.end], "\"héllo\"");
        assert_eq!(tokens[3].kind, TokenKind::Ident("y".to_string()));
        assert_eq!((tokens[3].line, tokens[3].col), (1, 13));
    }

    #[test]
    fn non_ascii_unexpected_character_reports_its_byte_span() {
        let err = lex("é").unwrap_err();
        assert_eq!(err.msg, "unexpected character 'é'");
        assert_eq!((err.line, err.col), (1, 1));
        assert_eq!((err.span.start, err.span.end), (0, 2));
    }

    #[test]
    fn unicode_whitespace_separates_tokens_and_is_trivia_in_tool_mode() {
        let source = "a b";
        let tokens = lex(source).expect("lex");
        assert_eq!(kinds(source), vec![
            TokenKind::Ident("a".to_string()),
            TokenKind::Ident("b".to_string()),
            TokenKind::Eof,
        ]);
        assert_eq!((tokens[1].line, tokens[1].col), (1, 3));
        let lexed = lex_with_trivia(source).expect("lex with trivia");
        let trivia: Vec<_> = lexed.trivia.iter().map(|t| t.kind).collect();
        assert_eq!(trivia, vec![TriviaKind::Whitespace]);
    }
}
