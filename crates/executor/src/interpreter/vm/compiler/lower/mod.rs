//! FunctionBuilder state, low-level bytecode emission, frame/proto
//! construction, and the shared compiler context used by lowering modules.

use super::fuse::*;
use super::scope::*;
use super::*;
use super::fuse::strip_parens;

mod assign;
mod call;
mod control;
mod expr;
mod pattern;
mod stmt;

#[derive(Clone, Copy)]
pub(crate) enum JumpKind {
    Jump24,
    LoopJump24,
    Reg16(u32),
    AbsFalse,
    AbsBound,
}

pub(crate) struct JumpFixup {
    pub(crate) pos: usize,
    pub(crate) label: usize,
    pub(crate) kind: JumpKind,
}

pub(crate) struct CForMeta {
    pub(crate) done_label: usize,
    pub(crate) target_slot: Option<u16>,
    pub(crate) target_global: Option<u16>,
    pub(crate) loop_label: Option<usize>,
    pub(crate) backedge_safepoint: bool,
    pub(crate) clear_base: Option<u16>,
    pub(crate) clear_end: u16,
}

pub(crate) struct CCmpBranch {
    pub(crate) op: BinaryOp,
    pub(crate) lhs: ValueSource,
    pub(crate) rhs: ValueSource,
    pub(crate) jump_if_true: bool,
    pub(crate) target_label: usize,
}

pub(crate) struct CCmpTerm {
    pub(crate) op: BinaryOp,
    pub(crate) lhs: ValueSource,
    pub(crate) rhs: ValueSource,
    pub(crate) line: u32,
}

pub(crate) struct CCmpChain {
    pub(crate) terms: Vec<CCmpTerm>,
    pub(crate) all: bool,
    pub(crate) jump_if_true: bool,
    pub(crate) target_label: usize,
}

pub(crate) struct CValueBranch {
    pub(crate) value: ValueSource,
    pub(crate) jump_if_true: bool,
    pub(crate) target_label: usize,
}

pub(crate) struct CPatternBranch {
    pub(crate) target_label: usize,
    pub(crate) read_line: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum MatchSink {
    Reg(u16),
    Return(usize),
}

pub(crate) struct MatchHeadState {
    pub(crate) path_regs: HashMap<Vec<String>, u16>,
    pub(crate) resolved: HashMap<(Vec<String>, String, Vec<String>), u16>,
    pub(crate) last_resolve: Option<(Vec<String>, usize)>,
}

#[derive(Clone, Copy)]
pub(crate) struct CFinallyOuter {
    pub(crate) try_id: u16,
    pub(crate) finally_label: usize,
}

pub(crate) struct CFinallyMeta {
    pub(crate) try_id: u16,
    pub(crate) after_label: usize,
    pub(crate) outer: Option<CFinallyOuter>,
    pub(crate) outer_jump: Option<CFinallyOuter>,
    pub(crate) break_target: Option<usize>,
    pub(crate) continue_target: Option<usize>,
}

pub(crate) struct CHandler {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) target_label: usize,
    pub(crate) action: HandlerAction,
    pub(crate) waterline: u16,
}

#[derive(Clone)]
pub(crate) struct FinallyCtx {
    pub(crate) try_id: u16,
    pub(crate) finally_label: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct ForContinueCtx {
    pub(crate) next_op: u8,
    pub(crate) base: u16,
    pub(crate) target_slot: Option<u16>,
    pub(crate) target_global: Option<u16>,
    pub(crate) done_label: usize,
    pub(crate) loop_label: usize,
}

pub(crate) struct LoopCtx {
    pub(crate) break_label: usize,
    pub(crate) continue_label: usize,
    pub(crate) finally_depth: usize,
    pub(crate) for_continue: Option<ForContinueCtx>,
}


pub(crate) struct FunctionBuilder<'a> {
    pub(crate) graph: &'a ScopeGraph,
    pub(crate) scope_id: usize,
    /// Parameter and self slots bound on frame entry; direct calls through
    /// them cannot observe an uninitialized read in function body code.
    pub(crate) direct_call_locals: Vec<u16>,
    pub(crate) safe_locals_ready: bool,
    pub(crate) module: &'a ModuleContext,
    pub(crate) base_proto_id: usize,
    pub(crate) protos: &'a mut Vec<Option<Proto>>,
    pub(crate) is_function: bool,
    pub(crate) is_async: bool,
    pub(crate) flow_line_zero: bool,
    pub(crate) has_repl_result: bool,

