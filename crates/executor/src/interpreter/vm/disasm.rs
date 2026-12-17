//! Temporary diagnostic bytecode disassembler.
//!
//! Not used by the VM at runtime. It decodes the same instruction stream as
//! `runtime.rs` (sharing `decode_instruction`) and renders symbolic operands,
//! side-table metadata, source lines, and static statistics so generated
//! bytecode can be inspected for optimization opportunities.

use super::bytecode::*;
use super::compiler::{compile_program, ModuleContext, RootOptions};
use super::runtime::{decode_instruction, sign_extend16, sign_extend24};
use levitas_analysis::bindings::collect_bindings;
use levitas_core::error::IResult;
use levitas_core::value::Value;
use levitas_syntax::ast::{Stmt, StmtKind};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

/// Compile a statement list with the same module-global slot layout the
/// interpreter's `vm_compile_unit` uses, so disassembly matches what
/// `lv run` actually executes. Returns the protos and global names by slot.
pub fn compile_for_disassembly(stmts: &[Stmt]) -> IResult<(Vec<Rc<Proto>>, Vec<String>)> {
    let mut imports: HashSet<String> = HashSet::new();
    collect_import_bindings(stmts, &mut imports);
    let bindings = collect_bindings(stmts);
    let mut names: Vec<String> = bindings
        .into_iter()
        .filter(|n| !imports.contains(n))
        .collect();
    names.sort();
    let globals: HashMap<String, u16> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u16))
        .collect();
    let ctx = ModuleContext {
        globals,
        imports,
        dynamic: false,
    };
    let protos = compile_program(stmts, &ctx, RootOptions::default(), 0)?;
    Ok((protos, names))
}

fn collect_import_bindings(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Import { module, alias } => {
                let binding = alias
                    .clone()
                    .unwrap_or_else(|| module.last().cloned().unwrap_or_default());
                out.insert(binding);
            }
            StmtKind::FromImport { items, .. } => {
                for (name, alias) in items {
                    out.insert(alias.clone().unwrap_or_else(|| name.clone()));
                }
            }
            _ => {}
        }
    }
}

/// One decoded instruction, including any preceding `WIDE` prefixes and the
/// extra absolute-target word consumed by `*_ABS` conditional jumps.
struct Decoded {
    start_ip: usize,
    op_word_ip: usize,
    op: u8,
    a: u32,
    b: u32,
    c: u32,
    /// Widened operand slots and their raw values, in prefix order.
    wides: Vec<(usize, u32)>,
    /// Absolute target word for `OP_JUMP_IF_*_ABS`.
    abs_target: Option<u32>,
}

fn decode_proto(proto: &Proto) -> Vec<Decoded> {
    let code = &proto.code;
    let mut out = Vec::new();
    let mut ip = 0usize;
    while ip < code.len() {
        let start = ip;
        let Ok((op, a, b, c, next_ip, _word)) = decode_instruction(code, start) else {
            out.push(Decoded {
                start_ip: start,
                op_word_ip: start,
                op: code[start] as u8,
                a: 0,
                b: 0,
                c: 0,
                wides: Vec::new(),
                abs_target: None,
            });
            ip = start + 1;
            continue;
        };
        let op_word_ip = next_ip - 1;
        let mut wides = Vec::new();
        let mut p = start;
        while p < op_word_ip {
            let word = code[p];
            if (word & 0xFF) as u8 == OP_WIDE && p + 1 < op_word_ip {
                let slot = ((word >> 8) & 0xFF) as usize;
                wides.push((slot, code[p + 1]));
                p += 2;
            } else {
                p += 1;
            }
        }
        let mut abs_target = None;
        let mut cursor = next_ip;
        if matches!(op, OP_JUMP_IF_FALSE_ABS | OP_JUMP_IF_BOUND_ABS)
            && op_word_ip + 1 < code.len()
        {
            abs_target = Some(code[op_word_ip + 1]);
            cursor = op_word_ip + 2;
        }
        if cursor <= start {
            cursor = start + 1;
        }
        out.push(Decoded {
            start_ip: start,
            op_word_ip,
            op,
            a,
            b,
            c,
            wides,
            abs_target,
        });
        ip = cursor;
    }
    out
}

/// Render every proto of a compiled program as a readable disassembly.
pub fn disassemble_protos(protos: &[Rc<Proto>], global_names: &[String]) -> String {
    let decoded: Vec<Vec<Decoded>> = protos.iter().map(|p| decode_proto(p)).collect();
    let mut out = String::new();
    let mut total_words = 0usize;
    let mut total_insns = 0usize;
    let mut total_wide = 0usize;
    let mut totals: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (proto, insns) in protos.iter().zip(decoded.iter()) {
        total_words += proto.code.len();
        total_insns += insns.len();
        for ins in insns {
            total_wide += ins.wides.len();
            *totals.entry(opcode_name(ins.op)).or_insert(0) += 1;
        }
    }
    let _ = writeln!(
        out,
        "== bytecode disassembly: {} proto(s), {} words, {} instruction(s), {} WIDE prefix(es) ==",
        protos.len(),
        total_words,
        total_insns,
        total_wide
    );
    let mut sorted_totals: Vec<(&'static str, usize)> = totals.into_iter().collect();
    sorted_totals.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(y.0)));
    let total_text: Vec<String> = sorted_totals
        .iter()
        .map(|(op, n)| format!("{op}={n}"))
        .collect();
    let _ = writeln!(out, "static opcode totals: {}", total_text.join(", "));
    for (id, (proto, insns)) in protos.iter().zip(decoded.iter()).enumerate() {
        out.push('\n');
        write_proto(&mut out, id, proto, insns, global_names);
    }
    out
}

