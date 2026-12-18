//! Value display and representation formatting.

use super::*;

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::None => write!(f, "none"),
            Value::Bool(b) => write!(f, "{}", b),
            Value::Number(n) => write_number(f, *n),
            Value::Str(s) => write!(f, "{}", &**s),
            Value::Bytes(data) => write_bytes_repr(data, f),
            Value::List(_) | Value::Map(_) | Value::Record(_) => write_repr(self, f),
            Value::RecordType(typ) => write!(f, "<record {}>", typ.name),
            Value::VmFunction(func) => match &func.name {
                Some(name) => write!(f, "<fn {}>", name),
                None => write!(f, "<function>"),
            },
            Value::NativeFunction(nf) => write!(f, "{}", nf.display()),
            Value::Host(h) => write!(f, "{}", h.display_string()),
            Value::Builtin(name) => write!(f, "<builtin {}>", name),
            Value::BuiltinRef(name) => write!(f, "<builtin {}>", name),
            Value::EnumType(d) => write!(f, "<enum {}>", d.name),
            Value::EnumValue(v) => write_enum_repr(v, f),
            Value::Module(m) => write!(f, "<module {}>", m.display),
            Value::Cell(_) => write!(f, "<cell>"),
            Value::Task(_) => write!(f, "<task>"),
            Value::Channel(_) => write!(f, "<channel>"),
            Value::Error(payload) => write!(f, "{}", payload.message),
        }
    }
}