    pub(crate) code: Vec<u32>,
    pub(crate) raw_lines: Vec<u32>,
    pub(crate) labels: Vec<Option<u32>>,
    /// Placed-label positions by multiplicity: position -> number of
    /// labels in `labels` currently placed there. Mirrors the `Some`
    /// entries of `labels` exactly (updated in `place_label`, the only
    /// writer of placed entries) so `emit` can test for a label at the
    /// code end in O(1) instead of scanning every label.
    pub(crate) placed_label_positions: HashMap<u32, u32>,
    pub(crate) fixups: Vec<JumpFixup>,
    pub(crate) constants: Vec<Value>,
    /// Hash index into `constants` by canonical key (see `ConstKey`).
    /// The vector stays in first-encounter order; the index only speeds
    /// lookup and is dropped with the compiler in `finish`.
    pub(crate) const_index: HashMap<ConstKey, u32>,
    pub(crate) names: Vec<String>,
    /// Hash index into `names`; the vector stays in first-encounter order.
    pub(crate) name_index: HashMap<String, u32>,
    pub(crate) cmp_branches: Vec<CCmpBranch>,
    pub(crate) cmp_chains: Vec<CCmpChain>,
    pub(crate) value_branches: Vec<CValueBranch>,
    pub(crate) pair_branches: Vec<PairBranchMeta>,
    pub(crate) index_paths: Vec<IndexPathMeta>,
    pub(crate) pattern_branches: Vec<CPatternBranch>,
    pub(crate) compound_globals: Vec<CompoundGlobalMeta>,
    pub(crate) bind_locals: Vec<BindLocalsMeta>,
    pub(crate) calls: Vec<CallMeta>,
    pub(crate) methods: Vec<MethodMeta>,
    pub(crate) assigns: Vec<AssignMeta>,
    pub(crate) constructs: Vec<ConstructMeta>,
    pub(crate) prepares: Vec<Rc<str>>,
    pub(crate) slices: Vec<SliceMeta>,
    pub(crate) formats: Vec<FormatMeta>,
    pub(crate) attr_paths: Vec<AttrPathMeta>,
    pub(crate) index_computed: Vec<IndexComputedMeta>,
    pub(crate) binary_srcs: Vec<BinarySrcMeta>,
    pub(crate) raises: Vec<RaiseMeta>,
    pub(crate) patterns: Vec<PatternDesc>,
    pub(crate) variant_heads: Vec<VariantHeadMeta>,
    pub(crate) for_metas: Vec<CForMeta>,
    pub(crate) finally_metas: Vec<CFinallyMeta>,
    pub(crate) handlers: Vec<CHandler>,
    pub(crate) children: Vec<usize>,
    pub(crate) try_count: u16,

