//! Static scope/capture analysis and the linear bytecode compiler.

use levitas_analysis::bindings::collect_function_locals_ref_sorted;
use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{apply_binary, apply_unary};
use levitas_core::value::{validate_map_key, EnumTypeVal, EnumVariantVal, Number, RecordTypeVal, StrVal, Value};
use levitas_stdlib::builtin_static;
use levitas_syntax::ast::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::bytecode::*;

#[derive(Debug, Clone, Default)]
pub struct ModuleContext {
    pub globals: HashMap<String, u16>,
    pub imports: HashSet<String>,
    pub dynamic: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RootOptions {
    pub flow_line_zero: bool,
    pub repl_result: bool,
}

/// Compile-time evaluation of pure scalar literal expressions. Returns None
/// for anything with effects, non-scalar literals, or operations that would
/// error (those fall back to runtime so line/error behavior is unchanged).
fn try_const_eval(expr: &Expr) -> Option<Value> {
    let scalar_ok = |v: &Value| {
        matches!(
            v,
            Value::Number(_) | Value::Bool(_) | Value::None | Value::Str(_) | Value::Bytes(_)
        )
    };
    match &expr.kind {
        ExprKind::NoneLit => Some(Value::None),
        ExprKind::BoolLit(b) => Some(Value::Bool(*b)),
        ExprKind::NumberLit(n) => Some(Value::Number(*n)),
        ExprKind::StrLit(s) => Some(Value::str(s)),
        ExprKind::BytesLit(data) => Some(Value::bytes(data.clone())),
        ExprKind::Paren(inner) => try_const_eval(inner),
        ExprKind::Unary(op, operand) if !matches!(op, UnaryOp::Await) => {
            let v = try_const_eval(operand)?;
            if !scalar_ok(&v) {
                return None;
            }
            apply_unary(*op, &v, expr.line).ok()
        }
        ExprKind::Binary(op, left, right) if !matches!(op, BinaryOp::And | BinaryOp::Or) => {
            let l = try_const_eval(left)?;
            let r = try_const_eval(right)?;
            if !scalar_ok(&l) || !scalar_ok(&r) {
                return None;
            }
            apply_binary(*op, &l, &r, expr.line).ok()
        }
        _ => None,
    }
}

/// Whether an expression is statically known to produce a boolean value.
fn is_known_bool_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::BoolLit(_) => true,
        ExprKind::Paren(inner) => is_known_bool_expr(inner),
        ExprKind::Unary(UnaryOp::Not, _) => true,
        ExprKind::Binary(op, _, _) => matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::In
                | BinaryOp::And
                | BinaryOp::Or
        ),
        _ => false,
    }
}

/// Compile a whole module/snippet into immutable protos. Proto ids are
/// returned with root at index 0; the caller appends them to the
/// interpreter-wide proto table starting at `base_proto_id`.
pub fn compile_program(
    stmts: &[Stmt],
    module: &ModuleContext,
    options: RootOptions,
    base_proto_id: usize,
) -> IResult<Vec<Rc<Proto>>> {
    let mut graph = ScopeGraph::new();
    graph.analyze_block(0, stmts);
    let mut protos: Vec<Option<Proto>> = Vec::new();
    let root_local = compile_proto(
        &graph,
        0,
        None,
        &[],
        stmts,
        false,
        module,
        options,
        base_proto_id,
        &mut protos,
    )?;
    debug_assert_eq!(root_local, 0);
    let mut out = Vec::with_capacity(protos.len());
    for p in protos {
        out.push(Rc::new(p.expect("all protos filled")));
    }
    Ok(out)
}

// ---- scope / capture graph ------------------------------------------------

#[derive(Clone, Copy)]
enum RefTarget {
    Local(u16),
    Capture(u16),
}

struct ScopeInfo {
    parent: Option<usize>,
    is_function: bool,
    node_count: usize,
    local_names: RefCell<Vec<String>>,
    /// Slots into local_names, sorted by name for binary-search lookup.
    locals_sorted: Vec<u16>,
    self_slot: Option<u16>,
    /// Set during analysis when a reference resolves to the self
    /// slot (#142), including a nested scope resolving it as a
    /// capture source; `finish` publishes it as `Proto::reads_self`
    /// so call setup can skip materializing an unread self value.
    self_used: Cell<bool>,
    captures: Vec<String>,
    capture_map: HashMap<String, u16>,
    capture_sources: Vec<CaptureSource>,
}

impl ScopeInfo {
    #[inline]
    fn local_slot(&self, name: &str) -> Option<u16> {
        let names = self.local_names.borrow();
        self.locals_sorted
            .binary_search_by(|&slot| names[slot as usize].as_str().cmp(name))
            .ok()
            .map(|idx| self.locals_sorted[idx])
    }
}

struct ScopeGraph {
    scopes: Vec<ScopeInfo>,
    children: HashMap<(usize, usize), usize>,
}

