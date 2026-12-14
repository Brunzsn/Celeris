use crate::ast::*;
use crate::lexer::{describe, Token, TokenKind};
use std::fmt;
use std::mem::discriminant;

#[derive(Debug, Clone)]
pub struct ParseError {
    pub msg: String,
    pub line: usize,
    pub col: usize,
    pub is_eof: bool,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.msg)
    }
}
impl std::error::Error for ParseError {}

type PResult<T> = Result<T, ParseError>;

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    // True only at the very start of a block-header expression (if/while
    // condition, for iterable, match scrutinee, if-expression condition):
    // a `{` there opens the block, so a map literal or a construction
    // literal at the start must be parenthesized (spec 3.1). Cleared by
    // the first primary; nested positions (after an operator, inside
    // delimiters) are unaffected.
    header_start: bool,
    // True anywhere inside a block-header expression (even after the
    // first primary): a dotted name followed by a brace there usually
    // opens the block, so a construction literal is only recognized
    // when the brace contents look like fields (see parse_primary).
    in_header: bool,
    // True while parsing a match guard: an identifier there cannot start
    // a lambda, because the following arrow belongs to the arm. Reset
    // inside delimiters, where a lambda is unambiguous.
    guard_no_lambda: bool,
    // True while parsing a match arm body or guard: a binary/postfix
    // continuation starting on a later line ends the body (the next arm's
    // pattern, e.g. a negative literal, begins there). Reset inside
    // delimiters, where newlines are ignored.
    line_strict: bool,
    // Braced-block nesting depth, for the enum top-level rule.
    block_depth: usize,
}

pub fn parse(tokens: Vec<Token>) -> PResult<Vec<Stmt>> {
    let mut parser = Parser { tokens, pos: 0, header_start: false, in_header: false, line_strict: false, guard_no_lambda: false, block_depth: 0 };
    parser.parse_program()
}