fn write_proto(
    out: &mut String,
    id: usize,
    proto: &Proto,
    insns: &[Decoded],
    globals: &[String],
) {
    let label = proto.name.as_deref().unwrap_or("<module>");
    let kind = if proto.is_function { "fn" } else { "module" };
    let async_kw = if proto.is_async { " async" } else { "" };
    let wide_total: usize = insns.iter().map(|i| i.wides.len()).sum();
    let _ = writeln!(
        out,
        "proto #{id} {kind}{async_kw} {label}  [words={} insns={} wide={} locals={} max_regs={} consts={} names={} try={} handlers={}]",
        proto.code.len(),
        insns.len(),
        wide_total,
        proto.local_count,
        proto.max_registers,
        proto.constants.len(),
        proto.names.len(),
        proto.try_count,
        proto.exception_table.len()
    );
    if !proto.params.is_empty() {
        let params: Vec<String> = proto
            .params
            .iter()
            .map(|p| {
                if p.has_default {
                    format!("l{}({}=default)", p.slot, p.name)
                } else {
                    format!("l{}({})", p.slot, p.name)
                }
            })
            .collect();
        let _ = writeln!(out, "  params:   {}", params.join(", "));
    }
    if let Some(slot) = proto.self_slot {
        let _ = writeln!(out, "  self:     l{slot}");
    }
    if !proto.local_names.is_empty() {
        let locals: Vec<String> = proto
            .local_names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("l{i}={n}"))
            .collect();
        let _ = writeln!(out, "  locals:   {}", locals.join(", "));
    }
    if !proto.capture_names.is_empty() {
        let captures: Vec<String> = proto
            .capture_names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let src = match proto.capture_sources.get(i) {
                    Some(CaptureSource::ParentLocal(slot)) => format!(" <- parent l{slot}"),
                    Some(CaptureSource::ParentCapture(idx)) => format!(" <- parent c{idx}"),
                    None => String::new(),
                };
                format!("c{i}={n}{src}")
            })
            .collect();
        let _ = writeln!(out, "  captures: {}", captures.join(", "));
    }
    if !proto.constants.is_empty() {
        let consts: Vec<String> = proto
            .constants
            .iter()
            .enumerate()
            .map(|(i, v)| format!("k{i}={}", format_value(v)))
            .collect();
        let _ = writeln!(out, "  constants: {}", consts.join(", "));
    }
    if !proto.names.is_empty() {
        let names: Vec<String> = proto
            .names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("n{i}={:?}", truncate(n, 32)))
            .collect();
        let _ = writeln!(out, "  names:    {}", names.join(", "));
    }
    if !proto.children.is_empty() {
        let children: Vec<String> = proto.children.iter().map(|c| format!("#{c}")).collect();
        let _ = writeln!(out, "  children: {}", children.join(", "));
    }
    let _ = writeln!(out, "  code:");
    let _ = writeln!(out, "      ip  line  wide   {:<20} operands", "op");
    for ins in insns {
        let line = proto.line_for(ins.start_ip);
        let wide_col = if ins.wides.is_empty() {
            String::new()
        } else {
            let slots: String = ins
                .wides
                .iter()
                .map(|(slot, _)| match slot {
                    0 => 'a',
                    1 => 'b',
                    2 => 'c',
                    _ => '?',
                })
                .collect();
            format!("W[{slots}]")
        };
        let text = format_insn(proto, globals, ins);
        let _ = writeln!(
            out,
            "  {:>6}  {:>4}  {:<5}  {:<20} {}",
            ins.start_ip,
            line,
            wide_col,
            opcode_name(ins.op),
            text
        );
    }
    if !proto.exception_table.is_empty() {
        let _ = writeln!(out, "  handlers:");
        for (i, h) in proto.exception_table.iter().enumerate() {
            let action = match h.action {
                HandlerAction::Catch => "catch".to_string(),
                HandlerAction::Finally(try_id) => format!("finally(try={try_id})"),
            };
            let _ = writeln!(
                out,
                "    [{i}] words {}..{} -> ip {} ({action}) waterline=r{}",
                h.start, h.end, h.target, h.waterline
            );
        }
    }
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for ins in insns {
        *counts.entry(opcode_name(ins.op)).or_insert(0) += 1;
    }
    let count_text: Vec<String> = counts.iter().map(|(op, n)| format!("{op}={n}")).collect();
    let _ = writeln!(out, "  static opcodes: {}", count_text.join(", "));
}

