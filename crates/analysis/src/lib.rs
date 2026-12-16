use levitas_syntax::ast::{AssignOp, Expr, ExprKind, FormattedPart, MatchBody, Param, Pattern, Stmt, StmtKind};
use std::collections::{HashMap, HashSet};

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
    let mut walk = UndefinedWalk::new();
    walk_block(stmts, globals, &mut walk, is_builtin);
    walk.out
}

/// Mutable state for the undefined-reference walk.
///
/// `visible` is a flattened, ref-counted view of every enclosing
/// function's locals: entering a function increments the count for each of
/// its (deduplicated) locals and leaving decrements/removes them. A
/// reference therefore resolves in one hash lookup instead of scanning
/// every enclosing scope, while a name bound in any enclosing function
/// (function-wide locals, captures) still counts as defined. `reported`
/// deduplicates findings by (name, line) in O(1) while `out` keeps
/// first-encounter order.
struct UndefinedWalk<'a> {
    visible: HashMap<&'a str, usize>,
    reported: HashSet<(&'a str, usize)>,
    out: Vec<UndefinedVar>,
}

impl<'a> UndefinedWalk<'a> {
    fn new() -> Self {
        UndefinedWalk { visible: HashMap::new(), reported: HashSet::new(), out: Vec::new() }
    }

    fn enter(&mut self, locals: &[&'a str]) {
        for &name in locals {
            *self.visible.entry(name).or_insert(0) += 1;
        }
    }

    fn exit(&mut self, locals: &[&'a str]) {
        for &name in locals {
            let exhausted = if let Some(count) = self.visible.get_mut(name) {
                *count -= 1;
                *count == 0
            } else {
                false
            };
            if exhausted {
                self.visible.remove(name);
            }
        }
    }
}

/// Check the root name of every variant pattern head (the path prefix is
/// evaluated with ordinary lookup at runtime).
fn walk_pattern_heads<'a>(
    pattern: &'a Pattern,
    line: usize,
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    if let Pattern::Variant { head, fields, .. } = pattern {
        if let Some(root) = head.first() {
            check_reference(root, line, globals, walk, is_builtin);
        }
        for (_, sub) in fields {
            walk_pattern_heads(sub, line, globals, walk, is_builtin);
        }
    }
}

fn walk_block<'a>(
    stmts: &'a [Stmt],
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    for stmt in stmts {
        walk_stmt(stmt, globals, walk, is_builtin);
    }
}

fn walk_function<'a>(
    name: Option<&'a str>,
    params: &'a [Param],
    body: &'a [Stmt],
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    let locals = bindings::collect_function_locals_ref_sorted(name, params, body);
    walk.enter(&locals);
    // Defaults are evaluated in the function's own frame (SPEC §6.3), so
    // their references resolve against these locals, captures, and globals.
    for param in params {
        if let Some(default) = &param.default {
            walk_expr(default, globals, walk, is_builtin);
        }
    }
    walk_block(body, globals, walk, is_builtin);
    walk.exit(&locals);
}

fn walk_stmt<'a>(
    stmt: &'a Stmt,
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    match &stmt.kind {
        StmtKind::Expr(expr) => walk_expr(expr, globals, walk, is_builtin),
        StmtKind::Assign { target, op, value } => {
            match &target.kind {
                ExprKind::List(_) if *op == AssignOp::Set => {}
                ExprKind::Var(name) => {
                    if *op != AssignOp::Set {
                        check_reference(name, target.line, globals, walk, is_builtin);
                    }
                }
                _ => walk_expr(target, globals, walk, is_builtin),
            }
            walk_expr(value, globals, walk, is_builtin);
        }
        StmtKind::If { cond, then_body, else_body } => {
            walk_expr(cond, globals, walk, is_builtin);
            walk_block(then_body, globals, walk, is_builtin);
            walk_block(else_body, globals, walk, is_builtin);
        }
        StmtKind::While { cond, body } => {
            walk_expr(cond, globals, walk, is_builtin);
            walk_block(body, globals, walk, is_builtin);
        }
        StmtKind::For { iter, body, .. } => {
            walk_expr(iter, globals, walk, is_builtin);
            walk_block(body, globals, walk, is_builtin);
        }
        StmtKind::FnDef { name, params, body, .. } => {
            walk_function(Some(name), params, body, globals, walk, is_builtin);
        }
        StmtKind::RecordDecl { .. } => {}
        StmtKind::Return(expr) => {
            if let Some(expr) = expr {
                walk_expr(expr, globals, walk, is_builtin);
            }
        }
        StmtKind::EnumDecl { .. } => {}
        StmtKind::Try { try_body, catch_body, finally_body, .. } => {
            walk_block(try_body, globals, walk, is_builtin);
            if let Some(body) = catch_body {
                walk_block(body, globals, walk, is_builtin);
            }
            if let Some(body) = finally_body {
                walk_block(body, globals, walk, is_builtin);
            }
        }
        StmtKind::Throw(expr) => walk_expr(expr, globals, walk, is_builtin),
        StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
        StmtKind::Break | StmtKind::Continue => {}
    }
}

