//! Canonical VM instruction dispatch loop, execution entry points, and
//! instruction decoding. `fast_path` is the fused optimization strategy.

use super::*;

pub(in crate::interpreter) enum Step {
    Continue,
    Finished(Value),
    /// The running task suspended at `await`; its frame segment stays
    /// on the VM stack for the scheduler slice to save into the task.
    Suspended,
}

/// Terminal outcome of one [`Interpreter::vm_dispatch_loop`] run (#141):
/// the single tight dispatch loop shared by the synchronous runner and
/// the task-slice runner, which only map this outcome onto their own
/// return types.
pub(in crate::interpreter) enum DispatchEnd {
    Finished(Value),
    Suspended,
    Failed(RuntimeError),
}

/// Dispatch loop state carried across instructions while the active
/// frame stays put: the current proto `Rc` is cached (refreshed only on
/// frame/proto changes) and the instruction pointer lives in a local
/// instead of being reloaded/stored in the frame every step.
pub(in crate::interpreter) struct VmDispatch {
    pub(in crate::interpreter) depth: usize,
    pub(in crate::interpreter) proto_id: usize,
    pub(in crate::interpreter) proto: Rc<Proto>,
    /// Previous frame transition's proto (#142): call/return and
    /// mutual-recursion ping-pong revisit the last two protos, so
    /// swapping this cache back in avoids an `Rc<Proto>` clone and
    /// drop on every transition. Protos are immutable and ids are
    /// append-only, so a cached pair stays valid for the dispatch.
    pub(in crate::interpreter) prev_proto_id: usize,
    pub(in crate::interpreter) prev_proto: Option<Rc<Proto>>,
    pub(in crate::interpreter) ip: usize,
}

impl VmDispatch {
    pub(in crate::interpreter) fn new(interp: &Interpreter) -> Option<Self> {
        let depth = interp.vm_frames.len();
        if depth == 0 {
            return None;
        }
        let fi = depth - 1;
        let proto_id = interp.vm_frames[fi].proto_id;
        let proto = interp.vm_protos.get(proto_id)?.clone();
        let ip = interp.vm_frames[fi].ip;
        Some(Self { depth, proto_id, proto, prev_proto_id: usize::MAX, prev_proto: None, ip })
    }

    /// Refresh after a frame push/pop/error-handler transition: the
    /// current frame's proto and saved ip become the dispatch state.
    pub(in crate::interpreter) fn refresh(&mut self, interp: &Interpreter) {
        let depth = interp.vm_frames.len();
        self.depth = depth;
        if depth == 0 {
            return;
        }
        let fi = depth - 1;
        let proto_id = interp.vm_frames[fi].proto_id;
        if proto_id != self.proto_id {
            if self.prev_proto_id == proto_id && self.prev_proto.is_some() {
                std::mem::swap(&mut self.proto, self.prev_proto.as_mut().expect("checked above"));
                std::mem::swap(&mut self.proto_id, &mut self.prev_proto_id);
            } else {
                let old_proto = std::mem::replace(&mut self.proto, interp.vm_protos[proto_id].clone());
                self.prev_proto = Some(old_proto);
                self.prev_proto_id = self.proto_id;
                self.proto_id = proto_id;
            }
        }
        self.ip = interp.vm_frames[fi].ip;
    }
}

pub(in crate::interpreter) enum VmFlow {
    Break,
    Continue,
    Return,
}

#[inline(always)]
pub(in crate::interpreter) fn decode_instruction(code: &[u32], start: usize) -> IResult<(u8, u32, u32, u32, usize, u32)> {
    let Some(&word) = code.get(start) else {
        return Err(err_kind(0, "value", "internal error: bytecode overrun"));
    };
    let op = (word & 0xFF) as u8;
    if op != OP_WIDE {
        return Ok((
            op,
            (word >> 8) & 0xFF,
            (word >> 16) & 0xFF,
            (word >> 24) & 0xFF,
            start + 1,
            word,
        ));
    }
    decode_instruction_wide(code, start)
}

#[cold]
pub(in crate::interpreter) fn decode_instruction_wide(code: &[u32], start: usize) -> IResult<(u8, u32, u32, u32, usize, u32)> {
    let mut ip = start;
    let mut overrides: [Option<u32>; 3] = [None, None, None];
    loop {
        if ip >= code.len() {
            return Err(err_kind(0, "value", "internal error: bytecode overrun"));
        }
        let word = code[ip];
        let op = (word & 0xFF) as u8;
        if op == OP_WIDE {
            let slot = ((word >> 8) & 0xFF) as usize;
            if ip + 1 >= code.len() {
                return Err(err_kind(0, "value", "internal error: truncated wide operand"));
            }
            if slot < 3 {
                overrides[slot] = Some(code[ip + 1]);
            }
            ip += 2;
            continue;
        }
        let mut a = (word >> 8) & 0xFF;
        let mut b = (word >> 16) & 0xFF;
        let mut c = (word >> 24) & 0xFF;
        if let Some(v) = overrides[0] {
            a = v;
        }
        if let Some(v) = overrides[1] {
            b = v;
        }
        if let Some(v) = overrides[2] {
            c = v;
        }
        return Ok((op, a, b, c, ip + 1, word));
    }
}

pub(in crate::interpreter) fn sign_extend24(raw: u32) -> i32 {
    let v = raw & 0x00FF_FFFF;
    if v & 0x0080_0000 != 0 {
        (v | 0xFF00_0000) as i32
    } else {
        v as i32
    }
}

pub(in crate::interpreter) fn sign_extend16(raw: u32) -> i32 {
    let v = raw & 0xFFFF;
    if v & 0x8000 != 0 {
        (v | 0xFFFF_0000) as i32
    } else {
        v as i32
    }
}

impl Interpreter {
    pub(in crate::interpreter) fn vm_run_repl(&mut self, stmts: &[Stmt]) -> IResult<Option<Value>> {
        let decls = crate::interpreter::extract_import_decls(stmts);
        let has_trailing_expr = stmts
            .last()
            .map(|s| matches!(s.kind, levitas_syntax::ast::StmtKind::Expr(_)))
            .unwrap_or(false);
        let mut loaded: Vec<crate::interpreter::LoadedModule> = Vec::new();
        let mut steps: Vec<InitStep> = Vec::new();
        if !decls.is_empty() {
            let (prepared_loaded, resolved) = self.prepare_repl_imports(stmts, &decls)?;
            loaded = prepared_loaded;
            // One shared planned set across decls: a dependency shared by
            // two imports initializes once, at its first step position.
            let mut planned: HashSet<usize> = HashSet::new();
            let by_id = crate::interpreter::loaded_module_index(&loaded);
            for decl in resolved {
                let dep_id = decl.dep_id.expect("resolved repl import");
                self.expand_module_init_steps(&mut loaded, &by_id, dep_id, &mut steps, &mut planned);
                steps.push(InitStep::Bind { importer: 0, decl });
            }
        }
        // The REPL input itself runs as the final module-init step of
        // the same root task, so top-level await in imports and in the
        // input suspends one task (SPEC 6.7/9.7).
        loaded.push(crate::interpreter::LoadedModule { id: 0, stmts: stmts.to_vec(), decls: Vec::new() });
        steps.push(InitStep::Run { module_id: 0, dynamic: true, flow_line_zero: false, repl_result: true });
        let loaded_ids: Vec<usize> = loaded.iter().map(|m| m.id).collect();
        match self.vm_drive_module_init(loaded, steps) {
            Ok(value) => Ok(if has_trailing_expr { Some(value) } else { None }),
            Err(err) => {
                // As with load-time failures: modules this input loaded
                // but never finished initializing leave the session cache
                // so a retry reloads them; initialized modules stay.
                self.evict_uninitialized_from_module_cache(&loaded_ids);
                Err(err)
            }
        }
    }

