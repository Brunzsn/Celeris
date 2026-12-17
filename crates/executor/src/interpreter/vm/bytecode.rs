//! Immutable bytecode objects and instruction encoding (SPEC §13.4).
//!
//! Every instruction is a fixed-width 32-bit word: an 8-bit opcode plus
//! compact operands. Operands wider than eight bits use a `WIDE` escape
//! prefix followed by one raw 32-bit value word per widened operand. Jump
//! instructions carry a signed offset in their single word.

use levitas_syntax::ast::BinaryOp;
use levitas_core::value::{EnumTypeVal, EnumVariantVal, Number, RecordTypeVal, Value};

/// Method identity/flags interned at compile time (#144), re-exported
/// so bytecode consumers read them through `MethodMeta`.
pub use levitas_core::ops::{MethodFlags, MethodId};
use std::rc::Rc;

// ---- opcodes --------------------------------------------------------------

pub const OP_WIDE: u8 = 0;
pub const OP_LOAD_CONST: u8 = 1;       // a=dest b=const
pub const OP_LOAD_NONE: u8 = 2;        // a=dest
pub const OP_LOAD_TRUE: u8 = 3;        // a=dest
pub const OP_LOAD_FALSE: u8 = 4;       // a=dest
pub const OP_LOAD_LOCAL: u8 = 5;       // a=dest b=slot
pub const OP_STORE_LOCAL: u8 = 6;      // a=slot b=src
pub const OP_LOAD_CAPTURE: u8 = 7;     // a=dest b=idx
pub const OP_LOAD_GLOBAL: u8 = 8;      // a=dest b=slot
pub const OP_STORE_GLOBAL: u8 = 9;     // a=slot b=src
pub const OP_LOAD_IMPORT: u8 = 10;     // a=dest b=name_idx
pub const OP_LOAD_NAME: u8 = 11;       // a=dest b=name_idx (dynamic fallback)
pub const OP_LOAD_UNDEFINED: u8 = 12;  // a=name_idx
pub const OP_CLEAR_TEMPS: u8 = 13;     // a=base b=exclusive end (0=frame end; statement boundary + safepoint)

pub const OP_UNARY_NEG: u8 = 14;       // a=dest b=src
pub const OP_UNARY_NOT: u8 = 15;
pub const OP_UNARY_BITNOT: u8 = 16;
pub const OP_ADD: u8 = 17;             // a=dest b=left c=right
pub const OP_SUB: u8 = 18;
pub const OP_MUL: u8 = 19;
pub const OP_DIV: u8 = 20;
pub const OP_REM: u8 = 21;
pub const OP_POW: u8 = 22;
pub const OP_BITAND: u8 = 23;
pub const OP_BITOR: u8 = 24;
pub const OP_BITXOR: u8 = 25;
pub const OP_SHL: u8 = 26;
pub const OP_SHR: u8 = 27;
pub const OP_EQ: u8 = 28;
pub const OP_NOT_EQ: u8 = 29;
pub const OP_LT: u8 = 30;
pub const OP_LT_EQ: u8 = 31;
pub const OP_GT: u8 = 32;
pub const OP_GT_EQ: u8 = 33;
pub const OP_IN: u8 = 34;

pub const OP_JUMP: u8 = 35;            // signed 24-bit relative word offset
pub const OP_JUMP_IF_FALSE: u8 = 36;   // a=cond, signed 16-bit relative offset
pub const OP_JUMP_IF_BOUND: u8 = 37;     // a=param_idx, signed 16-bit relative offset

pub const OP_MAKE_LIST: u8 = 38;       // a=dest b=start c=count
pub const OP_MAKE_MAP: u8 = 39;        // a=dest b=start c=count (2*count regs)
pub const OP_VALIDATE_MAP_KEY: u8 = 40; // a=reg
pub const OP_MAKE_CLOSURE: u8 = 41;    // a=dest b=proto_id

pub const OP_GET_ATTR: u8 = 42;        // a=dest b=obj c=name_idx
pub const OP_GET_INDEX: u8 = 43;       // a=dest b=obj c=index
pub const OP_SLICE: u8 = 44;           // a=dest b=obj c=slice_meta_idx
pub const OP_FORMAT: u8 = 45;          // a=dest b=format_meta_idx

pub const OP_CALL: u8 = 46;            // a=callee b=dest c=call_meta_idx
pub const OP_METHOD_CALL: u8 = 47;     // a=dest b=method_meta_idx
pub const OP_ASSIGN_PLACE: u8 = 48;    // a=assign_meta_idx
pub const OP_BIND_PATTERN: u8 = 49;    // a=pattern_idx b=value_reg
pub const OP_CONSTRUCT: u8 = 50;       // a=dest b=construct_meta_idx