fn walk_expr<'a>(
    expr: &'a Expr,
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    match &expr.kind {
        ExprKind::Var(name) => check_reference(name, expr.line, globals, walk, is_builtin),
        ExprKind::List(items) => {
            for item in items {
                walk_expr(item, globals, walk, is_builtin);
            }
        }
        ExprKind::Map(pairs) => {
            for (key, value) in pairs {
                walk_expr(key, globals, walk, is_builtin);
                walk_expr(value, globals, walk, is_builtin);
            }
        }
        ExprKind::Unary(_, operand) => walk_expr(operand, globals, walk, is_builtin),
        ExprKind::Binary(_, left, right) => {
            walk_expr(left, globals, walk, is_builtin);
            walk_expr(right, globals, walk, is_builtin);
        }
        ExprKind::Call(callee, args) => {
            walk_expr(callee, globals, walk, is_builtin);
            for arg in args {
                walk_expr(&arg.expr, globals, walk, is_builtin);
            }
        }
        ExprKind::Index(object, index) => {
            walk_expr(object, globals, walk, is_builtin);
            walk_expr(index, globals, walk, is_builtin);
        }
        ExprKind::Slice { object, start, stop, step } => {
            walk_expr(object, globals, walk, is_builtin);
            for part in [start, stop, step].into_iter().flatten() {
                walk_expr(part, globals, walk, is_builtin);
            }
        }
        ExprKind::Get(object, _) => walk_expr(object, globals, walk, is_builtin),
        ExprKind::Paren(inner) => walk_expr(inner, globals, walk, is_builtin),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            walk_expr(cond, globals, walk, is_builtin);
            walk_expr(then_expr, globals, walk, is_builtin);
            walk_expr(else_expr, globals, walk, is_builtin);
        }
        ExprKind::Construct { head, fields } => {
            walk_expr(head, globals, walk, is_builtin);
            for (_, value) in fields {
                walk_expr(value, globals, walk, is_builtin);
            }
        }
        ExprKind::Function { name, params, body, .. } => {
            walk_function(name.as_deref(), params, body, globals, walk, is_builtin);
        }

        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, globals, walk, is_builtin);
            for arm in arms {
                walk_pattern_heads(&arm.pattern, expr.line, globals, walk, is_builtin);
                if let Some(guard) = &arm.guard {
                    walk_expr(guard, globals, walk, is_builtin);
                }
                match &arm.body {
                    MatchBody::Expr(e) => walk_expr(e, globals, walk, is_builtin),
                    MatchBody::Block(stmts) => walk_block(stmts, globals, walk, is_builtin),
                }
            }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    walk_expr(e, globals, walk, is_builtin);
                }
            }
        }
        ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_) | ExprKind::StrLit(_) | ExprKind::BytesLit(_) => {}
    }
}

