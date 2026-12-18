//! Call and method-call lowering.

use super::*;

impl<'a> FunctionBuilder<'a> {
    /// Statically resolved callees whose load is pure and always defined:
    /// builtins and already-bound imports. Locals/captures/globals are left
    /// dynamic so their uninitialized/undefined errors keep exact
    /// left-to-right ordering before argument evaluation.
    pub(crate) fn static_callee(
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

    pub(crate) fn arg_pure_read(&self, shared: &SharedCtx<'_>, expr: &Expr) -> bool {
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
    pub(crate) fn compile_call_args(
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

    pub(crate) fn compile_call(&mut self, shared: &SharedCtx<'_>, callee: &Expr, args: &[CallArg], line: usize, dest: u16) -> IResult<()> {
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

    pub(crate) fn compile_method_call(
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
}