pub const OP_RESOLVE_VARIANT_HEAD: u8 = 51; // a=reg b=variant_meta_idx
pub const OP_TEST_PATTERN: u8 = 52;    // a=pattern_idx b=value c=dest_bool
pub const OP_NO_MATCH: u8 = 53;        // a=value_reg

pub const OP_SET_TRY_NORMAL: u8 = 54;  // a=try_id
pub const OP_SET_TRY_RETURN: u8 = 55;  // a=try_id b=value_reg
pub const OP_SET_TRY_JUMP: u8 = 56;    // a=try_id b=kind (1 break, 2 continue, 3 continue-from-finally)
pub const OP_DISPATCH_FINALLY: u8 = 57; // a=finally_meta_idx
pub const OP_CLEAR_CAUGHT: u8 = 58;
pub const OP_BIND_CAUGHT_LOCAL: u8 = 59;  // a=slot
pub const OP_BIND_CAUGHT_GLOBAL: u8 = 60; // a=slot
pub const OP_THROW: u8 = 61;           // a=value_reg

pub const OP_RETURN: u8 = 62;          // a=value_reg
pub const OP_RETURN_NONE: u8 = 63;
pub const OP_FLOW_BREAK: u8 = 64;
pub const OP_FLOW_CONTINUE: u8 = 65;
pub const OP_FLOW_RETURN: u8 = 66;     // top-level return outside function
pub const OP_RAISE: u8 = 67;           // a=raise_meta_idx (kind, message)

pub const OP_FOR_PREPARE: u8 = 68;     // a=base reg (4-reg block)
pub const OP_FOR_NEXT: u8 = 69;        // a=base reg b=for_meta_idx
pub const OP_TRUTHY: u8 = 70;          // a=dest b=src
pub const OP_BIND_CAUGHT_IMPORTED: u8 = 71; // a=name_idx
pub const OP_CONSTRUCT_PREPARE: u8 = 72; // a=prefix_reg b=prepare_idx c=flag_reg
pub const OP_CONSTRUCT_CHECK: u8 = 73;   // a=head_reg (validate before fields)
pub const OP_JUMP_IF_FALSE_ABS: u8 = 74;  // a=cond, next word = absolute target ip
pub const OP_JUMP_IF_BOUND_ABS: u8 = 75;  // a=param, next word = absolute target ip
pub const OP_AWAIT: u8 = 76;             // a=dest b=src (task suspension, SPEC 6.7)
pub const OP_LOOP_JUMP: u8 = 77;         // signed 24-bit relative, loop back-edge (VM cancellation safepoint, SPEC 6.7)
pub const OP_FOR_RANGE_PREPARE: u8 = 78; // a=base reg (4-reg block) b=arg_base c=arg_count (1..=3)
pub const OP_FOR_RANGE_NEXT: u8 = 79;    // a=base reg b=for_meta_idx
pub const OP_ADD_CONST: u8 = 80;        // a=dest b=left c=const_idx
pub const OP_SUB_CONST: u8 = 81;
pub const OP_MUL_CONST: u8 = 82;
pub const OP_DIV_CONST: u8 = 83;
pub const OP_REM_CONST: u8 = 84;
pub const OP_POW_CONST: u8 = 85;
pub const OP_BITAND_CONST: u8 = 86;
pub const OP_BITOR_CONST: u8 = 87;
pub const OP_BITXOR_CONST: u8 = 88;
pub const OP_SHL_CONST: u8 = 89;
pub const OP_SHR_CONST: u8 = 90;
pub const OP_EQ_CONST: u8 = 91;
pub const OP_NOT_EQ_CONST: u8 = 92;
pub const OP_LT_CONST: u8 = 93;
pub const OP_LT_EQ_CONST: u8 = 94;
pub const OP_GT_CONST: u8 = 95;
pub const OP_GT_EQ_CONST: u8 = 96;
pub const OP_IN_CONST: u8 = 97;
pub const OP_JUMP_IF_CMP: u8 = 98;      // a=cmp_branch_idx (fused compare + branch)
pub const OP_CALL_STATIC: u8 = 99;     // a=dest b=call_meta_idx (statically resolved builtin/import callee)
pub const OP_TEST_PATTERN_JUMP: u8 = 100; // a=pattern_idx b=value_reg c=pattern_branch_idx (branch on mismatch)
pub const OP_DEFAULT_CONST: u8 = 101;   // a=param_idx b=const_idx (bind constant default only if omitted)
pub const OP_COMPOUND_GLOBAL: u8 = 102; // a=compound_global_meta_idx (fused global self-arithmetic in one dispatch, #155)
pub const OP_GET_INDEX_CONST: u8 = 103; // a=dest b=obj c=const_idx
pub const OP_GET_ATTR_PATH: u8 = 104;   // a=dest b=obj c=attr_path_meta_idx
pub const OP_RETURN_CONST: u8 = 105;    // a=const_idx (return a constant literal value)
pub const OP_BIND_LOCALS: u8 = 106;     // a=bind_locals_meta_idx (assign evaluated destructure leaves to local slots)
pub const OP_GET_INDEX_COMPUTED: u8 = 107; // a=dest b=obj c=index_computed_meta_idx
pub const OP_BINARY_SRC: u8 = 108;      // a=dest b=binary_src_meta_idx (generic operand-source binary op)
pub const OP_INDEX_BINARY_CONST: u8 = 109; // a=dest b=index_binary_const_meta_idx (fused lhs op obj[const])
pub const OP_JUMP_IF_RANGE_CHAIN: u8 = 110; // a=range_branch_meta_idx (fused x<0 or x>=n OR chains)
pub const OP_GET_INDEX2: u8 = 111;     // a=dest b=index2_meta_idx (fused obj[i][j])
pub const OP_JUMP_IF_INDEX2: u8 = 112; // a=index2_branch_meta_idx (truthiness branch on obj[i][j])
pub const OP_JUMP_IF_CMP_INDEX2: u8 = 113; // a=index2_cmp_meta_idx (comparison branch on obj[i][j] op const)
pub const OP_INDEX_PAIR_RANGE: u8 = 114; // a=index_pair_range_meta_idx (two fused index-adds + range branch)
pub const OP_JUMP_IF_LENGTH_GT_ZERO: u8 = 115; // a=length_branch_meta_idx (fused length(arg) > 0 branch)