fn check_reference<'a>(
    name: &'a str,
    line: usize,
    globals: &HashSet<String>,
    walk: &mut UndefinedWalk<'a>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    if walk.visible.contains_key(name) {
        return;
    }
    if globals.contains(name) || is_builtin(name) {
        return;
    }
    if !walk.reported.insert((name, line)) {
        return;
    }
    walk.out.push(UndefinedVar { name: name.to_string(), line });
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

    #[test]
    fn sibling_function_locals_do_not_leak_and_outer_locals_still_capture() {
        // `only_in_a` is a function-wide local of `a` only: visible there,
        // invisible in sibling `b`. `shared` is bound in both `outer` and
        // `a`: leaving `a` must not remove `outer`'s binding. `outer_local`
        // resolves in `b`'s body and in its parameter default (the function's
        // own frame) as a capture.
        let source = "function outer() {\n outer_local = 1\n shared = 1\n function a() { only_in_a = 1\n shared = 2\n return only_in_a }\n function b(d = outer_local) { return [d, outer_local, shared, only_in_a] }\n return [a, b]\n}\nouter()";
        assert_eq!(
            analyze(source),
            vec![UndefinedVar { name: "only_in_a".to_string(), line: 7 }]
        );
    }

    #[test]
    fn many_undefined_references_dedupe_by_name_and_line_at_scale() {
        use std::time::{Duration, Instant};
        const COUNT: usize = 20_000;
        // Distinct undefined names repeated verbatim on the same line, then
        // one repeat of the first name on a new line (a new finding: the
        // dedupe key is (name, line), and order is first-encounter).
        let mut source = String::from("print([");
        for rep in 0..2 {
            for i in 0..COUNT {
                if rep > 0 || i > 0 {
                    source.push(',');
                }
                source.push_str(&format!("u{i}"));
            }
        }
        source.push_str("])\nprint(u0)");
        let tokens = lexer::lex(&source).expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        let started = Instant::now();
        let undefined = find_undefined(&stmts, |name| matches!(name, "print" | "length"));
        assert!(started.elapsed() < Duration::from_secs(2), "dedupe must stay linear, took {:?}", started.elapsed());
        assert_eq!(undefined.len(), COUNT + 1);
        for (i, u) in undefined[..COUNT].iter().enumerate() {
            assert_eq!(u, &UndefinedVar { name: format!("u{i}"), line: 1 });
        }
        assert_eq!(undefined[COUNT], UndefinedVar { name: "u0".to_string(), line: 2 });
    }

    #[test]
    fn deeply_nested_functions_resolve_outer_locals_without_depth_blowup() {
        use std::time::{Duration, Instant};
        const DEPTH: usize = 150;
        const REPS: usize = 4_000;
        // DEPTH nested function definitions, each binding one local. The
        // innermost body references every enclosing local REPS times plus one
        // undefined name, so a per-reference scan of all enclosing scopes
        // costs DEPTH x refs; the flattened visible set resolves each in O(1).
        let mut source = String::new();
        for i in 0..DEPTH {
            source.push_str(&format!("function f{i}() {{\n x{i} = {i}\n"));
        }
        source.push_str("return [");
        for rep in 0..REPS {
            if rep > 0 {
                source.push(',');
            }
            for i in 0..DEPTH {
                if i > 0 {
                    source.push(',');
                }
                source.push_str(&format!("x{i}"));
            }
            source.push_str(",missing");
        }
        source.push_str("]\n");
        for _ in 0..DEPTH {
            source.push_str("}\n");
        }
        // After every nested scope has exited, the innermost local is gone.
        source.push_str(&format!("print(x{})", DEPTH - 1));
        let tokens = lexer::lex(&source).expect("lex");
        let stmts = parser::parse(tokens).expect("parse");
        let started = Instant::now();
        let undefined = find_undefined(&stmts, |name| matches!(name, "print" | "length"));
        assert!(started.elapsed() < Duration::from_secs(2), "scope resolution must not multiply by depth, took {:?}", started.elapsed());
        assert_eq!(
            undefined,
            vec![
                UndefinedVar { name: "missing".to_string(), line: 2 * DEPTH + 1 },
                UndefinedVar { name: format!("x{}", DEPTH - 1), line: 3 * DEPTH + 2 },
            ]
        );
    }
}