impl ScopeGraph {
    fn new() -> Self {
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

    fn create_function_scope(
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

    fn child_scope(&self, parent: usize, node_ptr: usize) -> usize {
        self.children[&(parent, node_ptr)]
    }

    fn resolve_name(&mut self, scope_id: usize, name: &str) -> Option<RefTarget> {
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

    fn add_child(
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

    fn analyze_function(&mut self, scope: usize, params: &[Param], body: &[Stmt]) {
        for p in params {
            if let Some(default) = &p.default {
                self.analyze_expr(scope, default);
            }
        }
        self.analyze_block(scope, body);
    }

    fn analyze_block(&mut self, scope: usize, stmts: &[Stmt]) {
        for stmt in stmts {
            self.analyze_stmt(scope, stmt);
        }
    }

    fn analyze_stmt(&mut self, scope: usize, stmt: &Stmt) {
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

    fn analyze_place_target(&mut self, scope: usize, target: &Expr) {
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

    fn analyze_expr(&mut self, scope: usize, expr: &Expr) {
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

    fn analyze_pattern(&mut self, scope: usize, pat: &Pattern) {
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

// ---- compiler -------------------------------------------------------------

fn binary_const_opcode(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Add => OP_ADD_CONST,
        BinaryOp::Sub => OP_SUB_CONST,
        BinaryOp::Mul => OP_MUL_CONST,
        BinaryOp::Div => OP_DIV_CONST,
        BinaryOp::Rem => OP_REM_CONST,
        BinaryOp::Pow => OP_POW_CONST,
        BinaryOp::BitAnd => OP_BITAND_CONST,
        BinaryOp::BitOr => OP_BITOR_CONST,
        BinaryOp::BitXor => OP_BITXOR_CONST,
        BinaryOp::Shl => OP_SHL_CONST,
        BinaryOp::Shr => OP_SHR_CONST,
        BinaryOp::Eq => OP_EQ_CONST,
        BinaryOp::NotEq => OP_NOT_EQ_CONST,
        BinaryOp::Lt => OP_LT_CONST,
        BinaryOp::LtEq => OP_LT_EQ_CONST,
        BinaryOp::Gt => OP_GT_CONST,
        BinaryOp::GtEq => OP_GT_EQ_CONST,
        BinaryOp::In => OP_IN_CONST,
        BinaryOp::And | BinaryOp::Or => return None,
    })
}

fn binary_opcode(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Add => OP_ADD,
        BinaryOp::Sub => OP_SUB,
        BinaryOp::Mul => OP_MUL,
        BinaryOp::Div => OP_DIV,
        BinaryOp::Rem => OP_REM,
        BinaryOp::Pow => OP_POW,
        BinaryOp::BitAnd => OP_BITAND,
        BinaryOp::BitOr => OP_BITOR,
        BinaryOp::BitXor => OP_BITXOR,
        BinaryOp::Shl => OP_SHL,
        BinaryOp::Shr => OP_SHR,
        BinaryOp::Eq => OP_EQ,
        BinaryOp::NotEq => OP_NOT_EQ,
        BinaryOp::Lt => OP_LT,
        BinaryOp::LtEq => OP_LT_EQ,
        BinaryOp::Gt => OP_GT,
        BinaryOp::GtEq => OP_GT_EQ,
        BinaryOp::In => OP_IN,
        BinaryOp::And | BinaryOp::Or => return None,
    })
}

#[derive(Clone, Copy)]
enum JumpKind {
    Jump24,
    LoopJump24,
    Reg16(u32),
    AbsFalse,
    AbsBound,
}

struct JumpFixup {
    pos: usize,
    label: usize,
    kind: JumpKind,
}

struct CForMeta {
    done_label: usize,
    target_slot: Option<u16>,
    target_global: Option<u16>,
    loop_label: Option<usize>,
    backedge_safepoint: bool,
    clear_base: Option<u16>,
    clear_end: u16,
}

struct CRangeCheck {
    reg: u16,
    bound: u16,
    low_line: u32,
    high_line: u32,
}

struct CRangeBranch {
    checks: Vec<CRangeCheck>,
    jump_if_true: bool,
    target_label: usize,
}

struct CIndex2Branch {
    index: Index2Meta,
    jump_if_true: bool,
    target_label: usize,
}

struct CIndex2Cmp {
    index: Index2Meta,
    op: BinaryOp,
    rhs_const: u32,
    jump_if_true: bool,
    target_label: usize,
}

struct CIndexPairRange {
    first_dest: u16,
    second_dest: u16,
    first: IndexBinaryConstMeta,
    second: IndexBinaryConstMeta,
    checks: Vec<RangeCheck>,
    jump_if_true: bool,
    target_label: usize,
}

struct CLengthBranch {
    arg: ArgSource,
    call_line: u32,
    jump_if_true: bool,
    target_label: usize,
}

struct CCmpBranch {
    op: BinaryOp,
    lhs: CmpLhs,
    rhs: CmpRhs,
    jump_if_true: bool,
    target_label: usize,
}

struct CPatternBranch {
    target_label: usize,
    read_line: u32,
}

#[derive(Clone, Copy)]
enum MatchSink {
    Reg(u16),
    Return(usize),
}

struct MatchHeadState {
    path_regs: HashMap<Vec<String>, u16>,
    resolved: HashMap<(Vec<String>, String, Vec<String>), u16>,
    last_resolve: Option<(Vec<String>, usize)>,
}

#[derive(Clone, Copy)]
struct CFinallyOuter {
    try_id: u16,
    finally_label: usize,
}

struct CFinallyMeta {
    try_id: u16,
    after_label: usize,
    outer: Option<CFinallyOuter>,
    outer_jump: Option<CFinallyOuter>,
    break_target: Option<usize>,
    continue_target: Option<usize>,
}

struct CHandler {
    start: u32,
    end: u32,
    target_label: usize,
    action: HandlerAction,
    waterline: u16,
}

#[derive(Clone)]
struct FinallyCtx {
    try_id: u16,
    finally_label: usize,
}

#[derive(Clone, Copy)]
struct ForContinueCtx {
    next_op: u8,
    base: u16,
    target_slot: Option<u16>,
    target_global: Option<u16>,
    done_label: usize,
    loop_label: usize,
}

struct LoopCtx {
    break_label: usize,
    continue_label: usize,
    finally_depth: usize,
    for_continue: Option<ForContinueCtx>,
}

struct FnCompiler<'a> {
    graph: &'a ScopeGraph,
    scope_id: usize,
    /// Parameter and self slots bound on frame entry; direct calls through
    /// them cannot observe an uninitialized read in function body code.
    direct_call_locals: Vec<u16>,
    safe_locals_ready: bool,
    module: &'a ModuleContext,
    base_proto_id: usize,
    protos: &'a mut Vec<Option<Proto>>,
    is_function: bool,
    is_async: bool,
    flow_line_zero: bool,
    has_repl_result: bool,

    code: Vec<u32>,
    raw_lines: Vec<u32>,
    labels: Vec<Option<u32>>,
    /// Placed-label positions by multiplicity: position -> number of
    /// labels in `labels` currently placed there. Mirrors the `Some`
    /// entries of `labels` exactly (updated in `place_label`, the only
    /// writer of placed entries) so `emit` can test for a label at the
    /// code end in O(1) instead of scanning every label.
    placed_label_positions: HashMap<u32, u32>,
    fixups: Vec<JumpFixup>,
    constants: Vec<Value>,
    /// Hash index into `constants` by canonical key (see `ConstKey`).
    /// The vector stays in first-encounter order; the index only speeds
    /// lookup and is dropped with the compiler in `finish`.
    const_index: HashMap<ConstKey, u32>,
    names: Vec<String>,
    /// Hash index into `names`; the vector stays in first-encounter order.
    name_index: HashMap<String, u32>,
    cmp_branches: Vec<CCmpBranch>,
    range_branches: Vec<CRangeBranch>,
    index2s: Vec<Index2Meta>,
    index2_branches: Vec<CIndex2Branch>,
    index2_cmps: Vec<CIndex2Cmp>,
    index_pair_ranges: Vec<CIndexPairRange>,
    length_branches: Vec<CLengthBranch>,
    pattern_branches: Vec<CPatternBranch>,
    compound_globals: Vec<CompoundGlobalMeta>,
    bind_locals: Vec<BindLocalsMeta>,
    calls: Vec<CallMeta>,
    methods: Vec<MethodMeta>,
    assigns: Vec<AssignMeta>,
    constructs: Vec<ConstructMeta>,
    prepares: Vec<Rc<str>>,
    slices: Vec<SliceMeta>,
    formats: Vec<FormatMeta>,
    attr_paths: Vec<AttrPathMeta>,
    index_computed: Vec<IndexComputedMeta>,
    index_binary_const: Vec<IndexBinaryConstMeta>,
    binary_srcs: Vec<BinarySrcMeta>,
    raises: Vec<RaiseMeta>,
    patterns: Vec<PatternDesc>,
    variant_heads: Vec<VariantHeadMeta>,
    for_metas: Vec<CForMeta>,
    finally_metas: Vec<CFinallyMeta>,
    handlers: Vec<CHandler>,
    children: Vec<usize>,
    try_count: u16,

    next_reg: u32,
    max_regs: u32,
    stmt_used_temp: bool,
    /// Highest temp register (exclusive, i.e. peak `next_reg`) allocated
    /// since the innermost enclosing `compile_stmt` started (#152).
    /// Saved/restored around nested statements exactly like
    /// `stmt_used_temp`, and merged upward on exit, so at a statement
    /// boundary it is the precise exclusive end of the range that
    /// statement could have written. Every temp write destination in
    /// this compiler comes from `alloc_temp`/`alloc_temps` (the only
    /// places `next_reg` advances), so tracking the allocator peak is
    /// tracking the written range.
    stmt_temp_high: u32,
    /// Number of enclosing `compile_stmt` frames (0 at a function/root
    /// body). Gates the clear-range floor in `compile_stmt`: only a
    /// statement nested inside another statement inherits the
    /// enclosing statement's header writes as its clear floor.
    stmt_nesting: u32,
    /// Allocator peak reached by parameter-default expressions in
    /// `compile_function`, evaluated outside any `compile_stmt` (#152
    /// F1). Those internal temps are real writes above `local_count`
    /// that no statement boundary inside the defaults clears, so the
    /// first body statement(s) floor their clears at this peak —
    /// exactly the slots the legacy clear-to-frame-end dropped at the
    /// first falling boundary. Consumed when a root-level statement's
    /// own wrapper clear emits (the only boundary guaranteed on every
    /// fallthrough path); `None` when defaults wrote no temp (all
    /// defaults const or bound-skipped at compile time).
    pre_body_clear_floor: Option<u32>,
    long_jumps: bool,
    root_flow_line: usize,
    loops: Vec<LoopCtx>,
    /// Last emitted instruction if it is a compact single-word
    /// CLEAR_TEMPS: (word position, temp base, exclusive clear end).
    /// Used to fuse a loop-body statement-end clear into the bottom
    /// loop-next op.
    trailing_clear: Option<(usize, u16, u16)>,
    finally_stack: Vec<FinallyCtx>,
    /// Loop-stack depths at entry to each `finally` body currently
    /// being compiled: a `continue` compiled at the recorded depth
    /// belongs to that finally (and overrides pending cancellation,
    /// SPEC 6.7), so it stays a plain jump, not a loop safepoint.
    finally_body_loop_depths: Vec<usize>,
}

fn compile_proto(
    graph: &ScopeGraph,
    scope_id: usize,
    name: Option<&str>,
    params: &[Param],
    body: &[Stmt],
    is_async: bool,
    module: &ModuleContext,
    options: RootOptions,
    base_proto_id: usize,
    protos: &mut Vec<Option<Proto>>,
) -> IResult<usize> {
    let scope = &graph.scopes[scope_id];
    let is_function = scope.is_function;
    let local_count = if is_function {
        scope.local_names.borrow().len() as u16
    } else if options.repl_result {
        1
    } else {
        0
    };
    let mut local_names: Vec<String> = if options.repl_result && !is_function {
        vec!["<result>".to_string()]
    } else {
        Vec::new()
    };
    let param_metas: Vec<ParamMeta> = params
        .iter()
        .map(|p| ParamMeta {
            name: p.name.clone(),
            slot: scope.local_slot(&p.name).expect("param is a local"),
            has_default: p.default.is_some(),
        })
        .collect();
    let node_est = scope.node_count;
    let capacity = (node_est * 2 + 8).min(2048);
    let local_id = protos.len();
    protos.push(None);
    let mut direct_call_locals: Vec<u16> = param_metas.iter().map(|p| p.slot).collect();
    if let Some(slot) = scope.self_slot {
        if !direct_call_locals.contains(&slot) {
            direct_call_locals.push(slot);
        }
    }
    let mut c = FnCompiler {
        graph,
        scope_id,
        direct_call_locals,
        safe_locals_ready: false,
        module,
        base_proto_id,
        protos,
        is_function,
        is_async,
        flow_line_zero: options.flow_line_zero,
        has_repl_result: options.repl_result,
        code: Vec::with_capacity(capacity.min(2048)),
        raw_lines: Vec::with_capacity(capacity.min(2048)),
        labels: Vec::with_capacity((node_est / 16).max(2)),
        placed_label_positions: HashMap::with_capacity((node_est / 16).max(2)),
        fixups: Vec::with_capacity((node_est / 16).max(2)),
        constants: Vec::with_capacity((node_est / 8).max(4)),
        const_index: HashMap::with_capacity((node_est / 8).max(4)),
        names: Vec::with_capacity((node_est / 32).max(1)),
        name_index: HashMap::with_capacity((node_est / 32).max(1)),
        cmp_branches: Vec::new(),
        range_branches: Vec::new(),
        index2s: Vec::new(),
        index2_branches: Vec::new(),
        index2_cmps: Vec::new(),
        index_pair_ranges: Vec::new(),
        length_branches: Vec::new(),
        pattern_branches: Vec::new(),
        compound_globals: Vec::new(),
        bind_locals: Vec::new(),
        calls: Vec::with_capacity((node_est / 10).max(1)),
        methods: Vec::new(),
        assigns: Vec::with_capacity((node_est / 32).max(1)),
        constructs: Vec::with_capacity((node_est / 16).max(1)),
        prepares: Vec::with_capacity((node_est / 16).max(1)),
        slices: Vec::with_capacity((node_est / 16).max(1)),
        formats: Vec::with_capacity((node_est / 16).max(1)),
        attr_paths: Vec::new(),
        index_computed: Vec::new(),
        index_binary_const: Vec::new(),
        binary_srcs: Vec::new(),
        raises: Vec::new(),
        patterns: Vec::with_capacity((node_est / 16).max(1)),
        variant_heads: Vec::new(),
        for_metas: Vec::new(),
        finally_metas: Vec::new(),
        handlers: Vec::new(),
        children: Vec::new(),
        try_count: 0,
        next_reg: local_count as u32,
        max_regs: (local_count as u32).max(1),
        stmt_used_temp: false,
        stmt_temp_high: local_count as u32,
        stmt_nesting: 0,
        pre_body_clear_floor: None,
        long_jumps: node_est > 2000,
        root_flow_line: 0,
        loops: Vec::new(),
        trailing_clear: None,
        finally_stack: Vec::new(),
        finally_body_loop_depths: Vec::new(),
    };
    if is_function {
        c.compile_function(params, body)?;
        local_names = std::mem::take(&mut *scope.local_names.borrow_mut());
    } else {
        c.compile_root(body)?;
    }
    let proto = c.finish(name, local_count, local_names, param_metas, scope)?;
    protos[local_id] = Some(proto);
    Ok(local_id)
}

impl<'a> FnCompiler<'a> {
    // ---- low-level emission ------------------------------------------------

    #[inline]
    fn add_label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }

    #[inline]
    fn place_label(&mut self, label: usize) {
        let pos = self.code.len() as u32;
        if let Some(old) = self.labels[label].replace(pos) {
            // Re-placing replaces the old entry in `labels`; drop that
            // position unless another label is placed there too.
            let stale = match self.placed_label_positions.get_mut(&old) {
                Some(count) => {
                    *count -= 1;
                    *count == 0
                }
                None => false,
            };
            if stale {
                self.placed_label_positions.remove(&old);
            }
        }
        *self.placed_label_positions.entry(pos).or_insert(0) += 1;
    }

    #[inline]
    fn push_word(&mut self, word: u32, line: usize) {
        self.code.push(word);
        self.raw_lines.push(line as u32);
        self.trailing_clear = None;
    }

    #[inline]
    fn emit(&mut self, op: u8, a: u32, b: u32, c: u32, line: usize) {
        // CLEAR_TEMPS carries base in `a` and the exclusive clear end
        // in `b` (0 = frame end, only from hand-built words). The
        // compact path requires both to fit a byte; wider ranges take
        // the generic WIDE path below and are never merged/fused.
        if op == OP_CLEAR_TEMPS && a <= 0xFF && b <= 0xFF && c == 0 {
            let len = self.code.len();
            if len > 0 {
                // Fold only when the previous instruction is a trailing
                // compact clear. `trailing_clear` is the exact record
                // of that (every other push path clears it, and WIDE
                // clears — possible now that the end can exceed a byte
                // — never set it), so no word-pattern guessing is
                // needed to tell a compact clear from the tail of a
                // WIDE instruction.
                let label_at_end = self.placed_label_positions.contains_key(&(len as u32));
                if let Some((pos, last_base, last_end)) = self.trailing_clear {
                    if pos == len - 1 && !label_at_end {
                        // Two back-to-back clears with no writes between
                        // are their union: smallest base, largest end
                        // (an unbounded 0 end stays unbounded).
                        let merged_base = (last_base as u32).min(a);
                        let merged_end = if last_end == 0 || b == 0 {
                            0
                        } else {
                            (last_end as u32).max(b)
                        };
                        self.code[len - 1] = compact_word(OP_CLEAR_TEMPS, merged_base, merged_end, 0);
                        self.trailing_clear = Some((pos, merged_base as u16, merged_end as u16));
                        return;
                    }
                }
            }
            self.code.push(compact_word(op, a, b, 0));
            self.raw_lines.push(line as u32);
            self.trailing_clear = Some((self.code.len() - 1, a as u16, b as u16));
            return;
        }
        self.trailing_clear = None;
        if a <= 0xFF && b <= 0xFF && c <= 0xFF {
            self.push_word(compact_word(op, a, b, c), line);
            return;
        }
        let vals = [a, b, c];
        for (i, v) in vals.iter().enumerate() {
            if *v > 0xFF {
                self.push_word(wide_prefix(i as u32), line);
                self.push_word(*v, line);
            }
        }
        let ca = if a > 0xFF { 0 } else { a };
        let cb = if b > 0xFF { 0 } else { b };
        let cc = if c > 0xFF { 0 } else { c };
        self.push_word(compact_word(op, ca, cb, cc), line);
    }

    /// Remove a trailing compact CLEAR_TEMPS and return its
    /// `(base, exclusive end)` range so the loop bottom op can perform
    /// the same clear + statement-boundary safepoint in the same
    /// dispatch. Any label pinned to that word now targets the
    /// replacement instruction (which clears identically).
    fn take_trailing_clear(&mut self) -> Option<(u16, u16)> {
        let (pos, base, end) = self.trailing_clear?;
        if pos + 1 != self.code.len() {
            return None;
        }
        self.code.pop();
        self.raw_lines.pop();
        self.trailing_clear = None;
        Some((base, end))
    }

    fn emit_jump(&mut self, label: usize, line: usize) {
        let pos = self.code.len();
        self.push_word(OP_JUMP as u32, line);
        self.fixups.push(JumpFixup { pos, label, kind: JumpKind::Jump24 });
    }

    /// Loop back-edge jump (loop-body end and direct `continue` to the
    /// header): the VM's cancellation safepoint (SPEC 6.7). Internal
    /// compiler jumps (finally dispatch routing, `continue` inside a
    /// `finally`) stay plain `OP_JUMP` so they never safepoint.
    fn emit_loop_jump(&mut self, label: usize, line: usize) {
        let pos = self.code.len();
        self.push_word(OP_LOOP_JUMP as u32, line);
        self.fixups.push(JumpFixup { pos, label, kind: JumpKind::LoopJump24 });
    }

    fn emit_wide_a_prefix(&mut self, value: u32, line: usize) {
        if value > 0xFF {
            self.push_word(wide_prefix(0), line);
            self.push_word(value, line);
        }
    }

    /// Lower a condition expression directly to conditional branches,
    /// short-circuiting and/or without materializing booleans.
    fn compile_jump_if_false(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
    ) -> IResult<()> {
        if let Some(value) = try_const_eval(expr) {
            if !value.truthy() {
                self.emit_jump(target, line);
            }
            return Ok(());
        }
        if self.try_compile_range_chain(shared, expr, target, line, false)? {
            return Ok(());
        }
        if self.try_compile_index2_jump(shared, expr, target, false)? {
            return Ok(());
        }
        match &expr.kind {
            ExprKind::Paren(inner) => return self.compile_jump_if_false(shared, inner, target, line),
            ExprKind::Binary(BinaryOp::And, left, right) => {
                self.compile_jump_if_false(shared, left, target, line)?;
                return self.compile_jump_if_false(shared, right, target, line);
            }
            ExprKind::Binary(BinaryOp::Or, left, right) => {
                let skip = self.add_label();
                self.compile_jump_if_true(shared, left, skip, line)?;
                self.compile_jump_if_false(shared, right, target, line)?;
                self.place_label(skip);
                return Ok(());
            }
            ExprKind::Unary(UnaryOp::Not, inner) => {
                return self.compile_jump_if_true(shared, inner, target, line);
            }
            ExprKind::Binary(op, left, right) => {
                return self.compile_cmp_branch(shared, *op, left, right, target, false, expr.line);
            }
            _ => {}
        }
        let mark = self.next_reg;
        let v = self.compile_operand(shared, expr)?;
        self.emit_jump_if_false(v, target, line);
        self.release_to(mark);
        Ok(())
    }

    fn compile_jump_if_true(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
    ) -> IResult<()> {
        if let Some(value) = try_const_eval(expr) {
            if value.truthy() {
                self.emit_jump(target, line);
            }
            return Ok(());
        }
        if self.try_compile_range_chain(shared, expr, target, line, true)? {
            return Ok(());
        }
        if self.try_compile_index2_jump(shared, expr, target, true)? {
            return Ok(());
        }
        match &expr.kind {
            ExprKind::Paren(inner) => return self.compile_jump_if_true(shared, inner, target, line),
            ExprKind::Binary(BinaryOp::And, left, right) => {
                let done = self.add_label();
                self.compile_jump_if_false(shared, left, done, line)?;
                self.compile_jump_if_true(shared, right, target, line)?;
                self.place_label(done);
                return Ok(());
            }
            ExprKind::Binary(BinaryOp::Or, left, right) => {
                self.compile_jump_if_true(shared, left, target, line)?;
                return self.compile_jump_if_true(shared, right, target, line);
            }
            ExprKind::Unary(UnaryOp::Not, inner) => {
                return self.compile_jump_if_false(shared, inner, target, line);
            }
            ExprKind::Binary(op, left, right) => {
                return self.compile_cmp_branch(shared, *op, left, right, target, true, expr.line);
            }
            _ => {}
        }
        let mark = self.next_reg;
        let v = self.compile_operand(shared, expr)?;
        let skip = self.add_label();
        self.emit_jump_if_false(v, skip, line);
        self.emit_jump(target, line);
        self.place_label(skip);
        self.release_to(mark);
        Ok(())
    }

    fn try_compile_index2_jump(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        jump_if_true: bool,
    ) -> IResult<bool> {
        let Some((base, idx1, inner, inner_line)) = self.nested_index_info(shared, expr) else {
            return Ok(false);
        };
        let mark = self.next_reg;
        let obj = self.compile_operand(shared, base)?;
        let outer = self.compile_operand(shared, idx1)?;
        let idx = self.index2_branches.len();
        self.index2_branches.push(CIndex2Branch {
            index: Index2Meta { obj, outer, inner, inner_line },
            jump_if_true,
            target_label: target,
        });
        self.emit(OP_JUMP_IF_INDEX2, idx as u32, 0, 0, expr.line);
        self.release_to(mark);
        Ok(true)
    }

    fn try_compile_index2_cmp_branch(
        &mut self,
        shared: &SharedCtx<'_>,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        target: usize,
        jump_if_true: bool,
        line: usize,
    ) -> IResult<bool> {
        let Some((base, idx1, inner, inner_line)) = self.nested_index_info(shared, left) else {
            return Ok(false);
        };
        let Some(rhs_val) = try_const_eval(right) else {
            return Ok(false);
        };
        let mark = self.next_reg;
        let obj = self.compile_operand(shared, base)?;
        let outer = self.compile_operand(shared, idx1)?;
        let rhs_const = self.add_const(rhs_val);
        let idx = self.index2_cmps.len();
        self.index2_cmps.push(CIndex2Cmp {
            index: Index2Meta { obj, outer, inner, inner_line },
            op,
            rhs_const,
            jump_if_true,
            target_label: target,
        });
        self.emit(OP_JUMP_IF_CMP_INDEX2, idx as u32, 0, 0, line);
        self.release_to(mark);
        Ok(true)
    }

    /// Fuse an OR-chain of `x < 0` / `x >= bound` local comparisons
    /// (e.g. grid_bfs's bounds check) into one range-chain branch.
    /// Only pure local/constant operands are accepted; anything else
    /// falls back to the generic short-circuit lowering unchanged.
    fn try_compile_range_chain(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
        jump_if_true: bool,
    ) -> IResult<bool> {
        if !matches!(&expr.kind, ExprKind::Binary(BinaryOp::Or, _, _)) {
            return Ok(false);
        }
        fn collect_or<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
            let mut e = e;
            while let ExprKind::Paren(inner) = &e.kind {
                e = inner;
            }
            match &e.kind {
                ExprKind::Binary(BinaryOp::Or, left, right) => {
                    collect_or(left, out);
                    collect_or(right, out);
                }
                _ => out.push(e),
            }
        }
        let mut terms = Vec::new();
        collect_or(expr, &mut terms);
        // (var_slot, low_line, high(bound_slot, high_line))
        let mut groups: Vec<(u16, Option<u32>, Option<(u16, u32)>)> = Vec::new();
        for term in terms {
            let mut t = term;
            while let ExprKind::Paren(inner) = &t.kind {
                t = inner;
            }
            let ExprKind::Binary(op, left, right) = &t.kind else {
                return Ok(false);
            };
            let mut l = left.as_ref();
            while let ExprKind::Paren(inner) = &l.kind {
                l = inner;
            }
            let ExprKind::Var(name) = &l.kind else {
                return Ok(false);
            };
            let Some(slot) = shared.scope.local_slot(name) else {
                return Ok(false);
            };
            let mut r = right.as_ref();
            while let ExprKind::Paren(inner) = &r.kind {
                r = inner;
            }
            let gpos = match groups.iter().position(|g| g.0 == slot) {
                Some(i) => i,
                None => {
                    groups.push((slot, None, None));
                    groups.len() - 1
                }
            };
            match op {
                BinaryOp::Lt => {
                    let Some(Value::Number(Number::Int(0))) = try_const_eval(r) else {
                        return Ok(false);
                    };
                    if groups[gpos].1.is_some() {
                        return Ok(false);
                    }
                    groups[gpos].1 = Some(t.line as u32);
                }
                BinaryOp::GtEq => {
                    let ExprKind::Var(bname) = &r.kind else {
                        return Ok(false);
                    };
                    let Some(bound) = shared.scope.local_slot(bname) else {
                        return Ok(false);
                    };
                    if groups[gpos].2.is_some() {
                        return Ok(false);
                    }
                    groups[gpos].2 = Some((bound, t.line as u32));
                }
                _ => return Ok(false),
            }
        }
        let mut checks = Vec::with_capacity(groups.len());
        for (reg, low, high) in groups {
            let (Some(low_line), Some((bound, high_line))) = (low, high) else {
                return Ok(false);
            };
            checks.push(CRangeCheck { reg, bound, low_line, high_line });
        }
        // Peephole: two immediately preceding INDEX_BINARY_CONST
        // assignments feeding this two-variable range check (e.g.
        // grid_bfs's next_row/next_col + bounds guard) fuse into one
        // INDEX_PAIR_RANGE instruction. Only rewrite when the second
        // word and current end carry no placed labels, so all existing
        // jumps/backedges stay valid.
        if checks.len() == 2 {
            let n = self.code.len();
            if n >= 2 {
                let w1 = self.code[n - 2];
                let w2 = self.code[n - 1];
                let op1 = (w1 & 0xFF) as u8;
                let op2 = (w2 & 0xFF) as u8;
                if op1 == OP_INDEX_BINARY_CONST && op2 == OP_INDEX_BINARY_CONST {
                    let d1 = ((w1 >> 8) & 0xFF) as u16;
                    let m1 = ((w1 >> 16) & 0xFF) as u32;
                    let d2 = ((w2 >> 8) & 0xFF) as u16;
                    let m2 = ((w2 >> 16) & 0xFF) as u32;
                    if checks[0].reg == d1 && checks[1].reg == d2 {
                        let f1 = self.index_binary_const.get(m1 as usize).cloned();
                        let f2 = self.index_binary_const.get(m2 as usize).cloned();
                        if let (Some(f1), Some(f2)) = (f1, f2) {
                            let no_labels = !self.placed_label_positions.contains_key(&((n - 1) as u32))
                                && !self.placed_label_positions.contains_key(&(n as u32));
                            let meta_idx = self.index_pair_ranges.len();
                            if no_labels && meta_idx <= 0xFF {
                                let rc_checks = checks
                                    .iter()
                                    .map(|c| RangeCheck {
                                        reg: c.reg,
                                        bound: c.bound,
                                        low_line: c.low_line,
                                        high_line: c.high_line,
                                    })
                                    .collect();
                                self.code.pop();
                                self.raw_lines.pop();
                                self.code[n - 2] =
                                    compact_word(OP_INDEX_PAIR_RANGE, meta_idx as u32, 0, 0);
                                self.raw_lines[n - 2] = expr.line as u32;
                                self.trailing_clear = None;
                                self.index_pair_ranges.push(CIndexPairRange {
                                    first_dest: d1,
                                    second_dest: d2,
                                    first: f1,
                                    second: f2,
                                    checks: rc_checks,
                                    jump_if_true,
                                    target_label: target,
                                });
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        let idx = self.range_branches.len();
        self.range_branches.push(CRangeBranch { checks, jump_if_true, target_label: target });
        self.emit(OP_JUMP_IF_RANGE_CHAIN, idx as u32, 0, 0, expr.line);
        let _ = line;
        Ok(true)
    }

    /// Lower a comparison directly to a conditional branch, avoiding a
    /// boolean destination register plus a separate JUMP_IF_FALSE/TRUE.
    fn compile_cmp_branch(
        &mut self,
        shared: &SharedCtx<'_>,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        target: usize,
        jump_if_true: bool,
        line: usize,
    ) -> IResult<()> {
        if op == BinaryOp::Gt {
            if let Some((arg_expr, call_line)) = self.builtin_length_arg(shared, left) {
                if let Some(Value::Number(Number::Int(0))) = try_const_eval(right) {
                    let mark = self.next_reg;
                    let arg = if let Some(src) = self.simple_assign_source(shared, arg_expr) {
                        src
                    } else {
                        let r = self.compile_operand(shared, arg_expr)?;
                        ArgSource::Reg(r)
                    };
                    let idx = self.length_branches.len();
                    self.length_branches.push(CLengthBranch {
                        arg,
                        call_line,
                        jump_if_true,
                        target_label: target,
                    });
                    self.emit(OP_JUMP_IF_LENGTH_GT_ZERO, idx as u32, 0, 0, line);
                    self.release_to(mark);
                    return Ok(());
                }
            }
        }
        if self.try_compile_index2_cmp_branch(shared, op, left, right, target, jump_if_true, line)? {
            return Ok(());
        }
        let mark = self.next_reg;
        let mut left_e = left;
        while let ExprKind::Paren(inner) = &left_e.kind {
            left_e = inner;
        }
        let rhs_is_pure = try_const_eval(right).is_some() || {
            let mut e = right;
            while let ExprKind::Paren(inner) = &e.kind {
                e = inner;
            }
            matches!(&e.kind, ExprKind::Var(name) if shared.scope.local_slot(name).is_some())
        };
        let lhs = if rhs_is_pure {
            if let ExprKind::Binary(inner_op, inner_left, inner_right) = &left_e.kind {
                if !matches!(inner_op, BinaryOp::And | BinaryOp::Or) {
                    if let Some(value) = try_const_eval(inner_right) {
                        let reg = self.compile_operand(shared, inner_left)?;
                        let k = self.add_const(value);
                        CmpLhs::BinaryConst {
                            op: *inner_op,
                            reg,
                            k,
                            line: left_e.line as u32,
                        }
                    } else {
                        CmpLhs::Reg(self.compile_operand(shared, left)?)
                    }
                } else {
                    CmpLhs::Reg(self.compile_operand(shared, left)?)
                }
            } else {
                CmpLhs::Reg(self.compile_operand(shared, left)?)
            }
        } else {
            CmpLhs::Reg(self.compile_operand(shared, left)?)
        };
        let rhs = if let Some(value) = try_const_eval(right) {
            CmpRhs::Const(self.add_const(value))
        } else {
            CmpRhs::Reg(self.compile_operand(shared, right)?)
        };
        let idx = self.cmp_branches.len();
        self.cmp_branches.push(CCmpBranch {
            op,
            lhs,
            rhs,
            jump_if_true,
            target_label: target,
        });
        self.emit(OP_JUMP_IF_CMP, idx as u32, 0, 0, line);
        self.release_to(mark);
        Ok(())
    }

    fn emit_jump_if_false(&mut self, reg: u16, label: usize, line: usize) {
        self.emit_wide_a_prefix(reg as u32, line);
        if self.long_jumps {
            let op_pos = self.code.len();
            self.push_word((OP_JUMP_IF_FALSE_ABS as u32) | ((reg as u32 & 0xFF) << 8), line);
            let pos = self.code.len();
            self.push_word(0, line);
            let _ = op_pos;
            self.fixups.push(JumpFixup { pos, label, kind: JumpKind::AbsFalse });
        } else {
            let pos = self.code.len();
            self.push_word((OP_JUMP_IF_FALSE as u32) | ((reg as u32 & 0xFF) << 8), line);
            self.fixups.push(JumpFixup { pos, label, kind: JumpKind::Reg16(reg as u32) });
        }
    }

    fn emit_jump_if_bound(&mut self, param_idx: usize, label: usize, line: usize) {
        self.emit_wide_a_prefix(param_idx as u32, line);
        if self.long_jumps {
            self.push_word((OP_JUMP_IF_BOUND_ABS as u32) | (((param_idx as u32) & 0xFF) << 8), line);
            let pos = self.code.len();
            self.push_word(0, line);
            self.fixups.push(JumpFixup { pos, label, kind: JumpKind::AbsBound });
        } else {
            let pos = self.code.len();
            let idx = (param_idx as u32) & 0xFF;
            self.push_word((OP_JUMP_IF_BOUND as u32) | (idx << 8), line);
            self.fixups.push(JumpFixup { pos, label, kind: JumpKind::Reg16((param_idx as u32) | 0x8000_0000) });
        }
    }

    fn add_const(&mut self, value: Value) -> u32 {
        let key = const_key(&value);
        if let Some(&pos) = self.const_index.get(&key) {
            if same_constant(&self.constants[pos as usize], &value) {
                return pos;
            }
            // The canonical key collided for a value `same_constant`
            // distinguishes (e.g. a container holding NaN, whose nested
            // numbers compare by `Value` equality where NaN != NaN): fall
            // through and append a fresh entry exactly as the linear scan
            // did, replacing the index entry.
        }
        let pos = self.constants.len() as u32;
        self.constants.push(value);
        self.const_index.insert(key, pos);
        pos
    }

    fn add_name(&mut self, name: &str) -> u32 {
        if let Some(&pos) = self.name_index.get(name) {
            return pos;
        }
        let pos = self.names.len() as u32;
        self.names.push(name.to_string());
        self.name_index.insert(name.to_string(), pos);
        pos
    }

    #[inline]
    fn alloc_temp(&mut self) -> u16 {
        self.stmt_used_temp = true;
        let r = self.next_reg;
        self.next_reg += 1;
        if self.next_reg > self.max_regs {
            self.max_regs = self.next_reg;
        }
        if self.next_reg > self.stmt_temp_high {
            self.stmt_temp_high = self.next_reg;
        }
        r as u16
    }

    fn alloc_temps(&mut self, n: usize) -> u16 {
        if n == 0 {
            return self.next_reg as u16;
        }
        self.stmt_used_temp = true;
        let base = self.next_reg;
        self.next_reg += n as u32;
        if self.next_reg > self.max_regs {
            self.max_regs = self.next_reg;
        }
        if self.next_reg > self.stmt_temp_high {
            self.stmt_temp_high = self.next_reg;
        }
        base as u16
    }

    #[inline]
    fn release_to(&mut self, mark: u32) {
        self.next_reg = mark;
    }

    fn load_const(&mut self, dest: u16, value: Value, line: usize) {
        let idx = self.add_const(value);
        self.emit(OP_LOAD_CONST, dest as u32, idx, 0, line);
    }

    fn emit_store_binding(&mut self, shared: &SharedCtx<'_>, name: &str, src: u16, line: usize) -> IResult<()> {
        match shared.bound_target(name)? {
            BindingTarget::Local(slot) => self.emit(OP_STORE_LOCAL, slot as u32, src as u32, 0, line),
            BindingTarget::Global(slot) => self.emit(OP_STORE_GLOBAL, slot as u32, src as u32, 0, line),
            BindingTarget::Imported(n) => {
                let idx = self.raises.len() as u32;
                self.raises.push(RaiseMeta {
                    kind: "immutable".to_string(),
                    message: format!("cannot assign to imported binding '{}'", n),
                });
                self.emit(OP_RAISE, idx, 0, 0, line);
            }
        }
        Ok(())
    }

    /// Compile a read-only expression into either a direct local slot (no
    /// copy) or a freshly allocated temporary register. The caller releases
    /// back to its saved mark after consuming the operand.
    fn compile_operand(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<u16> {
        let mut e = expr;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        if let ExprKind::Var(name) = &e.kind {
            if let Some(slot) = shared.scope.local_slot(name) {
                return Ok(slot);
            }
        }
        let r = self.alloc_temp();
        self.compile_expr(shared, expr, r)?;
        Ok(r)
    }

    /// Classify a pure operand expression into a value source without
    /// emitting instructions. Only literals/constants, locals, captures,
    /// imports, and globals qualify; anything else returns None.
    /// Classify a simple place-assignment operand into an ArgSource
    /// (#179): constants, locals, and captures carry their source line
    /// so runtime resolution preserves exact error line/precedence.
    fn simple_assign_source(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> Option<ArgSource> {
        if let Some(value) = try_const_eval(expr) {
            return Some(ArgSource::Const(self.add_const(value)));
        }
        let mut e = expr;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        if let ExprKind::Var(name) = &e.kind {
            if let Some(slot) = shared.scope.local_slot(name) {
                return Some(ArgSource::Local { slot, line: expr.line as u32 });
            }
            if let Some(idx) = shared.scope.capture_map.get(name) {
                return Some(ArgSource::Capture { idx: *idx, line: expr.line as u32 });
            }
        }
        None
    }

    /// Recognize a nested index `obj[i][j]` where the outer index `j`
    /// is a plain local variable (no instruction/error emitted by
    /// compile_operand), returning the base/index operands and slots.
    fn nested_index_info<'b>(
        &self,
        shared: &SharedCtx<'_>,
        expr: &'b Expr,
    ) -> Option<(&'b Expr, &'b Expr, u16, u32)> {
        let mut e = expr;
        while let ExprKind::Paren(p) = &e.kind {
            e = p;
        }
        let ExprKind::Index(obj, idx2) = &e.kind else { return None };
        let mut inner = obj.as_ref();
        while let ExprKind::Paren(p) = &inner.kind {
            inner = p;
        }
        let ExprKind::Index(base, idx1) = &inner.kind else { return None };
        let mut i2 = idx2.as_ref();
        while let ExprKind::Paren(p) = &i2.kind {
            i2 = p;
        }
        let ExprKind::Var(name) = &i2.kind else { return None };
        let inner_slot = shared.scope.local_slot(name)?;
        Some((base.as_ref(), idx1.as_ref(), inner_slot, inner.line as u32))
    }

    fn simple_value_source(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> Option<ValueSource> {
        if let Some(value) = try_const_eval(expr) {
            return Some(ValueSource::Const(self.add_const(value)));
        }
        let mut e = expr;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        let ExprKind::Var(name) = &e.kind else {
            return None;
        };
        if let Some(slot) = shared.scope.local_slot(name) {
            return Some(ValueSource::Reg(slot));
        }
        if let Some(idx) = shared.scope.capture_map.get(name) {
            return Some(ValueSource::Capture { idx: *idx, line: e.line as u32 });
        }
        if shared.module.imports.contains(name) {
            let name_idx = self.add_name(name);
            return Some(ValueSource::Import { name: name_idx, line: e.line as u32 });
        }
        if let Some(slot) = shared.module.globals.get(name) {
            return Some(ValueSource::Global { slot: *slot, line: e.line as u32 });
        }
        None
    }

    fn emit_binary_src(
        &mut self,
        dest: u16,
        op: BinaryOp,
        lhs: ValueSource,
        rhs: ValueSource,
        rhs_first: bool,
        line: usize,
    ) {
        let meta_idx = self.binary_srcs.len() as u32;
        self.binary_srcs.push(BinarySrcMeta { op, lhs, rhs, rhs_first });
        self.emit(OP_BINARY_SRC, dest as u32, meta_idx, 0, line);
    }

    fn emit_load_name(&mut self, shared: &SharedCtx<'_>, name: &str, dest: u16, line: usize) -> IResult<()> {
        if let Some(slot) = shared.scope.local_slot(name) {
            self.emit(OP_LOAD_LOCAL, dest as u32, slot as u32, 0, line);
            return Ok(());
        }
        if !shared.scope.capture_map.is_empty() {
            if let Some(idx) = shared.scope.capture_map.get(name) {
                self.emit(OP_LOAD_CAPTURE, dest as u32, *idx as u32, 0, line);
                return Ok(());
            }
        }
        if !shared.module.imports.is_empty() && shared.module.imports.contains(name) {
            let n = self.add_name(name);
            self.emit(OP_LOAD_IMPORT, dest as u32, n, 0, line);
            return Ok(());
        }
        if let Some(slot) = shared.module.globals.get(name) {
            self.emit(OP_LOAD_GLOBAL, dest as u32, *slot as u32, 0, line);
            return Ok(());
        }
        if let Some(s) = builtin_static(name) {
            let idx = self.add_const(Value::BuiltinRef(s));
            self.emit(OP_LOAD_CONST, dest as u32, idx, 0, line);
            return Ok(());
        }
        let n = self.add_name(name);
        if shared.module.dynamic {
            self.emit(OP_LOAD_NAME, dest as u32, n, 0, line);
        } else {
            self.emit(OP_LOAD_UNDEFINED, n, 0, 0, line);
        }
        Ok(())
    }

    fn emit_root_ref(&self, shared: &SharedCtx<'_>, name: &str) -> RootRef {
        if let Some(slot) = shared.scope.local_slot(name) {
            RootRef::Local(slot)
        } else if let Some(idx) = shared.scope.capture_map.get(name) {
            RootRef::Capture(*idx)
        } else {
            RootRef::Name(name.to_string())
        }
    }

    // ---- binding/pattern compilation --------------------------------------

    // ---- modules / functions ----------------------------------------------

    fn compile_root(&mut self, stmts: &[Stmt]) -> IResult<()> {
        let graph: &'a ScopeGraph = self.graph;
        let module: &'a ModuleContext = self.module;
        let shared = SharedCtx {
            scope: &graph.scopes[self.scope_id],
            module,
            base_proto_id: self.base_proto_id,
        };
        let mut falls = true;
        for stmt in stmts {
            if !falls {
                break;
            }
            let line = stmt.line;
            self.root_flow_line = line;
            let is_expr = matches!(stmt.kind, StmtKind::Expr(_));
            if self.has_repl_result && is_expr {
                let base = self.next_reg;
                let outer_used = self.stmt_used_temp;
                let outer_high = self.stmt_temp_high;
                self.stmt_used_temp = false;
                self.stmt_temp_high = base;
                if let StmtKind::Expr(expr) = &stmt.kind {
                    self.compile_expr(&shared, expr, 0)?;
                }
                let used = self.stmt_used_temp;
                let high = self.stmt_temp_high;
                self.stmt_used_temp = outer_used || used;
                self.stmt_temp_high = outer_high.max(high);
                if used {
                    self.emit(OP_CLEAR_TEMPS, base, high, 0, line);
                }
                debug_assert_eq!(self.next_reg, base);
                falls = true;
            } else {
                falls = self.compile_stmt(&shared, stmt)?;
                if self.has_repl_result && falls {
                    self.emit(OP_LOAD_NONE, 0, 0, 0, line);
                }
            }
        }
        let last_line = stmts.last().map(|s| s.line).unwrap_or(0);
        if self.has_repl_result {
            if falls {
                let trailing_expr = stmts.last().map(|s| matches!(s.kind, StmtKind::Expr(_))).unwrap_or(false);
                if !trailing_expr {
                    self.emit(OP_LOAD_NONE, 0, 0, 0, last_line);
                }
                self.emit(OP_RETURN, 0, 0, 0, last_line);
            }
        } else if falls {
            self.emit(OP_RETURN_NONE, 0, 0, 0, last_line);
        }
        Ok(())
    }

    fn compile_function(&mut self, params: &[Param], body: &[Stmt]) -> IResult<()> {
        let graph: &'a ScopeGraph = self.graph;
        let module: &'a ModuleContext = self.module;
        let shared = SharedCtx {
            scope: &graph.scopes[self.scope_id],
            module,
            base_proto_id: self.base_proto_id,
        };
        // Temp base for the defaults prologue (== local_count):
        // default-internal temps live at/above here and are tracked
        // in `stmt_temp_high` by the allocators, even though no
        // `compile_stmt` wraps this loop (#152 F1).
        let temp_base = self.next_reg;
        for (idx, param) in params.iter().enumerate() {
            if let Some(default) = &param.default {
                if let Some(value) = try_const_eval(default) {
                    let cidx = self.add_const(value);
                    self.emit(OP_DEFAULT_CONST, idx as u32, cidx, 0, default.line);
                    continue;
                }
                let skip = self.add_label();
                self.emit_jump_if_bound(idx, skip, default.line);
                let slot = shared.scope.local_slot(&param.name).expect("param local");
                self.compile_expr(&shared, default, slot)?;
                self.place_label(skip);
            }
        }
        // Defaults evaluated above wrote temps up to `stmt_temp_high`
        // that no boundary has cleared yet. Floor the body's first
        // emitted root-level clear at that peak (legacy dropped those
        // slots at the first falling statement boundary); const-only
        // defaults never raise the peak, so no floor is recorded.
        if self.stmt_temp_high > temp_base {
            self.pre_body_clear_floor = Some(self.stmt_temp_high);
        }
        self.safe_locals_ready = true;
        let falls = self.compile_block(&shared, body)?;
        if falls {
            let last_line = body.last().map(|s| s.line).unwrap_or(0);
            self.emit(OP_RETURN_NONE, 0, 0, 0, last_line);
        }
        Ok(())
    }

    // ---- statements --------------------------------------------------------

    /// Compile a statement list; returns whether normal execution can fall
    /// through past the list (false when every path terminates).
    fn compile_block(&mut self, shared: &SharedCtx<'_>, stmts: &[Stmt]) -> IResult<bool> {
        let mut falls = true;
        for stmt in stmts {
            if !falls {
                break;
            }
            falls = self.compile_stmt(shared, stmt)?;
        }
        Ok(falls)
    }

    fn compile_stmt(&mut self, shared: &SharedCtx<'_>, stmt: &Stmt) -> IResult<bool> {
        let base = self.next_reg;
        let outer_used = self.stmt_used_temp;
        let outer_high = self.stmt_temp_high;
        // Clear floor (#152): a nested statement must also clear any
        // temps the enclosing construct wrote before this statement
        // started (loop-header range args/iterator intermediates,
        // condition temps, earlier siblings) — the enclosing
        // statement's peak so far bounds exactly those writes, and
        // slots above it were clean at the enclosing statement's
        // entry (inductively: frame init, then each emitted boundary
        // clear). Root/function-body statements have no enclosing
        // header, so their floor is just their own base — except the
        // pre-body floor left by parameter defaults (#152 F1), which
        // applies until a root-level wrapper clear actually emits.
        let at_root = self.stmt_nesting == 0;
        let floor = if self.stmt_nesting > 0 {
            outer_high
        } else {
            self.pre_body_clear_floor.unwrap_or(base)
        };
        self.stmt_nesting += 1;
        self.stmt_used_temp = false;
        // Fold the floor into this statement's peak so nested
        // statements inherit it through their own `outer_high` (a
        // compound body's inner boundaries then also cover header /
        // default temps, as the legacy clear-to-end did).
        self.stmt_temp_high = base.max(floor);
        let falls = self.compile_stmt_inner(shared, stmt)?;
        self.stmt_nesting -= 1;
        let used = self.stmt_used_temp;
        let high = self.stmt_temp_high;
        // Child statements already cleared their own temporaries (or
        // terminated), so only temporaries allocated directly by this
        // statement remain dirty for the parent's fallthrough path.
        // The clear range is `base..end` (#152) where `end` is the
        // allocator peak over the whole statement (nested peaks merge
        // upward on exit), floored at `floor` above — never the
        // frame-wide register count. Slots at or above `end` cannot
        // have been written since the enclosing statement started;
        // slots below `base` are locals/live temps of enclosing
        // statements.
        self.stmt_used_temp = outer_used;
        self.stmt_temp_high = outer_high.max(high);
        debug_assert_eq!(self.next_reg, base, "statement leaked temporaries");
        if falls && used {
            let end = high.max(floor);
            debug_assert!(end > base, "used temp but no allocator peak recorded");
            self.emit(OP_CLEAR_TEMPS, base, end, 0, stmt.line);
            if at_root {
                // This statement's own boundary runs on every
                // fallthrough path and its range covers the pre-body
                // floor, so the floor is discharged. (A descendant-
                // only clear would leave other paths uncovered, so it
                // deliberately does not discharge the floor.)
                self.pre_body_clear_floor = None;
            }
        }
        Ok(falls)
    }

    fn compile_stmt_inner(&mut self, shared: &SharedCtx<'_>, stmt: &Stmt) -> IResult<bool> {
        let line = stmt.line;
        match &stmt.kind {
            StmtKind::Expr(expr) => {
                let mark = self.next_reg;
                let dest = self.alloc_temp();
                self.compile_expr(shared, expr, dest)?;
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::Assign { target, op, value } => {
                self.compile_assign(shared, target, *op, value, line)?;
                return Ok(true);
            }
            StmtKind::If { cond, then_body, else_body } => {
                let mark = self.next_reg;
                let else_label = self.add_label();
                self.compile_jump_if_false(shared, cond, else_label, line)?;
                self.release_to(mark);
                let then_falls = self.compile_block(shared, then_body)?;
                let end_label = self.add_label();
                // With no else body the then branch can simply fall through
                // to the merge point; only a non-empty else needs a jump.
                if then_falls && !else_body.is_empty() {
                    self.emit_jump(end_label, line);
                }
                self.place_label(else_label);
                let else_falls = self.compile_block(shared, else_body)?;
                self.place_label(end_label);
                self.release_to(mark);
                return Ok(then_falls || else_falls);
            }
            StmtKind::While { cond, body } => {
                let mark = self.next_reg;
                let start = self.add_label();
                self.place_label(start);
                let end = self.add_label();
                self.compile_jump_if_false(shared, cond, end, line)?;
                self.release_to(mark);
                self.loops.push(LoopCtx {
                    break_label: end,
                    continue_label: start,
                    finally_depth: self.finally_stack.len(),
                    for_continue: None,
                });
                let body_falls = self.compile_block(shared, body)?;
                self.loops.pop();
                if body_falls {
                    self.emit_loop_jump(start, line);
                }
                self.place_label(end);
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::For { pattern, iter, body } => {
                let mark = self.next_reg;
                let base = self.alloc_temps(4);
                let outer_used = self.stmt_used_temp;
                self.stmt_used_temp = false;
                let range_call = self.builtin_range_call(shared, iter);
                let is_range = range_call.is_some();
                if let Some((range_args, range_line)) = range_call {
                    let arg_base = self.alloc_temps(range_args.len());
                    for (i, arg) in range_args.iter().enumerate() {
                        self.compile_expr(shared, &arg.expr, arg_base + i as u16)?;
                    }
                    self.emit(
                        OP_FOR_RANGE_PREPARE,
                        base as u32,
                        arg_base as u32,
                        range_args.len() as u32,
                        range_line,
                    );
                    // OP_FOR_RANGE_PREPARE consumes the argument registers;
                    // reclaim them before compiling the loop body so body
                    // temporaries start at base+4 and waterlines stay low.
                    self.release_to(base as u32 + 4);
                } else {
                    self.compile_expr(shared, iter, base)?;
                    self.emit(OP_FOR_PREPARE, base as u32, 0, 0, line);
                }
                self.stmt_used_temp = outer_used || self.stmt_used_temp;
                let end = self.add_label();
                let bind_label = self.add_label();
                let next_back_label = self.add_label();
                let next_nosafepoint_label = self.add_label();
                let (direct_slot, direct_global) = if let Some(name) = simple_binding_name(pattern) {
                    match shared.bound_target(name)? {
                        BindingTarget::Local(slot) => (Some(slot), None),
                        BindingTarget::Global(slot) => (None, Some(slot)),
                        BindingTarget::Imported(_) => (None, None),
                    }
                } else {
                    (None, None)
                };
                let next_op = if is_range { OP_FOR_RANGE_NEXT } else { OP_FOR_NEXT };
                // Loop-entry next: fetch the first value and fall into the
                // body; it carries no back-edge safepoint.
                let entry_meta = self.for_metas.len();
                self.for_metas.push(CForMeta {
                    done_label: end,
                    target_slot: direct_slot,
                    target_global: direct_global,
                    loop_label: None,
                    backedge_safepoint: false,
                    clear_base: None,
                    clear_end: 0,
                });
                self.emit(next_op, base as u32, entry_meta as u32, 0, line);
                self.place_label(bind_label);
                if direct_slot.is_none() && direct_global.is_none() {
                    self.compile_loop_binding(shared, pattern, base, line)?;
                }
                self.loops.push(LoopCtx {
                    break_label: end,
                    continue_label: next_nosafepoint_label,
                    finally_depth: self.finally_stack.len(),
                    for_continue: Some(ForContinueCtx {
                        next_op,
                        base: base as u16,
                        target_slot: direct_slot,
                        target_global: direct_global,
                        done_label: end,
                        loop_label: bind_label,
                    }),
                });
                let _body_falls = self.compile_block(shared, body)?;
                self.loops.pop();
                // Bottom next fuses the body-end clear and back-edge
                // cancellation safepoint, then advances and jumps back into
                // the body (or exits at end on exhaustion).
                // No trailing clear => the body's fallthrough path wrote
                // no temp (empty body, or last statement allocated none),
                // so the bottom next carries no clear at all (#152).
                let (clear_base, clear_end) = match self.take_trailing_clear() {
                    Some((base, end)) => (Some(base), end),
                    None => (None, 0),
                };
                let back_meta = self.for_metas.len();
                self.for_metas.push(CForMeta {
                    done_label: end,
                    target_slot: direct_slot,
                    target_global: direct_global,
                    loop_label: Some(bind_label),
                    backedge_safepoint: true,
                    clear_base,
                    clear_end,
                });
                self.place_label(next_back_label);
                self.emit(next_op, base as u32, back_meta as u32, 0, line);
                // Continue target: advance without a cancellation check so a
                // continue lexically inside a finally overrides pending
                // cancellation (SPEC 6.7); other continue paths run their
                // own safepoint (OP_LOOP_JUMP / finally dispatch) before
                // reaching this instruction.
                let nosafe_meta = self.for_metas.len();
                self.for_metas.push(CForMeta {
                    done_label: end,
                    target_slot: direct_slot,
                    target_global: direct_global,
                    loop_label: Some(bind_label),
                    backedge_safepoint: false,
                    clear_base: None,
                    clear_end: 0,
                });
                self.place_label(next_nosafepoint_label);
                self.emit(next_op, base as u32, nosafe_meta as u32, 0, line);
                self.place_label(end);
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::FnDef { name, params, body, is_async } => {
                let mark = self.next_reg;
                let child_id = self.compile_child(shared, stmt as *const Stmt as usize, Some(name.as_str()), params, body, *is_async)?;
                let dest = self.alloc_temp();
                let global_child = (shared.base_proto_id + child_id) as u32;
                self.children.push(global_child as usize);
                self.emit(OP_MAKE_CLOSURE, dest as u32, global_child, 0, line);
                self.emit_store_binding(shared, name, dest, line)?;
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::EnumDecl { name, variants } => {
                let decl = EnumTypeVal::new(
                    name.clone(),
                    variants
                        .iter()
                        .map(|v| EnumVariantVal::new(v.name.clone(), v.fields.clone()))
                        .collect(),
                );
                let mark = self.next_reg;
                let dest = self.alloc_temp();
                self.load_const(dest, Value::EnumType(Rc::new(decl)), line);
                self.emit_store_binding(shared, name, dest, line)?;
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::RecordDecl { name, fields } => {
                let typ = RecordTypeVal::new(name.clone(), fields.clone());
                let mark = self.next_reg;
                let dest = self.alloc_temp();
                self.load_const(dest, Value::RecordType(Rc::new(typ)), line);
                self.emit_store_binding(shared, name, dest, line)?;
                self.release_to(mark);
                return Ok(true);
            }
            StmtKind::Return(expr) => {
                let mark = self.next_reg;
                let flow_line = if self.is_function { line } else { self.root_flow_line };
                if let Some(ctx) = self.finally_stack.last().cloned() {
                    let val_reg = match expr {
                        Some(e) => self.compile_operand(shared, e)?,
                        None => {
                            let r = self.alloc_temp();
                            self.emit(OP_LOAD_NONE, r as u32, 0, 0, line);
                            r
                        }
                    };
                    self.emit(OP_SET_TRY_RETURN, ctx.try_id as u32, val_reg as u32, 0, flow_line);
                    self.emit_jump(ctx.finally_label, flow_line);
                } else if self.is_function {
                    match expr {
                        Some(e) => {
                            let mut norm = e;
                            while let ExprKind::Paren(inner) = &norm.kind {
                                norm = inner;
                            }
                            if let ExprKind::Match { scrutinee, arms } = &norm.kind {
                                self.compile_match_sink(
                                    shared,
                                    scrutinee,
                                    arms,
                                    norm.line,
                                    MatchSink::Return(flow_line),
                                )?;
                            } else {
                                self.emit_return_expr(shared, e, flow_line)?;
                            }
                        }
                        None => {
                            self.emit(OP_RETURN_NONE, 0, 0, 0, flow_line);
                        }
                    }
                } else {
                    // Top-level return: evaluate the operand for errors and
                    // side effects, then raise the flow-return signal.
                    if let Some(e) = expr {
                        let val_reg = self.alloc_temp();
                        self.compile_expr(shared, e, val_reg)?;
                    }
                    self.emit(OP_FLOW_RETURN, 0, 0, 0, flow_line);
                }
                self.release_to(mark);
                return Ok(false);
            }
            StmtKind::Break | StmtKind::Continue => {
                let is_break = matches!(stmt.kind, StmtKind::Break);
                let kind = if is_break {
                    1
                } else if self
                    .finally_body_loop_depths
                    .last()
                    .map(|&depth| self.loops.len() == depth)
                    .unwrap_or(false)
                {
                    // Continue lexically inside a finally body: it
                    // overrides pending cancellation even when it
                    // crosses an outer finally (kind 3 carries that
                    // provenance to the final dispatch).
                    3
                } else {
                    2
                };
                let flow_op = if is_break { OP_FLOW_BREAK } else { OP_FLOW_CONTINUE };
                let flow_line = if self.is_function { line } else { self.root_flow_line };
                let for_continue = self.loops.last().and_then(|l| l.for_continue);
                if let Some(loop_ctx) = self.loops.last() {
                    let crosses = self.finally_stack.len() > loop_ctx.finally_depth;
                    if crosses {
                        let ctx = self.finally_stack.last().cloned().expect("finally ctx");
                        self.emit(OP_SET_TRY_JUMP, ctx.try_id as u32, kind, 0, flow_line);
                        self.emit_jump(ctx.finally_label, flow_line);
                    } else if is_break {
                        self.emit_jump(loop_ctx.break_label, flow_line);
                    } else if self
                        .finally_body_loop_depths
                        .last()
                        .map(|&depth| self.loops.len() == depth)
                        .unwrap_or(false)
                    {
                        // `continue` inside the finally body it belongs
                        // to overrides pending cancellation (SPEC 6.7);
                        // it is not a loop-back-edge safepoint.
                        if let Some(fc) = for_continue {
                            let meta_idx = self.for_metas.len() as u32;
                            self.for_metas.push(CForMeta {
                                done_label: fc.done_label,
                                target_slot: fc.target_slot,
                                target_global: fc.target_global,
                                loop_label: Some(fc.loop_label),
                                backedge_safepoint: false,
                                clear_base: None,
                                clear_end: 0,
                            });
                            self.emit(fc.next_op, fc.base as u32, meta_idx, 0, flow_line);
                        } else {
                            self.emit_jump(loop_ctx.continue_label, flow_line);
                        }
                    } else if let Some(fc) = for_continue {
                        // Advance-and-continue in one dispatch: the next op
                        // performs the back-edge safepoint then advances and
                        // jumps to the body binder/start.
                        let meta_idx = self.for_metas.len() as u32;
                        self.for_metas.push(CForMeta {
                            done_label: fc.done_label,
                            target_slot: fc.target_slot,
                            target_global: fc.target_global,
                            loop_label: Some(fc.loop_label),
                            backedge_safepoint: true,
                            clear_base: None,
                            clear_end: 0,
                        });
                        self.emit(fc.next_op, fc.base as u32, meta_idx, 0, flow_line);
                    } else {
                        self.emit_loop_jump(loop_ctx.continue_label, flow_line);
                    }
                } else if let Some(ctx) = self.finally_stack.last().cloned() {
                    self.emit(OP_SET_TRY_JUMP, ctx.try_id as u32, kind, 0, flow_line);
                    self.emit_jump(ctx.finally_label, flow_line);
                } else {
                    self.emit(flow_op, 0, 0, 0, flow_line);
                }
                return Ok(false);
            }
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                let falls = self.compile_try(shared, try_body, catch_binding.as_deref(), catch_body.as_deref(), finally_body.as_deref(), line)?;
                return Ok(falls);
            }
            StmtKind::Throw(expr) => {
                let mark = self.next_reg;
                let val_reg = self.compile_operand(shared, expr)?;
                self.emit(OP_THROW, val_reg as u32, 0, 0, line);
                self.release_to(mark);
                return Ok(false);
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {
                return Ok(true);
            }
        }
    }

    fn push_pattern(&mut self, desc: PatternDesc) -> u32 {
        self.patterns.push(desc);
        (self.patterns.len() - 1) as u32
    }

    fn compile_destructure_pattern(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<PatternDesc> {
        self.build_bind_pattern(shared, expr)
    }

    /// Compile a for-loop pattern binding. The overwhelmingly common
    /// simple-variable case binds directly with one store instruction;
    /// complex destructuring keeps the generic pattern helper.
    fn compile_loop_binding(
        &mut self,
        shared: &SharedCtx<'_>,
        pattern: &Expr,
        base: u16,
        line: usize,
    ) -> IResult<()> {
        if let Some(name) = simple_binding_name(pattern) {
            return self.emit_store_binding(shared, name, base + 3, line);
        }
        let pat = self.compile_destructure_pattern(shared, pattern)?;
        let pat_idx = self.push_pattern(pat);
        self.emit(OP_BIND_PATTERN, pat_idx, (base + 3) as u32, 0, line);
        Ok(())
    }

    /// Detect `range(...)` calls that resolve unambiguously to the
    /// builtin (not shadowed by locals/captures/imports/globals and not
    /// in a dynamic module): the for loop can then run a counted loop
    /// without materializing the intermediate list. Keyword/arity-error
    /// cases fall back to the ordinary call path to preserve diagnostics.
    fn builtin_range_call<'b>(
        &self,
        shared: &SharedCtx<'_>,
        iter: &'b Expr,
    ) -> Option<(&'b [CallArg], usize)> {
        let mut expr = iter;
        while let ExprKind::Paren(inner) = &expr.kind {
            expr = inner;
        }
        let ExprKind::Call(callee, args) = &expr.kind else {
            return None;
        };
        let mut callee_expr = callee.as_ref();
        while let ExprKind::Paren(inner) = &callee_expr.kind {
            callee_expr = inner;
        }
        let ExprKind::Var(name) = &callee_expr.kind else {
            return None;
        };
        if name != "range" || shared.module.dynamic {
            return None;
        }
        if shared.scope.local_slot("range").is_some()
            || shared.scope.capture_map.contains_key("range")
            || shared.module.imports.contains("range")
            || shared.module.globals.contains_key("range")
            || builtin_static("range") != Some("range")
        {
            return None;
        }
        if args.is_empty() || args.len() > 3 || args.iter().any(|a| a.keyword.is_some()) {
            return None;
        }
        Some((args.as_slice(), expr.line))
    }

    /// Recognize an unshadowed builtin `length(arg)` call with one
    /// positional argument; returns the argument expression and call line.
    fn builtin_length_arg<'b>(
        &self,
        shared: &SharedCtx<'_>,
        expr: &'b Expr,
    ) -> Option<(&'b Expr, u32)> {
        let mut e = expr;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        let ExprKind::Call(callee, args) = &e.kind else {
            return None;
        };
        let mut callee_expr = callee.as_ref();
        while let ExprKind::Paren(inner) = &callee_expr.kind {
            callee_expr = inner;
        }
        let ExprKind::Var(name) = &callee_expr.kind else {
            return None;
        };
        if name != "length" || shared.module.dynamic {
            return None;
        }
        if shared.scope.local_slot("length").is_some()
            || shared.scope.capture_map.contains_key("length")
            || shared.module.imports.contains("length")
            || shared.module.globals.contains_key("length")
            || builtin_static("length") != Some("length")
        {
            return None;
        }
        if args.len() != 1 || args[0].keyword.is_some() {
            return None;
        }
        Some((&args[0].expr, e.line as u32))
    }

    fn flatten_list_bind<'b>(
        &self,
        shared: &SharedCtx<'_>,
        target: &'b Expr,
        value: &'b Expr,
        out: &mut Vec<(u16, &'b Expr)>,
    ) -> bool {
        let mut t = target;
        while let ExprKind::Paren(inner) = &t.kind {
            t = inner;
        }
        let mut v = value;
        while let ExprKind::Paren(inner) = &v.kind {
            v = inner;
        }
        match (&t.kind, &v.kind) {
            (ExprKind::List(ts), ExprKind::List(vs)) if ts.len() == vs.len() => ts
                .iter()
                .zip(vs.iter())
                .all(|(t, v)| self.flatten_list_bind(shared, t, v, out)),
            (ExprKind::Var(name), _) => {
                if let Some(slot) = shared.scope.local_slot(name) {
                    out.push((slot, v));
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn compile_assign(
        &mut self,
        shared: &SharedCtx<'_>,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        line: usize,
    ) -> IResult<()> {
        let mark = self.next_reg;
        if let ExprKind::List(_) = &target.kind {
            // Destructuring a matching list literal into local slots can
            // write each destination directly (no transient list or
            // pattern binding dispatch) when the RHS cannot observe any of
            // the target locals.
            let mut leaves = Vec::new();
            if self.flatten_list_bind(shared, target, value, &mut leaves) {
                let mut targets = Vec::with_capacity(leaves.len());
                for (slot, expr) in leaves {
                    let source = if let Some(rhs_val) = try_const_eval(expr) {
                        ArgSource::Const(self.add_const(rhs_val))
                    } else {
                        let r = self.alloc_temp();
                        self.compile_expr(shared, expr, r)?;
                        ArgSource::Reg(r)
                    };
                    targets.push((slot, source));
                }
                let meta_idx = self.bind_locals.len() as u32;
                self.bind_locals.push(BindLocalsMeta { targets });
                self.emit(OP_BIND_LOCALS, meta_idx, 0, 0, line);
                self.release_to(mark);
                return Ok(());
            }
            let rhs = self.alloc_temp();
            self.compile_expr(shared, value, rhs)?;
            let temp_before = self.next_reg;
            self.compile_bind_list_inline(shared, target, rhs, line)?;
            self.next_reg = temp_before; // inline bind uses no persistent temps
            self.release_to(mark);
            return Ok(());
        }
        if let ExprKind::Var(name) = &target.kind {
            if let BindingTarget::Local(slot) = shared.bound_target(name)? {
                if let Some(bop) = op.binary() {
                    // Evaluate the RHS first (matching the existing order),
                    // then update the local register in place. The VM computes
                    // the binary result before writing the destination, so
                    // dest == left operand is safe.
                    if let Some(rhs_val) = try_const_eval(value) {
                        let cidx = self.add_const(rhs_val);
                        let opcode = binary_const_opcode(bop).expect("compound op is binary");
                        self.emit(opcode, slot as u32, slot as u32, cidx, line);
                    } else if let Some(rhs_src) = self.simple_value_source(shared, value) {
                        match rhs_src {
                            ValueSource::Reg(r) => {
                                let opcode = binary_opcode(bop).expect("compound op is binary");
                                self.emit(opcode, slot as u32, slot as u32, r as u32, line);
                            }
                            other => {
                                self.emit_binary_src(
                                    slot,
                                    bop,
                                    ValueSource::Reg(slot),
                                    other,
                                    true,
                                    line,
                                );
                            }
                        }
                    } else {
                        let rhs = self.compile_operand(shared, value)?;
                        let opcode = binary_opcode(bop).expect("compound op is binary");
                        self.emit(opcode, slot as u32, slot as u32, rhs as u32, line);
                    }
                } else {
                    // Destination-directed: write the value straight into the
                    // local slot instead of temp -> STORE_LOCAL.
                    self.compile_expr(shared, value, slot)?;
                }
                self.release_to(mark);
                return Ok(());
            }
            // Plain self-assignment to a module global (#155): the local
            // path fuses the analogous form into one in-place arithmetic
            // instruction, so mirror it with the fused compound-global
            // instruction when the rhs is a pure deferred read
            // (const/local/capture/global/import). Evaluation order is
            // encoded in the meta (rhs_first=false): the lhs global is
            // read before the rhs read, exactly matching the former
            // BINARY_SRC + STORE_GLOBAL pair for these pure operands,
            // and apply errors keep the binary expression line via the
            // emitted instruction line. A complex rhs (call, index,
            // method, ...) keeps the unfused path below so lhs-before-
            // rhs side effects are preserved exactly. Imported targets
            // never reach here (bound_target resolves imports before
            // globals), and a captured lhs name reads the capture, not
            // the global slot, so it is excluded.
            if op.binary().is_none() && !shared.scope.capture_map.contains_key(name) {
                if let Ok(BindingTarget::Global(slot)) = shared.bound_target(name) {
                    let mut value_e = value;
                    while let ExprKind::Paren(inner) = &value_e.kind {
                        value_e = inner;
                    }
                    if let ExprKind::Binary(bop, lhs, rhs) = &value_e.kind {
                        if !matches!(bop, BinaryOp::And | BinaryOp::Or) {
                            let mut lhs_e = lhs.as_ref();
                            while let ExprKind::Paren(inner) = &lhs_e.kind {
                                lhs_e = inner;
                            }
                            if let ExprKind::Var(lhs_name) = &lhs_e.kind {
                                if lhs_name == name {
                                    if let Some(rhs_src) = self.simple_value_source(shared, rhs) {
                                        let rhs_g = match rhs_src {
                                            ValueSource::Const(k) => GlobalRhs::Const(k),
                                            ValueSource::Reg(r) => GlobalRhs::DirectReg {
                                                reg: r,
                                                line: value_e.line as u32,
                                            },
                                            ValueSource::Capture { idx, line } => {
                                                GlobalRhs::Capture { idx, line }
                                            }
                                            ValueSource::Global { slot: g, line } => {
                                                GlobalRhs::Global { slot: g, line }
                                            }
                                            ValueSource::Import { name: n, line } => {
                                                GlobalRhs::Import { name: n, line }
                                            }
                                        };
                                        let meta_idx = self.compound_globals.len() as u32;
                                        self.compound_globals.push(CompoundGlobalMeta {
                                            slot,
                                            op: *bop,
                                            rhs: rhs_g,
                                            lhs_line: lhs_e.line as u32,
                                            rhs_first: false,
                                        });
                                        self.emit(OP_COMPOUND_GLOBAL, meta_idx, 0, 0, value_e.line);
                                        self.release_to(mark);
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(bop) = op.binary() {
                if let BindingTarget::Global(slot) = shared.bound_target(name)? {
                    // Pure deferred reads (#155) ride inside the fused
                    // instruction (rhs_first=true), preserving the
                    // former temp-load evaluation order and error
                    // precedence; a direct local read keeps the temp
                    // path so its LOAD_LOCAL uninitialized error is
                    // unchanged. Everything else is evaluated into a
                    // temp first, exactly as before.
                    let rhs = if let Some(rhs_val) = try_const_eval(value) {
                        GlobalRhs::Const(self.add_const(rhs_val))
                    } else {
                        match self.simple_value_source(shared, value) {
                            Some(ValueSource::Global { slot: g, line }) => {
                                GlobalRhs::Global { slot: g, line }
                            }
                            Some(ValueSource::Capture { idx, line }) => {
                                GlobalRhs::Capture { idx, line }
                            }
                            Some(ValueSource::Import { name: n, line }) => {
                                GlobalRhs::Import { name: n, line }
                            }
                            _ => {
                                let r = self.alloc_temp();
                                self.compile_expr(shared, value, r)?;
                                GlobalRhs::Reg(r)
                            }
                        }
                    };
                    let meta_idx = self.compound_globals.len() as u32;
                    self.compound_globals.push(CompoundGlobalMeta {
                        slot,
                        op: bop,
                        rhs,
                        lhs_line: line as u32,
                        rhs_first: true,
                    });
                    self.emit(OP_COMPOUND_GLOBAL, meta_idx, 0, 0, line);
                    self.release_to(mark);
                    return Ok(());
                }
                if let Some(rhs_val) = try_const_eval(value) {
                    let old = self.alloc_temp();
                    self.emit_load_name(shared, name, old, line)?;
                    let cidx = self.add_const(rhs_val);
                    let opcode = binary_const_opcode(bop).expect("compound op is binary");
                    self.emit(opcode, old as u32, old as u32, cidx, line);
                    self.emit_store_binding(shared, name, old, line)?;
                    self.release_to(mark);
                    return Ok(());
                }
            }
            let rhs = self.alloc_temp();
            self.compile_expr(shared, value, rhs)?;
            if let Some(bop) = op.binary() {
                let old = self.alloc_temp();
                self.emit_load_name(shared, name, old, line)?;
                let computed = self.alloc_temp();
                let opcode = binary_opcode(bop).expect("compound op is binary");
                self.emit(opcode, computed as u32, old as u32, rhs as u32, line);
                self.emit_store_binding(shared, name, computed, line)?;
            } else {
                self.emit_store_binding(shared, name, rhs, line)?;
            }
            self.release_to(mark);
            return Ok(());
        }
        // Place target: RHS first, then index subexpressions left-to-right.
        // Simple operands lower to metadata sources (#179) so no temp
        // register, LOAD_*, or trailing CLEAR_TEMPS is emitted for them.
        let rhs = if let Some(src) = self.simple_assign_source(shared, value) {
            src
        } else {
            let r = self.alloc_temp();
            self.compile_expr(shared, value, r)?;
            ArgSource::Reg(r)
        };
        let Some((root, raw_segments)) = decompose_place_target(target) else {
            let idx = self.raises.len() as u32;
            self.raises.push(RaiseMeta { kind: "value".to_string(), message: "invalid assignment target".to_string() });
            self.emit(OP_RAISE, idx, 0, 0, line);
            self.release_to(mark);
            return Ok(());
        };
        let mut segments = Vec::with_capacity(raw_segments.len());
        for seg in raw_segments {
            match seg {
                RawSeg::Key(k) => segments.push(SegmentDesc::Key(k.to_string())),
                RawSeg::Index(e) => {
                    if let Some(src) = self.simple_assign_source(shared, e) {
                        segments.push(SegmentDesc::IndexArg(src));
                    } else {
                        let r = self.alloc_temp();
                        self.compile_expr(shared, e, r)?;
                        segments.push(SegmentDesc::Index(r));
                    }
                }
            }
        }
        let place = PlaceDesc { root: self.emit_root_ref(shared, &root), segments };
        let meta_idx = self.assigns.len() as u32;
        self.assigns.push(AssignMeta { rhs, place, op: op.binary() });
        self.emit(OP_ASSIGN_PLACE, meta_idx, 0, 0, line);
        self.release_to(mark);
        Ok(())
    }

    fn compile_bind_list_inline(&mut self, shared: &SharedCtx<'_>, target: &Expr, rhs: u16, line: usize) -> IResult<()> {
        // Destructuring assignment/loop patterns are lowered to a nested
        // PatternDesc list represented by an auxiliary pattern table shape.
        // To keep PatternDesc unchanged, emit a sequence that calls the
        // runtime destructure helper with a side table in proto.pattern_lists.
        let desc = self.build_bind_pattern(shared, target)?;
        let idx = self.push_pattern(desc);
        self.emit(OP_BIND_PATTERN, idx, rhs as u32, 0, line);
        Ok(())
    }

    fn build_bind_pattern(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<PatternDesc> {
        match &expr.kind {
            ExprKind::Paren(inner) => self.build_bind_pattern(shared, inner),
            ExprKind::Var(name) => Ok(PatternDesc::Binding {
                target: shared.bound_target(name)?,
            }),
            ExprKind::List(items) => {
                let mut elems = Vec::with_capacity(items.len());
                for item in items {
                    elems.push(self.build_bind_pattern(shared, item)?);
                }
                Ok(PatternDesc::List(elems))
            }
            _ => Ok(PatternDesc::Invalid),
        }
    }

    // ---- try / finally -----------------------------------------------------

    fn compile_try(
        &mut self,
        shared: &SharedCtx<'_>,
        try_body: &[Stmt],
        catch_binding: Option<&str>,
        catch_body: Option<&[Stmt]>,
        finally_body: Option<&[Stmt]>,
        line: usize,
    ) -> IResult<bool> {
        if finally_body.is_none() {
            let waterline = self.next_reg as u16;
            let try_start = self.code.len() as u32;
            let try_falls = self.compile_block(shared, try_body)?;
            let try_end = self.code.len() as u32;
            let skip = self.add_label();
            if try_falls {
                self.emit_jump(skip, line);
            }
            let catch_label = self.add_label();
            self.place_label(catch_label);
            if let Some(name) = catch_binding {
                self.emit_bind_caught(shared, name, line)?;
            }
            self.emit(OP_CLEAR_CAUGHT, 0, 0, 0, line);
            let catch_falls = if let Some(body) = catch_body {
                self.compile_block(shared, body)?
            } else {
                true
            };
            self.place_label(skip);
            self.handlers.push(CHandler {
                start: try_start,
                end: try_end,
                target_label: catch_label,
                action: HandlerAction::Catch,
                waterline,
            });
            return Ok(try_falls || catch_falls);
        }

        let try_id = self.try_count;
        self.try_count += 1;
        let finally_label = self.add_label();
        let after_label = self.add_label();
        let outer = self.finally_stack.last().map(|c| CFinallyOuter {
            try_id: c.try_id,
            finally_label: c.finally_label,
        });
        let ctx_index = self.finally_stack.len();
        let loop_info = self.loops.last().map(|l| (l.break_label, l.continue_label, l.finally_depth));
        let waterline = self.next_reg as u16;
        self.finally_stack.push(FinallyCtx { try_id, finally_label });

        let try_start = self.code.len() as u32;
        let try_falls = self.compile_block(shared, try_body)?;
        let try_end = self.code.len() as u32;
        if try_falls {
            self.emit(OP_SET_TRY_NORMAL, try_id as u32, 0, 0, line);
            // Without a catch block the finally body immediately follows;
            // otherwise jump over the catch block to reach it.
            if catch_body.is_some() {
                self.emit_jump(finally_label, line);
            }
        }

        let mut catch_range = None;
        let mut catch_falls = false;
        if let Some(body) = catch_body {
            let catch_label = self.add_label();
            self.place_label(catch_label);
            let catch_start = self.code.len() as u32;
            if let Some(name) = catch_binding {
                self.emit_bind_caught(shared, name, line)?;
            }
            self.emit(OP_CLEAR_CAUGHT, 0, 0, 0, line);
            catch_falls = self.compile_block(shared, body)?;
            let catch_end = self.code.len() as u32;
            if catch_falls {
                // The finally body is laid out immediately after the catch
                // block, so normal catch completion falls straight through.
                self.emit(OP_SET_TRY_NORMAL, try_id as u32, 0, 0, line);
            }
            catch_range = Some((catch_start, catch_end, catch_label));
        }

        self.finally_stack.pop();
        self.finally_body_loop_depths.push(self.loops.len());
        self.place_label(finally_label);
        let finally_falls = self.compile_block(shared, finally_body.expect("finally present"))?;
        self.finally_body_loop_depths.pop();

        if finally_falls {
            let target_depth = loop_info.map(|(_, _, d)| d).unwrap_or(0);
            let route_outer_jump = ctx_index > target_depth && outer.is_some();
            let outer_jump = if route_outer_jump { outer } else { None };
            let break_target = if route_outer_jump { None } else { loop_info.map(|(b, _, _)| b) };
            let continue_target = if route_outer_jump { None } else { loop_info.map(|(_, c, _)| c) };
            let meta_idx = self.finally_metas.len() as u32;
            self.finally_metas.push(CFinallyMeta {
                try_id,
                after_label,
                outer,
                outer_jump,
                break_target,
                continue_target,
            });
            self.emit(OP_DISPATCH_FINALLY, meta_idx, 0, 0, line);
        }
        self.place_label(after_label);

        // Handlers: try body -> catch (if present) else finally; catch -> finally.
        if let Some((catch_start, catch_end, catch_label)) = catch_range {
            self.handlers.push(CHandler {
                start: try_start,
                end: try_end,
                target_label: catch_label,
                action: HandlerAction::Catch,
                waterline,
            });
            self.handlers.push(CHandler {
                start: catch_start,
                end: catch_end,
                target_label: finally_label,
                action: HandlerAction::Finally(try_id),
                waterline,
            });
        } else {
            self.handlers.push(CHandler {
                start: try_start,
                end: try_end,
                target_label: finally_label,
                action: HandlerAction::Finally(try_id),
                waterline,
            });
        }
        Ok(finally_falls && (try_falls || catch_falls))
    }

    fn emit_bind_caught(&mut self, shared: &SharedCtx<'_>, name: &str, line: usize) -> IResult<()> {
        match shared.bound_target(name)? {
            BindingTarget::Local(slot) => self.emit(OP_BIND_CAUGHT_LOCAL, slot as u32, 0, 0, line),
            BindingTarget::Global(slot) => self.emit(OP_BIND_CAUGHT_GLOBAL, slot as u32, 0, 0, line),
            BindingTarget::Imported(n) => {
                let idx = self.add_name(&n);
                self.emit(OP_BIND_CAUGHT_IMPORTED, idx, 0, 0, line);
            }
        }
        Ok(())
    }

    // ---- expressions -------------------------------------------------------

    fn compile_expr(&mut self, shared: &SharedCtx<'_>, expr: &Expr, dest: u16) -> IResult<()> {
        let line = expr.line;
        if matches!(&expr.kind, ExprKind::Unary(_, _) | ExprKind::Binary(_, _, _) | ExprKind::Paren(_)) {
            if let Some(value) = try_const_eval(expr) {
                self.load_const(dest, value, line);
                return Ok(());
            }
        }
        match &expr.kind {
            ExprKind::NoneLit => self.emit(OP_LOAD_NONE, dest as u32, 0, 0, line),
            ExprKind::BoolLit(b) => {
                let op = if *b { OP_LOAD_TRUE } else { OP_LOAD_FALSE };
                self.emit(op, dest as u32, 0, 0, line);
            }
            ExprKind::NumberLit(n) => self.load_const(dest, Value::Number(*n), line),
            ExprKind::StrLit(s) => self.load_const(dest, Value::str(s), line),
            ExprKind::BytesLit(data) => self.load_const(dest, Value::bytes(data.clone()), line),
            ExprKind::FormattedString(parts) => {
                let mark = self.next_reg;
                let mut metas = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        FormattedPart::Text(t) => metas.push(FormatPartMeta::Text(t.clone())),
                        FormattedPart::Expr(e) => {
                            let r = self.compile_operand(shared, e)?;
                            metas.push(FormatPartMeta::Reg(r));
                        }
                    }
                }
                let idx = self.formats.len() as u32;
                self.formats.push(FormatMeta::new(metas));
                self.emit(OP_FORMAT, dest as u32, idx, 0, line);
                self.release_to(mark);
            }
            ExprKind::Var(name) => {
                self.emit_load_name(shared, name, dest, line)?;
            }
            ExprKind::Paren(inner) => self.compile_expr(shared, inner, dest)?,
            ExprKind::List(items) => {
                let mark = self.next_reg;
                if items.is_empty() {
                    self.emit(OP_MAKE_LIST, dest as u32, 0, 0, line);
                } else {
                    let base = self.alloc_temps(items.len());
                    for (i, item) in items.iter().enumerate() {
                        self.compile_expr(shared, item, base + i as u16)?;
                    }
                    self.emit(OP_MAKE_LIST, dest as u32, base as u32, items.len() as u32, line);
                }
                self.release_to(mark);
            }
            ExprKind::Map(pairs) => {
                let mark = self.next_reg;
                if pairs.is_empty() {
                    self.emit(OP_MAKE_MAP, dest as u32, 0, 0, line);
                } else {
                    let base = self.alloc_temps(pairs.len() * 2);
                    for (i, (k, v)) in pairs.iter().enumerate() {
                        let kreg = base + (i * 2) as u16;
                        let vreg = kreg + 1;
                        self.compile_expr(shared, k, kreg)?;
                        let key_is_valid_literal = try_const_eval(k)
                            .map(|key| validate_map_key(&key, k.line).is_ok())
                            .unwrap_or(false);
                        if !key_is_valid_literal {
                            self.emit(OP_VALIDATE_MAP_KEY, kreg as u32, 0, 0, k.line);
                        }
                        self.compile_expr(shared, v, vreg)?;
                    }
                    self.emit(OP_MAKE_MAP, dest as u32, base as u32, pairs.len() as u32, line);
                }
                self.release_to(mark);
            }
            ExprKind::Unary(op, operand) => {
                let mark = self.next_reg;
                // Suspension point (SPEC 6.7): the scheduler saves the whole
                // frame segment and resumes at the next instruction once the
                // target task completes.
                let r = self.compile_operand(shared, operand)?;
                let opc = match op {
                    UnaryOp::Neg => OP_UNARY_NEG,
                    UnaryOp::Not => OP_UNARY_NOT,
                    UnaryOp::BitNot => OP_UNARY_BITNOT,
                    UnaryOp::Await => OP_AWAIT,
                };
                self.emit(opc, dest as u32, r as u32, 0, line);
                self.release_to(mark);
            }
            ExprKind::Binary(BinaryOp::And, left, right) => {
                let mark = self.next_reg;
                let l = self.compile_operand(shared, left)?;
                let false_label = self.add_label();
                let end = self.add_label();
                self.emit_jump_if_false(l, false_label, line);
                if is_known_bool_expr(right) {
                    self.compile_expr(shared, right, dest)?;
                } else {
                    let r = self.alloc_temp();
                    self.compile_expr(shared, right, r)?;
                    self.emit(OP_TRUTHY, dest as u32, r as u32, 0, line);
                }
                self.emit_jump(end, line);
                self.place_label(false_label);
                self.emit(OP_LOAD_FALSE, dest as u32, 0, 0, line);
                self.place_label(end);
                self.release_to(mark);
            }
            ExprKind::Binary(BinaryOp::Or, left, right) => {
                let mark = self.next_reg;
                let l = self.compile_operand(shared, left)?;
                let right_label = self.add_label();
                let end = self.add_label();
                self.emit_jump_if_false(l, right_label, line);
                self.emit(OP_LOAD_TRUE, dest as u32, 0, 0, line);
                self.emit_jump(end, line);
                self.place_label(right_label);
                if is_known_bool_expr(right) {
                    self.compile_expr(shared, right, dest)?;
                } else {
                    let r = self.alloc_temp();
                    self.compile_expr(shared, right, r)?;
                    self.emit(OP_TRUTHY, dest as u32, r as u32, 0, line);
                }
                self.place_label(end);
                self.release_to(mark);
            }
            ExprKind::Binary(op, left, right) => {
                let mark = self.next_reg;
                // Fused `local op container[const]` (e.g. grid_bfs's
                // row + direction[0]): avoid a temp register, its
                // GET_INDEX_CONST, and the statement CLEAR_TEMPS.
                if let ExprKind::Index(obj, idx) = &right.kind {
                    if let Some(idx_val) = try_const_eval(idx) {
                        let lhs_src = self.simple_value_source(shared, left);
                        let obj_src = self.simple_value_source(shared, obj);
                        if let (Some(ValueSource::Reg(lhs_reg)), Some(ValueSource::Reg(obj_reg))) =
                            (lhs_src, obj_src)
                        {
                            let k = self.add_const(idx_val);
                            let meta_idx = self.index_binary_const.len() as u32;
                            self.index_binary_const.push(IndexBinaryConstMeta {
                                op: *op,
                                lhs: lhs_reg,
                                obj: obj_reg,
                                k,
                                inner_line: right.line as u32,
                            });
                            self.emit(OP_INDEX_BINARY_CONST, dest as u32, meta_idx, 0, line);
                            self.release_to(mark);
                            return Ok(());
                        }
                    }
                }
                let right_src = self.simple_value_source(shared, right);
                let left_src = if right_src.is_some() {
                    self.simple_value_source(shared, left)
                } else {
                    None
                };
                match (right_src, left_src) {
                    (Some(ValueSource::Const(cidx)), Some(ValueSource::Reg(l))) => {
                        let opc = binary_const_opcode(*op).expect("short-circuit handled");
                        self.emit(opc, dest as u32, l as u32, cidx, line);
                    }
                    (Some(ValueSource::Const(cidx)), Some(ls)) => {
                        self.emit_binary_src(dest, *op, ls, ValueSource::Const(cidx), false, line);
                    }
                    (Some(ValueSource::Const(cidx)), None) => {
                        let l = self.compile_operand(shared, left)?;
                        let opc = binary_const_opcode(*op).expect("short-circuit handled");
                        self.emit(opc, dest as u32, l as u32, cidx, line);
                    }
                    (Some(ValueSource::Reg(r)), Some(ValueSource::Reg(l))) => {
                        let opc = binary_opcode(*op).expect("short-circuit handled");
                        self.emit(opc, dest as u32, l as u32, r as u32, line);
                    }
                    (Some(ValueSource::Reg(r)), Some(ls)) => {
                        self.emit_binary_src(dest, *op, ls, ValueSource::Reg(r), false, line);
                    }
                    (Some(ValueSource::Reg(r)), None) => {
                        let l = self.compile_operand(shared, left)?;
                        let opc = binary_opcode(*op).expect("short-circuit handled");
                        self.emit(opc, dest as u32, l as u32, r as u32, line);
                    }
                    (Some(rs), Some(ls)) => {
                        self.emit_binary_src(dest, *op, ls, rs, false, line);
                    }
                    (Some(rs), None) => {
                        let l = self.compile_operand(shared, left)?;
                        self.emit_binary_src(dest, *op, ValueSource::Reg(l), rs, false, line);
                    }
                    (None, _) => {
                        let l = self.compile_operand(shared, left)?;
                        let r = self.compile_operand(shared, right)?;
                        let opc = binary_opcode(*op).expect("short-circuit handled");
                        self.emit(opc, dest as u32, l as u32, r as u32, line);
                    }
                }
                self.release_to(mark);
            }
            ExprKind::IfExpr { cond, then_expr, else_expr } => {
                let mark = self.next_reg;
                let else_label = self.add_label();
                let end = self.add_label();
                self.compile_jump_if_false(shared, cond, else_label, line)?;
                self.release_to(mark);
                self.compile_expr(shared, then_expr, dest)?;
                self.emit_jump(end, line);
                self.place_label(else_label);
                self.compile_expr(shared, else_expr, dest)?;
                self.place_label(end);
                self.release_to(mark);
            }
            ExprKind::Index(obj, idx) => {
                if let Some((base, idx1, inner, inner_line)) = self.nested_index_info(shared, expr) {
                    let mark = self.next_reg;
                    let o = self.compile_operand(shared, base)?;
                    let k1 = self.compile_operand(shared, idx1)?;
                    let meta_idx = self.index2s.len() as u32;
                    self.index2s.push(Index2Meta { obj: o, outer: k1, inner, inner_line });
                    self.emit(OP_GET_INDEX2, dest as u32, meta_idx, 0, line);
                    self.release_to(mark);
                    return Ok(());
                }
                let mark = self.next_reg;
                let o = self.compile_operand(shared, obj)?;
                if let Some(value) = try_const_eval(idx) {
                    let cidx = self.add_const(value);
                    self.emit(OP_GET_INDEX_CONST, dest as u32, o as u32, cidx, line);
                } else {
                    let mut idx_e = idx;
                    while let ExprKind::Paren(inner) = &idx_e.kind {
                        idx_e = inner;
                    }
                    let computed = if let ExprKind::Binary(inner_op, inner_left, inner_right) = &idx_e.kind {
                        if !matches!(inner_op, BinaryOp::And | BinaryOp::Or) {
                            try_const_eval(inner_right).map(|value| (*inner_op, inner_left, value))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((inner_op, inner_left, value)) = computed {
                        let lhs = self.compile_operand(shared, inner_left)?;
                        let k = self.add_const(value);
                        let meta_idx = self.index_computed.len() as u32;
                        self.index_computed.push(IndexComputedMeta {
                            op: inner_op,
                            lhs,
                            k,
                            inner_line: idx_e.line as u32,
                        });
                        self.emit(OP_GET_INDEX_COMPUTED, dest as u32, o as u32, meta_idx, line);
                    } else {
                        let i = self.compile_operand(shared, idx)?;
                        self.emit(OP_GET_INDEX, dest as u32, o as u32, i as u32, line);
                    }
                }
                self.release_to(mark);
            }
            ExprKind::Slice { object, start, stop, step } => {
                let mark = self.next_reg;
                let o = self.compile_operand(shared, object)?;
                let eval = |c: &mut Self, e: &Option<Box<Expr>>| -> IResult<Option<SliceBoundMeta>> {
                    match e {
                        Some(e) => {
                            // Constant-foldable bounds (literals and pure
                            // literal arithmetic, #156) go straight into
                            // the constant pool: no temp-register load at
                            // execution and no operand clone. Folding is
                            // exact: try_const_eval only succeeds for
                            // expressions whose runtime evaluation is
                            // pure and cannot fail, so every erroring or
                            // non-constant bound still compiles to a
                            // register operand evaluated in the same
                            // object -> start -> stop -> step order.
                            if let Some(value) = try_const_eval(e) {
                                let idx = c.add_const(value);
                                Ok(Some(SliceBoundMeta::Const(idx)))
                            } else {
                                Ok(Some(SliceBoundMeta::Reg(c.compile_operand(shared, e)?)))
                            }
                        }
                        None => Ok(None),
                    }
                };
                let s = eval(self, start)?;
                let t = eval(self, stop)?;
                let p = eval(self, step)?;
                let idx = self.slices.len() as u32;
                self.slices.push(SliceMeta { start: s, stop: t, step: p });
                self.emit(OP_SLICE, dest as u32, o as u32, idx, line);
                self.release_to(mark);
            }
            ExprKind::Get(obj, name) => {
                let mark = self.next_reg;
                let mut steps = Vec::new();
                let mut cur = expr;
                while let ExprKind::Get(inner, seg) = &cur.kind {
                    steps.push(AttrStep { name: seg.clone(), line: cur.line as u32 });
                    cur = inner;
                }
                if steps.len() >= 2 {
                    let o = self.compile_operand(shared, cur)?;
                    steps.reverse();
                    let idx = self.attr_paths.len() as u32;
                    self.attr_paths.push(AttrPathMeta { steps });
                    self.emit(OP_GET_ATTR_PATH, dest as u32, o as u32, idx, line);
                } else {
                    let o = self.compile_operand(shared, obj)?;
                    let n = self.add_name(name);
                    self.emit(OP_GET_ATTR, dest as u32, o as u32, n, line);
                }
                self.release_to(mark);
            }
            ExprKind::Function { name, params, body, is_async } => {
                let mark = self.next_reg;
                let child_id = self.compile_child(shared, expr as *const Expr as usize, name.as_deref(), params, body, *is_async)?;
                let global_child = (shared.base_proto_id + child_id) as u32;
                self.children.push(global_child as usize);
                self.emit(OP_MAKE_CLOSURE, dest as u32, global_child, 0, line);
                self.release_to(mark);
            }
            ExprKind::Call(callee, args) => {
                if let ExprKind::Get(receiver, method) = &callee.kind {
                    self.compile_method_call(shared, receiver, method, args, line, dest)?;
                } else {
                    self.compile_call(shared, callee, args, line, dest)?;
                }
            }
            ExprKind::Construct { head, fields } => {
                self.compile_construct(shared, head, fields, line, dest)?;
            }
            ExprKind::Match { scrutinee, arms } => {
                self.compile_match(shared, scrutinee, arms, line, dest)?;
            }
        }
        Ok(())
    }

    /// Statically resolved callees whose load is pure and always defined:
    /// builtins and already-bound imports. Locals/captures/globals are left
    /// dynamic so their uninitialized/undefined errors keep exact
    /// left-to-right ordering before argument evaluation.
    fn static_callee(
        &self,
        shared: &SharedCtx<'_>,
        callee: &Expr,
        allow_global: bool,
    ) -> Option<StaticCallee> {
        let mut e = callee;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        let ExprKind::Var(name) = &e.kind else {
            return None;
        };
        if let Some(slot) = shared.scope.local_slot(name) {
            if self.safe_locals_ready && self.direct_call_locals.contains(&slot) {
                return Some(StaticCallee::Local(slot));
            }
            return None;
        }
        if shared.scope.capture_map.contains_key(name) {
            return None;
        }
        if shared.module.imports.contains(name) {
            return Some(StaticCallee::Import(name.clone()));
        }
        if let Some(slot) = shared.module.globals.get(name) {
            if allow_global {
                return Some(StaticCallee::Global(*slot));
            }
            return None;
        }
        builtin_static(name).map(StaticCallee::BuiltinRef)
    }

    fn arg_pure_read(&self, shared: &SharedCtx<'_>, expr: &Expr) -> bool {
        if try_const_eval(expr).is_some() {
            return true;
        }
        let mut e = expr;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        if let ExprKind::Var(name) = &e.kind {
            shared.scope.local_slot(name).is_some()
                || shared.scope.capture_map.contains_key(name)
        } else {
            false
        }
    }

    /// Compile call arguments to compact value sources. Constant expressions
    /// and a trailing plain local/capture read emit no instruction at all;
    /// all other expressions evaluate into temporaries left-to-right.
    fn compile_call_args(
        &mut self,
        shared: &SharedCtx<'_>,
        args: &[CallArg],
        allow_defer_locals: bool,
    ) -> IResult<(Vec<ArgSource>, Vec<(u16, String)>)> {
        let mut sources = Vec::with_capacity(args.len());
        let mut keywords = Vec::new();
        let last = args.len().saturating_sub(1);
        // When every argument is a constant or a direct local/capture read,
        // no argument emits instructions, so deferring all reads to the call
        // preserves evaluation order (including container mutations between
        // arguments) and avoids argument temp copies.
        let all_pure = allow_defer_locals
            && args.iter().all(|arg| self.arg_pure_read(shared, &arg.expr));
        for (i, arg) in args.iter().enumerate() {
            if let Some(k) = &arg.keyword {
                keywords.push((i as u16, k.clone()));
            }
            if let Some(value) = try_const_eval(&arg.expr) {
                sources.push(ArgSource::Const(self.add_const(value)));
                continue;
            }
            if allow_defer_locals && (all_pure || i == last) {
                let mut e = &arg.expr;
                while let ExprKind::Paren(inner) = &e.kind {
                    e = inner;
                }
                if let ExprKind::Var(name) = &e.kind {
                    if let Some(slot) = shared.scope.local_slot(name) {
                        sources.push(ArgSource::Local { slot, line: arg.expr.line as u32 });
                        continue;
                    }
                    if let Some(idx) = shared.scope.capture_map.get(name) {
                        sources.push(ArgSource::Capture { idx: *idx, line: arg.expr.line as u32 });
                        continue;
                    }
                }
            }
            let r = self.alloc_temp();
            self.compile_expr(shared, &arg.expr, r)?;
            sources.push(ArgSource::Reg(r));
        }
        Ok((sources, keywords))
    }

    fn compile_call(&mut self, shared: &SharedCtx<'_>, callee: &Expr, args: &[CallArg], line: usize, dest: u16) -> IResult<()> {
        let mark = self.next_reg;
        let all_pure_args = args.iter().all(|arg| self.arg_pure_read(shared, &arg.expr));
        let callee_src = self.static_callee(shared, callee, all_pure_args);
        let callee_reg = if callee_src.is_some() {
            0
        } else {
            let r = self.alloc_temp();
            self.compile_expr(shared, callee, r)?;
            r
        };
        let (arg_sources, keywords) = self.compile_call_args(shared, args, true)?;
        let meta_idx = self.calls.len() as u32;
        let positional_count = (arg_sources.len() - keywords.len()) as u16;
        let is_static = callee_src.is_some();
        let has_deferred_args = arg_sources
            .iter()
            .any(|a| matches!(a, ArgSource::Local { .. } | ArgSource::Capture { .. }));
        self.calls.push(CallMeta {
            callee: callee_src,
            callee_line: callee.line as u32,
            args: arg_sources,
            has_deferred_args,
            positional_count,
            keywords,
        });
        if is_static {
            self.emit(OP_CALL_STATIC, dest as u32, meta_idx, 0, line);
        } else {
            self.emit(OP_CALL, callee_reg as u32, dest as u32, meta_idx, line);
        }
        self.release_to(mark);
        Ok(())
    }

    fn compile_method_call(
        &mut self,
        shared: &SharedCtx<'_>,
        receiver: &Expr,
        method: &str,
        args: &[CallArg],
        line: usize,
        dest: u16,
    ) -> IResult<()> {
        let mark = self.next_reg;
        let simple_place_receiver = decompose_place_target(receiver)
            .map(|(_, raw)| raw.is_empty())
            .unwrap_or(false);
        let (arg_sources, keywords) = self.compile_call_args(shared, args, simple_place_receiver)?;
        let receiver_meta = if let Some((root, raw)) = decompose_place_target(receiver) {
            let mut segments = Vec::with_capacity(raw.len());
            for seg in raw {
                match seg {
                    RawSeg::Key(k) => segments.push(SegmentDesc::Key(k.to_string())),
                    RawSeg::Index(e) => {
                        let r = self.alloc_temp();
                        self.compile_expr(shared, e, r)?;
                        segments.push(SegmentDesc::Index(r));
                    }
                }
            }
            let place = PlaceDesc { root: self.emit_root_ref(shared, &root), segments };
            MethodReceiver::Place(place)
        } else {
            let r = self.alloc_temp();
            self.compile_expr(shared, receiver, r)?;
            MethodReceiver::Value(r)
        };
        let meta_idx = self.methods.len() as u32;
        // #144: intern the method identity/flags once at compile time;
        // the original name stays for exact diagnostics and for
        // un-interned (module-export/host) dispatch.
        let id = MethodId::from_name(method);
        self.methods.push(MethodMeta {
            method: method.to_string(),
            id,
            flags: id.flags(),
            args: arg_sources,
            keywords,
            receiver: receiver_meta,
        });
        self.emit(OP_METHOD_CALL, dest as u32, meta_idx, 0, line);
        self.release_to(mark);
        Ok(())
    }

    fn compile_construct(
        &mut self,
        shared: &SharedCtx<'_>,
        head: &Expr,
        fields: &[(String, Expr)],
        line: usize,
        dest: u16,
    ) -> IResult<()> {
        let mark = self.next_reg;
        let mut segs: Vec<&str> = Vec::new();
        let is_dotted = !matches!(&head.kind, ExprKind::Var(_))
            && collect_dotted_path_borrowed(head, &mut segs)
            && segs.len() >= 2;
        let head_meta = if is_dotted {
            let prefix_reg = self.alloc_temp();
            let prefix_len = segs.len() - 1;
            self.emit_load_name(shared, segs[0], prefix_reg, line)?;
            for seg in &segs[1..prefix_len] {
                let n = self.add_name(seg);
                self.emit(OP_GET_ATTR, prefix_reg as u32, prefix_reg as u32, n, line);
            }
            let last = segs[prefix_len];
            let flag_reg = self.alloc_temp();
            let prep_idx = self.prepares.len() as u32;
            self.prepares.push(Rc::from(last));
            self.emit(OP_CONSTRUCT_PREPARE, prefix_reg as u32, prep_idx, flag_reg as u32, line);
            ConstructHead::Prepared { reg: prefix_reg, variant: last.to_string(), is_variant_reg: flag_reg }
        } else {
            let r = self.alloc_temp();
            self.compile_expr(shared, head, r)?;
            self.emit(OP_CONSTRUCT_CHECK, r as u32, 0, 0, line);
            ConstructHead::Value(r)
        };
        let field_base = if fields.is_empty() { self.next_reg as u16 } else { self.alloc_temps(fields.len()) };
        let mut fmeta = Vec::with_capacity(fields.len());
        for (i, (fname, fexpr)) in fields.iter().enumerate() {
            let r = field_base + i as u16;
            self.compile_expr(shared, fexpr, r)?;
            fmeta.push((fname.clone(), r));
        }
        let meta_idx = self.constructs.len() as u32;
        self.constructs.push(ConstructMeta { head: head_meta, fields: fmeta });
        self.emit(OP_CONSTRUCT, dest as u32, meta_idx, 0, line);
        self.release_to(mark);
        Ok(())
    }

    fn emit_return_expr(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        flow_line: usize,
    ) -> IResult<()> {
        let mut norm = expr;
        while let ExprKind::Paren(inner) = &norm.kind {
            norm = inner;
        }
        if matches!(norm.kind, ExprKind::NoneLit) {
            self.emit(OP_RETURN_NONE, 0, 0, 0, flow_line);
        } else if let Some(value) = try_const_eval(expr) {
            let idx = self.add_const(value);
            self.emit(OP_RETURN_CONST, idx, 0, 0, flow_line);
        } else {
            let val_reg = self.compile_operand(shared, expr)?;
            self.emit(OP_RETURN, val_reg as u32, 0, 0, flow_line);
        }
        Ok(())
    }

    fn compile_match(
        &mut self,
        shared: &SharedCtx<'_>,
        scrutinee: &Expr,
        arms: &[MatchArm],
        line: usize,
        dest: u16,
    ) -> IResult<()> {
        self.compile_match_sink(shared, scrutinee, arms, line, MatchSink::Reg(dest))
    }

    fn compile_match_sink(
        &mut self,
        shared: &SharedCtx<'_>,
        scrutinee: &Expr,
        arms: &[MatchArm],
        line: usize,
        sink: MatchSink,
    ) -> IResult<()> {
        let mark = self.next_reg;
        let mut direct_scrut = None;
        let mut norm_scrut = scrutinee;
        while let ExprKind::Paren(inner) = &norm_scrut.kind {
            norm_scrut = inner;
        }
        if let ExprKind::Var(name) = &norm_scrut.kind {
            if let Some(slot) = shared.scope.local_slot(name) {
                if self.safe_locals_ready
                    && self.direct_call_locals.contains(&slot)
                    && arms.iter().all(|arm| arm.guard.is_none())
                    && !arms
                        .iter()
                        .any(|arm| self.pattern_binds_slot(shared, &arm.pattern, slot))
                {
                    direct_scrut = Some(slot);
                }
            }
        }
        let scrut_reg = if let Some(slot) = direct_scrut {
            slot
        } else {
            let r = self.alloc_temp();
            self.compile_expr(shared, scrutinee, r)?;
            r
        };
        // Resolve every pattern head and build pattern descriptors before any
        // arm is tested (matching the specified error precedence). Identical
        // variant-head resolutions within one match share a single register.
        let mut head_state = MatchHeadState {
            path_regs: HashMap::new(),
            resolved: HashMap::new(),
            last_resolve: None,
        };
        let mut pat_indices = Vec::with_capacity(arms.len());
        for arm in arms {
            let desc = self.compile_match_pattern(shared, &arm.pattern, scrutinee.line, line, &mut head_state)?;
            pat_indices.push(self.push_pattern(desc));
        }
        let end = self.add_label();
        let mut exhaustive = false;
        for (arm, pat_idx) in arms.iter().zip(pat_indices.into_iter()) {
            if exhaustive {
                break;
            }
            let next = self.add_label();
            let desc = self.patterns[pat_idx as usize].clone();
            let always_matches = matches!(&desc, PatternDesc::Wildcard | PatternDesc::Binding { .. });
            match &desc {
                PatternDesc::Wildcard => {}
                PatternDesc::Binding { target: BindingTarget::Local(slot) } => {
                    // A binding pattern always succeeds; clone the scrutinee
                    // straight into the local instead of running the generic
                    // pattern tester + boolean branch.
                    self.emit(OP_STORE_LOCAL, *slot as u32, scrut_reg as u32, 0, line);
                }
                _ => {
                    let branch_idx = self.pattern_branches.len() as u32;
                    self.pattern_branches.push(CPatternBranch {
                        target_label: next,
                        read_line: scrutinee.line as u32,
                    });
                    self.emit(OP_TEST_PATTERN_JUMP, pat_idx, scrut_reg as u32, branch_idx, line);
                }
            }
            if let Some(guard) = &arm.guard {
                let gmark = self.next_reg;
                self.compile_jump_if_false(shared, guard, next, line)?;
                self.release_to(gmark);
            }
            let body_falls = match (&arm.body, sink) {
                (MatchBody::Expr(e), MatchSink::Reg(dest)) => {
                    self.compile_expr(shared, e, dest)?;
                    true
                }
                (MatchBody::Expr(e), MatchSink::Return(flow_line)) => {
                    self.emit_return_expr(shared, e, flow_line)?;
                    false
                }
                (MatchBody::Block(stmts), MatchSink::Reg(dest)) => {
                    let falls = self.compile_block(shared, stmts)?;
                    if falls {
                        let l = stmts.last().map(|s| s.line).unwrap_or(line);
                        self.emit(OP_LOAD_NONE, dest as u32, 0, 0, l);
                    }
                    falls
                }
                (MatchBody::Block(stmts), MatchSink::Return(flow_line)) => {
                    let falls = self.compile_block(shared, stmts)?;
                    if falls {
                        self.emit(OP_RETURN_NONE, 0, 0, 0, flow_line);
                    }
                    false
                }
            };
            let final_arm = always_matches && arm.guard.is_none();
            if body_falls && !final_arm {
                self.emit_jump(end, line);
            }
            if final_arm {
                exhaustive = true;
            }
            self.place_label(next);
        }
        if !exhaustive {
            self.emit(OP_NO_MATCH, scrut_reg as u32, 0, 0, line);
        }
        self.place_label(end);
        self.release_to(mark);
        Ok(())
    }

    fn pattern_binds_slot(&self, shared: &SharedCtx<'_>, pat: &Pattern, slot: u16) -> bool {
        match pat {
            Pattern::Binding(name) => shared.scope.local_slot(name) == Some(slot),
            Pattern::Variant { fields, .. } => fields
                .iter()
                .any(|(_, sub)| self.pattern_binds_slot(shared, sub, slot)),
            _ => false,
        }
    }

    fn compile_match_pattern(
        &mut self,
        shared: &SharedCtx<'_>,
        pat: &Pattern,
        _scrut_line: usize,
        line: usize,
        head_state: &mut MatchHeadState,
    ) -> IResult<PatternDesc> {
        match pat {
            Pattern::Wildcard => Ok(PatternDesc::Wildcard),
            Pattern::Binding(name) => Ok(PatternDesc::Binding {
                target: shared.bound_target(name)?,
            }),
            Pattern::NoneLit => Ok(PatternDesc::Literal(Value::None)),
            Pattern::BoolLit(b) => Ok(PatternDesc::Literal(Value::Bool(*b))),
            Pattern::NumberLit(n) => Ok(PatternDesc::Literal(Value::Number(*n))),
            Pattern::StrLit(s) => Ok(PatternDesc::Literal(Value::str(s))),
            Pattern::BytesLit(d) => Ok(PatternDesc::Literal(Value::bytes(d.clone()))),
            Pattern::Variant { head, variant, fields } => {
                let field_names: Vec<String> = fields.iter().map(|(n, _)| n.clone()).collect();
                let key = (head.clone(), variant.clone(), field_names.clone());
                let head_reg = if let Some(existing) = head_state.resolved.get(&key) {
                    *existing
                } else {
                    let r = if let Some(existing) = head_state.path_regs.get(head) {
                        *existing
                    } else {
                        let r = self.alloc_temp();
                        self.emit_head_path(shared, head, r, line)?;
                        head_state.path_regs.insert(head.clone(), r);
                        r
                    };
                    let check = VariantCheck { variant: variant.clone(), fields: field_names };
                    let same_path = matches!(&head_state.last_resolve, Some((h, _)) if h == head);
                    if same_path {
                        let (_, meta_idx) = head_state.last_resolve.as_ref().expect("checked");
                        self.variant_heads[*meta_idx].checks.push(check);
                    } else {
                        let meta_idx = self.variant_heads.len();
                        self.variant_heads.push(VariantHeadMeta { checks: vec![check] });
                        self.emit(OP_RESOLVE_VARIANT_HEAD, r as u32, meta_idx as u32, 0, line);
                        head_state.last_resolve = Some((head.clone(), meta_idx));
                    }
                    head_state.resolved.insert(key, r);
                    r
                };
                let mut sub = Vec::with_capacity(fields.len());
                for (fname, subpat) in fields {
                    let d = self.compile_match_pattern(shared, subpat, _scrut_line, line, head_state)?;
                    sub.push((fname.clone(), d));
                }
                Ok(PatternDesc::Variant { head_reg, variant: variant.clone(), fields: sub })
            }
        }
    }

    fn emit_head_path(&mut self, shared: &SharedCtx<'_>, segs: &[String], dest: u16, line: usize) -> IResult<()> {
        self.emit_load_name(shared, &segs[0], dest, line)?;
        for seg in &segs[1..] {
            let n = self.add_name(seg);
            self.emit(OP_GET_ATTR, dest as u32, dest as u32, n, line);
        }
        Ok(())
    }

    // ---- child proto compilation ------------------------------------------

    fn compile_child(
        &mut self,
        shared: &SharedCtx<'_>,
        node_ptr: usize,
        name: Option<&str>,
        params: &[Param],
        body: &[Stmt],
        is_async: bool,
    ) -> IResult<usize> {
        let child_scope = self.graph.child_scope(self.scope_id, node_ptr);
        compile_proto(
            self.graph,
            child_scope,
            name,
            params,
            body,
            is_async,
            shared.module,
            RootOptions { flow_line_zero: false, repl_result: false },
            shared.base_proto_id,
            self.protos,
        )
    }

    // ---- finalization ------------------------------------------------------

    fn finish(
        mut self,
        name: Option<&str>,
        local_count: u16,
        local_names: Vec<String>,
        params: Vec<ParamMeta>,
        scope: &ScopeInfo,
    ) -> IResult<Proto> {
        // Resolve all labels first.
        let label_pos = |labels: &Vec<Option<u32>>, id: usize| -> IResult<u32> {
            labels
                .get(id)
                .and_then(|v| *v)
                .ok_or_else(|| err_kind(0, "value", "internal error: unresolved bytecode label"))
        };
        // Resolve jump fixups.
        for fix in &self.fixups {
            let target = label_pos(&self.labels, fix.label)? as i64;
            let pos = fix.pos as i64;
            let delta = target - pos;
            match fix.kind {
                JumpKind::Jump24 | JumpKind::LoopJump24 => {
                    if delta < -(1 << 23) || delta >= (1 << 23) {
                        return Err(err_kind(0, "value", "internal error: jump out of range"));
                    }
                    let opcode = if matches!(fix.kind, JumpKind::LoopJump24) { OP_LOOP_JUMP } else { OP_JUMP };
                    self.code[fix.pos] = jump_word(opcode, delta as i32);
                }
                JumpKind::Reg16(reg) => {
                    if delta < i16::MIN as i64 || delta > i16::MAX as i64 {
                        return Err(err_kind(0, "value", "internal error: conditional jump out of range"));
                    }
                    if reg & 0x8000_0000 != 0 {
                        let idx = (reg & 0x7FFF_FFFF) as u32;
                        self.code[fix.pos] = reg_jump_word(OP_JUMP_IF_BOUND, idx, delta as i32);
                    } else {
                        self.code[fix.pos] = reg_jump_word(OP_JUMP_IF_FALSE, reg, delta as i32);
                    }
                }
                JumpKind::AbsFalse | JumpKind::AbsBound => {
                    self.code[fix.pos] = target as u32;
                }
            }
        }
        let mut for_metas = Vec::with_capacity(self.for_metas.len());
        for m in &self.for_metas {
            for_metas.push(ForMeta {
                done_ip: label_pos(&self.labels, m.done_label)?,
                target_slot: m.target_slot,
                target_global: m.target_global,
                loop_ip: match m.loop_label {
                    Some(l) => Some(label_pos(&self.labels, l)?),
                    None => None,
                },
                backedge_safepoint: m.backedge_safepoint,
                clear_base: m.clear_base,
                clear_end: m.clear_end,
            });
        }
        let resolve_outer = |o: &Option<CFinallyOuter>| -> IResult<Option<FinallyOuter>> {
            match o {
                None => Ok(None),
                Some(o) => Ok(Some(FinallyOuter {
                    try_id: o.try_id,
                    finally_ip: label_pos(&self.labels, o.finally_label)?,
                })),
            }
        };
        let mut finally_metas = Vec::with_capacity(self.finally_metas.len());
        for m in &self.finally_metas {
            finally_metas.push(FinallyMeta {
                try_id: m.try_id,
                after_ip: label_pos(&self.labels, m.after_label)?,
                outer: resolve_outer(&m.outer)?,
                outer_jump: resolve_outer(&m.outer_jump)?,
                break_target: match m.break_target {
                    Some(l) => Some(label_pos(&self.labels, l)?),
                    None => None,
                },
                continue_target: match m.continue_target {
                    Some(l) => Some(label_pos(&self.labels, l)?),
                    None => None,
                },
            });
        }
        let mut exception_table = Vec::with_capacity(self.handlers.len());
        for h in &self.handlers {
            exception_table.push(ExceptionHandler {
                start: h.start,
                end: h.end,
                target: label_pos(&self.labels, h.target_label)?,
                action: h.action,
                waterline: h.waterline,
            });
        }
        let mut cmp_branches = Vec::with_capacity(self.cmp_branches.len());
        for m in &self.cmp_branches {
            cmp_branches.push(CmpBranchMeta {
                op: m.op,
                lhs: m.lhs,
                rhs: m.rhs,
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut range_branches = Vec::with_capacity(self.range_branches.len());
        for m in &self.range_branches {
            range_branches.push(RangeBranchMeta {
                checks: m.checks.iter().map(|c| RangeCheck {
                    reg: c.reg,
                    bound: c.bound,
                    low_line: c.low_line,
                    high_line: c.high_line,
                }).collect(),
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut index2_branches = Vec::with_capacity(self.index2_branches.len());
        for m in &self.index2_branches {
            index2_branches.push(Index2BranchMeta {
                index: m.index,
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut index2_cmps = Vec::with_capacity(self.index2_cmps.len());
        for m in &self.index2_cmps {
            index2_cmps.push(Index2CmpMeta {
                index: m.index,
                op: m.op,
                rhs_const: m.rhs_const,
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut index_pair_ranges = Vec::with_capacity(self.index_pair_ranges.len());
        for m in &self.index_pair_ranges {
            index_pair_ranges.push(IndexPairRangeMeta {
                first_dest: m.first_dest,
                second_dest: m.second_dest,
                first: m.first.clone(),
                second: m.second.clone(),
                checks: m.checks.clone(),
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut length_branches = Vec::with_capacity(self.length_branches.len());
        for m in &self.length_branches {
            length_branches.push(LengthBranchMeta {
                arg: m.arg,
                call_line: m.call_line,
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut pattern_branches = Vec::with_capacity(self.pattern_branches.len());
        for m in &self.pattern_branches {
            pattern_branches.push(PatternBranchMeta {
                target_ip: label_pos(&self.labels, m.target_label)?,
                read_line: m.read_line,
            });
        }
        // Compress the raw line-per-word track into runs.
        let mut line_runs: Vec<(u32, u32)> = Vec::new();
        for (i, line) in self.raw_lines.iter().enumerate() {
            if line_runs.last().map(|(_, l)| l != line).unwrap_or(true) {
                line_runs.push((i as u32, *line));
            }
        }
        let lines = std::mem::take(&mut self.raw_lines);
        let (has_defaults, required_count, required_until) = Proto::call_metadata(&params);
        // Conservative: a parameter occupying the self slot makes
        // the slot's initial value unprovable at finish time, so
        // keep materializing self there (#142).
        let reads_self = scope.self_used.get()
            || params.iter().any(|p| Some(p.slot) == scope.self_slot);
        Ok(Proto {
            name: name.map(Rc::from),
            is_function: self.is_function,
            is_async: self.is_async,
            flow_line_zero: self.flow_line_zero,
            has_repl_result: self.has_repl_result,
            code: self.code,
            line_runs,
            lines,
            constants: self.constants,
            names: self.names,
            local_names,
            capture_names: scope.captures.clone(),
            capture_sources: scope.capture_sources.clone(),
            params,
            self_slot: scope.self_slot,
            has_defaults,
            required_count,
            required_until,
            needs_bound_params: has_defaults,
            reads_self,
            local_count,
            max_registers: self.max_regs as u16,
            try_count: self.try_count,
            exception_table,
            cmp_branches,
            range_branches,
            index2s: self.index2s,
            index2_branches,
            index2_cmps,
            index_pair_ranges,
            length_branches,
            pattern_branches,
            compound_globals: self.compound_globals,
            bind_locals: self.bind_locals,
            calls: self.calls,
            methods: self.methods,
            assigns: self.assigns,
            constructs: self.constructs,
            prepares: self.prepares,
            slices: self.slices,
            formats: self.formats,
            attr_paths: self.attr_paths,
            index_computed: self.index_computed,
            index_binary_const: self.index_binary_const,
            binary_srcs: self.binary_srcs,
            raises: self.raises,
            patterns: self.patterns,
            variant_heads: self.variant_heads,
            for_metas,
            finally_metas,
            children: self.children,
        })
    }
}

// Shared accessors used by FnCompiler helpers (plain data copied out so
// emission methods do not hold borrows of self fields).
struct SharedCtx<'a> {
    scope: &'a ScopeInfo,
    module: &'a ModuleContext,
    base_proto_id: usize,
}

impl SharedCtx<'_> {
    fn bound_target(&self, name: &str) -> IResult<BindingTarget> {
        if let Some(slot) = self.scope.local_slot(name) {
            return Ok(BindingTarget::Local(slot));
        }
        if !self.module.imports.is_empty() && self.module.imports.contains(name) {
            return Ok(BindingTarget::Imported(name.to_string()));
        }
        if let Some(slot) = self.module.globals.get(name) {
            return Ok(BindingTarget::Global(*slot));
        }
        Err(err_kind(0, "value", format!("internal error: no binding slot for '{}'", name)))
    }
}

/// Canonical hash key for the constant pool (#56): two values share a key
/// iff `same_constant` considers them the same constant, for every value
/// shape the compiler can emit (scalars, builtin references, and
/// record/enum type declarations) and, recursively, for containers under
/// `Value` equality. The pool vectors stay in first-encounter order; keys
/// only index them, so bytecode indices and disassembly are unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ConstKey {
    None,
    Bool(bool),
    /// Top-level integers: distinct from floats even when numerically equal.
    Int(i64),
    /// Top-level floats by bit pattern: NaN payloads and -0.0 stay distinct,
    /// exactly as `same_constant` compares them.
    Float(u64),
    Str(Rc<StrVal>),
    Bytes(Rc<Vec<u8>>),
    /// `Builtin` and `BuiltinRef` compare equal by name, so they share a key.
    Builtin(Rc<str>),
    /// Nested numbers follow `Value` equality (`numbers_eq`), which is what
    /// `same_constant` falls back to inside containers: an exact integral
    /// float keys like the integer it equals (`2.0` like `2`, `-0.0` like
    /// `0`); any other float keys by bit pattern.
    NestedInt(i64),
    NestedFloat(u64),
    List(Vec<ConstKey>),
    /// Pairs sorted by key: map equality is order-insensitive.
    Map(Vec<(ConstKey, ConstKey)>),
    VmFunction(usize),
    NativeFunction(usize),
    /// Host equality is opaque (`values_equal_to`), so all hosts share one
    /// key and `add_const` verifies the hit with `same_constant`.
    Host,
    EnumType(usize),
    RecordType(usize),
    Record(usize, Vec<ConstKey>),
    EnumValue(usize, Rc<str>, Vec<(Rc<str>, ConstKey)>),
    Module(u64, Rc<str>),
    Error(Rc<str>, Rc<str>),
    Cell(usize),
    Task(usize),
    Channel(usize),
}

fn const_key(value: &Value) -> ConstKey {
    encode_const_key(value, true)
}

fn encode_const_key(value: &Value, top: bool) -> ConstKey {
    use levitas_core::value::Number;
    match value {
        Value::None => ConstKey::None,
        Value::Bool(b) => ConstKey::Bool(*b),
        Value::Number(n) => {
            if top {
                match n {
                    Number::Int(i) => ConstKey::Int(*i),
                    Number::Float(f) => ConstKey::Float(f.to_bits()),
                }
            } else {
                match n.to_i64() {
                    // Exact integral floats (including -0.0) key as the int.
                    Some(i) => ConstKey::NestedInt(i),
                    None => match n {
                        Number::Float(f) => ConstKey::NestedFloat(f.to_bits()),
                        Number::Int(i) => ConstKey::NestedInt(*i),
                    },
                }
            }
        }
        Value::Str(s) => ConstKey::Str(s.clone()),
        Value::Bytes(b) => ConstKey::Bytes(b.clone()),
        Value::Builtin(s) => ConstKey::Builtin(Rc::from(s.as_str())),
        Value::BuiltinRef(s) => ConstKey::Builtin(Rc::from(*s)),
        Value::List(items) => {
            ConstKey::List(items.iter().map(|v| encode_const_key(v, false)).collect())
        }
        Value::Map(pairs) => {
            let mut keyed: Vec<(ConstKey, ConstKey)> = pairs
                .iter()
                .map(|(k, v)| (encode_const_key(k, false), encode_const_key(v, false)))
                .collect();
            keyed.sort();
            ConstKey::Map(keyed)
        }
        Value::VmFunction(rc) => ConstKey::VmFunction(Rc::as_ptr(rc) as usize),
        Value::NativeFunction(rc) => ConstKey::NativeFunction(Rc::as_ptr(rc) as usize),
        Value::Host(_) => ConstKey::Host,
        Value::EnumType(rc) => ConstKey::EnumType(Rc::as_ptr(rc) as usize),
        Value::RecordType(rc) => ConstKey::RecordType(Rc::as_ptr(rc) as usize),
        Value::Record(rec) => ConstKey::Record(
            Rc::as_ptr(&rec.typ) as usize,
            rec.fields.iter().map(|v| encode_const_key(v, false)).collect(),
        ),
        Value::EnumValue(ev) => ConstKey::EnumValue(
            Rc::as_ptr(ev.enum_type()) as usize,
            Rc::from(ev.variant()),
            ev.iter_fields()
                .map(|(n, v)| (Rc::from(n), encode_const_key(v, false)))
                .collect(),
        ),
        Value::Module(m) => ConstKey::Module(m.interpreter_id, Rc::from(m.identity.as_str())),
        Value::Error(e) => ConstKey::Error(Rc::from(e.kind.as_str()), Rc::from(e.message.as_str())),
        Value::Cell(rc) => ConstKey::Cell(Rc::as_ptr(rc) as usize),
        Value::Task(rc) => ConstKey::Task(Rc::as_ptr(rc) as usize),
        // Channel identity is the shared core allocation, not the wrapper.
        Value::Channel(rc) => ConstKey::Channel(std::sync::Arc::as_ptr(rc.shared()) as usize),
    }
}

/// Constant-pool equality preserves numeric subtypes: Value equality treats
/// 2 and 2.0 as equal, but the constant pool must keep them distinct.
fn same_constant(a: &Value, b: &Value) -> bool {
    use levitas_core::value::Number;
    match (a, b) {
        (Value::Number(Number::Int(x)), Value::Number(Number::Int(y))) => x == y,
        (Value::Number(Number::Float(x)), Value::Number(Number::Float(y))) => x.to_bits() == y.to_bits(),
        (Value::Number(_), Value::Number(_)) => false,
        _ => a == b,
    }
}

/// Simple loop/assignment target binding: a bare variable, possibly
/// parenthesized. Returns its name for direct store emission.
fn simple_binding_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Paren(inner) => simple_binding_name(inner),
        ExprKind::Var(name) => Some(name.as_str()),
        _ => None,
    }
}

/// Conservative AST node count for an expression, used to keep the scope
/// graph's per-scope node estimate conservative for assignment targets/loop
/// patterns that name resolution does not otherwise walk.
fn expr_node_count(e: &Expr) -> usize {
    match &e.kind {
        ExprKind::FormattedString(parts) => 1 + parts.iter().map(|p| match p {
            FormattedPart::Expr(x) => expr_node_count(x),
            _ => 0,
        }).sum::<usize>(),
        ExprKind::Var(_) | ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_)
        | ExprKind::StrLit(_) | ExprKind::BytesLit(_) | ExprKind::Function { .. } => 1,
        ExprKind::List(xs) => 1 + xs.iter().map(expr_node_count).sum::<usize>(),
        ExprKind::Map(ps) => 1 + ps.iter().map(|(k, v)| 1 + expr_node_count(k) + expr_node_count(v)).sum::<usize>(),
        ExprKind::Unary(_, x) | ExprKind::Paren(x) | ExprKind::Get(x, _) => 1 + expr_node_count(x),
        ExprKind::Binary(_, a, b) => 1 + expr_node_count(a) + expr_node_count(b),
        ExprKind::Call(c, args) => 1 + expr_node_count(c) + args.iter().map(|a| expr_node_count(&a.expr)).sum::<usize>(),
        ExprKind::Index(a, b) => 1 + expr_node_count(a) + expr_node_count(b),
        ExprKind::Slice { object, start, stop, step } => 1 + expr_node_count(object)
            + [start, stop, step].into_iter().flatten().map(|p| expr_node_count(p)).sum::<usize>(),
        ExprKind::IfExpr { cond, then_expr, else_expr } => 1 + expr_node_count(cond) + expr_node_count(then_expr) + expr_node_count(else_expr),
        ExprKind::Construct { head, fields } => 1 + expr_node_count(head) + fields.iter().map(|(_, v)| expr_node_count(v)).sum::<usize>(),
        ExprKind::Match { scrutinee, arms } => 1 + expr_node_count(scrutinee)
            + arms.iter().map(|arm| {
                arm.guard.as_ref().map(|g| expr_node_count(g)).unwrap_or(0)
                    + match &arm.body {
                        MatchBody::Expr(x) => expr_node_count(x),
                        MatchBody::Block(_) => 1,
                    }
            }).sum::<usize>(),
    }
}

fn collect_dotted_path_borrowed<'a>(expr: &'a Expr, out: &mut Vec<&'a str>) -> bool {
    fn collect<'a>(expr: &'a Expr, out: &mut Vec<&'a str>) -> bool {
        match &expr.kind {
            ExprKind::Paren(inner) => collect(inner, out),
            ExprKind::Var(name) => { out.push(name.as_str()); true }
            ExprKind::Get(object, name) => collect(object, out) && { out.push(name.as_str()); true },
            _ => false,
        }
    }
    collect(expr, out)
}

#[derive(Clone)]
enum RawSeg<'a> {
    Index(&'a Expr),
    Key(&'a str),
}

fn decompose_place_target(expr: &Expr) -> Option<(String, Vec<RawSeg<'_>>)> {
    let mut raw: Vec<RawSeg<'_>> = Vec::new();
    let mut cur = expr;
    let root = loop {
        match &cur.kind {
            ExprKind::Var(name) => break name.clone(),
            ExprKind::Index(obj, idx) => {
                raw.push(RawSeg::Index(idx));
                cur = obj;
            }
            ExprKind::Get(obj, name) => {
                raw.push(RawSeg::Key(name));
                cur = obj;
            }
            _ => return None,
        }
    };
    raw.reverse();
    Some((root, raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use levitas_core::value::{ChannelShared, EnumTypeVal, ModuleVal, Number, RecordTypeVal, RecordVal};
    use std::sync::Arc;

    fn compile_source(source: &str) -> Vec<Rc<Proto>> {
        let stmts = levitas_syntax::parse_source(source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap()
    }

    // Bare FnCompiler for emit-level tests: only code/labels state is
    // exercised, so every other field is empty/default.
    fn bare_compiler<'a>(
        graph: &'a ScopeGraph,
        module: &'a ModuleContext,
        protos: &'a mut Vec<Option<Proto>>,
    ) -> FnCompiler<'a> {
        FnCompiler {
            graph,
            scope_id: 0,
            direct_call_locals: Vec::new(),
            safe_locals_ready: false,
            module,
            base_proto_id: 0,
            protos,
            is_function: false,
            is_async: false,
            flow_line_zero: false,
            has_repl_result: false,
            code: Vec::new(),
            raw_lines: Vec::new(),
            labels: Vec::new(),
            placed_label_positions: HashMap::new(),
            fixups: Vec::new(),
            constants: Vec::new(),
            const_index: HashMap::new(),
            names: Vec::new(),
            name_index: HashMap::new(),
            cmp_branches: Vec::new(),
            pattern_branches: Vec::new(),
            compound_globals: Vec::new(),
            bind_locals: Vec::new(),
            calls: Vec::new(),
            methods: Vec::new(),
            assigns: Vec::new(),
            constructs: Vec::new(),
            prepares: Vec::new(),
            slices: Vec::new(),
            formats: Vec::new(),
            attr_paths: Vec::new(),
            index_computed: Vec::new(),
            binary_srcs: Vec::new(),
            raises: Vec::new(),
            patterns: Vec::new(),
            variant_heads: Vec::new(),
            for_metas: Vec::new(),
            finally_metas: Vec::new(),
            handlers: Vec::new(),
            children: Vec::new(),
            try_count: 0,
            next_reg: 0,
            max_regs: 1,
            stmt_used_temp: false,
            stmt_temp_high: 0,
            stmt_nesting: 0,
            pre_body_clear_floor: None,
            long_jumps: false,
            root_flow_line: 0,
            loops: Vec::new(),
            trailing_clear: None,
            finally_stack: Vec::new(),
            finally_body_loop_depths: Vec::new(),
        }
    }

    #[test]
    fn method_meta_interns_id_and_flags_but_keeps_original_name() {
        // #144: compile-time tags replace per-call string matching,
        // while the written name (incl. aliases) is preserved verbatim
        // for arity / "has no method" diagnostics.
        let protos = compile_source(
            "xs.append(1)\nxs.push(2)\nxs.length()\nxs.copy()\nxs.sort()\nxs.foo()\ns.trim()\ns.strip()\n",
        );
        let tags: Vec<(&str, MethodId, MethodFlags)> = protos[0]
            .methods
            .iter()
            .map(|m| (m.method.as_str(), m.id, m.flags))
            .collect();
        assert_eq!(
            tags,
            vec![
                ("append", MethodId::Append, MethodFlags::MUTATING_NAME),
                ("push", MethodId::Push, MethodFlags::MUTATING_NAME),
                ("length", MethodId::Length, MethodFlags::READ_ONLY),
                ("copy", MethodId::Copy, MethodFlags::COPY.union(MethodFlags::READ_ONLY)),
                ("sort", MethodId::Sort, MethodFlags::SORT.union(MethodFlags::MUTATING_NAME)),
                ("foo", MethodId::Unknown, MethodFlags::empty()),
                ("trim", MethodId::Trim, MethodFlags::READ_ONLY),
                ("strip", MethodId::Strip, MethodFlags::READ_ONLY),
            ]
        );
    }

    #[test]
    fn constant_pool_distinguishes_int_float_and_signed_zero() {
        // First-encounter order: 2 repeats its index, 2.0 is a distinct
        // float constant, -0.0 keeps its sign bit, and 0.0 repeats.
        let protos = compile_source("a = 2\nb = 2.0\nc = 2\nd = 0.0\ne = -0.0\nf = 0.0\n");
        let shape: Vec<String> = protos[0]
            .constants
            .iter()
            .filter_map(|v| match v {
                Value::Number(Number::Int(i)) => Some(format!("int:{i}")),
                Value::Number(Number::Float(f)) => Some(format!("float:{:x}", f.to_bits())),
                _ => None,
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "int:2".to_string(),
                format!("float:{:x}", 2.0f64.to_bits()),
                format!("float:{:x}", 0.0f64.to_bits()),
                format!("float:{:x}", (-0.0f64).to_bits()),
            ]
        );
    }

    #[test]
    fn const_key_matches_same_constant() {
        let nan_a = f64::from_bits(0x7ff8_0000_0000_0001);
        let nan_b = f64::from_bits(0x7ff8_0000_0000_0002);
        let record_ty = Rc::new(RecordTypeVal::new("P", vec!["x".to_string()]));
        let enum_ty = Rc::new(EnumTypeVal::new("E", vec![]));
        let channel_core = Arc::new(ChannelShared::new(3));
        // Nested NaN containers are excluded: `Value` equality never matches
        // them (NaN != NaN), so no canonical key represents them; there
        // `add_const`'s `same_constant` check on a key hit falls through and
        // appends a fresh entry, preserving the old scan behavior.
        let corpus: Vec<Value> = vec![
            Value::None,
            Value::Bool(true),
            Value::Bool(false),
            Value::int(2),
            Value::float(2.0),
            Value::float(0.0),
            Value::float(-0.0),
            Value::float(nan_a),
            Value::float(nan_a),
            Value::float(nan_b),
            Value::str("s"),
            Value::str("s"),
            Value::str("t"),
            Value::bytes(vec![1, 2]),
            Value::bytes(vec![1, 2]),
            Value::Builtin("print".to_string()),
            Value::BuiltinRef("print"),
            // Nested numbers follow `Value` equality: 2 and 2.0 match here.
            Value::list(vec![Value::int(2)]),
            Value::list(vec![Value::float(2.0)]),
            Value::list(vec![Value::float(1.5)]),
            Value::list(vec![Value::float(1.5)]),
            Value::list(vec![Value::int(1), Value::str("x")]),
            Value::map(vec![(Value::int(1), Value::str("a")), (Value::str("k"), Value::int(3))])
                .unwrap(),
            // Map equality is order-insensitive and 1.0 matches the int key 1.
            Value::map(vec![(Value::str("k"), Value::int(3)), (Value::float(1.0), Value::str("a"))])
                .unwrap(),
            Value::error("value", "boom"),
            Value::error("value", "boom"),
            Value::Record(Rc::new(RecordVal {
                typ: record_ty.clone(),
                fields: vec![Value::int(1)],
            })),
            Value::Record(Rc::new(RecordVal {
                typ: record_ty.clone(),
                fields: vec![Value::float(1.0)],
            })),
            Value::EnumType(enum_ty.clone()),
            Value::EnumType(enum_ty.clone()),
            Value::EnumType(Rc::new(EnumTypeVal::new("E", vec![]))),
            // Module equality ignores id/display.
            Value::Module(Rc::new(ModuleVal {
                id: 0,
                display: "m".to_string(),
                identity: "m".to_string(),
                interpreter_id: 7,
            })),
            Value::Module(Rc::new(ModuleVal {
                id: 9,
                display: "other".to_string(),
                identity: "m".to_string(),
                interpreter_id: 7,
            })),
            // Distinct task allocations are distinct constants.
            Value::task(1),
            Value::task(1),
            // Channel wrappers over one shared core are the same constant.
            Value::channel_with_shared(channel_core.clone()),
            Value::channel_with_shared(channel_core.clone()),
        ];
        for a in &corpus {
            for b in &corpus {
                assert_eq!(
                    same_constant(a, b),
                    const_key(a) == const_key(b),
                    "key equivalence mismatch: {a:?} vs {b:?}"
                );
            }
        }
        // NaN payloads and signed zero are distinct top-level constants.
        assert!(same_constant(&Value::float(nan_a), &Value::float(nan_a)));
        assert!(!same_constant(&Value::float(nan_a), &Value::float(nan_b)));
        assert!(!same_constant(&Value::float(-0.0), &Value::float(0.0)));
    }

    #[test]
    fn constant_and_name_pools_scale_linearly() {
        use std::time::{Duration, Instant};
        const COUNT: usize = 20_000;
        const PAD: &str = "padding-padding-padding-padding-";
        // Distinct string/int/float literals and identifiers in straight-line
        // statements (a single giant list literal would overflow the u16
        // temp registers), then a short repeat of the first entries to
        // exercise index hits. Strings share a long common prefix, so the
        // old linear pool scan paid that prefix comparison on every probe.
        let mut source = String::new();
        fn emit(source: &mut String, i: usize) {
            source.push_str(&format!(
                "sink = \"{PAD}{i:05}\"\nsink = u{i}\nsink = {i}\nsink = {i}.5\n"
            ));
        }
        for i in 0..COUNT {
            emit(&mut source, i);
        }
        for i in 0..100 {
            emit(&mut source, i);
        }
        let stmts = levitas_syntax::parse_source(&source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        let started = Instant::now();
        let protos = compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "compile must stay linear in distinct constants/names, took {:?}",
            started.elapsed()
        );
        let proto = &protos[0];
        let strings: Vec<&str> = proto
            .constants
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(strings.len(), COUNT);
        for (i, s) in strings.iter().enumerate() {
            assert_eq!(*s, format!("{PAD}{i:05}"));
        }
        let ints = proto
            .constants
            .iter()
            .filter(|v| matches!(v, Value::Number(Number::Int(_))))
            .count();
        let floats = proto
            .constants
            .iter()
            .filter(|v| matches!(v, Value::Number(Number::Float(_))))
            .count();
        assert_eq!((ints, floats), (COUNT, COUNT));
        // First-encounter order is the source order, despite the repeat tail.
        assert_eq!(proto.names.len(), COUNT);
        for (i, n) in proto.names.iter().enumerate() {
            assert_eq!(n, &format!("u{i}"));
        }
    }

    #[test]
    fn function_scope_preserves_slot_order_and_duplicate_semantics() {
        fn param(name: &str) -> Param {
            Param { name: name.to_string(), default: None }
        }
        fn assign(name: &str) -> Stmt {
            Stmt {
                line: 1,
                kind: StmtKind::Assign {
                    target: Box::new(Expr { line: 1, kind: ExprKind::Var(name.to_string()) }),
                    op: AssignOp::Set,
                    value: Expr { line: 1, kind: ExprKind::NoneLit },
                },
            }
        }
        fn assert_sorted_consistent(scope: &ScopeInfo) {
            let names = scope.local_names.borrow();
            let sorted: Vec<&str> = scope
                .locals_sorted
                .iter()
                .map(|&s| names[s as usize].as_str())
                .collect();
            let mut expected = sorted.clone();
            expected.sort_unstable();
            assert_eq!(sorted, expected);
            for (slot, name) in names.iter().enumerate() {
                assert_eq!(scope.local_slot(name), Some(slot as u16), "slot for {name}");
            }
        }

        // Named function: slot 0 is the function/self name, then parameters
        // in declaration order (a parameter repeating the function name or
        // an earlier parameter is silently dropped -- first occurrence
        // wins), then the remaining body locals in sorted order. Body
        // bindings that merely rebind a parameter/function name add no slot.
        // Parsed source rejects duplicate parameters earlier (parser layer);
        // this pins the compiler layer's own first-wins rule for
        // programmatically built ASTs.
        let body = vec![assign("zed"), assign("alpha"), assign("b"), assign("dup")];
        let params = vec![param("b"), param("a"), param("b"), param("dup"), param("a")];
        let mut graph = ScopeGraph::new();
        let id = graph.create_function_scope(0, Some("dup"), &params, &body);
        {
            let scope = &graph.scopes[id];
            assert_eq!(&*scope.local_names.borrow(), &["dup", "b", "a", "alpha", "zed"]);
            assert_eq!(scope.self_slot, Some(0));
            assert_sorted_consistent(scope);
        }

        // Anonymous function: no self slot; duplicate parameters keep the
        // first occurrence's position.
        let body = vec![assign("zed"), assign("alpha"), assign("y")];
        let params = vec![param("y"), param("x"), param("y")];
        let mut graph = ScopeGraph::new();
        let id = graph.create_function_scope(0, None, &params, &body);
        {
            let scope = &graph.scopes[id];
            assert_eq!(&*scope.local_names.borrow(), &["y", "x", "alpha", "zed"]);
            assert_eq!(scope.self_slot, None);
            assert_sorted_consistent(scope);
        }
    }

    #[test]
    fn compiled_function_slots_match_scope_order() {
        let protos = compile_source(
            "function dup(b, a, dup) {\nzed = b\nalpha = a\nreturn zed\n}\n",
        );
        let proto = protos
            .iter()
            .find(|p| p.name.as_deref() == Some("dup"))
            .expect("function proto");
        assert_eq!(proto.local_names, ["dup", "b", "a", "alpha", "zed"]);
        assert_eq!(proto.self_slot, Some(0));
        assert_eq!(proto.local_count, 5);
        let slots: Vec<(&str, u16)> =
            proto.params.iter().map(|p| (p.name.as_str(), p.slot)).collect();
        assert_eq!(slots, [("b", 1), ("a", 2), ("dup", 0)]);
    }

    #[test]
    fn call_metadata_and_reads_self_are_precomputed() {
        // No defaults and no self reference: call setup may skip
        // bound storage, the missing scan, and self materialization.
        let protos = compile_source("function plain(a, b) { return a + b }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("plain")).expect("plain proto");
        assert!(!proto.has_defaults);
        assert!(!proto.needs_bound_params);
        assert_eq!(proto.required_count, 2);
        assert_eq!(proto.required_until, 2);
        assert!(!proto.reads_self);

        // Recursive reference reads the self slot.
        let protos = compile_source("function rec(n) { if n == 0 { return 0 } return rec(n - 1) }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("rec")).expect("rec proto");
        assert!(proto.reads_self);

        // A nested closure capturing the enclosing name reads the
        // enclosing self slot through its capture source.
        let protos = compile_source("function outer(n) { inner = (m) => outer(m); return inner }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("outer")).expect("outer proto");
        assert!(proto.reads_self);

        // Defaults: bound storage is required and nothing is required.
        let protos = compile_source("function d(a=1, b=2) { return a + b }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("d")).expect("d proto");
        assert!(proto.has_defaults);
        assert!(proto.needs_bound_params);
        assert_eq!(proto.required_count, 0);
        assert_eq!(proto.required_until, 0);
        assert!(!proto.reads_self);

        // A parameter occupying the self slot stays conservative:
        // self materialization is kept (it is overwritten by the
        // parameter binding, exactly as before).
        let protos = compile_source("function dup(dup) { return dup }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("dup")).expect("dup proto");
        assert!(proto.reads_self);
    }

    #[test]
    fn function_scope_scales_linearly_with_many_params_and_locals() {
        use std::time::{Duration, Instant};
        const PARAMS: usize = 8_000;
        const LOCALS: usize = 8_000;
        const PAD: &str = "padding-padding-padding-";
        // Parameters in reverse order: slot order must remain declaration
        // order, not sorted order. Locals are bound in ascending order and
        // collected sorted, so they follow ascending in `local_names`.
        let params: Vec<Param> = (0..PARAMS)
            .rev()
            .map(|i| Param { name: format!("param_{PAD}{i:05}"), default: None })
            .collect();
        let body: Vec<Stmt> = (0..LOCALS)
            .map(|i| Stmt {
                line: 1,
                kind: StmtKind::Assign {
                    target: Box::new(Expr {
                        line: 1,
                        kind: ExprKind::Var(format!("local_{PAD}{i:05}")),
                    }),
                    op: AssignOp::Set,
                    value: Expr { line: 1, kind: ExprKind::NoneLit },
                },
            })
            .collect();
        let mut graph = ScopeGraph::new();
        let started = Instant::now();
        let id = graph.create_function_scope(0, Some("scale_fn"), &params, &body);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "function-scope setup must stay linear in params+locals, took {elapsed:?}"
        );
        let scope = &graph.scopes[id];
        assert_eq!(scope.self_slot, Some(0));
        let names = scope.local_names.borrow();
        assert_eq!(names.len(), 1 + PARAMS + LOCALS);
        assert_eq!(names[0], "scale_fn");
        for i in 0..PARAMS {
            assert_eq!(names[1 + i], format!("param_{PAD}{:05}", PARAMS - 1 - i));
        }
        for i in 0..LOCALS {
            assert_eq!(names[1 + PARAMS + i], format!("local_{PAD}{i:05}"));
        }
        drop(names);
        assert_eq!(scope.local_slot("scale_fn"), Some(0));
        assert_eq!(scope.local_slot(&format!("param_{PAD}{:05}", PARAMS - 1)), Some(1));
        assert_eq!(scope.local_slot(&format!("param_{PAD}{:05}", 0)), Some(PARAMS as u16));
        assert_eq!(
            scope.local_slot(&format!("local_{PAD}{:05}", 0)),
            Some((PARAMS + 1) as u16)
        );
        assert_eq!(
            scope.local_slot(&format!("local_{PAD}{:05}", LOCALS - 1)),
            Some((PARAMS + LOCALS) as u16)
        );
    }

    #[test]
    fn clear_temps_emit_merges_only_without_label_at_end() {
        let graph = ScopeGraph::new();
        let module = ModuleContext::default();
        let mut protos: Vec<Option<Proto>> = Vec::new();
        let clear = |base: u32, end: u32| compact_word(OP_CLEAR_TEMPS, base, end, 0);

        // No label at the code end (an unplaced label never blocks): the
        // second clear folds into the first as the union range —
        // smallest base, largest exclusive end (#152).
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            let _unplaced = c.add_label();
            c.emit(OP_CLEAR_TEMPS, 5, 8, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 6, 0, 1);
            assert_eq!(c.code, vec![clear(3, 8)]);
            assert_eq!(c.trailing_clear, Some((0, 3, 8)));
        }

        // An unbounded (end=0) clear stays unbounded when merged.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 9, 0, 1);
            assert_eq!(c.code, vec![clear(3, 0)]);
            assert_eq!(c.trailing_clear, Some((0, 3, 0)));
        }

        // A label placed at the code end blocks the fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let at_end = c.add_label();
            c.place_label(at_end);
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // Two labels sharing the placed position block it too, still
        // counted by multiplicity.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let first = c.add_label();
            c.place_label(first);
            let second = c.add_label();
            c.place_label(second);
            assert_eq!(c.placed_label_positions, HashMap::from([(1, 2)]));
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // A label placed elsewhere does not block the fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            let elsewhere = c.add_label();
            c.place_label(elsewhere);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 9, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0)]);
        }

        // Re-placing a label moves its position; the old position no
        // longer blocks (it is no longer an entry in labels). The
        // intervening LOAD_NONE also ends trailing-clear tracking, so
        // a following clear appends instead of folding (the manual
        // pop below is test-only surgery; production never pops a
        // non-clear word).
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let moved = c.add_label();
            c.place_label(moved);
            c.emit(OP_LOAD_NONE, 0, 0, 0, 1);
            c.place_label(moved);
            assert_eq!(c.placed_label_positions, HashMap::from([(2, 1)]));
            c.code.pop();
            c.raw_lines.pop();
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // Popping the trailing clear (for-loop fusion) does not move
        // labels: a label at the popped end still blocks the next fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let at_end = c.add_label();
            c.place_label(at_end);
            assert_eq!(c.take_trailing_clear(), Some((5, 0)));
            assert!(c.code.is_empty());
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 7, 0, 0, 1);
            assert_eq!(c.code, vec![clear(3, 0), clear(7, 0)]);
        }

        // A WIDE clear (exclusive end above a byte, #152) never folds:
        // it takes the generic path and leaves no trailing compact
        // clear, so the next compact clear appends verbatim instead
        // of rewriting the WIDE instruction's tail word.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 300, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(
                c.code,
                vec![wide_prefix(1), 300, compact_word(OP_CLEAR_TEMPS, 5, 0, 0), clear(3, 0)]
            );
        }
    }

    #[test]
    fn clear_temps_do_not_merge_across_placed_labels() {
        fn clear_positions(proto: &Proto) -> Vec<usize> {
            proto
                .code
                .iter()
                .enumerate()
                .filter_map(|(i, w)| ((*w & 0xFF) as u8 == OP_CLEAR_TEMPS).then_some(i))
                .collect()
        }
        // An if places its else/end labels at the merge point, so the
        // if-statement's own clear must not fold into the then-branch
        // clear: the false branch jumps straight to the second clear.
        let protos = compile_source("x = 1\nif x + 1 {\n y = x + 2\n}\nz = 3\n");
        assert_eq!(protos[0].code.len(), 13);
        assert_eq!(clear_positions(&protos[0]), vec![2, 7, 8, 11]);

        // Nested ifs stack three unmerged clears at the inner merge.
        let protos =
            compile_source("x = 1\nif x + 1 {\n if x + 2 {\n  y = x + 3\n }\n}\nz = 3\n");
        assert_eq!(protos[0].code.len(), 16);
        assert_eq!(clear_positions(&protos[0]), vec![2, 9, 10, 11, 14]);
    }

    #[test]
    fn for_bottom_clear_range_is_body_precise_and_skipped_when_temp_free() {
        // The fused bottom clear covers exactly the slots the loop
        // body (and header, via the enclosing-statement floor) could
        // have written — not the frame-wide register count (#152).
        fn bottom_clear(proto: &Proto) -> (Option<u16>, u16) {
            let m = proto
                .for_metas
                .iter()
                .find(|m| m.backedge_safepoint && m.loop_ip.is_some())
                .expect("bottom meta");
            (m.clear_base, m.clear_end)
        }
        let plain = compile_source("xs = []\nfor i in range(3) { xs.append(i) }\n");
        let (base, end) = bottom_clear(&plain[0]);
        let base = base.expect("append body writes temps");
        assert!(end > base, "clear end {end} must pass base {base}");

        // A later statement that raises the frame-wide max with many
        // element temps (index expressions need real registers,
        // unlike constant call args) must not widen the earlier
        // loop's clear.
        let wide = compile_source(
            "xs = []\nfor i in range(3) { xs.append(i) }\nbig = [xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0]]\n",
        );
        assert!(
            wide[0].max_registers > plain[0].max_registers,
            "wide program max {} must exceed plain max {}",
            wide[0].max_registers,
            plain[0].max_registers
        );
        assert_eq!(bottom_clear(&wide[0]), (Some(base), end));
        assert!(end < wide[0].max_registers, "clear end must stay below frame max");

        // Bodies that cannot write any temp carry no fused clear:
        // an empty body, and a body whose only statement writes a
        // local directly (no temp allocation anywhere).
        let empty = compile_source("for i in range(3) {}\n");
        assert_eq!(bottom_clear(&empty[0]), (None, 0));
        let direct = compile_source("function f() { s = 0\nfor i in range(3) { s = s + 1 }\nreturn s }\n");
        let f = direct
            .iter()
            .find(|p| p.name.as_deref() == Some("f"))
            .expect("f proto");
        assert_eq!(bottom_clear(f), (None, 0));

        // Header floor: range() arguments evaluated through a call
        // with many arg temps sit above the append body's own peak;
        // the bottom clear must still cover them (they were written
        // before the body started and only the loop-exit wrapper
        // clear would otherwise drop them).
        let header = compile_source(
            "function f(g) { xs = [3]\nfor i in range(g(xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0])) { xs.append(i) }\nreturn xs }\n",
        );
        let f = header
            .iter()
            .find(|p| p.name.as_deref() == Some("f"))
            .expect("f proto");
        let (hbase, hend) = bottom_clear(f);
        let hbase = hbase.expect("append body writes temps");
        assert!(
            hend > hbase + 2,
            "header floor: end {hend} must exceed append-only peak {} (base {hbase})",
            hbase + 2
        );
    }

    #[test]
    fn clear_temps_label_check_scales_linearly() {
        use std::time::{Duration, Instant};
        const COUNT: usize = 20_000;
        // Each iteration emits one CLEAR_TEMPS (the if condition's
        // temp load, cleared at the if-statement boundary; the fused
        // self-assignments of #155 allocate no temps) and two labels
        // (else/end), so the old per-emit scan of every label was
        // O(S*L) in the iteration count.
        let mut source = String::from("acc = 0\n");
        for i in 0..COUNT {
            source.push_str(&format!(
                "acc = acc + {i}\nif acc + {i} {{\n acc = acc + {i}\n}}\n"
            ));
        }
        let stmts = levitas_syntax::parse_source(&source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        let started = Instant::now();
        let protos = compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "compile must stay linear in statements*labels, took {elapsed:?}"
        );
        // Structural pin, counted over decoded instructions (raw word
        // filtering would miscount WIDE value words at this scale): 3
        // initial instructions (acc = 0) + 5 per iteration (1 fused
        // assign; if = temp load + cmp branch + fused assign + its
        // clear) + RETURN_NONE, exactly 1 + COUNT clears, and no
        // consecutive clears (fused assigns leave no then-branch
        // clear to pair with the if-statement clear, #155).
        let code = &protos[0].code;
        let mut insns = 0usize;
        let mut clears = 0usize;
        let mut consecutive = 0usize;
        let mut prev_clear = false;
        let mut ip = 0usize;
        while ip < code.len() {
            let (op, _a, _b, _c, next_ip, _word) =
                super::super::runtime::decode_instruction(code, ip).expect("valid bytecode");
            insns += 1;
            let is_clear = op == OP_CLEAR_TEMPS;
            if is_clear {
                clears += 1;
                if prev_clear {
                    consecutive += 1;
                }
            }
            prev_clear = is_clear;
            ip = if matches!(op, OP_JUMP_IF_FALSE_ABS | OP_JUMP_IF_BOUND_ABS) {
                next_ip + 1
            } else {
                next_ip
            };
        }
        assert_eq!(insns, 4 + 5 * COUNT);
        assert_eq!(clears, 1 + COUNT);
        assert_eq!(consecutive, 0);
    }
}
