//! VM value-source resolution, argument collection, global lookup helpers,
//! loop-target writes, and destination-register stores.

use super::*;

impl Interpreter {
    pub(in crate::interpreter) fn vm_write_loop_target(
        &mut self,
        fi: usize,
        meta: &ForMeta,
        base: usize,
        value: Value,
        line: usize,
    ) -> IResult<()> {
        if let Some(slot) = meta.target_global {
            let module_id = self.vm_frames[fi].module_id;
            let slots = &mut self.loader.modules[module_id].global_slots;
            let slot_idx = slot as usize;
            if slot_idx >= slots.len() {
                return Err(err_kind(line, "value", "internal error: global slot out of range"));
            }
            slots[slot_idx] = Some(value);
        } else {
            let target = meta.target_slot.map(|s| s as usize).unwrap_or(base + 3);
            self.vm_frames[fi].registers[target] = Some(value);
        }
        Ok(())
    }

    /// Clear temporaries in `base..end` and run the statement-boundary
    /// cycle collector safepoint when due (shared by CLEAR_TEMPS and
    /// fused loop bottoms, #152). `end == 0` is the legacy unbounded
    /// range (frame end); compiler-emitted clears always carry the
    /// precise exclusive end: the highest temp slot the emitting
    /// statement/loop body could have written plus one, so slots above
    /// it (which this statement cannot have dirtied — earlier
    /// boundaries and the exception-handler waterline clear own
    /// those) are never touched. Empty slots are not rewritten
    /// (matching frame recycling, #142). The collector safepoint is
    /// attempted at every boundary exactly as before, but the call is
    /// skipped unless `scoped_sweep_armed` proves a sweep is due:
    /// below the per-kind threshold of 16 the old three-counter check
    /// returned without work, and the armed bool is set at precisely
    /// the creations that would have crossed it.
    pub(in crate::interpreter) fn vm_clear_temps_range(&mut self, fi: usize, base: usize, end: usize) {
        let registers = &mut self.vm_frames[fi].registers;
        let end = if end == 0 {
            registers.len()
        } else {
            end.min(registers.len())
        };
        if base < end {
            for slot in &mut registers[base..end] {
                if slot.is_some() {
                    *slot = None;
                }
            }
        }
        if self.collector.scoped_sweep_armed() {
            self.scoped_cycle_safepoint();
        }
    }

    /// Resolve a fused global-arithmetic rhs (#155) by reusing the
    /// value-source reader: a deferred source reads exactly as its
    /// former temp-load or BINARY_SRC form did (same kind, message,
    /// and line), with DirectReg carrying its binary-expression
    /// line and an evaluated Reg temp using the instruction line.
    pub(in crate::interpreter) fn vm_global_rhs_value(
        &self,
        fi: usize,
        proto: &Proto,
        rhs: &GlobalRhs,
        instr_line: usize,
    ) -> IResult<Value> {
        let (source, op_line) = match rhs {
            GlobalRhs::Const(k) => (ValueSource::Const(*k), instr_line),
            GlobalRhs::Reg(r) => (ValueSource::Reg(*r), instr_line),
            GlobalRhs::DirectReg { reg, line } => {
                (ValueSource::Reg(*reg), *line as usize)
            }
            GlobalRhs::Global { slot, line } => {
                (ValueSource::Global { slot: *slot, line: *line }, instr_line)
            }
            GlobalRhs::Import { name, line } => {
                (ValueSource::Import { name: *name, line: *line }, instr_line)
            }
            GlobalRhs::Capture { idx, line } => {
                (ValueSource::Capture { idx: *idx, line: *line }, instr_line)
            }
        };
        self.vm_value_source(fi, proto, &source, op_line)
    }

    /// Undefined-old reader for fused global arithmetic (#155): the
    /// former inline slot read, with the error at the meta lhs line.
    pub(in crate::interpreter) fn vm_global_old_value(
        &self,
        module_id: usize,
        slot: usize,
        lhs_line: usize,
    ) -> IResult<Value> {
        match self.loader.modules[module_id].global_slots.get(slot).and_then(|v| v.clone()) {
            Some(v) => Ok(v),
            None => {
                let name = self.loader.modules[module_id]
                    .global_names
                    .get(slot)
                    .cloned()
                    .unwrap_or_else(|| "<global>".to_string());
                Err(err_kind(
                    lhs_line,
                    "undefined",
                    format!("undefined variable '{}'", name),
                ))
            }
        }
    }

