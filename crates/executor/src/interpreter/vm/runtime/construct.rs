//! Record and enum construction helpers for the register VM.

use super::*;
use std::rc::Weak;

/// Per-type field-order indexes for record/enum construction (#43),
/// cached on the interpreter so repeated constructions do not rescan
/// the declared fields (or, for enums, the declared variants) on
/// every execution.
///
/// Keys are allocation addresses of the type values (nominal identity
/// is the Rc allocation, as in the collector registries); the stored
/// Weak keeps no type alive and is checked with Rc::ptr_eq on every
/// hit, so a descriptor is only reused for the exact allocation it was
/// built from, and a dead entry is rebuilt (and replaced) instead of
/// ever being trusted for a different allocation.
#[derive(Debug, Default)]
pub(crate) struct ConstructIndexCache {
    pub(in crate::interpreter) records: HashMap<usize, (Weak<RecordTypeVal>, Rc<RecordConstructIndex>)>,
    pub(in crate::interpreter) enums: HashMap<usize, (Weak<EnumTypeVal>, Rc<EnumConstructIndex>)>,
}

/// Declared-field lookup for one record type: each field name maps to
/// every declared slot carrying that name (exactly one for ordinary
/// declarations; parser-built types cannot repeat a name, but filling
/// every matching slot reproduces the previous per-declared find
/// behavior for that degenerate case too).
#[derive(Debug)]
pub(crate) struct RecordConstructIndex {
    pub(in crate::interpreter) slots_by_field: HashMap<String, Rc<[usize]>>,
}

impl RecordConstructIndex {
    pub(crate) fn declared_slots(&self, name: &str) -> Option<&[usize]> {
        self.slots_by_field.get(name).map(|slots| &**slots)
    }
}

/// Declared variant/field lookup for one enum type. The variant map
/// keeps the first variant of a given name, matching
/// EnumTypeVal::variant linear find; field maps are parallel to
/// EnumTypeVal::variants and follow the same multi-slot rule as
/// records.
#[derive(Debug)]
pub(crate) struct EnumConstructIndex {
    pub(in crate::interpreter) variant_by_name: HashMap<String, usize>,
    pub(in crate::interpreter) slots_by_variant_field: Vec<HashMap<String, Rc<[usize]>>>,
}

impl EnumConstructIndex {
    pub(crate) fn variant_index(&self, name: &str) -> Option<usize> {
        self.variant_by_name.get(name).copied()
    }

    pub(crate) fn declared_slots(&self, variant: usize, name: &str) -> Option<&[usize]> {
        self.slots_by_variant_field[variant].get(name).map(|slots| &**slots)
    }
}

fn construct_field_slots(fields: &[String]) -> HashMap<String, Rc<[usize]>> {
    let mut slots_by_field: HashMap<String, Vec<usize>> = HashMap::new();
    for (slot, name) in fields.iter().enumerate() {
        slots_by_field.entry(name.clone()).or_default().push(slot);
    }
    slots_by_field
        .into_iter()
        .map(|(name, slots)| (name, Rc::from(slots)))
        .collect()
}

impl ConstructIndexCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_index(&mut self, typ: &Rc<RecordTypeVal>) -> Rc<RecordConstructIndex> {
        let key = Rc::as_ptr(typ) as usize;
        if let Some((live, index)) = self.records.get(&key) {
            if live.upgrade().is_some_and(|current| Rc::ptr_eq(&current, typ)) {
                return index.clone();
            }
        }
        let index = Rc::new(RecordConstructIndex {
            slots_by_field: construct_field_slots(typ.fields()),
        });
        self.records.insert(key, (Rc::downgrade(typ), index.clone()));
        index
    }

    pub(crate) fn enum_index(&mut self, decl: &Rc<EnumTypeVal>) -> Rc<EnumConstructIndex> {
        let key = Rc::as_ptr(decl) as usize;
        if let Some((live, index)) = self.enums.get(&key) {
            if live.upgrade().is_some_and(|current| Rc::ptr_eq(&current, decl)) {
                return index.clone();
            }
        }
        let mut variant_by_name: HashMap<String, usize> = HashMap::new();
        let mut slots_by_variant_field = Vec::with_capacity(decl.variants().len());
        for (variant, vdecl) in decl.variants().iter().enumerate() {
            variant_by_name.entry(vdecl.name().to_string()).or_insert(variant);
            slots_by_variant_field.push(construct_field_slots(vdecl.fields()));
        }
        let index = Rc::new(EnumConstructIndex {
            variant_by_name,
            slots_by_variant_field,
        });
        self.enums.insert(key, (Rc::downgrade(decl), index.clone()));
        index
    }
}