/// Display name for an opcode byte (including the `WIDE` escape prefix).
pub fn opcode_name(op: u8) -> &'static str {
    match op {
        OP_WIDE => "WIDE",
        OP_LOAD_CONST => "LOAD_CONST",
        OP_LOAD_NONE => "LOAD_NONE",
        OP_LOAD_TRUE => "LOAD_TRUE",
        OP_LOAD_FALSE => "LOAD_FALSE",
        OP_LOAD_LOCAL => "LOAD_LOCAL",
        OP_STORE_LOCAL => "STORE_LOCAL",
        OP_LOAD_CAPTURE => "LOAD_CAPTURE",
        OP_LOAD_GLOBAL => "LOAD_GLOBAL",
        OP_STORE_GLOBAL => "STORE_GLOBAL",
        OP_LOAD_IMPORT => "LOAD_IMPORT",
        OP_LOAD_NAME => "LOAD_NAME",
        OP_LOAD_UNDEFINED => "LOAD_UNDEFINED",
        OP_CLEAR_TEMPS => "CLEAR_TEMPS",
        OP_UNARY_NEG => "UNARY_NEG",
        OP_UNARY_NOT => "UNARY_NOT",
        OP_UNARY_BITNOT => "UNARY_BITNOT",
        OP_ADD => "ADD",
        OP_SUB => "SUB",
        OP_MUL => "MUL",
        OP_DIV => "DIV",
        OP_REM => "REM",
        OP_POW => "POW",
        OP_BITAND => "BITAND",
        OP_BITOR => "BITOR",
        OP_BITXOR => "BITXOR",
        OP_SHL => "SHL",
        OP_SHR => "SHR",
        OP_EQ => "EQ",
        OP_NOT_EQ => "NOT_EQ",
        OP_LT => "LT",
        OP_LT_EQ => "LT_EQ",
        OP_GT => "GT",
        OP_GT_EQ => "GT_EQ",
        OP_IN => "IN",
        OP_JUMP => "JUMP",
        OP_JUMP_IF_FALSE => "JUMP_IF_FALSE",
        OP_JUMP_IF_BOUND => "JUMP_IF_BOUND",
        OP_MAKE_LIST => "MAKE_LIST",
        OP_MAKE_MAP => "MAKE_MAP",
        OP_VALIDATE_MAP_KEY => "VALIDATE_MAP_KEY",
        OP_MAKE_CLOSURE => "MAKE_CLOSURE",
        OP_GET_ATTR => "GET_ATTR",
        OP_GET_INDEX => "GET_INDEX",
        OP_SLICE => "SLICE",
        OP_FORMAT => "FORMAT",
        OP_CALL => "CALL",
        OP_METHOD_CALL => "METHOD_CALL",
        OP_ASSIGN_PLACE => "ASSIGN_PLACE",
        OP_BIND_PATTERN => "BIND_PATTERN",
        OP_CONSTRUCT => "CONSTRUCT",
        OP_RESOLVE_VARIANT_HEAD => "RESOLVE_VARIANT_HEAD",
        OP_TEST_PATTERN => "TEST_PATTERN",
        OP_NO_MATCH => "NO_MATCH",
        OP_SET_TRY_NORMAL => "SET_TRY_NORMAL",
        OP_SET_TRY_RETURN => "SET_TRY_RETURN",
        OP_SET_TRY_JUMP => "SET_TRY_JUMP",
        OP_DISPATCH_FINALLY => "DISPATCH_FINALLY",
        OP_CLEAR_CAUGHT => "CLEAR_CAUGHT",
        OP_BIND_CAUGHT_LOCAL => "BIND_CAUGHT_LOCAL",
        OP_BIND_CAUGHT_GLOBAL => "BIND_CAUGHT_GLOBAL",
        OP_THROW => "THROW",
        OP_RETURN => "RETURN",
        OP_RETURN_NONE => "RETURN_NONE",
        OP_FLOW_BREAK => "FLOW_BREAK",
        OP_FLOW_CONTINUE => "FLOW_CONTINUE",
        OP_FLOW_RETURN => "FLOW_RETURN",
        OP_RAISE => "RAISE",
        OP_FOR_PREPARE => "FOR_PREPARE",
        OP_FOR_NEXT => "FOR_NEXT",
        OP_TRUTHY => "TRUTHY",
        OP_BIND_CAUGHT_IMPORTED => "BIND_CAUGHT_IMPORTED",
        OP_CONSTRUCT_PREPARE => "CONSTRUCT_PREPARE",
        OP_CONSTRUCT_CHECK => "CONSTRUCT_CHECK",
        OP_JUMP_IF_FALSE_ABS => "JUMP_IF_FALSE_ABS",
        OP_JUMP_IF_BOUND_ABS => "JUMP_IF_BOUND_ABS",
        OP_AWAIT => "AWAIT",
        OP_LOOP_JUMP => "LOOP_JUMP",
        OP_FOR_RANGE_PREPARE => "FOR_RANGE_PREPARE",
        OP_FOR_RANGE_NEXT => "FOR_RANGE_NEXT",
        OP_ADD_CONST => "ADD_CONST",
        OP_SUB_CONST => "SUB_CONST",
        OP_MUL_CONST => "MUL_CONST",
        OP_DIV_CONST => "DIV_CONST",
        OP_REM_CONST => "REM_CONST",
        OP_POW_CONST => "POW_CONST",
        OP_BITAND_CONST => "BITAND_CONST",
        OP_BITOR_CONST => "BITOR_CONST",
        OP_BITXOR_CONST => "BITXOR_CONST",
        OP_SHL_CONST => "SHL_CONST",
        OP_SHR_CONST => "SHR_CONST",
        OP_EQ_CONST => "EQ_CONST",
        OP_NOT_EQ_CONST => "NOT_EQ_CONST",
        OP_LT_CONST => "LT_CONST",
        OP_LT_EQ_CONST => "LT_EQ_CONST",
        OP_GT_CONST => "GT_CONST",
        OP_GT_EQ_CONST => "GT_EQ_CONST",
        OP_IN_CONST => "IN_CONST",
        OP_JUMP_IF_CMP => "JUMP_IF_CMP",
        OP_CALL_STATIC => "CALL_STATIC",
        OP_TEST_PATTERN_JUMP => "TEST_PATTERN_JUMP",
        OP_DEFAULT_CONST => "DEFAULT_CONST",
        OP_COMPOUND_GLOBAL => "COMPOUND_GLOBAL",
        OP_GET_INDEX_CONST => "GET_INDEX_CONST",
        OP_GET_ATTR_PATH => "GET_ATTR_PATH",
        OP_RETURN_CONST => "RETURN_CONST",
        OP_BIND_LOCALS => "BIND_LOCALS",
        OP_GET_INDEX_COMPUTED => "GET_INDEX_COMPUTED",
        OP_BINARY_SRC => "BINARY_SRC",
        OP_INDEX_BINARY_CONST => "INDEX_BINARY_CONST",
        OP_JUMP_IF_RANGE_CHAIN => "JUMP_IF_RANGE_CHAIN",
        OP_GET_INDEX2 => "GET_INDEX2",
        OP_JUMP_IF_INDEX2 => "JUMP_IF_INDEX2",
        OP_JUMP_IF_CMP_INDEX2 => "JUMP_IF_CMP_INDEX2",
        OP_INDEX_PAIR_RANGE => "INDEX_PAIR_RANGE",
        OP_JUMP_IF_LENGTH_GT_ZERO => "JUMP_IF_LENGTH_GT_ZERO",
        _ => "UNKNOWN",
    }
}