    pub(in crate::interpreter) fn vm_value_source(
        &self,
        fi: usize,
        proto: &Proto,
        source: &ValueSource,
        op_line: usize,
    ) -> IResult<Value> {
        match source {
            ValueSource::Reg(reg) => self.reg_get_named(fi, proto, *reg as u32, op_line),
            ValueSource::Const(idx) => Ok(proto.constants[*idx as usize].clone()),
            ValueSource::Capture { idx, line } => self.vm_frames[fi]
                .captures
                .get(*idx as usize)
                .and_then(|v| v.clone())
                .ok_or_else(|| {
                    uninitialized_error(
                        *line as usize,
                        proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                    )
                }),
            ValueSource::Global { slot, line } => {
                let module_id = self.vm_frames[fi].module_id;
                match self.loader.modules[module_id].global_slots.get(*slot as usize).and_then(|v| v.clone()) {
                    Some(v) => Ok(v),
                    None => {
                        let name = self.loader.modules[module_id]
                            .global_names
                            .get(*slot as usize)
                            .cloned()
                            .unwrap_or_else(|| "<global>".to_string());
                        Err(err_kind(*line as usize, "undefined", format!("undefined variable '{}'", name)))
                    }
                }
            }
            ValueSource::Import { name, line } => {
                let name = &proto.names[*name as usize];
                let module_id = self.vm_frames[fi].module_id;
                self.loader.modules[module_id]
                    .imports
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err_kind(*line as usize, "undefined", format!("undefined variable '{}'", name)))
            }
            ValueSource::Index(idx) => {
                let path = &proto.index_paths[*idx as usize];
                self.vm_index_path(fi, proto, path, op_line)
            }
            ValueSource::Length { arg, call_line } => {
                let call_line = *call_line as usize;
                let value = self.vm_arg_value(fi, proto, arg, call_line)?;
                let n = match &value {
                    Value::Str(s) => s.char_len(),
                    Value::Bytes(data) => data.len(),
                    Value::List(items) => items.len(),
                    Value::Map(pairs) => pairs.len(),
                    other => {
                        return Err(err_kind(
                            call_line,
                            "type",
                            format!("length() of {} (type {})", other.repr(), other.type_name()),
                        ))
                    }
                };
                Ok(Value::int(n as i64))
            }
            ValueSource::BinaryConst { op, reg, k, line } => {
                let inner_line = *line as usize;
                let lhs = self.reg_get_named(fi, proto, *reg as u32, inner_line)?;
                apply_binary(*op, &lhs, &proto.constants[*k as usize], inner_line)
            }
        }
    }

    pub(in crate::interpreter) fn vm_binary_src_value(
        &self,
        fi: usize,
        proto: &Proto,
        meta: &BinarySrcMeta,
        line: usize,
    ) -> IResult<Value> {
        let (lhs, rhs) = if meta.rhs_first {
            let rhs = self.vm_value_source(fi, proto, &meta.rhs, line)?;
            let lhs = self.vm_value_source(fi, proto, &meta.lhs, line)?;
            (lhs, rhs)
        } else {
            let lhs = self.vm_value_source(fi, proto, &meta.lhs, line)?;
            let rhs = self.vm_value_source(fi, proto, &meta.rhs, line)?;
            (lhs, rhs)
        };
        match binary_opcode_of(meta.op)
            .and_then(|opc| fast_binary_value(opc, &lhs, &rhs))
        {
            Some(out) => Ok(out),
            None => apply_binary(meta.op, &lhs, &rhs, line),
        }
    }

    pub(in crate::interpreter) fn vm_cmp_chain_truthy(
        &self,
        fi: usize,
        proto: &Proto,
        meta: &CmpChainMeta,
    ) -> IResult<bool> {
        let mut out = meta.all;
        for term in &meta.terms {
            let term_line = term.line as usize;
            let lhs = self.vm_value_source(fi, proto, &term.lhs, term_line)?;
            let rhs = self.vm_value_source(fi, proto, &term.rhs, term_line)?;
            let truthy = apply_binary(term.op, &lhs, &rhs, term_line)?.truthy();
            if meta.all {
                if !truthy {
                    out = false;
                    break;
                }
            } else if truthy {
                out = true;
                break;
            }
        }
        Ok(out)
    }

    pub(in crate::interpreter) fn vm_arg_value(
        &self,
        fi: usize,
        proto: &Proto,
        arg: &ArgSource,
        line: usize,
    ) -> IResult<Value> {
        match arg {
            ArgSource::Reg(reg) => self.reg_get_named(fi, proto, *reg as u32, line),
            ArgSource::Const(idx) => Ok(proto.constants[*idx as usize].clone()),
            ArgSource::Local { slot, line: arg_line } => {
                self.reg_get_named(fi, proto, *slot as u32, *arg_line as usize)
            }
            ArgSource::Capture { idx, line: arg_line } => self.vm_frames[fi]
                .captures
                .get(*idx as usize)
                .and_then(|v| v.clone())
                .ok_or_else(|| {
                    uninitialized_error(
                        *arg_line as usize,
                        proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                    )
                }),
        }
    }

    /// Evaluate positional argument sources in source order into
    /// sized stack storage (#153): zero to four arguments initialise
    /// exactly the supplied slots (no unused Value::None slots, no
    /// heap allocation); more fall back to a Vec pre-sized to the
    /// argument count. Evaluation order and error precedence are
    /// unchanged: each source is read strictly left to right, and
    /// on error the already-evaluated arguments drop as this helper
    /// returns, exactly as the former stack array dropped then.
    pub(in crate::interpreter) fn vm_small_args(
        &self,
        fi: usize,
        proto: &Proto,
        arg_sources: &[ArgSource],
        line: usize,
    ) -> IResult<SmallArgs> {
        match arg_sources.len() {
            0 => Ok(SmallArgs::Empty),
            1 => Ok(SmallArgs::One(
                self.vm_arg_value(fi, proto, &arg_sources[0], line)?,
            )),
            2 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                Ok(SmallArgs::Two([first, second]))
            }
            3 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                let third = self.vm_arg_value(fi, proto, &arg_sources[2], line)?;
                Ok(SmallArgs::Three([first, second, third]))
            }
            4 => {
                let first = self.vm_arg_value(fi, proto, &arg_sources[0], line)?;
                let second = self.vm_arg_value(fi, proto, &arg_sources[1], line)?;
                let third = self.vm_arg_value(fi, proto, &arg_sources[2], line)?;
                let fourth = self.vm_arg_value(fi, proto, &arg_sources[3], line)?;
                Ok(SmallArgs::Four([first, second, third, fourth]))
            }
            _ => {
                let mut values = Vec::with_capacity(arg_sources.len());
                for arg in arg_sources {
                    values.push(self.vm_arg_value(fi, proto, arg, line)?);
                }
                Ok(SmallArgs::Many(values))
            }
        }
    }

    pub(in crate::interpreter) fn vm_attr_lookup(&mut self, value: Value, name: &str, line: usize) -> IResult<Value> {
        if let Value::Module(mv) = &value {
            return self.module_export_value(mv, name, line);
        }
        if matches!(&value, Value::Host(_)) {
            return self.host_property(&value, name, line);
        }
        get_attribute(&value, name, line)
    }

    pub(in crate::interpreter) fn vm_validate_deferred_args(
        &self,
        fi: usize,
        proto: &Proto,
        args: &[ArgSource],
    ) -> IResult<()> {
        for arg in args {
            match arg {
                ArgSource::Local { slot, line } => {
                    if self.vm_frames[fi]
                        .registers
                        .get(*slot as usize)
                        .and_then(|v| v.as_ref())
                        .is_none()
                    {
                        return Err(unset_reg_error(proto, *slot as u32, *line as usize));
                    }
                }
                ArgSource::Capture { idx, line } => {
                    if self.vm_frames[fi]
                        .captures
                        .get(*idx as usize)
                        .and_then(|v| v.as_ref())
                        .is_none()
                    {
                        return Err(uninitialized_error(
                            *line as usize,
                            proto.capture_names.get(*idx as usize).map(|s| s.as_str()).unwrap_or("<capture>"),
                        ));
                    }
                }
                ArgSource::Reg(_) | ArgSource::Const(_) => {}
            }
        }
        Ok(())
    }

    pub(in crate::interpreter) fn vm_collect_args(
        &self,
        fi: usize,
        proto: &Proto,
        arg_sources: &[ArgSource],
        kw_specs: &[(u16, String)],
        line: usize,
    ) -> IResult<EvaluatedArgs> {
        // Dense arg-position -> keyword-name table built once, so each
        // argument resolves in O(1): O(args + keywords) overall instead
        // of the previous per-argument linear scan O(args * keywords).
        // First entry wins for a repeated position and out-of-range
        // positions are ignored, matching the previous `find` exactly.
        // The empty-keyword common case allocates no table. Evaluation
        // still happens once per argument in source order.
        let kw_at: Vec<Option<&str>> = if kw_specs.is_empty() {
            Vec::new()
        } else {
            let mut table = vec![None; arg_sources.len()];
            for (pos, name) in kw_specs {
                if let Some(slot) = table.get_mut(*pos as usize) {
                    if slot.is_none() {
                        *slot = Some(name.as_str());
                    }
                }
            }
            table
        };
        let mut positional = Vec::with_capacity(arg_sources.len());
        let mut keywords = Vec::with_capacity(kw_specs.len());
        for (i, arg) in arg_sources.iter().enumerate() {
            let value = self.vm_arg_value(fi, proto, arg, line)?;
            match kw_at.get(i).copied().flatten() {
                Some(name) => keywords.push((name.to_string(), value)),
                None => positional.push(value),
            }
        }
        Ok(EvaluatedArgs { positional, keywords })
    }

    pub(in crate::interpreter) fn vm_build_args(&self, fi: usize, proto: &Proto, meta: &CallMeta, line: usize) -> IResult<EvaluatedArgs> {
        self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)
    }

    /// Assigned module-global slot for `name` in this frame's module
    /// (#145): one `global_index` lookup, `Some` only when the slot
    /// currently holds a value — exactly the condition under which
    /// `vm_root_info` resolves a name as `RootKind::Global` (a
    /// declared but unassigned slot still falls through to
    /// imported/builtin/undefined resolution in the generic paths).
    pub(in crate::interpreter) fn vm_global_assigned_slot(&self, fi: usize, name: &str) -> Option<usize> {
        let module_id = self.vm_frames[fi].module_id;
        let env = &self.loader.modules[module_id];
        env.global_index.get(name).copied().filter(|&slot| {
            env.global_slots.get(slot).and_then(|v| v.as_ref()).is_some()
        })
    }

    pub(in crate::interpreter) fn vm_assign_binding(&mut self, fi: usize, target: &BindingTarget, value: Value, line: usize) -> IResult<()> {
        match target {
            BindingTarget::Local(slot) => {
                let slot = *slot as usize;
                if slot >= self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers.resize(slot + 1, None);
                }
                self.vm_frames[fi].registers[slot] = Some(value);
                Ok(())
            }
            BindingTarget::Global(slot) => {
                let module_id = self.vm_frames[fi].module_id;
                let slot = *slot as usize;
                if slot >= self.loader.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.loader.modules[module_id].global_slots[slot] = Some(value);
                Ok(())
            }
            BindingTarget::Imported(name) => {
                Err(err_kind(line, "immutable", format!("cannot assign to imported binding '{}'", name)))
            }
        }
    }

    pub(in crate::interpreter) fn vm_store_dest(&mut self, fi: usize, dest: u16, value: Value) {
        self.reg_set(fi, dest as u32, value);
    }
}
