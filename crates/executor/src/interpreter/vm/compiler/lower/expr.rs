//! Expression, operand, and construction lowering.

use super::*;

impl<'a> FunctionBuilder<'a> {
    /// Compile a read-only expression into either a direct local slot (no
    /// copy) or a freshly allocated temporary register. The caller releases
    /// back to its saved mark after consuming the operand.
    pub(crate) fn compile_operand(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<u16> {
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

    /// Classify a simple place-assignment operand into an ArgSource
    /// (#179): constants, locals, and captures carry their source line
    /// so runtime resolution preserves exact error line/precedence.
    pub(crate) fn simple_assign_source(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> Option<ArgSource> {
        if let Some(value) = try_const_eval(expr) {
            return Some(ArgSource::Const(self.add_const(value)));
        }
        let e = strip_parens(expr);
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

    /// Classify a pure operand expression into a metadata value source
    /// without emitting instructions. Qualifying shapes: constants,
    /// locals/captures/imports/globals, chained index reads with pure
    /// base/keys, and unshadowed builtin `length(arg)` with a simple
    /// argument. Anything else returns None so the caller falls back to
    /// the ordinary operand/register lowering.
    pub(crate) fn simple_value_source(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> Option<ValueSource> {
        if let Some(value) = try_const_eval(expr) {
            return Some(ValueSource::Const(self.add_const(value)));
        }
        let e = strip_parens(expr);
        if let ExprKind::Var(name) = &e.kind {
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
            return None;
        }
        if let Some((arg_expr, call_line)) = self.builtin_length_arg(shared, e) {
            if let Some(arg) = self.simple_assign_source(shared, arg_expr) {
                return Some(ValueSource::Length { arg, call_line });
            }
            return None;
        }
        if let ExprKind::Index(_, _) = &e.kind {
            let (base_expr, raw_steps) = index_chain_parts(e)?;
            let base_src = self.simple_value_source(shared, base_expr)?;
            let mut steps = Vec::with_capacity(raw_steps.len());
            for (key_expr, step_line) in raw_steps {
                let key_src = self.simple_value_source(shared, key_expr)?;
                // A deferred length() key could reorder its call errors
                // relative to the base read; keep it on the generic path.
                if matches!(key_src, ValueSource::Length { .. }) {
                    return None;
                }
                steps.push(IndexStep {
                    key: key_src,
                    line: step_line,
                });
            }
            let idx = self.index_paths.len() as u32;
            self.index_paths.push(IndexPathMeta {
                base: base_src,
                steps,
            });
            return Some(ValueSource::Index(idx));
        }
        None
    }

    pub(crate) fn emit_binary_src(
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

    pub(crate) fn emit_load_name(&mut self, shared: &SharedCtx<'_>, name: &str, dest: u16, line: usize) -> IResult<()> {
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

    pub(crate) fn emit_root_ref(&self, shared: &SharedCtx<'_>, name: &str) -> RootRef {
        if let Some(slot) = shared.scope.local_slot(name) {
            RootRef::Local(slot)
        } else if let Some(idx) = shared.scope.capture_map.get(name) {
            RootRef::Capture(*idx)
        } else {
            RootRef::Name(name.to_string())
        }
    }

    pub(crate) fn compile_expr(&mut self, shared: &SharedCtx<'_>, expr: &Expr, dest: u16) -> IResult<()> {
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
                // Fuse chained indexing `base[k0][k1]...` when every key
                // is a pure metadata source so deferred resolution keeps
                // source evaluation order. Single-index reads keep the
                // specialized GET_INDEX/GET_INDEX_CONST/GET_INDEX_COMPUTED
                // forms.
                if let Some((base_expr, raw_steps)) = index_chain_parts(expr) {
                    if raw_steps.len() >= 2 {
                        let key_sources: Option<Vec<ValueSource>> = raw_steps
                            .iter()
                            .map(|(key_expr, _)| {
                                let src = self.simple_value_source(shared, key_expr)?;
                                if matches!(src, ValueSource::Length { .. }) {
                                    None
                                } else {
                                    Some(src)
                                }
                            })
                            .collect();
                        if let Some(key_sources) = key_sources {
                            let mark = self.next_reg;
                            let base_src = if let Some(src) = self.simple_value_source(shared, base_expr) {
                                src
                            } else {
                                let r = self.compile_operand(shared, base_expr)?;
                                ValueSource::Reg(r)
                            };
                            let steps = raw_steps
                                .into_iter()
                                .zip(key_sources)
                                .map(|((_, step_line), key)| IndexStep { key, line: step_line })
                                .collect();
                            let meta_idx = self.index_paths.len() as u32;
                            self.index_paths.push(IndexPathMeta { base: base_src, steps });
                            self.emit(OP_GET_INDEX_PATH, dest as u32, meta_idx, 0, line);
                            self.release_to(mark);
                            return Ok(());
                        }
                    }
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

    pub(crate) fn compile_construct(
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

    pub(crate) fn emit_return_expr(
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

    /// Detect `range(...)` calls that resolve unambiguously to the
    /// builtin (not shadowed by locals/captures/imports/globals and not
    /// in a dynamic module): the for loop can then run a counted loop
    /// without materializing the intermediate list. Keyword/arity-error
    /// cases fall back to the ordinary call path to preserve diagnostics.
    pub(crate) fn builtin_range_call<'b>(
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
    pub(crate) fn builtin_length_arg<'b>(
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
}
