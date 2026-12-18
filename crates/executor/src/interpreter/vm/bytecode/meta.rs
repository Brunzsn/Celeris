//! Decoded instruction metadata objects shared by the compiler and VM.

use levitas_syntax::ast::BinaryOp;
use levitas_core::ops::{MethodFlags, MethodId};
use levitas_core::value::Value;

#[derive(Debug, Clone)]
pub struct ParamMeta {
    pub name: String,
    pub slot: u16,
    pub has_default: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum CaptureSource {
    ParentLocal(u16),
    ParentCapture(u16),
}

#[derive(Debug, Clone)]
pub enum RootRef {
    Local(u16),
    Capture(u16),
    Name(String),
}

#[derive(Debug, Clone)]
pub enum SegmentDesc {
    Index(u16),
    /// Index operand lowered to a direct value source (#179): avoids
    /// a temp register + LOAD/clear around simple local/const/capture
    /// index expressions.
    IndexArg(ArgSource),
    Key(String),
}

#[derive(Debug, Clone)]
pub struct PlaceDesc {
    pub root: RootRef,
    pub segments: Vec<SegmentDesc>,
}

#[derive(Debug, Clone)]
pub enum BindingTarget {
    Local(u16),
    Global(u16),
    Imported(String),
}

#[derive(Debug, Clone)]
pub enum PatternDesc {
    Wildcard,
    Binding { target: BindingTarget },
    Literal(Value),
    Invalid,
    /// Destructuring pattern list (assignment / loop-pattern binding).
    List(Vec<PatternDesc>),
    Variant { head_reg: u16, variant: String, fields: Vec<(String, PatternDesc)> },
}

#[derive(Debug, Clone)]
pub struct VariantCheck {
    pub variant: String,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VariantHeadMeta {
    pub checks: Vec<VariantCheck>,
}


#[derive(Debug, Clone, Copy)]
pub enum GlobalRhs {
    Const(u32),
    /// Already-evaluated temporary register (compound-assignment rhs
    /// evaluated before this instruction); read errors use the
    /// instruction line, exactly as the former temp read did.
    Reg(u16),
    /// Deferred direct local-slot read (plain self-assignment with a
    /// local rhs, fused #155); line is the binary expression line,
    /// matching the former BINARY_SRC Reg-source error line.
    DirectReg { reg: u16, line: u32 },
    /// Deferred module-global read; line is the rhs variable line.
    Global { slot: u16, line: u32 },
    /// Deferred imported-binding read; line is the rhs variable line.
    Import { name: u32, line: u32 },
    /// Deferred capture read; line is the rhs variable line.
    Capture { idx: u16, line: u32 },
}

#[derive(Debug, Clone)]
pub struct CompoundGlobalMeta {
    pub slot: u16,
    pub op: BinaryOp,
    pub rhs: GlobalRhs,
    /// Line for the undefined-old-value error: lhs variable line for
    /// a plain self-assignment, statement line for a compound
    /// assignment (identical to the former paths' errors, #155).
    pub lhs_line: u32,
    /// Evaluation order encoded at compile time (#155): true for
    /// compound assignments (rhs evaluated first, as the former
    /// temp-load path did), false for plain self-assignments
    /// (lhs read first, as BINARY_SRC did).
    pub rhs_first: bool,
}

#[derive(Debug, Clone)]
pub struct PatternBranchMeta {
    pub target_ip: u32,
    pub read_line: u32,
}


#[derive(Debug, Clone)]
pub struct AttrStep {
    pub name: String,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct AttrPathMeta {
    pub steps: Vec<AttrStep>,
}

#[derive(Debug, Clone)]
pub struct CmpBranchMeta {
    pub op: BinaryOp,
    pub lhs: ValueSource,
    pub rhs: ValueSource,
    /// True: branch when the comparison is truthy (jump-if-true).
    /// False: branch when it is falsy (jump-if-false).
    pub jump_if_true: bool,
    pub target_ip: u32,
}

/// One pure comparison term in a fused short-circuit chain.
#[derive(Debug, Clone, Copy)]
pub struct CmpTerm {
    pub op: BinaryOp,
    pub lhs: ValueSource,
    pub rhs: ValueSource,
    pub line: u32,
}

/// Fused short-circuit chain of pure comparisons. `all == false` is an
/// OR-chain (true when any term is truthy); `all == true` is an
/// AND-chain (true when every term is truthy). Terms evaluate left to
/// right with the original per-term lines and stop as soon as the
/// combined result is decided.
#[derive(Debug, Clone)]
pub struct CmpChainMeta {
    pub terms: Vec<CmpTerm>,
    pub all: bool,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

/// Branch on the truthiness of a pure metadata value source without
/// materializing it into a temporary register.
#[derive(Debug, Clone, Copy)]
pub struct ValueBranchMeta {
    pub value: ValueSource,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

/// Fused two-update + comparison-chain branch. Executes `binary_srcs[first_src]`
/// into `first_dest`, then `binary_srcs[second_src]` into `second_dest`, then
/// branches on `cmp_chains[chain]`. This generalizes the former
/// INDEX_PAIR_RANGE peephole to any two pure BINARY_SRC updates immediately
/// preceding a comparison-chain branch, while preserving each original
/// instruction's line for diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct PairBranchMeta {
    pub first_dest: u16,
    pub second_dest: u16,
    pub first_src: u32,
    pub second_src: u32,
    pub first_line: u32,
    pub second_line: u32,
    pub chain: u32,
}

/// One argument value source: an already-evaluated register/temporary,
/// a constant-pool entry, or (for the last argument only) a deferred direct
/// read of a local/capture with its original evaluation line. Deferring a
/// trailing local read cannot reorder side effects, and constants have no
/// runtime work at all.
#[derive(Debug, Clone, Copy)]
pub enum ArgSource {
    Reg(u16),
    Const(u32),
    Local { slot: u16, line: u32 },
    Capture { idx: u16, line: u32 },
}

#[derive(Debug, Clone)]
pub enum StaticCallee {
    BuiltinRef(&'static str),
    Import(String),
    /// Parameter/self local that is guaranteed bound for the whole body;
    /// line/error metadata still comes from CallMeta.callee_line.
    Local(u16),
    /// Module-global slot read at call time; only emitted when all
    /// arguments are deferred pure reads/constants so global fetch errors
    /// keep their before-arguments ordering.
    Global(u16),
}

#[derive(Debug, Clone)]
pub struct CallMeta {
    /// Present for OP_CALL_STATIC: the callee is resolved without loading
    /// it into a register first. Dynamic OP_CALL leaves this None.
    pub callee: Option<StaticCallee>,
    pub callee_line: u32,
    pub args: Vec<ArgSource>,
    /// True when any argument source is a deferred local/capture read that
    /// must be validated before callee arity checks (preserving argument
    /// evaluation error precedence).
    pub has_deferred_args: bool,
    /// Number of leading positional arguments (call-site invariant,
    /// precomputed at compile time so VM calls avoid rescanning).
    pub positional_count: u16,
    pub keywords: Vec<(u16, String)>,
}

#[derive(Debug, Clone)]
pub enum MethodReceiver {
    Value(u16),
    Place(PlaceDesc),
}

#[derive(Debug, Clone)]
pub struct MethodMeta {
    /// The method name exactly as written. Preserved verbatim for
    /// diagnostics (`<name> has no method '<name>'`, alias arity
    /// messages such as `push() expects ...`) and for dispatching
    /// names with no interned id (module exports, host methods).
    pub method: String,
    /// Interned method identity resolved once at compile time (#144):
    /// hot dispatch matches this tag, never the name string.
    pub id: MethodId,
    /// Receiver-independent dispatch flags derived from `id` at
    /// compile time (copy/sort/mutating-name/read-only/channel).
    pub flags: MethodFlags,
    pub args: Vec<ArgSource>,
    pub keywords: Vec<(u16, String)>,
    pub receiver: MethodReceiver,
}

#[derive(Debug, Clone, Copy)]
pub enum ValueSource {
    Reg(u16),
    Const(u32),
    Capture { idx: u16, line: u32 },
    Global { slot: u16, line: u32 },
    Import { name: u32, line: u32 },
    /// Pure indexed read backed by `Proto::index_paths`.
    Index(u32),
    /// Unshadowed builtin `length(arg)` call; carries its argument
    /// source and call line so errors match the ordinary call path.
    Length { arg: ArgSource, call_line: u32 },
    /// Inline computed operand `reg op const` (e.g. the left side of
    /// `i % 2 == 0` in a fused comparison branch).
    BinaryConst { op: BinaryOp, reg: u16, k: u32, line: u32 },
}

/// One indexing step of an index path: the key source and the line of
/// the corresponding `base[key]` expression (used for key read errors
/// and out-of-range/index diagnostics).
#[derive(Debug, Clone, Copy)]
pub struct IndexStep {
    pub key: ValueSource,
    pub line: u32,
}

/// General chained index read `base[key_0][key_1]...`. Keeping the base
/// and keys as value sources lets the fast path walk nested containers
/// by reference without materializing intermediate rows.
#[derive(Debug, Clone)]
pub struct IndexPathMeta {
    pub base: ValueSource,
    pub steps: Vec<IndexStep>,
}

#[derive(Debug, Clone)]
pub struct BinarySrcMeta {
    pub op: BinaryOp,
    pub lhs: ValueSource,
    pub rhs: ValueSource,
    pub rhs_first: bool,
}

#[derive(Debug, Clone)]
pub struct IndexComputedMeta {
    pub op: BinaryOp,
    pub lhs: u16,
    pub k: u32,
    pub inner_line: u32,
}

#[derive(Debug, Clone)]
pub struct BindLocalsMeta {
    pub targets: Vec<(u16, ArgSource)>,
}

#[derive(Debug, Clone)]
pub struct AssignMeta {
    /// RHS operand source (#179): simple constants/locals/captures are
    /// carried directly in metadata instead of a temp register.
    pub rhs: ArgSource,
    pub place: PlaceDesc,
    pub op: Option<BinaryOp>,
}

#[derive(Debug, Clone)]
pub enum ConstructHead {
    Prefix { reg: u16, last: String },
    Prepared { reg: u16, variant: String, is_variant_reg: u16 },
    Value(u16),
}

#[derive(Debug, Clone)]
pub struct ConstructMeta {
    pub head: ConstructHead,
    pub fields: Vec<(String, u16)>,
}

#[derive(Debug, Clone, Copy)]
pub enum SliceBoundMeta {
    /// Bound value held in a register at execution (#156: borrowed,
    /// never cloned, by OP_SLICE).
    Reg(u16),
    /// Bound value from the proto constant pool (#156): literal /
    /// constant-folded bounds skip the temp-register load entirely
    /// and are borrowed from `proto.constants` at execution.
    Const(u32),
}

#[derive(Debug, Clone)]
pub struct SliceMeta {
    pub start: Option<SliceBoundMeta>,
    pub stop: Option<SliceBoundMeta>,
    pub step: Option<SliceBoundMeta>,
}

#[derive(Debug, Clone)]
pub enum FormatPartMeta {
    Text(String),
    Reg(u16),
}

#[derive(Debug, Clone)]
pub struct FormatMeta {
    pub parts: Vec<FormatPartMeta>,
    /// Output capacity hint precomputed once at compile time (#156):
    /// literal text lengths plus a 16-byte estimate per register
    /// part, exactly the fold OP_FORMAT used to recompute on every
    /// execution. Capacity is only a sizing hint; longer spellings
    /// grow the buffer amortized and output bytes are unaffected.
    pub capacity: usize,
}

impl FormatMeta {
    /// Build format metadata, computing the capacity hint from the
    /// parts once (#156) so execution never refolds them.
    pub fn new(parts: Vec<FormatPartMeta>) -> Self {
        let capacity = parts.iter().fold(0usize, |acc, part| {
            acc.saturating_add(match part {
                FormatPartMeta::Text(t) => t.len(),
                FormatPartMeta::Reg(_) => 16,
            })
        });
        FormatMeta { parts, capacity }
    }
}

#[derive(Debug, Clone)]
pub struct RaiseMeta {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ForMeta {
    pub done_ip: u32,
    /// Optional direct loop-variable local slot written by FOR_NEXT /
    /// FOR_RANGE_NEXT instead of the generic base+3 result register.
    pub target_slot: Option<u16>,
    /// Optional direct loop-variable module-global slot written instead of
    /// base+3 (top-level loops with a module-global loop variable).
    pub target_global: Option<u16>,
    /// For the bottom-of-loop next op: jump back into the loop body after
    /// producing the next value. `None` is the loop-entry next.
    pub loop_ip: Option<u32>,
    /// Whether this bottom-of-loop next is the loop back-edge cancellation
    /// safepoint. The second (no-safepoint) bottom next is the target of
    /// continues that originate lexically inside a `finally` and override
    /// pending cancellation.
    pub backedge_safepoint: bool,
    /// Optional fused statement-end temp clear (register base). Runs before
    /// the back-edge cancellation check, matching CLEAR_TEMPS + LOOP_JUMP.
    pub clear_base: Option<u16>,
    /// Exclusive end of the fused clear range (#152): one past the
    /// highest temp slot the loop body could have written. `0` means
    /// frame end and is only for hand-built/legacy metas — compiler
    /// emission always sets a precise end (or no clear at all when the
    /// body cannot write any temp).
    pub clear_end: u16,
}

#[derive(Debug, Clone)]
pub struct FinallyOuter {
    pub try_id: u16,
    pub finally_ip: u32,
}

#[derive(Debug, Clone)]
pub struct FinallyMeta {
    pub try_id: u16,
    pub after_ip: u32,
    pub outer: Option<FinallyOuter>,
    pub outer_jump: Option<FinallyOuter>,
    pub break_target: Option<u32>,
    pub continue_target: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandlerAction {
    Catch,
    Finally(u16),
}

#[derive(Debug, Clone)]
pub struct ExceptionHandler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub action: HandlerAction,
    pub waterline: u16,
}
