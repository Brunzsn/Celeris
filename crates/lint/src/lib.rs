use celeris_core::ast::{AssignOp, BinaryOp, Expr, ExprKind, FormattedPart, Stmt, StmtKind};
use celeris_core::lexer;
use celeris_core::parser;
use celeris_diagnostics::Diagnostic;
use celeris_resolver::find_undefined;
use celeris_stdlib::is_builtin;

/// Lint one source file without executing it.
///
/// Reports definite errors (syntax errors, misplaced
/// `return`/`break`/`continue`, and references to variables that are
/// definitely undefined) plus warnings from the initial style rule set:
/// - `shadowed-builtin`: a binding shadows a builtin name
/// - `empty-block`: a function, loop, or `if` branch has an empty body
/// - `float-equality`: an equality comparison involves a fractional literal
pub fn lint_source(source: &str) -> Vec<Diagnostic> {
    let tokens = match lexer::lex(source) {
        Ok(tokens) => tokens,
        Err(e) => return vec![Diagnostic::error(Some("syntax"), e.line, e.col, e.msg)],
    };
    let stmts = match parser::parse(tokens) {
        Ok(stmts) => stmts,
        Err(e) => return vec![Diagnostic::error(Some("syntax"), e.line, e.col, e.msg)],
    };
    lint_stmts(&stmts)
}

pub fn lint_stmts(stmts: &[Stmt]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_control_flow(stmts, 0, 0, &mut diagnostics);
    lint_block(stmts, &mut diagnostics);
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

fn lint_block(stmts: &[Stmt], out: &mut Vec<Diagnostic>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
            StmtKind::Expr(expr) => lint_expr(expr, out),
            StmtKind::Assign { target, op, value } => {
                match &target.kind {
                    ExprKind::List(_) if *op == AssignOp::Set => check_pattern_names(target, out),
                    ExprKind::Var(name) => check_binding_name(name, target.line, out),
                    _ => {}
                }
                lint_expr(target, out);
                lint_expr(value, out);
            }
            StmtKind::If { cond, then_body, else_body } => {
                lint_expr(cond, out);
                if then_body.is_empty() {
                    out.push(Diagnostic::warning(
                        Some("empty-block"),
                        stmt.line,
                        1,
                        "empty if branch",
                    ));
                }
                lint_block(then_body, out);
                lint_block(else_body, out);
            }
            StmtKind::While { cond, body } => {
                lint_expr(cond, out);
                if body.is_empty() {
                    out.push(Diagnostic::warning(Some("empty-block"), stmt.line, 1, "empty while loop body"));
                }
                lint_block(body, out);
            }
            StmtKind::For { pattern, iter, body } => {
                check_pattern_names(pattern, out);
                lint_expr(iter, out);
                if body.is_empty() {
                    out.push(Diagnostic::warning(Some("empty-block"), stmt.line, 1, "empty for loop body"));
                }
                lint_block(body, out);
            }
            StmtKind::FnDef { name, params, body } => {
                check_binding_name(name, stmt.line, out);
                for param in params {
                    check_binding_name(&param.name, stmt.line, out);
                    if let Some(default) = &param.default {
                        lint_expr(default, out);
                    }
                }
                if body.is_empty() {
                    out.push(Diagnostic::warning(
                        Some("empty-block"),
                        stmt.line,
                        1,
                        format!("function '{}' has an empty body", name),
                    ));
                }
                lint_block(body, out);
            }
            StmtKind::EnumDecl { name, .. } => check_binding_name(name, stmt.line, out),
            StmtKind::RecordDecl { .. } => {}
            StmtKind::Try { try_body, catch_body, finally_body, .. } => {
                lint_block(try_body, out);
                if let Some(body) = catch_body {
                    lint_block(body, out);
                }
                if let Some(body) = finally_body {
                    lint_block(body, out);
                }
            }
            StmtKind::Throw(expr) => lint_expr(expr, out),
            StmtKind::Return(expr) => {
                if let Some(expr) = expr {
                    lint_expr(expr, out);
                }
            }
            StmtKind::Break | StmtKind::Continue => {}
        }
    }
}

