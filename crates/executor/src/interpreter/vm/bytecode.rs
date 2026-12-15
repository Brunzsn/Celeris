//! Immutable bytecode objects and instruction encoding (SPEC §13.4).
//!
//! Every instruction is a fixed-width 32-bit word: an 8-bit opcode plus
//! compact operands. Operands wider than eight bits use a `WIDE` escape
//! prefix followed by one raw 32-bit value word per widened operand. Jump
//! instructions carry a signed offset in their single word.

use levitas_syntax::ast::BinaryOp;
use levitas_core::Value;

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
pub const OP_CLEAR_TEMPS: u8 = 13;     // a=base (statement boundary + safepoint)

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
pub struct VariantHeadMeta {
    pub variant: String,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CallMeta {
    pub arg_base: u16,
    pub arg_count: u16,
    pub keywords: Vec<(u16, String)>,
}

#[derive(Debug, Clone)]
pub enum MethodReceiver {
    Value(u16),
    Place(PlaceDesc),
}

#[derive(Debug, Clone)]
pub struct MethodMeta {
    pub method: String,
    pub arg_base: u16,
    pub arg_count: u16,
    pub keywords: Vec<(u16, String)>,
    pub receiver: MethodReceiver,
}

#[derive(Debug, Clone)]
pub struct AssignMeta {
    pub rhs_reg: u16,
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

#[derive(Debug, Clone)]
pub struct SliceMeta {
    pub start: Option<u16>,
    pub stop: Option<u16>,
    pub step: Option<u16>,
}

#[derive(Debug, Clone)]
pub enum FormatPartMeta {
    Text(String),
    Reg(u16),
}

#[derive(Debug, Clone)]
pub struct FormatMeta {
    pub parts: Vec<FormatPartMeta>,
}

#[derive(Debug, Clone)]
pub struct RaiseMeta {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ForMeta {
    pub done_ip: u32,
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
    pub name: Option<String>,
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
    pub local_count: u16,
    pub max_registers: u16,
    pub try_count: u16,
    pub exception_table: Vec<ExceptionHandler>,
    pub calls: Vec<CallMeta>,
    pub methods: Vec<MethodMeta>,
    pub assigns: Vec<AssignMeta>,
    pub constructs: Vec<ConstructMeta>,
    pub prepares: Vec<String>,
    pub slices: Vec<SliceMeta>,
    pub formats: Vec<FormatMeta>,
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
