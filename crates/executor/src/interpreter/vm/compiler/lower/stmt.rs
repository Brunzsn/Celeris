//! Statement and block lowering for the bytecode compiler.

use super::*;

impl<'a> FunctionBuilder<'a> {
    /// Compile a statement list; returns whether normal execution can fall
    /// through past the list (false when every path terminates).
    pub(crate) fn compile_block(&mut self, shared: &SharedCtx<'_>, stmts: &[Stmt]) -> IResult<bool> {
        let mut falls = true;
        for stmt in stmts {
            if !falls {
                break;
            }
            falls = self.compile_stmt(shared, stmt)?;
        }
        Ok(falls)
    }

    pub(crate) fn compile_stmt(&mut self, shared: &SharedCtx<'_>, stmt: &Stmt) -> IResult<bool> {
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

    pub(crate) fn compile_stmt_inner(&mut self, shared: &SharedCtx<'_>, stmt: &Stmt) -> IResult<bool> {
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
}
