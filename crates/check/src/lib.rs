use celeris_core::ast::{Expr, ExprKind, FormattedPart, Stmt, StmtKind};
use celeris_core::lexer;
use celeris_core::parser;
use celeris_diagnostics::Diagnostic;
use celeris_resolver::find_undefined;
use celeris_stdlib::is_builtin;

/// Statically check one source file without executing it.
///
/// Reports syntax errors, misplaced `return`/`break`/`continue`, and
/// references to variables that are definitely undefined.
pub fn check_source(source: &str) -> Vec<Diagnostic> {
    let tokens = match lexer::lex(source) {
        Ok(tokens) => tokens,
        Err(e) => return vec![Diagnostic::error(Some("syntax"), e.line, e.col, e.msg)],
    };
    let stmts = match parser::parse(tokens) {
        Ok(stmts) => stmts,
        Err(e) => return vec![Diagnostic::error(Some("syntax"), e.line, e.col, e.msg)],
    };
    check_stmts(&stmts)
}

/// Check an already-parsed program.
pub fn check_stmts(stmts: &[Stmt]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_control_flow(stmts, 0, 0, &mut diagnostics);
    for var in find_undefined(stmts, is_builtin) {
        diagnostics.push(Diagnostic::error(
            Some("undefined-variable"),
            var.line,
            1,
            format!("undefined variable '{}'", var.name),
        ));
    }
    diagnostics
}

pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(Diagnostic::is_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_misplaced_control_flow_and_undefined_names() {
        let diagnostics = check_source("return 1\nprint(missing)");
        let codes: Vec<_> = diagnostics.iter().filter_map(|d| d.code).collect();
        assert!(codes.contains(&"misplaced-control-flow"));
        assert!(codes.contains(&"undefined-variable"));
    }

    #[test]
    fn accepts_lexical_closures() {
        let source = "function make() {\n  n = 10\n  return (d) => n + d\n}\nprint(make()(5))";
        assert!(check_source(source).is_empty());
    }

    #[test]
    fn checks_interpolation_expressions() {
        let diagnostics = check_source("print(f\"{missing}\")");
        assert!(diagnostics.iter().any(|d| d.code == Some("undefined-variable")), "{:?}", diagnostics);
        assert!(check_source("x = 1\nprint(f\"{x}\")").is_empty());
    }
}

fn check_control_flow(stmts: &[Stmt], function_depth: usize, loop_depth: usize, out: &mut Vec<Diagnostic>) {
    for stmt in stmts {
        check_stmt_control_flow(stmt, function_depth, loop_depth, out);
    }
}

fn check_stmt_control_flow(stmt: &Stmt, function_depth: usize, loop_depth: usize, out: &mut Vec<Diagnostic>) {
    match &stmt.kind {
        StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
        StmtKind::Expr(expr) => check_expr_control_flow(expr, function_depth, loop_depth, out),
        StmtKind::Assign { target, value, .. } => {
            check_expr_control_flow(target, function_depth, loop_depth, out);
            check_expr_control_flow(value, function_depth, loop_depth, out);
        }
        StmtKind::If { cond, then_body, else_body } => {
            check_expr_control_flow(cond, function_depth, loop_depth, out);
            check_control_flow(then_body, function_depth, loop_depth, out);
            check_control_flow(else_body, function_depth, loop_depth, out);
        }
        StmtKind::While { cond, body } => {
            check_expr_control_flow(cond, function_depth, loop_depth, out);
            check_control_flow(body, function_depth, loop_depth + 1, out);
        }
        StmtKind::For { iter, body, .. } => {
            check_expr_control_flow(iter, function_depth, loop_depth, out);
            check_control_flow(body, function_depth, loop_depth + 1, out);
        }
        StmtKind::RecordDecl { .. } => {}
        StmtKind::FnDef { params, body, .. } => {
            // Parameter defaults are evaluated inside the function frame.
            for param in params {
                if let Some(default) = &param.default {
                    check_expr_control_flow(default, function_depth + 1, 0, out);
                }
            }
            check_control_flow(body, function_depth + 1, 0, out);
        }
        StmtKind::Try { try_body, catch_body, finally_body, .. } => {
            check_control_flow(try_body, function_depth, loop_depth, out);
            if let Some(body) = catch_body {
                check_control_flow(body, function_depth, loop_depth, out);
            }
            if let Some(body) = finally_body {
                check_control_flow(body, function_depth, loop_depth, out);
            }
        }
        StmtKind::Throw(expr) => check_expr_control_flow(expr, function_depth, loop_depth, out),
        StmtKind::Return(expr) => {
            if function_depth == 0 {
                out.push(Diagnostic::error(
                    Some("misplaced-control-flow"),
                    stmt.line,
                    1,
                    "'return' outside a function",
                ));
            }
            if let Some(expr) = expr {
                check_expr_control_flow(expr, function_depth, loop_depth, out);
            }
        }
        StmtKind::EnumDecl { .. } => {}
        StmtKind::Break => {
            if loop_depth == 0 {
                out.push(Diagnostic::error(
                    Some("misplaced-control-flow"),
                    stmt.line,
                    1,
                    "'break' outside a loop",
                ));
            }
        }
        StmtKind::Continue => {
            if loop_depth == 0 {
                out.push(Diagnostic::error(
                    Some("misplaced-control-flow"),
                    stmt.line,
                    1,
                    "'continue' outside a loop",
                ));
            }
        }
    }
}

