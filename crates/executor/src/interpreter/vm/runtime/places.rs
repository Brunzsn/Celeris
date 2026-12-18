//! VM place/root/segment representation, assignment, destructuring, and
//! pattern matching helpers.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::interpreter) enum RootStorage {
    Local(usize),
    Global(usize),
    None,
}

/// Root resolution for one Place access (#98). The name is borrowed
/// from the proto metadata (`local_names`/`capture_names`) or from the
/// `RootRef::Name` itself, so resolving a root allocates no name
/// String on the success path; the name is only formatted into an
/// owned String when constructing an error. Resolved once per Place
/// call and threaded through the read/mutate helpers below instead of
/// re-deriving it (the former `vm_root_name` + repeated `vm_root_info`
/// calls cloned the name up to three times per method call).
pub(in crate::interpreter) struct RootInfo<'a> {
    pub(in crate::interpreter) name: &'a str,
    pub(in crate::interpreter) kind: RootKind,
    pub(in crate::interpreter) value: Option<Value>,
    pub(in crate::interpreter) storage: RootStorage,
}

impl<'a> RootInfo<'a> {
    /// The borrowable identity of this root (name/kind/storage),
    /// extracted before the cloned `value` is dropped so no alias
    /// survives into a mutating `make_*_mut` call. The returned meta
    /// borrows the proto/`RootRef` name (`'a`), not this `info`, so
    /// `info` can be dropped while the meta lives on.
    pub(in crate::interpreter) fn meta(&self) -> RootMeta<'a> {
        RootMeta { name: self.name, kind: self.kind, storage: self.storage }
    }
}

/// Copyable root identity carried across a mutation (and across any
/// user code such as a sort comparator) without holding the root
/// value itself.
#[derive(Clone, Copy)]
pub(in crate::interpreter) struct RootMeta<'a> {
    pub(in crate::interpreter) name: &'a str,
    pub(in crate::interpreter) kind: RootKind,
    pub(in crate::interpreter) storage: RootStorage,
}

pub(in crate::interpreter) struct MutableRoot<'a> {
    pub(in crate::interpreter) name: &'a str,
    pub(in crate::interpreter) kind: RootKind,
    pub(in crate::interpreter) value: Value,
    pub(in crate::interpreter) storage: RootStorage,
}

/// One resolved place segment (#98): key segments borrow the compiled
/// name from proto `SegmentDesc` metadata; index segments hold the
/// already-read register value (a `Value` clone is an Rc bump or a
/// scalar copy, never a fresh heap buffer). Unlike the former owned
/// `Segment` list, building these clones no key String.
pub(in crate::interpreter) enum SegView<'a> {
    Key(&'a str),
    Index(Value),
}

impl SegView<'_> {
    pub(in crate::interpreter) fn seg_ref(&self) -> SegRef<'_> {
        match self {
            SegView::Key(k) => SegRef::Key(k),
            SegView::Index(v) => SegRef::Index(v),
        }
    }
}