fn format_insn(proto: &Proto, globals: &[String], ins: &Decoded) -> String {
    let (a, b, c) = (ins.a, ins.b, ins.c);
    let word = proto.code.get(ins.op_word_ip).copied().unwrap_or(0);
    match ins.op {
        OP_WIDE => format!("stray wide prefix a={a}"),
        OP_LOAD_CONST => format!("{}, {}", reg(a), konst(proto, b)),
        OP_LOAD_NONE | OP_LOAD_TRUE | OP_LOAD_FALSE | OP_RETURN_NONE | OP_FLOW_BREAK
        | OP_FLOW_CONTINUE | OP_FLOW_RETURN | OP_CLEAR_CAUGHT => {
            if matches!(ins.op, OP_LOAD_NONE | OP_LOAD_TRUE | OP_LOAD_FALSE) {
                reg(a)
            } else {
                String::new()
            }
        }
        OP_LOAD_LOCAL => format!("{}, {}", reg(a), local(proto, b)),
        OP_STORE_LOCAL => format!("{}, {}", local(proto, a), reg(b)),
        OP_LOAD_CAPTURE => format!("{}, {}", reg(a), capture(proto, b)),
        OP_LOAD_GLOBAL => format!("{}, {}", reg(a), global_ref(globals, b)),
        OP_STORE_GLOBAL => format!("{}, {}", global_ref(globals, a), reg(b)),
        OP_LOAD_IMPORT | OP_LOAD_NAME => format!("{}, {}", reg(a), name_ref(proto, b)),
        OP_LOAD_UNDEFINED | OP_BIND_CAUGHT_IMPORTED => name_ref(proto, a),
        OP_CLEAR_TEMPS => {
            if b == 0 {
                format!("from {}", reg(a))
            } else {
                format!("{}..{}", reg(a), reg(b))
            }
        }
        OP_UNARY_NEG | OP_UNARY_NOT | OP_UNARY_BITNOT | OP_AWAIT | OP_TRUTHY => {
            format!("{}, {}", reg(a), reg(b))
        }
        OP_ADD | OP_SUB | OP_MUL | OP_DIV | OP_REM | OP_POW | OP_BITAND | OP_BITOR
        | OP_BITXOR | OP_SHL | OP_SHR | OP_EQ | OP_NOT_EQ | OP_LT | OP_LT_EQ | OP_GT
        | OP_GT_EQ | OP_IN => format!("{}, {}, {}", reg(a), reg(b), reg(c)),
        OP_ADD_CONST | OP_SUB_CONST | OP_MUL_CONST | OP_DIV_CONST | OP_REM_CONST
        | OP_POW_CONST | OP_BITAND_CONST | OP_BITOR_CONST | OP_BITXOR_CONST
        | OP_SHL_CONST | OP_SHR_CONST | OP_EQ_CONST | OP_NOT_EQ_CONST
        | OP_LT_CONST | OP_LT_EQ_CONST | OP_GT_CONST | OP_GT_EQ_CONST
        | OP_IN_CONST => format!("{}, {}, {}", reg(a), reg(b), konst(proto, c)),
        OP_JUMP | OP_LOOP_JUMP => {
            let delta = sign_extend24(word >> 8);
            let target = ins.op_word_ip as i64 + delta as i64;
            format!("-> ip {target}")
        }
        OP_JUMP_IF_FALSE => {
            let delta = sign_extend16(word >> 16);
            let target = ins.op_word_ip as i64 + delta as i64;
            format!("{}, -> ip {target}", reg(a))
        }
        OP_JUMP_IF_BOUND => {
            let delta = sign_extend16(word >> 16);
            let target = ins.op_word_ip as i64 + delta as i64;
            format!("param#{a}, -> ip {target}")
        }
        OP_JUMP_IF_CMP => cmp_branch_meta(proto, a),
        OP_JUMP_IF_RANGE_CHAIN => range_branch_meta(proto, a),
        OP_GET_INDEX2 => format!("{}, {}", reg(a), index2_meta(proto, b)),
        OP_JUMP_IF_INDEX2 => index2_branch_meta(proto, a),
        OP_JUMP_IF_CMP_INDEX2 => index2_cmp_meta(proto, a),
        OP_INDEX_PAIR_RANGE => index_pair_range_meta(proto, a),
        OP_JUMP_IF_LENGTH_GT_ZERO => length_branch_meta(proto, a),
        OP_DEFAULT_CONST => format!("param#{a}, default={}", konst(proto, b)),
        OP_JUMP_IF_FALSE_ABS => {
            let target = ins
                .abs_target
                .map(|t| t.to_string())
                .unwrap_or_else(|| "?".to_string());
            format!("{}, -> ip {target}", reg(a))
        }
        OP_JUMP_IF_BOUND_ABS => {
            let target = ins
                .abs_target
                .map(|t| t.to_string())
                .unwrap_or_else(|| "?".to_string());
            format!("param#{a}, -> ip {target}")
        }
        OP_MAKE_LIST | OP_MAKE_MAP => format!(
            "{} <- {}, {} item(s) from {}",
            reg(a),
            if ins.op == OP_MAKE_LIST { "list" } else { "map" },
            c,
            reg(b)
        ),
        OP_VALIDATE_MAP_KEY => reg(a),
        OP_MAKE_CLOSURE => format!("{}, proto#{b}", reg(a)),
        OP_BINARY_SRC => format!("{}, {}", reg(a), binary_src_meta(proto, b)),
        OP_GET_ATTR => format!("{}, {}, {}", reg(a), reg(b), name_ref(proto, c)),
        OP_GET_ATTR_PATH => format!("{}, {}, {}", reg(a), reg(b), attr_path_meta(proto, c)),
        OP_GET_INDEX => format!("{}, {}, {}", reg(a), reg(b), reg(c)),
        OP_GET_INDEX_CONST => format!("{}, {}, {}", reg(a), reg(b), konst(proto, c)),
        OP_GET_INDEX_COMPUTED => format!("{}, {}, {}", reg(a), reg(b), index_computed_meta(proto, c)),
        OP_INDEX_BINARY_CONST => format!("{}, {}", reg(a), index_binary_const_meta(proto, b)),
        OP_SLICE => format!("{}, {}, {}", reg(a), reg(b), slice_meta(proto, c)),
        OP_FORMAT => format!("{}, {}", reg(a), format_meta(proto, b)),
        OP_CALL => format!("{}, -> {}, {}", reg(a), reg(b), call_meta(proto, c)),
        OP_CALL_STATIC => format!("-> {}, {}", reg(a), call_meta(proto, b)),
        OP_METHOD_CALL => format!("-> {}, {}", reg(a), method_meta(proto, b)),
        OP_ASSIGN_PLACE => assign_meta(proto, a),
        OP_BIND_LOCALS => bind_locals_meta(proto, a),
        OP_COMPOUND_GLOBAL => compound_global_meta(proto, globals, a),
        OP_BIND_PATTERN => format!("{}, {}", pattern_desc(proto, globals, a), reg(b)),
        OP_CONSTRUCT => format!("{}, {}", reg(a), construct_meta(proto, b)),
        OP_RESOLVE_VARIANT_HEAD => format!("{}, {}", reg(a), variant_head(proto, b)),
        OP_TEST_PATTERN => format!(
            "{}, {}, -> {}",
            pattern_desc(proto, globals, a),
            reg(b),
            reg(c)
        ),
        OP_TEST_PATTERN_JUMP => {
            let target = proto
                .pattern_branches
                .get(c as usize)
                .map(|m| m.target_ip.to_string())
                .unwrap_or_else(|| "?".to_string());
            format!(
                "{}, {}, if mismatch -> ip {}",
                pattern_desc(proto, globals, a),
                reg(b),
                target
            )
        }
        OP_NO_MATCH => format!("{}", reg(a)),
        OP_SET_TRY_NORMAL => format!("try#{a}"),
        OP_SET_TRY_RETURN => format!("try#{a}, {}", reg(b)),
        OP_SET_TRY_JUMP => {
            let kind = match b {
                1 => "break",
                2 => "continue",
                3 => "continue-finally",
                _ => "?",
            };
            format!("try#{a}, {kind}")
        }
        OP_DISPATCH_FINALLY => finally_meta(proto, a),
        OP_BIND_CAUGHT_LOCAL => local(proto, a),
        OP_BIND_CAUGHT_GLOBAL => global_ref(globals, a),
        OP_THROW | OP_RETURN => reg(a),
        OP_RETURN_CONST => konst(proto, a),
        OP_RAISE => raise_meta(proto, a),
        OP_FOR_PREPARE => format!("base={} (4-reg block)", reg(a)),
        OP_FOR_NEXT => format!("{}, {}", reg(a), for_meta(proto, b)),
        OP_FOR_RANGE_PREPARE => {
            if c > 0 {
                let last = b as u32 + c - 1;
                format!(
                    "base={}, args=r{}..r{}({})",
                    reg(a),
                    b,
                    last,
                    c
                )
            } else {
                format!("base={}, args=({})", reg(a), c)
            }
        }
        OP_FOR_RANGE_NEXT => format!("{}, {}", reg(a), for_meta(proto, b)),
        OP_CONSTRUCT_PREPARE => {
            let name = proto.prepares.get(b as usize).map(|p| &**p).unwrap_or("");
            format!("{}, prepare#{b}({name:?}), flag={}", reg(a), reg(c))
        }
        OP_CONSTRUCT_CHECK => reg(a),
        _ => format!("a={a} b={b} c={c}"),
    }
}

