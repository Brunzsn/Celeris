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
}

pub fn parse(tokens: Vec<Token>) -> PResult<Vec<Stmt>> {
    let mut parser = Parser { tokens, pos: 0 };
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
        let body = self.parse_block(&[TokenKind::RBrace], false)?;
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
            TokenKind::If => {
                self.advance();
                let cond = self.parse_expr()?;
                let then_body = self.parse_braced_block()?;
                let mut else_body = Vec::new();
                if self.eat(&TokenKind::Else) {
                    // `else if` chains share the final `}` (C/JS-style), unlike a nested block.
                    if self.check(&TokenKind::If) {
                        else_body = vec![self.parse_statement(top_level)?];
                        return Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } });
                    }
                    else_body = self.parse_braced_block()?;
                }
                Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } })
            }
            TokenKind::While => {
                self.advance();
                let cond = self.parse_expr()?;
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
                let iter = self.parse_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::For { pattern, iter, body } })
            }
            TokenKind::ImportKw => {
                let tok = self.peek().clone();
                if !top_level {
                    return Err(ParseError { msg: "'import' is only allowed at the top level".to_string(), line: tok.line, col: tok.col, is_eof: false });
                }
                self.advance();
                let module = self.parse_dotted_name()?;
                let alias = if self.eat(&TokenKind::AsKw) { Some(self.parse_import_ident("alias")?) } else { None };
                if self.check(&TokenKind::Comma) {
                    let t = self.peek().clone();
                    return Err(ParseError { msg: "expected end of import declaration, found ','".to_string(), line: t.line, col: t.col, is_eof: false });
                }
                Ok(Stmt { line, kind: StmtKind::Import { module, alias } })
            }
            TokenKind::FromKw => {
                let tok = self.peek().clone();
                if !top_level {
                    return Err(ParseError { msg: "'from' is only allowed at the top level".to_string(), line: tok.line, col: tok.col, is_eof: false });
                }
                self.advance();
                let module = self.parse_dotted_name()?;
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

    fn parse_dotted_name(&mut self) -> PResult<Vec<String>> {
        let mut segments = vec![self.parse_import_ident("module name")?];
        while self.eat(&TokenKind::Dot) {
            segments.push(self.parse_import_ident("module name segment")?);
        }
        Ok(segments)
    }

    /// After a ',' in a from-import list, decide whether the next identifier
    /// is another import item or the start of the next statement. The parser
    /// is newline-insensitive (§14.4), so a trailing comma followed by a
    /// call/assignment/postfix statement must not swallow that statement.
    fn import_item_continues(&self) -> bool {
        if !matches!(self.peek().kind, TokenKind::Ident(_)) { return false; }
        match self.tokens.get(self.pos + 1).map(|t| &t.kind) {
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
        let tok = self.peek().clone();
        match tok.kind.clone() {
            TokenKind::Ident(name) => { self.advance(); Ok(name) }
            other => Err(ParseError { msg: format!("expected {}, found {}", what, describe(&other)), line: tok.line, col: tok.col, is_eof: matches!(other, TokenKind::Eof) }),
        }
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
        let body_expr = self.parse_expr()?;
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
            TokenKind::FunctionKw | TokenKind::While | TokenKind::For | TokenKind::Return | TokenKind::Break | TokenKind::Continue | TokenKind::ImportKw | TokenKind::FromKw | TokenKind::AsKw => false,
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
                    let mut args = Vec::new();
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&TokenKind::Comma) { break; }
                            if self.check(&TokenKind::RParen) { break; }
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    expr = Expr { line, kind: ExprKind::Call(Box::new(expr), args) };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let start = if self.check(&TokenKind::Colon) { None } else { Some(Box::new(self.parse_expr()?)) };
                    if self.eat(&TokenKind::Colon) {
                        let stop = if self.check(&TokenKind::Colon) || self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) };
                        let step = if self.eat(&TokenKind::Colon) {
                            if self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) }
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
        let cond = self.parse_expr()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let then_expr = self.parse_expr()?;
        self.expect(&TokenKind::RBrace, "'}'")?;
        let else_expr = if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                self.parse_if_expr(self.peek().line)?
            } else {
                self.expect(&TokenKind::LBrace, "'{'")?;
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::RBrace, "'}'")?;
                expr
            }
        } else {
            Expr { line, kind: ExprKind::NoneLit }
        };
        Ok(Expr { line, kind: ExprKind::IfExpr { cond: Box::new(cond), then_expr: Box::new(then_expr), else_expr: Box::new(else_expr) } })
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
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
                    let inner = self.parse_expr()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    Ok(inner)
                }
            }
            TokenKind::LBracket => {
                self.advance();
                let mut items = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) { break; }
                        if self.check(&TokenKind::RBracket) { break; }
                    }
                }
                self.expect(&TokenKind::RBracket, "']'")?;
                Ok(Expr { line, kind: ExprKind::List(items) })
            }
            TokenKind::LBrace => {
                self.advance();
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