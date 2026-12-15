use celeris_core::ast::{AssignOp, Expr, ExprKind, FormattedPart, MatchBody, Param, Pattern, Stmt, StmtKind};
use std::collections::HashSet;

/// A variable reference that can never resolve at runtime (it is not a local,
/// a capture, a global, or a builtin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndefinedVar {
    pub name: String,
    pub line: usize,
}

/// Find references to variables that are definitely undefined.
///
/// The analysis is deliberately conservative: any name bound anywhere in the
/// current function (or an enclosing function, or at top level) counts as
/// potentially defined. It never rejects a program that could run.
pub fn find_undefined(stmts: &[Stmt], is_builtin: impl Fn(&str) -> bool) -> Vec<UndefinedVar> {
    let globals = collect_bindings(stmts);
    let mut out = Vec::new();
    let mut scopes: Vec<HashSet<String>> = Vec::new();
    walk_block(stmts, &globals, &mut scopes, &is_builtin, &mut out);
    out
}

/// Collect names bound in the current frame by `stmts` (including nested
/// control-flow blocks, but not nested function bodies).
fn collect_bindings(stmts: &[Stmt]) -> HashSet<String> {
    let mut bound = HashSet::new();
    collect_block_bindings(stmts, &mut bound);
    bound
}

fn collect_block_bindings(stmts: &[Stmt], bound: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Assign { target, op, value, .. } => {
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
            StmtKind::EnumDecl { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::RecordDecl { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::Expr(expr) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Return(Some(expr)) => collect_match_bindings_in_expr(expr, bound),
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
            StmtKind::Break | StmtKind::Continue | StmtKind::Return(None) | StmtKind::Throw(_) => {}
        }
    }
}

fn collect_pattern_bindings(pattern: &Expr, bound: &mut HashSet<String>) {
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

/// Collect names bound by match patterns anywhere in an expression
/// (not descending into nested function bodies, which have their own scope).
fn collect_match_bindings_in_expr(expr: &Expr, bound: &mut HashSet<String>) {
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
        ExprKind::Var(_) | ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_) | ExprKind::StrLit(_) | ExprKind::BytesLit(_) | ExprKind::Function { .. } => {}
    }
}

fn collect_match_pattern_bindings(pattern: &Pattern, bound: &mut HashSet<String>) {
    match pattern {
        Pattern::Binding(name) => { bound.insert(name.clone()); }
        Pattern::Variant { fields, .. } => {
            for (_, sub) in fields { collect_match_pattern_bindings(sub, bound); }
        }
        _ => {}
    }
}

/// Check the root name of every variant pattern head (the path prefix is
/// evaluated with ordinary lookup at runtime).
fn walk_pattern_heads(
    pattern: &Pattern,
    line: usize,
    globals: &HashSet<String>,
    scopes: &[HashSet<String>],
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    if let Pattern::Variant { head, fields, .. } = pattern {
        if let Some(root) = head.first() {
            check_reference(root, line, globals, scopes, is_builtin, out);
        }
        for (_, sub) in fields {
            walk_pattern_heads(sub, line, globals, scopes, is_builtin, out);
        }
    }
}

fn walk_block(
    stmts: &[Stmt],
    globals: &HashSet<String>,
    scopes: &mut Vec<HashSet<String>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    for stmt in stmts {
        walk_stmt(stmt, globals, scopes, is_builtin, out);
    }
}

fn walk_function(
    name: Option<&str>,
    params: &[Param],
    body: &[Stmt],
    globals: &HashSet<String>,
    scopes: &mut Vec<HashSet<String>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    let mut locals = collect_bindings(body);
    locals.extend(params.iter().map(|p| p.name.clone()));
    if let Some(name) = name {
        locals.insert(name.to_string());
    }
    scopes.push(locals);
    // Defaults are evaluated in the function's own frame (SPEC §6.3), so
    // their references resolve against these locals, captures, and globals.
    for param in params {
        if let Some(default) = &param.default {
            walk_expr(default, globals, scopes, is_builtin, out);
        }
    }
    walk_block(body, globals, scopes, is_builtin, out);
    scopes.pop();
}