fn binary_op_text(op: levitas_syntax::ast::BinaryOp) -> &'static str {
    match op {
        levitas_syntax::ast::BinaryOp::Add => "+",
        levitas_syntax::ast::BinaryOp::Sub => "-",
        levitas_syntax::ast::BinaryOp::Mul => "*",
        levitas_syntax::ast::BinaryOp::Div => "/",
        levitas_syntax::ast::BinaryOp::Rem => "%",
        levitas_syntax::ast::BinaryOp::Pow => "**",
        levitas_syntax::ast::BinaryOp::BitAnd => "&",
        levitas_syntax::ast::BinaryOp::BitOr => "|",
        levitas_syntax::ast::BinaryOp::BitXor => "^",
        levitas_syntax::ast::BinaryOp::Shl => "<<",
        levitas_syntax::ast::BinaryOp::Shr => ">>",
        levitas_syntax::ast::BinaryOp::Eq => "==",
        levitas_syntax::ast::BinaryOp::NotEq => "!=",
        levitas_syntax::ast::BinaryOp::Lt => "<",
        levitas_syntax::ast::BinaryOp::LtEq => "<=",
        levitas_syntax::ast::BinaryOp::Gt => ">",
        levitas_syntax::ast::BinaryOp::GtEq => ">=",
        levitas_syntax::ast::BinaryOp::In => "in",
        levitas_syntax::ast::BinaryOp::And => "and",
        levitas_syntax::ast::BinaryOp::Or => "or",
    }
}

fn attr_path_meta(proto: &Proto, idx: u32) -> String {
    match proto.attr_paths.get(idx as usize) {
        Some(m) => {
            let steps: Vec<String> = m
                .steps
                .iter()
                .map(|s| format!("{}@L{}", s.name, s.line))
                .collect();
            format!("path#{}[{}]", idx, steps.join("."))
        }
        None => format!("path#{idx}"),
    }
}