impl Interpreter {
    pub(in crate::interpreter) fn vm_construct(&mut self, fi: usize, proto: &Proto, meta: &ConstructMeta, line: usize) -> IResult<Value> {
        let _ = proto;
        match &meta.head {
            ConstructHead::Prepared { reg, variant, is_variant_reg } => {
                let is_variant = self.reg_get(fi, *is_variant_reg as u32)?.truthy();
                if is_variant {
                    let prefix = self.reg_get(fi, *reg as u32)?;
                    let Value::EnumType(decl) = prefix else {
                        return Err(err_kind(line, "type", "internal error: prepared enum head"));
                    };
                    self.vm_construct_enum_meta(&decl, variant, fi, &meta.fields, line)
                } else {
                    let head = self.reg_get(fi, *reg as u32)?;
                    let Value::RecordType(rt) = head else {
                        return Err(err_kind(line, "type", "internal error: prepared record head"));
                    };
                    self.vm_construct_record_meta(rt, fi, &meta.fields, line)
                }
            }
            ConstructHead::Prefix { reg, last } => {
                let prefix = self.reg_get(fi, *reg as u32)?;
                match prefix {
                    Value::EnumType(decl) => self.vm_construct_enum_meta(&decl, last, fi, &meta.fields, line),
                    Value::RecordType(rt) => {
                        Err(err_kind(line, "type", format!("record type {} has no variants", rt.name())))
                    }
                    other => {
                        let head_value = match &other {
                            Value::Module(mv) => {
                                let mv = mv.clone();
                                self.module_export_value(&mv, last, line)?
                            }
                            Value::Host(_) => self.host_property(&other, last, line)?,
                            _ => get_attribute(&other, last, line)?,
                        };
                        self.vm_construct_from_value_meta(head_value, fi, &meta.fields, line)
                    }
                }
            }
            ConstructHead::Value(reg) => {
                let head_value = self.reg_get(fi, *reg as u32)?;
                self.vm_construct_from_value_meta(head_value, fi, &meta.fields, line)
            }
        }
    }

    pub(in crate::interpreter) fn vm_construct_from_value_meta(
        &mut self,
        head_value: Value,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        match head_value {
            Value::EnumType(decl) => {
                let first = decl.variants().first().map(|v| v.name()).unwrap_or("Variant");
                Err(err_kind(
                    line,
                    "type",
                    format!(
                        "enum type {} requires a variant name (write {}.{} {{ ... }})",
                        decl.name(), decl.name(), first
                    ),
                ))
            }
            Value::RecordType(rt) => self.vm_construct_record_meta(rt, fi, fields, line),
            other => Err(err_kind(
                line,
                "type",
                format!("cannot construct record from {} (type {})", other.repr(), other.type_name()),
            )),
        }
    }

    pub(in crate::interpreter) fn vm_construct_record_meta(
        &mut self,
        record_type: Rc<RecordTypeVal>,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        // #150: no per-literal slot_regs heap Vec at any field
        // count, and no construct-index cache work for the common
        // declaration-order literal form.
        let declared = record_type.fields();
        // Fast path: supplied fields already appear in declaration
        // order and the declared names are unique, so supplied
        // order is declaration order and no field can be duplicate,
        // unknown, or missing; fill the values buffer directly in
        // supplied order. Uniqueness matters: a degenerate
        // declaration repeating a name (only host-built types can;
        // parser-built ones cannot) makes the second supplied
        // occurrence of that name a duplicate in the general path,
        // so such types must not take this path.
        if fields.len() == declared.len()
            && fields.iter().zip(declared.iter()).all(|((name, _), decl)| name == decl)
            && declared.iter().enumerate().all(|(idx, decl)| !declared[..idx].contains(decl))
        {
            let mut values: Vec<Value> = Vec::with_capacity(declared.len());
            for (_name, reg) in fields {
                values.push(self.vm_frames[fi].registers[*reg as usize].clone().unwrap_or(Value::None));
            }
            return Ok(Value::Record(Rc::new(RecordVal { typ: record_type, fields: values })));
        }
        // General path: validation/reordering re-scans the
        // compile-time supplied list instead of tracking filled
        // slots in a heap Vec (as the enum path does since #100).
        // Precedence is unchanged: looping in supplied order,
        // duplicate before unknown for each name, then missing in
        // declaration order. A supplied name is a duplicate
        // exactly when an earlier supplied entry declared the same
        // slots (the former filled-slot test over declared_slots);
        // distinct declared names own disjoint slot sets because
        // each declared slot carries exactly one name, so slot
        // intersection is non-empty iff the earlier name is the
        // same name. Multi-slot declared names are covered: a
        // repeated name intersects its own slots.
        let index = self.construct_index_cache.record_index(&record_type);
        for (supplied_idx, (name, _reg)) in fields.iter().enumerate() {
            match index.declared_slots(name) {
                Some(_slots) => {
                    if fields[..supplied_idx].iter().any(|(prev_name, _)| prev_name == name) {
                        return Err(err_kind(line, "value", format!("duplicate field '{}' in record {}", name, record_type.name())));
                    }
                }
                None => {
                    return Err(err_kind(line, "key", format!("record {} has no field '{}'", record_type.name(), name)));
                }
            }
        }
        // Build in declaration order in a single pass; the first
        // declared field no supplied entry fills is the missing
        // error (a declared slot is filled iff its declared name
        // was supplied, multi-slot names included).
        let mut values: Vec<Value> = Vec::with_capacity(declared.len());
        for decl in declared {
            let reg = fields
                .iter()
                .find(|(name, _)| name == decl)
                .map(|(_, reg)| *reg)
                .ok_or_else(|| err_kind(line, "value", format!("missing field '{}' for record {}", decl, record_type.name())))?;
            values.push(self.vm_frames[fi].registers[reg as usize].clone().unwrap_or(Value::None));
        }
        Ok(Value::Record(Rc::new(RecordVal { typ: record_type, fields: values })))
    }

