//! Pattern/match lowering over the builder.

use super::*;

impl<'a> FunctionBuilder<'a> {
    pub(crate) fn push_pattern(&mut self, desc: PatternDesc) -> u32 {
        self.patterns.push(desc);
        (self.patterns.len() - 1) as u32
    }

    pub(crate) fn compile_destructure_pattern(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<PatternDesc> {
        self.build_bind_pattern(shared, expr)
    }

    /// Compile a for-loop pattern binding. The overwhelmingly common
    /// simple-variable case binds directly with one store instruction;
    /// complex destructuring keeps the generic pattern helper.
    pub(crate) fn compile_loop_binding(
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

    pub(crate) fn compile_match(
        &mut self,
        shared: &SharedCtx<'_>,
        scrutinee: &Expr,
        arms: &[MatchArm],
        line: usize,
        dest: u16,
    ) -> IResult<()> {
        self.compile_match_sink(shared, scrutinee, arms, line, MatchSink::Reg(dest))
    }

    pub(crate) fn compile_match_sink(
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

    pub(crate) fn pattern_binds_slot(&self, shared: &SharedCtx<'_>, pat: &Pattern, slot: u16) -> bool {
        match pat {
            Pattern::Binding(name) => shared.scope.local_slot(name) == Some(slot),
            Pattern::Variant { fields, .. } => fields
                .iter()
                .any(|(_, sub)| self.pattern_binds_slot(shared, sub, slot)),
            _ => false,
        }
    }

    pub(crate) fn compile_match_pattern(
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

    pub(crate) fn emit_head_path(&mut self, shared: &SharedCtx<'_>, segs: &[String], dest: u16, line: usize) -> IResult<()> {
        self.emit_load_name(shared, &segs[0], dest, line)?;
        for seg in &segs[1..] {
            let n = self.add_name(seg);
            self.emit(OP_GET_ATTR, dest as u32, dest as u32, n, line);
        }
        Ok(())
    }

    pub(crate) fn compile_child(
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
}