fn length_branch_meta(proto: &Proto, idx: u32) -> String {
    match proto.length_branches.get(idx as usize) {
        Some(m) => format!(
            "length({}) > 0 if {} -> ip {}",
            arg_source(proto, &m.arg),
            if m.jump_if_true { "true" } else { "false" },
            m.target_ip
        ),
        None => format!("length_branch#{idx}"),
    }
}

fn index_pair_range_meta(proto: &Proto, idx: u32) -> String {
    match proto.index_pair_ranges.get(idx as usize) {
        Some(m) => {
            let checks: Vec<String> = m
                .checks
                .iter()
                .map(|c| format!("{}<0 or {}>={}", reg(c.reg as u32), reg(c.reg as u32), reg(c.bound as u32)))
                .collect();
            format!(
                "{}={:?} {}[{}], {}={:?} {}[{}]; {} if {} -> ip {}",
                reg(m.first_dest as u32),
                m.first.op,
                reg(m.first.lhs as u32),
                reg(m.first.obj as u32),
                reg(m.second_dest as u32),
                m.second.op,
                reg(m.second.lhs as u32),
                reg(m.second.obj as u32),
                checks.join(" or "),
                if m.jump_if_true { "true" } else { "false" },
                m.target_ip
            )
        }
        None => format!("index_pair_range#{idx}"),
    }
}

fn index2_meta(proto: &Proto, idx: u32) -> String {
    match proto.index2s.get(idx as usize) {
        Some(m) => format!(
            "{}[{}][{}] (inner line {})",
            reg(m.obj as u32),
            reg(m.outer as u32),
            reg(m.inner as u32),
            m.inner_line
        ),
        None => format!("index2#{idx}"),
    }
}

fn index2_branch_meta(proto: &Proto, idx: u32) -> String {
    match proto.index2_branches.get(idx as usize) {
        Some(m) => format!(
            "{}[{}][{}] if {} -> ip {}",
            reg(m.index.obj as u32),
            reg(m.index.outer as u32),
            reg(m.index.inner as u32),
            if m.jump_if_true { "true" } else { "false" },
            m.target_ip
        ),
        None => format!("index2_branch#{idx}"),
    }
}

fn index2_cmp_meta(proto: &Proto, idx: u32) -> String {
    match proto.index2_cmps.get(idx as usize) {
        Some(m) => format!(
            "{} {:?} {} if {} -> ip {}",
            reg(m.index.obj as u32),
            m.op,
            konst(proto, m.rhs_const),
            if m.jump_if_true { "true" } else { "false" },
            m.target_ip
        ),
        None => format!("index2_cmp#{idx}"),
    }
}

fn range_branch_meta(proto: &Proto, idx: u32) -> String {
    match proto.range_branches.get(idx as usize) {
        Some(m) => {
            let checks: Vec<String> = m
                .checks
                .iter()
                .map(|c| format!("{}<0 or {}>={}", reg(c.reg as u32), reg(c.reg as u32), reg(c.bound as u32)))
                .collect();
            format!(
                "{} if {} -> ip {}",
                checks.join(" or "),
                if m.jump_if_true { "true" } else { "false" },
                m.target_ip
            )
        }
        None => format!("range_branch#{idx}"),
    }
}

fn cmp_branch_meta(proto: &Proto, idx: u32) -> String {
    match proto.cmp_branches.get(idx as usize) {
        Some(m) => {
            let lhs = match m.lhs {
                CmpLhs::Reg(r) => reg(r as u32),
                CmpLhs::BinaryConst { op, reg: r, k, .. } => {
                    format!("({} {} {})", reg(r as u32), binary_op_text(op), konst(proto, k))
                }
            };
            let rhs = match m.rhs {
                CmpRhs::Reg(r) => reg(r as u32),
                CmpRhs::Const(k) => konst(proto, k),
            };
            format!(
                "{} {} {} {} -> ip {}",
                lhs,
                binary_op_text(m.op),
                rhs,
                if m.jump_if_true { "if true" } else { "if false" },
                m.target_ip
            )
        }
        None => format!("cmp#{idx}"),
    }
}

fn reg(n: u32) -> String {
    format!("r{n}")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
        t.push_str("...");
        t
    }
}

fn format_value(v: &Value) -> String {
    let text = match v {
        Value::Str(s) => format!("{:?}", &**s),
        Value::Bytes(b) => format!("bytes[{}]", b.len()),
        _ => v.to_string(),
    };
    truncate(&text, 48)
}

fn local(proto: &Proto, slot: u32) -> String {
    match proto.local_names.get(slot as usize) {
        Some(name) => format!("l{slot}({name})"),
        None => format!("l{slot}"),
    }
}

fn capture(proto: &Proto, idx: u32) -> String {
    match proto.capture_names.get(idx as usize) {
        Some(name) => format!("c{idx}({name})"),
        None => format!("c{idx}"),
    }
}

fn name_ref(proto: &Proto, idx: u32) -> String {
    match proto.names.get(idx as usize) {
        Some(name) => format!("n{idx}({:?})", truncate(name, 32)),
        None => format!("n{idx}"),
    }
}

fn global_ref(globals: &[String], slot: u32) -> String {
    match globals.get(slot as usize) {
        Some(name) => format!("g{slot}({name})"),
        None => format!("g{slot}"),
    }
}

fn konst(proto: &Proto, idx: u32) -> String {
    match proto.constants.get(idx as usize) {
        Some(v) => format!("k{idx}({})", format_value(v)),
        None => format!("k{idx}"),
    }
}