// ---- operands / metadata --------------------------------------------------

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
pub enum CmpRhs {
    Reg(u16),
    Const(u32),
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

#[derive(Debug, Clone, Copy)]
pub enum CmpLhs {
    Reg(u16),
    /// Inline computed left operand: evaluate `reg op const` before the
    /// outer comparison (e.g. `i % 2 == 0`) without a temp/destination.
    BinaryConst { op: BinaryOp, reg: u16, k: u32, line: u32 },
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
    pub lhs: CmpLhs,
    pub rhs: CmpRhs,
    /// True: branch when the comparison is truthy (jump-if-true).
    /// False: branch when it is falsy (jump-if-false).
    pub jump_if_true: bool,
    pub target_ip: u32,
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

/// Fused `lhs op obj[const]` (#177 follow-up): evaluates the constant
/// index first (same error line as GET_INDEX_CONST) then applies the
/// binary op to lhs and the indexed value, without a temp register or
/// trailing CLEAR_TEMPS.
#[derive(Debug, Clone)]
pub struct IndexBinaryConstMeta {
    pub op: BinaryOp,
    pub lhs: u16,
    pub obj: u16,
    pub k: u32,
    pub inner_line: u32,
}

/// One `reg < 0 or reg >= bound` range test (two local slots plus
/// the original comparison lines for exact fallback errors).
#[derive(Debug, Clone, Copy)]
pub struct RangeCheck {
    pub reg: u16,
    pub bound: u16,
    pub low_line: u32,
    pub high_line: u32,
}

#[derive(Debug, Clone)]
pub struct RangeBranchMeta {
    pub checks: Vec<RangeCheck>,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Index2Meta {
    pub obj: u16,
    pub outer: u16,
    pub inner: u16,
    pub inner_line: u32,
}

#[derive(Debug, Clone)]
pub struct Index2BranchMeta {
    pub index: Index2Meta,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

#[derive(Debug, Clone)]
pub struct Index2CmpMeta {
    pub index: Index2Meta,
    pub op: BinaryOp,
    pub rhs_const: u32,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

#[derive(Debug, Clone)]
pub struct IndexPairRangeMeta {
    pub first_dest: u16,
    pub second_dest: u16,
    pub first: IndexBinaryConstMeta,
    pub second: IndexBinaryConstMeta,
    pub checks: Vec<RangeCheck>,
    pub jump_if_true: bool,
    pub target_ip: u32,
}

#[derive(Debug, Clone)]
pub struct LengthBranchMeta {
    pub arg: ArgSource,
    pub call_line: u32,
    pub jump_if_true: bool,
    pub target_ip: u32,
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

/// An immutable function (or module-top-level) code object.
#[derive(Debug, Clone)]
pub struct Proto {
    /// Interned once per proto at compile/program-share time so
    /// every closure created from this proto clones an Rc bump
    /// instead of a fresh String (#99). The Send mirror
    /// SharedProto keeps a plain String.
    pub name: Option<Rc<str>>,
    pub is_function: bool,
    /// Async callable (SPEC 6.7): calling it returns an unstarted task
    /// instead of entering the frame. Root/module protos are false;
    /// top-level code still may `await` inside the root task.
    pub is_async: bool,
    pub flow_line_zero: bool,
    #[allow(dead_code)]
    pub has_repl_result: bool,
    pub code: Vec<u32>,
    /// Compressed instruction-to-line map: (first instruction word, source line).
    #[allow(dead_code)]
    pub line_runs: Vec<(u32, u32)>,
    /// Direct word-to-line lookup table for the dispatch loop.
    pub lines: Vec<u32>,
    pub constants: Vec<Value>,
    pub names: Vec<String>,
    pub local_names: Vec<String>,
    pub capture_names: Vec<String>,
    pub capture_sources: Vec<CaptureSource>,
    pub params: Vec<ParamMeta>,
    pub self_slot: Option<u16>,
    /// Precomputed call metadata (#142), derived from `params` at
    /// compile/share time so the call path never rescans `params`
    /// to decide bound-parameter bookkeeping. `required_until` is
    /// one past the last required parameter: with no keywords, a
    /// positional count at least this large proves nothing required
    /// is missing.
    pub has_defaults: bool,
    pub required_count: u16,
    pub required_until: u16,
    /// True only when the default prologue can consult
    /// `Frame::bound_params` (`OP_JUMP_IF_BOUND` / `OP_DEFAULT_CONST`
    /// are emitted only for parameters with defaults); otherwise
    /// call setup may skip bound-parameter storage entirely when
    /// no keywords need duplicate tracking.
    pub needs_bound_params: bool,
    /// True when compilation proved this proto's own body (or a
    /// nested closure capturing it) reads the self slot; the call
    /// path skips materializing the self value otherwise (#142).
    pub reads_self: bool,
    pub local_count: u16,
    pub max_registers: u16,
    pub try_count: u16,
    pub exception_table: Vec<ExceptionHandler>,
    pub cmp_branches: Vec<CmpBranchMeta>,
    pub range_branches: Vec<RangeBranchMeta>,
    pub index2s: Vec<Index2Meta>,
    pub index2_branches: Vec<Index2BranchMeta>,
    pub index2_cmps: Vec<Index2CmpMeta>,
    pub index_pair_ranges: Vec<IndexPairRangeMeta>,
    pub length_branches: Vec<LengthBranchMeta>,
    pub pattern_branches: Vec<PatternBranchMeta>,
    pub compound_globals: Vec<CompoundGlobalMeta>,
    pub bind_locals: Vec<BindLocalsMeta>,
    pub calls: Vec<CallMeta>,
    pub methods: Vec<MethodMeta>,
    pub assigns: Vec<AssignMeta>,
    pub constructs: Vec<ConstructMeta>,
    /// Prepared variant names interned at compile time (#100): each
    /// execution clones the Rc (a refcount bump, no allocation) or
    /// borrows the name, never a String clone.
    pub prepares: Vec<Rc<str>>,
    pub slices: Vec<SliceMeta>,
    pub formats: Vec<FormatMeta>,
    pub attr_paths: Vec<AttrPathMeta>,
    pub index_computed: Vec<IndexComputedMeta>,
    pub index_binary_const: Vec<IndexBinaryConstMeta>,
    pub binary_srcs: Vec<BinarySrcMeta>,
    pub raises: Vec<RaiseMeta>,
    pub patterns: Vec<PatternDesc>,
    pub variant_heads: Vec<VariantHeadMeta>,
    pub for_metas: Vec<ForMeta>,
    pub finally_metas: Vec<FinallyMeta>,
    #[allow(dead_code)]
    pub children: Vec<usize>,
}

impl Proto {
    /// Source line for the instruction word at `ip` (compressed run map).
    #[inline]
    pub fn line_for(&self, ip: usize) -> usize {
        self.lines.get(ip).copied().unwrap_or(0) as usize
    }

