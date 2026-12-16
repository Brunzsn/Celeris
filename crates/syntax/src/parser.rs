use crate::ast::*;
use crate::lexer::{describe, FStrPart, Token, TokenKind};
use crate::number::Number;
use levitas_diagnostics::Span;
use std::collections::HashSet;
use std::fmt;
use std::mem::discriminant;

#[derive(Debug, Clone)]
pub struct ParseError {
    pub msg: String,
    pub line: usize,
    pub col: usize,
    pub span: Span,
    pub is_eof: bool,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.msg)
    }
}
impl std::error::Error for ParseError {}

type PResult<T> = Result<T, ParseError>;

/// Whether 'await' may appear at the current parse point (SPEC 6.7).
/// Entering a function/lambda replaces it with that callable's own
/// context; entering a parameter default replaces it with `ParamDefault`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwaitContext {
    Allowed,
    SyncFunction,
    ParamDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokTag {
    Ident,
    Number,
    Str,
    Bytes,
    FStr,
    TrueLit,
    FalseLit,
    NoneLit,
    FunctionKw,
    AsyncKw,
    EnumKw,
    MatchKw,
    RecordKw,
    If,
    While,
    For,
    ImportKw,
    FromKw,
    Return,
    Break,
    Continue,
    Try,
    Throw,
    LParen,
    LBracket,
    LBrace,
    Other,
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    // True only at the very start of a block-header expression: a `{`
    // there opens the block, so a map literal at the start must be
    // parenthesized (spec 3.1). Cleared by the first primary.
    header_start: bool,
    // False inside block-header expressions (upstream discipline):
    // construction literals are not recognized there at all; delimited
    // interiors re-enable them. True everywhere else.
    allow_construct: bool,
    // True while parsing a match guard: an identifier there cannot start
    // a lambda, because the following arrow belongs to the arm. Reset
    // inside delimiters, where a lambda is unambiguous.
    guard_no_lambda: bool,
    // True while parsing a match arm body or guard: a binary/postfix
    // continuation starting on a later line ends the body (the next arm's
    // pattern, e.g. a negative literal, begins there). Reset inside
    // delimiters, where newlines are ignored. Load-bearing when a match
    // is nested inside a delimiter (suppress_newlines > 0).
    line_strict: bool,
    // Depth of contexts where real newlines are ignored whitespace:
    // inside parens, brackets, and expression brace map literals (SPEC 3.1).
    // Entering a statement block resets this to 0 (saved/restored), because
    // newlines inside block bodies separate statements normally.
    suppress_newlines: usize,
    // `await` is allowed at the top level and in async callables only;
    // see `AwaitContext`.
    await_context: AwaitContext,
    // Lazily built table mapping each '(' token index to its matching ')'
    // index (-1 when unmatched), built once by the first is_arrow_ahead
    // query. Programs without parenthesized expressions never pay for
    // it; when built it costs one i32 per token.
    paren_matches: std::cell::OnceCell<Vec<i32>>,
}

pub fn parse(tokens: Vec<Token>) -> PResult<Vec<Stmt>> {
    let mut parser = Parser { tokens, pos: 0, header_start: false, allow_construct: true, guard_no_lambda: false, line_strict: false, suppress_newlines: 0, await_context: AwaitContext::Allowed, paren_matches: std::cell::OnceCell::new() };
    parser.parse_program()
}