/// Resolved place segments for one Place access (#98, #145): the
/// dominant empty/one/two-segment shapes (a bare receiver such as
/// `xs.append`, a single index/key step such as `s[0] = …` or
/// `m.k = …`) carry only the views they use, so no 8-slot stack
/// array is initialized for them. Three to eight segments live in a
/// stack array; longer paths fall back to a heap Vec (still with
/// borrowed keys). Index registers are read in `SegmentDesc` order
/// while building, exactly as the former `vm_place_segments`
/// materialization did, before any root read or segment traversal
/// runs user/host code.
pub(in crate::interpreter) enum SegViews<'a> {
    Empty,
    One(SegView<'a>),
    Two(SegView<'a>, SegView<'a>),
    Stack { buf: [Option<SegView<'a>>; 8], len: usize },
    Heap(Vec<SegView<'a>>),
}

impl<'a> SegViews<'a> {
    pub(in crate::interpreter) fn len(&self) -> usize {
        match self {
            SegViews::Empty => 0,
            SegViews::One(_) => 1,
            SegViews::Two(..) => 2,
            SegViews::Stack { len, .. } => *len,
            SegViews::Heap(v) => v.len(),
        }
    }

    pub(in crate::interpreter) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(in crate::interpreter) fn get(&self, i: usize) -> &SegView<'a> {
        match self {
            SegViews::Empty => panic!("segview slot"),
            SegViews::One(seg) => {
                assert_eq!(i, 0, "segview slot");
                seg
            }
            SegViews::Two(first, second) => match i {
                0 => first,
                1 => second,
                _ => panic!("segview slot"),
            },
            SegViews::Stack { buf, .. } => buf[i].as_ref().expect("segview slot"),
            SegViews::Heap(v) => &v[i],
        }
    }

    pub(in crate::interpreter) fn first(&self) -> Option<&SegView<'a>> {
        if self.is_empty() {
            None
        } else {
            Some(self.get(0))
        }
    }
}

impl Interpreter {
    pub(in crate::interpreter) fn vm_root_info<'a>(&self, fi: usize, proto: &'a Proto, root: &'a RootRef) -> RootInfo<'a> {
        match root {
            RootRef::Local(slot) => {
                let idx = *slot as usize;
                let name = proto.local_names.get(idx).map(|s| s.as_str()).unwrap_or("<local>");
                match self.vm_frames[fi].registers.get(idx).and_then(|v| v.clone()) {
                    Some(v) => RootInfo {
                        name,
                        kind: RootKind::Local,
                        value: Some(v),
                        storage: RootStorage::Local(idx),
                    },
                    None => RootInfo {
                        name,
                        kind: RootKind::LocalUninitialized,
                        value: None,
                        storage: RootStorage::Local(idx),
                    },
                }
            }
            RootRef::Capture(idx) => {
                let i = *idx as usize;
                let name = proto.capture_names.get(i).map(|s| s.as_str()).unwrap_or("<capture>");
                match self.vm_frames[fi].captures.get(i).and_then(|v| v.clone()) {
                    Some(v) => RootInfo {
                        name,
                        kind: RootKind::Captured,
                        value: Some(v),
                        storage: RootStorage::None,
                    },
                    None => RootInfo {
                        name,
                        kind: RootKind::CapturedUninitialized,
                        value: None,
                        storage: RootStorage::None,
                    },
                }
            }
            RootRef::Name(name) => {
                let name: &'a str = name.as_str();
                let module_id = self.vm_frames[fi].module_id;
                let env = &self.loader.modules[module_id];
                // One `global_index` lookup for the global case (#145):
                // the former code looked the name up again to recover
                // the slot of the value `global_get` had just found.
                // A declared slot that is still `None` falls through
                // to imports/builtin/undefined exactly as before.
                let global_slot = env.global_index.get(name).copied().filter(|&slot| {
                    env.global_slots.get(slot).and_then(|v| v.as_ref()).is_some()
                });
                if let Some(slot) = global_slot {
                    let v = env
                        .global_slots
                        .get(slot)
                        .and_then(|v| v.as_ref())
                        .expect("assigned global slot");
                    RootInfo {
                        name,
                        kind: RootKind::Global,
                        value: Some(v.clone()),
                        storage: RootStorage::Global(slot),
                    }
                } else if let Some(v) = env.imports.get(name) {
                    RootInfo {
                        name,
                        kind: RootKind::Imported,
                        value: Some(v.clone()),
                        storage: RootStorage::None,
                    }
                } else if let Some(s) = builtin_static(name) {
                    RootInfo {
                        name,
                        kind: RootKind::BuiltinOnly,
                        value: Some(Value::BuiltinRef(s)),
                        storage: RootStorage::None,
                    }
                } else {
                    RootInfo {
                        name,
                        kind: RootKind::Undefined,
                        value: None,
                        storage: RootStorage::None,
                    }
                }
            }
        }
    }

    /// One step of a place read from an already-resolved base value:
    /// index segments use `index_value`, key segments use
    /// module-export lookup on modules and `get_attribute_ctx`
    /// elsewhere — exactly the per-segment behavior of the former
    /// `vm_read_place` loop.
    pub(in crate::interpreter) fn vm_step_segment(&mut self, base: &Value, seg: &SegView<'_>, line: usize) -> IResult<Value> {
        match seg {
            SegView::Index(v) => index_value(base, v, line),
            SegView::Key(k) => match base {
                Value::Module(mv) => {
                    let mv = mv.clone();
                    self.module_export_value(&mv, k, line)
                }
                _ => self.get_attribute_ctx(base, k, line),
            },
        }
    }

    /// Walk resolved segments starting from a borrowed base (#145):
    /// the base itself is cloned only for an empty segment list;
    /// otherwise each step produces the owned next value directly, so
    /// a segmented read no longer clones the whole root first.
    pub(in crate::interpreter) fn vm_walk_segments_ref(
        &mut self,
        root: &Value,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        if segments.is_empty() {
            return Ok(root.clone());
        }
        let mut cur = self.vm_step_segment(root, segments.get(0), line)?;
        for i in 1..segments.len() {
            cur = self.vm_step_segment(&cur, segments.get(i), line)?;
        }
        Ok(cur)
    }

    /// Walk resolved segments starting from an already-cloned base
    /// (#145, module-global compound assignment): the owned base is
    /// returned as-is for an empty segment list instead of cloned again.
    pub(in crate::interpreter) fn vm_walk_segments_owned(
        &mut self,
        mut cur: Value,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        for i in 0..segments.len() {
            cur = self.vm_step_segment(&cur, segments.get(i), line)?;
        }
        Ok(cur)
    }

    pub(in crate::interpreter) fn vm_index_path(
        &self,
        fi: usize,
        proto: &Proto,
        path: &IndexPathMeta,
        op_line: usize,
    ) -> IResult<Value> {
        let first_line = path
            .steps
            .first()
            .map(|s| s.line as usize)
            .unwrap_or(op_line);
        let mut value = self.vm_value_source(fi, proto, &path.base, first_line)?;
        for step in &path.steps {
            let line = step.line as usize;
            let key = self.vm_value_source(fi, proto, &step.key, line)?;
            value = index_value(&value, &key, line)?;
        }
        Ok(value)
    }

    pub(in crate::interpreter) fn vm_place_seg_view<'a>(
        &self,
        fi: usize,
        proto: &Proto,
        seg: &'a SegmentDesc,
        line: usize,
    ) -> IResult<SegView<'a>> {
        Ok(match seg {
            SegmentDesc::Key(k) => SegView::Key(k.as_str()),
            SegmentDesc::Index(r) => SegView::Index(self.reg_get(fi, *r as u32)?),
            SegmentDesc::IndexArg(src) => {
                SegView::Index(self.vm_arg_value(fi, proto, src, line)?)
            }
        })
    }

    pub(in crate::interpreter) fn vm_place_seg_views<'a>(
        &self,
        fi: usize,
        proto: &Proto,
        desc: &'a PlaceDesc,
        line: usize,
    ) -> IResult<SegViews<'a>> {
        // Empty/one/two-segment places (#145) carry only the views
        // they use — no 8-slot stack array is initialized for the
        // dominant `xs.method()`, `s[0] = …`, and `m.k = …` shapes.
        // Three to eight segments keep the reused stack buffer;
        // longer paths heap-allocate. Index registers are read in
        // `SegmentDesc` order in every arm, before any root read or
        // mutation.
        match desc.segments.len() {
            0 => Ok(SegViews::Empty),
            1 => Ok(SegViews::One(self.vm_place_seg_view(fi, proto, &desc.segments[0], line)?)),
            2 => {
                let first = self.vm_place_seg_view(fi, proto, &desc.segments[0], line)?;
                let second = self.vm_place_seg_view(fi, proto, &desc.segments[1], line)?;
                Ok(SegViews::Two(first, second))
            }
            len if len <= 8 => {
                let mut buf: [Option<SegView<'_>>; 8] = std::array::from_fn(|_| None);
                for (i, seg) in desc.segments.iter().enumerate() {
                    buf[i] = Some(self.vm_place_seg_view(fi, proto, seg, line)?);
                }
                Ok(SegViews::Stack { buf, len: desc.segments.len() })
            }
            _ => {
                let mut segments = Vec::with_capacity(desc.segments.len());
                for seg in &desc.segments {
                    segments.push(self.vm_place_seg_view(fi, proto, seg, line)?);
                }
                Ok(SegViews::Heap(segments))
            }
        }
    }

    pub(in crate::interpreter) fn vm_read_place(
        &mut self,
        info: &RootInfo<'_>,
        segments: &SegViews<'_>,
        line: usize,
    ) -> IResult<Value> {
        // Root-kind errors are the former `vm_read_root` ones, but a
        // valid root is borrowed for the walk (#145) instead of
        // cloned first: segmented reads clone only the values the
        // steps produce.
        let root = match info.kind {
            RootKind::Local
            | RootKind::Captured
            | RootKind::Global
            | RootKind::Imported
            | RootKind::BuiltinOnly => info.value.as_ref().ok_or_else(|| {
                err_kind(line, "undefined", format!("undefined variable '{}'", info.name))
            })?,
            RootKind::LocalUninitialized | RootKind::CapturedUninitialized => {
                return Err(uninitialized_error(line, info.name))
            }
            RootKind::Undefined => {
                return Err(err_kind(
                    line,
                    "undefined",
                    format!("undefined variable '{}'", info.name),
                ))
            }
        };
        self.vm_walk_segments_ref(root, segments, line)
    }

    /// Take the mutable root value for a place mutation (#98). The
    /// name/kind/storage identity comes from the caller-resolved
    /// `RootMeta` (borrowed name, no re-derivation or clone); only the
    /// storage extraction itself re-reads the current slot value, so a
    /// value reassigned by intervening user code (e.g. a sort
    /// comparator) is the one mutated, exactly as the former fresh
    /// resolution observed. Local/Global values are still `take()`n
    /// out of their slot so no alias survives into the mutation.
    pub(in crate::interpreter) fn vm_take_mutable_root<'a>(
        &mut self,
        fi: usize,
        root: &RootRef,
        meta: RootMeta<'a>,
        line: usize,
    ) -> IResult<MutableRoot<'a>> {
        match root {
            RootRef::Local(slot) => {
                let slot = *slot as usize;
                let value = self.vm_frames[fi].registers.get_mut(slot)
                    .and_then(|v| v.take())
                    .ok_or_else(|| uninitialized_error(line, meta.name))?;
                Ok(MutableRoot { name: meta.name, kind: RootKind::Local, value, storage: RootStorage::Local(slot) })
            }
            RootRef::Capture(idx) => {
                let idx = *idx as usize;
                let value = self.vm_frames[fi].captures.get(idx).and_then(|v| v.clone())
                    .ok_or_else(|| uninitialized_error(line, meta.name))?;
                if matches!(value, Value::Module(_)) {
                    Ok(MutableRoot { name: meta.name, kind: RootKind::Captured, value, storage: RootStorage::None })
                } else {
                    Err(captured_mutation_error(line, meta.name))
                }
            }
            RootRef::Name(name) => {
                let module_id = self.vm_frames[fi].module_id;
                if let RootStorage::Global(slot) = meta.storage {
                    let value = self.loader.modules[module_id].global_slots[slot].take()
                        .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", meta.name)))?;
                    return Ok(MutableRoot { name: meta.name, kind: RootKind::Global, value, storage: RootStorage::Global(slot) });
                }
                if meta.kind == RootKind::Imported {
                    if let Some(value) = self.loader.modules[module_id].imports.get(name).cloned() {
                        if matches!(value, Value::Module(_)) {
                            return Ok(MutableRoot { name: meta.name, kind: RootKind::Imported, value, storage: RootStorage::None });
                        }
                        return Err(err_kind(line, "immutable", format!("cannot mutate imported binding '{}' (read-only)", meta.name)));
                    }
                }
                Err(err_kind(line, "undefined", format!("undefined variable '{}'", meta.name)))
            }
        }
    }

    pub(in crate::interpreter) fn vm_put_root(&mut self, fi: usize, storage: &RootStorage, value: Value) {
        match storage {
            RootStorage::Local(slot) => {
                if *slot < self.vm_frames[fi].registers.len() {
                    self.vm_frames[fi].registers[*slot] = Some(value);
                }
            }
            RootStorage::Global(slot) => {
                let module_id = self.vm_frames[fi].module_id;
                if *slot < self.loader.modules[module_id].global_slots.len() {
                    self.loader.modules[module_id].global_slots[*slot] = Some(value);
                }
            }
            RootStorage::None => {}
        }
    }

    pub(in crate::interpreter) fn vm_mutate_root<R>(
        &mut self,
        fi: usize,
        root: &RootRef,
        meta: RootMeta<'_>,
        line: usize,
        op: impl FnOnce(&mut Interpreter, &mut Value) -> IResult<R>,
    ) -> IResult<R> {
        let mut mutable = self.vm_take_mutable_root(fi, root, meta, line)?;
        let result = op(self, &mut mutable.value);
        let value = std::mem::replace(&mut mutable.value, Value::None);
        self.vm_put_root(fi, &mutable.storage, value);
        let _ = (mutable.name, mutable.kind);
        result
    }

    pub(in crate::interpreter) fn vm_assign_place(&mut self, fi: usize, proto: &Proto, meta: &AssignMeta, line: usize) -> IResult<()> {
        // Resolve RHS and index operands in source order (#179), before
        // any root resolution/take so lowered simple-source errors keep
        // the original evaluation order and lines.
        let rhs = self.vm_arg_value(fi, proto, &meta.rhs, line)?;
        let segments = self.vm_place_seg_views(fi, proto, &meta.place, line)?;
        // Fast path for local-rooted place updates: take the unique local
        // value, read/write its path without heap-allocated segment lists,
        // and put it back. This preserves copy-on-write and avoids holding
        // extra aliases during mutation.
        if let RootRef::Local(slot) = meta.place.root {
            let slot = slot as usize;
            let mut root = match self.vm_frames[fi].registers.get_mut(slot).and_then(|v| v.take()) {
                Some(v) => v,
                None => {
                    let name = proto.local_names.get(slot).map(|s| s.as_str()).unwrap_or("<local>");
                    return Err(uninitialized_error(line, name));
                }
            };
            let result = (|| -> IResult<()> {
                // Compound updates (#145): resolve the segment views
                // once — index registers in order, after the
                // uninitialized-local check above — walk the old value
                // from the borrowed root, apply, then descend/set
                // reusing the same views instead of re-reading the
                // index registers a second time. `old` is scoped to
                // the computed block so no alias survives into the
                // mutation. Plain updates keep the former flow below
                // (index registers read during descend, once).
                if let Some(bop) = meta.op {
                    let computed = {
                        let old = self.vm_walk_segments_ref(&root, &segments, line)?;
                        apply_binary(bop, &old, &rhs, line)?
                    };
                    if segments.is_empty() {
                        return Err(err_kind(line, "value", "invalid assignment target"));
                    }
                    let last = segments.len() - 1;
                    let mut parent: &mut Value = &mut root;
                    for i in 0..last {
                        parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                    }
                    return set_final(parent, segments.get(last).seg_ref(), computed, line);
                }
                if segments.is_empty() {
                    return Err(err_kind(line, "value", "invalid assignment target"));
                }
                let last = segments.len() - 1;
                let mut parent: &mut Value = &mut root;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), rhs, line)
            })();
            self.vm_frames[fi].registers[slot] = Some(root);
            return result;
        }
        // Fast path for module-global-rooted place updates (#145):
        // `name` resolves to an assigned global slot (one lookup via
        // `vm_global_assigned_slot`; an unassigned/missing/imported/
        // builtin name falls through to the generic path below with
        // its exact errors). Segment views are built first (index
        // registers in order), mirroring the generic path. Compound
        // updates read the old value from a single clone of the
        // current slot, apply, then take the current slot value and
        // mutate it — the same take-after-read flow as
        // `vm_mutate_root`, so a value reassigned by a host getter
        // during the read is the one mutated. Plain updates take the
        // slot directly. Empty segments keep the generic
        // invalid-target errors (after the compound read/apply,
        // before any mutation).
        if let RootRef::Name(global_name) = &meta.place.root {
            if let Some(slot) = self.vm_global_assigned_slot(fi, global_name) {
                let module_id = self.vm_frames[fi].module_id;
                if let Some(bop) = meta.op {
                    let computed = {
                        let base = self.loader.modules[module_id]
                            .global_slots
                            .get(slot)
                            .and_then(|v| v.clone())
                            .ok_or_else(|| {
                                err_kind(
                                    line,
                                    "undefined",
                                    format!("undefined variable '{}'", global_name),
                                )
                            })?;
                        let old = self.vm_walk_segments_owned(base, &segments, line)?;
                        apply_binary(bop, &old, &rhs, line)?
                    };
                    if segments.is_empty() {
                        return Err(err_kind(line, "value", "invalid assignment target"));
                    }
                    let mut root = match self.loader.modules[module_id]
                        .global_slots
                        .get_mut(slot)
                        .and_then(|v| v.take())
                    {
                        Some(v) => v,
                        None => {
                            return Err(err_kind(
                                line,
                                "undefined",
                                format!("undefined variable '{}'", global_name),
                            ))
                        }
                    };
                    let result = (|| -> IResult<()> {
                        let last = segments.len() - 1;
                        let mut parent: &mut Value = &mut root;
                        for i in 0..last {
                            parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                        }
                        set_final(parent, segments.get(last).seg_ref(), computed, line)
                    })();
                    if slot < self.loader.modules[module_id].global_slots.len() {
                        self.loader.modules[module_id].global_slots[slot] = Some(root);
                    }
                    return result;
                }
                if segments.is_empty() {
                    return Err(err_kind(line, "value", "invalid assignment target"));
                }
                let mut root = match self.loader.modules[module_id]
                    .global_slots
                    .get_mut(slot)
                    .and_then(|v| v.take())
                {
                    Some(v) => v,
                    None => {
                        return Err(err_kind(
                            line,
                            "undefined",
                            format!("undefined variable '{}'", global_name),
                        ))
                    }
                };
                let result = (|| -> IResult<()> {
                    let last = segments.len() - 1;
                    let mut parent: &mut Value = &mut root;
                    for i in 0..last {
                        parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                    }
                    set_final(parent, segments.get(last).seg_ref(), rhs, line)
                })();
                if slot < self.loader.modules[module_id].global_slots.len() {
                    self.loader.modules[module_id].global_slots[slot] = Some(root);
                }
                return result;
            }
        }
        // Resolve the root once (#98): `info` serves the compound read,
        // its borrowed name/kind/storage (`meta_root`) serve the
        // mutation, and the cloned root value is dropped before mutating
        // so no alias survives into a `make_*_mut` call. Segment index
        // registers are still read (in order) before the read/mutation,
        // exactly as the former owned-segment materialization did.
        let info = self.vm_root_info(fi, proto, &meta.place.root);
        if let Some(bop) = meta.op {
            // `info.kind` already encodes the builtin-only case from
            // the single root resolution above (`is_builtin` is
            // exactly `builtin_static(name).is_some()`), so the
            // former second global/imports lookup is unnecessary (#145).
            if info.kind == RootKind::BuiltinOnly {
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", info.name)));
            }
            let old = self.vm_read_place(&info, &segments, line)?;
            let computed = apply_binary(bop, &old, &rhs, line)?;
            if segments.is_empty() {
                return Err(err_kind(line, "value", "invalid assignment target"));
            }
            let meta_root = info.meta();
            drop(info);
            let last = segments.len() - 1;
            self.vm_mutate_root(fi, &meta.place.root, meta_root, line, |_interp, root_value| {
                let mut parent: &mut Value = root_value;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), computed, line)
            })?;
        } else {
            if segments.is_empty() {
                return Err(err_kind(line, "value", "invalid assignment target"));
            }
            let meta_root = info.meta();
            drop(info);
            let last = segments.len() - 1;
            self.vm_mutate_root(fi, &meta.place.root, meta_root, line, |_interp, root_value| {
                let mut parent: &mut Value = root_value;
                for i in 0..last {
                    parent = descend_mut(parent, segments.get(i).seg_ref(), line)?;
                }
                set_final(parent, segments.get(last).seg_ref(), rhs, line)
            })?;
        }
        Ok(())
    }

    pub(in crate::interpreter) fn vm_bind_destructure(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<()> {
        match desc {
            PatternDesc::Binding { target } => self.vm_assign_binding(fi, target, value.clone(), line),
            PatternDesc::List(elems) => {
                let Value::List(items) = value else {
                    return Err(err_kind(
                        line,
                        "type",
                        format!("cannot destructure {} (type {}) as a list", value.repr(), value.type_name()),
                    ));
                };
                if items.len() != elems.len() {
                    return Err(err_kind(
                        line,
                        "value",
                        format!(
                            "cannot destructure list of length {} into {} names",
                            items.len(),
                            elems.len()
                        ),
                    ));
                }
                for (sub, item) in elems.iter().zip(items.iter()) {
                    self.vm_bind_destructure(fi, proto, sub, item, line)?;
                }
                Ok(())
            }
            PatternDesc::Invalid => Err(err_kind(line, "value", "invalid destructuring pattern")),
            _ => Err(err_kind(line, "value", "invalid destructuring pattern")),
        }
    }

    /// Test desc against value and, only on a full match, perform
    /// its bindings (#86).
    ///
    /// Two passes keep this allocation-free on both paths: the shape
    /// pass (vm_pattern_matches) performs no binding writes and no
    /// heap allocation, so a failed arm -- including one whose deep
    /// subpattern fails after earlier fields would have bound -- leaves
    /// every destination untouched (failure atomicity). Only when the
    /// whole pattern matched does the binding pass (vm_bind_pattern)
    /// walk the tree again writing each binding directly, in the same
    /// depth-first field order the previous collected-bindings
    /// assignment used. Nothing runs user code between the passes (the
    /// shape pass only reads registers, enum fields, and compares
    /// literals), so the binding pass cannot newly fail on shape; its
    /// only errors are the assignment errors themselves (e.g. an
    /// imported target), raised in the same order and after the same
    /// preceding assignments as before. Assignments still happen
    /// before any guard is evaluated by the caller, exactly as before.
    pub(in crate::interpreter) fn vm_test_pattern(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<bool> {
        if !self.vm_pattern_matches(fi, proto, desc, value, line)? {
            return Ok(false);
        }
        self.vm_bind_pattern(fi, proto, desc, value, line)?;
        Ok(true)
    }

    /// Shape-only pattern test: no binding writes, no allocation.
    pub(in crate::interpreter) fn vm_pattern_matches(
        &self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<bool> {
        match desc {
            PatternDesc::Wildcard => Ok(true),
            PatternDesc::Literal(lit) => Ok(lit == value),
            PatternDesc::Invalid | PatternDesc::List(_) => Ok(false),
            PatternDesc::Binding { .. } => Ok(true),
            PatternDesc::Variant { head_reg, variant, fields } => {
                let Value::EnumValue(ev) = value else {
                    return Ok(false);
                };
                let head = self.reg_get(fi, *head_reg as u32)?;
                let Value::EnumType(decl) = head else {
                    return Err(err_kind(line, "type", "internal error: unresolved enum head"));
                };
                if !Rc::ptr_eq(ev.enum_type(), &decl) || ev.variant() != *variant {
                    return Ok(false);
                }
                for (fname, sub) in fields {
                    let Some(fv) = ev.field_value(fname) else {
                        return Ok(false);
                    };
                    if !self.vm_pattern_matches(fi, proto, sub, fv, line)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    /// Write a pattern's bindings directly to their destinations.
    /// Callers must have established vm_pattern_matches for the same
    /// pattern and value first; the shape re-checks here therefore
    /// cannot fail (no user code runs between the passes), and any
    /// mismatch is an internal error rather than a silent partial
    /// bind. Traversal order matches the old collected-bindings order.
    pub(in crate::interpreter) fn vm_bind_pattern(
        &mut self,
        fi: usize,
        proto: &Proto,
        desc: &PatternDesc,
        value: &Value,
        line: usize,
    ) -> IResult<()> {
        match desc {
            PatternDesc::Wildcard | PatternDesc::Literal(_) | PatternDesc::Invalid | PatternDesc::List(_) => {
                Ok(())
            }
            PatternDesc::Binding { target } => self.vm_assign_binding(fi, target, value.clone(), line),
            PatternDesc::Variant { head_reg, variant, fields } => {
                let Value::EnumValue(ev) = value else {
                    return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                };
                let head = self.reg_get(fi, *head_reg as u32)?;
                let Value::EnumType(decl) = head else {
                    return Err(err_kind(line, "type", "internal error: unresolved enum head"));
                };
                if !Rc::ptr_eq(ev.enum_type(), &decl) || ev.variant() != *variant {
                    return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                }
                for (fname, sub) in fields {
                    let Some(fv) = ev.field_value(fname) else {
                        return Err(err_kind(line, "type", "internal error: pattern binding out of sync with match"));
                    };
                    self.vm_bind_pattern(fi, proto, sub, fv, line)?;
                }
                Ok(())
            }
        }
    }
}