fn root_ref(proto: &Proto, root: &RootRef) -> String {
    match root {
        RootRef::Local(slot) => local(proto, *slot as u32),
        RootRef::Capture(idx) => capture(proto, *idx as u32),
        RootRef::Name(name) => format!("name({name})"),
    }
}

fn place_ref(proto: &Proto, place: &PlaceDesc) -> String {
    let mut s = root_ref(proto, &place.root);
    for seg in &place.segments {
        match seg {
            SegmentDesc::Key(k) => {
                s.push('.');
                s.push_str(k);
            }
            SegmentDesc::Index(r) => {
                let _ = write!(s, "[r{r}]");
            }
            SegmentDesc::IndexArg(src) => {
                let _ = write!(s, "[{}]", arg_source(proto, src));
            }
        }
    }
    s
}

fn binding_target(proto: &Proto, globals: &[String], target: &BindingTarget) -> String {
    match target {
        BindingTarget::Local(slot) => local(proto, *slot as u32),
        BindingTarget::Global(slot) => global_ref(globals, *slot as u32),
        BindingTarget::Imported(name) => format!("import({name})"),
    }
}

fn pattern_desc(proto: &Proto, globals: &[String], p_idx: u32) -> String {
    match proto.patterns.get(p_idx as usize) {
        Some(p) => pattern_text(proto, globals, p),
        None => format!("pattern#{p_idx}"),
    }
}

fn pattern_text(proto: &Proto, globals: &[String], p: &PatternDesc) -> String {
    match p {
        PatternDesc::Wildcard => "_".to_string(),
        PatternDesc::Binding { target } => binding_target(proto, globals, target),
        PatternDesc::Literal(v) => format_value(v),
        PatternDesc::Invalid => "<invalid>".to_string(),
        PatternDesc::List(items) => {
            let inner: Vec<String> = items.iter().map(|i| pattern_text(proto, globals, i)).collect();
            format!("[{}]", inner.join(", "))
        }
        PatternDesc::Variant {
            head_reg,
            variant,
            fields,
        } => {
            let inner: Vec<String> = fields
                .iter()
                .map(|(n, pat)| format!("{n}: {}", pattern_text(proto, globals, pat)))
                .collect();
            format!("{variant}(r{head_reg}){{ {} }}", inner.join(", "))
        }
    }
}

fn arg_source(proto: &Proto, src: &ArgSource) -> String {
    match src {
        ArgSource::Reg(r) => reg(*r as u32),
        ArgSource::Const(k) => konst(proto, *k),
        ArgSource::Local { slot, .. } => local(proto, *slot as u32),
        ArgSource::Capture { idx, .. } => capture(proto, *idx as u32),
    }
}

fn args_text(proto: &Proto, args: &[ArgSource], keywords: &[(u16, String)]) -> String {
    let mut s = String::new();
    if args.is_empty() {
        return s;
    }
    let listed: Vec<String> = args.iter().enumerate().map(|(i, a)| {
        let text = arg_source(proto, a);
        if keywords.iter().any(|(pos, _)| *pos as usize == i) {
            format!("kw:{text}")
        } else {
            text
        }
    }).collect();
    let _ = write!(s, " args[{}]", listed.join(", "));
    s
}

fn call_meta(proto: &Proto, idx: u32) -> String {
    match proto.calls.get(idx as usize) {
        Some(m) => {
            let mut s = format!("call#{idx}");
            if let Some(callee) = &m.callee {
                match callee {
                    StaticCallee::BuiltinRef(name) => {
                        let _ = write!(s, " builtin={name}");
                    }
                    StaticCallee::Import(name) => {
                        let _ = write!(s, " import={name}");
                    }
                    StaticCallee::Local(slot) => {
                        let _ = write!(s, " local={}", local(proto, *slot as u32));
                    }
                    StaticCallee::Global(slot) => {
                        let _ = write!(s, " global=g{slot}");
                    }
                }
            }
            s.push_str(&args_text(proto, &m.args, &m.keywords));
            if !m.keywords.is_empty() {
                let kws: Vec<String> = m
                    .keywords
                    .iter()
                    .map(|(pos, name)| format!("{name}@arg{pos}"))
                    .collect();
                let _ = write!(s, " kw[{}]", kws.join(","));
            }
            s
        }
        None => format!("call#{idx}"),
    }
}

fn method_meta(proto: &Proto, idx: u32) -> String {
    match proto.methods.get(idx as usize) {
        Some(m) => {
            let recv = match &m.receiver {
                MethodReceiver::Value(r) => reg(*r as u32),
                MethodReceiver::Place(p) => place_ref(proto, p),
            };
            let mut s = format!("{recv}.{}", m.method);
            s.push_str(&args_text(proto, &m.args, &m.keywords));
            if !m.keywords.is_empty() {
                let kws: Vec<String> = m
                    .keywords
                    .iter()
                    .map(|(pos, name)| format!("{name}@arg{pos}"))
                    .collect();
                let _ = write!(s, " kw[{}]", kws.join(","));
            }
            let _ = write!(s, " [method#{idx}]");
            s
        }
        None => format!("method#{idx}"),
    }
}