    pub(in crate::interpreter) fn vm_run_stmts(&mut self, stmts: &[Stmt]) -> IResult<()> {
        // Like the REPL path (vm_run_repl) minus the trailing-result
        // reporting: top-level import declarations must be resolved,
        // their dependencies initialized, and their bindings bound
        // into module 0 before the statements run, or imported names
        // are undefined at their first use (the lv test runner drives
        // scripts through this entry point).
        let decls = crate::interpreter::extract_import_decls(stmts);
        let mut loaded: Vec<crate::interpreter::LoadedModule> = Vec::new();
        let mut steps: Vec<InitStep> = Vec::new();
        if !decls.is_empty() {
            let (prepared_loaded, resolved) = self.prepare_repl_imports(stmts, &decls)?;
            loaded = prepared_loaded;
            let mut planned: HashSet<usize> = HashSet::new();
            let by_id = crate::interpreter::loaded_module_index(&loaded);
            for decl in resolved {
                let dep_id = decl.dep_id.expect("resolved import");
                self.expand_module_init_steps(&mut loaded, &by_id, dep_id, &mut steps, &mut planned);
                steps.push(InitStep::Bind { importer: 0, decl });
            }
        }
        loaded.push(crate::interpreter::LoadedModule { id: 0, stmts: stmts.to_vec(), decls: Vec::new() });
        steps.push(InitStep::Run { module_id: 0, dynamic: true, flow_line_zero: true, repl_result: false });
        let loaded_ids: Vec<usize> = loaded.iter().map(|m| m.id).collect();
        match self.vm_drive_module_init(loaded, steps) {
            Ok(_) => Ok(()),
            Err(err) => {
                // As in vm_run_repl: modules loaded but never finished
                // initializing leave the cache so a retry reloads them.
                self.evict_uninitialized_from_module_cache(&loaded_ids);
                Err(err)
            }
        }
    }

    /// The single tight dispatch loop (#141): one envelope serving
    /// both the synchronous runner and the task-slice runner. Common
    /// pure instructions complete inline on the current frame's
    /// register slice (no IResult<Step> round-trip, no line_for
    /// lookup; the frame is still re-indexed once per instruction to
    /// borrow that slice); everything else delegates to vm_step, whose
    /// result drives the frame-transition / error-handler refresh
    /// exactly as the former duplicated loops did. The frame ip and
    /// last_ip are synchronized on suspension and error so handler
    /// lookup and task resumption observe identical state.
    pub(in crate::interpreter) fn vm_dispatch_loop(&mut self, base_depth: usize) -> DispatchEnd {
        let mut dispatch = VmDispatch::new(self);
        loop {
            let Some(d) = dispatch.as_mut() else {
                return DispatchEnd::Failed(err_kind(0, "value", "internal error: empty VM stack"));
            };
            let mut start_ip = d.ip;
            if d.depth > 0 && self.vm_frames.len() == d.depth {
                let fi = d.depth - 1;
                // Single gate bool (#152): inactive iff no parent signal
                // is installed and no sticky request was recorded.
                let safepoint_inactive = !self.safepoint_checks_active;
                let sweep_armed = self.collector.scoped_sweep_armed();
                let module_id = self.vm_frames[fi].module_id;
                let frame = &mut self.vm_frames[fi];
                // The frame's module-global slots for the #155
                // global fast arms; a missing module (invalid
                // frame state the slow arms would reject) gets
                // an empty slice so every global arm delegates.
                let mut empty_slots: [Option<Value>; 0] = [];
                let global_slots: &mut [Option<Value>] =
                    match self.loader.modules.get_mut(module_id) {
                        Some(env) => &mut env.global_slots,
                        None => &mut empty_slots,
                    };
                let proto = &d.proto;
                let mut ip = d.ip;
                // Run consecutive fast instructions without re-entering
                // the outer dispatch bookkeeping (frame/proto/module
                // lookups, depth checks, VmDispatch access). Stop at the
                // first slow/wide instruction and let vm_step handle it.
                loop {
                    let Some(&word) = proto.code.get(ip) else { break };
                    if (word & 0xFF) as u8 == OP_WIDE {
                        break;
                    }
                    if !try_fast_step(
                        &mut frame.registers,
                        &frame.captures,
                        &mut frame.loop_states,
                        proto,
                        word,
                        ip,
                        &mut ip,
                        safepoint_inactive,
                        sweep_armed,
                        global_slots,
                    ) {
                        break;
                    }
                    #[cfg(feature = "vm-counters")]
                    self.exec_counters.record_step((word & 0xFF) as u8);
                }
                d.ip = ip;
                start_ip = ip;
            }
            let result = self.vm_step(&d.proto, &mut d.ip);
            match result {
                Ok(Step::Continue) => {
                    if self.vm_frames.len() != d.depth {
                        d.refresh(self);
                    }
                }
                Ok(Step::Finished(value)) => return DispatchEnd::Finished(value),
                Ok(Step::Suspended) => {
                    if self.vm_frames.len() == d.depth {
                        if let Some(frame) = self.vm_frames.last_mut() {
                            frame.last_ip = start_ip;
                            frame.ip = d.ip;
                        }
                    }
                    return DispatchEnd::Suspended;
                }
                Err(err) => {
                    if self.vm_frames.len() == d.depth {
                        if let Some(frame) = self.vm_frames.last_mut() {
                            frame.last_ip = start_ip;
                            frame.ip = d.ip;
                        }
                    }
                    if self.vm_frames.len() <= base_depth {
                        return DispatchEnd::Failed(err);
                    }
                    match self.vm_handle_error(err, base_depth) {
                        Ok(()) => match dispatch.as_mut() {
                            Some(d) => d.refresh(self),
                            None => dispatch = VmDispatch::new(self),
                        },
                        Err(err) => return DispatchEnd::Failed(err),
                    }
                }
            }
        }
    }

    pub(in crate::interpreter) fn vm_run_until(&mut self, base_depth: usize) -> IResult<Value> {
        match self.vm_dispatch_loop(base_depth) {
            DispatchEnd::Finished(value) => Ok(value),
            DispatchEnd::Suspended => {
                Err(err_kind(0, "task", "internal error: await suspended outside a task slice"))
            }
            DispatchEnd::Failed(err) => Err(err),
        }
    }

    pub(in crate::interpreter) fn vm_handle_error(&mut self, err: RuntimeError, base_depth: usize) -> IResult<()> {
        loop {
            if self.vm_frames.len() <= base_depth {
                return Err(err);
            }
            let fi = self.vm_frames.len() - 1;
            let proto_id = self.vm_frames[fi].proto_id;
            let proto = self.vm_protos[proto_id].clone();
            let ip = self.vm_frames[fi].last_ip as u32;
            let mut found: Option<ExceptionHandler> = None;
            for h in &proto.exception_table {
                if ip >= h.start && ip < h.end {
                    let replace = match &found {
                        None => true,
                        Some(prev) => h.start > prev.start || (h.start == prev.start && h.end < prev.end),
                    };
                    if replace {
                        found = Some(h.clone());
                    }
                }
            }
            if let Some(h) = found {
                let waterline = h.waterline as usize;
                if waterline < self.vm_frames[fi].registers.len() {
                    for slot in &mut self.vm_frames[fi].registers[waterline..] {
                        *slot = None;
                    }
                }
                match h.action {
                    HandlerAction::Catch => {
                        self.vm_frames[fi].caught_error = Some(err.to_value());
                        self.vm_frames[fi].ip = h.target as usize;
                    }
                    HandlerAction::Finally(tid) => {
                        let state = &mut self.vm_frames[fi].try_states[tid as usize];
                        state.completion = Completion::Error;
                        state.value = None;
                        state.line = err.line();
                        state.error = Some(err);
                        state.from_finally = false;
                        self.vm_frames[fi].ip = h.target as usize;
                    }
                }
                return Ok(());
            }
            if let Some(frame) = self.vm_frames.pop() {
                self.vm_recycle_frame(frame);
            }
        }
    }

