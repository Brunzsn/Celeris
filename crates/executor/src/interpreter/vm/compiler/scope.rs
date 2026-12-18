//! Static scope and capture analysis for the bytecode compiler.

use super::*;

#[derive(Clone, Copy)]
pub(crate) enum RefTarget {
    Local(u16),
    Capture(u16),
}

pub(crate) struct ScopeInfo {
    pub(crate) parent: Option<usize>,
    pub(crate) is_function: bool,
    pub(crate) node_count: usize,
    pub(crate) local_names: RefCell<Vec<String>>,
    /// Slots into local_names, sorted by name for binary-search lookup.
    pub(crate) locals_sorted: Vec<u16>,
    pub(crate) self_slot: Option<u16>,
    /// Set during analysis when a reference resolves to the self
    /// slot (#142), including a nested scope resolving it as a
    /// capture source; `finish` publishes it as `Proto::reads_self`
    /// so call setup can skip materializing an unread self value.
    pub(crate) self_used: Cell<bool>,
    pub(crate) captures: Vec<String>,
    pub(crate) capture_map: HashMap<String, u16>,
    pub(crate) capture_sources: Vec<CaptureSource>,
}

impl ScopeInfo {
    #[inline]
    pub(crate) fn local_slot(&self, name: &str) -> Option<u16> {
        let names = self.local_names.borrow();
        self.locals_sorted
            .binary_search_by(|&slot| names[slot as usize].as_str().cmp(name))
            .ok()
            .map(|idx| self.locals_sorted[idx])
    }
}

pub(crate) struct ScopeGraph {
    pub(crate) scopes: Vec<ScopeInfo>,
    pub(crate) children: HashMap<(usize, usize), usize>,
}

impl ScopeGraph {
    pub(crate) fn new() -> Self {
        let root = ScopeInfo {
            parent: None,
            is_function: false,
            node_count: 0,
            local_names: RefCell::new(Vec::new()),
            locals_sorted: Vec::new(),
            self_slot: None,
            self_used: Cell::new(false),
            captures: Vec::new(),
            capture_map: HashMap::new(),
            capture_sources: Vec::new(),
        };
        ScopeGraph {
            scopes: vec![root],
            children: HashMap::new(),
        }
    }

    pub(crate) fn create_function_scope(
        &mut self,
        parent: usize,
        name: Option<&str>,
        params: &[Param],
        body: &[Stmt],
    ) -> usize {
        let all_locals = collect_function_locals_ref_sorted(name, params, body);
        let mut local_names: Vec<String> = Vec::with_capacity(all_locals.len());
        // Seen-set for the function name + parameters: the first occurrence
        // of each name wins its slot (silently dropping later duplicates,
        // as the old linear scans did), and a collected local is appended
        // only when it is neither the function name nor a parameter.
        // `all_locals` is already sorted and de-duplicated, so remaining
        // locals keep their sorted order; total work is linear in
        // params + locals instead of O(P^2 + P*L).
        let mut seen: HashSet<&str> = HashSet::with_capacity(all_locals.len());
        let mut self_slot: Option<u16> = None;
        if let Some(n) = name {
            seen.insert(n);
            self_slot = Some(0);
            local_names.push(n.to_string());
        }
        for p in params {
            if seen.insert(p.name.as_str()) {
                local_names.push(p.name.clone());
            }
        }
        for n in all_locals {
            if seen.insert(n) {
                local_names.push(n.to_string());
            }
        }
        let mut locals_sorted: Vec<u16> = (0..local_names.len() as u16).collect();
        locals_sorted.sort_unstable_by(|&a, &b| {
            local_names[a as usize].cmp(&local_names[b as usize])
        });
        let id = self.scopes.len();
        self.scopes.push(ScopeInfo {
            parent: Some(parent),
            is_function: true,
            node_count: 0,
            local_names: RefCell::new(local_names),
            locals_sorted,
            self_slot,
            self_used: Cell::new(false),
            captures: Vec::new(),
            capture_map: HashMap::new(),
            capture_sources: Vec::new(),
        });
        id
    }

