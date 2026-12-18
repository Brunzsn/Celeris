//! Language-level value access/mutation semantics independent of host
//! configuration: attributes, places, representations, and coercion helpers.

use super::*;

pub(crate) fn enum_cannot_access(field: &str, enum_name: &str, line: usize) -> levitas_core::RuntimeError {
    err_kind(line, "immutable", format!("cannot access '.{}' on enum {} (match the value to extract its fields)", field, enum_name))
}

/// Attribute read (`obj.name`, spec 5.5): map key, error `.message`/`.kind`,
/// a nullary variant on an enum type value, or an error.
pub(crate) fn get_attribute(base: &Value, name: &str, line: usize) -> IResult<Value> {
    match base {
        Value::Map(_) => match base.map_get_str(name) {
            Some(v) => Ok(v.clone()),
            None => Err(err_kind(line, "key", format!("key not found: {:?}", name))),
        },
        Value::Record(rec) => match rec.typ.field_position(name) {
            Some(pos) => Ok(rec.fields[pos].clone()),
            None => Err(err_kind(line, "key", format!("record {} has no field '{}'", rec.typ.name(), name))),
        },
        Value::Error(payload) if name == "message" => Ok(Value::str(&payload.message)),
        Value::Error(payload) if name == "kind" => Ok(Value::str(&payload.kind)),
        Value::EnumType(decl) => match decl.variant_position(name) {
            // #100: index-based storage — no variant name String is
            // allocated for a nullary variant evaluation.
            Some(variant_index) if decl.variants()[variant_index].fields().is_empty() => {
                Ok(Value::EnumValue(Rc::new(EnumVal::new_declared(decl.clone(), variant_index, Vec::new()))))
            }
            Some(_) => Err(err_kind(line, "type", format!("variant {}.{} has fields; construct it with {}.{} {{ ... }}", decl.name(), name, decl.name(), name))),
            None => Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name(), name))),
        },
        Value::EnumValue(ev) => Err(enum_cannot_access(name, ev.enum_type().name(), line)),
        other => Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
    }
}

/// If `expr` is a pure dotted name path (`a.b.c`, parens transparent),
/// return its segments in order; otherwise None.
pub(crate) fn short(v: &Value) -> String {
    // Identical truncation semantics to building the full repr and
    // cutting it: if the repr has more than 40 chars, keep the first
    // 40 chars (Unicode scalars, never splitting one) plus "...";
    // otherwise keep it whole. The capped sink retains the first 41
    // chars -- enough to decide -- and aborts the walk beyond them,
    // so the cost is bounded by the prefix, not the full repr (#64).
    let mut out = String::new();
    let truncated = {
        let mut sink = CappedReprSink { out: &mut out, chars: 0, limit: 41 };
        let _ = write_repr(v, &mut sink);
        sink.chars > 40
    };
    if truncated {
        // Exactly 41 chars were retained; dropping the last char
        // (String::pop removes one Unicode scalar) leaves the first 40.
        out.pop();
        out.push_str("...");
    }
    out
}

/// Descend one segment into a uniquely-owned container, path-copying
/// through the COW `make_*_mut` helpers (#96).
pub(crate) fn descend_mut<'a>(cur: &'a mut Value, seg: SegRef<'_>, line: usize) -> IResult<&'a mut Value> {
    match seg {
        SegRef::Index(key) => match cur {
            Value::List(_) => {
                let items = cur.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items.get_mut(pos).ok_or_else(|| err_kind(line, "index", "index out of bounds"))
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                // Resolve the position through the side-index before
                // COW (#148); the clone preserves pair order, so the
                // position is valid in the uniquely-owned copy.
                let pos = cur.map_position_for_mutation(key).ok_or_else(|| err_kind(line, "key", format!("key not found: {}", key.repr())))?;
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut pairs[pos].1)
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "cannot mutate through a string index (strings are immutable)")),
            Value::Bytes(_) => Err(err_kind(line, "immutable", "cannot mutate through a bytes index (bytes elements are numbers)")),
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot index {} (type {})", cur.repr(), cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot index {} (type {})", other.repr(), other.type_name()))),
        },
        SegRef::Key(name) => match cur {
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, name))),
            Value::Map(_) => {
                let pos = cur.map_position_str_for_mutation(name).ok_or_else(|| err_kind(line, "key", format!("key not found: {:?}", name)))?;
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut pairs[pos].1)
            }
            Value::EnumValue(ev) => Err(enum_cannot_access(name, ev.enum_type().name(), line)),
            Value::Record(_) => {
                let pos = match cur.record_field_position(name) {
                    Some(pos) => pos,
                    None => {
                        let typ_name = match &*cur { Value::Record(rec) => rec.typ.name(), _ => unreachable!() };
                        return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name)));
                    }
                };
                let rec = cur.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut rec.fields[pos])
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot access '.{}' on {}", name, cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot access '.{}' on {}", name, other.type_name()))),
        },
    }
}

pub(crate) fn set_final(parent: &mut Value, seg: SegRef<'_>, value: Value, line: usize) -> IResult<()> {
    match seg {
        SegRef::Index(key) => match parent {
            Value::List(_) => {
                let items = parent.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items[pos] = value;
                Ok(())
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                parent.map_insert(key.clone(), value).map_err(|e| err_kind(line, "type", e))?;
                Ok(())
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "strings are immutable: cannot assign to a string index")),
            Value::Bytes(data) => {
                let len = data.len();
                let pos = resolve_index(key, len, line)?;
                let byte = to_byte(&value, line)?;
                let data = parent.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?;
                data[pos] = byte;
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign index on {} (type {})", parent.repr(), parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign index on {} (type {})", other.repr(), other.type_name()))),
        },
        SegRef::Key(name) => match parent {
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot assign '.{}'", mv.display, name))),
            Value::Map(_) => {
                parent.map_insert_str(name, value).map_err(|e| err_kind(line, "type", e))?;
                Ok(())
            }
            Value::EnumValue(ev) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {} (enum values are immutable; construct a new value)", name, ev.enum_type().name()))),
            Value::Record(_) => {
                let pos = match parent.record_field_position(name) {
                    Some(pos) => pos,
                    None => {
                        let typ_name = match &*parent { Value::Record(rec) => rec.typ.name(), _ => unreachable!() };
                        return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name)));
                    }
                };
                let rec = parent.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                rec.fields[pos] = value;
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {}", name, parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign '.{}' on {}", name, other.type_name()))),
        },
    }
}

/// A sink retaining at most `limit` chars: once the limit is reached
/// the next char fails the write, so a `write_repr` walk aborts
/// instead of streaming a whole (possibly huge or deeply nested)
/// repr just to keep a bounded prefix.
struct CappedReprSink<'a> {
    out: &'a mut String,
    chars: usize,
    limit: usize,
}
impl fmt::Write for CappedReprSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for ch in s.chars() {
            if self.chars >= self.limit {
                return Err(fmt::Error);
            }
            self.out.push(ch);
            self.chars += 1;
        }
        Ok(())
    }
}

impl Interpreter {
    pub(crate) fn get_attribute_ctx(&mut self, base: &Value, name: &str, line: usize) -> IResult<Value> {
        match base {
            Value::Host(_) => self.host_property(base, name, line),
            _ => get_attribute(base, name, line),
        }
    }
}
