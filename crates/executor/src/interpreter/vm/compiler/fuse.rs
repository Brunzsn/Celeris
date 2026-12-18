//! Constant folding, expression classification helpers, and fused
//! branch/comparison-chain lowering strategies.

use super::*;
use super::lower::FunctionBuilder;

/// Compile-time evaluation of pure scalar literal expressions. Returns None
/// for anything with effects, non-scalar literals, or operations that would
/// error (those fall back to runtime so line/error behavior is unchanged).
pub(crate) fn try_const_eval(expr: &Expr) -> Option<Value> {
    let scalar_ok = |v: &Value| {
        matches!(
            v,
            Value::Number(_) | Value::Bool(_) | Value::None | Value::Str(_) | Value::Bytes(_)
        )
    };
    match &expr.kind {
        ExprKind::NoneLit => Some(Value::None),
        ExprKind::BoolLit(b) => Some(Value::Bool(*b)),
        ExprKind::NumberLit(n) => Some(Value::Number(*n)),
        ExprKind::StrLit(s) => Some(Value::str(s)),
        ExprKind::BytesLit(data) => Some(Value::bytes(data.clone())),
        ExprKind::Paren(inner) => try_const_eval(inner),
        ExprKind::Unary(op, operand) if !matches!(op, UnaryOp::Await) => {
            let v = try_const_eval(operand)?;
            if !scalar_ok(&v) {
                return None;
            }
            apply_unary(*op, &v, expr.line).ok()
        }
        ExprKind::Binary(op, left, right) if !matches!(op, BinaryOp::And | BinaryOp::Or) => {
            let l = try_const_eval(left)?;
            let r = try_const_eval(right)?;
            if !scalar_ok(&l) || !scalar_ok(&r) {
                return None;
            }
            apply_binary(*op, &l, &r, expr.line).ok()
        }
        _ => None,
    }
}

pub(crate) fn strip_parens(mut expr: &Expr) -> &Expr {
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

/// Value sources that can be deferred inside fused branch metadata
/// without changing codegen for bindings that historically loaded via an
/// explicit instruction (globals, imports, captures).
pub(crate) fn branch_source_fusable(src: &ValueSource) -> bool {
    matches!(
        src,
        ValueSource::Reg(_)
            | ValueSource::Const(_)
            | ValueSource::Index(_)
            | ValueSource::Length { .. }
    )
}

/// Decompose an index expression `base[k0][k1]...` into its base
/// expression and indexing steps from innermost to outermost, each
/// with the line of its corresponding `base[key]` expression.
pub(crate) fn index_chain_parts<'b>(expr: &'b Expr) -> Option<(&'b Expr, Vec<(&'b Expr, u32)>)> {
    let mut cur = strip_parens(expr);
    let mut rev = Vec::new();
    loop {
        let ExprKind::Index(obj, idx) = &cur.kind else {
            break;
        };
        rev.push((idx.as_ref(), cur.line as u32));
        cur = strip_parens(obj);
    }
    if rev.is_empty() {
        return None;
    }
    rev.reverse();
    Some((cur, rev))
}

/// Whether an expression is statically known to produce a boolean value.
pub(crate) fn is_known_bool_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::BoolLit(_) => true,
        ExprKind::Paren(inner) => is_known_bool_expr(inner),
        ExprKind::Unary(UnaryOp::Not, _) => true,
        ExprKind::Binary(op, _, _) => matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::In
                | BinaryOp::And
                | BinaryOp::Or
        ),
        _ => false,
    }
}

pub(crate) fn binary_const_opcode(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Add => OP_ADD_CONST,
        BinaryOp::Sub => OP_SUB_CONST,
        BinaryOp::Mul => OP_MUL_CONST,
        BinaryOp::Div => OP_DIV_CONST,
        BinaryOp::Rem => OP_REM_CONST,
        BinaryOp::Pow => OP_POW_CONST,
        BinaryOp::BitAnd => OP_BITAND_CONST,
        BinaryOp::BitOr => OP_BITOR_CONST,
        BinaryOp::BitXor => OP_BITXOR_CONST,
        BinaryOp::Shl => OP_SHL_CONST,
        BinaryOp::Shr => OP_SHR_CONST,
        BinaryOp::Eq => OP_EQ_CONST,
        BinaryOp::NotEq => OP_NOT_EQ_CONST,
        BinaryOp::Lt => OP_LT_CONST,
        BinaryOp::LtEq => OP_LT_EQ_CONST,
        BinaryOp::Gt => OP_GT_CONST,
        BinaryOp::GtEq => OP_GT_EQ_CONST,
        BinaryOp::In => OP_IN_CONST,
        BinaryOp::And | BinaryOp::Or => return None,
    })
}