    pub(crate) fn child_scope(&self, parent: usize, node_ptr: usize) -> usize {
        self.children[&(parent, node_ptr)]
    }

    pub(crate) fn resolve_name(&mut self, scope_id: usize, name: &str) -> Option<RefTarget> {
        if let Some(slot) = self.scopes[scope_id].local_slot(name) {
            // A direct read (or a nested scope's capture of this
            // slot, which recurses back here) proves the self value
            // must be materialized on every call (#142).
            if self.scopes[scope_id].self_slot == Some(slot) {
                self.scopes[scope_id].self_used.set(true);
            }
            return Some(RefTarget::Local(slot));
        }
        if !self.scopes[scope_id].is_function {
            return None;
        }
        if !self.scopes[scope_id].capture_map.is_empty() {
            if let Some(idx) = self.scopes[scope_id].capture_map.get(name) {
                return Some(RefTarget::Capture(*idx));
            }
        }
        let parent = self.scopes[scope_id].parent?;
        let parent_ref = self.resolve_name(parent, name)?;
        let source = match parent_ref {
            RefTarget::Local(slot) => CaptureSource::ParentLocal(slot),
            RefTarget::Capture(idx) => CaptureSource::ParentCapture(idx),
        };
        // The recursive call above could not have added anything to this scope.
        let idx = self.scopes[scope_id].captures.len() as u16;
        self.scopes[scope_id].captures.push(name.to_string());
        self.scopes[scope_id].capture_map.insert(name.to_string(), idx);
        self.scopes[scope_id].capture_sources.push(source);
        Some(RefTarget::Capture(idx))
    }

    pub(crate) fn add_child(
        &mut self,
        parent: usize,
        node_ptr: usize,
        name: Option<&str>,
        params: &[Param],
        body: &[Stmt],
    ) -> usize {
        let child = self.create_function_scope(parent, name, params, body);
        self.children.insert((parent, node_ptr), child);
        self.analyze_function(child, params, body);
        child
    }

    pub(crate) fn analyze_function(&mut self, scope: usize, params: &[Param], body: &[Stmt]) {
        for p in params {
            if let Some(default) = &p.default {
                self.analyze_expr(scope, default);
            }
        }
        self.analyze_block(scope, body);
    }

    pub(crate) fn analyze_block(&mut self, scope: usize, stmts: &[Stmt]) {
        for stmt in stmts {
            self.analyze_stmt(scope, stmt);
        }
    }