fn walk_stmt(
    stmt: &Stmt,
    globals: &HashSet<String>,
    scopes: &mut Vec<HashSet<String>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    match &stmt.kind {
        StmtKind::Expr(expr) => walk_expr(expr, globals, scopes, is_builtin, out),
        StmtKind::Assign { target, op, value } => {
            match &target.kind {
                ExprKind::List(_) if *op == AssignOp::Set => {}
                ExprKind::Var(name) => {
                    if *op != AssignOp::Set {
                        check_reference(name, target.line, globals, scopes, is_builtin, out);
                    }
                }
                _ => walk_expr(target, globals, scopes, is_builtin, out),
            }
            walk_expr(value, globals, scopes, is_builtin, out);
        }
        StmtKind::If { cond, then_body, else_body } => {
            walk_expr(cond, globals, scopes, is_builtin, out);
            walk_block(then_body, globals, scopes, is_builtin, out);
            walk_block(else_body, globals, scopes, is_builtin, out);
        }
        StmtKind::While { cond, body } => {
            walk_expr(cond, globals, scopes, is_builtin, out);
            walk_block(body, globals, scopes, is_builtin, out);
        }
        StmtKind::For { iter, body, .. } => {
            walk_expr(iter, globals, scopes, is_builtin, out);
            walk_block(body, globals, scopes, is_builtin, out);
        }
        StmtKind::FnDef { name, params, body } => {
            walk_function(Some(name), params, body, globals, scopes, is_builtin, out);
        }
        StmtKind::RecordDecl { .. } => {}
        StmtKind::Return(expr) => {
            if let Some(expr) = expr {
                walk_expr(expr, globals, scopes, is_builtin, out);
            }
        }
        StmtKind::EnumDecl { .. } => {}
        StmtKind::Try { try_body, catch_body, finally_body, .. } => {
            walk_block(try_body, globals, scopes, is_builtin, out);
            if let Some(body) = catch_body {
                walk_block(body, globals, scopes, is_builtin, out);
            }
            if let Some(body) = finally_body {
                walk_block(body, globals, scopes, is_builtin, out);
            }
        }
        StmtKind::Throw(expr) => walk_expr(expr, globals, scopes, is_builtin, out),
        StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
        StmtKind::Break | StmtKind::Continue => {}
    }
}