fn lint_expr(expr: &Expr, out: &mut Vec<Diagnostic>) {
    match &expr.kind {
        ExprKind::List(items) => {
            for item in items {
                lint_expr(item, out);
            }
        }
        ExprKind::Map(pairs) => {
            for (key, value) in pairs {
                lint_expr(key, out);
                lint_expr(value, out);
            }
        }
        ExprKind::Unary(_, operand) => lint_expr(operand, out),
        ExprKind::Binary(op, left, right) => {
            if matches!(op, BinaryOp::Eq | BinaryOp::NotEq)
                && (is_fractional_literal(left) || is_fractional_literal(right))
            {
                out.push(Diagnostic::warning(
                    Some("float-equality"),
                    expr.line,
                    1,
                    "equality comparison with a fractional float literal (floats are rarely exactly equal)",
                ));
            }
            lint_expr(left, out);
            lint_expr(right, out);
        }
        ExprKind::Call(callee, args) => {
            lint_expr(callee, out);
            for arg in args {
                lint_expr(&arg.expr, out);
            }
        }
        ExprKind::Index(object, index) => {
            lint_expr(object, out);
            lint_expr(index, out);
        }
        ExprKind::Slice { object, start, stop, step } => {
            lint_expr(object, out);
            for part in [start, stop, step].into_iter().flatten() {
                lint_expr(part, out);
            }
        }
        ExprKind::Get(object, _) => lint_expr(object, out),
        ExprKind::Paren(inner) => lint_expr(inner, out),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            lint_expr(cond, out);
            lint_expr(then_expr, out);
            lint_expr(else_expr, out);
        }
        ExprKind::Construct { head, fields } => {
            lint_expr(head, out);
            for (_, value) in fields {
                lint_expr(value, out);
            }
        }
        ExprKind::Function { name, params, body } => {
            if let Some(name) = name {
                check_binding_name(name, expr.line, out);
            }
            for param in params {
                check_binding_name(&param.name, expr.line, out);
                if let Some(default) = &param.default {
                    lint_expr(default, out);
                }
            }
            if body.is_empty() {
                out.push(Diagnostic::warning(Some("empty-block"), expr.line, 1, "function has an empty body"));
            }
            lint_block(body, out);
        }

        ExprKind::Match { scrutinee, arms } => {
            lint_expr(scrutinee, out);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    lint_expr(guard, out);
                }
                match &arm.body {
                    celeris_core::ast::MatchBody::Expr(e) => lint_expr(e, out),
                    celeris_core::ast::MatchBody::Block(stmts) => lint_block(stmts, out),
                }
            }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    lint_expr(e, out);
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

fn check_binding_name(name: &str, line: usize, out: &mut Vec<Diagnostic>) {
    if is_builtin(name) {
        out.push(Diagnostic::warning(
            Some("shadowed-builtin"),
            line,
            1,
            format!("binding '{}' shadows a builtin", name),
        ));
    }
}

fn check_pattern_names(pattern: &Expr, out: &mut Vec<Diagnostic>) {
    match &pattern.kind {
        ExprKind::Var(name) => check_binding_name(name, pattern.line, out),
        ExprKind::List(items) => {
            for item in items {
                check_pattern_names(item, out);
            }
        }
        _ => {}
    }
}

fn is_fractional_literal(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::NumberLit(celeris_core::value::Number::Float(f)) => f.is_finite() && f.fract() != 0.0,
        _ => false,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_misplaced_control_flow_and_undefined_names() {
        let diagnostics = lint_source("return 1\nprint(missing)");
        let codes: Vec<_> = diagnostics.iter().filter_map(|d| d.code).collect();
        assert!(codes.contains(&"misplaced-control-flow"));
        assert!(codes.contains(&"undefined-variable"));
    }

    #[test]
    fn accepts_lexical_closures() {
        let source = "function make() {\n  n = 10\n  return (d) => n + d\n}\nprint(make()(5))";
        assert!(lint_source(source).is_empty());
    }

    #[test]
    fn checks_interpolation_expressions() {
        let diagnostics = lint_source("print(f\"{missing}\")");
        assert!(diagnostics.iter().any(|d| d.code == Some("undefined-variable")), "{:?}", diagnostics);
        assert!(lint_source("x = 1\nprint(f\"{x}\")").is_empty());
    }

    #[test]
    fn reports_initial_rule_set() {
        let diagnostics = lint_source("x = 1.5\nif x == 1.5 {\n}\nfunction print() {\n}");
        let codes: Vec<_> = diagnostics.iter().filter_map(|d| d.code).collect();
        assert!(codes.contains(&"float-equality"));
        assert!(codes.contains(&"empty-block"));
        assert!(codes.contains(&"shadowed-builtin"));
    }

    #[test]
    fn clean_source_has_no_diagnostics() {
        assert!(lint_source("x = 1\nprint(x)\n").is_empty());
    }

    #[test]
    fn lints_interpolation_expressions() {
        let diagnostics = lint_source("x = 1.5\nprint(f\"{x == 1.5}\")");
        assert!(diagnostics.iter().any(|d| d.code == Some("float-equality")), "{:?}", diagnostics);
    }
}