    pub(in crate::interpreter) fn vm_step(&mut self, proto: &Proto, ip: &mut usize) -> IResult<Step> {
        let depth = self.vm_frames.len();
        if depth == 0 {
            return Err(err_kind(0, "value", "internal error: empty VM stack"));
        }
        let fi = depth - 1;
        let start_ip = *ip;
        let (op, a, b, c, next_ip, word) = decode_instruction(&proto.code, start_ip)?;
        #[cfg(feature = "vm-counters")]
        self.exec_counters.record_step(op);
        *ip = next_ip;
        let line = proto.line_for(start_ip);
        let actual_ip = next_ip - 1;
        // Frame `ip`/`last_ip` stay in the dispatch loop's local cursor
        // during straight-line execution; they are synchronized when a
        // frame is pushed/popped, suspended, or reports an error.
        // VM cancellation safepoints (SPEC 6.7) are checked inside
        // `OP_LOOP_JUMP` and synchronous `OP_CALL` only.

        match op {
            OP_LOAD_CONST => {
                let value = proto.constants[b as usize].clone();
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_LOAD_NONE => self.vm_frames[fi].registers[a as usize] = Some(Value::None),
            OP_LOAD_TRUE => self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(true)),
            OP_LOAD_FALSE => self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(false)),
            OP_LOAD_LOCAL => {
                let slot = b as usize;
                let value = self.vm_frames[fi].registers[slot].clone().ok_or_else(|| {
                    uninitialized_error(line, proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>"))
                })?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_STORE_LOCAL => {
                let value = self.vm_frames[fi].registers[b as usize].clone();
                self.vm_frames[fi].registers[a as usize] = value;
            }
            OP_LOAD_CAPTURE => {
                let idx = b as usize;
                let value = self.vm_frames[fi].captures.get(idx).and_then(|v| v.clone()).ok_or_else(|| {
                    uninitialized_error(line, proto.capture_names.get(idx).map(|s| s.as_str()).unwrap_or("<capture>"))
                })?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_LOAD_GLOBAL => {
                let slot = b as usize;
                let module_id = self.vm_frames[fi].module_id;
                let value = match self.loader.modules[module_id].global_slots.get(slot).and_then(|v| v.clone()) {
                    Some(v) => v,
                    None => {
                        let name = self.loader.modules[module_id]
                            .global_names
                            .get(slot)
                            .cloned()
                            .unwrap_or_else(|| "<global>".to_string());
                        return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)));
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_STORE_GLOBAL => {
                let value = self.vm_frames[fi].registers[b as usize].take();
                let module_id = self.vm_frames[fi].module_id;
                let slot = a as usize;
                if slot >= self.loader.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.loader.modules[module_id].global_slots[slot] = value;
            }
            OP_LOAD_IMPORT => {
                let name = &proto.names[b as usize];
                let module_id = self.vm_frames[fi].module_id;
                let value = self.loader.modules[module_id]
                    .imports
                    .get(name)
                    .cloned()
                    .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", name)))?;
                self.reg_set(fi, a, value);
            }
            OP_LOAD_NAME => {
                let name = proto.names[b as usize].clone();
                let module_id = self.vm_frames[fi].module_id;
                let value = {
                    let env = &self.loader.modules[module_id];
                    if let Some(v) = env.global_get(&name) {
                        Some(v.clone())
                    } else if let Some(v) = env.imports.get(&name) {
                        Some(v.clone())
                    } else if let Some(s) = builtin_static(&name) {
                        Some(Value::BuiltinRef(s))
                    } else {
                        None
                    }
                };
                match value {
                    Some(v) => self.reg_set(fi, a, v),
                    None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name))),
                }
            }
            OP_LOAD_UNDEFINED => {
                let name = &proto.names[a as usize];
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)));
            }
            OP_CLEAR_TEMPS => {
                // a=base, b=exclusive end (0 = frame end, legacy).
                self.vm_clear_temps_range(fi, a as usize, b as usize);
            }
            OP_UNARY_NEG | OP_UNARY_NOT | OP_UNARY_BITNOT => {
                let uop = match op {
                    OP_UNARY_NEG => UnaryOp::Neg,
                    OP_UNARY_NOT => UnaryOp::Not,
                    _ => UnaryOp::BitNot,
                };
                let out = {
                    let v = self.vm_frames[fi].registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    match fast_unary_value(op, v) {
                        Some(out) => out,
                        None => apply_unary(uop, v, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_ADD | OP_SUB | OP_MUL | OP_DIV | OP_REM | OP_POW | OP_BITAND | OP_BITOR
            | OP_BITXOR | OP_SHL | OP_SHR | OP_EQ | OP_NOT_EQ | OP_LT | OP_LT_EQ | OP_GT
            | OP_GT_EQ | OP_IN => {
                let bop = match op {
                    OP_ADD => BinaryOp::Add,
                    OP_SUB => BinaryOp::Sub,
                    OP_MUL => BinaryOp::Mul,
                    OP_DIV => BinaryOp::Div,
                    OP_REM => BinaryOp::Rem,
                    OP_POW => BinaryOp::Pow,
                    OP_BITAND => BinaryOp::BitAnd,
                    OP_BITOR => BinaryOp::BitOr,
                    OP_BITXOR => BinaryOp::BitXor,
                    OP_SHL => BinaryOp::Shl,
                    OP_SHR => BinaryOp::Shr,
                    OP_EQ => BinaryOp::Eq,
                    OP_NOT_EQ => BinaryOp::NotEq,
                    OP_LT => BinaryOp::Lt,
                    OP_LT_EQ => BinaryOp::LtEq,
                    OP_GT => BinaryOp::Gt,
                    OP_GT_EQ => BinaryOp::GtEq,
                    _ => BinaryOp::In,
                };
                let out = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let r = frame.registers[c as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, c, line))?;
                    match fast_binary_value(op, l, r) {
                        Some(out) => out,
                        None => apply_binary(bop, l, r, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_ADD_CONST | OP_SUB_CONST | OP_MUL_CONST | OP_DIV_CONST | OP_REM_CONST
            | OP_POW_CONST | OP_BITAND_CONST | OP_BITOR_CONST | OP_BITXOR_CONST
            | OP_SHL_CONST | OP_SHR_CONST | OP_EQ_CONST | OP_NOT_EQ_CONST | OP_LT_CONST
            | OP_LT_EQ_CONST | OP_GT_CONST | OP_GT_EQ_CONST | OP_IN_CONST => {
                let bop = match op {
                    OP_ADD_CONST => BinaryOp::Add,
                    OP_SUB_CONST => BinaryOp::Sub,
                    OP_MUL_CONST => BinaryOp::Mul,
                    OP_DIV_CONST => BinaryOp::Div,
                    OP_REM_CONST => BinaryOp::Rem,
                    OP_POW_CONST => BinaryOp::Pow,
                    OP_BITAND_CONST => BinaryOp::BitAnd,
                    OP_BITOR_CONST => BinaryOp::BitOr,
                    OP_BITXOR_CONST => BinaryOp::BitXor,
                    OP_SHL_CONST => BinaryOp::Shl,
                    OP_SHR_CONST => BinaryOp::Shr,
                    OP_EQ_CONST => BinaryOp::Eq,
                    OP_NOT_EQ_CONST => BinaryOp::NotEq,
                    OP_LT_CONST => BinaryOp::Lt,
                    OP_LT_EQ_CONST => BinaryOp::LtEq,
                    OP_GT_CONST => BinaryOp::Gt,
                    OP_GT_EQ_CONST => BinaryOp::GtEq,
                    _ => BinaryOp::In,
                };
                let out = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let r = &proto.constants[c as usize];
                    match fast_binary_value(op, l, r) {
                        Some(out) => out,
                        None => apply_binary(bop, l, r, line)?,
                    }
                };
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_BINARY_SRC => {
                let meta = &proto.binary_srcs[b as usize];
                let out = self.vm_binary_src_value(fi, proto, meta, line)?;
                self.vm_frames[fi].registers[a as usize] = Some(out);
            }
            OP_TRUTHY => {
                let out = match &self.vm_frames[fi].registers[b as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, b, line)),
                };
                self.vm_frames[fi].registers[a as usize] = Some(Value::Bool(out));
            }
            OP_JUMP_IF_CMP => {
                let meta = &proto.cmp_branches[a as usize];
                let lhs = self.vm_value_source(fi, proto, &meta.lhs, line)?;
                let rhs = self.vm_value_source(fi, proto, &meta.rhs, line)?;
                let result = apply_binary(meta.op, &lhs, &rhs, line)?;
                if result.truthy() == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_JUMP_IF_CMP_CHAIN => {
                let meta = &proto.cmp_chains[a as usize];
                let out = self.vm_cmp_chain_truthy(fi, proto, meta)?;
                if out == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_BINARY_PAIR_BRANCH => {
                let meta = &proto.pair_branches[a as usize];
                let first = &proto.binary_srcs[meta.first_src as usize];
                let v1 = self.vm_binary_src_value(fi, proto, first, meta.first_line as usize)?;
                self.reg_set(fi, meta.first_dest as u32, v1);
                let second = &proto.binary_srcs[meta.second_src as usize];
                let v2 = self.vm_binary_src_value(fi, proto, second, meta.second_line as usize)?;
                self.reg_set(fi, meta.second_dest as u32, v2);
                let chain = &proto.cmp_chains[meta.chain as usize];
                let out = self.vm_cmp_chain_truthy(fi, proto, chain)?;
                if out == chain.jump_if_true {
                    *ip = chain.target_ip as usize;
                }
            }
            OP_JUMP | OP_LOOP_JUMP => {
                if op == OP_LOOP_JUMP && self.safepoint_checks_active {
                    // Loop back-edge cancellation safepoint (SPEC 6.7):
                    // delivery only, before the jump is applied. Skipped
                    // entirely while the single gate bool is false (#152).
                    self.vm_check_safepoint(line)?;
                }
                let delta = sign_extend24(word >> 8);
                let target = actual_ip as isize + delta as isize;
                if target < 0 || target as usize > proto.code.len() {
                    return Err(err_kind(line, "value", "internal error: invalid jump target"));
                }
                *ip = target as usize;
            }
            OP_JUMP_IF_FALSE => {
                let truthy = match &self.vm_frames[fi].registers[a as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, a, line)),
                };
                if !truthy {
                    let delta = sign_extend16(word >> 16);
                    let target = actual_ip as isize + delta as isize;
                    *ip = target as usize;
                }
            }
            OP_JUMP_IF_BOUND => {
                if self.vm_frames[fi].bound_params.get(a as usize).copied().unwrap_or(false) {
                    let delta = sign_extend16(word >> 16);
                    let target = actual_ip as isize + delta as isize;
                    *ip = target as usize;
                }
            }
            OP_JUMP_IF_FALSE_ABS => {
                let truthy = match &self.vm_frames[fi].registers[a as usize] {
                    Some(v) => v.truthy(),
                    None => return Err(unset_reg_error(proto, a, line)),
                };
                if !truthy {
                    *ip = proto.code[actual_ip + 1] as usize;
                } else {
                    *ip = actual_ip + 2;
                }
            }
            OP_JUMP_IF_BOUND_ABS => {
                if self.vm_frames[fi].bound_params.get(a as usize).copied().unwrap_or(false) {
                    *ip = proto.code[actual_ip + 1] as usize;
                } else {
                    *ip = actual_ip + 2;
                }
            }
            OP_DEFAULT_CONST => {
                let param_idx = a as usize;
                if !self.vm_frames[fi].bound_params.get(param_idx).copied().unwrap_or(false) {
                    let slot = proto.params[param_idx].slot as usize;
                    let value = proto.constants[b as usize].clone();
                    self.vm_frames[fi].registers[slot] = Some(value);
                }
            }
            OP_MAKE_LIST => {
                let base = b as usize;
                let count = c as usize;
                let mut items = Vec::with_capacity(count);
                for i in 0..count {
                    items.push(self.reg_get(fi, (base + i) as u32)?);
                }
                self.reg_set(fi, a, Value::list(items));
            }
            OP_MAKE_MAP => {
                let base = b as usize;
                let count = c as usize;
                let mut pairs = Vec::with_capacity(count);
                for i in 0..count {
                    let key = self.reg_get(fi, (base + i * 2) as u32)?;
                    let value = self.reg_get(fi, (base + i * 2 + 1) as u32)?;
                    pairs.push((key, value));
                }
                let map = Value::map(pairs).map_err(|e| host_err(line, &e))?;
                self.reg_set(fi, a, map);
            }
            OP_VALIDATE_MAP_KEY => {
                let key = self.reg_get(fi, a)?;
                validate_map_key(&key, line)?;
            }
            OP_MAKE_CLOSURE => {
                let child_id = b as usize;
                // Borrow (never clone/drop) the child proto Rc (#154):
                // capture evaluation below is infallible reads of the
                // disjoint vm_frames field, no user code runs and
                // vm_protos is append-only during dispatch, so holding
                // &Proto across it cannot observe a change. The name
                // Rc<str> clone and module_identity Rc<str> clone are
                // the shareable interned handles from #99 (refcount
                // bumps, no allocation) -- VmFunctionVal must own them
                // for transfer snapshots, and embedding Rc<Proto> in
                // every closure would retain whole protos per closure
                // and grow the value, so proto_id stays the reference.
                let child = self
                    .vm_protos
                    .get(child_id)
                    .ok_or_else(|| err_kind(line, "value", "internal error: missing child proto"))?;
                let module_id = self.vm_frames[fi].module_id;
                // Lean capture construction (#154): 0 captures finish
                // as Empty with no collector or scan, 1 as One, 2..=8
                // from an exact-size array, >8 from a pre-sized Vec;
                // slot values (including None uninitialized markers),
                // order, and cell host-compat appends are unchanged.
                let captures = captures_from_sources(
                    &self.vm_frames[fi],
                    &child.capture_sources,
                    proto.local_count as usize,
                );
                let module_identity = self.loader.modules.get(module_id).map(|env| env.identity.clone());
                let func = VmFunctionVal {
                    name: child.name.clone(),
                    proto_id: child_id,
                    captures,
                    module_id,
                    module_identity,
                    interpreter_id: self.id,
                };
                self.reg_set(fi, a, Value::VmFunction(Rc::new(func)));
            }
            OP_GET_ATTR_PATH => {
                let meta = &proto.attr_paths[c as usize];
                let first_line = meta.steps.first().map(|s| s.line as usize).unwrap_or(line);
                let mut value = self.reg_get_named(fi, proto, b, first_line)?;
                for step in &meta.steps {
                    value = self.vm_attr_lookup(value, &step.name, step.line as usize)?;
                }
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_ATTR => {
                let name = &proto.names[c as usize];
                let value = match &self.vm_frames[fi].registers[b as usize] {
                    Some(Value::Module(mv)) => {
                        let mv = mv.clone();
                        self.module_export_value(&mv, name, line)?
                    }
                    Some(Value::Host(_)) => {
                        let base = self.vm_frames[fi].registers[b as usize].clone().expect("checked");
                        self.host_property(&base, name, line)?
                    }
                    Some(base) => get_attribute(base, name, line)?,
                    None => return Err(unset_reg_error(proto, b, line)),
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX_COMPUTED => {
                let meta = &proto.index_computed[c as usize];
                let key = {
                    let frame = &self.vm_frames[fi];
                    let l = frame.registers[meta.lhs as usize].as_ref().ok_or_else(|| {
                        unset_reg_error(proto, meta.lhs as u32, meta.inner_line as usize)
                    })?;
                    apply_binary(
                        meta.op,
                        l,
                        &proto.constants[meta.k as usize],
                        meta.inner_line as usize,
                    )?
                };
                let base = self.reg_get_named(fi, proto, b, line)?;
                let value = index_value(&base, &key, line)?;
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX | OP_GET_INDEX_CONST => {
                let value = {
                    let frame = &self.vm_frames[fi];
                    let base = frame.registers[b as usize]
                        .as_ref()
                        .ok_or_else(|| unset_reg_error(proto, b, line))?;
                    let key = if op == OP_GET_INDEX {
                        frame.registers[c as usize]
                            .as_ref()
                            .ok_or_else(|| unset_reg_error(proto, c, line))?
                    } else {
                        &proto.constants[c as usize]
                    };
                    index_value(base, key, line)?
                };
                self.vm_frames[fi].registers[a as usize] = Some(value);
            }
            OP_GET_INDEX_PATH => {
                let meta = &proto.index_paths[b as usize];
                let out = self.vm_index_path(fi, proto, meta, line)?;
                self.reg_set(fi, a, out);
            }
            OP_JUMP_IF_VALUE => {
                let meta = &proto.value_branches[a as usize];
                let value = self.vm_value_source(fi, proto, &meta.value, line)?;
                if value.truthy() == meta.jump_if_true {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_SLICE => {
                let meta = &proto.slices[c as usize];
                let bounds = (meta.start, meta.stop, meta.step);
                // Borrow base/start/stop/step directly from the frame
                // (constants from the proto pool) instead of cloning
                // up to four register Values (#156); index_slice takes
                // Option<&Value>. Reads happen in the same
                // base -> start -> stop -> step order as before, with
                // the same unset-register errors. The result is an
                // owned snapshot (list elements cloned, string/bytes
                // copied by index_slice), so the destination write
                // after this block is safe even if dest aliases an
                // operand register.
                let value = {
                    let base = self.reg_ref_named(fi, proto, b, line)?;
                    let start = match bounds.0 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    let stop = match bounds.1 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    let step = match bounds.2 {
                        None => None,
                        Some(SliceBoundMeta::Reg(r)) => {
                            Some(self.reg_ref_named(fi, proto, r as u32, line)?)
                        }
                        Some(SliceBoundMeta::Const(k)) => Some(&proto.constants[k as usize]),
                    };
                    index_slice(base, start, stop, step, line)?
                };
                self.reg_set(fi, a, value);
            }
            OP_FORMAT => {
                let meta = &proto.formats[b as usize];
                // Capacity was precomputed in FormatMeta at compile
                // time (#156): literal text lengths plus a 16-byte
                // per-register estimate, exactly the fold that used
                // to run on every execution. Capacity never affects
                // output, and longer spellings grow amortized. Writing
                // each register through Display into `out` allocates
                // no temporary String per interpolation (#90).
                let mut out = String::with_capacity(meta.capacity);
                for part in &meta.parts {
                    match part {
                        FormatPartMeta::Text(t) => out.push_str(t),
                        FormatPartMeta::Reg(r) => {
                            // Borrow the register instead of cloning
                            // it (#156): Display takes &Value and the
                            // parts are read in order, so the first
                            // unset register still reports the same
                            // unset_reg_error. `out` is fully built
                            // before the destination write below.
                            let v = self.reg_ref_named(fi, proto, *r as u32, line)?;
                            let _ = write!(&mut out, "{}", v);
                        }
                    }
                }
                self.reg_set(fi, a, Value::str_owned(out));
            }
            OP_CALL | OP_CALL_STATIC => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.calls += 1;
                }
                let (callee, dest, meta) = if op == OP_CALL {
                    let callee = self.reg_get(fi, a)?;
                    let dest = b as u16;
                    let meta = &proto.calls[c as usize];
                    (callee, dest, meta)
                } else {
                    let dest = a as u16;
                    let meta = &proto.calls[b as usize];
                    let callee = match meta.callee.as_ref().expect("static call metadata") {
                        StaticCallee::BuiltinRef(name) => Value::BuiltinRef(name),
                        StaticCallee::Local(slot) => self.vm_frames[fi]
                            .registers
                            .get(*slot as usize)
                            .and_then(|v| v.clone())
                            .ok_or_else(|| {
                                unset_reg_error(proto, *slot as u32, meta.callee_line as usize)
                            })?,
                        StaticCallee::Global(slot) => {
                            let module_id = self.vm_frames[fi].module_id;
                            let value = self
                                .loader.modules
                                .get(module_id)
                                .and_then(|env| env.global_slots.get(*slot as usize))
                                .and_then(|v| v.clone());
                            match value {
                                Some(value) => value,
                                None => {
                                    let name = self
                                        .loader.modules
                                        .get(module_id)
                                        .and_then(|env| env.global_names.get(*slot as usize))
                                        .cloned()
                                        .unwrap_or_else(|| "<global>".to_string());
                                    return Err(err_kind(
                                        meta.callee_line as usize,
                                        "undefined",
                                        format!("undefined variable '{}'", name),
                                    ));
                                }
                            }
                        }
                        StaticCallee::Import(name) => {
                            let module_id = self.vm_frames[fi].module_id;
                            match self.loader.modules.get(module_id).and_then(|env| env.imports.get(name).cloned()) {
                                Some(value) => value,
                                None => {
                                    return Err(err_kind(
                                        meta.callee_line as usize,
                                        "undefined",
                                        format!("undefined variable '{}'", name),
                                    ));
                                }
                            }
                        }
                    };
                    (callee, dest, meta)
                };
                if meta.has_deferred_args {
                    self.vm_validate_deferred_args(fi, proto, &meta.args)?;
                }
                match &callee {
                    Value::VmFunction(f) => {
                        // Borrow the callee instead of cloning its
                        // `Rc<VmFunctionVal>` again (#142): `callee`
                        // is a detached local, so builders may take
                        // `&mut self` while `f` lives.
                        let is_async = self.vm_protos.get(f.proto_id).map(|p| p.is_async).unwrap_or(false);
                        if !is_async && self.safepoint_checks_active {
                            // Synchronous VM-function call boundary is a
                            // cancellation safepoint (SPEC 6.7): check
                            // before interpreter/arity validation, as the
                            // old prologue did.
                            self.vm_check_safepoint(line)?;
                        }
                        if f.interpreter_id != 0 && f.interpreter_id != self.id {
                            return Err(err_kind(line, "host", "cannot call function from a different interpreter"));
                        }
                        if is_async {
                            // Lazy call (SPEC 6.7): build_callee validates
                            // binding steps 1-3 against the caller's
                            // registers now; the frame itself (defaults
                            // prologue included) runs only at task start.
                            let frame = self.vm_build_callee_frame_from_meta(f, fi, proto, meta, line, None, false)?;
                            let task = self.vm_make_task(TaskKind::VmFrame(frame), false);
                            self.reg_set(fi, dest as u32, task);
                        } else {
                            // Fill the callee directly in its
                            // `vm_frames` slot (#142); fill errors
                            // pop and recycle it, leaving the caller
                            // frame untouched.
                            self.vm_push_callee_frame_from_meta(f, fi, proto, meta, line, Some(dest), false)?;
                            // Returning into the caller resumes at the
                            // instruction after the call; if the callee
                            // fails unhandled, handler lookup in the
                            // caller uses the call instruction's ip.
                            self.vm_frames[fi].last_ip = start_ip;
                            self.vm_frames[fi].ip = next_ip;
                        }
                    }
                    Value::BuiltinRef(_) | Value::Builtin(_) if meta.keywords.is_empty() => {
                        let name: &str = match &callee {
                            Value::BuiltinRef(n) => n,
                            Value::Builtin(n) => n.as_str(),
                            _ => unreachable!(),
                        };
                        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
                        let result = call_builtin_on_stdio(&mut self.stdio, name, small_args.as_slice(), line, &self.script_args)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                    Value::NativeFunction(nf) if meta.keywords.is_empty() => {
                        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
                        let result = self.call_native_function_slice(nf, small_args.as_slice(), line)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                    _ => {
                        let args = self.vm_build_args(fi, proto, meta, line)?;
                        let result = self.call_value_with_args(&callee, args, line)?;
                        self.reg_set(fi, dest as u32, result);
                    }
                }
            }
            OP_METHOD_CALL => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.method_calls += 1;
                }
                let dest = a as u16;
                let meta = &proto.methods[b as usize];
                self.vm_method_call(fi, proto, meta, dest, line)?;
            }
            OP_COMPOUND_GLOBAL => {
                let meta = &proto.compound_globals[a as usize];
                let module_id = self.vm_frames[fi].module_id;
                let slot = meta.slot as usize;
                // Resolve in the meta's encoded order (#155): compound
                // assignments evaluated the rhs first (former temp
                // load), plain self-assignments read the lhs first
                // (former BINARY_SRC). Undefined-old errors use the
                // meta lhs line; apply errors use the instruction
                // line (statement line for compound, binary line for
                // plain), matching the former paths.
                let (old, rhs) = if meta.rhs_first {
                    let rhs = self.vm_global_rhs_value(fi, proto, &meta.rhs, line)?;
                    let old =
                        self.vm_global_old_value(module_id, slot, meta.lhs_line as usize)?;
                    (old, rhs)
                } else {
                    let old =
                        self.vm_global_old_value(module_id, slot, meta.lhs_line as usize)?;
                    let rhs = self.vm_global_rhs_value(fi, proto, &meta.rhs, line)?;
                    (old, rhs)
                };
                let out = match binary_opcode_of(meta.op)
                    .and_then(|opc| fast_binary_value(opc, &old, &rhs))
                {
                    Some(out) => out,
                    None => apply_binary(meta.op, &old, &rhs, line)?,
                };
                let slots = &mut self.loader.modules[module_id].global_slots;
                if slot >= slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                slots[slot] = Some(out);
            }
            OP_BIND_LOCALS => {
                let meta = &proto.bind_locals[a as usize];
                for (slot, source) in &meta.targets {
                    let value = self.vm_arg_value(fi, proto, source, line)?;
                    self.vm_frames[fi].registers[*slot as usize] = Some(value);
                }
            }
            OP_ASSIGN_PLACE => {
                let meta = &proto.assigns[a as usize];
                self.vm_assign_place(fi, proto, meta, line)?;
            }
            OP_BIND_PATTERN => {
                let value = self.reg_get(fi, b)?;
                let desc = &proto.patterns[a as usize];
                self.vm_bind_destructure(fi, proto, desc, &value, line)?;
            }
            OP_CONSTRUCT => {
                let meta = &proto.constructs[b as usize];
                let value = self.vm_construct(fi, proto, meta, line)?;
                self.reg_set(fi, a, value);
            }
            OP_CONSTRUCT_PREPARE => {
                let prefix = self.reg_get(fi, a)?;
                // #100: prepares hold interned Rc<str> names, so this
                // clone is a refcount bump — no String allocation.
                let variant = proto.prepares[b as usize].clone();
                match prefix {
                    Value::EnumType(decl) => {
                        // #43: variant existence for dotted construction
                        // heads via the cached per-type index, not a
                        // linear scan of the variants per construction.
                        let index = self.construct_index_cache.enum_index(&decl);
                        if index.variant_index(&variant).is_none() {
                            return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), variant)));
                        }
                        self.reg_set(fi, c, Value::Bool(true));
                    }
                    Value::RecordType(rt) => {
                        return Err(err_kind(line, "type", format!("record type {} has no variants", rt.name())));
                    }
                    other => {
                        let head_value = match &other {
                            Value::Module(mv) => {
                                let mv = mv.clone();
                                self.module_export_value(&mv, &variant, line)?
                            }
                            Value::Host(_) => self.host_property(&other, &variant, line)?,
                            _ => get_attribute(&other, &variant, line)?,
                        };
                        match head_value {
                            Value::RecordType(_) => {
                                self.reg_set(fi, a, head_value);
                                self.reg_set(fi, c, Value::Bool(false));
                            }
                            Value::EnumType(decl) => {
                                let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                                return Err(err_kind(
                                    line,
                                    "type",
                                    format!(
                                        "enum type {} requires a variant name (write {}.{} {{ ... }})",
                                        decl.name(), decl.name(), first
                                    ),
                                ));
                            }
                            other => {
                                return Err(err_kind(
                                    line,
                                    "type",
                                    format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
                                ));
                            }
                        }
                    }
                }
            }
            OP_CONSTRUCT_CHECK => {
                let head = self.reg_get(fi, a)?;
                match head {
                    Value::RecordType(_) => {}
                    Value::EnumType(decl) => {
                        let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                        return Err(err_kind(
                            line,
                            "type",
                            format!(
                                "enum type {} requires a variant name (write {}.{} {{ ... }})",
                                decl.name(), decl.name(), first
                            ),
                        ));
                    }
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
                        ));
                    }
                }
            }
            OP_RESOLVE_VARIANT_HEAD => {
                let meta = &proto.variant_heads[b as usize];
                let value = self.reg_get(fi, a)?;
                let Value::EnumType(decl) = value else {
                    return Err(err_kind(
                        line,
                        "type",
                        format!(
                            "variant pattern requires an enum type value, got {} (type {})",
                            value.repr(),
                            value.type_name()
                        ),
                    ));
                };
                for check in &meta.checks {
                    let Some(vdecl) = decl.variant(&check.variant) else {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("enum {} has no variant '{}'", decl.name(), check.variant),
                        ));
                    };
                    for fname in &check.fields {
                        if vdecl.field_position(fname).is_none() {
                            return Err(err_kind(
                                line,
                                "type",
                                format!("variant {}.{} has no field '{}'", decl.name(), check.variant, fname),
                            ));
                        }
                    }
                }
            }
            OP_TEST_PATTERN => {
                let value = self.reg_get(fi, b)?;
                let desc = &proto.patterns[a as usize];
                let matched = self.vm_test_pattern(fi, proto, desc, &value, line)?;
                self.reg_set(fi, c, Value::Bool(matched));
            }
            OP_TEST_PATTERN_JUMP => {
                let meta = &proto.pattern_branches[c as usize];
                let value = self.reg_get_named(fi, proto, b, meta.read_line as usize)?;
                let desc = &proto.patterns[a as usize];
                let matched = self.vm_test_pattern(fi, proto, desc, &value, line)?;
                if !matched {
                    *ip = meta.target_ip as usize;
                }
            }
            OP_NO_MATCH => {
                let value = self.reg_get(fi, a)?;
                return Err(err_kind(line, "value", format!("no match for value {}", value.repr())));
            }
            OP_SET_TRY_NORMAL => {
                let tid = a as usize;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = Completion::Normal;
                state.value = None;
                state.error = None;
                state.line = 0;
                state.from_finally = false;
            }
            OP_SET_TRY_RETURN => {
                let tid = a as usize;
                let value = self.reg_get_named(fi, proto, b, line)?;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = Completion::Return;
                state.value = Some(value);
                state.error = None;
                state.line = line;
                state.from_finally = false;
            }
            OP_SET_TRY_JUMP => {
                let tid = a as usize;
                let state = &mut self.vm_frames[fi].try_states[tid];
                state.completion = if b == 1 { Completion::Break } else { Completion::Continue };
                // Kind 3 is a continue lexically inside a finally body
                // crossing an outer finally: it overrides pending
                // cancellation at the final dispatch (SPEC 6.7).
                state.from_finally = b == 3;
                state.value = None;
                state.error = None;
                state.line = line;
            }
            OP_DISPATCH_FINALLY => {
                let meta = &proto.finally_metas[a as usize];
                let tid = meta.try_id as usize;
                let (completion, value, err, state_line, from_finally) = {
                    let state = &mut self.vm_frames[fi].try_states[tid];
                    let from_finally = state.from_finally;
                    state.from_finally = false;
                    (
                        state.completion.clone(),
                        state.value.take(),
                        state.error.take(),
                        state.line,
                        from_finally,
                    )
                };
                match completion {
                    Completion::Normal => {
                        *ip = meta.after_ip as usize;
                    }
                    Completion::Return => {
                        if let Some(outer) = &meta.outer {
                            let value = value.unwrap_or(Value::None);
                            let state = &mut self.vm_frames[fi].try_states[outer.try_id as usize];
                            state.completion = Completion::Return;
                            state.value = Some(value);
                            state.error = None;
                            state.line = state_line;
                            *ip = outer.finally_ip as usize;
                        } else if proto.is_function {
                            return self.vm_return_frame(value.unwrap_or(Value::None));
                        } else {
                            let err = self.vm_flow_error(VmFlow::Return, state_line, proto);
                            return Err(err);
                        }
                    }
                    Completion::Break | Completion::Continue => {
                        let is_break = completion == Completion::Break;
                        let outer_jump = meta.outer_jump.clone();
                        let target = if is_break { meta.break_target } else { meta.continue_target };
                        if let Some(outer) = outer_jump {
                            // Intermediate finally in a chain: hand the
                            // completion (and its provenance) to the
                            // outer finally; the safepoint, if any, is
                            // at the final dispatch that resumes the loop.
                            let state = &mut self.vm_frames[fi].try_states[outer.try_id as usize];
                            state.completion = completion;
                            state.value = None;
                            state.error = None;
                            state.line = state_line;
                            state.from_finally = from_finally;
                            *ip = outer.finally_ip as usize;
                        } else if let Some(t) = target {
                            // Final dispatch resume. A continue resume
                            // is a loop back-edge: deliver pending
                            // unmasked cancellation here (SPEC 6.7), so
                            // `try { continue } finally {}` loops cannot
                            // spin forever. Continues lexically inside
                            // a finally body (`from_finally`) override
                            // pending cancellation and skip the check;
                            // break resumes exit the loop and are not
                            // back-edges, so they never safepoint here.
                            if !is_break && !from_finally && self.safepoint_checks_active {
                                self.vm_check_safepoint(state_line)?;
                            }
                            *ip = t as usize;
                        } else {
                            let flow = if is_break { VmFlow::Break } else { VmFlow::Continue };
                            let err = self.vm_flow_error(flow, state_line, proto);
                            return Err(err);
                        }
                    }
                    Completion::Error => {
                        if let Some(err) = err {
                            return Err(err);
                        }
                        return Err(err_kind(state_line, "value", "internal error: missing pending error"));
                    }
                }
            }
            OP_CLEAR_CAUGHT => {
                self.vm_frames[fi].caught_error = None;
            }
            OP_BIND_CAUGHT_LOCAL => {
                let value = self.vm_frames[fi].caught_error.take().unwrap_or(Value::None);
                let slot = a as usize;
                if slot >= self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers.resize(slot + 1, None);
                }
                self.vm_frames[fi].registers[slot] = Some(value);
            }
            OP_BIND_CAUGHT_GLOBAL => {
                let value = self.vm_frames[fi].caught_error.take().unwrap_or(Value::None);
                let module_id = self.vm_frames[fi].module_id;
                let slot = a as usize;
                if slot >= self.loader.modules[module_id].global_slots.len() {
                    return Err(err_kind(line, "value", "internal error: global slot out of range"));
                }
                self.loader.modules[module_id].global_slots[slot] = Some(value);
            }
            OP_BIND_CAUGHT_IMPORTED => {
                let name = proto.names[a as usize].clone();
                self.vm_frames[fi].caught_error = None;
                return Err(err_kind(line, "immutable", format!("cannot assign to imported binding '{}'", name)));
            }
            OP_THROW => {
                let value = self.reg_get_named(fi, proto, a, line)?;
                return Err(match &value {
                    Value::Error(_) => RuntimeError::from_value(&value, line).expect("error checked"),
                    Value::Str(s) => err_kind(line, "user", (**s).to_owned()),
                    _ => err_kind(line, "type", "can only throw an error or string"),
                });
            }
            OP_RETURN => {
                let value = self.reg_get_named(fi, proto, a, line)?;
                return self.vm_return_frame(value);
            }
            OP_RETURN_CONST => {
                let value = proto.constants[a as usize].clone();
                return self.vm_return_frame(value);
            }
            OP_RETURN_NONE => {
                return self.vm_return_frame(Value::None);
            }
            OP_FLOW_BREAK => {
                let err = self.vm_flow_error(VmFlow::Break, line, proto);
                return Err(err);
            }
            OP_FLOW_CONTINUE => {
                let err = self.vm_flow_error(VmFlow::Continue, line, proto);
                return Err(err);
            }
            OP_FLOW_RETURN => {
                let err = self.vm_flow_error(VmFlow::Return, line, proto);
                return Err(err);
            }
            OP_RAISE => {
                let meta = &proto.raises[a as usize];
                return Err(err_kind(line, &meta.kind, &meta.message));
            }
            OP_AWAIT => {
                #[cfg(feature = "vm-counters")]
                {
                    self.exec_counters.awaits += 1;
                }
                let target = self.reg_get_named(fi, proto, b, line)?;
                return self.vm_op_await(fi, a as u16, &target, line);
            }
            OP_FOR_PREPARE => {
                let base = a as usize;
                let iter_val = self.reg_get(fi, base as u32)?;
                // Cache the iterator kind once at prepare (#143): the
                // step op must not re-check the host descriptor or
                // re-match the container variant every iteration.
                let kind = match &iter_val {
                    Value::Host(h) if h.descriptor().is_iterator() => LoopIterKind::Host,
                    Value::List(_) => LoopIterKind::List,
                    Value::Map(_) => LoopIterKind::Map,
                    Value::Bytes(_) => LoopIterKind::Bytes,
                    Value::Str(_) => LoopIterKind::Str,
                    _ => {
                        return Err(err_kind(line, "type", format!("cannot iterate over {}", iter_val.type_name())));
                    }
                };
                let frame = &mut self.vm_frames[fi];
                if kind == LoopIterKind::Host {
                    // The host iterator stays in registers[base] (its
                    // collector root); the result register clears and
                    // no Value counter is written (#143).
                    frame.registers[base + 1] = Some(Value::None);
                    frame.registers[base + 2] = Some(Value::None);
                    frame.registers[base + 3] = Some(Value::None);
                } else {
                    // Snapshot containers by cloning their COW handle:
                    // every mutation goes through the COW make_*_mut
                    // helpers, so the
                    // snapshot observes exactly the values present when
                    // the loop began without materializing a copy (and
                    // without pre-expanding strings/bytes/map keys).
                    frame.registers[base] = Some(Value::None);
                    frame.registers[base + 1] = Some(iter_val);
                    frame.registers[base + 2] = Some(Value::None);
                    frame.registers[base + 3] = Some(Value::None);
                }
                if base >= frame.loop_states.len() {
                    frame.loop_states.resize(base + 1, None);
                }
                frame.loop_states[base] = Some(LoopState::Iter { kind, idx: 0 });
            }
            OP_FOR_RANGE_PREPARE => {
                let base = a as usize;
                let arg_base = b as usize;
                let argc = c as usize;
                // Only the registers actually supplied are read into
                // sized storage (#153, same pattern as the call sites):
                // argc above 3 keeps the former first-three behaviour.
                let vals = match argc.min(3) {
                    0 => SmallArgs::Empty,
                    1 => SmallArgs::One(self.reg_get(fi, arg_base as u32)?),
                    2 => {
                        let first = self.reg_get(fi, arg_base as u32)?;
                        let second = self.reg_get(fi, (arg_base + 1) as u32)?;
                        SmallArgs::Two([first, second])
                    }
                    _ => {
                        let first = self.reg_get(fi, arg_base as u32)?;
                        let second = self.reg_get(fi, (arg_base + 1) as u32)?;
                        let third = self.reg_get(fi, (arg_base + 2) as u32)?;
                        SmallArgs::Three([first, second, third])
                    }
                };
                let spec = range_spec(vals.as_slice(), line)?;
                let frame = &mut self.vm_frames[fi];
                // Working counters live only in the raw loop state
                // (#143); no Value counters are written to the block.
                frame.registers[base] = Some(Value::None);
                frame.registers[base + 1] = Some(Value::None);
                frame.registers[base + 2] = Some(Value::None);
                frame.registers[base + 3] = Some(Value::None);
                if base >= frame.loop_states.len() {
                    frame.loop_states.resize(base + 1, None);
                }
                frame.loop_states[base] = Some(LoopState::Range {
                    cur: spec.start,
                    step: spec.step,
                    remaining: spec.count,
                });
            }
            OP_FOR_RANGE_NEXT => {
                let base = a as usize;
                let meta = &proto.for_metas[b as usize];
                if let Some(clear_base) = meta.clear_base {
                    self.vm_clear_temps_range(fi, clear_base as usize, meta.clear_end as usize);
                }
                if meta.backedge_safepoint && self.safepoint_checks_active {
                    // Bottom-of-loop next is the back-edge safepoint
                    // (equivalent to the old body-end LOOP_JUMP).
                    self.vm_check_safepoint(line)?;
                }
                // Raw counters (#143): no Value decode and no i128.
                // Prepare always precedes every next of its loop
                // (compiler invariant), so a missing state means the
                // loop is exhausted, matching the old register-default
                // remaining of zero. The advance happens only when a
                // next value remains; that value lies strictly between
                // the validated i64 start/stop bounds (count is capped
                // at prepare), so it cannot overflow, and wrapping_add
                // matches the old i128 truncation bit-for-bit anyway.
                let state = match self.vm_frames[fi].loop_states.get(base).copied().flatten() {
                    Some(LoopState::Range { cur, step, remaining }) => Some((cur, step, remaining)),
                    _ => None,
                };
                match state {
                    Some((cur, step, remaining)) if remaining > 0 => {
                        self.vm_write_loop_target(fi, meta, base, Value::int(cur), line)?;
                        let next_remaining = remaining - 1;
                        let frame = &mut self.vm_frames[fi];
                        if let Some(slot) = frame.loop_states.get_mut(base) {
                            *slot = Some(LoopState::Range {
                                cur: if next_remaining > 0 {
                                    cur.wrapping_add(step)
                                } else {
                                    cur
                                },
                                step,
                                remaining: next_remaining,
                            });
                        }
                        if let Some(loop_ip) = meta.loop_ip {
                            *ip = loop_ip as usize;
                        }
                    }
                    _ => {
                        *ip = meta.done_ip as usize;
                    }
                }
            }
            OP_FOR_NEXT => {
                let base = a as usize;
                let meta = &proto.for_metas[b as usize];
                if let Some(clear_base) = meta.clear_base {
                    self.vm_clear_temps_range(fi, clear_base as usize, meta.clear_end as usize);
                }
                if meta.backedge_safepoint && self.safepoint_checks_active {
                    self.vm_check_safepoint(line)?;
                }
                // Cached kind + plain usize index (#143): no host
                // descriptor re-check and no Value counter decode per
                // iteration. Prepare always precedes every next of
                // its loop, so a missing state is exhaustion. The
                // snapshot/host Value stays in its register (the
                // collector root), exactly as before.
                let iter_state = match self.vm_frames[fi].loop_states.get(base).copied().flatten() {
                    Some(LoopState::Iter { kind, idx }) => Some((kind, idx)),
                    _ => None,
                };
                match iter_state {
                    Some((LoopIterKind::Host, _)) => {
                        let host_val = self.vm_frames[fi].registers.get(base).and_then(|v| v.clone());
                        match host_val {
                            Some(iter_val @ Value::Host(_)) => {
                                match self.host_iterator_step(&iter_val, line)? {
                                    Some(item) => {
                                        self.vm_write_loop_target(fi, meta, base, item, line)?;
                                        if let Some(loop_ip) = meta.loop_ip {
                                            *ip = loop_ip as usize;
                                        }
                                    }
                                    None => *ip = meta.done_ip as usize,
                                }
                            }
                            _ => *ip = meta.done_ip as usize,
                        }
                    }
                    Some((kind, idx)) => {
                        let mut next: Option<(Value, usize)> = None;
                        {
                            let frame = &self.vm_frames[fi];
                            match (kind, frame.registers.get(base + 1).and_then(|v| v.as_ref())) {
                                (LoopIterKind::List, Some(Value::List(items))) => {
                                    if let Some(item) = items.get(idx).cloned() {
                                        next = Some((item, idx + 1));
                                    }
                                }
                                (LoopIterKind::Map, Some(Value::Map(pairs))) => {
                                    if let Some((key, _)) = pairs.get(idx) {
                                        next = Some((key.clone(), idx + 1));
                                    }
                                }
                                (LoopIterKind::Bytes, Some(Value::Bytes(data))) => {
                                    if let Some(byte) = data.get(idx) {
                                        next = Some((Value::int(i64::from(*byte)), idx + 1));
                                    }
                                }
                                (LoopIterKind::Str, Some(Value::Str(s))) => {
                                    // idx is a byte offset on a char
                                    // boundary by construction (starts
                                    // at 0, advances by len_utf8).
                                    // #146: warmed ASCII chars clone the
                                    // bounded cached Rc<StrVal> payload;
                                    // non-ASCII scalars allocate their
                                    // one inline box via the fallback.
                                    if let Some(ch) = s.get(idx..).and_then(|rest| rest.chars().next()) {
                                        next = Some((Value::char_str(ch), idx + ch.len_utf8()));
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some((item, next_idx)) = next {
                            self.vm_write_loop_target(fi, meta, base, item, line)?;
                            let frame = &mut self.vm_frames[fi];
                            if let Some(slot) = frame.loop_states.get_mut(base) {
                                *slot = Some(LoopState::Iter { kind, idx: next_idx });
                            }
                            if let Some(loop_ip) = meta.loop_ip {
                                *ip = loop_ip as usize;
                            }
                        } else {
                            *ip = meta.done_ip as usize;
                        }
                    }
                    None => {
                        *ip = meta.done_ip as usize;
                    }
                }
            }
            _ => {
                return Err(err_kind(line, "value", format!("internal error: unknown opcode {}", op)));
            }
        }
        Ok(Step::Continue)
    }
}
