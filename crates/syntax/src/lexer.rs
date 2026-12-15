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

struct Lexer {
    chars: Vec<char>,
    /// Byte offset of each char position (len = chars.len() + 1).
    offsets: Vec<usize>,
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
    fn byte_at(&self, pos: usize) -> usize {
        self.offsets.get(pos).copied().unwrap_or_else(|| self.offsets.last().copied().unwrap_or(0))
    }
    fn error(&self, msg: impl Into<String>) -> LexError {
        LexError { msg: msg.into(), line: self.line, col: self.col, span: Span::point(self.byte_at(self.pos)), is_eof: false }
    }
    fn error_from(&self, line: usize, col: usize, start_pos: usize, msg: impl Into<String>, is_eof: bool) -> LexError {
        let start = self.byte_at(start_pos);
        let end = self.byte_at(self.pos).max(start);
        LexError { msg: msg.into(), line, col, span: Span::new(start, end), is_eof }
    }
    fn token(&self, kind: TokenKind, line: usize, col: usize, start_pos: usize) -> Token {
        Token {
            kind,
            line,
            col,
            span: Span::new(self.byte_at(start_pos), self.byte_at(self.pos)),
        }
    }

    fn skip_ws_and_comments(
        &mut self,
        tokens: &mut Vec<Token>,
        mut trivia: Option<&mut Vec<Trivia>>,
    ) -> Result<(), LexError> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    // A real newline is a significant token (SPEC 3.1). Newlines
                    // inside block comments are consumed below without emitting one.
                    if c == '\n' {
                        let start_pos = self.pos;
                        let (line, col) = (self.line, self.col);
                        self.bump();
                        tokens.push(self.token(TokenKind::Newline, line, col, start_pos));
                    } else {
                        let start_pos = self.pos;
                        while matches!(self.peek(), Some(c) if c.is_whitespace() && c != '\n') {
                            self.bump();
                        }
                        if let Some(trivia) = trivia.as_deref_mut() {
                            trivia.push(Trivia {
                                kind: TriviaKind::Whitespace,
                                span: Span::new(self.byte_at(start_pos), self.byte_at(self.pos)),
                            });
                        }
                    }
                }
                Some('/') if self.peek_next() == Some('/') => {
                    let start_pos = self.pos;
                    while let Some(c) = self.peek() { if c == '\n' { break; } self.bump(); }
                    if let Some(trivia) = trivia.as_deref_mut() {
                        trivia.push(Trivia {
                            kind: TriviaKind::LineComment,
                            span: Span::new(self.byte_at(start_pos), self.byte_at(self.pos)),
                        });
                    }
                }
                Some('/') if self.peek_next() == Some('*') => {
                    let start_pos = self.pos;
                    let start_line = self.line; let start_col = self.col;
                    self.bump(); self.bump();
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek() {
                            None => return Err(self.error_from(start_line, start_col, start_pos, "unterminated block comment", true)),
                            Some('/') if self.peek_next() == Some('*') => { self.bump(); self.bump(); depth += 1; }
                            Some('*') if self.peek_next() == Some('/') => { self.bump(); self.bump(); depth -= 1; }
                            Some(_) => { self.bump(); }
                        }
                    }
                    if let Some(trivia) = trivia.as_deref_mut() {
                        trivia.push(Trivia {
                            kind: TriviaKind::BlockComment,
                            span: Span::new(self.byte_at(start_pos), self.byte_at(self.pos)),
                        });
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn lex_string(&mut self, quote: char, start_pos: usize) -> Result<String, LexError> {
        self.bump(); // opening quote
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated string", true)),
                Some(c) if c == quote => return Ok(out),
                Some('\n') => return Err(self.error("unterminated string (newline in string)")),
                Some('\\') => {
                    match self.bump() {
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
        self.bump(); // leading 'b'
        let quote = self.bump().expect("quote after b checked by caller");
        let mut out: Vec<u8> = Vec::new();
        loop {
            match self.bump() {
                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                Some(c) if c == quote => return Ok(out),
                Some('\n') => return Err(self.error("unterminated bytes literal (newline in bytes literal)")),
                Some('\\') => {
                    match self.bump() {
                        None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                        Some('n') => out.push(b'\n'),
                        Some('t') => out.push(b'\t'),
                        Some('r') => out.push(b'\r'),
                        Some('0') => out.push(0),
                        Some('\\') => out.push(92),
                        Some('"') => out.push(b'"'),
                        Some('\'') => out.push(b'\''),
                        Some('x') => {
                            let hi = match self.bump() {
                                None => return Err(self.error_from(self.line, self.col, start_pos, "unterminated bytes literal", true)),
                                Some(c) if c.is_ascii_hexdigit() => c,
                                Some(_) => return Err(self.error("invalid hex escape in bytes literal (expected two hex digits)")),
                            };
                            let lo = match self.bump() {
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
        self.bump(); // the newline
        self.error_from(self.line, self.col, start_pos, "unterminated formatted string (newline in formatted string)", false)
    }

    fn formatted_eof_error(&self) -> LexError {
        LexError {
            msg: "unterminated formatted string".to_string(),
            line: self.line,
            col: self.col,
            span: Span::point(self.byte_at(self.pos)),
            is_eof: true,
        }
    }

    /// Whitespace/comment skipping inside an interpolation: a raw newline
    /// anywhere in a formatted string is a lex error.
    fn skip_ws_interp(&mut self) -> Result<(), LexError> {
        loop {
            match self.peek() {
                Some('\n') => return Err(self.formatted_newline_error()),
                Some(c) if c.is_whitespace() => { self.bump(); }
                Some('/') if self.peek_next() == Some('/') => {
                    while let Some(c) = self.peek() { if c == '\n' { break; } self.bump(); }
                }
                Some('/') if self.peek_next() == Some('*') => {
                    let start_pos = self.pos;
                    let start_line = self.line; let start_col = self.col;
                    self.bump(); self.bump();
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek() {
                            None => return Err(self.error_from(start_line, start_col, start_pos, "unterminated block comment", true)),
                            Some('\n') => return Err(self.formatted_newline_error()),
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

    /// Whether the quote at the current position starts an inner string
    /// literal (rather than being the outer formatted string's closing
    /// quote). True only if that string closes on this line and a matching
    /// interpolation-closing `}` still follows it; otherwise the quote is
    /// the outer closer reached before the interpolation's `}`.
    fn quote_starts_inner_string(&self, quote: char) -> bool {
        // Phase 1: find the candidate string's closing quote.
        let mut i = self.pos + 1;
        loop {
            match self.chars.get(i).copied() {
                None | Some('\n') => return false,
                Some('\\') => { i += 2; }
                Some(c) if c == quote => { i += 1; break; }
                Some(_) => { i += 1; }
            }
        }
        // Phase 2: scan the rest of the line (skipping nested strings and
        // tracking brackets) for the interpolation's closing `}`.
        let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
        while let Some(c) = self.chars.get(i).copied() {
            match c {
                '\n' => return false,
                '"' | '\'' => {
                    // Skip a nested string literal.
                    let q = c;
                    i += 1;
                    loop {
                        match self.chars.get(i).copied() {
                            None | Some('\n') => return false,
                            Some('\\') => { i += 2; }
                            Some(c2) if c2 == q => { i += 1; break; }
                            Some(_) => { i += 1; }
                        }
                    }
                }
                '(' => { paren += 1; i += 1; }
                ')' => { if paren > 0 { paren -= 1; } i += 1; }
                '[' => { bracket += 1; i += 1; }
                ']' => { if bracket > 0 { bracket -= 1; } i += 1; }
                '{' => { brace += 1; i += 1; }
                '}' => {
                    if paren == 0 && bracket == 0 && brace == 0 { return true; }
                    if brace > 0 { brace -= 1; }
                    i += 1;
                }
                _ => { i += 1; }
            }
        }
        false
    }
    /// Lex the tokens of one interpolation body (the text after `{`).
    /// Stops at the matching top-level `}`, the closing outer quote, or EOF.
    fn lex_interp_tokens(&mut self, outer_quote: char) -> Result<InterpOutcome, LexError> {
        let mut tokens: Vec<Token> = Vec::new();
        let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
        let mut prev_operand_end = false;
        loop {
            self.skip_ws_interp()?;
            let Some(ch) = self.peek() else {
                return Ok(InterpOutcome::UnterminatedEof { tokens });
            };
            // A same-quote character where an operand just ended is the
            // outer closing quote reached before the interpolation's `}`
            // only when it does not start a (closed) inner string literal;
            // an inner string is matched as a string so that e.g. adjacent
            // string literals produce the normal expression parse error.
            if ch == outer_quote && prev_operand_end && !self.quote_starts_inner_string(ch) {
                self.bump();
                return Ok(InterpOutcome::UnterminatedQuote { tokens });
            }
            if ch == '}' && paren == 0 && bracket == 0 && brace == 0 {
                let (end_line, end_col) = (self.line, self.col);
                self.bump();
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
        self.bump(); // 'f'
        let quote = self.bump().expect("opening quote checked by caller");
        let mut parts: Vec<FStrPart> = Vec::new();
        let mut literal = String::new();
        loop {
            match self.peek() {
                None => return Err(self.formatted_eof_error()),
                Some('\n') => return Err(self.formatted_newline_error()),
                Some('\\') => {
                    self.bump();
                    match self.bump() {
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
                Some(c) if c == quote => {
                    self.bump();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    return Ok(parts);
                }
                Some('{') if self.peek_next() == Some('{') => {
                    self.bump(); self.bump();
                    literal.push('{');
                }
                Some('{') => {
                    let open_pos = self.pos;
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    match self.lex_interp_tokens(quote)? {
                        InterpOutcome::Closed { tokens, end_line, end_col } => {
                            let span = Span::new(self.byte_at(open_pos), self.byte_at(self.pos));
                            parts.push(FStrPart::Expr { tokens, line, col, end_line, end_col, span });
                        }
                        InterpOutcome::UnterminatedQuote { tokens } => {
                            // Surface the innermost unterminated interpolation, if any.
                            let span = Span::new(self.byte_at(open_pos), self.byte_at(self.pos));
                            let (line, col, span, is_eof) = find_unterminated_in_tokens(&tokens).unwrap_or((line, col, span, false));
                            parts.push(FStrPart::Unterminated { line, col, span, is_eof });
                            return Ok(parts);
                        }
                        InterpOutcome::UnterminatedEof { tokens } => {
                            let span = Span::new(self.byte_at(open_pos), self.byte_at(self.pos));
                            let (line, col, span, is_eof) = find_unterminated_in_tokens(&tokens).unwrap_or((line, col, span, true));
                            parts.push(FStrPart::Unterminated { line, col, span, is_eof });
                            return Ok(parts);
                        }
                    }
                }
                Some('}') if self.peek_next() == Some('}') => {
                    self.bump(); self.bump();
                    literal.push('}');
                }
                Some('}') => {
                    let brace_pos = self.pos;
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    if !literal.is_empty() { parts.push(FStrPart::Text(std::mem::take(&mut literal))); }
                    let span = Span::new(self.byte_at(brace_pos), self.byte_at(self.pos));
                    parts.push(FStrPart::UnmatchedBrace { line, col, span });
                }
                Some(c) => { self.bump(); literal.push(c); }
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
    lex_impl(source, false).map(|lexed| lexed.tokens)
}

/// Tooling-mode lexing: keeps comments and whitespace as trivia so tools can
/// preserve/find them alongside the token stream.
pub fn lex_with_trivia(source: &str) -> Result<Lexed, LexError> {
    lex_impl(source, true)
}

fn lex_impl(source: &str, preserve_trivia: bool) -> Result<Lexed, LexError> {
    let chars: Vec<char> = source.chars().collect();
    let mut offsets = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0usize;
    offsets.push(0);
    for ch in &chars {
        offset += ch.len_utf8();
        offsets.push(offset);
    }
    let mut lx = Lexer { chars, offsets, pos: 0, line: 1, col: 1 };
    let mut tokens = Vec::new();
    let mut trivia = Vec::new();
    loop {
        if preserve_trivia {
            lx.skip_ws_and_comments(&mut tokens, Some(&mut trivia))?;
        } else {
            lx.skip_ws_and_comments(&mut tokens, None)?;
        }
        let tok = lx.lex_one_token()?;
        let is_eof = matches!(tok.kind, TokenKind::Eof);
        tokens.push(tok);
        if is_eof { return Ok(Lexed { tokens, trivia }); }
    }
}

impl Lexer {
    fn lex_one_token(&mut self) -> Result<Token, LexError> {
        let line = self.line; let col = self.col;
        let start_pos = self.pos;
        let Some(ch) = self.peek() else {
            return Ok(self.token(TokenKind::Eof, line, col, start_pos));
        };
        let kind = match ch {
            '(' => { self.bump(); TokenKind::LParen }
            ')' => { self.bump(); TokenKind::RParen }
            '[' => { self.bump(); TokenKind::LBracket }
            ']' => { self.bump(); TokenKind::RBracket }
            '{' => { self.bump(); TokenKind::LBrace }
            '}' => { self.bump(); TokenKind::RBrace }
            ',' => { self.bump(); TokenKind::Comma }
            ':' => { self.bump(); TokenKind::Colon }
            ';' => { self.bump(); TokenKind::Semi }
            '.' if self.peek_next().map(|c| c.is_ascii_digit()).unwrap_or(false) => TokenKind::Number(match self.lex_number() { Ok(n) => n, Err(msg) => return Err(self.error_from(line, col, start_pos, msg, false)) }),
            '.' => { self.bump(); TokenKind::Dot }
            '+' => { self.bump(); if self.peek() == Some('=') { self.bump(); TokenKind::PlusEq } else { TokenKind::Plus } }
            '-' => { self.bump(); if self.peek() == Some('=') { self.bump(); TokenKind::MinusEq } else { TokenKind::Minus } }
            '%' => { self.bump(); if self.peek() == Some('=') { self.bump(); TokenKind::PercentEq } else { TokenKind::Percent } }
            '*' => {
                self.bump();
                if self.peek() == Some('*') {
                    self.bump();
                    if self.peek() == Some('=') { self.bump(); TokenKind::StarStarEq } else { TokenKind::StarStar }
                } else if self.peek() == Some('=') { self.bump(); TokenKind::StarEq } else { TokenKind::Star }
            }
            '/' => {
                self.bump();
                if self.peek() == Some('=') { self.bump(); TokenKind::SlashEq } else { TokenKind::Slash }
            }
            '=' => {
                self.bump();
                if self.peek() == Some('=') { self.bump(); TokenKind::EqEq }
                else if self.peek() == Some('>') { self.bump(); TokenKind::Arrow }
                else { TokenKind::Assign }
            }
            '!' => {
                if self.peek_next() == Some('=') { self.bump(); self.bump(); TokenKind::NotEq }
                else {
                    let start = self.byte_at(start_pos);
                    return Err(LexError {
                        msg: "unexpected character '!' (use 'not' for negation, '!=' still works)".to_string(),
                        line,
                        col,
                        span: Span::new(start, start + 1),
                        is_eof: false,
                    });
                }
            }
            '<' => { self.bump(); if self.peek() == Some('<') { self.bump(); TokenKind::Shl } else if self.peek() == Some('=') { self.bump(); TokenKind::LtEq } else { TokenKind::Lt } }
            '>' => { self.bump(); if self.peek() == Some('>') { self.bump(); TokenKind::Shr } else if self.peek() == Some('=') { self.bump(); TokenKind::GtEq } else { TokenKind::Gt } }
            '&' => { self.bump(); TokenKind::Amp }
            '|' => { self.bump(); TokenKind::Pipe }
            '^' => { self.bump(); TokenKind::Caret }
            '~' => { self.bump(); TokenKind::Tilde }
            'b' if matches!(self.peek_next(), Some('"') | Some('\'')) => TokenKind::Bytes(self.lex_bytes(start_pos)?),
            'f' if matches!(self.peek_next(), Some('"') | Some('\'')) => TokenKind::FStr(self.lex_formatted_string()?),
            '"' | '\'' => TokenKind::Str(self.lex_string(ch, start_pos)?),
            c if c.is_ascii_digit() => TokenKind::Number(match self.lex_number() { Ok(n) => n, Err(msg) => return Err(self.error_from(line, col, start_pos, msg, false)) }),
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' { name.push(c); self.bump(); } else { break; }
                }
                match name.as_str() {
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
                    _ => TokenKind::Ident(name),
                }
            }
            other => {
                let start = self.byte_at(start_pos);
                return Err(LexError {
                    msg: format!("unexpected character '{}'", other),
                    line,
                    col,
                    span: Span::new(start, start + other.len_utf8()),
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
}