impl Parser {
    fn peek(&self) -> &Token { &self.tokens[self.pos] }
    fn advance(&mut self) -> Token {
        let tok = self.tokens[self.pos].clone();
        if self.pos < self.tokens.len() - 1 { self.pos += 1; }
        tok
    }
    fn check(&self, kind: &TokenKind) -> bool { discriminant(&self.peek().kind) == discriminant(kind) }
    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) { self.advance(); true } else { false }
    }
    fn error(&self, msg: impl Into<String>) -> ParseError {
        let tok = self.peek();
        ParseError { msg: msg.into(), line: tok.line, col: tok.col, is_eof: matches!(tok.kind, TokenKind::Eof) }
    }
    fn expect(&mut self, kind: &TokenKind, what: &str) -> PResult<Token> {
        if self.check(kind) { Ok(self.advance()) }
        else { Err(self.error(format!("expected {}, found {}", what, describe(&self.peek().kind)))) }
    }
    fn skip_semis(&mut self) { while self.eat(&TokenKind::Semi) {} }

    fn prev_token_line(&self) -> usize {
        if self.pos == 0 { self.peek().line } else { self.tokens[self.pos - 1].line }
    }

    // True when a continuation token at the peek position starts a new
    // line in line-strict mode (match arm body / guard).
    fn at_line_boundary(&self) -> bool {
        self.line_strict && self.peek().line != self.prev_token_line()
    }

    fn swap_modes(&mut self, header_start: bool, in_header: bool, line_strict: bool) -> (bool, bool, bool, bool) {
        let saved = (self.header_start, self.in_header, self.line_strict, self.guard_no_lambda);
        self.header_start = header_start;
        self.in_header = in_header;
        self.line_strict = line_strict;
        self.guard_no_lambda = false;
        saved
    }

    fn restore_modes(&mut self, saved: (bool, bool, bool, bool)) {
        self.header_start = saved.0;
        self.in_header = saved.1;
        self.line_strict = saved.2;
        self.guard_no_lambda = saved.3;
    }

    // Parse a block-header expression (if/while conditions, for iterable,
    // match scrutinee, if-expression conditions): a map or construction
    // literal at its very start is not recognized there (parenthesize it);
    // after the first primary the usual literal rules apply.
    fn parse_header_expr(&mut self) -> PResult<Expr> {
        let saved = self.swap_modes(true, true, self.line_strict);
        let expr = self.parse_expr();
        self.restore_modes(saved);
        expr
    }

    // Parse an expression inside a delimiter (parens, brackets, map or
    // construction braces, call arguments), where newlines are ignored and
    // construction literals are recognized.
    fn parse_delimited_expr(&mut self) -> PResult<Expr> {
        let saved = self.swap_modes(false, false, false);
        let expr = self.parse_expr();
        self.restore_modes(saved);
        expr
    }

    fn parse_program(&mut self) -> PResult<Vec<Stmt>> {
        let stmts = self.parse_block(&[])?;
        self.expect(&TokenKind::Eof, "end of input")?;
        Ok(stmts)
    }

    /// Parse statements until EOF or any terminator discriminant in `terminators`.
    fn parse_block(&mut self, terminators: &[TokenKind]) -> PResult<Vec<Stmt>> {
        let mut stmts = Vec::new();
        loop {
            self.skip_semis();
            if self.check(&TokenKind::Eof) { break; }
            if terminators.iter().any(|t| self.check(t)) { break; }
            stmts.push(self.parse_statement()?);
        }
        Ok(stmts)
    }

    fn parse_braced_block(&mut self) -> PResult<Vec<Stmt>> {
        self.expect(&TokenKind::LBrace, "'{'")?;
        // Statements in a block are a fresh context: construction literals
        // are recognized again and arm line-strictness does not leak in.
        let saved = self.swap_modes(false, false, false);
        self.block_depth += 1;
        let body = self.parse_block(&[TokenKind::RBrace]);
        self.block_depth -= 1;
        self.restore_modes(saved);
        let body = body?;
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(body)
    }

    fn parse_statement(&mut self) -> PResult<Stmt> {
        let line = self.peek().line;
        match self.peek().kind.clone() {
            TokenKind::FunctionKw if self.is_named_function_start() => {
                self.advance();
                let name = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    other => return Err(self.error(format!("expected function name after 'function', found {}", describe(&other)))),
                };
                // Note: advance() already moved past; error line uses following token, acceptable.
                let params = self.parse_params()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::FnDef { name, params, body } })
            }
            TokenKind::EnumKw => self.parse_enum_decl(line),
            TokenKind::If => {
                self.advance();
                let cond = self.parse_header_expr()?;
                let then_body = self.parse_braced_block()?;
                let mut else_body = Vec::new();
                if self.eat(&TokenKind::Else) {
                    // `else if` chains share the final `}` (C/JS-style), unlike a nested block.
                    if self.check(&TokenKind::If) {
                        else_body = vec![self.parse_statement()?];
                        return Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } });
                    }
                    else_body = self.parse_braced_block()?;
                }
                Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } })
            }
            TokenKind::While => {
                self.advance();
                let cond = self.parse_header_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::While { cond, body } })
            }
            TokenKind::For => {
                self.advance();
                let pat_line = self.peek().line;
                let pattern = if self.check(&TokenKind::LBracket) {
                    // Parse just the list literal: a full expression would swallow the loop's `in` as membership.
                    let parsed = self.parse_primary()?;
                    if !Self::valid_pattern(&parsed) {
                        return Err(ParseError { msg: "invalid loop pattern (expected a name or [names])".to_string(), line: pat_line, col: 1, is_eof: false });
                    }
                    Box::new(parsed)
                } else {
                    match self.advance().kind {
                        TokenKind::Ident(name) => Box::new(Expr { line: pat_line, kind: ExprKind::Var(name) }),
                        other => return Err(self.error(format!("expected loop variable after 'for', found {}", describe(&other)))),
                    }
                };
                self.expect(&TokenKind::In, "'in'")?;
                let iter = self.parse_header_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::For { pattern, iter, body } })
            }
            TokenKind::Return => {
                self.advance();
                // A value only counts if it starts on the same line (statements need no terminator).
                let value = if self.peek().line == line && self.can_start_expr() { Some(self.parse_expr()?) } else { None };
                Ok(Stmt { line, kind: StmtKind::Return(value) })
            }
            TokenKind::Break => { self.advance(); Ok(Stmt { line, kind: StmtKind::Break }) }
            TokenKind::Continue => { self.advance(); Ok(Stmt { line, kind: StmtKind::Continue }) }
            _ => {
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
                    self.advance();
                    match &expr.kind {
                        ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) => {}
                        ExprKind::List(_) if op == AssignOp::Set && Self::valid_pattern(&expr) => {}
                        _ => return Err(ParseError { msg: "invalid assignment target".to_string(), line: assign_line, col: 1, is_eof: false }),
                    }
                    let value = self.parse_expr()?;
                    Ok(Stmt { line, kind: StmtKind::Assign { target: Box::new(expr), op, value } })
                } else {
                    Ok(Stmt { line, kind: StmtKind::Expr(expr) })
                }
            }
        }
    }

    /// enum Name { Variant, Variant { fields }, ... } — top level only.
    fn parse_enum_decl(&mut self, line: usize) -> PResult<Stmt> {
        if self.block_depth > 0 {
            return Err(self.error("enum declarations are only allowed at the top level"));
        }
        self.advance(); // 'enum'
        let name = match self.advance().kind {
            TokenKind::Ident(name) => name,
            other => return Err(self.error(format!("expected enum name after 'enum', found {}", describe(&other)))),
        };
        self.expect(&TokenKind::LBrace, "'{'")?;
        if self.check(&TokenKind::RBrace) {
            return Err(self.error("enum declaration must declare at least one variant"));
        }
        let mut variants: Vec<EnumVariantDecl> = Vec::new();
        loop {
            let vname = match self.advance().kind {
                TokenKind::Ident(name) => name,
                other => return Err(self.error(format!("expected variant name, found {}", describe(&other)))),
            };
            if variants.iter().any(|v| v.name == vname) {
                return Err(self.error(format!("duplicate variant '{}' in enum {}", vname, name)));
            }
            let mut fields: Vec<String> = Vec::new();
            if self.eat(&TokenKind::LBrace) {
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        let field = match self.advance().kind {
                            TokenKind::Ident(f) => f,
                            other => return Err(self.error(format!("expected field name, found {}", describe(&other)))),
                        };
                        if fields.contains(&field) {
                            return Err(self.error(format!("duplicate field '{}' in variant {}.{}", field, name, vname)));
                        }
                        fields.push(field);
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
            }
            variants.push(EnumVariantDecl { name: vname, fields });
            if !self.eat(&TokenKind::Comma) { break; }
            if self.check(&TokenKind::RBrace) { break; }
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Stmt { line, kind: StmtKind::EnumDecl { name, variants } })
    }

    fn is_named_function_start(&self) -> bool {
        matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
    }

    fn parse_params(&mut self) -> PResult<Vec<String>> {
        self.expect(&TokenKind::LParen, "'('")?;
        let mut params = Vec::new();
        if !self.check(&TokenKind::RParen) {
            loop {
                match self.advance().kind {
                    TokenKind::Ident(name) => params.push(name),
                    other => return Err(self.error(format!("expected parameter name, found {}", describe(&other)))),
                }
                if !self.eat(&TokenKind::Comma) { break; }
                if self.check(&TokenKind::RParen) { break; }
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        Ok(params)
    }

    fn is_arrow_ahead(&self) -> bool {
        if !self.check(&TokenKind::LParen) { return false; }
        let mut depth = 0i32;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match self.tokens[i].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Arrow));
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// After `=>`: the body is a single expression, desugared to `return expr`.
    fn parse_arrow_function(&mut self, line: usize, params: Vec<String>) -> PResult<Expr> {
        let body_expr = self.parse_delimited_expr()?;
        let body = vec![Stmt { line, kind: StmtKind::Return(Some(body_expr)) }];
        Ok(Expr { line, kind: ExprKind::Function { name: None, params, body } })
    }

    /// Function expression: `function [name](params) { body }` (name optional).
    fn parse_function_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'function'
        let name = match self.peek().kind.clone() {
            TokenKind::Ident(name) => { self.advance(); Some(name) }
            _ => None,
        };
        let params = self.parse_params()?;
        let body = self.parse_braced_block()?;
        Ok(Expr { line, kind: ExprKind::Function { name, params, body } })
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
            TokenKind::Eof | TokenKind::RBrace | TokenKind::Else | TokenKind::Semi => false,
            // `if` is allowed here: `return if cond { a } else { b }` is an if-expression.
            TokenKind::FunctionKw | TokenKind::While | TokenKind::For | TokenKind::Return | TokenKind::Break | TokenKind::Continue => false,
            _ => true,
        }
    }

    pub fn parse_expr(&mut self) -> PResult<Expr> { self.parse_or() }

    fn binary(&mut self, ops: &[(TokenKind, BinaryOp)], next: fn(&mut Self) -> PResult<Expr>) -> PResult<Expr> {
        let mut left = next(self)?;
        loop {
            let mut matched = None;
            for (tok, op) in ops {
                if self.check(tok) { matched = Some(*op); break; }
            }
            let Some(op) = matched else { return Ok(left) };
            // In a match arm body/guard, an operator starting a new line
            // does not continue the expression (the next arm begins).
            if self.at_line_boundary() { return Ok(left); }
            let line = self.peek().line;
            self.advance();
            let right = next(self)?;
            left = Expr { line, kind: ExprKind::Binary(op, Box::new(left), Box::new(right)) };
        }
    }

    fn parse_or(&mut self) -> PResult<Expr> { self.binary(&[(TokenKind::OrKw, BinaryOp::Or)], Self::parse_and) }
    fn parse_and(&mut self) -> PResult<Expr> { self.binary(&[(TokenKind::AndKw, BinaryOp::And)], Self::parse_not) }
    // `not` binds looser than comparisons (Python-style): `not a == b` means `not (a == b)`.
    fn parse_not(&mut self) -> PResult<Expr> {
        if self.check(&TokenKind::NotKw) {
            let line = self.advance().line;
            let operand = self.parse_not()?;
            return Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Not, Box::new(operand)) });
        }
        self.parse_equality()
    }
    fn parse_equality(&mut self) -> PResult<Expr> {
        self.binary(&[(TokenKind::EqEq, BinaryOp::Eq), (TokenKind::NotEq, BinaryOp::NotEq)], Self::parse_comparison)
    }
    fn parse_comparison(&mut self) -> PResult<Expr> {
        self.binary(&[
            (TokenKind::Lt, BinaryOp::Lt), (TokenKind::LtEq, BinaryOp::LtEq),
            (TokenKind::Gt, BinaryOp::Gt), (TokenKind::GtEq, BinaryOp::GtEq), (TokenKind::In, BinaryOp::In),
        ], Self::parse_term)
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
                let line = self.advance().line;
                let operand = self.parse_unary()?;
                Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Neg, Box::new(operand)) })
            }

            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> PResult<Expr> {
        let left = self.parse_postfix()?;
        if self.check(&TokenKind::StarStar) && !self.at_line_boundary() {
            let line = self.advance().line;
            // Right-associative; parse_unary on the right allows `2 ** -1`.
            let right = self.parse_unary()?;
            return Ok(Expr { line, kind: ExprKind::Binary(BinaryOp::Pow, Box::new(left), Box::new(right)) });
        }
        Ok(left)
    }

    fn parse_postfix(&mut self) -> PResult<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            let line = self.peek().line;
            // A call/index opener on a new line does not continue the
            // expression in line-strict contexts; a `.name` fluent chain
            // on a new line still does.
            if self.at_line_boundary()
                && matches!(self.peek().kind, TokenKind::LParen | TokenKind::LBracket)
            {
                return Ok(expr);
            }
            match self.peek().kind.clone() {
                TokenKind::LParen => {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            args.push(self.parse_delimited_expr()?);
                            if !self.eat(&TokenKind::Comma) { break; }
                            if self.check(&TokenKind::RParen) { break; }
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    expr = Expr { line, kind: ExprKind::Call(Box::new(expr), args) };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let start = if self.check(&TokenKind::Colon) { None } else { Some(Box::new(self.parse_delimited_expr()?)) };
                    if self.eat(&TokenKind::Colon) {
                        let stop = if self.check(&TokenKind::Colon) || self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_delimited_expr()?)) };
                        let step = if self.eat(&TokenKind::Colon) {
                            if self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_delimited_expr()?)) }
                        } else { None };
                        self.expect(&TokenKind::RBracket, "']'")?;
                        expr = Expr { line, kind: ExprKind::Slice { object: Box::new(expr), start, stop, step } };
                    } else {
                        self.expect(&TokenKind::RBracket, "']'")?;
                        let index = start.expect("index checked above");
                        expr = Expr { line, kind: ExprKind::Index(Box::new(expr), index) };
                    }
                }
                TokenKind::Dot => {
                    self.advance();
                    match self.advance().kind {
                        TokenKind::Ident(name) => { expr = Expr { line, kind: ExprKind::Get(Box::new(expr), name) }; }
                        other => return Err(self.error(format!("expected name after '.', found {}", describe(&other)))),
                    }
                }
                _ => return Ok(expr),
            }
        }
    }

    /// if-expression: `if cond { expr } else if cond { expr } else { expr }`
    /// (the `else` part is optional and yields `none` when absent).
    fn parse_if_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'if'
        // The condition is a block-header expression; branch expressions
        // sit inside braces, where construction literals are recognized.
        let cond = self.parse_header_expr()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let then_expr = self.parse_delimited_expr()?;
        self.expect(&TokenKind::RBrace, "'}'")?;
        let else_expr = if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                self.parse_if_expr(self.peek().line)?
            } else {
                self.expect(&TokenKind::LBrace, "'{'")?;
                let expr = self.parse_delimited_expr()?;
                self.expect(&TokenKind::RBrace, "'}'")?;
                expr
            }
        } else {
            Expr { line, kind: ExprKind::NoneLit }
        };
        Ok(Expr { line, kind: ExprKind::IfExpr { cond: Box::new(cond), then_expr: Box::new(then_expr), else_expr: Box::new(else_expr) } })
    }

    /// Whether a construction literal starts at the current identifier:
    /// a dotted name path immediately followed by a brace.
    fn construct_ahead(&self) -> bool {
        self.construct_brace_index().is_some()
    }

    /// Token index of the `{` ending a dotted-name construction head at
    /// the current identifier, if one is present.
    fn construct_brace_index(&self) -> Option<usize> {
        if !matches!(self.peek().kind, TokenKind::Ident(_)) { return None; }
        let mut i = self.pos + 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot))
            && matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
        {
            i += 2;
        }
        if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LBrace)) { Some(i) } else { None }
    }

    /// Whether the construct brace contents look like fields (`{}` or
    /// `name: ...`). Inside a header expression this distinguishes a
    /// construction literal after an operator from the block brace
    /// following a bare/trailing name (`if a == b { ... }`).
    fn construct_fields_ahead(&self) -> bool {
        let Some(i) = self.construct_brace_index() else { return false };
        match self.tokens.get(i + 1).map(|t| &t.kind) {
            Some(TokenKind::RBrace) => true,
            Some(TokenKind::Ident(_)) => matches!(self.tokens.get(i + 2).map(|t| &t.kind), Some(TokenKind::Colon)),
            _ => false,
        }
    }

    /// Construction literal with its dotted head, in source order fields.
    fn parse_construct_literal(&mut self, line: usize) -> PResult<Expr> {
        let mut head: Vec<String> = Vec::new();
        loop {
            match self.advance().kind {
                TokenKind::Ident(name) => head.push(name),
                other => return Err(self.error(format!("expected name in construction head, found {}", describe(&other)))),
            }
            if !self.eat(&TokenKind::Dot) { break; }
        }
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut fields: Vec<(String, Expr)> = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                let fname = match self.advance().kind {
                    TokenKind::Ident(name) => name,
                    other => return Err(self.error(format!("expected field name, found {}", describe(&other)))),
                };
                self.expect(&TokenKind::Colon, "':'")?;
                let value = self.parse_delimited_expr()?;
                fields.push((fname, value));
                if !self.eat(&TokenKind::Comma) { break; }
                if self.check(&TokenKind::RBrace) { break; }
            }
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Expr { line, kind: ExprKind::Construct { head, fields } })
    }

    /// match scrutinee { pattern [if guard] => body, ... } (spec 6.6).
    fn parse_match_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'match'
        // The scrutinee is a block-header expression: a construction
        // literal at its start must be parenthesized.
        let scrutinee = self.parse_header_expr()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        self.skip_semis();
        if self.check(&TokenKind::RBrace) {
            return Err(self.error("match requires at least one arm"));
        }
        let mut arms: Vec<MatchArm> = Vec::new();
        loop {
            self.skip_semis();
            if self.check(&TokenKind::RBrace) { break; }
            let mut bindings: Vec<String> = Vec::new();
            let pattern = self.parse_pattern(&mut bindings)?;
            let guard = if self.eat(&TokenKind::If) {
                let saved = self.swap_modes(false, false, true);
                self.guard_no_lambda = true;
                let guard = self.parse_expr();
                self.restore_modes(saved);
                Some(guard?)
            } else { None };
            self.expect(&TokenKind::Arrow, "'=>'")?;
            // A brace immediately after the arrow opens a block arm body,
            // not a map literal; parenthesize a map arm body.
            let body = if self.check(&TokenKind::LBrace) {
                MatchBody::Block(self.parse_braced_block()?)
            } else {
                let saved = self.swap_modes(false, false, true);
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

    fn register_pattern_binding(&self, bindings: &mut Vec<String>, name: &str) -> PResult<()> {
        if bindings.iter().any(|b| b == name) {
            return Err(self.error(format!("duplicate binding '{}' in pattern", name)));
        }
        bindings.push(name.to_string());
        Ok(())
    }

    fn parse_pattern(&mut self, bindings: &mut Vec<String>) -> PResult<Pattern> {
        let tok = self.peek().clone();
        match tok.kind.clone() {
            TokenKind::Ident(first) => {
                self.advance();
                // Collect any dotted continuation (variant pattern heads).
                let mut segs: Vec<String> = vec![first];
                while self.check(&TokenKind::Dot)
                    && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
                {
                    self.advance(); // '.'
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
                    if self.eat(&TokenKind::LBrace) {
                        if !self.check(&TokenKind::RBrace) {
                            loop {
                                let fname = match self.advance().kind {
                                    TokenKind::Ident(f) => f,
                                    other => return Err(self.error(format!("expected field name in pattern, found {}", describe(&other)))),
                                };
                                if fields.iter().any(|(n, _)| *n == fname) {
                                    return Err(self.error(format!("duplicate field '{}' in pattern", fname)));
                                }
                                let sub = if self.eat(&TokenKind::Colon) {
                                    self.parse_pattern(bindings)?
                                } else {
                                    self.register_pattern_binding(bindings, &fname)?;
                                    Pattern::Binding(fname.clone())
                                };
                                fields.push((fname, sub));
                                if !self.eat(&TokenKind::Comma) { break; }
                                if self.check(&TokenKind::RBrace) { break; }
                            }
                        }
                        self.expect(&TokenKind::RBrace, "'}'")?;
                    }
                    return Ok(Pattern::Variant { head: segs, variant, fields });
                }
                self.register_pattern_binding(bindings, &segs[0])?;
                Ok(Pattern::Binding(segs[0].clone()))
            }
            TokenKind::TrueLit => { self.advance(); Ok(Pattern::BoolLit(true)) }
            TokenKind::FalseLit => { self.advance(); Ok(Pattern::BoolLit(false)) }
            TokenKind::NoneLit => { self.advance(); Ok(Pattern::NoneLit) }
            TokenKind::Number(n) => { self.advance(); Ok(Pattern::NumberLit(n)) }
            TokenKind::Minus => {
                self.advance();
                match self.advance().kind {
                    TokenKind::Number(n) => Ok(Pattern::NumberLit(-n)),
                    other => Err(self.error(format!("expected number after '-' in pattern, found {}", describe(&other)))),
                }
            }
            TokenKind::Str(s) => { self.advance(); Ok(Pattern::StrLit(s)) }
            other => Err(ParseError {
                msg: format!("expected pattern, found {}", describe(&other)),
                line: tok.line, col: tok.col, is_eof: matches!(other, TokenKind::Eof),
            }),
        }
    }
    fn parse_primary(&mut self) -> PResult<Expr> {
        let tok = self.peek().clone();
        let line = tok.line;
        // Only the first primary of a header expression is at its start.
        let at_header_start = self.header_start;
        self.header_start = false;
        match tok.kind {
            TokenKind::Number(n) => { self.advance(); Ok(Expr { line, kind: ExprKind::NumberLit(n) }) }
            TokenKind::Str(s) => { self.advance(); Ok(Expr { line, kind: ExprKind::StrLit(s) }) }
            TokenKind::TrueLit => { self.advance(); Ok(Expr { line, kind: ExprKind::BoolLit(true) }) }
            TokenKind::FalseLit => { self.advance(); Ok(Expr { line, kind: ExprKind::BoolLit(false) }) }
            TokenKind::NoneLit => { self.advance(); Ok(Expr { line, kind: ExprKind::NoneLit }) }
            TokenKind::FunctionKw => self.parse_function_expr(line),
            TokenKind::Ident(name) => {
                if !self.guard_no_lambda && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Arrow)) {
                    self.advance(); // parameter name
                    self.advance(); // =>
                    self.parse_arrow_function(line, vec![name])
                } else if !at_header_start && self.construct_ahead() && (!self.in_header || self.construct_fields_ahead()) {
                    self.parse_construct_literal(line)
                } else {
                    self.advance();
                    Ok(Expr { line, kind: ExprKind::Var(name) })
                }
            }
            TokenKind::MatchKw => self.parse_match_expr(line),
            TokenKind::LParen => {
                // In a guard, a parenthesized expression followed by the
                // arm's arrow is not a lambda parameter list (D1).
                if !self.guard_no_lambda && self.is_arrow_ahead() {
                    let params = self.parse_params()?;
                    self.expect(&TokenKind::Arrow, "'=>'")?;
                    self.parse_arrow_function(line, params)
                } else {
                    self.advance();
                    let inner = self.parse_delimited_expr()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    Ok(inner)
                }
            }
            TokenKind::LBracket => {
                self.advance();
                let mut items = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_delimited_expr()?);
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBracket) { break; }
                    }
                }
                self.expect(&TokenKind::RBracket, "']'")?;
                Ok(Expr { line, kind: ExprKind::List(items) })
            }
            TokenKind::LBrace => {
                // A map literal at the very start of a block-header
                // expression opens the block instead; parenthesize it.
                if at_header_start {
                    return Err(self.error("expected expression, found '{'"));
                }
                self.advance();
                let mut pairs = Vec::new();
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        let key = self.parse_delimited_expr()?;
                        self.expect(&TokenKind::Colon, "':'")?;
                        let value = self.parse_delimited_expr()?;
                        pairs.push((key, value));
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                Ok(Expr { line, kind: ExprKind::Map(pairs) })
            }
            TokenKind::If => self.parse_if_expr(line),
            other => Err(ParseError {
                msg: format!("expected expression, found {}", describe(&other)),
                line, col: tok.col, is_eof: matches!(other, TokenKind::Eof),
            }),
        }
    }
}