impl Parser {
    fn peek(&self) -> &Token { &self.tokens[self.pos] }
    fn peek_tag(&self) -> TokTag {
        match &self.tokens[self.pos].kind {
            TokenKind::Ident(_) => TokTag::Ident,
            TokenKind::Number(_) => TokTag::Number,
            TokenKind::Str(_) => TokTag::Str,
            TokenKind::Bytes(_) => TokTag::Bytes,
            TokenKind::FStr(_) => TokTag::FStr,
            TokenKind::TrueLit => TokTag::TrueLit,
            TokenKind::FalseLit => TokTag::FalseLit,
            TokenKind::NoneLit => TokTag::NoneLit,
            TokenKind::FunctionKw => TokTag::FunctionKw,
            TokenKind::AsyncKw => TokTag::AsyncKw,
            TokenKind::EnumKw => TokTag::EnumKw,
            TokenKind::MatchKw => TokTag::MatchKw,
            TokenKind::RecordKw => TokTag::RecordKw,
            TokenKind::If => TokTag::If,
            TokenKind::While => TokTag::While,
            TokenKind::For => TokTag::For,
            TokenKind::ImportKw => TokTag::ImportKw,
            TokenKind::FromKw => TokTag::FromKw,
            TokenKind::Return => TokTag::Return,
            TokenKind::Break => TokTag::Break,
            TokenKind::Continue => TokTag::Continue,
            TokenKind::Try => TokTag::Try,
            TokenKind::Throw => TokTag::Throw,
            TokenKind::LParen => TokTag::LParen,
            TokenKind::LBracket => TokTag::LBracket,
            TokenKind::LBrace => TokTag::LBrace,
            _ => TokTag::Other,
        }
    }
    /// Advance past the current token, moving its payload out instead of cloning.
    fn advance(&mut self) -> Token {
        let pos = self.pos;
        if self.pos < self.tokens.len() - 1 { self.pos += 1; }
        let slot = &mut self.tokens[pos];
        let kind = std::mem::replace(&mut slot.kind, TokenKind::Eof);
        Token { kind, line: slot.line, col: slot.col, span: slot.span }
    }
    /// Advance past the current token when its payload is not needed.
    #[inline]
    fn bump(&mut self) {
        if self.pos < self.tokens.len() - 1 { self.pos += 1; }
    }
    fn check(&self, kind: &TokenKind) -> bool { discriminant(&self.peek().kind) == discriminant(kind) }
    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.suppress_newlines > 0 { self.skip_newlines(); }
        if self.check(kind) { self.bump(); true } else { false }
    }
    fn at_newline(&self) -> bool { matches!(self.peek().kind, TokenKind::Newline) }
    fn skip_newlines(&mut self) { while self.check(&TokenKind::Newline) { self.bump(); } }
    fn skip_ignored_newlines(&mut self) {
        if self.suppress_newlines > 0 { self.skip_newlines(); }
    }
    /// True if the next non-newline token has the given discriminant.
    fn lookahead(&self, kind: &TokenKind) -> bool {
        let mut i = self.pos;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(k) if discriminant(k) == discriminant(kind))
    }
    /// Consume a keyword ('else', 'elif', 'catch', or 'finally') that may
    /// begin a new line after a closing brace. Newlines are only consumed
    /// when the keyword really follows.
    fn eat_after_newlines(&mut self, kind: &TokenKind) -> bool {
        if !self.lookahead(kind) { return false; }
        self.skip_newlines();
        self.bump();
        true
    }
    fn eat_else(&mut self) -> bool { self.eat_after_newlines(&TokenKind::Else) }
    /// Skip newlines only when the given keyword follows, leaving the keyword
    /// itself for the recursive parser that expects to consume it ('elif').
    fn probe_after_newlines(&mut self, kind: &TokenKind) -> bool {
        if !self.lookahead(kind) { return false; }
        self.skip_newlines();
        true
    }
    fn error(&self, msg: impl Into<String>) -> ParseError {
        let tok = self.peek();
        ParseError {
            msg: msg.into(),
            line: tok.line,
            col: tok.col,
            span: tok.span,
            is_eof: matches!(tok.kind, TokenKind::Eof),
        }
    }
    fn error_at(&self, tok: &Token, msg: impl Into<String>) -> ParseError {
        ParseError {
            msg: msg.into(),
            line: tok.line,
            col: tok.col,
            span: tok.span,
            is_eof: matches!(tok.kind, TokenKind::Eof),
        }
    }
    fn prev_span(&self) -> Span {
        if self.pos == 0 {
            self.tokens.first().map(|t| t.span).unwrap_or_default()
        } else {
            self.tokens.get(self.pos - 1).map(|t| t.span).unwrap_or_default()
        }
    }
    fn expect(&mut self, kind: &TokenKind, what: &str) -> PResult<()> {
        if self.suppress_newlines > 0 { self.skip_newlines(); }
        if self.check(kind) { self.bump(); Ok(()) }
        else { Err(self.error(format!("expected {}, found {}", what, describe(&self.peek().kind)))) }
    }
    /// Semicolons and newlines separate statements and are skipped between them.
    fn skip_semis(&mut self) {
        while self.check(&TokenKind::Semi) || self.check(&TokenKind::Newline) { self.bump(); }
    }

    fn prev_token_line(&self) -> usize {
        if self.pos == 0 { self.peek().line } else { self.tokens[self.pos - 1].line }
    }

    // True when a continuation token at the peek position starts a new
    // line in line-strict mode (match arm body / guard).
    fn at_line_boundary(&self) -> bool {
        self.line_strict && self.peek().line != self.prev_token_line()
    }

    fn swap_modes(&mut self, header_start: bool, allow_construct: bool, line_strict: bool) -> (bool, bool, bool, bool) {
        let saved = (self.header_start, self.allow_construct, self.line_strict, self.guard_no_lambda);
        self.header_start = header_start;
        self.allow_construct = allow_construct;
        self.line_strict = line_strict;
        self.guard_no_lambda = false;
        saved
    }

    fn restore_modes(&mut self, saved: (bool, bool, bool, bool)) {
        self.header_start = saved.0;
        self.allow_construct = saved.1;
        self.line_strict = saved.2;
        self.guard_no_lambda = saved.3;
    }

    // Parse a block-header expression (if/while conditions, for iterable,
    // match scrutinee, if-expression conditions): construction literals
    // are not recognized anywhere in it (the upstream allow_construct
    // discipline), and a map literal at its very start opens the block
    // instead (parenthesize it, SPEC 3.1).
    fn parse_block_header_expr(&mut self) -> PResult<Expr> {
        let saved = self.swap_modes(true, false, self.line_strict);
        let expr = self.parse_expr();
        self.restore_modes(saved);
        expr
    }

    // Parse an expression inside a delimiter (parens, brackets, map or
    // construction braces, call arguments), where newlines are ignored and
    // construction literals are recognized.
    fn parse_delimited_expr(&mut self) -> PResult<Expr> {
        let saved = self.swap_modes(false, true, false);
        let expr = self.parse_expr();
        self.restore_modes(saved);
        expr
    }

    fn parse_program(&mut self) -> PResult<Vec<Stmt>> {
        let stmts = self.parse_block(&[], true)?;
        self.expect(&TokenKind::Eof, "end of input")?;
        Ok(stmts)
    }

    /// Parse statements until EOF or any terminator discriminant in `terminators`.
    fn parse_block(&mut self, terminators: &[TokenKind], top_level: bool) -> PResult<Vec<Stmt>> {
        let mut stmts = Vec::new();
        loop {
            self.skip_semis();
            if self.check(&TokenKind::Eof) { break; }
            if terminators.iter().any(|t| self.check(t)) { break; }
            stmts.push(self.parse_statement(top_level)?);
        }
        Ok(stmts)
    }

    fn parse_braced_block(&mut self) -> PResult<Vec<Stmt>> {
        // The opening brace may be on the line after the header.
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        // Statements inside a braced block are not a block-header
        // expression, and block bodies are statement contexts for
        // newlines (SPEC 3.1): reset both disciplines for the body.
        let saved_modes = self.swap_modes(false, true, false);
        let saved_suppress = std::mem::replace(&mut self.suppress_newlines, 0);
        let body = self.parse_block(&[TokenKind::RBrace], false);
        let result = self.expect(&TokenKind::RBrace, "'}'");
        self.suppress_newlines = saved_suppress;
        self.restore_modes(saved_modes);
        let body = body?;
        result?;

        Ok(body)
    }

    /// `if cond block (elif cond block)* (else if_stmt | else block)?`
    /// `elif` is `else if` sugar: an elif branch becomes a nested `if`
    /// statement in `else_body`, so mixed elif/else-if chains share one
    /// evaluation path (conditions run only while all previous were falsy).
    /// The current token must be `if` or `elif`.
    fn parse_if_statement(&mut self, top_level: bool) -> PResult<Stmt> {
        let line = self.peek().line;
        self.bump(); // 'if' or 'elif'
        self.skip_newlines();
        let cond = self.parse_block_header_expr()?;
        let then_body = self.parse_braced_block()?;
        let else_body = if self.probe_after_newlines(&TokenKind::Elif) {
            vec![self.parse_if_statement(top_level)?]
        } else if self.eat_else() {
            self.skip_newlines();

            if self.check(&TokenKind::If) {
                vec![self.parse_statement(top_level)?]
            } else {
                self.parse_braced_block()?
            }
        } else {
            Vec::new()
        };
        Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } })
    }

    fn parse_statement(&mut self, top_level: bool) -> PResult<Stmt> {
        let line = self.peek().line;
        match self.peek_tag() {
            TokTag::FunctionKw if self.is_named_function_start() => self.parse_fn_def(line, false),
            TokTag::AsyncKw if self.is_named_async_function_start() => self.parse_fn_def(line, true),
            TokTag::RecordKw => {
                if !top_level {
                    return Err(self.error_at(&self.tokens[self.pos], "record declarations are only allowed at the top level"));
                }
                self.parse_record_decl(line)
            }
            TokTag::EnumKw => {
                if !top_level {
                    return Err(self.error_at(&self.tokens[self.pos], "enum declarations are only allowed at the top level"));
                }
                self.parse_enum_decl(line)
            }
            TokTag::If => self.parse_if_statement(top_level),
            TokTag::While => {
                self.bump();
                self.skip_newlines();
                let cond = self.parse_block_header_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::While { cond, body } })
            }
            TokTag::For => {
                self.bump();
                self.skip_newlines();
                let pat_line = self.peek().line;
                let pattern = if self.check(&TokenKind::LBracket) {
                    // Parse just the list literal: a full expression would swallow the loop's `in` as membership.
                    let parsed = self.parse_primary()?;
                    if !Self::valid_pattern(&parsed) {
                        return Err(ParseError {
                            msg: "invalid loop pattern (expected a name or [names])".to_string(),
                            line: pat_line,
                            col: 1,
                            span: self.prev_span(),
                            is_eof: false,
                        });
                    }
                    Box::new(parsed)
                } else {
                    let name = match self.advance().kind {
                        TokenKind::Ident(name) => name,
                        other => return Err(self.error(format!("expected loop variable after 'for', found {}", describe(&other)))),
                    };
                    Box::new(Expr { line: pat_line, kind: ExprKind::Var(name) })
                };
                self.skip_newlines();
                self.expect(&TokenKind::In, "'in'")?;
                self.skip_newlines();
                let iter = self.parse_block_header_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::For { pattern, iter, body } })
            }
            TokTag::ImportKw => {
                if !top_level {
                    return Err(self.error_at(&self.tokens[self.pos], "'import' is only allowed at the top level"));
                }
                self.bump();
                let module = self.parse_dotted_name()?;
                let alias = if self.eat(&TokenKind::AsKw) { Some(self.parse_import_ident("alias")?) } else { None };
                if self.check(&TokenKind::Comma) {
                    return Err(self.error_at(&self.tokens[self.pos], "expected end of import declaration, found ','"));
                }
                Ok(Stmt { line, kind: StmtKind::Import { module, alias } })
            }
            TokTag::FromKw => {
                if !top_level {
                    return Err(self.error_at(&self.tokens[self.pos], "'from' is only allowed at the top level"));
                }
                self.bump();
                let module = self.parse_dotted_name()?;
                // The import clause is required: a newline here does not end
                // the (still incomplete) declaration.
                self.skip_newlines();
                self.expect(&TokenKind::ImportKw, "'import'")?;
                let mut items = Vec::new();
                loop {
                    let name = self.parse_import_ident("imported name")?;
                    let alias = if self.eat(&TokenKind::AsKw) { Some(self.parse_import_ident("alias")?) } else { None };
                    items.push((name, alias));
                    if !self.eat(&TokenKind::Comma) { break; }
                    if !self.import_item_continues() { break; }
                }
                Ok(Stmt { line, kind: StmtKind::FromImport { module, items } })
            }
            TokTag::Return => {
                self.bump();
                // A value only counts when no real newline intervenes (same logical
                // line; newlines inside block comments emitted no token) and the
                // next token can start an expression.
                let value = if !self.at_newline() && self.can_start_expr() { Some(self.parse_expr()?) } else { None };
                Ok(Stmt { line, kind: StmtKind::Return(value) })
            }
            TokTag::Break => { self.bump(); Ok(Stmt { line, kind: StmtKind::Break }) }
            TokTag::Continue => { self.bump(); Ok(Stmt { line, kind: StmtKind::Continue }) }
            TokTag::Try => {
                self.bump();
                let try_body = self.parse_braced_block()?;
                let mut catch_binding = None;
                let mut catch_body = None;
                let mut finally_body = None;
                if self.eat_after_newlines(&TokenKind::Catch) {
                    self.skip_newlines();
                    if matches!(self.peek().kind, TokenKind::Ident(_)) {
                        let tok = self.advance();
                        if let TokenKind::Ident(name) = tok.kind {
                            catch_binding = Some(name);
                        }
                    }
                    catch_body = Some(self.parse_braced_block()?);
                }
                if self.eat_after_newlines(&TokenKind::Finally) {
                    finally_body = Some(self.parse_braced_block()?);
                }
                if catch_body.is_none() && finally_body.is_none() {
                    return Err(self.error("expected 'catch' or 'finally' after try block"));
                }
                Ok(Stmt { line, kind: StmtKind::Try { try_body, catch_binding, catch_body, finally_body } })
            }
            TokTag::Throw => {
                self.bump();
                self.skip_newlines();
                let expr = self.parse_expr()?;
                Ok(Stmt { line, kind: StmtKind::Throw(expr) })
            }
            _ => self.parse_expr_or_assign_stmt(line),
        }
    }

    fn parse_expr_or_assign_stmt(&mut self, line: usize) -> PResult<Stmt> {
        let expr = self.parse_expr()?;
        let op = match self.peek().kind {
            TokenKind::Assign => Some(AssignOp::Set),
            TokenKind::PlusEq => Some(AssignOp::Add),
            TokenKind::MinusEq => Some(AssignOp::Sub),
            TokenKind::StarEq => Some(AssignOp::Mul),
            TokenKind::SlashEq => Some(AssignOp::Div),
            TokenKind::PercentEq => Some(AssignOp::Rem),
            TokenKind::StarStarEq => Some(AssignOp::Pow),
            _ => None,
        };
        if let Some(op) = op {
            let assign_line = self.peek().line;
            self.bump();
            match &expr.kind {
                ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) => {}
                ExprKind::List(_) if op == AssignOp::Set && Self::valid_pattern(&expr) => {}
                _ => return Err(ParseError {
                    msg: "invalid assignment target".to_string(),
                    line: assign_line,
                    col: 1,
                    span: self.peek().span,
                    is_eof: false,
                }),
            }
            self.skip_newlines();
            let value = self.parse_expr()?;
            Ok(Stmt { line, kind: StmtKind::Assign { target: Box::new(expr), op, value } })
        } else {
            Ok(Stmt { line, kind: StmtKind::Expr(expr) })
        }
    }

    /// enum Name { Variant, Variant { fields }, ... } — top level only
    /// (enforced by the caller via parse_statement's top_level flag).
    fn parse_enum_decl(&mut self, line: usize) -> PResult<Stmt> {
        self.bump(); // 'enum'
        self.skip_newlines();
        let name = match self.advance().kind {
            TokenKind::Ident(name) => name,
            other => return Err(self.error(format!("expected enum name after 'enum', found {}", describe(&other)))),
        };
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        self.skip_newlines();
        if self.check(&TokenKind::RBrace) {
            return Err(self.error("enum declaration must declare at least one variant"));
        }
        let mut variants: Vec<EnumVariantDecl> = Vec::new();
        let mut seen_variants: HashSet<String> = HashSet::new();
        loop {
            self.skip_newlines();
            let vname = match self.advance().kind {
                TokenKind::Ident(name) => name,
                other => return Err(self.error(format!("expected variant name, found {}", describe(&other)))),
            };
            if !seen_variants.insert(vname.clone()) {
                return Err(self.error(format!("duplicate variant '{}' in enum {}", vname, name)));
            }
            let mut fields: Vec<String> = Vec::new();
            let mut seen_fields: HashSet<String> = HashSet::new();
            self.skip_newlines();
            if self.eat(&TokenKind::LBrace) {
                self.skip_newlines();
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        self.skip_newlines();
                        let field = match self.advance().kind {
                            TokenKind::Ident(f) => f,
                            other => return Err(self.error(format!("expected field name, found {}", describe(&other)))),
                        };
                        if !seen_fields.insert(field.clone()) {
                            return Err(self.error(format!("duplicate field '{}' in variant {}.{}", field, name, vname)));
                        }
                        fields.push(field);
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) { break; }
                        self.skip_newlines();
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.skip_newlines();
                self.expect(&TokenKind::RBrace, "'}'")?;
            }
            variants.push(EnumVariantDecl { name: vname, fields });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) { break; }
            self.skip_newlines();
            if self.check(&TokenKind::RBrace) { break; }
        }
        self.skip_newlines();
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Stmt { line, kind: StmtKind::EnumDecl { name, variants } })
    }

    fn parse_dotted_name(&mut self) -> PResult<Vec<String>> {
        let mut segments = vec![self.parse_import_ident("module name")?];
        while self.eat(&TokenKind::Dot) {
            segments.push(self.parse_import_ident("module name segment")?);
        }
        Ok(segments)
    }

    /// After a ',' in a from-import list, decide whether the next identifier
    /// is another import item or the start of the next statement (skipping
    /// newline tokens): a trailing comma followed by a call/assignment/
    /// postfix statement must not swallow that statement, while a following
    /// item (possibly on the next line, since ',' continues a statement)
    /// is still consumed.
    fn import_item_continues(&self) -> bool {
        let skip_newlines_from = |mut i: usize| {
            while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
            i
        };
        let item = skip_newlines_from(self.pos);
        if !matches!(self.tokens.get(item).map(|t| &t.kind), Some(TokenKind::Ident(_))) { return false; }
        let after = skip_newlines_from(item + 1);
        match self.tokens.get(after).map(|t| &t.kind) {
            Some(TokenKind::LParen)
            | Some(TokenKind::LBracket)
            | Some(TokenKind::Dot)
            | Some(TokenKind::Assign)
            | Some(TokenKind::PlusEq)
            | Some(TokenKind::MinusEq)
            | Some(TokenKind::StarEq)
            | Some(TokenKind::SlashEq)
            | Some(TokenKind::PercentEq)
            | Some(TokenKind::StarStarEq)
            | Some(TokenKind::Plus)
            | Some(TokenKind::Minus)
            | Some(TokenKind::Star)
            | Some(TokenKind::Slash)
            | Some(TokenKind::Percent)
            | Some(TokenKind::EqEq)
            | Some(TokenKind::NotEq)
            | Some(TokenKind::Lt)
            | Some(TokenKind::LtEq)
            | Some(TokenKind::Gt)
            | Some(TokenKind::GtEq)
            | Some(TokenKind::Arrow)
            | Some(TokenKind::Colon) => false,
            _ => true,
        }
    }

    fn parse_import_ident(&mut self, what: &str) -> PResult<String> {
        // Called only where a token is required (after 'import'/'from'/'as'/
        // '.'/','), so a newline here continues the incomplete declaration.
        self.skip_newlines();
        if matches!(self.peek().kind, TokenKind::Ident(_)) {
            if let TokenKind::Ident(name) = self.advance().kind {
                return Ok(name);
            }
        }
        let tok = self.peek();
        let msg = format!("expected {}, found {}", what, describe(&tok.kind));
        Err(ParseError {
            msg,
            line: tok.line,
            col: tok.col,
            span: tok.span,
            is_eof: matches!(tok.kind, TokenKind::Eof),
        })
    }



    fn parse_record_decl(&mut self, line: usize) -> PResult<Stmt> {
        self.bump(); // 'record'
        self.skip_newlines();
        if self.peek_tag() != TokTag::Ident {
            let other = describe(&self.peek().kind);
            return Err(self.error(format!("expected record name after 'record', found {}", other)));
        }
        let name = match self.advance().kind {
            TokenKind::Ident(name) => name,
            _ => unreachable!(),
        };
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        self.suppress_newlines += 1;
        self.skip_newlines();
        let mut fields: Vec<String> = Vec::new();
        let mut seen_fields: HashSet<String> = HashSet::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                self.skip_newlines();
                if self.peek_tag() != TokTag::Ident {
                    let other = describe(&self.peek().kind);
                    return Err(self.error(format!("expected field name in record {}, found {}", name, other)));
                }
                let field = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    _ => unreachable!(),
                };
                if !seen_fields.insert(field.clone()) {
                    return Err(self.error_at(&self.tokens[self.pos - 1], format!("duplicate field '{}' in record {}", field, name)));
                }
                fields.push(field);
                if !self.eat(&TokenKind::Comma) { break; }
                self.skip_newlines();
                if self.check(&TokenKind::RBrace) { break; }
            }
        }
        self.skip_newlines();
        self.expect(&TokenKind::RBrace, "'}'")?;
        self.suppress_newlines -= 1;
        Ok(Stmt { line, kind: StmtKind::RecordDecl { name, fields } })
    }

    fn is_construct_ahead(&self) -> bool {
        let skip = |mut j: usize| {
            if self.suppress_newlines > 0 {
                while matches!(self.tokens.get(j).map(|t| &t.kind), Some(TokenKind::Newline)) { j += 1; }
            }
            j
        };
        let mut i = self.pos + 1;
        loop {
            i = skip(i);
            if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot)) {
                let j = skip(i + 1);
                if matches!(self.tokens.get(j).map(|t| &t.kind), Some(TokenKind::Ident(_))) {
                    i = j + 1;
                    continue;
                }
            }
            break;
        }
        let i = skip(i);
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LBrace))
    }

    fn parse_construct(&mut self, line: usize, first_name: String) -> PResult<Expr> {
        let mut head = Expr { line, kind: ExprKind::Var(first_name) };
        loop {
            self.skip_ignored_newlines();
            if !self.check(&TokenKind::Dot) { break; }
            let dot_line = self.peek().line;
            self.bump();
            self.skip_ignored_newlines();
            match self.advance().kind {
                TokenKind::Ident(seg) => {
                    head = Expr { line: dot_line, kind: ExprKind::Get(Box::new(head), seg) };
                }
                other => return Err(self.error(format!("expected name after '.', found {}", describe(&other)))),
            }
        }
        self.expect(&TokenKind::LBrace, "'{'")?;
        let saved_construct = self.allow_construct;
        self.allow_construct = true;
        self.suppress_newlines += 1;
        self.skip_newlines();
        let mut fields: Vec<(String, Expr)> = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                self.skip_newlines();
                if self.peek_tag() != TokTag::Ident {
                    let other = describe(&self.peek().kind);
                    return Err(self.error(format!("expected field name in record literal, found {}", other)));
                }
                let field = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    _ => unreachable!(),
                };
                self.expect(&TokenKind::Colon, "':'")?;
                self.skip_newlines();
                let value = self.parse_expr()?;
                fields.push((field, value));
                if !self.eat(&TokenKind::Comma) { break; }
                self.skip_newlines();
                if self.check(&TokenKind::RBrace) { break; }
            }
        }
        self.skip_newlines();
        self.expect(&TokenKind::RBrace, "'}'")?;
        self.suppress_newlines -= 1;
        self.allow_construct = saved_construct;
        Ok(Expr { line, kind: ExprKind::Construct { head: Box::new(head), fields } })
    }

    fn is_named_async_function_start(&self) -> bool {
        let mut i = self.pos + 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::FunctionKw)) { return false; }
        i += 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_)))
    }

    /// Function definition statement: '[async] function name(params) { body }'.
    /// The current token is 'async' (when `is_async`) or 'function'.
    fn parse_fn_def(&mut self, line: usize, is_async: bool) -> PResult<Stmt> {
        if is_async {
            self.bump(); // 'async'
            self.skip_newlines();
        }
        self.bump(); // 'function'
        self.skip_newlines();
        let name = match self.advance().kind {
            TokenKind::Ident(name) => name,
            other => return Err(self.error(format!("expected function name after 'function', found {}", describe(&other)))),
        };
        // Note: advance() already moved past; error line uses following token, acceptable.
        let params = self.parse_params()?;
        let saved_await = self.await_context;
        self.await_context = if is_async { AwaitContext::Allowed } else { AwaitContext::SyncFunction };
        let parsed_body = self.parse_braced_block();
        self.await_context = saved_await;
        let body = parsed_body?;
        Ok(Stmt { line, kind: StmtKind::FnDef { name, params, body, is_async } })
    }

    fn is_named_function_start(&self) -> bool {
        let mut i = self.pos + 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_)))
    }

    fn parse_params(&mut self) -> PResult<Vec<Param>> {
        self.skip_newlines();
        self.expect(&TokenKind::LParen, "'('")?;
        let saved_allow = self.allow_construct;
        self.allow_construct = true;
        self.suppress_newlines += 1;
        self.skip_newlines();
        let mut params: Vec<Param> = Vec::new();
        let mut seen_params: HashSet<String> = HashSet::new();
        let mut seen_default = false;
        if !self.check(&TokenKind::RParen) {
            loop {
                self.skip_newlines();
                let name_tok = self.advance();
                let name_line = name_tok.line;
                let name_col = name_tok.col;
                let name_span = name_tok.span;
                let name = match name_tok.kind {
                    TokenKind::Ident(name) => name,
                    other => return Err(self.error(format!("expected parameter name, found {}", describe(&other)))),
                };
                if !seen_params.insert(name.clone()) {
                    return Err(ParseError {
                        msg: format!("duplicate parameter '{}'", name),
                        line: name_line,
                        col: name_col,
                        span: name_span,
                        is_eof: false,
                    });
                }
                let default = if self.eat(&TokenKind::Assign) {
                    seen_default = true;
                    self.skip_newlines();
                    // 'await' is never allowed in a parameter default (SPEC 6.7).
                    let saved_await = self.await_context;
                    self.await_context = AwaitContext::ParamDefault;
                    let parsed_default = self.parse_expr();
                    self.await_context = saved_await;
                    Some(Box::new(parsed_default?))
                } else {
                    if seen_default {
                        let prev = params.last().map(|p| p.name.as_str()).unwrap_or("");
                        return Err(ParseError {
                            msg: format!("required parameter '{}' cannot follow parameter '{}' with a default value", name, prev),
                            line: name_line,
                            col: name_col,
                            span: name_span,
                            is_eof: false,
                        });
                    }
                    None
                };
                params.push(Param { name, default });
                if !self.eat(&TokenKind::Comma) { break; }
                self.skip_newlines();
                if self.check(&TokenKind::RParen) { break; }
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        self.suppress_newlines -= 1;
        self.allow_construct = saved_allow;
        Ok(params)
    }

    /// True when the '(' at the current position opens an arrow parameter
    /// list: its matching ')' is immediately followed by '=>'. Matching
    /// considers parentheses only (every other token kind is inert) and
    /// stops at Eof, exactly like the forward scan this replaced; the
    /// table is built in one stack pass over the suffix starting at the
    /// first queried '(' (pos never moves backward, and tokens at or
    /// after pos are unmutated when first queried).
    fn is_arrow_ahead(&self) -> bool {
        if !self.check(&TokenKind::LParen) { return false; }
        let open = self.pos;
        let matches = self.paren_matches.get_or_init(|| Self::matching_parens(&self.tokens, open));
        let close = matches[open];
        close >= 0 && matches!(self.tokens.get(close as usize + 1).map(|t| &t.kind), Some(TokenKind::Arrow))
    }

    /// For every '(' at or after `from`, the index of its matching ')' or
    /// -1. One stack pass; an Eof token clears the stack so a '(' never
    /// matches across it (and a later '(' matches in its own segment).
    fn matching_parens(tokens: &[Token], from: usize) -> Vec<i32> {
        let mut table = vec![-1; tokens.len()];
        let mut stack: Vec<usize> = Vec::new();
        for (i, tok) in tokens.iter().enumerate().skip(from) {
            match tok.kind {
                TokenKind::LParen => stack.push(i),
                TokenKind::RParen => {
                    if let Some(open) = stack.pop() {
                        table[open] = i as i32;
                    }
                }
                TokenKind::Eof => stack.clear(),
                _ => {}
            }
        }
        table
    }

    /// After `=>`: the body is a single expression, desugared to `return expr`.
    fn parse_arrow_function(&mut self, line: usize, params: Vec<Param>, is_async: bool) -> PResult<Expr> {
        let saved = self.allow_construct;
        let saved_await = self.await_context;
        self.allow_construct = true;
        self.await_context = if is_async { AwaitContext::Allowed } else { AwaitContext::SyncFunction };
        self.skip_newlines();
        let parsed_body = self.parse_delimited_expr();
        self.allow_construct = saved;
        self.await_context = saved_await;
        let body_expr = parsed_body?;
        let body = vec![Stmt { line, kind: StmtKind::Return(Some(body_expr)) }];
        Ok(Expr { line, kind: ExprKind::Function { name: None, params, body, is_async } })
    }

    /// Function expression: `function [name](params) { body }` (name optional).
    fn parse_function_expr(&mut self, line: usize, is_async: bool) -> PResult<Expr> {
        self.bump(); // 'function'
        self.skip_newlines();
        let name = if matches!(self.peek().kind, TokenKind::Ident(_)) {
            match self.advance().kind {
                TokenKind::Ident(name) => Some(name),
                _ => unreachable!(),
            }
        } else {
            None
        };
        let params = self.parse_params()?;
        let saved_await = self.await_context;
        self.await_context = if is_async { AwaitContext::Allowed } else { AwaitContext::SyncFunction };
        let parsed_body = self.parse_braced_block();
        self.await_context = saved_await;
        let body = parsed_body?;
        Ok(Expr { line, kind: ExprKind::Function { name, params, body, is_async } })
    }

    /// Async primary: 'async function ...' or an async arrow lambda.
    /// 'async' is only valid before 'function' or a lambda (SPEC 3.2/6.7);
    /// anything else is a parse error, never an identifier.
    fn parse_async_expr(&mut self, line: usize) -> PResult<Expr> {
        self.bump(); // 'async'
        self.skip_newlines();
        match self.peek_tag() {
            TokTag::FunctionKw => self.parse_function_expr(line, true),
            TokTag::Ident
                if !self.guard_no_lambda
                    && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Arrow)) =>
            {
                let name = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    _ => unreachable!(),
                };
                self.bump(); // =>
                self.parse_arrow_function(line, vec![Param { name, default: None }], true)
            }
            TokTag::LParen if !self.guard_no_lambda && self.is_arrow_ahead() => {
                let params = self.parse_params()?;
                self.expect(&TokenKind::Arrow, "'=>'")?;
                self.parse_arrow_function(line, params, true)
            }
            _ => {
                let msg = format!("expected 'function' or a lambda after 'async', found {}", describe(&self.peek().kind));
                Err(self.error(msg))
            }
        }
    }

    fn valid_pattern(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Var(_) => true,
            ExprKind::List(items) => items.iter().all(Self::valid_pattern),
            _ => false,
        }
    }

    fn can_start_expr(&self) -> bool {
        match &self.peek().kind {
            TokenKind::Eof | TokenKind::RBrace | TokenKind::Else | TokenKind::Elif | TokenKind::Semi | TokenKind::Newline => false,
            // `if` and `function` are allowed here: `return if cond { a } else { b }`
            // is an if-expression and `return function() { ... }` a function value.
            TokenKind::While | TokenKind::For | TokenKind::Return | TokenKind::Break | TokenKind::Continue | TokenKind::Try | TokenKind::Catch | TokenKind::Finally | TokenKind::Throw | TokenKind::ImportKw | TokenKind::FromKw | TokenKind::AsKw => false,

            _ => true,
        }
    }

    pub fn parse_expr(&mut self) -> PResult<Expr> {
        self.skip_ignored_newlines();
        self.parse_or()
    }

    fn binary<F>(&mut self, ops: &[(TokenKind, BinaryOp)], next: F) -> PResult<Expr>
    where
        F: Fn(&mut Self) -> PResult<Expr>,
    {
        let mut left = next(self)?;
        loop {
            if self.suppress_newlines > 0 {
                self.skip_newlines();
            } else if self.at_newline() {
                // An operator at the start of a new line does not continue.
                return Ok(left);
            }
            let mut matched = None;
            for (tok, op) in ops {
                if self.check(tok) { matched = Some(*op); break; }
            }
            let Some(op) = matched else { return Ok(left) };
            // In a match arm body/guard, an operator starting a new line
            // does not continue the expression (the next arm begins).
            if self.at_line_boundary() { return Ok(left); }
            let line = self.peek().line;
            self.bump();
            // A trailing operator continues onto the next line.
            self.skip_newlines();
            let right = next(self)?;
            left = Expr { line, kind: ExprKind::Binary(op, Box::new(left), Box::new(right)) };
        }
    }

    fn parse_or(&mut self) -> PResult<Expr> { self.binary(&[(TokenKind::OrKw, BinaryOp::Or)], Self::parse_and) }
    fn parse_and(&mut self) -> PResult<Expr> { self.binary(&[(TokenKind::AndKw, BinaryOp::And)], Self::parse_not) }
    // `not` binds looser than comparisons (Python-style): `not a == b` means `not (a == b)`.
    fn parse_not(&mut self) -> PResult<Expr> {
        if self.check(&TokenKind::NotKw) {
            let line = self.peek().line;
            self.bump();
            self.skip_newlines();
            let operand = self.parse_not()?;
            return Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Not, Box::new(operand)) });
        }
        self.parse_comparison()
    }
    /// Comparisons, equality and membership share one precedence level and
    /// are non-associative (SPEC 3.3, 4.5, 5.3): after one such operator
    /// and its right operand, a second such operator without parentheses is
    /// a parse error (no chaining, e.g. 1 < 2 < 3 or x in ys in zs).
    fn parse_comparison(&mut self) -> PResult<Expr> {
        let left = self.parse_bitor()?;
        if self.suppress_newlines > 0 {
            self.skip_newlines();
        } else if self.at_newline() {
            // A comparison operator at the start of a new line does not continue.
            return Ok(left);
        }
        let Some(op) = self.comparison_op() else { return Ok(left) };
        let line = self.peek().line;
        self.bump();
        self.skip_newlines();
        let right = self.parse_bitor()?;
        if self.chained_comparison_ahead() {
            return Err(self.error(
                "comparison operators cannot be chained; use parentheses to group comparisons",
            ));
        }
        Ok(Expr { line, kind: ExprKind::Binary(op, Box::new(left), Box::new(right)) })
    }
    /// True when another comparison operator follows, skipping newlines.
    /// Consumes intervening newlines (landing on the operator) only when one
    /// is found, so the chained error points at the second operator even
    /// across lines, while a non-operator next line still ends the statement.
    fn chained_comparison_ahead(&mut self) -> bool {
        if self.suppress_newlines > 0 {
            self.skip_newlines();
            return self.comparison_op().is_some();
        }
        let mut i = self.pos;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        let found = matches!(
            self.tokens.get(i).map(|t| &t.kind),
            Some(TokenKind::EqEq | TokenKind::NotEq | TokenKind::Lt | TokenKind::LtEq | TokenKind::Gt | TokenKind::GtEq | TokenKind::In)
        );
        if found { self.pos = i; }
        found
    }
    fn comparison_op(&self) -> Option<BinaryOp> {
        Some(match &self.peek().kind {
            TokenKind::EqEq => BinaryOp::Eq,
            TokenKind::NotEq => BinaryOp::NotEq,
            TokenKind::Lt => BinaryOp::Lt,
            TokenKind::LtEq => BinaryOp::LtEq,
            TokenKind::Gt => BinaryOp::Gt,
            TokenKind::GtEq => BinaryOp::GtEq,
            TokenKind::In => BinaryOp::In,
            _ => return None,
        })
    }
    fn parse_bitor(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Pipe, BinaryOp::BitOr)], Self::parse_bitxor)
    }
    fn parse_bitxor(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Caret, BinaryOp::BitXor)], Self::parse_bitand)
    }
    fn parse_bitand(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Amp, BinaryOp::BitAnd)], Self::parse_shift)
    }
    fn parse_shift(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Shl, BinaryOp::Shl), (TokenKind::Shr, BinaryOp::Shr)], Self::parse_term)
    }
    fn parse_term(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Plus, BinaryOp::Add), (TokenKind::Minus, BinaryOp::Sub)], Self::parse_factor)
    }
    fn parse_factor(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::Star, BinaryOp::Mul), (TokenKind::Slash, BinaryOp::Div), (TokenKind::Percent, BinaryOp::Rem)], Self::parse_unary)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        match self.peek().kind {
            TokenKind::Minus => {
                let line = self.peek().line;
                self.bump();
                self.skip_newlines();
                let operand = self.parse_unary()?;
                Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Neg, Box::new(operand)) })
            }
            TokenKind::Tilde => {
                let line = self.peek().line;
                self.bump();
                self.skip_newlines();
                let operand = self.parse_unary()?;
                Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::BitNot, Box::new(operand)) })
            }
            TokenKind::AwaitKw => {
                match self.await_context {
                    AwaitContext::SyncFunction => {
                        return Err(self.error("'await' is only allowed inside an async function or at the top level"));
                    }
                    AwaitContext::ParamDefault => {
                        return Err(self.error("'await' is not allowed in parameter default expressions"));
                    }
                    AwaitContext::Allowed => {}
                }
                let line = self.peek().line;
                self.bump();
                // A trailing 'await' continues onto the next line, like 'not'.
                self.skip_newlines();
                let operand = self.parse_unary()?;
                Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Await, Box::new(operand)) })
            }

            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> PResult<Expr> {
        let left = self.parse_postfix()?;
        if self.suppress_newlines > 0 {
            self.skip_newlines();
        } else if self.at_newline() {
            return Ok(left);
        }
        if self.check(&TokenKind::StarStar) && !self.at_line_boundary() {
            let line = self.peek().line;
            self.bump();
            self.skip_newlines();
            // Right-associative; parse_unary on the right allows `2 ** -1`.
            let right = self.parse_unary()?;
            return Ok(Expr { line, kind: ExprKind::Binary(BinaryOp::Pow, Box::new(left), Box::new(right)) });
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> PResult<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.suppress_newlines > 0 {
                self.skip_newlines();
            } else if self.at_newline() {
                // Only a fluent '.name' on a new line continues the expression.
                // '(' or '[' on a new line starts a new statement.
                if self.lookahead(&TokenKind::Dot) {
                    self.skip_newlines();
                } else {
                    return Ok(expr);
                }
            }
            let line = self.peek().line;
            // A call/index opener on a new line does not continue the
            // expression in line-strict contexts; a `.name` fluent chain
            // on a new line still does.
            if self.at_line_boundary()
                && matches!(self.peek().kind, TokenKind::LParen | TokenKind::LBracket)
            {
                return Ok(expr);
            }
            match self.peek_tag() {
                TokTag::LParen => {
                    self.bump();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    self.suppress_newlines += 1;
                    self.skip_newlines();
                    let mut args: Vec<CallArg> = Vec::new();
                    let mut keyword_names: HashSet<String> = HashSet::new();
                    let mut seen_keyword = false;
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            // Keyword argument: IDENT '=' expr. Only the single
                            // '=' token counts, so `f(a == 1)` stays positional.
                            let is_keyword = if matches!(self.peek().kind, TokenKind::Ident(_)) {
                                let mut next = self.pos + 1;
                                while matches!(self.tokens.get(next).map(|t| &t.kind), Some(TokenKind::Newline)) { next += 1; }
                                matches!(self.tokens.get(next).map(|t| &t.kind), Some(TokenKind::Assign))
                            } else {
                                false
                            };
                            if is_keyword {
                                let name_line = self.peek().line;
                                let name_col = self.peek().col;
                                let name_span = self.peek().span;
                                let name = match self.advance().kind {
                                    TokenKind::Ident(name) => name,
                                    _ => unreachable!(),
                                };
                                self.skip_newlines();
                                self.bump(); // '='
                                self.skip_newlines();
                                if !keyword_names.insert(name.clone()) {
                                    return Err(ParseError {
                                        msg: format!("duplicate keyword argument '{}'", name),
                                        line: name_line,
                                        col: name_col,
                                        span: name_span,
                                        is_eof: false,
                                    });
                                }
                                seen_keyword = true;
                                let value = self.parse_delimited_expr()?;
                                args.push(CallArg { keyword: Some(name), expr: value });
                            } else {
                                if seen_keyword {
                                    return Err(self.error("positional argument follows keyword argument"));
                                }
                                let value = self.parse_delimited_expr()?;
                                args.push(CallArg { keyword: None, expr: value });
                            }
                            if !self.eat(&TokenKind::Comma) { break; }
                            self.skip_newlines();
                            if self.check(&TokenKind::RParen) { break; }
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.allow_construct = saved;
                    self.suppress_newlines -= 1;
                    expr = Expr { line, kind: ExprKind::Call(Box::new(expr), args) };
                }
                TokTag::LBracket => {
                    self.bump();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    self.suppress_newlines += 1;
                    self.skip_newlines();
                    let start = if self.check(&TokenKind::Colon) { None } else { Some(Box::new(self.parse_delimited_expr()?)) };
                    if self.eat(&TokenKind::Colon) {
                        self.skip_newlines();
                        let stop = if self.check(&TokenKind::Colon) || self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_delimited_expr()?)) };
                        let step = if self.eat(&TokenKind::Colon) {
                            self.skip_newlines();
                            if self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_delimited_expr()?)) }
                        } else { None };
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.allow_construct = saved;
                        self.suppress_newlines -= 1;
                        expr = Expr { line, kind: ExprKind::Slice { object: Box::new(expr), start, stop, step } };
                    } else {
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.allow_construct = saved;
                        self.suppress_newlines -= 1;
                        let index = start.expect("index checked above");
                        expr = Expr { line, kind: ExprKind::Index(Box::new(expr), index) };
                    }
                }
                TokTag::Other if self.check(&TokenKind::Dot) => {
                    self.bump();
                    self.skip_newlines();
                    match self.advance().kind {
                        TokenKind::Ident(name) => { expr = Expr { line, kind: ExprKind::Get(Box::new(expr), name) }; }
                        other => return Err(self.error(format!("expected name after '.', found {}", describe(&other)))),
                    }
                }
                _ => return Ok(expr),
            }
        }
    }
    /// if-expression: `if cond { expr } (elif cond { expr })* (else if_expr | else { expr })?`
    /// `elif` is `else if` sugar: an elif branch becomes a nested if-expression
    /// in `else_expr` (the `else` part is optional and yields `none` when absent).
    /// The current token must be `if` or `elif`; each branch is exactly one
    /// expression (a following token other than `}` is a parse error).
    fn parse_if_expr(&mut self, line: usize) -> PResult<Expr> {
        self.bump(); // 'if' or 'elif'
        // The condition is a block-header expression; branch expressions
        // sit inside braces, where construction literals are recognized
        // but keep block-like line sensitivity.
        self.skip_newlines();
        let cond = self.parse_block_header_expr()?;
        let saved_allow = self.allow_construct;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        // A branch holds exactly one expression: treat its braces like a
        // block body for line sensitivity (restore any outer suppression),
        // and construction literals are recognized inside the branch.
        let saved = std::mem::replace(&mut self.suppress_newlines, 0);
        self.allow_construct = true;
        self.skip_newlines();
        let then_expr = self.parse_delimited_expr()?;
        self.skip_newlines();
        self.allow_construct = saved_allow;
        let then_end = self.expect(&TokenKind::RBrace, "'}'");
        self.suppress_newlines = saved;
        then_end?;
        let else_expr = if self.probe_after_newlines(&TokenKind::Elif) {
            self.parse_if_expr(self.peek().line)?
        } else if self.eat_else() {
            self.skip_newlines();
            if self.check(&TokenKind::If) {
                self.parse_if_expr(self.peek().line)?
            } else {
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "'{'")?;
                let saved = std::mem::replace(&mut self.suppress_newlines, 0);
                self.allow_construct = true;
                self.skip_newlines();
                let expr = self.parse_delimited_expr()?;
                self.skip_newlines();
                self.allow_construct = saved_allow;
                let else_end = self.expect(&TokenKind::RBrace, "'}'");
                self.suppress_newlines = saved;
                else_end?;
                expr
            }
        } else {
            Expr { line, kind: ExprKind::NoneLit }
        };
        Ok(Expr { line, kind: ExprKind::IfExpr { cond: Box::new(cond), then_expr: Box::new(then_expr), else_expr: Box::new(else_expr) } })
    }

    /// match scrutinee { pattern [if guard] => body, ... } (spec 6.6).
    fn parse_match_expr(&mut self, line: usize) -> PResult<Expr> {
        self.bump(); // 'match'
        self.skip_newlines();
        // The scrutinee is a block-header expression: a construction
        // literal at its start must be parenthesized.
        let scrutinee = self.parse_block_header_expr()?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        self.skip_semis();
        if self.check(&TokenKind::RBrace) {
            return Err(self.error("match requires at least one arm"));
        }
        let mut arms: Vec<MatchArm> = Vec::new();
        loop {
            self.skip_semis();
            if self.check(&TokenKind::RBrace) { break; }
            let mut bindings: HashSet<String> = HashSet::new();
            let pattern = self.parse_pattern(&mut bindings)?;
            self.skip_newlines();
            let guard = if self.eat(&TokenKind::If) {
                self.skip_newlines();
                let saved = self.swap_modes(false, true, true);
                self.guard_no_lambda = true;
                let guard = self.parse_expr();
                self.restore_modes(saved);
                Some(guard?)
            } else { None };
            self.skip_newlines();
            self.expect(&TokenKind::Arrow, "'=>'")?;
            self.skip_newlines();
            // A brace immediately after the arrow opens a block arm body,
            // not a map literal; parenthesize a map arm body.
            let body = if self.check(&TokenKind::LBrace) {
                MatchBody::Block(self.parse_braced_block()?)
            } else {
                let saved = self.swap_modes(false, true, true);
                let body = self.parse_expr();
                self.restore_modes(saved);
                MatchBody::Expr(body?)
            };
            arms.push(MatchArm { pattern, guard, body });
            self.skip_semis();
            if self.check(&TokenKind::RBrace) { break; }
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Expr { line, kind: ExprKind::Match { scrutinee: Box::new(scrutinee), arms } })
    }

    fn register_pattern_binding(&self, bindings: &mut HashSet<String>, name: &str) -> PResult<()> {
        if !bindings.insert(name.to_string()) {
            return Err(self.error(format!("duplicate binding '{}' in pattern", name)));
        }
        Ok(())
    }

    fn parse_pattern(&mut self, bindings: &mut HashSet<String>) -> PResult<Pattern> {
        match self.peek_tag() {
            TokTag::Ident => {
                let first = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    _ => unreachable!(),
                };
                // Collect any dotted continuation (variant pattern heads).
                // A dot on the next line continues the head here: patterns
                // are terminated by `if`/`=>`/`,`/`}`, never by a dot.
                let mut segs: Vec<String> = vec![first];
                loop {
                    self.skip_newlines();
                    let next_is_name = {
                        let mut i = self.pos + 1;
                        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
                        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_)))
                    };
                    if !self.check(&TokenKind::Dot) || !next_is_name { break; }
                    self.bump(); // '.'
                    self.skip_newlines();
                    match self.advance().kind {
                        TokenKind::Ident(n) => segs.push(n),
                        other => return Err(self.error(format!("expected name after '.', found {}", describe(&other)))),
                    }
                }
                if segs.len() == 1 && segs[0] == "_" {
                    return Ok(Pattern::Wildcard);
                }
                if segs.len() >= 2 {
                    let variant = segs.pop().expect("at least two segments");
                    let mut fields: Vec<(String, Pattern)> = Vec::new();
                    self.skip_newlines();
                    if self.eat(&TokenKind::LBrace) {
                        let mut seen_fields: HashSet<String> = HashSet::new();
                        self.suppress_newlines += 1;
                        self.skip_newlines();
                        if !self.check(&TokenKind::RBrace) {
                            loop {
                                self.skip_newlines();
                                let fname = match self.advance().kind {
                                    TokenKind::Ident(f) => f,
                                    other => return Err(self.error(format!("expected field name in pattern, found {}", describe(&other)))),
                                };
                                if !seen_fields.insert(fname.clone()) {
                                    return Err(self.error(format!("duplicate field '{}' in pattern", fname)));
                                }
                                self.skip_newlines();
                                let sub = if self.eat(&TokenKind::Colon) {
                                    self.skip_newlines();
                                    self.parse_pattern(bindings)?
                                } else {
                                    self.register_pattern_binding(bindings, &fname)?;
                                    Pattern::Binding(fname.clone())
                                };
                                fields.push((fname, sub));
                                self.skip_newlines();
                                if !self.eat(&TokenKind::Comma) { break; }
                                self.skip_newlines();
                                if self.check(&TokenKind::RBrace) { break; }
                            }
                        }
                        self.skip_newlines();
                        self.expect(&TokenKind::RBrace, "'}'")?;
                        self.suppress_newlines -= 1;
                    }
                    return Ok(Pattern::Variant { head: segs, variant, fields });
                }
                let name = segs.pop().expect("single segment");
                self.register_pattern_binding(bindings, &name)?;
                Ok(Pattern::Binding(name))
            }
            TokTag::TrueLit => { self.bump(); Ok(Pattern::BoolLit(true)) }
            TokTag::FalseLit => { self.bump(); Ok(Pattern::BoolLit(false)) }
            TokTag::NoneLit => { self.bump(); Ok(Pattern::NoneLit) }
            TokTag::Number => {
                let n = match self.advance().kind {
                    TokenKind::Number(n) => n,
                    _ => unreachable!(),
                };
                Ok(Pattern::NumberLit(n))
            }
            TokTag::Other if self.check(&TokenKind::Minus) => {
                self.bump();
                self.skip_newlines();
                match self.advance().kind {
                    TokenKind::Number(n) => Ok(Pattern::NumberLit(match n {
                        Number::Int(i) => Number::Int(-i),
                        Number::Float(f) => Number::Float(-f),
                    })),
                    other => Err(self.error(format!("expected number after '-' in pattern, found {}", describe(&other)))),
                }
            }
            TokTag::Str => {
                let s = match self.advance().kind {
                    TokenKind::Str(s) => s,
                    _ => unreachable!(),
                };
                Ok(Pattern::StrLit(s))
            }
            TokTag::Bytes => {
                let data = match self.advance().kind {
                    TokenKind::Bytes(data) => data,
                    _ => unreachable!(),
                };
                Ok(Pattern::BytesLit(data))
            }
            _ => {
                let msg = format!("expected pattern, found {}", describe(&self.peek().kind));
                Err(self.error(msg))
            }
        }
    }
    /// Convert a lexed formatted string token into an AST node: literal
    /// text stays text, and each interpolation body is sub-parsed as one
    /// complete expression.
    fn parse_formatted_string(&mut self, parts: Vec<FStrPart>, line: usize) -> PResult<Expr> {
        let mut out: Vec<FormattedPart> = Vec::new();
        for part in parts {
            match part {
                FStrPart::Text(s) => out.push(FormattedPart::Text(s)),
                FStrPart::UnmatchedBrace { line, col, span } => {
                    return Err(ParseError {
                        msg: "unmatched '}' in formatted string (use '}}' for a literal brace)".to_string(),
                        line,
                        col,
                        span,
                        is_eof: false,
                    });
                }
                FStrPart::Unterminated { line, col, span, is_eof } => {
                    return Err(ParseError {
                        msg: "unterminated interpolation in formatted string".to_string(),
                        line,
                        col,
                        span,
                        is_eof,
                    });
                }
                FStrPart::Expr { tokens, line, col, end_line, end_col, span } => {
                    if tokens.is_empty() {
                        return Err(ParseError {
                            msg: "empty interpolation in formatted string".to_string(),
                            line,
                            col,
                            span,
                            is_eof: false,
                        });
                    }
                    let mut sub_tokens = tokens;
                    let eof_span = sub_tokens.last().map(|t| Span::point(t.span.end)).unwrap_or(span);
                    sub_tokens.push(Token { kind: TokenKind::Eof, line: end_line, col: end_col, span: eof_span });
                    let mut sub = Parser { tokens: sub_tokens, pos: 0, header_start: false, allow_construct: true, guard_no_lambda: false, line_strict: false, suppress_newlines: 0, await_context: self.await_context, paren_matches: std::cell::OnceCell::new() };
                    let expr = sub.parse_expr()?;
                    sub.expect(&TokenKind::Eof, "end of input")?;
                    out.push(FormattedPart::Expr(expr));
                }
            }
        }
        Ok(Expr { line, kind: ExprKind::FormattedString(out) })
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        // In a block-header expression allow_construct is false for the
        // whole header; delimited interiors (parens, calls, brackets,
        // maps, blocks) re-enable construction literals for their contents.
        let suppressed = !self.allow_construct;
        self.parse_primary_inner(suppressed)
    }

    fn parse_primary_inner(&mut self, suppressed: bool) -> PResult<Expr> {
        let line = self.peek().line;
        // Only the first primary of a header expression is at its start.
        let at_header_start = self.header_start;
        self.header_start = false;
        match self.peek_tag() {
            TokTag::Number => {
                let n = match self.advance().kind { TokenKind::Number(n) => n, _ => unreachable!() };
                Ok(Expr { line, kind: ExprKind::NumberLit(n) })
            }
            TokTag::Str => {
                let s = match self.advance().kind { TokenKind::Str(s) => s, _ => unreachable!() };
                Ok(Expr { line, kind: ExprKind::StrLit(s) })
            }
            TokTag::Bytes => {
                let data = match self.advance().kind { TokenKind::Bytes(data) => data, _ => unreachable!() };
                Ok(Expr { line, kind: ExprKind::BytesLit(data) })
            }
            TokTag::FStr => {
                let parts = match self.advance().kind { TokenKind::FStr(parts) => parts, _ => unreachable!() };
                self.parse_formatted_string(parts, line)
            }
            TokTag::TrueLit => { self.bump(); Ok(Expr { line, kind: ExprKind::BoolLit(true) }) }
            TokTag::FalseLit => { self.bump(); Ok(Expr { line, kind: ExprKind::BoolLit(false) }) }
            TokTag::NoneLit => { self.bump(); Ok(Expr { line, kind: ExprKind::NoneLit }) }
            TokTag::FunctionKw => self.parse_function_expr(line, false),
            TokTag::AsyncKw => self.parse_async_expr(line),
            TokTag::Ident => {
                if !self.guard_no_lambda && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Arrow)) {
                    let name = match self.advance().kind { TokenKind::Ident(name) => name, _ => unreachable!() };
                    self.bump(); // =>
                    self.parse_arrow_function(line, vec![Param { name, default: None }], false)
                } else if !suppressed && self.is_construct_ahead() {
                    let name = match self.advance().kind { TokenKind::Ident(name) => name, _ => unreachable!() };
                    self.parse_construct(line, name)
                } else {
                    let name = match self.advance().kind { TokenKind::Ident(name) => name, _ => unreachable!() };
                    Ok(Expr { line, kind: ExprKind::Var(name) })
                }
            }
            TokTag::MatchKw => self.parse_match_expr(line),
            TokTag::LParen => {
                // In a guard, a parenthesized expression followed by the
                // arm's arrow is not a lambda parameter list (D1).
                if !self.guard_no_lambda && self.is_arrow_ahead() {
                    let params = self.parse_params()?;
                    self.expect(&TokenKind::Arrow, "'=>'")?;
                    self.parse_arrow_function(line, params, false)
                } else {
                    self.bump();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    self.suppress_newlines += 1;
                    let inner = self.parse_delimited_expr()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.allow_construct = saved;
                    self.suppress_newlines -= 1;
                    Ok(Expr { line, kind: ExprKind::Paren(Box::new(inner)) })
                }
            }
            TokTag::LBracket => {
                self.bump();
                let saved = self.allow_construct;
                self.allow_construct = true;
                self.suppress_newlines += 1;
                self.skip_newlines();
                let mut items = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_delimited_expr()?);
                        if !self.eat(&TokenKind::Comma) { break; }
                        self.skip_newlines();
                        if self.check(&TokenKind::RBracket) { break; }
                    }
                }
                self.expect(&TokenKind::RBracket, "']'")?;
                self.allow_construct = saved;
                self.suppress_newlines -= 1;
                Ok(Expr { line, kind: ExprKind::List(items) })
            }
            TokTag::LBrace => {
                // A map literal at the very start of a block-header
                // expression opens the block instead; parenthesize it.
                if at_header_start {
                    return Err(self.error("expected expression, found '{'"));
                }
                self.bump();
                let saved = self.allow_construct;
                self.allow_construct = true;
                self.suppress_newlines += 1;
                self.skip_newlines();
                let mut pairs = Vec::new();
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        let key = self.parse_delimited_expr()?;
                        self.expect(&TokenKind::Colon, "':'")?;
                        self.skip_newlines();
                        let value = self.parse_delimited_expr()?;
                        pairs.push((key, value));
                        if !self.eat(&TokenKind::Comma) { break; }
                        self.skip_newlines();
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                self.allow_construct = saved;
                self.suppress_newlines -= 1;
                Ok(Expr { line, kind: ExprKind::Map(pairs) })
            }
            TokTag::If => self.parse_if_expr(line),
            _ => {
                let msg = format!("expected expression, found {}", describe(&self.peek().kind));
                Err(self.error(msg))
            }
        }
    }}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer;

    fn parse_source(source: &str) -> Result<Vec<Stmt>, String> {
        let tokens = lexer::lex(source).expect("lex");
        parse(tokens).map_err(|e| e.to_string())
    }

    fn err_of(source: &str) -> String {
        parse_source(source).expect_err("expected parse error")
    }

    #[test]
    fn stray_elif_is_a_parse_error() {
        assert_eq!(err_of("elif true {\n  print(\"x\")\n}"), "1:1: expected expression, found 'elif'");
        assert_eq!(
            err_of("if true {\n  elif true {\n    print(\"x\")\n  }\n}"),
            "2:3: expected expression, found 'elif'"
        );
    }

    #[test]
    fn elif_cannot_be_used_as_an_identifier() {
        assert_eq!(err_of("elif = 1"), "1:1: expected expression, found 'elif'");
        assert_eq!(err_of("x = elif"), "1:5: expected expression, found 'elif'");
        assert_eq!(
            err_of("function f(elif) {\n  return 1\n}"),
            "1:16: expected parameter name, found 'elif'"
        );
        assert_eq!(
            err_of("function elif() {\n  return 1\n}"),
            "1:10: expected '(', found 'elif'"
        );
        assert_eq!(
            err_of("for elif in [1] {\n  print(\"x\")\n}"),
            "1:10: expected loop variable after 'for', found 'elif'"
        );
        assert_eq!(
            err_of("m = {\"a\": 1}\nprint(m.elif)"),
            "2:13: expected name after '.', found 'elif'"
        );
    }

    #[test]
    fn elif_after_else_and_else_elif_are_rejected() {
        assert_eq!(
            err_of("if true {\n  print(\"a\")\n} else elif true {\n  print(\"b\")\n}"),
            "3:8: expected '{', found 'elif'"
        );
        assert_eq!(
            err_of("y = if false { 1 } else elif false { 2 }"),
            "1:25: expected '{', found 'elif'"
        );
        assert_eq!(
            err_of("if true {\n  print(\"a\")\n} else {\n  print(\"b\")\n} elif true {\n  print(\"c\")\n}"),
            "5:3: expected expression, found 'elif'"
        );
    }

    #[test]
    fn if_expression_branch_is_exactly_one_expression() {
        assert_eq!(
            err_of("y = if true { 1; 2 } else { 3 }"),
            "1:16: expected '}', found Semi"
        );
        assert_eq!(
            err_of("y = if true { z = 1 } else { 3 }"),
            "1:17: expected '}', found Assign"
        );
        assert_eq!(
            err_of("y = if true { } else { 2 }"),
            "1:15: expected expression, found RBrace"
        );
    }

    #[test]
    fn elif_requires_a_block_or_braced_expression() {
        assert_eq!(
            err_of("if true {\n  print(\"a\")\n} elif true print(\"b\")"),
            "3:13: expected '{', found identifier 'print'"
        );
        assert_eq!(
            err_of("y = if false { 1 } elif true 2"),
            "1:30: expected '{', found number '2'"
        );
    }

    #[test]
    fn return_does_not_take_elif_as_a_value() {
        // `can_start_expr` excludes `elif`, so `return elif` leaves a stray
        // `elif` which is then a parse error in statement position.
        assert_eq!(
            err_of("function f() {\n  return elif\n}"),
            "2:10: expected expression, found 'elif'"
        );
    }

    #[test]
    fn elif_statement_desugars_to_nested_if() {
        let stmts = parse_source(
            "if a {\n  x = 1\n} elif b {\n  x = 2\n} else {\n  x = 3\n}",
        )
        .expect("parse");
        assert_eq!(stmts.len(), 1);
        let StmtKind::If { cond, else_body, .. } = &stmts[0].kind else { panic!("expected if statement") };
        assert!(matches!(&cond.kind, ExprKind::Var(name) if name == "a"));
        assert_eq!(else_body.len(), 1);
        assert_eq!(else_body[0].line, 3);
        let StmtKind::If { cond, else_body, .. } = &else_body[0].kind else { panic!("expected nested if for elif") };
        assert!(matches!(&cond.kind, ExprKind::Var(name) if name == "b"));
        assert_eq!(else_body.len(), 1);
        let StmtKind::Assign { target, .. } = &else_body[0].kind else { panic!("expected else assignment") };
        assert!(matches!(&target.kind, ExprKind::Var(name) if name == "x"));
        assert_eq!(stmts[0].line, 1);
        assert_eq!(else_body[0].line, 6);
    }

    #[test]
    fn mixed_elif_and_else_if_share_the_nested_shape() {
        let via_elif = parse_source("if a {\n} elif b {\n} else if c {\n} elif d {\n} else {\n}").expect("parse");
        let via_else_if = parse_source("if a {\n} else if b {\n} else if c {\n} else if d {\n} else {\n}").expect("parse");
        assert_eq!(format!("{:?}", via_elif), format!("{:?}", via_else_if));
    }

    #[test]
    fn elif_expression_desugars_to_nested_if_expr() {
        let stmts = parse_source("y = if a { 1 } elif b { 2 } else { 3 }").expect("parse");
        let StmtKind::Assign { value, .. } = &stmts[0].kind else { panic!("expected assignment") };
        let ExprKind::IfExpr { else_expr, .. } = &value.kind else { panic!("expected if expression") };
        let ExprKind::IfExpr { cond, else_expr, .. } = &else_expr.kind else { panic!("expected nested if expression for elif") };
        assert!(matches!(&cond.kind, ExprKind::Var(name) if name == "b"));
        assert!(matches!(&else_expr.kind, ExprKind::NumberLit(n) if *n == crate::number::Number::Float(3.0)));
    }

    #[test]
    fn newline_before_elif_and_else_parses() {
        parse_source("if a {\n}\nelif b {\n}\nelse {\n}").expect("statement chain across lines");
        parse_source("y = if a { 1 }\nelif b { 2 }\nelse { 3 }").expect("expression chain across lines");
    }

    use crate::lexer::lex;

    const CHAINED_MSG: &str =
        "comparison operators cannot be chained; use parentheses to group comparisons";

    fn parse_first_expr(source: &str) -> Expr {
        let tokens = lex(source).expect("lexing should succeed");
        let stmts = match parse(tokens) {
            Ok(stmts) => stmts,
            Err(e) => panic!("expected successful parse of {:?}, got {}:{}: {}", source, e.line, e.col, e.msg),
        };
        match &stmts[0].kind {
            StmtKind::Expr(expr) => expr.clone(),
            _ => panic!("expected expression statement for {:?}", source),
        }
    }

    fn parse_err(source: &str) -> ParseError {
        let tokens = lex(source).expect("lexing should succeed");
        match parse(tokens) {
            Ok(_) => panic!("expected parse error for {:?}", source),
            Err(e) => e,
        }
    }

    fn as_binary(expr: &Expr) -> (BinaryOp, &Expr, &Expr) {
        match &expr.kind {
            ExprKind::Binary(op, left, right) => (*op, left, right),
            // Grouping parens are recorded in the AST (SPEC 7.1) but are
            // transparent for precedence/shape assertions here.
            ExprKind::Paren(inner) => as_binary(inner),
            _ => panic!("expected binary expression"),
        }
    }

    fn as_not(expr: &Expr) -> &Expr {
        match &expr.kind {
            ExprKind::Unary(UnaryOp::Not, operand) => operand,
            ExprKind::Paren(inner) => as_not(inner),
            _ => panic!("expected not expression"),
        }
    }

    fn as_var(expr: &Expr) -> &str {
        match &expr.kind {
            ExprKind::Var(name) => name,
            ExprKind::Paren(inner) => as_var(inner),
            _ => panic!("expected variable expression"),
        }
    }

    #[test]
    fn chained_comparisons_are_parse_errors() {
        let cases: &[(&str, usize, usize)] = &[
            ("1 < 2 < 3", 1, 7),
            ("a == b == c", 1, 8),
            ("a < b == c", 1, 7),
            ("a == b < c", 1, 8),
            ("x in ys in zs", 1, 9),
            ("a != b != c", 1, 8),
            ("a <= b >= c", 1, 8),
            ("a > b < c", 1, 7),
            ("a >= b <= c", 1, 8),
            ("a in b == c", 1, 8),
            ("a == b in c", 1, 8),
            ("1 < 2 <= 3", 1, 7),
            ("a == b == c == d", 1, 8),
            ("1 + 2 < 3 + 4 < 5", 1, 15),
            ("not a == b == c", 1, 12),
            ("a == b == c and d", 1, 8),
            ("a and b == c == d", 1, 14),
            ("a == b or c == d == e", 1, 18),
            ("not (a == b) == c == d", 1, 19),
            ("(a == b == c)", 1, 9),
            ("[a == b == c]", 1, 9),
            ("x = a == b == c", 1, 12),
            ("if a == b == c { d }", 1, 11),
        ];
        for &(source, line, col) in cases {
            let err = parse_err(source);
            assert_eq!(err.msg, CHAINED_MSG, "source: {:?}", source);
            assert_eq!((err.line, err.col), (line, col), "source: {:?}", source);
            assert!(!err.is_eof, "source: {:?}", source);
            assert_eq!(
                err.to_string(),
                format!("{}:{}: {}", line, col, CHAINED_MSG),
                "source: {:?}",
                source
            );
        }
    }

    #[test]
    fn chained_comparison_error_points_at_second_operator_on_later_line() {
        let err = parse_err("a == b\n  == c");
        assert_eq!(err.msg, CHAINED_MSG);
        assert_eq!((err.line, err.col), (2, 3));
        assert!(!err.is_eof);
    }

    #[test]
    fn single_comparison_operators_still_parse() {
        let cases: &[(&str, BinaryOp)] = &[
            ("a == b", BinaryOp::Eq),
            ("a != b", BinaryOp::NotEq),
            ("a < b", BinaryOp::Lt),
            ("a <= b", BinaryOp::LtEq),
            ("a > b", BinaryOp::Gt),
            ("a >= b", BinaryOp::GtEq),
            ("x in ys", BinaryOp::In),
        ];
        for &(source, expected_op) in cases {
            let expr = parse_first_expr(source);
            let (op, left, right) = as_binary(&expr);
            assert_eq!(op, expected_op, "source: {:?}", source);
            assert!(matches!(left.kind, ExprKind::Var(_)), "source: {:?}", source);
            assert!(matches!(right.kind, ExprKind::Var(_)), "source: {:?}", source);
        }
    }

    #[test]
    fn parenthesized_comparisons_remain_valid_and_group() {
        let expr = parse_first_expr("(1 < 2) == true");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Eq);
        let (left_op, _, _) = as_binary(left);
        assert_eq!(left_op, BinaryOp::Lt);
        assert!(matches!(right.kind, ExprKind::BoolLit(true)));

        let expr = parse_first_expr("(a == b) == c");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Eq);
        let (left_op, ll, lr) = as_binary(left);
        assert_eq!(left_op, BinaryOp::Eq);
        assert_eq!(as_var(ll), "a");
        assert_eq!(as_var(lr), "b");
        assert_eq!(as_var(right), "c");

        let expr = parse_first_expr("not (a == b) == c");
        let operand = as_not(&expr);
        let (op, left, right) = as_binary(operand);
        assert_eq!(op, BinaryOp::Eq);
        let (left_op, _, _) = as_binary(left);
        assert_eq!(left_op, BinaryOp::Eq);
        assert_eq!(as_var(right), "c");

        let expr = parse_first_expr("((a == b)) == c");
        let (op, left, _) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Eq);
        let (left_op, _, _) = as_binary(left);
        assert_eq!(left_op, BinaryOp::Eq);

        let expr = parse_first_expr("(a < b) == (c < d)");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Eq);
        assert_eq!(as_binary(left).0, BinaryOp::Lt);
        assert_eq!(as_binary(right).0, BinaryOp::Lt);

        let expr = parse_first_expr("x in ys and z in ws");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::And);
        assert_eq!(as_binary(left).0, BinaryOp::In);
        assert_eq!(as_binary(right).0, BinaryOp::In);
    }

    #[test]
    fn comparison_precedence_relative_to_not_and_or_and_arithmetic() {
        let expr = parse_first_expr("not a == b");
        let operand = as_not(&expr);
        let (op, left, right) = as_binary(operand);
        assert_eq!(op, BinaryOp::Eq);
        assert_eq!(as_var(left), "a");
        assert_eq!(as_var(right), "b");

        let expr = parse_first_expr("not a in b");
        let (op, _, _) = as_binary(as_not(&expr));
        assert_eq!(op, BinaryOp::In);

        let expr = parse_first_expr("a == b and c");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::And);
        assert_eq!(as_binary(left).0, BinaryOp::Eq);
        assert_eq!(as_var(right), "c");

        let expr = parse_first_expr("a and b == c");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::And);
        assert_eq!(as_var(left), "a");
        assert_eq!(as_binary(right).0, BinaryOp::Eq);

        let expr = parse_first_expr("a or b == c and not d < e");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Or);
        assert_eq!(as_var(left), "a");
        let (and_op, and_left, and_right) = as_binary(right);
        assert_eq!(and_op, BinaryOp::And);
        assert_eq!(as_binary(and_left).0, BinaryOp::Eq);
        let (not_operand_op, _, _) = as_binary(as_not(and_right));
        assert_eq!(not_operand_op, BinaryOp::Lt);

        let expr = parse_first_expr("a + b == c * d");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Eq);
        assert_eq!(as_binary(left).0, BinaryOp::Add);
        assert_eq!(as_binary(right).0, BinaryOp::Mul);

        let expr = parse_first_expr("a < b + 1");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Lt);
        assert_eq!(as_var(left), "a");
        assert_eq!(as_binary(right).0, BinaryOp::Add);

        let expr = parse_first_expr("1 + 2 < 3 + 4");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Lt);
        assert_eq!(as_binary(left).0, BinaryOp::Add);
        assert_eq!(as_binary(right).0, BinaryOp::Add);
    }

    #[test]
    fn arithmetic_precedence_and_associativity_unchanged() {
        let expr = parse_first_expr("a - b - c");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Sub);
        assert_eq!(as_binary(left).0, BinaryOp::Sub);
        assert_eq!(as_var(right), "c");

        let expr = parse_first_expr("a + b * c");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Add);
        assert_eq!(as_var(left), "a");
        assert_eq!(as_binary(right).0, BinaryOp::Mul);

        let expr = parse_first_expr("2 ** 3 ** 2");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Pow);
        assert!(matches!(left.kind, ExprKind::NumberLit(_)));
        assert_eq!(as_binary(right).0, BinaryOp::Pow);
    }
    fn parse_ok(source: &str) -> Vec<Stmt> {
        let tokens = crate::lexer::lex(source).expect("lex");
        parse(tokens).expect("parse")
    }

    // Grouping parens are recorded in the AST (SPEC 7.1, non-place
    // receivers) but are transparent for shape assertions here.
    fn unwrap_paren(expr: &Expr) -> &Expr {
        match &expr.kind {
            ExprKind::Paren(inner) => unwrap_paren(inner),
            _ => expr,
        }
    }

    fn assign_parts(stmt: &Stmt) -> (AssignOp, &Expr, &Expr) {
        match &stmt.kind {
            StmtKind::Assign { target, op, value } => (*op, unwrap_paren(target), unwrap_paren(value)),
            other => panic!("expected assignment, got {:?}", std::mem::discriminant(other)),
        }
    }

    fn expr_stmt(stmt: &Stmt) -> &Expr {
        match &stmt.kind {
            StmtKind::Expr(expr) => unwrap_paren(expr),
            other => panic!("expected expression stmt, got {:?}", std::mem::discriminant(other)),
        }
    }

    fn first_fn_body(stmts: &[Stmt]) -> &[Stmt] {
        match &stmts[0].kind {
            StmtKind::FnDef { body, .. } => body,
            other => panic!("expected fn def, got {:?}", std::mem::discriminant(other)),
        }
    }

    fn return_value(stmt: &Stmt) -> &Option<Expr> {
        match &stmt.kind {
            StmtKind::Return(value) => value,
            other => panic!("expected return, got {:?}", std::mem::discriminant(other)),
        }
    }

    #[test]
    fn trailing_binary_operators_continue() {
        let cases: &[(&str, BinaryOp)] = &[
            ("+", BinaryOp::Add),
            ("-", BinaryOp::Sub),
            ("*", BinaryOp::Mul),
            ("/", BinaryOp::Div),
            ("%", BinaryOp::Rem),
            ("**", BinaryOp::Pow),
            ("==", BinaryOp::Eq),
            ("!=", BinaryOp::NotEq),
            ("<", BinaryOp::Lt),
            ("<=", BinaryOp::LtEq),
            (">", BinaryOp::Gt),
            (">=", BinaryOp::GtEq),
            ("in", BinaryOp::In),
            ("and", BinaryOp::And),
            ("or", BinaryOp::Or),
        ];
        for (tok, expected) in cases {
            let stmts = parse_ok(&format!("x = 1 {}\n2\n", tok));
            assert_eq!(stmts.len(), 1, "operator {}", tok);
            let value = assign_parts(&stmts[0]).2;
            match &value.kind {
                ExprKind::Binary(op, _, _) => assert_eq!(*op, *expected, "operator {}", tok),
                other => panic!("op {}: expected binary, got {:?}", tok, std::mem::discriminant(other)),
            }
        }
    }

    #[test]
    fn trailing_prefix_assignment_and_arrow_continue() {
        // not
        let stmts = parse_ok("x = not\nfalse\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Unary(UnaryOp::Not, _)));
        // unary minus
        let stmts = parse_ok("x = -\n5\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Unary(UnaryOp::Neg, _)));
        // assignment operators
        let cases: &[(&str, AssignOp)] = &[
            ("=", AssignOp::Set),
            ("+=", AssignOp::Add),
            ("-=", AssignOp::Sub),
            ("*=", AssignOp::Mul),
            ("/=", AssignOp::Div),
            ("%=", AssignOp::Rem),
            ("**=", AssignOp::Pow),
        ];
        for (tok, expected) in cases {
            let stmts = parse_ok(&format!("x = 0\nx {}\n2\n", tok));
            assert_eq!(stmts.len(), 2, "assign op {}", tok);
            assert_eq!(assign_parts(&stmts[1]).0, *expected, "assign op {}", tok);
        }
        // arrow bodies
        for src in ["f = x =>\n x + 1\n", "f = (a, b) =>\n a + b\n"] {
            let stmts = parse_ok(src);
            assert_eq!(stmts.len(), 1, "{}", src);
            assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Function { .. }), "{}", src);
        }
        // dot at end of line
        let stmts = parse_ok("x = s.\nstrip()\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Call(callee, _) if matches!(&callee.kind, ExprKind::Get(_, name) if name == "strip")));
        // colon at end of line inside a map
        let stmts = parse_ok("x = {\"a\":\n1}\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Map(pairs) if pairs.len() == 1));
    }

    #[test]
    fn multiline_delimiters_ignore_newlines() {
        // Grouping parens, including a leading operator inside them.
        let stmts = parse_ok("x = (10\n+ 5)\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Binary(BinaryOp::Add, _, _)));
        let stmts = parse_ok("x = (\n\n5\n)\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::NumberLit(crate::number::Number::Int(5))));
        let stmts = parse_ok("x = (\nnot false)\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Unary(UnaryOp::Not, _)));
        // Inside parens a call postfix on the next line still continues.
        let stmts = parse_ok("x = (f\n(1))\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Call(_, args) if args.len() == 1));
        // Empty delimiters spread over lines.
        for src in ["x = f(\n)\n", "x = [\n]\n", "x = {\n}\n"] {
            assert_eq!(parse_ok(src).len(), 1, "{}", src);
        }
        // List literal, trailing comma, and leading operator inside brackets.
        let stmts = parse_ok("x = [\n1,\n2,\n]\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::List(items) if items.len() == 2));
        let stmts = parse_ok("x = [10\n+ 5]\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::List(items) if matches!(&items[0].kind, ExprKind::Binary(BinaryOp::Add, _, _))));
        // Call arguments across lines, comma starting a line, blank lines.
        let stmts = parse_ok("x = f(\n1,\n\n2\n, 3)\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Call(_, args) if args.len() == 3));
        // Index and slice.
        let stmts = parse_ok("x = a[\n0\n+ 1\n]\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Index(_, idx) if matches!(&idx.kind, ExprKind::Binary(BinaryOp::Add, _, _))));
        let stmts = parse_ok("x = a[1:\n2]\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Slice { .. }));
        // Map literal: colon on its own line and trailing comma.
        let stmts = parse_ok("x = {\n\"a\"\n:\n1,\n\"b\": 2,\n}\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Map(pairs) if pairs.len() == 2));
        // Parameter list across lines with trailing comma.
        let stmts = parse_ok("function f(\na,\nb,\n) { return a }\n");
        match &stmts[0].kind {
            StmtKind::FnDef { params, .. } => assert_eq!(params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["a", "b"]),
            other => panic!("expected fn def, got {:?}", std::mem::discriminant(other)),
        }
    }

    #[test]
    fn fluent_chains_continue_and_dot5_starts_new_statement() {
        let stmts = parse_ok("x = s\n.strip()\n.lower()\n");
        assert_eq!(stmts.len(), 1);
        let value = assign_parts(&stmts[0]).2;
        assert!(matches!(&value.kind, ExprKind::Call(callee, args) if args.is_empty() && matches!(&callee.kind, ExprKind::Get(_, name) if name == "lower")), "{:?}", value.kind);
        // Fluent dots also continue a call result.
        let stmts = parse_ok("x = f()\n.g()\n");
        assert_eq!(stmts.len(), 1);
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Call(callee, _) if matches!(&callee.kind, ExprKind::Get(_, name) if name == "g")));
        // A bare .5 is a number literal starting a new statement, not a fluent Get.
        let stmts = parse_ok("x = 1\n.5\ny = 2\n");
        assert_eq!(stmts.len(), 3);
        assert!(matches!(expr_stmt(&stmts[1]).kind, ExprKind::NumberLit(crate::number::Number::Float(0.5))));
    }

    #[test]
    fn else_and_block_brace_may_be_on_next_line() {
        let stmts = parse_ok("if false { print(1) }\nelse { print(2) }\n");
        match &stmts[0].kind {
            StmtKind::If { else_body, .. } => assert_eq!(else_body.len(), 1),
            other => panic!("expected if, got {:?}", std::mem::discriminant(other)),
        }
        let stmts = parse_ok("if false { print(1) }\nelse if true { print(2) }\nelse { print(3) }\n");
        match &stmts[0].kind {
            StmtKind::If { else_body, .. } => assert!(matches!(else_body[0].kind, StmtKind::If { .. })),
            other => panic!("expected if, got {:?}", std::mem::discriminant(other)),
        }
        for src in [
            "if false { print(1) } else\n{ print(2) }\n",
            "if true\n{ print(1) }\n",
            "while false\n{ print(1) }\n",
            "for x in [1]\n{ print(x) }\n",
            "for x\nin [1] { print(x) }\n",
            "for x in\n[1] { print(x) }\n",
            "function f()\n{ return 1 }\n",
            "f = function()\n{ return 1 }\n",
        ] {
            let stmts = parse_ok(src);
            assert_eq!(stmts.len(), 1, "{}", src);
        }
        // if-expression else on the next line
        let stmts = parse_ok("x = if true { 1 }\nelse { 2 }\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::IfExpr { else_expr, .. } if matches!(else_expr.kind, ExprKind::NumberLit(crate::number::Number::Int(2)))));
    }

    #[test]
    fn no_implicit_postfix_continuation_across_lines() {
        // a then (b) is two statements, not a call.
        let stmts = parse_ok("callee\n(other)\n");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(expr_stmt(&stmts[0]).kind, ExprKind::Var(ref name) if name == "callee"));
        assert!(matches!(expr_stmt(&stmts[1]).kind, ExprKind::Var(ref name) if name == "other"));
        // f() then [0] is two statements, not indexing.
        let stmts = parse_ok("f()\n[0]\n");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(expr_stmt(&stmts[0]).kind, ExprKind::Call(_, _)));
        assert!(matches!(&expr_stmt(&stmts[1]).kind, ExprKind::List(items) if items.len() == 1));
        // x = y then [a] = pair is a plain assignment, then a destructuring one.
        let stmts = parse_ok("x = y\n[a, b] = pair\n");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(assign_parts(&stmts[0]).1.kind, ExprKind::Var(ref name) if name == "x"));
        assert!(matches!(&assign_parts(&stmts[1]).1.kind, ExprKind::List(items) if items.len() == 2));
    }

    #[test]
    fn leading_operators_do_not_continue() {
        let err = parse_err("a\n+ b\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found Plus");
        assert!(!err.is_eof);
        let err = parse_err("a\nand b\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found 'and'");
        let err = parse_err("a\nin b\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found 'in'");
        let err = parse_err("2\n** 3\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found StarStar");
        // An assignment operator at the start of a line is not an assignment.
        let err = parse_err("x\n= 5\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found Assign");
        // a newline -b is two statements; the second is unary negation.
        let stmts = parse_ok("a\n- b\n");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(expr_stmt(&stmts[1]).kind, ExprKind::Unary(UnaryOp::Neg, ref operand) if matches!(operand.kind, ExprKind::Var(ref name) if name == "b")));
    }

    #[test]
    fn return_value_rule_same_line_only() {
        // Same line: a value.
        let stmts = parse_ok("function f() { return 5 }\n");
        assert!(matches!(return_value(&first_fn_body(&stmts)[0]), Some(_)));
        // Next line: no value; the following expression is its own statement.
        let stmts = parse_ok("function f() {\n return\n 5\n}\n");
        let body = first_fn_body(&stmts);
        assert_eq!(body.len(), 2);
        assert!(return_value(&body[0]).is_none());
        assert!(matches!(expr_stmt(&body[1]).kind, ExprKind::NumberLit(crate::number::Number::Int(5))));
        // Blank lines after return still mean no value.
        let stmts = parse_ok("function f() {\n return\n\n 5\n}\n");
        assert!(return_value(&first_fn_body(&stmts)[0]).is_none());
        // Allowed value starts on the same line.
        let values = [
            "5", "\"s\"", "true", "none", "[1]", "{\"a\": 1}", "(5)", ".5", "-5",
            "not false", "if true { 1 } else { 2 }", "function() { return 1 }", "x => x", "(a) => a",
        ];
        for value in values {
            let stmts = parse_ok(&format!("function f() {{ return {} }}\n", value));
            assert!(return_value(&first_fn_body(&stmts)[0]).is_some(), "return {}", value);
        }
        // Forbidden starts on the same line leave a bare return.
        let stmts = parse_ok("function f() { return while true { break } }\n");
        let body = first_fn_body(&stmts);
        assert!(return_value(&body[0]).is_none());
        assert!(matches!(body[1].kind, StmtKind::While { .. }));
        let stmts = parse_ok("function f() { return for x in [1] { print(x) } }\n");
        let body = first_fn_body(&stmts);
        assert!(return_value(&body[0]).is_none());
        assert!(matches!(body[1].kind, StmtKind::For { .. }));
        let stmts = parse_ok("function f() { return return 5 }\n");
        let body = first_fn_body(&stmts);
        assert!(return_value(&body[0]).is_none());
        assert!(matches!(return_value(&body[1]), Some(_)));
        for (kw, kind) in [("break", "break"), ("continue", "continue")] {
            let stmts = parse_ok(&format!("function f() {{ while true {{ return {} }} }}\n", kw));
            let body = first_fn_body(&stmts);
            let inner = match &body[0].kind {
                StmtKind::While { body, .. } => body,
                other => panic!("expected while, got {:?}", std::mem::discriminant(other)),
            };
            assert!(return_value(&inner[0]).is_none(), "return {}", kw);
            assert_eq!(format!("{:?}", inner[1].kind), if kind == "break" { "Break" } else { "Continue" });
        }
        // '}' and ';' and EOF start no value.
        let stmts = parse_ok("function f() { return }\n");
        assert!(return_value(&first_fn_body(&stmts)[0]).is_none());
        let stmts = parse_ok("function f() { return; }\n");
        assert!(return_value(&first_fn_body(&stmts)[0]).is_none());
        let stmts = parse_ok("return");
        assert!(return_value(&stmts[0]).is_none());
        // A leading '+' on the return line is a parse error, not a value.
        let err = parse_err("function f() { return +5 }\n");
        assert_eq!(err.msg, "expected expression, found Plus");
        // 'else' cannot start a return value.
        assert!(parse_err("function f() { if true { return else { print(1) } } }\n").msg.contains("found 'else'"));
    }

    #[test]
    fn semicolons_and_blank_lines_are_separators() {
        let stmts = parse_ok("x = 1; y = 2;;\n;;\nz = 3;\n");
        assert_eq!(stmts.len(), 3);
        let stmts = parse_ok("\n\nx = 1\n\n\n\ny = 2\n\n");
        assert_eq!(stmts.len(), 2);
        let stmts = parse_ok("function f() { x = 1; return x; }\n");
        assert_eq!(first_fn_body(&stmts).len(), 2);
    }

    #[test]
    fn block_comment_newlines_do_not_terminate_but_real_ones_do() {
        // Binary operator after a multi-line (nested) block comment still continues.
        let stmts = parse_ok("x = 1 /* outer /* inner\nstill */ comment */ + 2\n");
        assert_eq!(stmts.len(), 1);
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Binary(BinaryOp::Add, _, _)));
        // A real newline after the comment makes the '+' a leading operator.
        let err = parse_err("x = 1 /* c\n*/\n+ 2\n");
        assert_eq!(err.to_string(), "3:1: expected expression, found Plus");
        // Line comment: trailing operator continues, leading operator errors.
        let stmts = parse_ok("x = 1 + // c\n2\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Binary(BinaryOp::Add, _, _)));
        let err = parse_err("x = 1 // c\n+ 2\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found Plus");
        // Block-comment newline before a return value does not split it off.
        let stmts = parse_ok("function f() {\n return /* c\n*/ 5\n}\n");
        assert!(matches!(return_value(&first_fn_body(&stmts)[0]), Some(_)));
    }

    #[test]
    fn block_bodies_still_separate_statements_inside_parens() {
        // The function body inside the call parens is a statement context:
        // "a = 5" and "(a)" are two statements there.
        let stmts = parse_ok("x = apply(function() {\n a = 5\n (a)\n return a\n})\n");
        assert_eq!(stmts.len(), 1);
        let value = assign_parts(&stmts[0]).2;
        let args = match &value.kind {
            ExprKind::Call(_, args) => args,
            other => panic!("expected call, got {:?}", std::mem::discriminant(other)),
        };
        let body = match &args[0].expr.kind {
            ExprKind::Function { body, .. } => body,
            other => panic!("expected function, got {:?}", std::mem::discriminant(other)),
        };
        assert_eq!(body.len(), 3);
        assert!(matches!(body[0].kind, StmtKind::Assign { .. }));
        assert!(matches!(expr_stmt(&body[1]).kind, ExprKind::Var(ref name) if name == "a"));
        assert!(matches!(body[2].kind, StmtKind::Return(Some(_))));
    }

    #[test]
    fn if_expression_line_breaks() {
        let stmts = parse_ok("x = if true {\n 10\n}\nelse {\n 20\n}\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::IfExpr { then_expr, else_expr, .. }
            if matches!(then_expr.kind, ExprKind::NumberLit(crate::number::Number::Int(10)))
            && matches!(else_expr.kind, ExprKind::NumberLit(crate::number::Number::Int(20)))));
        // Trailing operator inside a branch continues the branch expression.
        let stmts = parse_ok("x = if true { 1 +\n2 } else { 3 }\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::IfExpr { then_expr, .. }
            if matches!(then_expr.kind, ExprKind::Binary(BinaryOp::Add, _, _))));
        // Leading operator inside a branch does not continue it.
        let err = parse_err("x = if true { 1\n+ 2 }\n");
        assert_eq!(err.to_string(), "2:1: expected '}', found Plus");
        // Probing for a missing else must not consume the newline: a leading
        // operator after the whole if-expression still starts a new statement.
        let err = parse_err("x = if true { 1 }\n+ 2\n");
        assert_eq!(err.to_string(), "2:1: expected expression, found Plus");
    }

    #[test]
    fn incomplete_input_errors_are_eof() {
        for src in [
            "x = (1 +",
            "x = [1,",
            "x = 1 +\n",
            "x = 1 + // c\n",
            "if true {\n",
            "s.\n",
            "x =\n",
            "function f(\n",
            "x = {\n",
            "x = f(\n",
            "x = a[\n",
            "f = x =>\n",
            "x = not\n",
        ] {
            let err = parse_err(src);
            assert!(err.is_eof, "source {:?} error {}", src, err);
        }
    }

    #[test]
    fn crlf_and_same_line_behavior_preserved() {
        let stmts = parse_ok("x = 1 +\r\n2\r\ny = 3\r\n- y\r\n");
        assert_eq!(stmts.len(), 3);
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Binary(BinaryOp::Add, _, _)));
        assert!(matches!(expr_stmt(&stmts[2]).kind, ExprKind::Unary(UnaryOp::Neg, _)));
        // Statements on one line without a separator keep parsing as before.
        let stmts = parse_ok("x = 1 y = 2\n");
        assert_eq!(stmts.len(), 2);
    }

    #[test]
    fn elif_and_else_on_new_lines_with_following_statements() {
        let stmts = parse_ok("if a { x = 1 }\nelif b { x = 2 }\nelif c { x = 3 }\nelse { x = 4 }\ny = 5\n");
        assert_eq!(stmts.len(), 2);
        let StmtKind::If { else_body, .. } = &stmts[0].kind else { panic!("expected if statement") };
        let StmtKind::If { else_body, .. } = &else_body[0].kind else { panic!("expected nested if for elif b") };
        let StmtKind::If { else_body, .. } = &else_body[0].kind else { panic!("expected nested if for elif c") };
        assert!(matches!(else_body[0].kind, StmtKind::Assign { .. }));
        assert!(matches!(stmts[1].kind, StmtKind::Assign { .. }));
        let stmts = parse_ok("x = if a { 1 }\nelif b { 2 }\nelse { 3 }\ny = 4\n");
        assert_eq!(stmts.len(), 2);
        assert_eq!(parse_ok("if a { x = 1 }\nelif b\n{ x = 2 }\n").len(), 1);
        assert_eq!(parse_ok("if a { x = 1 }\nelse\nif b { x = 2 }\n").len(), 1);
    }

    #[test]
    fn catch_and_finally_on_new_lines() {
        let stmts = parse_ok("try { x = 1 }\ncatch e { x = 2 }\nfinally { x = 3 }\n");
        assert_eq!(stmts.len(), 1);
        let StmtKind::Try { catch_binding, catch_body, finally_body, .. } = &stmts[0].kind else { panic!("expected try statement") };
        assert_eq!(catch_binding.as_deref(), Some("e"));
        assert!(catch_body.is_some());
        assert!(finally_body.is_some());
        let stmts = parse_ok("try { x = 1 }\nfinally { x = 2 }\n");
        assert!(matches!(&stmts[0].kind, StmtKind::Try { catch_body: None, finally_body: Some(_), .. }));
        assert_eq!(parse_ok("try\n{ x = 1 }\ncatch\n{ x = 2 }\n").len(), 1);
        let err = parse_err("try { x = 1 }\nprint(x)\n");
        assert!(err.msg.contains("expected 'catch' or 'finally' after try block"), "{}", err.msg);
    }

    #[test]
    fn throw_and_try_newline_basics() {
        let stmts = parse_ok("throw\n\"boom\"\n");
        assert!(matches!(&stmts[0].kind, StmtKind::Throw(expr) if matches!(&expr.kind, ExprKind::StrLit(s) if s == "boom")));
        let stmts = parse_ok("throw \"a\" +\n\"b\"\n");
        assert!(matches!(&stmts[0].kind, StmtKind::Throw(expr) if matches!(expr.kind, ExprKind::Binary(BinaryOp::Add, _, _))));
        let stmts = parse_ok("function f() { return try { x = 1 } catch e { x = 2 } }\n");
        let body = first_fn_body(&stmts);
        assert!(return_value(&body[0]).is_none());
        assert!(matches!(body[1].kind, StmtKind::Try { .. }));
    }

    #[test]
    fn chained_comparison_inside_parens_across_lines() {
        let err = parse_err("x = (a == b\n== c)\n");
        assert_eq!(err.to_string(), "2:1: comparison operators cannot be chained; use parentheses to group comparisons");
    }
    #[test]
    fn formatted_strings_with_newline_termination() {
        let stmts = parse_ok("x = f\"hi {name}\"\nprint(x)\n");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::FormattedString(_)));
        let stmts = parse_ok("x = f\"a\" +\n\"b\"\n");
        assert_eq!(stmts.len(), 1);
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Binary(BinaryOp::Add, left, _) if matches!(left.kind, ExprKind::FormattedString(_))));
        let stmts = parse_ok("x = f\" {s} \"\n.strip()\n");
        assert_eq!(stmts.len(), 1);
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::Call(callee, _) if matches!(&callee.kind, ExprKind::Get(obj, name) if name == "strip" && matches!(obj.kind, ExprKind::FormattedString(_)))));
        let stmts = parse_ok("print(\nf\"hi {name}\",\n2)\n");
        assert!(matches!(expr_stmt(&stmts[0]).kind, ExprKind::Call(_, ref args) if args.len() == 2 && matches!(args[0].expr.kind, ExprKind::FormattedString(_))));
        let stmts = parse_ok("x = [\nf\"{1 + 2}\",\n]\n");
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::List(items) if matches!(items[0].kind, ExprKind::FormattedString(_))));
        assert_eq!(parse_ok("x = f\"outer {f'inner {v}'}\"\n").len(), 1);
    }

    fn await_operand(expr: &Expr) -> &Expr {
        match &expr.kind {
            ExprKind::Unary(UnaryOp::Await, operand) => operand,
            ExprKind::Paren(inner) => await_operand(inner),
            other => panic!("expected await expression, got {:?}", std::mem::discriminant(other)),
        }
    }

    #[test]
    fn async_function_definition_and_expression_forms() {
        let stmts = parse_ok("async function f(a, b = 1) { return await a }\n");
        match &stmts[0].kind {
            StmtKind::FnDef { name, params, is_async, .. } => {
                assert!(is_async);
                assert_eq!(name, "f");
                assert_eq!(params.len(), 2);
                assert!(params[1].default.is_some());
            }
            other => panic!("expected async fn def, got {:?}", std::mem::discriminant(other)),
        }
        // Anonymous and named async function expressions.
        for (src, expected_name) in [
            ("x = async function(a) { return await a }\n", None),
            ("x = async function g(a) { return a }\n", Some("g")),
        ] {
            let stmts = parse_ok(src);
            match &assign_parts(&stmts[0]).2.kind {
                ExprKind::Function { name, is_async, .. } => {
                    assert!(is_async, "{src}");
                    assert_eq!(name.as_deref(), expected_name, "{src}");
                }
                other => panic!("expected async function expr for {src}, got {:?}", std::mem::discriminant(other)),
            }
        }
        // Statement position without a name is an expression statement.
        let stmts = parse_ok("async function() { return 1 }\n");
        assert!(matches!(expr_stmt(&stmts[0]).kind, ExprKind::Function { is_async: true, name: None, .. }));
        // Sync forms stay sync.
        let stmts = parse_ok("function f() { return 1 }\nx = function() { return 2 }\n");
        assert!(matches!(stmts[0].kind, StmtKind::FnDef { is_async: false, .. }));
        assert!(matches!(assign_parts(&stmts[1]).2.kind, ExprKind::Function { is_async: false, .. }));
    }

    #[test]
    fn async_arrow_forms() {
        let cases: &[(&str, usize)] = &[
            ("f = async x => await x\n", 1),
            ("f = async () => await t\n", 0),
            ("f = async (a, b = 1) => await a\n", 2),
            ("f = async (a, b = 1,) => await a\n", 2),
        ];
        for &(src, expected_params) in cases {
            let stmts = parse_ok(src);
            assert_eq!(stmts.len(), 1, "{src}");
            match &assign_parts(&stmts[0]).2.kind {
                ExprKind::Function { name, params, body, is_async } => {
                    assert!(is_async, "{src}");
                    assert_eq!(name, &None, "{src}");
                    assert_eq!(params.len(), expected_params, "{src}");
                    let StmtKind::Return(Some(body_expr)) = &body[0].kind else { panic!("expected desugared arrow return for {src}") };
                    assert!(matches!(body_expr.kind, ExprKind::Unary(UnaryOp::Await, _)), "{src}");
                }
                other => panic!("expected async arrow for {src}, got {:?}", std::mem::discriminant(other)),
            }
        }
        // Defaults and required-before-defaulted rules still apply.
        let err = parse_err("f = async (a = 1, b) => a\n");
        assert!(err.msg.contains("required parameter 'b' cannot follow parameter 'a' with a default value"), "{err}");
        let err = parse_err("f = async (a, a) => a\n");
        assert!(err.msg.contains("duplicate parameter 'a'"), "{err}");
        // Async arrow as a call argument and as a statement.
        parse_ok("register(async (a) => await a)\n");
        let stmts = parse_ok("async x => await x\n");
        assert!(matches!(expr_stmt(&stmts[0]).kind, ExprKind::Function { is_async: true, .. }));
        // Sync arrows stay sync.
        let stmts = parse_ok("f = x => x\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Function { is_async: false, .. }));
    }

    #[test]
    fn await_precedence() {
        // '**' binds tighter than 'await' on its left: await (t ** 2).
        let expr = parse_first_expr("await t ** 2");
        let operand = await_operand(&expr);
        let (op, left, right) = as_binary(operand);
        assert_eq!(op, BinaryOp::Pow);
        assert_eq!(as_var(left), "t");
        assert!(matches!(right.kind, ExprKind::NumberLit(_)));
        // Unary binds tighter than '**' on its right: 2 ** (await t).
        let expr = parse_first_expr("2 ** await t");
        let (op, left, right) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Pow);
        assert!(matches!(left.kind, ExprKind::NumberLit(_)));
        assert_eq!(as_var(await_operand(right)), "t");
        // 'await' binds tighter than '+' and looser than postfix calls.
        let expr = parse_first_expr("await t + 1");
        let (op, left, _) = as_binary(&expr);
        assert_eq!(op, BinaryOp::Add);
        assert_eq!(as_var(await_operand(left)), "t");
        let expr = parse_first_expr("await t.x()");
        assert!(matches!(await_operand(&expr).kind, ExprKind::Call(_, _)));
        // Nested unary operators compose on either side.
        let expr = parse_first_expr("-await t");
        assert!(matches!(expr.kind, ExprKind::Unary(UnaryOp::Neg, ref operand) if matches!(operand.kind, ExprKind::Unary(UnaryOp::Await, _))));
        let expr = parse_first_expr("await -t");
        assert!(matches!(await_operand(&expr).kind, ExprKind::Unary(UnaryOp::Neg, _)));
        let expr = parse_first_expr("await await t");
        assert!(matches!(await_operand(&expr).kind, ExprKind::Unary(UnaryOp::Await, _)));
    }

    #[test]
    fn trailing_await_continues_to_next_line() {
        let stmts = parse_ok("x = await\nt\n");
        assert_eq!(stmts.len(), 1);
        assert_eq!(as_var(await_operand(assign_parts(&stmts[0]).2)), "t");
        parse_ok("async function f() {\n  x = await\n    t\n  return x\n}\n");
    }

    #[test]
    fn await_is_allowed_at_top_level_and_in_async_callables() {
        parse_ok("await t\n");
        parse_ok("if true {\n  while true {\n    try { x = await t } catch e { y = await t } finally { z = await t }\n    for i in xs { await t }\n    break\n  }\n}\n");
        parse_ok("async function f() {\n  if true {\n    while true {\n      try { return await t } catch e { return await t } finally { x = await t }\n    }\n  }\n  return [await t, {\"k\": await t}, await t + 1, if true { await t } else { none }]\n}\n");
        parse_ok("f = async (a) => await a\n");
        parse_ok("x = f\"{await t}\"\n");
        parse_ok("async function f() { return match t { _ if await t => await t } }\n");
        // An async callable nested in a sync callable may await.
        parse_ok("function f() { return async () => await t }\n");
        parse_ok("function f() { return async function() { return await t } }\n");
        // An async lambda in a parameter default may await in its own body.
        parse_ok("function f(a = async () => await t) { return a }\n");
        // Context is restored after nested callables: top-level await
        // after a sync function, a sync arrow, and an async arrow.
        parse_ok("function f() { return 1 }\nawait t\n");
        parse_ok("f = x => x\nawait t\n");
        parse_ok("f = async x => await x\nawait t\n");
        parse_ok("async function f(a = 1) { return await a }\nawait t\n");
    }

    #[test]
    fn await_in_sync_callables_is_a_parse_error() {
        const SYNC_MSG: &str = "'await' is only allowed inside an async function or at the top level";
        for src in [
            "function f() { return await t }\n",
            "f = x => await x\n",
            "f = () => await t\n",
            "async function f() { return x => await x }\n",
            "async function f() { return function() { return await t } }\n",
            "f = async () => function() { return await t }\n",
            "function f() { while true { try { await t } catch e { } } }\n",
            "function f() { return f\"{await t}\" }\n",
        ] {
            let err = parse_err(src);
            assert_eq!(err.msg, SYNC_MSG, "source: {src:?}");
        }
    }

    #[test]
    fn await_in_parameter_defaults_is_a_parse_error() {
        const DEFAULT_MSG: &str = "'await' is not allowed in parameter default expressions";
        for src in [
            "function f(a = await t) { return a }\n",
            "async function f(a = await t) { return a }\n",
            "x = function(a = await t) { return a }\n",
            "x = async function(a = await t) { return a }\n",
            "f = (a = await t) => a\n",
            "f = async (a = await t) => await a\n",
            "async function f() { return async (a = await t) => a }\n",
            "async function f() { return function(a = await t) { return a } }\n",
            "function f(a = [await t]) { return a }\n",
            "function f(a = g(await t)) { return a }\n",
            "function f(a = (b = await t) => b) { return a }\n",
            "function f(a = async (b = await t) => b) { return a }\n",
        ] {
            let err = parse_err(src);
            assert_eq!(err.msg, DEFAULT_MSG, "source: {src:?}");
        }
    }

    #[test]
    fn await_without_operand_is_a_parse_error() {
        for src in ["x = await", "x = await\n", "await;", "async function f() { return await }\n"] {
            let err = parse_err(src);
            assert!(err.msg.contains("expected expression"), "source: {src:?}, err: {err}");
        }
    }

    #[test]
    fn invalid_async_usage_is_a_parse_error() {
        for src in [
            "x = async",
            "x = async + 1\n",
            "async + 1\n",
            "x = async y\n",
            "x = async (a)\n",
            "async\n",
            "async = 1\n",
        ] {
            let err = parse_err(src);
            assert!(
                err.msg.contains("expected 'function' or a lambda after 'async'"),
                "source: {src:?}, err: {err}"
            );
        }
        // A bare async function header with no parameter list is incomplete.
        let err = parse_err("async function");
        assert!(err.msg.contains("expected '('"), "{err}");
    }

    #[test]
    fn async_and_await_cannot_be_used_as_identifiers() {
        assert!(parse_err("async = 1\n").msg.contains("expected 'function' or a lambda after 'async'"));
        assert!(parse_err("await = 1\n").msg.contains("expected expression"));
        assert!(parse_err("function f(async) { return 1 }\n").msg.contains("expected parameter name, found 'async'"));
        assert!(parse_err("function f(await) { return 1 }\n").msg.contains("expected parameter name, found 'await'"));
        assert!(parse_err("print(m.await)\n").msg.contains("expected name after '.', found 'await'"));
        assert!(parse_err("print(m.async)\n").msg.contains("expected name after '.', found 'async'"));
        assert!(parse_err("f = async => 1\n").msg.contains("expected 'function' or a lambda after 'async'"));
        // Identifiers containing the keywords keep working.
        let stmts = parse_ok("asyncx = 1\nawaitx = 2\nx = asyncx + awaitx\n");
        assert_eq!(stmts.len(), 3);
    }
    #[test]
    fn formatted_string_newline_and_eof_errors() {
        let err = crate::lexer::lex("x = f\"abc\n").unwrap_err();
        assert_eq!(err.msg, "unterminated formatted string (newline in formatted string)");
        assert!(!err.is_eof);
        let err = crate::lexer::lex("x = f\"abc").unwrap_err();
        assert_eq!(err.msg, "unterminated formatted string");
        assert!(err.is_eof);
    }

    #[test]
    fn duplicate_checks_report_first_duplicate() {
        // Enum variants: the first repeated name wins, and a duplicate
        // variant is reported before its fields are examined.
        let err = parse_err("enum E { A, B, B, A }\n");
        assert_eq!(err.msg, "duplicate variant 'B' in enum E");
        let err = parse_err("enum E { A, A { x, x } }\n");
        assert_eq!(err.msg, "duplicate variant 'A' in enum E");
        // Enum variant fields.
        let err = parse_err("enum E { V { x, y, x } }\n");
        assert_eq!(err.msg, "duplicate field 'x' in variant E.V");
        // Record fields report at the duplicate field token.
        let err = parse_err("record R { a, b, a, b }\n");
        assert_eq!(err.msg, "duplicate field 'a' in record R");
        assert_eq!((err.line, err.col), (1, 18));
        // Parameters: a duplicate wins over the required-after-default
        // rule and over parsing the duplicate's default expression.
        let err = parse_err("function f(a, b, b, a) { return b }\n");
        assert_eq!(err.msg, "duplicate parameter 'b'");
        assert_eq!((err.line, err.col), (1, 18));
        let err = parse_err("function f(a = 1, a) { return a }\n");
        assert_eq!(err.msg, "duplicate parameter 'a'");
        let err = parse_err("function f(a, a = ) { return a }\n");
        assert_eq!(err.msg, "duplicate parameter 'a'");
        // Keyword arguments: a duplicate wins over parsing its value.
        let err = parse_err("x = f(a = 1, b = 2, b = 3, a = 4)\n");
        assert_eq!(err.msg, "duplicate keyword argument 'b'");
        assert_eq!((err.line, err.col), (1, 21));
        let err = parse_err("x = f(a = 1, a = )\n");
        assert_eq!(err.msg, "duplicate keyword argument 'a'");
        assert_eq!((err.line, err.col), (1, 14));
        // Pattern fields: a duplicate field wins over a duplicate binding
        // in its subpattern, in both colon and shorthand forms.
        let err = parse_err("match v { E.V { f: x, f: x } => 0 }\n");
        assert_eq!(err.msg, "duplicate field 'f' in pattern");
        let err = parse_err("match v { E.V { f, f } => 0 }\n");
        assert_eq!(err.msg, "duplicate field 'f' in pattern");
        // Pattern bindings: duplicates are caught across fields and
        // across nested patterns sharing the arm's binding scope.
        let err = parse_err("match v { E.V { f: x, g: x } => 0 }\n");
        assert_eq!(err.msg, "duplicate binding 'x' in pattern");
        let err = parse_err("match v { E.V { f: E.W { g: x }, h: x } => 0 }\n");
        assert_eq!(err.msg, "duplicate binding 'x' in pattern");
    }

    #[test]
    fn large_duplicate_scans_parse_in_linear_time() {
        use std::time::{Duration, Instant};
        fn sources(n: usize) -> Vec<(&'static str, String)> {
            let names = |prefix: &str| {
                (0..n).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>().join(", ")
            };
            let pairs = |field: &str, value: &dyn Fn(usize) -> String| {
                (0..n).map(|i| format!("{field}{i}: {}", value(i))).collect::<Vec<_>>().join(", ")
            };
            vec![
                ("record fields", format!("record R {{ {} }}\n", names("f"))),
                ("enum variants", format!("enum E {{ {} }}\n", names("V"))),
                ("enum variant fields", format!("enum E {{ V {{ {} }} }}\n", names("f"))),
                ("parameters", format!("function f({}) {{ return 1 }}\n", names("p"))),
                (
                    "keyword arguments",
                    format!(
                        "x = f({})\n",
                        (0..n).map(|i| format!("k{i} = {i}")).collect::<Vec<_>>().join(", ")
                    ),
                ),
                (
                    "pattern fields and bindings",
                    format!("match v {{ E.V {{ {} }} => 0 }}\n", pairs("f", &|i| format!("b{i}"))),
                ),
            ]
        }
        let small_n = 2_000;
        let large_n = 8_000;
        let small = sources(small_n);
        let large = sources(large_n);
        // Quadrupling the item count must stay linear-ish (not the 16x
        // growth of a quadratic scan), allowing generous timing slack.
        let best = |source: &str| {
            let mut elapsed = Duration::MAX;
            for _ in 0..3 {
                let start = Instant::now();
                parse_source(source).expect("parse large source");
                elapsed = elapsed.min(start.elapsed());
            }
            elapsed
        };
        for ((label, small_src), (_, large_src)) in small.iter().zip(large.iter()) {
            let small_time = best(small_src);
            let large_time = best(large_src);
            assert!(
                large_time < small_time * 10 + Duration::from_millis(100),
                "{label}: parsing {large_n} items took {large_time:?}, vs {small_time:?} for {small_n} items (expected linear-ish scaling)"
            );
        }
        // The large parses keep every item, in source order.
        for (label, src) in large.iter() {
            let stmts = parse_source(src).expect("parse large source");
            let last = large_n - 1;
            match *label {
                "record fields" => match &stmts[0].kind {
                    StmtKind::RecordDecl { fields, .. } => {
                        assert_eq!(fields.len(), large_n);
                        assert_eq!(fields[0], "f0");
                        assert_eq!(fields[last], format!("f{last}"));
                    }
                    other => panic!("expected record decl, got {:?}", std::mem::discriminant(other)),
                },
                "enum variants" => match &stmts[0].kind {
                    StmtKind::EnumDecl { variants, .. } => {
                        assert_eq!(variants.len(), large_n);
                        assert_eq!(variants[0].name, "V0");
                        assert_eq!(variants[last].name, format!("V{last}"));
                    }
                    other => panic!("expected enum decl, got {:?}", std::mem::discriminant(other)),
                },
                "enum variant fields" => match &stmts[0].kind {
                    StmtKind::EnumDecl { variants, .. } => {
                        assert_eq!(variants.len(), 1);
                        assert_eq!(variants[0].fields.len(), large_n);
                        assert_eq!(variants[0].fields[0], "f0");
                        assert_eq!(variants[0].fields[last], format!("f{last}"));
                    }
                    other => panic!("expected enum decl, got {:?}", std::mem::discriminant(other)),
                },
                "parameters" => match &stmts[0].kind {
                    StmtKind::FnDef { params, .. } => {
                        assert_eq!(params.len(), large_n);
                        assert_eq!(params[0].name, "p0");
                        assert_eq!(params[last].name, format!("p{last}"));
                    }
                    other => panic!("expected fn def, got {:?}", std::mem::discriminant(other)),
                },
                "keyword arguments" => match &stmts[0].kind {
                    StmtKind::Assign { value, .. } => match &value.kind {
                        ExprKind::Call(_, args) => {
                            assert_eq!(args.len(), large_n);
                            assert_eq!(args[0].keyword.as_deref(), Some("k0"));
                            assert_eq!(args[last].keyword.as_deref(), Some(format!("k{last}").as_str()));
                        }
                        other => panic!("expected call, got {:?}", std::mem::discriminant(other)),
                    },
                    other => panic!("expected assignment, got {:?}", std::mem::discriminant(other)),
                },
                "pattern fields and bindings" => match &stmts[0].kind {
                    StmtKind::Expr(expr) => match &expr.kind {
                        ExprKind::Match { arms, .. } => match &arms[0].pattern {
                            Pattern::Variant { fields, .. } => {
                                assert_eq!(fields.len(), large_n);
                                assert_eq!(fields[0].0, "f0");
                                assert_eq!(fields[last].0, format!("f{last}"));
                                assert!(matches!(&fields[0].1, Pattern::Binding(name) if name == "b0"));
                                assert!(matches!(&fields[last].1, Pattern::Binding(name) if name == &format!("b{last}")));
                            }
                            other => panic!("expected variant pattern, got {:?}", std::mem::discriminant(other)),
                        },
                        other => panic!("expected match, got {:?}", std::mem::discriminant(other)),
                    },
                    other => panic!("expected expression statement, got {:?}", std::mem::discriminant(other)),
                },
                other => panic!("unexpected source {other}"),
            }
        }
    }

    fn parser_for(tokens: Vec<Token>) -> Parser {
        Parser { tokens, pos: 0, header_start: false, allow_construct: true, guard_no_lambda: false, line_strict: false, suppress_newlines: 0, await_context: AwaitContext::Allowed, paren_matches: std::cell::OnceCell::new() }
    }

    #[test]
    fn arrow_ahead_queries_stay_linear_under_deep_nesting() {
        use std::time::{Duration, Instant};
        fn arrow_flags(n: usize, arrow: bool) -> Vec<bool> {
            let suffix = if arrow { " => y" } else { "" };
            let src = format!("{}x{}{suffix}\n", "(".repeat(n), ")".repeat(n));
            let tokens = lex(&src).expect("lex");
            let mut parser = parser_for(tokens);
            let mut flags = Vec::new();
            for i in 0..parser.tokens.len() {
                if matches!(parser.tokens[i].kind, TokenKind::LParen) {
                    parser.pos = i;
                    flags.push(parser.is_arrow_ahead());
                }
            }
            flags
        }
        // Correctness at every nesting level, with and without an arrow
        // after the outermost matching ')'.
        let flags = arrow_flags(2_000, true);
        assert_eq!(flags.len(), 2_000);
        assert!(flags[0] && flags[1..].iter().all(|f| !f));
        assert!(arrow_flags(2_000, false).iter().all(|f| !f));
        // Quadrupling the depth must stay linear-ish (not the 16x growth
        // of rescanning to the matching ')' per '('), with generous slack.
        let best = |n: usize| {
            let src = format!("{}x{} => y\n", "(".repeat(n), ")".repeat(n));
            let tokens = lex(&src).expect("lex");
            let positions: Vec<usize> = tokens
                .iter()
                .enumerate()
                .filter(|(_, t)| matches!(t.kind, TokenKind::LParen))
                .map(|(i, _)| i)
                .collect();
            let mut elapsed = Duration::MAX;
            for _ in 0..3 {
                let mut parser = parser_for(tokens.clone());
                let start = Instant::now();
                for &i in &positions {
                    parser.pos = i;
                    assert_eq!(parser.is_arrow_ahead(), i == 0);
                }
                elapsed = elapsed.min(start.elapsed());
            }
            elapsed
        };
        let small_time = best(2_000);
        let large_time = best(8_000);
        assert!(
            large_time < small_time * 10 + Duration::from_millis(100),
            "arrow lookahead for 8000 nested parens took {large_time:?}, vs {small_time:?} for 2000 (expected linear-ish scaling)"
        );
    }

    #[test]
    fn arrow_ahead_matches_forward_scan_at_every_paren() {
        // For each '(' in source order: does a matching ')' exist with an
        // Arrow token immediately after it? (The pre-cache forward scan's
        // semantics, including stopping at Eof and ignoring every other
        // token kind inside the parens.)
        let cases: &[(&str, &[bool])] = &[
            ("(((x)))", &[false, false, false]),
            ("(((x))) => y", &[true, false, false]),
            ("((x) => y)", &[false, true]),
            ("((x) => y", &[false, true]),
            ("(x", &[false]),
            ("(", &[false]),
            ("()", &[false]),
            ("() => y", &[true]),
            ("(x)) => y", &[false]),
            (") (x) => y", &[true]),
            ("(f(x)) => y", &[true, false]),
            ("([x]) => y", &[true]),
            ("([)] ) =>", &[false]),
            ("(\")\") => y", &[true]),
            ("(\" => \")", &[false]),
            ("(x)\n=> y", &[false]),
            ("(x) => (y) => y", &[true, true]),
            ("f((a) => a)", &[false, true]),
            ("async (a) => a", &[true]),
            ("x = (a)\n", &[false]),
        ];
        for &(src, expected) in cases {
            let tokens = lex(src).expect("lex");
            let mut parser = parser_for(tokens);
            let mut got = Vec::new();
            for i in 0..parser.tokens.len() {
                if matches!(parser.tokens[i].kind, TokenKind::LParen) {
                    parser.pos = i;
                    got.push(parser.is_arrow_ahead());
                }
            }
            assert_eq!(got, expected, "source: {src:?}");
        }
    }

    #[test]
    fn arrow_ahead_stops_at_eof_tokens() {
        // The lexer only emits a trailing Eof, but the scan semantics stop
        // at any Eof: a '(' before it never matches across it, while a '('
        // after it matches within its own segment.
        let tok = |kind: TokenKind| Token { kind, line: 1, col: 1, span: Span::default() };
        let tokens = vec![
            tok(TokenKind::LParen),
            tok(TokenKind::Eof),
            tok(TokenKind::Ident("x".to_string())),
            tok(TokenKind::LParen),
            tok(TokenKind::RParen),
            tok(TokenKind::Arrow),
            tok(TokenKind::Eof),
        ];
        let mut parser = parser_for(tokens);
        parser.pos = 0;
        assert!(!parser.is_arrow_ahead(), "Eof before the match stops the scan");
        parser.pos = 3;
        assert!(parser.is_arrow_ahead(), "'(' after the Eof matches in its segment");
    }

    #[test]
    fn arrow_heads_and_paren_exprs_keep_their_shapes() {
        let param_counts: &[(&str, usize)] = &[
            ("f = (a) => a + 1\n", 1),
            ("f = () => 1\n", 0),
            ("f = (a, b = 2) => a\n", 2),
            ("f = async (a) => await a\n", 1),
            ("f = (a) => (b) => a + b\n", 1),
        ];
        for &(src, expected) in param_counts {
            let stmts = parse_ok(src);
            assert_eq!(stmts.len(), 1, "{src}");
            match &assign_parts(&stmts[0]).2.kind {
                ExprKind::Function { params, .. } => assert_eq!(params.len(), expected, "{src}"),
                other => panic!("expected arrow function for {src:?}, got {:?}", std::mem::discriminant(other)),
            }
        }
        let stmts = parse_ok("f = (a, b = 2) => a\n");
        match &assign_parts(&stmts[0]).2.kind {
            ExprKind::Function { params, .. } => {
                assert!(params[0].default.is_none());
                assert!(params[1].default.is_some());
            }
            other => panic!("expected arrow function, got {:?}", std::mem::discriminant(other)),
        }
        // Parenthesized arrow: the outer parens group, they are not params.
        let stmts = parse_ok("f = ((a) => a)\n");
        let StmtKind::Assign { value, .. } = &stmts[0].kind else { panic!("expected assignment") };
        assert!(
            matches!(&value.kind, ExprKind::Paren(inner) if matches!(&inner.kind, ExprKind::Function { .. })),
            "expected Paren(Function), got {value:?}"
        );
        // Calling a parenthesized arrow.
        let stmts = parse_ok("((a) => a)(1)\n");
        assert!(
            matches!(&expr_stmt(&stmts[0]).kind, ExprKind::Call(callee, _) if matches!(&unwrap_paren(callee).kind, ExprKind::Function { .. })),
            "expected call of arrow, got {:?}",
            stmts[0]
        );
        // Arrows among call arguments and list items.
        let stmts = parse_ok("g(1, (a) => a, 2)\n");
        match &expr_stmt(&stmts[0]).kind {
            ExprKind::Call(_, args) => assert!(matches!(args[1].expr.kind, ExprKind::Function { .. })),
            other => panic!("expected call, got {:?}", std::mem::discriminant(other)),
        }
        let stmts = parse_ok("xs = [(a) => a, ((b))]\n");
        match &assign_parts(&stmts[0]).2.kind {
            ExprKind::List(items) => {
                assert!(matches!(items[0].kind, ExprKind::Function { .. }));
                assert_eq!(as_var(&items[1]), "b");
            }
            other => panic!("expected list, got {:?}", std::mem::discriminant(other)),
        }
        // Plain parenthesized expressions stay grouping parens.
        let stmts = parse_ok("x = ((a))\n");
        assert_eq!(as_var(assign_parts(&stmts[0]).2), "a");
        for src in ["x = (f((a)))\n", "x = ([1, (2)])\n", "m = ({ \"k\": (1) })\n", "x = (a + b) * c\n"] {
            parse_ok(src);
        }
        // Parens and arrows inside string literals are single tokens.
        let stmts = parse_ok("x = (\") => (\")\n");
        let StmtKind::Assign { value, .. } = &stmts[0].kind else { panic!("expected assignment") };
        match &value.kind {
            ExprKind::Paren(inner) => match &inner.kind {
                ExprKind::StrLit(s) => assert_eq!(s, ") => ("),
                other => panic!("expected string literal, got {:?}", std::mem::discriminant(other)),
            },
            other => panic!("expected parenthesized string, got {:?}", std::mem::discriminant(other)),
        }
        let stmts = parse_ok("f = (a) => \") => (\"\n");
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::Function { .. }));
        // Formatted-string interpolations sub-parse their own token streams.
        parse_ok("x = f\"{(a) => a}\"\n");
        parse_ok("x = (f\"{((1))}\")\n");
        // Match guards: a parenthesized guard expression before the arm
        // arrow is not a lambda, but delimiters inside the guard
        // re-enable lambdas.
        let stmts = parse_ok("r = match x {\n  _ if (ok) => 1\n  _ => 2\n}\n");
        match &assign_parts(&stmts[0]).2.kind {
            ExprKind::Match { arms, .. } => {
                assert_eq!(arms.len(), 2);
                let guard = arms[0].guard.as_ref().expect("guard");
                assert_eq!(as_var(guard), "ok");
                assert!(matches!(&arms[0].body, MatchBody::Expr(e) if matches!(e.kind, ExprKind::NumberLit(_))));
            }
            other => panic!("expected match, got {:?}", std::mem::discriminant(other)),
        }
        let stmts = parse_ok("r = match x {\n  _ if f((a) => a) => 1\n  _ => 2\n}\n");
        match &assign_parts(&stmts[0]).2.kind {
            ExprKind::Match { arms, .. } => {
                let guard = arms[0].guard.as_ref().expect("guard");
                match &unwrap_paren(guard).kind {
                    ExprKind::Call(_, args) => assert!(matches!(args[0].expr.kind, ExprKind::Function { .. })),
                    other => panic!("expected guard call, got {:?}", std::mem::discriminant(other)),
                }
            }
            other => panic!("expected match, got {:?}", std::mem::discriminant(other)),
        }
        // An async parenthesized lambda in a guard is not a lambda either.
        let err = parse_err("r = match x {\n  _ if async (a) => a => 1\n  _ => 2\n}\n");
        assert!(err.msg.contains("expected 'function' or a lambda after 'async'"), "{err}");
    }

    #[test]
    fn arrow_detection_errors_keep_their_positions() {
        let cases: &[(&str, usize, usize, &str)] = &[
            ("x = (\n", 2, 1, "expected expression, found end of input"),
            ("x = (a", 1, 7, "expected ')', found end of input"),
            ("x = ((a)\n", 2, 1, "expected ')', found end of input"),
            ("x = (a))\n", 1, 8, "expected expression, found ')'"),
            ("x = (a, b)\n", 1, 7, "expected ')', found ','"),
            ("f = ((a)\n) => a\n", 1, 7, "expected parameter name, found '('"),
            ("x = (a)\n=> a\n", 2, 1, "expected expression, found '=>'"),
            ("f = (a) =>\n", 2, 1, "expected expression, found end of input"),
            ("x = ((a) => a\n", 2, 1, "expected ')', found end of input"),
        ];
        for &(src, line, col, msg) in cases {
            let err = parse_err(src);
            assert_eq!((err.line, err.col, err.msg.as_str()), (line, col, msg), "source: {src:?}");
        }
    }

    #[test]
    fn deeply_nested_parens_parse_to_matching_depth() {
        // Parser recursion, not arrow lookahead, bounds the nesting depth
        // a test thread can parse; 64 levels keeps a wide margin under
        // that while still exercising every nesting level's arrow check.
        let depth = 64;
        let src = format!("x = {}a{}\n", "(".repeat(depth), ")".repeat(depth));
        let stmts = parse_ok(&src);
        let StmtKind::Assign { value, .. } = &stmts[0].kind else { panic!("expected assignment") };
        let (mut layers, mut cur) = (0usize, value);
        while let ExprKind::Paren(inner) = &cur.kind {
            layers += 1;
            cur = inner;
        }
        assert_eq!(layers, depth);
        assert_eq!(as_var(cur), "a");
        // The same nesting around an arrow: 63 grouping parens, then the
        // arrow head at the bottom.
        let src = format!("x = {}(a) => a{}\n", "(".repeat(depth - 1), ")".repeat(depth - 1));
        let stmts = parse_ok(&src);
        let StmtKind::Assign { value, .. } = &stmts[0].kind else { panic!("expected assignment") };
        let (mut layers, mut cur) = (0usize, value);
        while let ExprKind::Paren(inner) = &cur.kind {
            layers += 1;
            cur = inner;
        }
        assert_eq!(layers, depth - 1);
        assert!(matches!(cur.kind, ExprKind::Function { .. }), "expected arrow at the bottom, got {cur:?}");
        // Nesting around a would-be parameter name is not a parameter
        // list, even though the outermost match is followed by '=>'.
        let src = format!("f = {}a{} => a\n", "(".repeat(depth), ")".repeat(depth));
        let err = parse_err(&src);
        assert!(err.msg.contains("expected parameter name, found '('"), "{err}");
    }

}



