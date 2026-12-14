use crate::ast::*;
use crate::lexer::{describe, FStrPart, Token, TokenKind};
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

    /// `if cond block (elif cond block)* (else if_stmt | else block)?`
    /// `elif` is `else if` sugar: an elif branch becomes a nested `if`
    /// statement in `else_body`, so mixed elif/else-if chains share one
    /// evaluation path (conditions run only while all previous were falsy).
    /// The current token must be `if` or `elif`.
    fn parse_if_statement(&mut self) -> PResult<Stmt> {
        let line = self.peek().line;
        self.advance(); // 'if' or 'elif'
        let cond = self.parse_header_expr()?;
        let then_body = self.parse_braced_block()?;
        let else_body = if self.check(&TokenKind::Elif) {
            vec![self.parse_if_statement()?]
        } else if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                vec![self.parse_statement()?]
            } else {
                self.parse_braced_block()?
            }
        } else {
            Vec::new()
        };
        Ok(Stmt { line, kind: StmtKind::If { cond, then_body, else_body } })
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
            TokenKind::If => self.parse_if_statement(),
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
            TokenKind::Try => {
                self.advance();
                let try_body = self.parse_braced_block()?;
                let mut catch_binding = None;
                let mut catch_body = None;
                let mut finally_body = None;
                if self.eat(&TokenKind::Catch) {
                    if let TokenKind::Ident(name) = self.peek().kind.clone() {
                        self.advance();
                        catch_binding = Some(name);
                    }
                    catch_body = Some(self.parse_braced_block()?);
                }
                if self.eat(&TokenKind::Finally) {
                    finally_body = Some(self.parse_braced_block()?);
                }
                if catch_body.is_none() && finally_body.is_none() {
                    return Err(self.error("expected 'catch' or 'finally' after try block"));
                }
                Ok(Stmt { line, kind: StmtKind::Try { try_body, catch_binding, catch_body, finally_body } })
            }
            TokenKind::Throw => {
                self.advance();
                let expr = self.parse_expr()?;
                Ok(Stmt { line, kind: StmtKind::Throw(expr) })
            }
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
            TokenKind::Eof | TokenKind::RBrace | TokenKind::Else | TokenKind::Elif | TokenKind::Semi => false,
            // `if` is allowed here: `return if cond { a } else { b }` is an if-expression.
            TokenKind::FunctionKw | TokenKind::While | TokenKind::For | TokenKind::Return | TokenKind::Break | TokenKind::Continue | TokenKind::Try | TokenKind::Catch | TokenKind::Finally | TokenKind::Throw => false,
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
        self.parse_comparison()
    }
    /// Comparisons, equality and membership share one precedence level and
    /// are non-associative (SPEC 3.3, 4.5, 5.3): after one such operator
    /// and its right operand, a second such operator without parentheses is
    /// a parse error (no chaining, e.g. 1 < 2 < 3 or x in ys in zs).
    fn parse_comparison(&mut self) -> PResult<Expr> {
        let left = self.parse_term()?;
        let Some(op) = self.comparison_op() else { return Ok(left) };
        let line = self.peek().line;
        self.advance();
        let right = self.parse_term()?;
        if self.comparison_op().is_some() {
            return Err(self.error(
                "comparison operators cannot be chained; use parentheses to group comparisons",
            ));
        }
        Ok(Expr { line, kind: ExprKind::Binary(op, Box::new(left), Box::new(right)) })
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

    /// if-expression: `if cond { expr } (elif cond { expr })* (else if_expr | else { expr })?`
    /// `elif` is `else if` sugar: an elif branch becomes a nested if-expression
    /// in `else_expr` (the `else` part is optional and yields `none` when absent).
    /// The current token must be `if` or `elif`; each branch is exactly one
    /// expression (a following token other than `}` is a parse error).
    fn parse_if_expr(&mut self, line: usize) -> PResult<Expr> {
        self.advance(); // 'if' or 'elif'
        // The condition is a block-header expression; branch expressions
        // sit inside braces, where construction literals are recognized.
        let cond = self.parse_header_expr()?;
        self.expect(&TokenKind::LBrace, "'{'")?;
        let then_expr = self.parse_delimited_expr()?;
        self.expect(&TokenKind::RBrace, "'}'")?;
        let else_expr = if self.check(&TokenKind::Elif) {
            self.parse_if_expr(self.peek().line)?
        } else if self.eat(&TokenKind::Else) {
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
    /// Convert a lexed formatted string token into an AST node: literal
    /// text stays text, and each interpolation body is sub-parsed as one
    /// complete expression.
    fn parse_formatted_string(&mut self, parts: Vec<FStrPart>, line: usize) -> PResult<Expr> {
        let mut out: Vec<FormattedPart> = Vec::new();
        for part in parts {
            match part {
                FStrPart::Text(s) => out.push(FormattedPart::Text(s)),
                FStrPart::UnmatchedBrace { line, col } => {
                    return Err(ParseError {
                        msg: "unmatched '}' in formatted string (use '}}' for a literal brace)".to_string(),
                        line, col, is_eof: false,
                    });
                }
                FStrPart::Unterminated { line, col, is_eof } => {
                    return Err(ParseError {
                        msg: "unterminated interpolation in formatted string".to_string(),
                        line, col, is_eof,
                    });
                }
                FStrPart::Expr { tokens, line, col, end_line, end_col } => {
                    if tokens.is_empty() {
                        return Err(ParseError {
                            msg: "empty interpolation in formatted string".to_string(),
                            line, col, is_eof: false,
                        });
                    }
                    let mut sub_tokens = tokens;
                    sub_tokens.push(Token { kind: TokenKind::Eof, line: end_line, col: end_col });
                    let mut sub = Parser { tokens: sub_tokens, pos: 0, header_start: false, in_header: false, line_strict: false, guard_no_lambda: false, block_depth: 0 };
                    let expr = sub.parse_expr()?;
                    sub.expect(&TokenKind::Eof, "end of input")?;
                    out.push(FormattedPart::Expr(expr));
                }
            }
        }
        Ok(Expr { line, kind: ExprKind::FormattedString(out) })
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
            TokenKind::FStr(parts) => { self.advance(); self.parse_formatted_string(parts, line) }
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
        assert!(matches!(&else_expr.kind, ExprKind::NumberLit(n) if *n == 3.0));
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
            _ => panic!("expected binary expression"),
        }
    }

    fn as_not(expr: &Expr) -> &Expr {
        match &expr.kind {
            ExprKind::Unary(UnaryOp::Not, operand) => operand,
            _ => panic!("expected not expression"),
        }
    }

    fn as_var(expr: &Expr) -> &str {
        match &expr.kind {
            ExprKind::Var(name) => name,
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
}