    pub(crate) next_reg: u32,
    pub(crate) max_regs: u32,
    pub(crate) stmt_used_temp: bool,
    /// Highest temp register (exclusive, i.e. peak `next_reg`) allocated
    /// since the innermost enclosing `compile_stmt` started (#152).
    /// Saved/restored around nested statements exactly like
    /// `stmt_used_temp`, and merged upward on exit, so at a statement
    /// boundary it is the precise exclusive end of the range that
    /// statement could have written. Every temp write destination in
    /// this compiler comes from `alloc_temp`/`alloc_temps` (the only
    /// places `next_reg` advances), so tracking the allocator peak is
    /// tracking the written range.
    pub(crate) stmt_temp_high: u32,
    /// Number of enclosing `compile_stmt` frames (0 at a function/root
    /// body). Gates the clear-range floor in `compile_stmt`: only a
    /// statement nested inside another statement inherits the
    /// enclosing statement's header writes as its clear floor.
    pub(crate) stmt_nesting: u32,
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
    pub(crate) pre_body_clear_floor: Option<u32>,
    pub(crate) long_jumps: bool,
    pub(crate) root_flow_line: usize,
    pub(crate) loops: Vec<LoopCtx>,
    /// Last emitted instruction if it is a compact single-word
    /// CLEAR_TEMPS: (word position, temp base, exclusive clear end).
    /// Used to fuse a loop-body statement-end clear into the bottom
    /// loop-next op.
    pub(crate) trailing_clear: Option<(usize, u16, u16)>,
    pub(crate) finally_stack: Vec<FinallyCtx>,
    /// Loop-stack depths at entry to each `finally` body currently
    /// being compiled: a `continue` compiled at the recorded depth
    /// belongs to that finally (and overrides pending cancellation,
    /// SPEC 6.7), so it stays a plain jump, not a loop safepoint.
    pub(crate) finally_body_loop_depths: Vec<usize>,
}

/// Canonical hash key for the constant pool (#56): two values share a key
/// iff `same_constant` considers them the same constant, for every value
/// shape the compiler can emit (scalars, builtin references, and
/// record/enum type declarations) and, recursively, for containers under
/// `Value` equality. The pool vectors stay in first-encounter order; keys
/// only index them, so bytecode indices and disassembly are unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ConstKey {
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

#[derive(Clone)]
pub(crate) enum RawSeg<'a> {
    Index(&'a Expr),
    Key(&'a str),
}

// Shared accessors used by FnCompiler helpers (plain data copied out so
// emission methods do not hold borrows of self fields).
pub(crate) struct SharedCtx<'a> {
    pub(crate) scope: &'a ScopeInfo,
    pub(crate) module: &'a ModuleContext,
    pub(crate) base_proto_id: usize,
}

