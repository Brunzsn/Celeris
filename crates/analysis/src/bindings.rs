//! Binding collection shared by the static analysis passes, lint, and the
//! runtime's function-frame setup (SPEC 6.4): function-wide locals are every
//! name bound by parameters, the function's own name, and assignments,
//! destructuring / loop / catch / match-pattern bindings anywhere in the body
//! (not descending into nested function bodies).

use levitas_syntax::ast::{AssignOp, Expr, ExprKind, FormattedPart, MatchBody, Param, Pattern, Stmt, StmtKind};
use std::collections::HashSet;

/// A set that can receive bound names borrowed from a parsed AST. Owning sets
/// clone each name once; borrowed sets avoid all per-name allocation.
trait BindingSink<'a> {
    fn insert_bound(&mut self, name: &'a str);
}

impl<'a> BindingSink<'a> for HashSet<String> {
    fn insert_bound(&mut self, name: &'a str) {
        self.insert(name.to_string());
    }
}

impl<'a> BindingSink<'a> for HashSet<&'a str> {
    fn insert_bound(&mut self, name: &'a str) {
        self.insert(name);
    }
}

impl<'a> BindingSink<'a> for Vec<&'a str> {
    fn insert_bound(&mut self, name: &'a str) {
        self.push(name);
    }
}

fn collect_pattern_bindings_into<'a, S: BindingSink<'a>>(pattern: &'a Expr, bound: &mut S) {
    match &pattern.kind {
        ExprKind::Paren(inner) => collect_pattern_bindings_into(inner, bound),
        ExprKind::Var(name) => {
            bound.insert_bound(name);
        }
        ExprKind::List(items) => {
            for item in items {
                collect_pattern_bindings_into(item, bound);
            }
        }
        _ => {}
    }
}

pub fn collect_pattern_bindings(pattern: &Expr, bound: &mut HashSet<String>) {
    collect_pattern_bindings_into(pattern, bound);
}

fn collect_block_bindings_into<'a, S: BindingSink<'a>>(stmts: &'a [Stmt], bound: &mut S) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Assign { target, op, value } => {
                match &target.kind {
                    ExprKind::Var(name) => {
                        bound.insert_bound(name);
                    }
                    ExprKind::List(_) if *op == AssignOp::Set => collect_pattern_bindings_into(target, bound),
                    _ => {}
                }
                collect_match_bindings_in_expr_into(value, bound);
            }
            StmtKind::If { cond, then_body, else_body } => {
                collect_match_bindings_in_expr_into(cond, bound);
                collect_block_bindings_into(then_body, bound);
                collect_block_bindings_into(else_body, bound);
            }
            StmtKind::While { cond, body } => {
                collect_match_bindings_in_expr_into(cond, bound);
                collect_block_bindings_into(body, bound);
            }
            StmtKind::For { pattern, iter, body } => {
                collect_pattern_bindings_into(pattern, bound);
                collect_match_bindings_in_expr_into(iter, bound);
                collect_block_bindings_into(body, bound);
            }
            StmtKind::FnDef { name, .. } => {
                bound.insert_bound(name);
            }
            StmtKind::EnumDecl { name, .. } | StmtKind::RecordDecl { name, .. } => {
                bound.insert_bound(name);
            }
            StmtKind::Expr(expr) => collect_match_bindings_in_expr_into(expr, bound),
            StmtKind::Return(Some(expr)) => collect_match_bindings_in_expr_into(expr, bound),
            StmtKind::Throw(expr) => collect_match_bindings_in_expr_into(expr, bound),
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                if let Some(name) = catch_binding {
                    bound.insert_bound(name);
                }
                collect_block_bindings_into(try_body, bound);
                if let Some(body) = catch_body {
                    collect_block_bindings_into(body, bound);
                }
                if let Some(body) = finally_body {
                    collect_block_bindings_into(body, bound);
                }
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
            StmtKind::Break | StmtKind::Continue | StmtKind::Return(None) => {}
        }
    }
}

pub fn collect_block_bindings(stmts: &[Stmt], bound: &mut HashSet<String>) {
    collect_block_bindings_into(stmts, bound);
}

