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
    // Depth of contexts where real newlines are ignored whitespace:
    // inside parens, brackets, and expression brace map literals (SPEC 3.1).
    // Entering a statement block resets this to 0 (saved/restored), because
    // newlines inside block bodies separate statements normally.
    suppress_newlines: usize,
}

pub fn parse(tokens: Vec<Token>) -> PResult<Vec<Stmt>> {
    let mut parser = Parser { tokens, pos: 0, suppress_newlines: 0 };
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
        if self.suppress_newlines > 0 { self.skip_newlines(); }
        if self.check(kind) { self.advance(); true } else { false }
    }
    fn at_newline(&self) -> bool { matches!(self.peek().kind, TokenKind::Newline) }
    fn skip_newlines(&mut self) { while self.check(&TokenKind::Newline) { self.advance(); } }
    fn skip_ignored_newlines(&mut self) {
        if self.suppress_newlines > 0 { self.skip_newlines(); }
    }
    /// True if the next non-newline token has the given discriminant.
    fn lookahead(&self, kind: &TokenKind) -> bool {
        let mut i = self.pos;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(k) if discriminant(k) == discriminant(kind))
    }
    /// Consume an 'else' that may begin a new line after a closing brace.
    /// Newlines are only consumed when 'else' really follows.
    fn eat_else(&mut self) -> bool {
        if !self.lookahead(&TokenKind::Else) { return false; }
        self.skip_newlines();
        self.advance();
        true
    }
    fn error(&self, msg: impl Into<String>) -> ParseError {
        let tok = self.peek();
        ParseError { msg: msg.into(), line: tok.line, col: tok.col, is_eof: matches!(tok.kind, TokenKind::Eof) }
    }
    fn expect(&mut self, kind: &TokenKind, what: &str) -> PResult<Token> {
        if self.suppress_newlines > 0 { self.skip_newlines(); }
        if self.check(kind) { Ok(self.advance()) }
        else { Err(self.error(format!("expected {}, found {}", what, describe(&self.peek().kind)))) }
    }
    /// Semicolons and newlines separate statements and are skipped between them.
    fn skip_semis(&mut self) {
        while self.check(&TokenKind::Semi) || self.check(&TokenKind::Newline) { self.advance(); }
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
        // The opening brace may be on the line after the header.
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        // Block bodies are statement contexts: newlines separate statements
        // normally, even when this block sits inside an outer paren group.
        let saved = std::mem::replace(&mut self.suppress_newlines, 0);
        let body = self.parse_block(&[TokenKind::RBrace])?;
        let result = self.expect(&TokenKind::RBrace, "'}'");
        self.suppress_newlines = saved;
        result?;
        Ok(body)
    }

    fn parse_statement(&mut self) -> PResult<Stmt> {
        let line = self.peek().line;
        match self.peek().kind.clone() {
            TokenKind::FunctionKw if self.is_named_function_start() => {
                self.advance();
                self.skip_newlines();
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
                self.skip_newlines();
                let cond = self.parse_expr()?;
                let then_body = self.parse_braced_block()?;
                let mut else_body = Vec::new();
                if self.eat_else() {
                    self.skip_newlines();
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
                self.skip_newlines();
                let cond = self.parse_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::While { cond, body } })
            }
            TokenKind::For => {
                self.advance();
                self.skip_newlines();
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
                self.skip_newlines();
                self.expect(&TokenKind::In, "'in'")?;
                self.skip_newlines();
                let iter = self.parse_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt { line, kind: StmtKind::For { pattern, iter, body } })
            }
            TokenKind::Return => {
                self.advance();
                // A value only counts when no real newline intervenes (same logical
                // line; newlines inside block comments emitted no token) and the
                // next token can start an expression.
                let value = if !self.at_newline() && self.can_start_expr() { Some(self.parse_expr()?) } else { None };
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
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    Ok(Stmt { line, kind: StmtKind::Assign { target: Box::new(expr), op, value } })
                } else {
                    Ok(Stmt { line, kind: StmtKind::Expr(expr) })
                }
            }
        }
    }

    fn is_named_function_start(&self) -> bool {
        let mut i = self.pos + 1;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) { i += 1; }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_)))
    }

    fn parse_params(&mut self) -> PResult<Vec<String>> {
        self.skip_newlines();
        self.expect(&TokenKind::LParen, "'('")?;
        self.suppress_newlines += 1;
        self.skip_newlines();
        let mut params = Vec::new();
        if !self.check(&TokenKind::RParen) {
            loop {
                self.skip_newlines();
                match self.advance().kind {
                    TokenKind::Ident(name) => params.push(name),
                    other => return Err(self.error(format!("expected parameter name, found {}", describe(&other)))),
                }
                if !self.eat(&TokenKind::Comma) { break; }
                self.skip_newlines();
                if self.check(&TokenKind::RParen) { break; }
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        self.suppress_newlines -= 1;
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
        self.skip_newlines();
        let body_expr = self.parse_expr()?;
        let body = vec![Stmt { line, kind: StmtKind::Return(Some(body_expr)) }];
        Ok(Expr { line, kind: ExprKind::Function { name: None, params, body } })
    }

    /// Function expression: `function [name](params) { body }` (name optional).
    fn parse_function_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'function'
        self.skip_newlines();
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
            TokenKind::Eof | TokenKind::RBrace | TokenKind::Else | TokenKind::Semi | TokenKind::Newline => false,
            // `if` and `function` are allowed here: `return if cond { a } else { b }`
            // is an if-expression and `return function() { ... }` a function value.
            TokenKind::While | TokenKind::For | TokenKind::Return | TokenKind::Break | TokenKind::Continue => false,
            _ => true,
        }
    }

    pub fn parse_expr(&mut self) -> PResult<Expr> {
        self.skip_ignored_newlines();
        self.parse_or()
    }

    fn binary(&mut self, ops: &[(TokenKind, BinaryOp)], next: fn(&mut Self) -> PResult<Expr>) -> PResult<Expr> {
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
            let line = self.peek().line;
            self.advance();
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
            let line = self.advance().line;
            self.skip_newlines();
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
                self.skip_newlines();
                let operand = self.parse_unary()?;
                Ok(Expr { line, kind: ExprKind::Unary(UnaryOp::Neg, Box::new(operand)) })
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
        if self.check(&TokenKind::StarStar) {
            let line = self.advance().line;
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
            match self.peek().kind.clone() {
                TokenKind::LParen => {
                    self.advance();
                    self.suppress_newlines += 1;
                    self.skip_newlines();
                    let mut args = Vec::new();
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&TokenKind::Comma) { break; }
                            self.skip_newlines();
                            if self.check(&TokenKind::RParen) { break; }
                        }
                    }
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.suppress_newlines -= 1;
                    expr = Expr { line, kind: ExprKind::Call(Box::new(expr), args) };
                }
                TokenKind::LBracket => {
                    self.advance();
                    self.suppress_newlines += 1;
                    self.skip_newlines();
                    let start = if self.check(&TokenKind::Colon) { None } else { Some(Box::new(self.parse_expr()?)) };
                    if self.eat(&TokenKind::Colon) {
                        self.skip_newlines();
                        let stop = if self.check(&TokenKind::Colon) || self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) };
                        let step = if self.eat(&TokenKind::Colon) {
                            self.skip_newlines();
                            if self.check(&TokenKind::RBracket) { None } else { Some(Box::new(self.parse_expr()?)) }
                        } else { None };
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.suppress_newlines -= 1;
                        expr = Expr { line, kind: ExprKind::Slice { object: Box::new(expr), start, stop, step } };
                    } else {
                        self.expect(&TokenKind::RBracket, "']'")?;
                        self.suppress_newlines -= 1;
                        let index = start.expect("index checked above");
                        expr = Expr { line, kind: ExprKind::Index(Box::new(expr), index) };
                    }
                }
                TokenKind::Dot => {
                    self.advance();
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

    /// if-expression: `if cond { expr } else if cond { expr } else { expr }`
    /// (the `else` part is optional and yields `none` when absent).
    fn parse_if_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'if'
        self.skip_newlines();
        let cond = self.parse_expr()?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "'{'")?;
        // A branch holds exactly one expression: treat its braces like a
        // block body for line sensitivity (restore any outer suppression).
        let saved = std::mem::replace(&mut self.suppress_newlines, 0);
        self.skip_newlines();
        let then_expr = self.parse_expr()?;
        self.skip_newlines();
        let then_end = self.expect(&TokenKind::RBrace, "'}'");
        self.suppress_newlines = saved;
        then_end?;
        let else_expr = if self.eat_else() {
            self.skip_newlines();
            if self.check(&TokenKind::If) {
                self.parse_if_expr(self.peek().line)?
            } else {
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "'{'")?;
                let saved = std::mem::replace(&mut self.suppress_newlines, 0);
                self.skip_newlines();
                let expr = self.parse_expr()?;
                self.skip_newlines();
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
                    self.suppress_newlines += 1;
                    let inner = self.parse_expr()?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    self.suppress_newlines -= 1;
                    Ok(inner)
                }
            }
            TokenKind::LBracket => {
                self.advance();
                self.suppress_newlines += 1;
                self.skip_newlines();
                let mut items = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        items.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) { break; }
                        self.skip_newlines();
                        if self.check(&TokenKind::RBracket) { break; }
                    }
                }
                self.expect(&TokenKind::RBracket, "']'")?;
                self.suppress_newlines -= 1;
                Ok(Expr { line, kind: ExprKind::List(items) })
            }
            TokenKind::LBrace => {
                self.advance();
                self.suppress_newlines += 1;
                self.skip_newlines();
                let mut pairs = Vec::new();
                if !self.check(&TokenKind::RBrace) {
                    loop {
                        let key = self.parse_expr()?;
                        self.expect(&TokenKind::Colon, "':'")?;
                        self.skip_newlines();
                        let value = self.parse_expr()?;
                        pairs.push((key, value));
                        if !self.eat(&TokenKind::Comma) { break; }
                        self.skip_newlines();
                        if self.check(&TokenKind::RBrace) { break; }
                    }
                }
                self.expect(&TokenKind::RBrace, "'}'")?;
                self.suppress_newlines -= 1;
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
#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(source: &str) -> Vec<Stmt> {
        let tokens = crate::lexer::lex(source).expect("lex");
        parse(tokens).expect("parse")
    }

    fn parse_err(source: &str) -> ParseError {
        let tokens = crate::lexer::lex(source).expect("lex");
        parse(tokens).unwrap_err()
    }

    fn assign_parts(stmt: &Stmt) -> (AssignOp, &Expr, &Expr) {
        match &stmt.kind {
            StmtKind::Assign { target, op, value } => (*op, target, value),
            other => panic!("expected assignment, got {:?}", std::mem::discriminant(other)),
        }
    }

    fn expr_stmt(stmt: &Stmt) -> &Expr {
        match &stmt.kind {
            StmtKind::Expr(expr) => expr,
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
        assert!(matches!(assign_parts(&stmts[0]).2.kind, ExprKind::NumberLit(n) if n == 5.0));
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
            StmtKind::FnDef { params, .. } => assert_eq!(params, &vec!["a".to_string(), "b".to_string()]),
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
        assert!(matches!(expr_stmt(&stmts[1]).kind, ExprKind::NumberLit(n) if n == 0.5));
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
        assert!(matches!(&assign_parts(&stmts[0]).2.kind, ExprKind::IfExpr { else_expr, .. } if matches!(else_expr.kind, ExprKind::NumberLit(n) if n == 2.0)));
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
        assert!(matches!(expr_stmt(&body[1]).kind, ExprKind::NumberLit(n) if n == 5.0));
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
        let body = match &args[0].kind {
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
            if matches!(then_expr.kind, ExprKind::NumberLit(n) if n == 10.0)
            && matches!(else_expr.kind, ExprKind::NumberLit(n) if n == 20.0)));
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
}