fn walk_expr(
    expr: &Expr,
    globals: &HashSet<String>,
    scopes: &mut Vec<HashSet<String>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    match &expr.kind {
        ExprKind::Var(name) => check_reference(name, expr.line, globals, scopes, is_builtin, out),
        ExprKind::List(items) => {
            for item in items {
                walk_expr(item, globals, scopes, is_builtin, out);
            }
        }
        ExprKind::Map(pairs) => {
            for (key, value) in pairs {
                walk_expr(key, globals, scopes, is_builtin, out);
                walk_expr(value, globals, scopes, is_builtin, out);
            }
        }
        ExprKind::Unary(_, operand) => walk_expr(operand, globals, scopes, is_builtin, out),
        ExprKind::Binary(_, left, right) => {
            walk_expr(left, globals, scopes, is_builtin, out);
            walk_expr(right, globals, scopes, is_builtin, out);
        }
        ExprKind::Call(callee, args) => {
            walk_expr(callee, globals, scopes, is_builtin, out);
            for arg in args {
                walk_expr(&arg.expr, globals, scopes, is_builtin, out);
            }
        }
        ExprKind::Index(object, index) => {
            walk_expr(object, globals, scopes, is_builtin, out);
            walk_expr(index, globals, scopes, is_builtin, out);
        }
        ExprKind::Slice { object, start, stop, step } => {
            walk_expr(object, globals, scopes, is_builtin, out);
            for part in [start, stop, step].into_iter().flatten() {
                walk_expr(part, globals, scopes, is_builtin, out);
            }
        }
        ExprKind::Get(object, _) => walk_expr(object, globals, scopes, is_builtin, out),
        ExprKind::Paren(inner) => walk_expr(inner, globals, scopes, is_builtin, out),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            walk_expr(cond, globals, scopes, is_builtin, out);
            walk_expr(then_expr, globals, scopes, is_builtin, out);
            walk_expr(else_expr, globals, scopes, is_builtin, out);
        }
        ExprKind::Construct { head, fields } => {
            walk_expr(head, globals, scopes, is_builtin, out);
            for (_, value) in fields {
                walk_expr(value, globals, scopes, is_builtin, out);
            }
        }
        ExprKind::Function { name, params, body } => {
            walk_function(name.as_deref(), params, body, globals, scopes, is_builtin, out);
        }

        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, globals, scopes, is_builtin, out);
            for arm in arms {
                walk_pattern_heads(&arm.pattern, expr.line, globals, scopes, is_builtin, out);
                if let Some(guard) = &arm.guard {
                    walk_expr(guard, globals, scopes, is_builtin, out);
                }
                match &arm.body {
                    MatchBody::Expr(e) => walk_expr(e, globals, scopes, is_builtin, out),
                    MatchBody::Block(stmts) => walk_block(stmts, globals, scopes, is_builtin, out),
                }
            }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    walk_expr(e, globals, scopes, is_builtin, out);
                }
            }
        }
        ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_) | ExprKind::StrLit(_) | ExprKind::BytesLit(_) => {}
    }
}

fn check_reference(
    name: &str,
    line: usize,
    globals: &HashSet<String>,
    scopes: &[HashSet<String>],
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    if scopes.iter().rev().any(|scope| scope.contains(name)) {
        return;
    }
    if globals.contains(name) || is_builtin(name) {
        return;
    }
    if out.iter().any(|u| u.name == name && u.line == line) {
        return;
    }
    out.push(UndefinedVar { name: name.to_string(), line });
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeris_core::{lexer, parser};

    fn analyze(source: &str) -> Vec<UndefinedVar> {
        let tokens = lexer::lex(source).expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        find_undefined(&stmts, |name| matches!(name, "print" | "length"))
    }

    #[test]
    fn reports_definitely_undefined_references() {
        let undefined = analyze("print(missing)");
        assert_eq!(undefined.len(), 1);
        assert_eq!(undefined[0].name, "missing");
    }

    #[test]
    fn defaults_resolve_in_the_function_frame() {
        // Earlier parameters, the function's own name, globals, and
        // builtins are all visible from default expressions.
        let source = "g = 1\nfunction f(a=g, b=a, c=f) { return [a, b, c] }\nf()";
        assert!(analyze(source).is_empty(), "{:?}", analyze(source));
        // A genuinely undefined name in a default is still reported.
        let undefined = analyze("function f(a=missing) { return a }\nf()");
        assert!(undefined.iter().any(|u| u.name == "missing"), "{:?}", undefined);
        // Keyword argument values are walked too.
        let undefined = analyze("function f(a=1) { return a }\nf(a=missing)");
        assert!(undefined.iter().any(|u| u.name == "missing"), "{:?}", undefined);
    }

    #[test]
    fn allows_closures_globals_and_builtins() {
        let source = "g = 1\nfunction make() {\n  n = 1\n  return (d) => n + d + g + length(\"x\")\n}\nmake()";
        assert!(analyze(source).is_empty());
        assert!(!analyze("function f() { return g }\nf()").is_empty());
    }

    #[test]
    fn reports_undefined_inside_interpolations() {
        let undefined = analyze("print(f\"{missing}\")");
        assert_eq!(undefined.len(), 1);
        assert_eq!(undefined[0].name, "missing");
        assert!(analyze("x = 1\nprint(f\"{x}\")").is_empty());
    }
}