fn compound_global_meta(proto: &Proto, globals: &[String], idx: u32) -> String {
    match proto.compound_globals.get(idx as usize) {
        Some(m) => {
            let op = binary_op_text(m.op);
            let rhs = match m.rhs {
                GlobalRhs::Const(k) => konst(proto, k),
                GlobalRhs::Reg(r) => reg(r as u32),
                GlobalRhs::DirectReg { reg: r, .. } => reg(r as u32),
                GlobalRhs::Global { slot, .. } => format!("global=g{slot}"),
                GlobalRhs::Import { name, .. } => name_ref(proto, name),
                GlobalRhs::Capture { idx, .. } => capture(proto, idx as u32),
            };
            if m.rhs_first {
                format!("{} {}= {} [compound#{idx}]", global_ref(globals, m.slot as u32), op, rhs)
            } else {
                format!("{} {} {} [compound#{idx}]", global_ref(globals, m.slot as u32), op, rhs)
            }
        }
        None => format!("compound#{idx}"),
    }
}

fn value_source_text(proto: &Proto, src: &ValueSource) -> String {
    match src {
        ValueSource::Reg(r) => reg(*r as u32),
        ValueSource::Const(k) => konst(proto, *k),
        ValueSource::Capture { idx, .. } => capture(proto, *idx as u32),
        ValueSource::Global { slot, .. } => format!("global=g{}", slot),
        ValueSource::Import { name, .. } => name_ref(proto, *name),
    }
}

fn binary_src_meta(proto: &Proto, idx: u32) -> String {
    match proto.binary_srcs.get(idx as usize) {
        Some(m) => format!(
            "{} {} {}{}",
            value_source_text(proto, &m.lhs),
            binary_op_text(m.op),
            value_source_text(proto, &m.rhs),
            if m.rhs_first { " (rhs-first)" } else { "" }
        ),
        None => format!("bsrc#{idx}"),
    }
}

fn index_binary_const_meta(proto: &Proto, idx: u32) -> String {
    match proto.index_binary_const.get(idx as usize) {
        Some(m) => format!(
            "{:?} {} + {}[{}] (line {})",
            m.op,
            reg(m.lhs as u32),
            reg(m.obj as u32),
            konst(proto, m.k),
            m.inner_line
        ),
        None => format!("index_binary_const#{idx}"),
    }
}

fn index_computed_meta(proto: &Proto, idx: u32) -> String {
    match proto.index_computed.get(idx as usize) {
        Some(m) => format!(
            "{} {} {}",
            reg(m.lhs as u32),
            binary_op_text(m.op),
            konst(proto, m.k)
        ),
        None => format!("index#{idx}"),
    }
}

fn bind_locals_meta(proto: &Proto, idx: u32) -> String {
    match proto.bind_locals.get(idx as usize) {
        Some(m) => {
            let pairs: Vec<String> = m
                .targets
                .iter()
                .map(|(slot, src)| format!("{} <- {}", local(proto, *slot as u32), arg_source(proto, src)))
                .collect();
            format!("bind#{}[{}]", idx, pairs.join(", "))
        }
        None => format!("bind#{}", idx),
    }
}

fn assign_meta(proto: &Proto, idx: u32) -> String {
    match proto.assigns.get(idx as usize) {
        Some(m) => {
            let place = place_ref(proto, &m.place);
            let rhs = arg_source(proto, &m.rhs);
            match m.op {
                Some(op) => format!("assign#{idx} {place} <- ({op:?}) {rhs}"),
                None => format!("assign#{idx} {place} <- {rhs}"),
            }
        }
        None => format!("assign#{idx}"),
    }
}

fn construct_meta(proto: &Proto, idx: u32) -> String {
    match proto.constructs.get(idx as usize) {
        Some(m) => {
            let head = match &m.head {
                ConstructHead::Prefix { reg: r, last } => format!("r{r}.{last}"),
                ConstructHead::Prepared {
                    reg: r,
                    variant,
                    is_variant_reg,
                } => format!("r{r}.{variant}(varflag=r{is_variant_reg})"),
                ConstructHead::Value(r) => reg(*r as u32),
            };
            let fields: Vec<String> = m
                .fields
                .iter()
                .map(|(n, r)| format!("{n}={}", reg(*r as u32)))
                .collect();
            format!("construct#{idx} {head} {{ {} }}", fields.join(", "))
        }
        None => format!("construct#{idx}"),
    }
}

fn slice_meta(proto: &Proto, idx: u32) -> String {
    match proto.slices.get(idx as usize) {
        Some(m) => {
            let part = |r: Option<SliceBoundMeta>| match r {
                Some(SliceBoundMeta::Reg(r)) => reg(r as u32),
                Some(SliceBoundMeta::Const(k)) => konst(proto, k),
                None => "-".to_string(),
            };
            format!(
                "slice#{idx}[{}:{}:{}]",
                part(m.start),
                part(m.stop),
                part(m.step)
            )
        }
        None => format!("slice#{idx}"),
    }
}

fn format_meta(proto: &Proto, idx: u32) -> String {
    match proto.formats.get(idx as usize) {
        Some(m) => {
            let parts: Vec<String> = m
                .parts
                .iter()
                .map(|p| match p {
                    FormatPartMeta::Text(t) => format!("{t:?}"),
                    FormatPartMeta::Reg(r) => reg(*r as u32),
                })
                .collect();
            format!("format#{idx}([{}])", parts.join(", "))
        }
        None => format!("format#{idx}"),
    }
}

fn raise_meta(proto: &Proto, idx: u32) -> String {
    match proto.raises.get(idx as usize) {
        Some(m) => format!("raise#{idx}(kind={:?}, msg={:?})", m.kind, m.message),
        None => format!("raise#{idx}"),
    }
}

