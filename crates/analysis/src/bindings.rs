//! Binding collection shared by the static analysis passes, lint, and the
//! runtime's function-frame setup (SPEC 6.4): function-wide locals are every
//! name bound by parameters, the function's own name, and assignments,
//! destructuring / loop / catch / match-pattern bindings anywhere in the body
//! (not descending into nested function bodies).

use celeris_syntax::ast::{AssignOp, Expr, ExprKind, FormattedPart, MatchBody, Param, Pattern, Stmt, StmtKind};
use std::collections::HashSet;

pub fn collect_pattern_bindings(pattern: &Expr, bound: &mut HashSet<String>) {
    match &pattern.kind {
        ExprKind::Paren(inner) => collect_pattern_bindings(inner, bound),
        ExprKind::Var(name) => {
            bound.insert(name.clone());
        }
        ExprKind::List(items) => {
            for item in items {
                collect_pattern_bindings(item, bound);
            }
        }
        _ => {}
    }
}

pub fn collect_block_bindings(stmts: &[Stmt], bound: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Assign { target, op, value } => {
                match &target.kind {
                    ExprKind::Var(name) => {
                        bound.insert(name.clone());
                    }
                    ExprKind::List(_) if *op == AssignOp::Set => collect_pattern_bindings(target, bound),
                    _ => {}
                }
                collect_match_bindings_in_expr(value, bound);
            }
            StmtKind::If { cond, then_body, else_body } => {
                collect_match_bindings_in_expr(cond, bound);
                collect_block_bindings(then_body, bound);
                collect_block_bindings(else_body, bound);
            }
            StmtKind::While { cond, body } => {
                collect_match_bindings_in_expr(cond, bound);
                collect_block_bindings(body, bound);
            }
            StmtKind::For { pattern, iter, body } => {
                collect_pattern_bindings(pattern, bound);
                collect_match_bindings_in_expr(iter, bound);
                collect_block_bindings(body, bound);
            }
            StmtKind::FnDef { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::EnumDecl { name, .. } | StmtKind::RecordDecl { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::Expr(expr) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Return(Some(expr)) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Throw(expr) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                if let Some(name) = catch_binding {
                    bound.insert(name.clone());
                }
                collect_block_bindings(try_body, bound);
                if let Some(body) = catch_body {
                    collect_block_bindings(body, bound);
                }
                if let Some(body) = finally_body {
                    collect_block_bindings(body, bound);
                }
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
            StmtKind::Break | StmtKind::Continue | StmtKind::Return(None) => {}
        }
    }
}

/// Collect names bound by match patterns anywhere in an expression (SPEC 6.6).
/// Nested function bodies have their own locals and are not descended into.
pub fn collect_match_bindings_in_expr(expr: &Expr, bound: &mut HashSet<String>) {
    match &expr.kind {
        ExprKind::Match { scrutinee, arms } => {
            collect_match_bindings_in_expr(scrutinee, bound);
            for arm in arms {
                collect_match_pattern_bindings(&arm.pattern, bound);
                if let Some(guard) = &arm.guard {
                    collect_match_bindings_in_expr(guard, bound);
                }
                match &arm.body {
                    MatchBody::Expr(e) => collect_match_bindings_in_expr(e, bound),
                    MatchBody::Block(stmts) => collect_block_bindings(stmts, bound),
                }
            }
        }
        ExprKind::List(items) => {
            for item in items { collect_match_bindings_in_expr(item, bound); }
        }
        ExprKind::Map(pairs) => {
            for (k, v) in pairs {
                collect_match_bindings_in_expr(k, bound);
                collect_match_bindings_in_expr(v, bound);
            }
        }
        ExprKind::Unary(_, operand) => collect_match_bindings_in_expr(operand, bound),
        ExprKind::Binary(_, left, right) => {
            collect_match_bindings_in_expr(left, bound);
            collect_match_bindings_in_expr(right, bound);
        }
        ExprKind::Call(callee, args) => {
            collect_match_bindings_in_expr(callee, bound);
            for arg in args { collect_match_bindings_in_expr(&arg.expr, bound); }
        }
        ExprKind::Index(object, index) => {
            collect_match_bindings_in_expr(object, bound);
            collect_match_bindings_in_expr(index, bound);
        }
        ExprKind::Slice { object, start, stop, step } => {
            collect_match_bindings_in_expr(object, bound);
            for part in [start, stop, step].into_iter().flatten() {
                collect_match_bindings_in_expr(part, bound);
            }
        }
        ExprKind::Get(object, _) => collect_match_bindings_in_expr(object, bound),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            collect_match_bindings_in_expr(cond, bound);
            collect_match_bindings_in_expr(then_expr, bound);
            collect_match_bindings_in_expr(else_expr, bound);
        }
        ExprKind::Construct { fields, .. } => {
            for (_, value) in fields { collect_match_bindings_in_expr(value, bound); }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    collect_match_bindings_in_expr(e, bound);
                }
            }
        }
        ExprKind::Paren(inner) => collect_match_bindings_in_expr(inner, bound),
        ExprKind::Var(_) | ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_)
        | ExprKind::StrLit(_) | ExprKind::BytesLit(_) | ExprKind::Function { .. } => {}
    }
}

pub fn collect_match_pattern_bindings(pattern: &Pattern, bound: &mut HashSet<String>) {
    match pattern {
        Pattern::Binding(name) => { bound.insert(name.clone()); }
        Pattern::Variant { fields, .. } => {
            for (_, sub) in fields { collect_match_pattern_bindings(sub, bound); }
        }
        _ => {}
    }
}

/// All names bound in a top-level or block statement list (including nested
/// control-flow blocks, not nested function bodies).
pub fn collect_bindings(stmts: &[Stmt]) -> HashSet<String> {
    let mut bound = HashSet::new();
    collect_block_bindings(stmts, &mut bound);
    bound
}

/// Statically determine every local name of a function (SPEC §6.4):
/// parameters, the function's own name, and every name bound anywhere in the
/// body (recursively through blocks/loops/try bodies), plus pattern bindings
/// in parameter default expressions (defaults are evaluated in the function
/// frame).
pub fn collect_function_locals(name: Option<&str>, params: &[Param], body: &[Stmt]) -> HashSet<String> {
    let mut locals = HashSet::new();
    if let Some(name) = name {
        locals.insert(name.to_string());
    }
    locals.extend(params.iter().map(|p| p.name.clone()));
    for p in params {
        if let Some(default) = &p.default {
            collect_match_bindings_in_expr(default, &mut locals);
        }
    }
    collect_block_bindings(body, &mut locals);
    locals
}
