//! Assignment, destructuring, and bind-pattern lowering.

use super::*;

impl<'a> FunctionBuilder<'a> {
    pub(crate) fn compile_assign(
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
                                    let rhs_g = match self.simple_value_source(shared, rhs) {
                                        Some(ValueSource::Const(k)) => Some(GlobalRhs::Const(k)),
                                        Some(ValueSource::Reg(r)) => Some(GlobalRhs::DirectReg {
                                            reg: r,
                                            line: value_e.line as u32,
                                        }),
                                        Some(ValueSource::Capture { idx, line }) => {
                                            Some(GlobalRhs::Capture { idx, line })
                                        }
                                        Some(ValueSource::Global { slot: g, line }) => {
                                            Some(GlobalRhs::Global { slot: g, line })
                                        }
                                        Some(ValueSource::Import { name: n, line }) => {
                                            Some(GlobalRhs::Import { name: n, line })
                                        }
                                        // Index paths / length() need normal
                                        // RHS evaluation ordering; skip the
                                        // global self-assignment fusion.
                                        Some(ValueSource::Index(_))
                                        | Some(ValueSource::Length { .. })
                                        | Some(ValueSource::BinaryConst { .. })
                                        | None => None,
                                    };
                                    if let Some(rhs_g) = rhs_g {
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

    pub(crate) fn compile_bind_list_inline(&mut self, shared: &SharedCtx<'_>, target: &Expr, rhs: u16, line: usize) -> IResult<()> {
        // Destructuring assignment/loop patterns are lowered to a nested
        // PatternDesc list represented by an auxiliary pattern table shape.
        // To keep PatternDesc unchanged, emit a sequence that calls the
        // runtime destructure helper with a side table in proto.pattern_lists.
        let desc = self.build_bind_pattern(shared, target)?;
        let idx = self.push_pattern(desc);
        self.emit(OP_BIND_PATTERN, idx, rhs as u32, 0, line);
        Ok(())
    }

    pub(crate) fn build_bind_pattern(&mut self, shared: &SharedCtx<'_>, expr: &Expr) -> IResult<PatternDesc> {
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

    pub(crate) fn flatten_list_bind<'b>(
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
}