pub(crate) fn binary_opcode(op: BinaryOp) -> Option<u8> {
    Some(match op {
        BinaryOp::Add => OP_ADD,
        BinaryOp::Sub => OP_SUB,
        BinaryOp::Mul => OP_MUL,
        BinaryOp::Div => OP_DIV,
        BinaryOp::Rem => OP_REM,
        BinaryOp::Pow => OP_POW,
        BinaryOp::BitAnd => OP_BITAND,
        BinaryOp::BitOr => OP_BITOR,
        BinaryOp::BitXor => OP_BITXOR,
        BinaryOp::Shl => OP_SHL,
        BinaryOp::Shr => OP_SHR,
        BinaryOp::Eq => OP_EQ,
        BinaryOp::NotEq => OP_NOT_EQ,
        BinaryOp::Lt => OP_LT,
        BinaryOp::LtEq => OP_LT_EQ,
        BinaryOp::Gt => OP_GT,
        BinaryOp::GtEq => OP_GT_EQ,
        BinaryOp::In => OP_IN,
        BinaryOp::And | BinaryOp::Or => return None,
    })
}

impl<'a> FunctionBuilder<'a> {
    /// Lower a condition expression directly to conditional branches,
    /// short-circuiting and/or without materializing booleans.
    pub(crate) fn compile_jump_if_false(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
    ) -> IResult<()> {
        if let Some(value) = try_const_eval(expr) {
            if !value.truthy() {
                self.emit_jump(target, line);
            }
            return Ok(());
        }
        if self.try_compile_cmp_chain(shared, expr, target, line, false)? {
            return Ok(());
        }
        if self.try_compile_value_jump(shared, expr, target, false)? {
            return Ok(());
        }
        match &expr.kind {
            ExprKind::Paren(inner) => return self.compile_jump_if_false(shared, inner, target, line),
            ExprKind::Binary(BinaryOp::And, left, right) => {
                self.compile_jump_if_false(shared, left, target, line)?;
                return self.compile_jump_if_false(shared, right, target, line);
            }
            ExprKind::Binary(BinaryOp::Or, left, right) => {
                let skip = self.add_label();
                self.compile_jump_if_true(shared, left, skip, line)?;
                self.compile_jump_if_false(shared, right, target, line)?;
                self.place_label(skip);
                return Ok(());
            }
            ExprKind::Unary(UnaryOp::Not, inner) => {
                return self.compile_jump_if_true(shared, inner, target, line);
            }
            ExprKind::Binary(op, left, right) => {
                return self.compile_cmp_branch(shared, *op, left, right, target, false, expr.line);
            }
            _ => {}
        }
        let mark = self.next_reg;
        let v = self.compile_operand(shared, expr)?;
        self.emit_jump_if_false(v, target, line);
        self.release_to(mark);
        Ok(())
    }

    pub(crate) fn compile_jump_if_true(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
    ) -> IResult<()> {
        if let Some(value) = try_const_eval(expr) {
            if value.truthy() {
                self.emit_jump(target, line);
            }
            return Ok(());
        }
        if self.try_compile_cmp_chain(shared, expr, target, line, true)? {
            return Ok(());
        }
        if self.try_compile_value_jump(shared, expr, target, true)? {
            return Ok(());
        }
        match &expr.kind {
            ExprKind::Paren(inner) => return self.compile_jump_if_true(shared, inner, target, line),
            ExprKind::Binary(BinaryOp::And, left, right) => {
                let done = self.add_label();
                self.compile_jump_if_false(shared, left, done, line)?;
                self.compile_jump_if_true(shared, right, target, line)?;
                self.place_label(done);
                return Ok(());
            }
            ExprKind::Binary(BinaryOp::Or, left, right) => {
                self.compile_jump_if_true(shared, left, target, line)?;
                return self.compile_jump_if_true(shared, right, target, line);
            }
            ExprKind::Unary(UnaryOp::Not, inner) => {
                return self.compile_jump_if_false(shared, inner, target, line);
            }
            ExprKind::Binary(op, left, right) => {
                return self.compile_cmp_branch(shared, *op, left, right, target, true, expr.line);
            }
            _ => {}
        }
        let mark = self.next_reg;
        let v = self.compile_operand(shared, expr)?;
        let skip = self.add_label();
        self.emit_jump_if_false(v, skip, line);
        self.emit_jump(target, line);
        self.place_label(skip);
        self.release_to(mark);
        Ok(())
    }