fn for_meta(proto: &Proto, idx: u32) -> String {
    match proto.for_metas.get(idx as usize) {
        Some(m) => {
            let mut s = match m.target_slot {
                Some(slot) => format!("for#{idx}(done_ip={}, target={}", m.done_ip, local(proto, slot as u32)),
                None => format!("for#{idx}(done_ip={}", m.done_ip),
            };
            if let Some(loop_ip) = m.loop_ip {
                let _ = write!(s, ", loop_ip={}", loop_ip);
            }
            if m.backedge_safepoint {
                let _ = write!(s, ", safepoint");
            }
            if let Some(global) = m.target_global {
                let _ = write!(s, ", target_global=g{}", global);
            }
            if let Some(clear_base) = m.clear_base {
                let _ = write!(s, ", clear_from={}", local(proto, clear_base as u32));
                if m.clear_end != 0 {
                    let _ = write!(s, "..{}", local(proto, m.clear_end as u32));
                }
            }
            s.push(')');
            s
        }
        None => format!("for#{idx}"),
    }
}

fn finally_meta(proto: &Proto, idx: u32) -> String {
    match proto.finally_metas.get(idx as usize) {
        Some(m) => {
            let mut s = format!("finally#{idx}(try#{}, after_ip={}", m.try_id, m.after_ip);
            if let Some(o) = &m.outer {
                let _ = write!(s, ", outer=try#{}@{}", o.try_id, o.finally_ip);
            }
            if let Some(o) = &m.outer_jump {
                let _ = write!(s, ", outer_jump=try#{}@{}", o.try_id, o.finally_ip);
            }
            if let Some(t) = m.break_target {
                let _ = write!(s, ", break_ip={t}");
            }
            if let Some(t) = m.continue_target {
                let _ = write!(s, ", continue_ip={t}");
            }
            s.push(')');
            s
        }
        None => format!("finally#{idx}"),
    }
}

fn variant_head(proto: &Proto, idx: u32) -> String {
    match proto.variant_heads.get(idx as usize) {
        Some(m) => {
            let checks: Vec<String> = m
                .checks
                .iter()
                .map(|c| format!("{} fields=[{}]", c.variant, c.fields.join(",")))
                .collect();
            format!("variant#{idx}({})", checks.join("; "))
        }
        None => format!("variant#{idx}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disassembles_module_and_function_protos() {
        let stmts = levitas_syntax::parse_source(
            "x = 1\nfunction add(a, b) { return a + b }\nfor i in range(3) { x = add(x, i) }\nprint(x)\n",
        )
        .unwrap();
        let (protos, globals) = compile_for_disassembly(&stmts).unwrap();
        let text = disassemble_protos(&protos, &globals);
        assert!(text.contains("proto #0 module"));
        assert!(text.contains("proto #1 fn"));
        assert!(text.contains("ADD"));
        assert!(text.contains("CALL"));
        assert!(text.contains("FOR_RANGE_PREPARE"));
        assert!(text.contains("FOR_RANGE_NEXT"));
        assert!(text.contains("(x)"));
    }

    #[test]
    fn folds_constants_and_uses_direct_local_ops() {
        let stmts = levitas_syntax::parse_source(
            "function f(a) {\n  x = 10 + 20 - 3 * 4 / 2\n  a += 1\n  return a < 10\n}\n",
        )
        .unwrap();
        let (protos, globals) = compile_for_disassembly(&stmts).unwrap();
        let text = disassemble_protos(&protos, &globals);
        let fn_proto = text.split("proto #1").nth(1).unwrap();
        assert!(fn_proto.contains("LOAD_CONST") && fn_proto.contains("24"), "{fn_proto}");
        assert!(fn_proto.contains("ADD_CONST"), "{fn_proto}");
        assert!(fn_proto.contains("LT_CONST"), "{fn_proto}");
        assert!(!fn_proto.contains("STORE_LOCAL"), "{fn_proto}");
        assert!(!fn_proto.contains("CLEAR_TEMPS"), "{fn_proto}");
    }

    #[test]
    fn removes_dead_code_and_match_boilerplate() {
        let stmts = levitas_syntax::parse_source(
            "function f(v) {\n  r = match v {\n    n if n > 10 => n\n    _ => 0\n  }\n  return r\n}\n",
        )
        .unwrap();
        let (protos, globals) = compile_for_disassembly(&stmts).unwrap();
        let text = disassemble_protos(&protos, &globals);
        assert!(!text.contains("NO_MATCH"), "{text}");
        assert!(text.contains("STORE_LOCAL"), "{text}"); // direct binding arm
        // Explicit return: no unreachable implicit return tail.
        let fn_proto = text.split("proto #1").nth(1).unwrap();
        assert!(!fn_proto.contains("RETURN_NONE"), "{fn_proto}");
    }

    #[test]
    fn reports_wide_prefixes() {
        // 260 distinct locals force at least one WIDE-prefixed slot operand.
        let mut source = String::new();
        for i in 0..260 {
            let _ = writeln!(source, "v{i} = {i}");
        }
        let stmts = levitas_syntax::parse_source(&source).unwrap();
        let (protos, globals) = compile_for_disassembly(&stmts).unwrap();
        let text = disassemble_protos(&protos, &globals);
        assert!(text.contains("W["), "expected wide marker in:\n{text}");
        assert!(text.contains("WIDE prefix(es)"));
    }
}