/// One unit of pending repr output on the explicit worklist used by
/// `write_repr`/`write_enum_repr`: a value (or enum) still to expand,
/// or literal text (a separator, bracket, or field name) to emit in
/// member order. Pending work sits on an explicit worklist (inline,
/// spilling to the heap when deep; see `ReprWorklist`), so the call
/// stack does not grow with nesting depth.
#[derive(Clone, Copy)]
enum ReprTask<'a> {
    Value(&'a Value),
    Enum(&'a EnumVal),
    Text(&'a str),
}

/// Bounded inline stack for repr worklists (#90): shallow containers
/// (the overwhelmingly common case) render with no heap allocation at
/// all, so `string(container)`/f-string container interpolations cost
/// only their output buffer. Once more than the inline capacity of
/// tasks is pending, the inline segment spills into a heap Vec and the
/// stack continues there, preserving the exact LIFO task order and the
/// unbounded depth of the former heap-only worklist.
const REPR_INLINE_CAPACITY: usize = 16;

struct ReprWorklist<'a> {
    inline: [Option<ReprTask<'a>>; REPR_INLINE_CAPACITY],
    inline_len: usize,
    heap: Vec<ReprTask<'a>>,
}

impl<'a> ReprWorklist<'a> {
    fn new(first: ReprTask<'a>) -> Self {
        let mut inline = [None; REPR_INLINE_CAPACITY];
        inline[0] = Some(first);
        ReprWorklist { inline, inline_len: 1, heap: Vec::new() }
    }

    fn push(&mut self, task: ReprTask<'a>) {
        if !self.heap.is_empty() {
            self.heap.push(task);
        } else if self.inline_len < REPR_INLINE_CAPACITY {
            self.inline[self.inline_len] = Some(task);
            self.inline_len += 1;
        } else {
            // Spill: the whole inline segment becomes the bottom of the
            // heap segment; later pushes/pops operate on the heap while
            // it is non-empty, which is exactly the former stack order.
            for slot in self.inline[..self.inline_len].iter_mut() {
                self.heap.push(slot.take().expect("inline slot below len"));
            }
            self.inline_len = 0;
            self.heap.push(task);
        }
    }

    fn pop(&mut self) -> Option<ReprTask<'a>> {
        if let Some(task) = self.heap.pop() {
            Some(task)
        } else if self.inline_len > 0 {
            self.inline_len -= 1;
            self.inline[self.inline_len].take()
        } else {
            None
        }
    }
}

/// Drive a repr worklist into a sink, emitting each output byte
/// exactly once and never materializing a child String. Containers
/// write their opening punctuation (and any field-name prefix)
/// immediately, then push their remaining members, separators, and
/// closing punctuation in reverse so the stack pops them in output
/// order. A sink error (for example a capped sink that stops early)
/// aborts the walk through the `?` propagation below, abandoning the
/// unemitted worklist.
fn write_repr_tasks<W: fmt::Write>(first: ReprTask<'_>, out: &mut W) -> fmt::Result {
    let mut work = ReprWorklist::new(first);
    while let Some(task) = work.pop() {
        match task {
            ReprTask::Text(text) => out.write_str(text)?,
            ReprTask::Enum(ev) => {
                let field_count = ev.field_count();
                if field_count == 0 {
                    write!(out, "{}.{}", ev.enum_type().name(), ev.variant())?;
                } else {
                    write!(out, "{}.{} {{ ", ev.enum_type().name(), ev.variant())?;
                    work.push(ReprTask::Text(" }"));
                    for i in (0..field_count).rev() {
                        let (name, v) = ev.field_at(i).expect("field_count bounds field_at");
                        work.push(ReprTask::Value(v));
                        work.push(ReprTask::Text(": "));
                        work.push(ReprTask::Text(name));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
            }
            ReprTask::Value(value) => match value {
                Value::Str(s) => write!(out, "{:?}", &**s)?,
                Value::Bytes(data) => write_bytes_repr(data, out)?,
                Value::List(items) => {
                    out.write_str("[")?;
                    work.push(ReprTask::Text("]"));
                    for (i, item) in items.iter().enumerate().rev() {
                        work.push(ReprTask::Value(item));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
                Value::Map(pairs) => {
                    out.write_str("{")?;
                    work.push(ReprTask::Text("}"));
                    for (i, (k, v)) in pairs.iter().enumerate().rev() {
                        work.push(ReprTask::Value(v));
                        work.push(ReprTask::Text(": "));
                        work.push(ReprTask::Value(k));
                        if i > 0 {
                            work.push(ReprTask::Text(", "));
                        }
                    }
                }
                Value::EnumValue(v) => work.push(ReprTask::Enum(v)),
                Value::Record(rec) => {
                    if rec.fields.is_empty() {
                        write!(out, "{} {{}}", rec.typ.name())?;
                    } else {
                        write!(out, "{} {{ ", rec.typ.name())?;
                        work.push(ReprTask::Text(" }"));
                        // Declaration order over the zip of declared field
                        // names with stored values, as the former join did:
                        // zipped length is the shorter of the two.
                        let zipped = rec.typ.fields().len().min(rec.fields.len());
                        for i in (0..zipped).rev() {
                            work.push(ReprTask::Value(&rec.fields[i]));
                            work.push(ReprTask::Text(": "));
                            work.push(ReprTask::Text(&rec.typ.fields()[i]));
                            if i > 0 {
                                work.push(ReprTask::Text(", "));
                            }
                        }
                    }
                }
                Value::Error(payload) => write!(out, "error({:?}, {:?})", payload.kind, payload.message)?,
                // Cells are atomic: never descend into the interior (SPEC 4.7/10.5).
                Value::Cell(_) => out.write_str("<cell>")?,
                // Tasks/channels are atomic: never descend into state/queues (SPEC 4.7).
                Value::Task(_) => out.write_str("<task>")?,
                Value::Channel(_) => out.write_str("<channel>")?,
                other => write!(out, "{}", other)?,
            },
        }
    }
    Ok(())
}

/// Write the nested (repr) form of a value directly into a sink
/// (#64): leaf values are formatted in place and containers expand
/// onto an explicit worklist feeding the same sink, so no per-level
/// child Strings are built or joined, total work is linear in the
/// output size, and the call stack does not grow with nesting depth
/// (dropping a deeply nested `Value` itself remains recursive in the
/// value representation, unchanged by this rendering). Output is
/// byte-for-byte the former `Value::repr`: strings quoted and
/// escaped exactly as `{:?}`, separators ", " / ": ", record and
/// enum fields in declaration order, error payloads as
/// `error(kind, message)` with `{:?}` quoting, and cells, tasks, and
/// channels atomic (never descended into, SPEC 4.7/10.5). Leaf values
/// without a container form render through `Display`, exactly as the
/// former catch-all arm (`other => format!("{}", other)`) did.
pub fn write_repr<W: fmt::Write>(value: &Value, out: &mut W) -> fmt::Result {
    write_repr_tasks(ReprTask::Value(value), out)
}

/// Write an enum value's display/repr form directly into a sink (see
/// `write_repr`): `Name.Variant` for a zero-field variant, else
/// `Name.Variant { field: repr, ... }` in declaration order, with no
/// per-field intermediate Strings. Byte-for-byte `EnumVal::render`.
pub fn write_enum_repr<W: fmt::Write>(value: &EnumVal, out: &mut W) -> fmt::Result {
    write_repr_tasks(ReprTask::Enum(value), out)
}

/// Write bytes display/repr text (SPEC 4.7) directly into a sink:
/// `b"..."` with `\n`/`\r`/`\t`/`\\`/`\"` escapes, printable ASCII
/// (0x20..=0x7E) verbatim, everything else as `\xNN` (lowercase hex).
/// Byte-for-byte `bytes_repr`.
pub fn write_bytes_repr<W: fmt::Write>(data: &[u8], out: &mut W) -> fmt::Result {
    out.write_str("b\"")?;
    for &b in data {
        match b {
            b'\n' => out.write_str("\\n")?,
            b'\r' => out.write_str("\\r")?,
            b'\t' => out.write_str("\\t")?,
            92 => out.write_str("\\\\")?,
            b'"' => out.write_str("\\\"")?,
            0x20..=0x7E => write!(out, "{}", b as char)?,
            _ => write!(out, "\\x{:02x}", b)?,
        }
    }
    out.write_str("\"")
}

/// Bytes display/repr text (SPEC 4.7): both forms are identical.
pub fn bytes_repr(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() + 3);
    // Writing to a String is infallible.
    let _ = write_bytes_repr(data, &mut out);
    out
}