    pub(crate) fn analyze_stmt(&mut self, scope: usize, stmt: &Stmt) {
        self.scopes[scope].node_count += 1;
        match &stmt.kind {
            StmtKind::Expr(e) => self.analyze_expr(scope, e),
            StmtKind::Assign { target, op, value } => {
                self.scopes[scope].node_count += expr_node_count(target);
                match &target.kind {
                    ExprKind::List(_) => {}
                    ExprKind::Var(name) => {
                        if *op != AssignOp::Set {
                            self.resolve_name(scope, name);
                        }
                    }
                    _ => self.analyze_place_target(scope, target),
                }
                self.analyze_expr(scope, value);
            }
            StmtKind::If { cond, then_body, else_body } => {
                self.analyze_expr(scope, cond);
                self.analyze_block(scope, then_body);
                self.analyze_block(scope, else_body);
            }
            StmtKind::While { cond, body } => {
                self.analyze_expr(scope, cond);
                self.analyze_block(scope, body);
            }
            StmtKind::For { pattern, iter, body } => {
                self.scopes[scope].node_count += expr_node_count(pattern);
                self.analyze_expr(scope, iter);
                self.analyze_block(scope, body);
            }
            StmtKind::FnDef { name, params, body, .. } => {
                let ptr = stmt as *const Stmt as usize;
                let _ = self.add_child(scope, ptr, Some(name), params, body);
            }
            StmtKind::EnumDecl { .. } | StmtKind::RecordDecl { .. } => {}
            StmtKind::Return(Some(e)) | StmtKind::Throw(e) => self.analyze_expr(scope, e),
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Try { try_body, catch_body, finally_body, .. } => {
                self.analyze_block(scope, try_body);
                if let Some(b) = catch_body {
                    self.analyze_block(scope, b);
                }
                if let Some(b) = finally_body {
                    self.analyze_block(scope, b);
                }
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
        }
    }

    pub(crate) fn analyze_place_target(&mut self, scope: usize, target: &Expr) {
        // Mirror place_parts: only a chain rooted at a variable evaluates its
        // index subexpressions (and reads the root binding).
        fn collect<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) -> Option<&'a str> {
            match &expr.kind {
                ExprKind::Var(name) => Some(name.as_str()),
                ExprKind::Index(obj, idx) => {
                    let root = collect(obj, out)?;
                    out.push(idx);
                    Some(root)
                }
                ExprKind::Get(obj, _) => collect(obj, out),
                _ => None,
            }
        }
        let mut indices = Vec::new();
        if let Some(root) = collect(target, &mut indices) {
            // collect appended in reverse path order; analysis order is not observable.
            self.resolve_name(scope, root);
            for idx in indices {
                self.analyze_expr(scope, idx);
            }
        }
    }

    pub(crate) fn analyze_expr(&mut self, scope: usize, expr: &Expr) {
        self.scopes[scope].node_count += 1;
        match &expr.kind {
            ExprKind::Var(name) => {
                self.resolve_name(scope, name);
            }
            ExprKind::NoneLit
            | ExprKind::BoolLit(_)
            | ExprKind::NumberLit(_)
            | ExprKind::StrLit(_)
            | ExprKind::BytesLit(_) => {}
            ExprKind::FormattedString(parts) => {
                for part in parts {
                    if let FormattedPart::Expr(e) = part {
                        self.analyze_expr(scope, e);
                    }
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    self.analyze_expr(scope, item);
                }
            }
            ExprKind::Map(pairs) => {
                for (k, v) in pairs {
                    self.analyze_expr(scope, k);
                    self.analyze_expr(scope, v);
                }
            }
            ExprKind::Unary(_, operand) | ExprKind::Paren(operand) | ExprKind::Get(operand, _) => {
                self.analyze_expr(scope, operand);
            }
            ExprKind::Binary(_, left, right) => {
                self.analyze_expr(scope, left);
                self.analyze_expr(scope, right);
            }
            ExprKind::Call(callee, args) => {
                self.analyze_expr(scope, callee);
                for arg in args {
                    self.analyze_expr(scope, &arg.expr);
                }
            }
            ExprKind::Index(obj, idx) => {
                self.analyze_expr(scope, obj);
                self.analyze_expr(scope, idx);
            }
            ExprKind::Slice { object, start, stop, step } => {
                self.analyze_expr(scope, object);
                for part in [start, stop, step].into_iter().flatten() {
                    self.analyze_expr(scope, part);
                }
            }
            ExprKind::IfExpr { cond, then_expr, else_expr } => {
                self.analyze_expr(scope, cond);
                self.analyze_expr(scope, then_expr);
                self.analyze_expr(scope, else_expr);
            }
            ExprKind::Function { name, params, body, .. } => {
                let ptr = expr as *const Expr as usize;
                let _ = self.add_child(scope, ptr, name.as_deref(), params, body);
            }
            ExprKind::Construct { head, fields } => {
                self.analyze_expr(scope, head);
                for (_, v) in fields {
                    self.analyze_expr(scope, v);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.analyze_expr(scope, scrutinee);
                for arm in arms {
                    self.analyze_pattern(scope, &arm.pattern);
                    if let Some(g) = &arm.guard {
                        self.analyze_expr(scope, g);
                    }
                    match &arm.body {
                        MatchBody::Expr(e) => self.analyze_expr(scope, e),
                        MatchBody::Block(stmts) => self.analyze_block(scope, stmts),
                    }
                }
            }
        }
    }

    pub(crate) fn analyze_pattern(&mut self, scope: usize, pat: &Pattern) {
        if let Pattern::Variant { head, fields, .. } = pat {
            if let Some(root) = head.first() {
                self.resolve_name(scope, root);
            }
            for (_, sub) in fields {
                self.analyze_pattern(scope, sub);
            }
        }
    }
}

