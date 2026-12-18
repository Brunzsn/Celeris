//! Closure capture storage, VM function values, and module namespace values.

use super::*;

/// A compile-time bytecode closure (SPEC §13.4): compact snapshot of only
/// the free variables the function references. `None` entries are
/// uninitialized-capture markers (reading them raises the uninitialized-local
/// error). `proto_id` indexes the owning interpreter's immutable proto table;
/// the defining-interpreter identity enforces host-boundary ownership.
/// Inline capture storage for a VM function value (#99).
///
/// Zero captures are Empty and a single capture is One, so creating
/// a capture-free or one-capture closure allocates only the
/// Rc<VmFunctionVal> box itself -- no captures slice allocation.
/// Two or more captures use Many (one Rc<[Option<Value>]> box).
/// Cloning is allocation-free in every variant: Empty is trivial,
/// One clones the single Option<Value> handle (refcount bump or
/// scalar copy, never a heap allocation), Many bumps the Rc.
///
/// Slice-like access preserves the former Rc<[Option<Value>]> read
/// semantics exactly: get/iter/len/is_empty delegate to the slot
/// slice (One is a one-element slice, Empty an empty slice), and
/// Index panics out of range exactly like slice indexing. Note
/// is_empty is slot-count based: One(None) (an uninitialized
/// one-capture closure) has len 1 and is not empty, matching a
/// one-element slice holding None.
#[derive(Debug, Clone)]
pub enum Captures {
    Empty,
    One(Option<Value>),
    Many(Rc<[Option<Value>]>),
}

impl Captures {
    pub fn as_slice(&self) -> &[Option<Value>] {
        match self {
            Captures::Empty => &[],
            Captures::One(slot) => std::slice::from_ref(slot),
            Captures::Many(slots) => slots,
        }
    }

    pub fn get(&self, index: usize) -> Option<&Option<Value>> {
        self.as_slice().get(index)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Option<Value>> {
        self.as_slice().iter()
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl Default for Captures {
    fn default() -> Self {
        Captures::Empty
    }
}

impl From<Vec<Option<Value>>> for Captures {
    fn from(mut captures: Vec<Option<Value>>) -> Self {
        match captures.len() {
            0 => Captures::Empty,
            1 => Captures::One(std::mem::take(&mut captures[0])),
            _ => Captures::Many(Rc::from(captures)),
        }
    }
}

impl Index<usize> for Captures {
    type Output = Option<Value>;

    fn index(&self, index: usize) -> &Self::Output {
        &self.as_slice()[index]
    }
}
#[derive(Debug, Clone)]
pub struct VmFunctionVal {
    /// Function name shared with the defining proto (Rc<str> interned
    /// once per proto at compile time): cloning a closure bumps this
    /// refcount instead of allocating a fresh String per closure
    /// (#99). Transfer snapshots still carry plain String copies.
    pub name: Option<Rc<str>>,
    pub proto_id: usize,
    /// Capture slots in proto capture-source order (plus any
    /// host-compat appends), inline for zero/one captures (#99).
    pub captures: Captures,
    pub module_id: usize,
    /// Stable identity of the defining module environment (for example
    /// its canonical path or `repl:root`). Transfer snapshots carry it
    /// so a function sent across isolates/channels can be rebound to
    /// the destination's copy of the same module without a per-spawn
    /// interpreter-id alias registry (SPEC 10.7 module environment
    /// transfer / symbolic import rebinding).
    /// Shared with the defining ModuleEnv (Rc<str> interned once per
    /// module environment): cloning a closure bumps this refcount
    /// instead of allocating a fresh String per closure (#99).
    pub module_identity: Option<Rc<str>>,
    pub interpreter_id: u64,
}

#[derive(Debug, Clone)]
pub struct ModuleVal {
    pub id: usize,
    pub display: String,
    pub identity: String,
    /// Identity of the interpreter that owns module arena slot `id` (SPEC 10.6).
    /// Values remember their defining interpreter so namespaces cannot resolve
    /// against another interpreter's module arena even when ids/identities match.
    pub interpreter_id: u64,
}

