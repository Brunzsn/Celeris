//! Method-call dispatch, module-export calls, and call sorting helpers.

use super::*;

impl Interpreter {
    pub(in crate::interpreter) fn vm_method_call(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let flags = meta.flags;
        // Fast paths (#144): bare local and module-global bindings
        // with no place segments and only positional arguments,
        // dispatched on the compile-time interned id/flags. Receiver
        // values are borrowed for read-only methods; module/host/
        // channel headers are cloned only for their own dispatch.
        if meta.keywords.is_empty() && !flags.contains(MethodFlags::SORT) {
            if let MethodReceiver::Place(place) = &meta.receiver {
                if place.segments.is_empty() {
                    if let RootRef::Local(slot) = place.root {
                        return self.vm_method_call_local(fi, proto, meta, slot, dest, line);
                    }
                    if let RootRef::Name(name) = &place.root {
                        if let Some(global_slot) = self.vm_global_assigned_slot(fi, name) {
                            return self.vm_method_call_global(fi, proto, meta, global_slot, dest, line);
                        }
                    }
                }
            }
        }
        if flags.contains(MethodFlags::SORT) {
            let args = self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)?;
            return self.vm_sort_call(fi, proto, &meta.receiver, args, dest, line);
        }
        // Stack-args slow path (#98, #153): keywords-free calls with at most
        // four arguments (the captured/imported/segmented and
        // value-receiver shapes the fast paths above cannot take) evaluate into
        // sized stack storage — the same pattern as that fast path and the
        // OP_CALL small-arg paths — and dispatch on the slice, so no
        // `EvaluatedArgs` Vec materializes. Arguments are still
        // evaluated, in source order, before the receiver is resolved.
        // Keyword or larger calls keep the pre-sized `vm_collect_args`
        // fallback in `vm_method_call_inner`.
        if meta.keywords.is_empty() && meta.args.len() <= 4 {
            let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
            return self.vm_method_call_inner(fi, proto, meta, dest, line, small_args.as_slice(), &[]);
        }
        let args = self.vm_collect_args(fi, proto, &meta.args, &meta.keywords, line)?;
        self.vm_method_call_inner(fi, proto, meta, dest, line, &args.positional, &args.keywords)
    }

    /// Bare-local empty-segment fast path (#144): arguments are
    /// evaluated first (as before), then the receiver register is
    /// classified by borrowing it -- no receiver clone on the
    /// read-only path. Module/host/channel headers are cloned only
    /// for their own dispatch (which can re-enter the interpreter).
    pub(in crate::interpreter) fn vm_method_call_local(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        slot: u16,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let slot = slot as usize;
        let method = &meta.method;
        let id = meta.id;
        let is_copy = meta.flags.contains(MethodFlags::COPY);
        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
        let args_slice = small_args.as_slice();
        let (is_module, is_host, is_channel, is_cell, mutating) = {
            let Some(receiver) = self.vm_frames[fi].registers.get(slot).and_then(|v| v.as_ref()) else {
                let name = proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>");
                return Err(uninitialized_error(line, name));
            };
            (
                matches!(receiver, Value::Module(_)),
                matches!(receiver, Value::Host(_)),
                matches!(receiver, Value::Channel(_)),
                matches!(receiver, Value::Cell(_)),
                id.is_receiver_mutating(receiver),
            )
        };
        if !is_copy && is_module {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.vm_call_module_export_slice(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_host {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.dispatch_host_method(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_channel {
            let probe = self.vm_frames[fi].registers[slot].as_ref().expect("checked local").clone();
            let out = self.vm_channel_method(&probe, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if mutating {
            let target = self.vm_frames[fi].registers[slot].as_mut().expect("checked local");
            let out = call_method_on_value_id(target, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if is_cell {
            let cell_handle = match self.vm_frames[fi].registers.get(slot).and_then(|v| v.as_ref()) {
                Some(Value::Cell(cell)) => cell.clone(),
                _ => unreachable!("checked cell local"),
            };
            self.register_cell_value(&Value::Cell(cell_handle));
        }
        let receiver = self.vm_frames[fi].registers[slot].as_ref().expect("checked local");
        let out = call_method_on_value_readonly(receiver, id, method, args_slice, line)?;
        self.vm_store_dest(fi, dest, out);
        Ok(())
    }

    /// Bare module-global empty-segment fast path (#144): takes or
    /// borrows the global slot directly, without root-info clones,
    /// segment-view construction, or a place re-read. Arguments are
    /// evaluated in source order before the receiver is re-read,
    /// exactly as the slow place path observes them; mutating calls
    /// take the slot and put it back on error too (mirroring
    /// vm_mutate_root), so copy-on-write alias isolation is kept.
    pub(in crate::interpreter) fn vm_method_call_global(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        slot: usize,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        let method = &meta.method;
        let id = meta.id;
        let is_copy = meta.flags.contains(MethodFlags::COPY);
        let name = match &meta.receiver {
            MethodReceiver::Place(place) => match &place.root {
                RootRef::Name(name) => name.as_str(),
                _ => unreachable!("global fast path requires a name root"),
            },
            _ => unreachable!("global fast path requires a place receiver"),
        };
        let module_id = self.vm_frames[fi].module_id;
        let small_args = self.vm_small_args(fi, proto, &meta.args, line)?;
        let args_slice = small_args.as_slice();
        let (is_module, is_host, is_channel, is_cell, mutating) = {
            // Post-argument recheck (#145 nuance, kept): the slot
            // mapping is stable, but if the name no longer maps to
            // this assigned slot (module reset during a nested
            // call), hand the already-evaluated arguments to the
            // generic place path instead of re-evaluating them.
            let still_global = self.loader.modules[module_id].global_index.get(name).copied() == Some(slot)
                && self.loader.modules[module_id].global_slots.get(slot).and_then(|v| v.as_ref()).is_some();
            if !still_global {
                return self.vm_method_call_inner(fi, proto, meta, dest, line, args_slice, &[]);
            }
            let receiver = self.loader.modules[module_id].global_slots[slot].as_ref().expect("checked global");
            (
                matches!(receiver, Value::Module(_)),
                matches!(receiver, Value::Host(_)),
                matches!(receiver, Value::Channel(_)),
                matches!(receiver, Value::Cell(_)),
                id.is_receiver_mutating(receiver),
            )
        };
        if !is_copy && is_module {
            let probe = self.loader.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.vm_call_module_export_slice(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_host {
            let probe = self.loader.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.dispatch_host_method(&probe, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if !is_copy && is_channel {
            let probe = self.loader.modules[module_id].global_slots[slot].as_ref().expect("checked global").clone();
            let out = self.vm_channel_method(&probe, id, method, args_slice, line)?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if mutating {
            let mut value = self.loader.modules[module_id].global_slots[slot].take()
                .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", name)))?;
            let out = call_method_on_value_id(&mut value, id, method, args_slice, line);
            self.loader.modules[module_id].global_slots[slot] = Some(value);
            let out = out?;
            self.vm_store_dest(fi, dest, out);
            return Ok(());
        }
        if is_cell {
            let cell_handle = match self.loader.modules[module_id].global_slots.get(slot).and_then(|v| v.as_ref()) {
                Some(Value::Cell(cell)) => cell.clone(),
                _ => unreachable!("checked cell global"),
            };
            self.register_cell_value(&Value::Cell(cell_handle));
        }
        let receiver = self.loader.modules[module_id].global_slots[slot].as_ref().expect("checked global");
        let out = call_method_on_value_readonly(receiver, id, method, args_slice, line)?;
        self.vm_store_dest(fi, dest, out);
        Ok(())
    }

    pub(in crate::interpreter) fn vm_method_call_inner(
        &mut self,
        fi: usize,
        proto: &Proto,
        meta: &MethodMeta,
        dest: u16,
        line: usize,
        positional: &[Value],
        keywords: &[(String, Value)],
    ) -> IResult<()> {
        let method = &meta.method;
        let id = meta.id;
        let flags = meta.flags;
        match &meta.receiver {
            MethodReceiver::Value(reg) => {
                let reg = *reg;
                let is_copy = flags.contains(MethodFlags::COPY);
                // Classify by borrowing the register (#144): only
                // module/host/channel/mutating dispatches clone the
                // receiver header (or a throwaway owned copy).
                let (is_module, is_host, is_channel, is_cell, mutating) = {
                    let receiver = self.vm_frames[fi].registers.get(reg as usize).and_then(|v| v.as_ref())
                        .ok_or_else(|| err_kind(0, "value", "internal error: read of unset VM register"))?;
                    (
                        matches!(receiver, Value::Module(_)),
                        matches!(receiver, Value::Host(_)),
                        matches!(receiver, Value::Channel(_)),
                        matches!(receiver, Value::Cell(_)),
                        id.is_receiver_mutating(receiver),
                    )
                };
                if !is_copy && is_module {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.vm_call_module_export_args(&owned, method, positional, keywords, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if is_cell {
                    let cell_handle = match self.vm_frames[fi].registers.get(reg as usize).and_then(|v| v.as_ref()) {
                        Some(Value::Cell(cell)) => cell.clone(),
                        _ => unreachable!("checked cell value receiver"),
                    };
                    self.register_cell_value(&Value::Cell(cell_handle));
                }
                if !keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                }
                if !is_copy && is_host {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.dispatch_host_method(&owned, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !is_copy && is_channel {
                    let owned = self.reg_get(fi, reg as u32)?;
                    let out = self.vm_channel_method(&owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if mutating {
                    let mut owned = self.reg_get(fi, reg as u32)?;
                    let out = call_method_on_value_id(&mut owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                let receiver = self.vm_frames[fi].registers[reg as usize].as_ref().expect("checked value receiver");
                let out = call_method_on_value_readonly(receiver, id, method, positional, line)?;
                self.vm_store_dest(fi, dest, out);
                Ok(())
            }
            MethodReceiver::Place(place) => {
                let root = &place.root;
                // Resolve the root once (#98): the borrowed name and the
                // cloned value in `info` serve every check and the place
                // read below; no name String is cloned on the success path.
                let info = self.vm_root_info(fi, proto, root);
                let root_name = info.name;
                let is_enum = matches!(info.value, Some(Value::EnumType(_)) | Some(Value::EnumValue(_)));
                let by_value = flags.contains(MethodFlags::COPY) || is_enum;
                let segments = self.vm_place_seg_views(fi, proto, place, line)?;
                if by_value {
                    let mut owned = self.vm_read_place(&info, &segments, line)?;
                    if matches!(owned, Value::Cell(_)) {
                        self.register_cell_value(&owned);
                    }
                    if !keywords.is_empty() {
                        return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                    }
                    let out = call_method_on_value_id(&mut owned, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                let kind = info.kind;
                if kind == RootKind::BuiltinOnly && flags.contains(MethodFlags::MUTATING_NAME) {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                }
                let receiver_value = self.vm_read_place(&info, &segments, line)?;
                if matches!(receiver_value, Value::Cell(_)) {
                    self.register_cell_value(&receiver_value);
                }
                if matches!(receiver_value, Value::Module(_)) {
                    let out = self.vm_call_module_export_args(&receiver_value, method, positional, keywords, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)));
                }
                if matches!(receiver_value, Value::Host(_)) {
                    let out = self.dispatch_host_method(&receiver_value, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                // Channel methods act through the shared handle and
                // never require a mutable place (SPEC 7.1): send/
                // receive are read-only lazy tasks and close() is the
                // shared-handle mutating exception, including on
                // captured/imported bindings and temporaries.
                if !flags.contains(MethodFlags::COPY) && matches!(receiver_value, Value::Channel(_)) {
                    let out = self.vm_channel_method(&receiver_value, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if !id.is_receiver_mutating(&receiver_value) {
                    let out = call_method_on_value_readonly(&receiver_value, id, method, positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                // Mutating COW methods on a place.
                // `info.value` is the root itself (the receiver read
                // above already succeeded, so it is present): borrow it
                // for the module check instead of cloning the root a
                // third time (#145).
                if let Some(Value::Module(mv)) = &info.value {
                    if let Some(SegView::Key(k)) = segments.first() {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k),
                        ));
                    }
                }
                // Drop both root-value clones before mutating so no alias
                // survives into the `make_*_mut` call (COW); only the
                // borrowed identity crosses into `vm_mutate_root`.
                let meta_root = info.meta();
                drop(info);
                drop(receiver_value);
                match kind {
                    RootKind::Captured => return Err(captured_mutation_error(line, root_name)),
                    RootKind::Imported => {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("cannot mutate imported binding '{}' (read-only)", root_name),
                        ));
                    }
                    RootKind::Local | RootKind::Global => {
                        let out = self.vm_mutate_root(fi, root, meta_root, line, |interp, root_value| {
                            let mut target: &mut Value = root_value;
                            for i in 0..segments.len() {
                                target = descend_mut(target, segments.get(i).seg_ref(), line)?;
                            }
                            let _ = interp;
                            call_method_on_value_id(target, id, method, positional, line)
                        })?;
                        self.vm_store_dest(fi, dest, out);
                        return Ok(());
                    }
                    RootKind::LocalUninitialized | RootKind::CapturedUninitialized => {
                        return Err(uninitialized_error(line, root_name));
                    }
                    RootKind::BuiltinOnly | RootKind::Undefined => {
                        return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                    }
                }
            }
        }
    }

    pub(in crate::interpreter) fn vm_call_module_export(&mut self, receiver: &Value, name: &str, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        self.call_module_export_value(receiver, name, args, line)
    }

    pub(in crate::interpreter) fn vm_call_module_export_slice(&mut self, receiver: &Value, name: &str, args: &[Value], line: usize) -> IResult<Value> {
        self.call_module_export_value_slice(receiver, name, args, line)
    }

    /// Module-export call from evaluated slices (#98): keywords-free
    /// calls (the overwhelmingly common shape, including every stack-args
    /// dispatch) borrow the positional slice end to end; only a call
    /// carrying keywords materializes an owned `EvaluatedArgs` for the
    /// positional/keyword entry point, because the slice entry points
    /// are positional-only and keyword binding (VM functions) and
    /// keyword rejection (native/builtin functions) are defined there.
    pub(in crate::interpreter) fn vm_call_module_export_args(&mut self, receiver: &Value, name: &str, positional: &[Value], keywords: &[(String, Value)], line: usize) -> IResult<Value> {
        if keywords.is_empty() {
            self.vm_call_module_export_slice(receiver, name, positional, line)
        } else {
            self.vm_call_module_export(
                receiver,
                name,
                EvaluatedArgs { positional: positional.to_vec(), keywords: keywords.to_vec() },
                line,
            )
        }
    }

    pub(in crate::interpreter) fn vm_sort_call(
        &mut self,
        fi: usize,
        proto: &Proto,
        receiver: &MethodReceiver,
        args: EvaluatedArgs,
        dest: u16,
        line: usize,
    ) -> IResult<()> {
        match receiver {
            MethodReceiver::Place(place) => {
                let root = &place.root;
                let info = self.vm_root_info(fi, proto, root);
                let root_name = info.name;
                if info.kind == RootKind::BuiltinOnly {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root_name)));
                }
                let segments = self.vm_place_seg_views(fi, proto, place, line)?;
                let base = self.vm_read_place(&info, &segments, line)?;
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
                }
                if matches!(base, Value::Module(_)) {
                    let out = self.vm_call_module_export(
                        &base,
                        "sort",
                        EvaluatedArgs { positional: args.positional, keywords: Vec::new() },
                        line,
                    )?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if matches!(base, Value::Host(_)) {
                    let out = self.dispatch_host_method(&base, "sort", &args.positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                arity("sort()", &args.positional, &[0, 1], line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("sort() must be called on a list, got {}", other.type_name()),
                        ));
                    }
                };
                // `info.value` is the root itself (the receiver read
                // above already succeeded, so it is present): borrow it
                // for the module check instead of cloning the root a
                // third time (#145).
                if let Some(Value::Module(mv)) = &info.value {
                    if let Some(SegView::Key(k)) = segments.first() {
                        return Err(err_kind(
                            line,
                            "immutable",
                            format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k),
                        ));
                    }
                }
                if info.kind == RootKind::Imported {
                    return Err(err_kind(
                        line,
                        "immutable",
                        format!("cannot mutate imported binding '{}' (read-only)", root_name),
                    ));
                }
                if info.kind == RootKind::Captured {
                    return Err(captured_mutation_error(line, root_name));
                }
                // The borrowed identity crosses the comparator call below
                // (its name/kind/storage cannot change: slots are fixed
                // and captured/imported kinds already returned above);
                // the cloned root values are dropped first so no alias
                // survives into the mutation. `vm_mutate_root` re-reads
                // the current slot value, so a list the comparator
                // reassigned into this place is the one sorted in place.
                let meta_root = info.meta();
                drop(base);
                drop(info);
                let sorted = self.sorted_items(&items, &args.positional, line)?;
                self.vm_mutate_root(fi, root, meta_root, line, |_interp, root_value| {
                    let mut target: &mut Value = root_value;
                    for i in 0..segments.len() {
                        target = descend_mut(target, segments.get(i).seg_ref(), line)?;
                    }
                    // #96: replace the whole list value instead of
                    // `make_list_mut`-then-overwrite, which cloned a
                    // shared buffer only to discard it immediately.
                    // Aliases keep the old `Rc` either way, so the
                    // COW isolation is identical.
                    if matches!(target, Value::List(_)) {
                        *target = Value::List(Rc::new(sorted));
                        Ok(())
                    } else {
                        Err(err_kind(line, "type", format!("expected list, got {}", target.type_name())))
                    }
                })?;
                self.vm_store_dest(fi, dest, Value::None);
                Ok(())
            }
            MethodReceiver::Value(reg) => {
                let base = self.reg_get(fi, *reg as u32)?;
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
                }
                if matches!(base, Value::Module(_)) {
                    let out = self.vm_call_module_export(
                        &base,
                        "sort",
                        EvaluatedArgs { positional: args.positional, keywords: Vec::new() },
                        line,
                    )?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                if matches!(base, Value::Host(_)) {
                    let out = self.dispatch_host_method(&base, "sort", &args.positional, line)?;
                    self.vm_store_dest(fi, dest, out);
                    return Ok(());
                }
                arity("sort()", &args.positional, &[0, 1], line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => {
                        return Err(err_kind(
                            line,
                            "type",
                            format!("sort() must be called on a list, got {}", other.type_name()),
                        ));
                    }
                };
                let sorted = self.sorted_items(&items, &args.positional, line)?;
                // `base` was matched as a list above. This
                // value-receiver path sorts a clone and discards it
                // (the register slot keeps its own `Rc`; only the
                // root path persists a mutation), so there is nothing
                // to store `sorted` into -- and no COW clone of
                // `base` to discard either (#96). `sorted` and
                // `base` drop at the end of this arm, exactly as
                // the overwritten clone did before.
                drop(sorted);
                self.vm_store_dest(fi, dest, Value::None);
                Ok(())
            }
        }
    }
}
