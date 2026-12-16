use levitas_syntax::ast::{AssignOp, Expr, ExprKind, FormattedPart, MatchBody, Param, Pattern, Stmt, StmtKind};
use std::collections::HashSet;

pub mod bindings;
pub use bindings::{
    collect_bindings, collect_block_bindings, collect_function_locals, collect_function_locals_ref_sorted,
    collect_match_bindings_in_expr, collect_match_pattern_bindings, collect_pattern_bindings,
};

/// Facts about one parsed module produced by the shared static analysis layer.
///
/// The model starts with the names bound at module scope and the references
/// that are definitely undefined; future binding/def-use/slot facts extend
/// here so lint rules and the bytecode compiler share one source of truth.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub top_level_bindings: HashSet<String>,
    pub undefined: Vec<UndefinedVar>,
}

impl Analysis {
    pub fn analyze(stmts: &[Stmt], is_builtin: impl Fn(&str) -> bool) -> Self {
        let top_level_bindings = collect_bindings(stmts);
        let undefined = find_undefined_with_globals(stmts, &top_level_bindings, &is_builtin);
        Analysis {
            top_level_bindings,
            undefined,
        }
    }
}

/// Convenience entry point for tooling: analyze one parsed module.
pub fn analyze(stmts: &[Stmt], is_builtin: impl Fn(&str) -> bool) -> Analysis {
    Analysis::analyze(stmts, is_builtin)
}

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
    find_undefined_with_globals(stmts, &globals, &is_builtin)
}

fn find_undefined_with_globals(
    stmts: &[Stmt],
    globals: &HashSet<String>,
    is_builtin: &impl Fn(&str) -> bool,
) -> Vec<UndefinedVar> {
    let mut out = Vec::new();
    let mut scopes: Vec<Vec<&str>> = Vec::new();
    walk_block(stmts, globals, &mut scopes, is_builtin, &mut out);
    out
}

/// Check the root name of every variant pattern head (the path prefix is
/// evaluated with ordinary lookup at runtime).
fn walk_pattern_heads<'a>(
    pattern: &'a Pattern,
    line: usize,
    globals: &HashSet<String>,
    scopes: &[Vec<&'a str>],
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

fn walk_block<'a>(
    stmts: &'a [Stmt],
    globals: &HashSet<String>,
    scopes: &mut Vec<Vec<&'a str>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    for stmt in stmts {
        walk_stmt(stmt, globals, scopes, is_builtin, out);
    }
}

fn walk_function<'a>(
    name: Option<&'a str>,
    params: &'a [Param],
    body: &'a [Stmt],
    globals: &HashSet<String>,
    scopes: &mut Vec<Vec<&'a str>>,
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    let locals = bindings::collect_function_locals_ref_sorted(name, params, body);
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

fn walk_stmt<'a>(
    stmt: &'a Stmt,
    globals: &HashSet<String>,
    scopes: &mut Vec<Vec<&'a str>>,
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
        StmtKind::FnDef { name, params, body, .. } => {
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

fn walk_expr<'a>(
    expr: &'a Expr,
    globals: &HashSet<String>,
    scopes: &mut Vec<Vec<&'a str>>,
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
        ExprKind::Function { name, params, body, .. } => {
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
    scopes: &[Vec<&str>],
    is_builtin: &impl Fn(&str) -> bool,
    out: &mut Vec<UndefinedVar>,
) {
    if scopes.iter().rev().any(|scope| scope.binary_search(&name).is_ok()) {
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
    use levitas_syntax::{lexer, parser};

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
    fn async_callables_collect_like_sync_and_await_traverses_operand() {
        let source = "g = 1\nasync function f(a = g) {\n  x = await a\n  return async (b) => await b + x + g\n}\nf()";
        assert!(analyze(source).is_empty(), "{:?}", analyze(source));
        let undefined = analyze("await missing_top\nasync function f() { return await missing_inner }");
        assert!(undefined.iter().any(|u| u.name == "missing_top"), "{:?}", undefined);
        assert!(undefined.iter().any(|u| u.name == "missing_inner"), "{:?}", undefined);
    }

    #[test]
    fn reports_undefined_inside_interpolations() {
        let undefined = analyze("print(f\"{missing}\")");
        assert_eq!(undefined.len(), 1);
        assert_eq!(undefined[0].name, "missing");
        assert!(analyze("x = 1\nprint(f\"{x}\")").is_empty());
    }
}