    pub(in crate::interpreter) fn vm_construct_enum_meta(
        &mut self,
        decl: &Rc<EnumTypeVal>,
        variant_name: &str,
        fi: usize,
        fields: &[(String, u16)],
        line: usize,
    ) -> IResult<Value> {
        // #43: variant and field lookup through the cached per-type
        // index (no per-execution linear scan of variants or fields).
        // Precedence is unchanged: unknown variant first, then, looping
        // in supplied order, duplicate before unknown for each name,
        // then missing in declaration order.
        let index = self.construct_index_cache.enum_index(decl);
        let Some(variant_idx) = index.variant_index(variant_name) else {
            return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), variant_name)));
        };
        let vdecl = &decl.variants()[variant_idx];
        // #100: no slot_regs Vec and no (name, value) buffer on this
        // path — the only allocations are the declaration-order
        // values Vec and the Rc<EnumVal> box (2 total; 1 for a
        // zero-field variant, whose empty Vec allocates nothing).
        // Duplicate/missing checks re-scan the compile-time supplied
        // list instead of tracking filled slots in a heap Vec: a
        // supplied name is a duplicate when its declared slots
        // intersect any earlier supplied entry's slots (exactly the
        // former filled-slot union, multi-slot declared names
        // included), and a declared slot is missing when no supplied
        // entry fills it. Error precedence is unchanged.
        let fills_slot = |name: &str, slot: usize| {
            index
                .declared_slots(variant_idx, name)
                .is_some_and(|slots| slots.contains(&slot))
        };
        for (supplied_idx, (name, _reg)) in fields.iter().enumerate() {
            let Some(slots) = index.declared_slots(variant_idx, name) else {
                return Err(err_kind(
                    line,
                    "type",
                    format!("variant {}.{} has no field '{}'", decl.name(), variant_name, name),
                ));
            };
            let duplicate = fields[..supplied_idx].iter().any(|(prev_name, _)| {
                index
                    .declared_slots(variant_idx, prev_name)
                    .is_some_and(|prev_slots| prev_slots.iter().any(|slot| slots.contains(slot)))
            });
            if duplicate {
                return Err(err_kind(
                    line,
                    "value",
                    format!("duplicate field '{}' in variant {}.{}", name, decl.name(), variant_name),
                ));
            }
        }
        for (slot, f) in vdecl.fields().iter().enumerate() {
            if !fields.iter().any(|(name, _)| fills_slot(name, slot)) {
                return Err(err_kind(
                    line,
                    "value",
                    format!("missing field '{}' for variant {}.{}", f, decl.name(), variant_name),
                ));
            }
        }
        let mut values: Vec<Value> = Vec::with_capacity(vdecl.fields().len());
        for slot in 0..vdecl.fields().len() {
            let reg = fields
                .iter()
                .find(|(name, _)| fills_slot(name, slot))
                .map(|(_, reg)| *reg)
                .expect("missing checked");
            let value = self.vm_frames[fi].registers[reg as usize].clone().unwrap_or(Value::None);
            values.push(value);
        }
        Ok(Value::EnumValue(Rc::new(EnumVal::new_declared(decl.clone(), variant_idx, values))))
    }
}