/// Collect names bound by match patterns anywhere in an expression (SPEC 6.6).
/// Nested function bodies have their own locals and are not descended into.
fn collect_match_bindings_in_expr_into<'a, S: BindingSink<'a>>(expr: &'a Expr, bound: &mut S) {
    match &expr.kind {
        ExprKind::Match { scrutinee, arms } => {
            collect_match_bindings_in_expr_into(scrutinee, bound);
            for arm in arms {
                collect_match_pattern_bindings_into(&arm.pattern, bound);
                if let Some(guard) = &arm.guard {
                    collect_match_bindings_in_expr_into(guard, bound);
                }
                match &arm.body {
                    MatchBody::Expr(e) => collect_match_bindings_in_expr_into(e, bound),
                    MatchBody::Block(stmts) => collect_block_bindings_into(stmts, bound),
                }
            }
        }
        ExprKind::List(items) => {
            for item in items { collect_match_bindings_in_expr_into(item, bound); }
        }
        ExprKind::Map(pairs) => {
            for (k, v) in pairs {
                collect_match_bindings_in_expr_into(k, bound);
                collect_match_bindings_in_expr_into(v, bound);
            }
        }
        ExprKind::Unary(_, operand) => collect_match_bindings_in_expr_into(operand, bound),
        ExprKind::Binary(_, left, right) => {
            collect_match_bindings_in_expr_into(left, bound);
            collect_match_bindings_in_expr_into(right, bound);
        }
        ExprKind::Call(callee, args) => {
            collect_match_bindings_in_expr_into(callee, bound);
            for arg in args { collect_match_bindings_in_expr_into(&arg.expr, bound); }
        }
        ExprKind::Index(object, index) => {
            collect_match_bindings_in_expr_into(object, bound);
            collect_match_bindings_in_expr_into(index, bound);
        }
        ExprKind::Slice { object, start, stop, step } => {
            collect_match_bindings_in_expr_into(object, bound);
            for part in [start, stop, step].into_iter().flatten() {
                collect_match_bindings_in_expr_into(part, bound);
            }
        }
        ExprKind::Get(object, _) => collect_match_bindings_in_expr_into(object, bound),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            collect_match_bindings_in_expr_into(cond, bound);
            collect_match_bindings_in_expr_into(then_expr, bound);
            collect_match_bindings_in_expr_into(else_expr, bound);
        }
        ExprKind::Construct { fields, .. } => {
            for (_, value) in fields { collect_match_bindings_in_expr_into(value, bound); }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    collect_match_bindings_in_expr_into(e, bound);
                }
            }
        }
        ExprKind::Paren(inner) => collect_match_bindings_in_expr_into(inner, bound),
        ExprKind::Var(_) | ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_)
        | ExprKind::StrLit(_) | ExprKind::BytesLit(_) | ExprKind::Function { .. } => {}
    }
}

pub fn collect_match_bindings_in_expr(expr: &Expr, bound: &mut HashSet<String>) {
    collect_match_bindings_in_expr_into(expr, bound);
}

fn collect_match_pattern_bindings_into<'a, S: BindingSink<'a>>(pattern: &'a Pattern, bound: &mut S) {
    match pattern {
        Pattern::Binding(name) => { bound.insert_bound(name); }
        Pattern::Variant { fields, .. } => {
            for (_, sub) in fields { collect_match_pattern_bindings_into(sub, bound); }
        }
        _ => {}
    }
}

pub fn collect_match_pattern_bindings(pattern: &Pattern, bound: &mut HashSet<String>) {
    collect_match_pattern_bindings_into(pattern, bound);
}

/// All names bound in a top-level or block statement list (including nested
/// control-flow blocks, not nested function bodies).
pub fn collect_bindings(stmts: &[Stmt]) -> HashSet<String> {
    let mut bound = HashSet::new();
    collect_block_bindings_into(stmts, &mut bound);
    bound
}

fn collect_function_locals_into<'a, S: BindingSink<'a>>(
    name: Option<&'a str>,
    params: &'a [Param],
    body: &'a [Stmt],
    locals: &mut S,
) {
    if let Some(name) = name {
        locals.insert_bound(name);
    }
    for p in params {
        locals.insert_bound(&p.name);
    }
    for p in params {
        if let Some(default) = &p.default {
            collect_match_bindings_in_expr_into(default, locals);
        }
    }
    collect_block_bindings_into(body, locals);
}

/// Statically determine every local name of a function (SPEC §6.4):
/// parameters, the function's own name, and every name bound anywhere in the
/// body (recursively through blocks/loops/try bodies), plus pattern bindings
/// in parameter default expressions (defaults are evaluated in the function
/// frame).
pub fn collect_function_locals(name: Option<&str>, params: &[Param], body: &[Stmt]) -> HashSet<String> {
    let mut locals = HashSet::new();
    collect_function_locals_into(name, params, body, &mut locals);
    locals
}

/// Sorted, de-duplicated borrowed locals for zero-allocation lookups.
pub fn collect_function_locals_ref_sorted<'a>(
    name: Option<&'a str>,
    params: &'a [Param],
    body: &'a [Stmt],
) -> Vec<&'a str> {
    let mut locals: Vec<&'a str> = Vec::new();
    collect_function_locals_into(name, params, body, &mut locals);
    locals.sort_unstable();
    locals.dedup();
    locals
}