fn check_expr_control_flow(expr: &Expr, function_depth: usize, loop_depth: usize, out: &mut Vec<Diagnostic>) {
    match &expr.kind {
        ExprKind::List(items) => {
            for item in items {
                check_expr_control_flow(item, function_depth, loop_depth, out);
            }
        }
        ExprKind::Map(pairs) => {
            for (key, value) in pairs {
                check_expr_control_flow(key, function_depth, loop_depth, out);
                check_expr_control_flow(value, function_depth, loop_depth, out);
            }
        }
        ExprKind::Unary(_, operand) => check_expr_control_flow(operand, function_depth, loop_depth, out),
        ExprKind::Binary(_, left, right) => {
            check_expr_control_flow(left, function_depth, loop_depth, out);
            check_expr_control_flow(right, function_depth, loop_depth, out);
        }
        ExprKind::Call(callee, args) => {
            check_expr_control_flow(callee, function_depth, loop_depth, out);
            for arg in args {
                check_expr_control_flow(&arg.expr, function_depth, loop_depth, out);
            }
        }
        ExprKind::Index(object, index) => {
            check_expr_control_flow(object, function_depth, loop_depth, out);
            check_expr_control_flow(index, function_depth, loop_depth, out);
        }
        ExprKind::Slice { object, start, stop, step } => {
            check_expr_control_flow(object, function_depth, loop_depth, out);
            for part in [start, stop, step].into_iter().flatten() {
                check_expr_control_flow(part, function_depth, loop_depth, out);
            }
        }
        ExprKind::Get(object, _) => check_expr_control_flow(object, function_depth, loop_depth, out),
        ExprKind::Paren(inner) => check_expr_control_flow(inner, function_depth, loop_depth, out),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            check_expr_control_flow(cond, function_depth, loop_depth, out);
            check_expr_control_flow(then_expr, function_depth, loop_depth, out);
            check_expr_control_flow(else_expr, function_depth, loop_depth, out);
        }
        ExprKind::Construct { head, fields } => {
            check_expr_control_flow(head, function_depth, loop_depth, out);
            for (_, value) in fields {
                check_expr_control_flow(value, function_depth, loop_depth, out);
            }
        }
        ExprKind::Function { params, body, .. } => {
            for param in params {
                if let Some(default) = &param.default {
                    check_expr_control_flow(default, function_depth + 1, 0, out);
                }
            }
            check_control_flow(body, function_depth + 1, 0, out);
        }

        ExprKind::Match { scrutinee, arms } => {
            check_expr_control_flow(scrutinee, function_depth, loop_depth, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    check_expr_control_flow(guard, function_depth, loop_depth, out);
                }
                match &arm.body {
                    celeris_core::ast::MatchBody::Expr(e) => check_expr_control_flow(e, function_depth, loop_depth, out),
                    celeris_core::ast::MatchBody::Block(stmts) => check_control_flow(stmts, function_depth, loop_depth, out),
                }
            }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    check_expr_control_flow(e, function_depth, loop_depth, out);
                }
            }
        }
        ExprKind::NoneLit
        | ExprKind::BoolLit(_)
        | ExprKind::NumberLit(_)
        | ExprKind::StrLit(_)
        | ExprKind::BytesLit(_)
        | ExprKind::Var(_) => {}
    }
}
