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
    allow_construct: bool,
}

pub fn parse(tokens: Vec<Token>) -> PResult<Vec<Stmt>> {
    let mut parser = Parser { tokens, pos: 0, allow_construct: true };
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
        self.expect(&TokenKind::LBrace, "'{'")?;
        // Statements inside a braced block are not a block-header expression.
        let saved = self.allow_construct;
        self.allow_construct = true;
        let body = self.parse_block(&[TokenKind::RBrace], false)?;
        self.allow_construct = saved;
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(body)
    }

    fn parse_statement(&mut self, top_level: bool) -> PResult<Stmt> {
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
            TokenKind::RecordKw => {
                if !top_level {
                    let tok = self.peek().clone();
                    return Err(ParseError { msg: "record declarations are only allowed at the top level".to_string(), line: tok.line, col: tok.col, is_eof: false });
                }
                self.parse_record_decl(line)
            }
            TokenKind::If => {
                self.advance();
                let cond = self.parse_block_header_expr()?;
                let then_body = self.parse_braced_block()?;
                let mut else_body = Vec::new();
                if self.eat(&TokenKind::Else) {
                    // `else if` chains share the final `}` (C/JS-style), unlike a nested block.
                    if self.check(&TokenKind::If) {
                        else_body = vec![self.parse_statement(false)?];
                        return Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } });
                    }
                    else_body = self.parse_braced_block()?;
                }
                Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } })
            }
            TokenKind::While => {
                self.advance();
                let cond = self.parse_block_header_expr()?;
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
                let iter = self.parse_block_header_expr()?;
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
                    match &Self::unwrap_paren(&expr).kind {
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


    fn unwrap_paren(expr: &Expr) -> &Expr {
        match &expr.kind {
            ExprKind::Paren(inner) => Self::unwrap_paren(inner),
            _ => expr,
        }
    }

    /// Parse a block-header expression (if/while condition, for iterable,
    /// if-expression condition): construction literals are not recognized
    /// directly in the header, so a '{' after an identifier or dotted name
    /// opens the block. Parenthesized or otherwise delimited literals
    /// (in parens, calls, brackets or maps) are still recognized.
    fn parse_block_header_expr(&mut self) -> PResult<Expr> {
        let saved = self.allow_construct;
        self.allow_construct = false;
        let result = self.parse_expr();
        self.allow_construct = saved;
        result
    }

    fn parse_record_decl(&mut self, line: usize) -> PResult<Stmt> {
        self.advance(); // 'record'
        let name = match self.peek().kind.clone() {
            TokenKind::Ident(name) => { self.advance(); name }
            other => return Err(self.error(format!("expected record name after 'record', found {}", describe(&other)))),
        };
        self.expect(&TokenKind::LBrace, "'{'")?;
        let mut fields: Vec<String> = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                let field_tok = self.peek().clone();
                let field = match field_tok.kind.clone() {
                    TokenKind::Ident(name) => { self.advance(); name }
                    other => return Err(self.error(format!("expected field name in record {}, found {}", name, describe(&other)))),
                };
                if fields.contains(&field) {
                    return Err(ParseError { msg: format!("duplicate field '{}' in record {}", field, name), line: field_tok.line, col: field_tok.col, is_eof: false });
                }
                fields.push(field);
                if !self.eat(&TokenKind::Comma) { break; }
                if self.check(&TokenKind::RBrace) { break; }
            }
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(Stmt { line, kind: StmtKind::RecordDecl { name, fields } })
    }

    fn is_construct_ahead(&self) -> bool {
        let mut i = self.pos + 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot))
            && matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
        {
            i += 2;
        }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LBrace))
    }

    fn parse_construct(&mut self, line: usize, first_name: String) -> PResult<Expr> {
        self.advance(); // head identifier
        let mut head = Expr { line, kind: ExprKind::Var(first_name) };
        while self.check(&TokenKind::Dot) {
            let dot_line = self.advance().line;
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
        let mut fields: Vec<(String, Expr)> = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                let field = match self.peek().kind.clone() {
                    TokenKind::Ident(name) => { self.advance(); name }
                    other => return Err(self.error(format!("expected field name in record literal, found {}", describe(&other)))),
                };
                self.expect(&TokenKind::Colon, "':'")?;
                let value = self.parse_expr()?;
                fields.push((field, value));
                if !self.eat(&TokenKind::Comma) { break; }
                if self.check(&TokenKind::RBrace) { break; }
            }
        }
        self.expect(&TokenKind::RBrace, "'}'")?;
        self.allow_construct = saved_construct;
        Ok(Expr { line, kind: ExprKind::Construct { head: Box::new(head), fields } })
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
        let saved = self.allow_construct;
        self.allow_construct = true;
        let body_expr = self.parse_expr()?;
        self.allow_construct = saved;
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
            ExprKind::Paren(inner) => Self::valid_pattern(inner),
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
        if self.check(&TokenKind::StarStar) {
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
            match self.peek().kind.clone() {
                TokenKind::LParen => {
                    self.advance();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    let mut args = Vec::new();
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&TokenKind::Comma) { break; }
                            if self.check(&TokenKind::RParen) { break; }
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.allow_construct = saved;
                    expr = Expr { line, kind: ExprKind::Call(Box::new(expr), args) };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    let start = if self.check(&TokenKind::Colon) { None } else { Some(Box::new(self.parse_expr()?)) };
                    if self.eat(&TokenKind::Colon) {
                        let stop = if self.check(&TokenKind::Colon) || self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) };
                        let step = if self.eat(&TokenKind::Colon) {
                            if self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) }
                        } else { None };
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.allow_construct = saved;
                        expr = Expr { line, kind: ExprKind::Slice { object: Box::new(expr), start, stop, step } };
                    } else {
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.allow_construct = saved;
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
        let cond = self.parse_block_header_expr()?;
        let saved = self.allow_construct;
        self.expect(&TokenKind::LBrace, "'{'")?;
        self.allow_construct = true;
        let then_expr = self.parse_expr()?;
        self.allow_construct = saved;
        self.expect(&TokenKind::RBrace, "'}'")?;
        let else_expr = if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                self.parse_if_expr(self.peek().line)?
            } else {
                self.expect(&TokenKind::LBrace, "'{'")?;
                self.allow_construct = true;
                let expr = self.parse_expr()?;
                self.allow_construct = saved;
                self.expect(&TokenKind::RBrace, "'}'")?;
                expr
            }
        } else {
            Expr { line, kind: ExprKind::NoneLit }
        };
        Ok(Expr { line, kind: ExprKind::IfExpr { cond: Box::new(cond), then_expr: Box::new(then_expr), else_expr: Box::new(else_expr) } })
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        // In a block-header expression allow_construct is false for the
        // whole header; delimited interiors (parens, calls, brackets,
        // maps, blocks) re-enable construction literals for their contents.
        let suppressed = !self.allow_construct;
        self.parse_primary_inner(suppressed)
    }

    fn parse_primary_inner(&mut self, suppressed: bool) -> PResult<Expr> {
        let tok = self.peek().clone();
        let line = tok.line;
        match tok.kind {
            TokenKind::Number(n) => { self.advance(); Ok(Expr { line, kind: ExprKind::NumberLit(n) }) }
            TokenKind::Str(s) => { self.advance(); Ok(Expr { line, kind: ExprKind::StrLit(s) }) }
            TokenKind::TrueLit => { self.advance(); Ok(Expr { line, kind: ExprKind::BoolLit(true) }) }
            TokenKind::FalseLit => { self.advance(); Ok(Expr { line, kind: ExprKind::BoolLit(false) }) }
            TokenKind::NoneLit => { self.advance(); Ok(Expr { line, kind: ExprKind::NoneLit }) }
            TokenKind::FunctionKw => self.parse_function_expr(line),
            TokenKind::Ident(name) => {
                if matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Arrow)) {
                    self.advance(); // parameter name
                    self.advance(); // =>
                    self.parse_arrow_function(line, vec![name])
                } else if !suppressed && self.is_construct_ahead() {
                    self.parse_construct(line, name)
                } else {
                    self.advance();
                    Ok(Expr { line, kind: ExprKind::Var(name) })
                }
            }
            TokenKind::LParen => {
                if self.is_arrow_ahead() {
                    let params = self.parse_params()?;
                    self.expect(&TokenKind::Arrow, "'=>'")?;
                    self.parse_arrow_function(line, params)
                } else {
                    self.advance();
                    let saved = self.allow_construct;
                    self.allow_construct = true;
                    let inner = self.parse_expr()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.allow_construct = saved;
                    Ok(Expr { line, kind: ExprKind::Paren(Box::new(inner)) })
                }
            }
            TokenKind::LBracket => {
                self.advance();
                let saved = self.allow_construct;
                self.allow_construct = true;
                let mut items = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBracket) { break; }
                    }
                }
                self.expect(&TokenKind::RBracket, "']'")?;
                self.allow_construct = saved;
                Ok(Expr { line, kind: ExprKind::List(items) })
            }
            TokenKind::LBrace => {
                self.advance();
                let saved = self.allow_construct;
                self.allow_construct = true;
                let mut pairs = Vec::new();
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        let key = self.parse_expr()?;
                        self.expect(&TokenKind::Colon, "':'")?;
                        let value = self.parse_expr()?;
                        pairs.push((key, value));
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                self.allow_construct = saved;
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