    pub(crate) fn try_compile_value_jump(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        jump_if_true: bool,
    ) -> IResult<bool> {
        let Some(value) = self.simple_value_source(shared, expr) else {
            return Ok(false);
        };
        if !matches!(value, ValueSource::Index(_) | ValueSource::Length { .. }) {
            return Ok(false);
        }
        let idx = self.value_branches.len() as u32;
        self.value_branches.push(CValueBranch {
            value,
            jump_if_true,
            target_label: target,
        });
        self.emit(OP_JUMP_IF_VALUE, idx, 0, 0, expr.line);
        Ok(true)
    }

    /// Fuse a short-circuit `and`/`or` chain of pure comparisons into
    /// one branch. Every leaf must be a non-logical comparison whose
    /// operands are pure metadata sources; anything else falls back to
    /// the generic short-circuit lowering unchanged.
    pub(crate) fn try_compile_cmp_chain(
        &mut self,
        shared: &SharedCtx<'_>,
        expr: &Expr,
        target: usize,
        line: usize,
        jump_if_true: bool,
    ) -> IResult<bool> {
        let root = strip_parens(expr);
        let ExprKind::Binary(op @ (BinaryOp::And | BinaryOp::Or), _, _) = &root.kind else {
            return Ok(false);
        };
        let all = matches!(op, BinaryOp::And);
        fn collect<'a>(e: &'a Expr, all: bool, out: &mut Vec<&'a Expr>) {
            let e = strip_parens(e);
            if let ExprKind::Binary(op, left, right) = &e.kind {
                let same = matches!((op, all), (BinaryOp::And, true) | (BinaryOp::Or, false));
                if same {
                    collect(left, all, out);
                    collect(right, all, out);
                    return;
                }
            }
            out.push(e);
        }
        let mut leaves = Vec::new();
        collect(root, all, &mut leaves);
        if leaves.len() < 2 {
            return Ok(false);
        }
        let mut raw_terms = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            match &leaf.kind {
                ExprKind::Binary(op, lhs, rhs)
                    if !matches!(op, BinaryOp::And | BinaryOp::Or) =>
                {
                    raw_terms.push((*op, lhs.as_ref(), rhs.as_ref(), leaf.line as u32));
                }
                _ => return Ok(false),
            }
        }
        let mut terms = Vec::with_capacity(raw_terms.len());
        for (op, lhs, rhs, term_line) in raw_terms {
            let Some(lhs) = self.simple_value_source(shared, lhs) else {
                return Ok(false);
            };
            if !branch_source_fusable(&lhs) {
                return Ok(false);
            }
            let Some(rhs) = self.simple_value_source(shared, rhs) else {
                return Ok(false);
            };
            if !branch_source_fusable(&rhs) {
                return Ok(false);
            }
            terms.push(CCmpTerm {
                op,
                lhs,
                rhs,
                line: term_line,
            });
        }
        let chain_idx = self.cmp_chains.len() as u32;
        self.cmp_chains.push(CCmpChain {
            terms,
            all,
            jump_if_true,
            target_label: target,
        });
        // Generalized pair fusion: two immediately preceding compact
        // BINARY_SRC updates plus this chain become one dispatch when
        // no label sits between the second update and the branch, so
        // all existing jumps/backedges stay valid. The pair meta keeps
        // each original update line for exact error diagnostics.
        let n = self.code.len();
        if n >= 2 {
            let w1 = self.code[n - 2];
            let w2 = self.code[n - 1];
            let op1 = (w1 & 0xFF) as u8;
            let op2 = (w2 & 0xFF) as u8;
            if op1 == OP_BINARY_SRC
                && op2 == OP_BINARY_SRC
                && ((w1 >> 24) & 0xFF) == 0
                && ((w2 >> 24) & 0xFF) == 0
            {
                let d1 = ((w1 >> 8) & 0xFF) as u16;
                let m1 = ((w1 >> 16) & 0xFF) as u32;
                let d2 = ((w2 >> 8) & 0xFF) as u16;
                let m2 = ((w2 >> 16) & 0xFF) as u32;
                let pair_idx = self.pair_branches.len();
                let no_labels = !self.placed_label_positions.contains_key(&((n - 1) as u32))
                    && !self.placed_label_positions.contains_key(&(n as u32));
                if d1 != d2
                    && no_labels
                    && pair_idx <= 0xFF
                    && (m1 as usize) < self.binary_srcs.len()
                    && (m2 as usize) < self.binary_srcs.len()
                {
                    let first_line = self.raw_lines[n - 2];
                    let second_line = self.raw_lines[n - 1];
                    self.code.pop();
                    self.raw_lines.pop();
                    self.code[n - 2] =
                        compact_word(OP_BINARY_PAIR_BRANCH, pair_idx as u32, 0, 0);
                    self.raw_lines[n - 2] = expr.line as u32;
                    self.trailing_clear = None;
                    self.pair_branches.push(PairBranchMeta {
                        first_dest: d1,
                        second_dest: d2,
                        first_src: m1,
                        second_src: m2,
                        first_line,
                        second_line,
                        chain: chain_idx,
                    });
                    let _ = line;
                    return Ok(true);
                }
            }
        }
        self.emit(OP_JUMP_IF_CMP_CHAIN, chain_idx, 0, 0, expr.line);
        let _ = line;
        Ok(true)
    }

    pub(crate) fn emit_cmp_branch_meta(
        &mut self,
        op: BinaryOp,
        lhs: ValueSource,
        rhs: ValueSource,
        jump_if_true: bool,
        target: usize,
        line: usize,
    ) {
        let idx = self.cmp_branches.len() as u32;
        self.cmp_branches.push(CCmpBranch {
            op,
            lhs,
            rhs,
            jump_if_true,
            target_label: target,
        });
        self.emit(OP_JUMP_IF_CMP, idx, 0, 0, line);
    }

    /// Lower a comparison directly to a conditional branch, avoiding a
    /// boolean destination register plus a separate JUMP_IF_FALSE/TRUE.
    pub(crate) fn compile_cmp_branch(
        &mut self,
        shared: &SharedCtx<'_>,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        target: usize,
        jump_if_true: bool,
        line: usize,
    ) -> IResult<()> {
        let mark = self.next_reg;
        let left_e = strip_parens(left);

        // Inline `(reg op const) cmp rhs`: avoid a temp/destination for
        // the left binary when the right side is also a pure source.
        if let ExprKind::Binary(inner_op, inner_left, inner_right) = &left_e.kind {
            if !matches!(inner_op, BinaryOp::And | BinaryOp::Or) {
                if let Some(value) = try_const_eval(inner_right) {
                    if let Some(rhs_src) = self.simple_value_source(shared, right) {
                        if branch_source_fusable(&rhs_src) {
                            let reg = self.compile_operand(shared, inner_left)?;
                            let k = self.add_const(value);
                            let lhs = ValueSource::BinaryConst {
                                op: *inner_op,
                                reg,
                                k,
                                line: left_e.line as u32,
                            };
                            self.emit_cmp_branch_meta(op, lhs, rhs_src, jump_if_true, target, line);
                            self.release_to(mark);
                            return Ok(());
                        }
                    }
                }
            }
        }

        // Both sides are pure metadata sources that can be deferred
        // without changing the historical load shape: locals/constants,
        // index paths, and unshadowed length(). Globals/captures/imports
        // keep their explicit loads on the general fallback below.
        if let Some(lhs_src) = self.simple_value_source(shared, left) {
            if branch_source_fusable(&lhs_src) {
                if let Some(rhs_src) = self.simple_value_source(shared, right) {
                    if branch_source_fusable(&rhs_src) {
                        self.emit_cmp_branch_meta(op, lhs_src, rhs_src, jump_if_true, target, line);
                        self.release_to(mark);
                        return Ok(());
                    }
                }
            }
        }

        // General fallback: materialize operands into registers/constant
        // slots, keeping the original left-then-right compilation order.
        let l = self.compile_operand(shared, left)?;
        let rhs = if let Some(value) = try_const_eval(right) {
            ValueSource::Const(self.add_const(value))
        } else {
            let r = self.compile_operand(shared, right)?;
            ValueSource::Reg(r)
        };
        self.emit_cmp_branch_meta(op, ValueSource::Reg(l), rhs, jump_if_true, target, line);
        self.release_to(mark);
        Ok(())
    }
}