    /// `(has_defaults, required_count, required_until)` for a
    /// parameter list (#142): computed once when a proto is built
    /// (compiler finish / share rebuild) and read on every call.
    pub fn call_metadata(params: &[ParamMeta]) -> (bool, u16, u16) {
        let has_defaults = params.iter().any(|p| p.has_default);
        let required_count = params.iter().filter(|p| !p.has_default).count();
        let required_until = params.iter().rposition(|p| !p.has_default).map(|i| i + 1).unwrap_or(0);
        (
            has_defaults,
            required_count.min(u16::MAX as usize) as u16,
            required_until.min(u16::MAX as usize) as u16,
        )
    }
}

/// Send representation of a proto constant (SPEC 10.7 program sharing):
/// compiled constants are only simple literals, builtin references, and
/// record/enum type declarations, so a child isolate can rebuild its
/// own local Rc-based Value constants from this plain data on its
/// thread, preserving proto ids and per-constant type identity.
#[derive(Debug, Clone)]
pub enum SharedConstant {
    None,
    Bool(bool),
    Number(Number),
    Str(String),
    Bytes(Vec<u8>),
    BuiltinRef(&'static str),
    Builtin(String),
    RecordType { name: String, fields: Vec<String> },
    EnumType { name: String, variants: Vec<EnumVariantVal> },
}

impl SharedConstant {
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::None => SharedConstant::None,
            Value::Bool(b) => SharedConstant::Bool(*b),
            Value::Number(n) => SharedConstant::Number(*n),
            Value::Str(s) => SharedConstant::Str((**s).to_owned()),
            Value::Bytes(b) => SharedConstant::Bytes((**b).clone()),
            Value::BuiltinRef(s) => SharedConstant::BuiltinRef(s),
            Value::Builtin(s) => SharedConstant::Builtin(s.clone()),
            Value::RecordType(t) => SharedConstant::RecordType { name: t.name().to_string(), fields: t.fields().to_vec() },
            Value::EnumType(t) => SharedConstant::EnumType {
                name: t.name().to_string(),
                variants: t.variants().iter().map(|v| EnumVariantVal::new(v.name(), v.fields().to_vec())).collect(),
            },
            _ => SharedConstant::None,
        }
    }
    pub fn to_value(&self) -> Value {
        match self {
            SharedConstant::None => Value::None,
            SharedConstant::Bool(b) => Value::Bool(*b),
            SharedConstant::Number(n) => Value::Number(*n),
            SharedConstant::Str(s) => Value::str(s),
            SharedConstant::Bytes(b) => Value::Bytes(Rc::new(b.clone())),
            SharedConstant::BuiltinRef(s) => Value::BuiltinRef(s),
            SharedConstant::Builtin(s) => Value::Builtin(s.clone()),
            SharedConstant::RecordType { name, fields } => {
                Value::RecordType(Rc::new(RecordTypeVal::new(name.clone(), fields.clone())))
            }
            SharedConstant::EnumType { name, variants } => {
                Value::EnumType(Rc::new(EnumTypeVal::new(
                    name.clone(),
                    variants.iter().map(|v| EnumVariantVal::new(v.name(), v.fields().to_vec())).collect(),
                )))
            }
        }
    }
}

/// Send mirror of PatternDesc for cross-thread program sharing.
#[derive(Debug, Clone)]
pub enum SharedPatternDesc {
    Wildcard,
    Binding { target: BindingTarget },
    Literal(SharedConstant),
    Invalid,
    List(Vec<SharedPatternDesc>),
    Variant { head_reg: u16, variant: String, fields: Vec<(String, SharedPatternDesc)> },
}

impl SharedPatternDesc {
    fn from_pattern(pattern: &PatternDesc) -> Self {
        match pattern {
            PatternDesc::Wildcard => SharedPatternDesc::Wildcard,
            PatternDesc::Binding { target } => SharedPatternDesc::Binding { target: target.clone() },
            PatternDesc::Literal(v) => SharedPatternDesc::Literal(SharedConstant::from_value(v)),
            PatternDesc::Invalid => SharedPatternDesc::Invalid,
            PatternDesc::List(items) => SharedPatternDesc::List(items.iter().map(Self::from_pattern).collect()),
            PatternDesc::Variant { head_reg, variant, fields } => SharedPatternDesc::Variant {
                head_reg: *head_reg,
                variant: variant.clone(),
                fields: fields.iter().map(|(n, p)| (n.clone(), Self::from_pattern(p))).collect(),
            },
        }
    }
    fn to_pattern(self) -> PatternDesc {
        match self {
            SharedPatternDesc::Wildcard => PatternDesc::Wildcard,
            SharedPatternDesc::Binding { target } => PatternDesc::Binding { target },
            SharedPatternDesc::Literal(c) => PatternDesc::Literal(c.to_value()),
            SharedPatternDesc::Invalid => PatternDesc::Invalid,
            SharedPatternDesc::List(items) => PatternDesc::List(items.into_iter().map(Self::to_pattern).collect()),
            SharedPatternDesc::Variant { head_reg, variant, fields } => PatternDesc::Variant {
                head_reg,
                variant,
                fields: fields.into_iter().map(|(n, p)| (n, p.to_pattern())).collect(),
            },
        }
    }
}

/// A Proto in thread-shareable plain-data form (SPEC 10.7): every
/// field cloned, with Rc-based constants/patterns converted through
/// SharedConstant/SharedPatternDesc. Sending a program snapshot to
/// a child isolate thread and rebuilding local protos there preserves
/// proto ids/code identity while sharing no Rc heap state.
#[derive(Debug, Clone)]
pub struct SharedProto {
    pub name: Option<String>,
    pub is_function: bool,
    pub is_async: bool,
    pub flow_line_zero: bool,
    pub has_repl_result: bool,
    pub code: Vec<u32>,
    pub line_runs: Vec<(u32, u32)>,
    pub lines: Vec<u32>,
    pub constants: Vec<SharedConstant>,
    pub names: Vec<String>,
    pub local_names: Vec<String>,
    pub capture_names: Vec<String>,
    pub capture_sources: Vec<CaptureSource>,
    pub params: Vec<ParamMeta>,
    pub self_slot: Option<u16>,
    /// Call-path metadata input (#142): the remaining precomputed
    /// call metadata is rederived from `params` in `into_proto`.
    pub reads_self: bool,
    pub local_count: u16,
    pub max_registers: u16,
    pub try_count: u16,
    pub exception_table: Vec<ExceptionHandler>,
    pub cmp_branches: Vec<CmpBranchMeta>,
    pub range_branches: Vec<RangeBranchMeta>,
    pub index2s: Vec<Index2Meta>,
    pub index2_branches: Vec<Index2BranchMeta>,
    pub index2_cmps: Vec<Index2CmpMeta>,
    pub index_pair_ranges: Vec<IndexPairRangeMeta>,
    pub length_branches: Vec<LengthBranchMeta>,
    pub pattern_branches: Vec<PatternBranchMeta>,
    pub compound_globals: Vec<CompoundGlobalMeta>,
    pub bind_locals: Vec<BindLocalsMeta>,
    pub calls: Vec<CallMeta>,
    pub methods: Vec<MethodMeta>,
    pub assigns: Vec<AssignMeta>,
    pub constructs: Vec<ConstructMeta>,
    pub prepares: Vec<String>,
    pub slices: Vec<SliceMeta>,
    pub formats: Vec<FormatMeta>,
    pub attr_paths: Vec<AttrPathMeta>,
    pub index_computed: Vec<IndexComputedMeta>,
    pub index_binary_const: Vec<IndexBinaryConstMeta>,
    pub binary_srcs: Vec<BinarySrcMeta>,
    pub raises: Vec<RaiseMeta>,
    pub patterns: Vec<SharedPatternDesc>,
    pub variant_heads: Vec<VariantHeadMeta>,
    pub for_metas: Vec<ForMeta>,
    pub finally_metas: Vec<FinallyMeta>,
    pub children: Vec<usize>,
}

impl Proto {
    pub fn to_shared(&self) -> SharedProto {
        SharedProto {
            name: self.name.as_ref().map(|name| (**name).to_string()),
            is_function: self.is_function,
            is_async: self.is_async,
            flow_line_zero: self.flow_line_zero,
            has_repl_result: self.has_repl_result,
            code: self.code.clone(),
            line_runs: self.line_runs.clone(),
            lines: self.lines.clone(),
            constants: self.constants.iter().map(SharedConstant::from_value).collect(),
            names: self.names.clone(),
            local_names: self.local_names.clone(),
            capture_names: self.capture_names.clone(),
            capture_sources: self.capture_sources.clone(),
            params: self.params.clone(),
            self_slot: self.self_slot,
            reads_self: self.reads_self,
            local_count: self.local_count,
            max_registers: self.max_registers,
            try_count: self.try_count,
            exception_table: self.exception_table.clone(),
            cmp_branches: self.cmp_branches.clone(),
            range_branches: self.range_branches.clone(),
            index2s: self.index2s.clone(),
            index2_branches: self.index2_branches.clone(),
            index2_cmps: self.index2_cmps.clone(),
            index_pair_ranges: self.index_pair_ranges.clone(),
            length_branches: self.length_branches.clone(),
            pattern_branches: self.pattern_branches.clone(),
            compound_globals: self.compound_globals.clone(),
            bind_locals: self.bind_locals.clone(),
            calls: self.calls.clone(),
            methods: self.methods.clone(),
            assigns: self.assigns.clone(),
            constructs: self.constructs.clone(),
            prepares: self.prepares.iter().map(|p| (**p).to_string()).collect(),
            slices: self.slices.clone(),
            formats: self.formats.clone(),
            attr_paths: self.attr_paths.clone(),
            index_computed: self.index_computed.clone(),
            index_binary_const: self.index_binary_const.clone(),
            binary_srcs: self.binary_srcs.clone(),
            raises: self.raises.clone(),
            patterns: self.patterns.iter().map(SharedPatternDesc::from_pattern).collect(),
            variant_heads: self.variant_heads.clone(),
            for_metas: self.for_metas.clone(),
            finally_metas: self.finally_metas.clone(),
            children: self.children.clone(),
        }
    }
}

impl SharedProto {
    pub fn into_proto(self) -> Proto {
        let (has_defaults, required_count, required_until) = Proto::call_metadata(&self.params);
        Proto {
            name: self.name.map(|name| Rc::from(name.as_str())),
            is_function: self.is_function,
            is_async: self.is_async,
            flow_line_zero: self.flow_line_zero,
            has_repl_result: self.has_repl_result,
            code: self.code,
            line_runs: self.line_runs,
            lines: self.lines,
            constants: self.constants.iter().map(|c| c.to_value()).collect(),
            names: self.names,
            local_names: self.local_names,
            capture_names: self.capture_names,
            capture_sources: self.capture_sources,
            params: self.params,
            self_slot: self.self_slot,
            has_defaults: has_defaults,
            required_count: required_count,
            required_until: required_until,
            needs_bound_params: has_defaults,
            reads_self: self.reads_self,
            local_count: self.local_count,
            max_registers: self.max_registers,
            try_count: self.try_count,
            exception_table: self.exception_table,
            cmp_branches: self.cmp_branches,
            range_branches: self.range_branches,
            index2s: self.index2s,
            index2_branches: self.index2_branches,
            index2_cmps: self.index2_cmps,
            index_pair_ranges: self.index_pair_ranges,
            length_branches: self.length_branches,
            pattern_branches: self.pattern_branches,
            compound_globals: self.compound_globals,
            bind_locals: self.bind_locals,
            calls: self.calls,
            methods: self.methods,
            assigns: self.assigns,
            constructs: self.constructs,
            prepares: self.prepares.iter().map(|p| Rc::from(p.as_str())).collect(),
            slices: self.slices,
            formats: self.formats,
            attr_paths: self.attr_paths,
            index_computed: self.index_computed,
            index_binary_const: self.index_binary_const,
            binary_srcs: self.binary_srcs,
            raises: self.raises,
            patterns: self.patterns.into_iter().map(SharedPatternDesc::to_pattern).collect(),
            variant_heads: self.variant_heads,
            for_metas: self.for_metas,
            finally_metas: self.finally_metas,
            children: self.children,
        }
    }
}

/// Encode a compact three-operand word (caller handles widening).
pub fn compact_word(op: u8, a: u32, b: u32, c: u32) -> u32 {
    (op as u32) | ((a & 0xFF) << 8) | ((b & 0xFF) << 16) | ((c & 0xFF) << 24)
}

pub fn wide_prefix(slot: u32) -> u32 {
    (OP_WIDE as u32) | ((slot & 0xFF) << 8)
}

pub fn jump_word(op: u8, delta: i32) -> u32 {
    (op as u32) | (((delta as u32) & 0x00FF_FFFF) << 8)
}

pub fn reg_jump_word(op: u8, reg: u32, delta: i32) -> u32 {
    (op as u32) | ((reg & 0xFF) << 8) | ((((delta as u32) & 0xFFFF)) << 16)
}
