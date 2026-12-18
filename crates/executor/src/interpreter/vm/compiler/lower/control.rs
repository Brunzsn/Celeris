//! Try/catch/finally control-flow lowering.

use super::*;

impl<'a> FunctionBuilder<'a> {
    pub(crate) fn compile_try(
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

    pub(crate) fn emit_bind_caught(&mut self, shared: &SharedCtx<'_>, name: &str, line: usize) -> IResult<()> {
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
}