impl SharedCtx<'_> {
    pub(crate) fn bound_target(&self, name: &str) -> IResult<BindingTarget> {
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

pub(crate) fn const_key(value: &Value) -> ConstKey {
    encode_const_key(value, true)
}

pub(crate) fn encode_const_key(value: &Value, top: bool) -> ConstKey {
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
pub(crate) fn same_constant(a: &Value, b: &Value) -> bool {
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
pub(crate) fn simple_binding_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Paren(inner) => simple_binding_name(inner),
        ExprKind::Var(name) => Some(name.as_str()),
        _ => None,
    }
}

/// Conservative AST node count for an expression, used to keep the scope
/// graph's per-scope node estimate conservative for assignment targets/loop
/// patterns that name resolution does not otherwise walk.
pub(crate) fn expr_node_count(e: &Expr) -> usize {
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

pub(crate) fn collect_dotted_path_borrowed<'a>(expr: &'a Expr, out: &mut Vec<&'a str>) -> bool {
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

pub(crate) fn decompose_place_target(expr: &Expr) -> Option<(String, Vec<RawSeg<'_>>)> {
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

pub(crate) fn compile_proto(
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
    let mut c = FunctionBuilder {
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
        cmp_chains: Vec::new(),
        value_branches: Vec::new(),
        pair_branches: Vec::new(),
        index_paths: Vec::new(),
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

impl<'a> FunctionBuilder<'a> {
    #[inline]
    pub(crate) fn add_label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }

    #[inline]
    pub(crate) fn place_label(&mut self, label: usize) {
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
    pub(crate) fn push_word(&mut self, word: u32, line: usize) {
        self.code.push(word);
        self.raw_lines.push(line as u32);
        self.trailing_clear = None;
    }

    #[inline]
    pub(crate) fn emit(&mut self, op: u8, a: u32, b: u32, c: u32, line: usize) {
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
    pub(crate) fn take_trailing_clear(&mut self) -> Option<(u16, u16)> {
        let (pos, base, end) = self.trailing_clear?;
        if pos + 1 != self.code.len() {
            return None;
        }
        self.code.pop();
        self.raw_lines.pop();
        self.trailing_clear = None;
        Some((base, end))
    }

    pub(crate) fn emit_jump(&mut self, label: usize, line: usize) {
        let pos = self.code.len();
        self.push_word(OP_JUMP as u32, line);
        self.fixups.push(JumpFixup { pos, label, kind: JumpKind::Jump24 });
    }

    /// Loop back-edge jump (loop-body end and direct `continue` to the
    /// header): the VM's cancellation safepoint (SPEC 6.7). Internal
    /// compiler jumps (finally dispatch routing, `continue` inside a
    /// `finally`) stay plain `OP_JUMP` so they never safepoint.
    pub(crate) fn emit_loop_jump(&mut self, label: usize, line: usize) {
        let pos = self.code.len();
        self.push_word(OP_LOOP_JUMP as u32, line);
        self.fixups.push(JumpFixup { pos, label, kind: JumpKind::LoopJump24 });
    }

    pub(crate) fn emit_wide_a_prefix(&mut self, value: u32, line: usize) {
        if value > 0xFF {
            self.push_word(wide_prefix(0), line);
            self.push_word(value, line);
        }
    }

    pub(crate) fn emit_jump_if_false(&mut self, reg: u16, label: usize, line: usize) {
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

    pub(crate) fn emit_jump_if_bound(&mut self, param_idx: usize, label: usize, line: usize) {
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

    pub(crate) fn add_const(&mut self, value: Value) -> u32 {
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

    pub(crate) fn add_name(&mut self, name: &str) -> u32 {
        if let Some(&pos) = self.name_index.get(name) {
            return pos;
        }
        let pos = self.names.len() as u32;
        self.names.push(name.to_string());
        self.name_index.insert(name.to_string(), pos);
        pos
    }

    #[inline]
    pub(crate) fn alloc_temp(&mut self) -> u16 {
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

    pub(crate) fn alloc_temps(&mut self, n: usize) -> u16 {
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
    pub(crate) fn release_to(&mut self, mark: u32) {
        self.next_reg = mark;
    }

    pub(crate) fn load_const(&mut self, dest: u16, value: Value, line: usize) {
        let idx = self.add_const(value);
        self.emit(OP_LOAD_CONST, dest as u32, idx, 0, line);
    }

    pub(crate) fn emit_store_binding(&mut self, shared: &SharedCtx<'_>, name: &str, src: u16, line: usize) -> IResult<()> {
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

    pub(crate) fn compile_root(&mut self, stmts: &[Stmt]) -> IResult<()> {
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

    pub(crate) fn compile_function(&mut self, params: &[Param], body: &[Stmt]) -> IResult<()> {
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

    pub(crate) fn finish(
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
        let mut cmp_chains = Vec::with_capacity(self.cmp_chains.len());
        for m in &self.cmp_chains {
            cmp_chains.push(CmpChainMeta {
                terms: m
                    .terms
                    .iter()
                    .map(|t| CmpTerm {
                        op: t.op,
                        lhs: t.lhs,
                        rhs: t.rhs,
                        line: t.line,
                    })
                    .collect(),
                all: m.all,
                jump_if_true: m.jump_if_true,
                target_ip: label_pos(&self.labels, m.target_label)?,
            });
        }
        let mut value_branches = Vec::with_capacity(self.value_branches.len());
        for m in &self.value_branches {
            value_branches.push(ValueBranchMeta {
                value: m.value,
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
            cmp_chains,
            value_branches,
            pair_branches: self.pair_branches,
            index_paths: self.index_paths,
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
