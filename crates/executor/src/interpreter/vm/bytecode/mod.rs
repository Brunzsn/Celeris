//! Immutable bytecode objects and instruction encoding (SPEC §13.4).
//!
//! Every instruction is a fixed-width 32-bit word: an 8-bit opcode plus
//! compact operands. Operands wider than eight bits use a `WIDE` escape
//! prefix followed by one raw 32-bit value word per widened operand. Jump
//! instructions carry a signed offset in their single word.

mod meta;
mod proto;

pub use meta::*;
pub use proto::*;
pub use levitas_core::ops::{MethodFlags, MethodId};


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
pub const OP_GET_INDEX_PATH: u8 = 109; // a=dest b=index_path_meta_idx (generalized chained index read)
pub const OP_JUMP_IF_VALUE: u8 = 110;  // a=value_branch_meta_idx (truthiness branch on a metadata value source)
pub const OP_JUMP_IF_CMP_CHAIN: u8 = 111; // a=cmp_chain_meta_idx (short-circuit chain of pure comparisons)
pub const OP_BINARY_PAIR_BRANCH: u8 = 112; // a=pair_branch_meta_idx (two fused binary-source updates + chain branch)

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
        OP_GET_INDEX_PATH => "GET_INDEX_PATH",
        OP_JUMP_IF_VALUE => "JUMP_IF_VALUE",
        OP_JUMP_IF_CMP_CHAIN => "JUMP_IF_CMP_CHAIN",
        OP_BINARY_PAIR_BRANCH => "BINARY_PAIR_BRANCH",
        _ => "UNKNOWN",
    }
}

// ---- operands / metadata --------------------------------------------------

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

