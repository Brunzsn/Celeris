use celeris_core::ast::*;
use celeris_core::error::{err, IResult};
use celeris_core::ops::{apply_binary, apply_unary, arity, check_map_key, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, EnumTypeVal, EnumVal, EnumVariantVal, FunctionVal, Value};
use celeris_stdlib::{call_builtin, call_method_on_value, is_builtin};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

enum Flow { Normal, Break, Continue, Return(Value) }

struct Frame {
    locals: HashMap<String, Value>,
    // By-value snapshot taken at `fn` definition time (clone of the visible locals).
    captured: HashMap<String, Value>,
}

#[derive(Clone)]
enum Segment { Index(Value), Key(String) }

pub struct Interpreter {
    globals: HashMap<String, Value>,
    frames: Vec<Frame>,
    script_args: Vec<String>,
    // Control flow (`return`/`break`/`continue`) raised inside a match
    // block arm body, which sits in expression position: evaluation of
    // enclosing expressions short-circuits (see eval) and the pending
    // flow is picked up by the enclosing statement.
    pending_flow: Option<Flow>,
}

impl Default for Interpreter { fn default() -> Self { Self::new() } }

impl Interpreter {
    pub fn new() -> Self { Interpreter { globals: HashMap::new(), frames: Vec::new(), script_args: Vec::new(), pending_flow: None } }

    pub fn set_script_args(&mut self, args: Vec<String>) { self.script_args = args; }

    pub fn run(&mut self, stmts: &[Stmt]) -> IResult<()> {
        match self.exec_block(stmts)? {
            Flow::Normal => Ok(()),
            Flow::Break => Err(err(0, "'break' outside a loop")),
            Flow::Continue => Err(err(0, "'continue' outside a loop")),
            Flow::Return(_) => Err(err(0, "'return' outside a function")),
        }
    }

    /// REPL execution: returns the value of a trailing expression statement, if any.
    pub fn run_repl(&mut self, stmts: &[Stmt]) -> IResult<Option<Value>> {
        let mut last = None;
        for stmt in stmts {
            if let StmtKind::Expr(expr) = &stmt.kind {
                let value = self.eval(expr)?;
                if let Some(flow) = self.pending_flow.take() {
                    return Err(match flow {
                        Flow::Break => err(stmt.line, "'break' outside a loop"),
                        Flow::Continue => err(stmt.line, "'continue' outside a loop"),
                        Flow::Return(_) => err(stmt.line, "'return' outside a function"),
                        Flow::Normal => err(stmt.line, "internal error"),
                    });
                }
                last = Some(value);
            } else {
                last = None;
                match self.exec_stmt(stmt)? {
                    Flow::Normal => {}
                    Flow::Break => return Err(err(stmt.line, "'break' outside a loop")),
                    Flow::Continue => return Err(err(stmt.line, "'continue' outside a loop")),
                    Flow::Return(_) => return Err(err(stmt.line, "'return' outside a function")),
                }
            }
        }
        Ok(last)
    }

    fn lookup(&self, name: &str, line: usize) -> IResult<Value> {
        // Lexical scoping: only the current call frame is visible. Captured
        // variables were already flattened from the defining scope at function
        // creation time, so caller frames must never be consulted.
        if let Some(frame) = self.frames.last() {
            if let Some(v) = frame.locals.get(name) { return Ok(v.clone()); }
            if let Some(v) = frame.captured.get(name) { return Ok(v.clone()); }
        }
        if let Some(v) = self.globals.get(name) { return Ok(v.clone()); }
        if is_builtin(name) { return Ok(Value::Builtin(name.to_string())); }
        Err(err(line, format!("undefined variable '{}'", name)))
    }

    fn find_binding_mut(&mut self, name: &str) -> Option<&mut Value> {
        if let Some(frame) = self.frames.last_mut() {
            if let Some(v) = frame.locals.get_mut(name) { return Some(v); }
            if let Some(v) = frame.captured.get_mut(name) { return Some(v); }
        }
        self.globals.get_mut(name)
    }

    /// Snapshot of the defining frame's visible bindings (its flattened
    /// captures plus its locals), captured by value into a new function.
    /// Caller frames are never included.
    fn snapshot_captured(&self) -> HashMap<String, Value> {
        let Some(frame) = self.frames.last() else { return HashMap::new(); };
        let mut captured = frame.captured.clone();
        for (k, v) in &frame.locals { captured.insert(k.clone(), v.clone()); }
        captured
    }

    /// Bare assignment: local to the innermost function call, global at top level.
    fn assign_var(&mut self, name: &str, value: Value) {
        if let Some(frame) = self.frames.last_mut() {
            frame.locals.insert(name.to_string(), value);
        } else {
            self.globals.insert(name.to_string(), value);
        }
    }

    fn exec_block(&mut self, stmts: &[Stmt]) -> IResult<Flow> {
        for stmt in stmts {
            let flow = self.exec_stmt(stmt)?;
            if !matches!(flow, Flow::Normal) { return Ok(flow); }
        }
        Ok(Flow::Normal)
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> IResult<Flow> {
        match &stmt.kind {
            StmtKind::Expr(expr) => {
                self.eval(expr)?;
                Ok(self.pending_flow.take().unwrap_or(Flow::Normal))
            }
            StmtKind::Assign { target, op, value } => {
                self.exec_assign(target, *op, value, stmt.line)?;
                Ok(self.pending_flow.take().unwrap_or(Flow::Normal))
            }
            StmtKind::EnumDecl { name, variants } => {
                // The declaration binds Name to a first-class enum type
                // value in the current scope (parser keeps this top-level).
                let decl = EnumTypeVal {
                    name: name.clone(),
                    variants: variants.iter().map(|v| EnumVariantVal { name: v.name.clone(), fields: v.fields.clone() }).collect(),
                };
                self.assign_var(name, Value::EnumType(Rc::new(decl)));
                Ok(Flow::Normal)
            }
            StmtKind::If { cond, then_body, else_body } => {
                let cond_value = self.eval(cond)?;
                if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                if cond_value.truthy() { self.exec_block(then_body) } else { self.exec_block(else_body) }
            }
            StmtKind::While { cond, body } => {
                loop {
                    let cond_value = self.eval(cond)?;
                    if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                    if !cond_value.truthy() { break; }
                    match self.exec_block(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        flow @ Flow::Return(_) => return Ok(flow),
                    }
                }
                Ok(Flow::Normal)
            }
            StmtKind::For { pattern, iter, body } => {
                let iter_value = self.eval(iter)?;
                if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                let items = self.iter_items(&iter_value, stmt.line)?;
                for item in items {
                    self.bind_pattern(pattern, &item, stmt.line)?;
                    match self.exec_block(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        flow @ Flow::Return(_) => return Ok(flow),
                    }
                }
                Ok(Flow::Normal)
            }
            StmtKind::FnDef { name, params, body } => {
                // Capture visible locals BY VALUE (see snapshot_captured).
                let func = FunctionVal {
                    name: Some(name.clone()),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured: self.snapshot_captured(),
                };
                self.assign_var(name, Value::Function(Rc::new(func)));
                Ok(Flow::Normal)
            }
            StmtKind::Return(expr) => {
                let value = match expr { Some(e) => self.eval(e)?, None => Value::None };
                if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                Ok(Flow::Return(value))
            }
            StmtKind::Break => Ok(Flow::Break),
            StmtKind::Continue => Ok(Flow::Continue),
        }
    }

    fn iter_items(&self, value: &Value, line: usize) -> IResult<Vec<Value>> {
        match value {
            Value::List(items) => Ok(items.iter().cloned().collect()),
            Value::Map(pairs) => Ok(pairs.iter().map(|(k, _)| k.clone()).collect()),
            Value::Str(s) => Ok(s.chars().map(|c| Value::str(c.to_string())).collect()),
            other => Err(err(line, format!("cannot iterate over {}", other.type_name()))),
        }
    }

    // ---- place (assignment / mutation target) handling -----------------

    /// If `expr` is rooted at a variable (`a`, `a[0]`, `a.b[1]`, ...), evaluate its
    /// index sub-expressions and return the root name plus the path segments.
    fn place_parts(&mut self, expr: &Expr) -> IResult<Option<(String, Vec<Segment>)>> {
        enum Raw<'a> { Index(&'a Expr), Key(String) }
        let mut raw: Vec<Raw<'_>> = Vec::new();
        let mut cur = expr;
        let root = loop {
            match &cur.kind {
                ExprKind::Var(name) => break name.clone(),
                ExprKind::Index(obj, idx) => { raw.push(Raw::Index(idx)); cur = obj; }
                ExprKind::Get(obj, name) => { raw.push(Raw::Key(name.clone())); cur = obj; }
                _ => return Ok(None),
            }
        };
        raw.reverse();
        let mut segments = Vec::with_capacity(raw.len());
        for seg in raw {
            segments.push(match seg {
                Raw::Index(e) => Segment::Index(self.eval(e)?),
                Raw::Key(k) => Segment::Key(k),
            });
        }
        Ok(Some((root, segments)))
    }

    fn place_mut(&mut self, root: &str, segments: &[Segment], line: usize) -> IResult<&mut Value> {
        let mut cur = self.find_binding_mut(root)
            .ok_or_else(|| err(line, format!("undefined variable '{}'", root)))?;
        for seg in segments {
            cur = descend_mut(cur, seg, line)?;
        }
        Ok(cur)
    }

    fn read_place(&self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = match seg {
                Segment::Index(v) => index_value(&cur, v, line)?,
                Segment::Key(k) => match &cur {
                    Value::EnumValue(ev) => return Err(enum_cannot_access(k, &ev.enum_type.name, line)),
                    Value::EnumType(_) => get_attribute(&cur, k, line)?,
                    _ => index_value(&cur, &Value::str(k.clone()), line)?,
                },
            };
        }
        Ok(cur)
    }

    /// Bind a destructuring pattern (a name, or a list of names, possibly nested) to a value.
    fn bind_pattern(&mut self, pattern: &Expr, value: &Value, line: usize) -> IResult<()> {
        match &pattern.kind {
            ExprKind::Var(name) => { self.assign_var(name, value.clone()); Ok(()) }
            ExprKind::List(elems) => {
                let items = match value {
                    Value::List(items) => items,
                    other => return Err(err(line, format!("cannot destructure {} (type {}) as a list", other.repr(), other.type_name()))),
                };
                if items.len() != elems.len() {
                    return Err(err(line, format!("cannot destructure list of length {} into {} names", items.len(), elems.len())));
                }
                for (sub, item) in elems.iter().zip(items.iter()) {
                    self.bind_pattern(sub, item, line)?;
                }
                Ok(())
            }
            _ => Err(err(line, "invalid destructuring pattern")),
        }
    }
    fn exec_assign(&mut self, target: &Expr, op: AssignOp, value_expr: &Expr, line: usize) -> IResult<()> {
        let new_value = self.eval(value_expr)?;
        if self.pending_flow.is_some() { return Ok(()); }
        if let ExprKind::List(_) = &target.kind {
            return self.bind_pattern(target, &new_value, line);
        }        if let ExprKind::Var(name) = &target.kind {
            let computed = match op.binary() {
                None => new_value,
                Some(bop) => {
                    let old = self.lookup(name, line)?;
                    apply_binary(bop, &old, &new_value, line)?
                }
            };
            self.assign_var(name, computed);
            return Ok(());
        }
        let Some((root, segments)) = self.place_parts(target)? else {
            return Err(err(line, "invalid assignment target"));
        };
        if self.pending_flow.is_some() { return Ok(()); }
        if segments.is_empty() { return Err(err(line, "invalid assignment target")); }
        let computed = match op.binary() {
            None => new_value,
            Some(bop) => {
                let old = self.read_place(&root, &segments, line)?;
                if self.pending_flow.is_some() { return Ok(()); }
                apply_binary(bop, &old, &new_value, line)?
            }
        };
        let last = segments.len() - 1;
        let parent = self.place_mut(&root, &segments[..last], line)?;
        set_final(parent, &segments[last], computed, line)
    }

    // ---- evaluation -----------------------------------------------------

    fn eval(&mut self, expr: &Expr) -> IResult<Value> {
        // Once control flow is pending (from a match block arm), further
        // evaluation is a no-op returning none; enclosing expressions
        // bail out explicitly and statements take the pending flow.
        if self.pending_flow.is_some() { return Ok(Value::None); }
        self.eval_inner(expr)
    }

    fn eval_inner(&mut self, expr: &Expr) -> IResult<Value> {
        match &expr.kind {
            ExprKind::NoneLit => Ok(Value::None),
            ExprKind::BoolLit(b) => Ok(Value::Bool(*b)),
            ExprKind::NumberLit(n) => Ok(Value::Number(*n)),
            ExprKind::StrLit(s) => Ok(Value::str(s.clone())),
            ExprKind::Var(name) => self.lookup(name, expr.line),
            ExprKind::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(item)?);
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                }
                Ok(Value::list(values))
            }
            ExprKind::Map(pairs) => {
                let mut built: Vec<(Value, Value)> = Vec::new();
                for (k, v) in pairs {
                    let key = self.eval(k)?;
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                    check_map_key(&key, expr.line)?;
                    let value = self.eval(v)?;
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                    map_insert(&mut built, key, value);
                }
                Ok(Value::map(built))
            }
            ExprKind::Function { name, params, body } => {
                let func = FunctionVal {
                    name: name.clone(),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured: self.snapshot_captured(),
                };
                Ok(Value::Function(Rc::new(func)))
            }
            ExprKind::IfExpr { cond, then_expr, else_expr } => {
                let cond_value = self.eval(cond)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                if cond_value.truthy() { self.eval(then_expr) } else { self.eval(else_expr) }
            }
            ExprKind::Construct { head, fields } => self.eval_construct(head, fields, expr.line),
            ExprKind::Match { scrutinee, arms } => self.eval_match(scrutinee, arms, expr.line),
            ExprKind::Get(obj, name) => {
                let base = self.eval(obj)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                get_attribute(&base, name, expr.line)
            }
            ExprKind::Unary(op, operand) => {
                let v = self.eval(operand)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                Ok(apply_unary(*op, &v, expr.line)?)
            }
            ExprKind::Binary(op, left, right) => {
                match op {
                    BinaryOp::And => {
                        let l = self.eval(left)?;
                        if self.pending_flow.is_some() { return Ok(Value::None); }
                        if !l.truthy() { return Ok(Value::Bool(false)); }
                        return Ok(Value::Bool(self.eval(right)?.truthy()));
                    }
                    BinaryOp::Or => {
                        let l = self.eval(left)?;
                        if self.pending_flow.is_some() { return Ok(Value::None); }
                        if l.truthy() { return Ok(Value::Bool(true)); }
                        return Ok(Value::Bool(self.eval(right)?.truthy()));
                    }
                    _ => {
                        let l = self.eval(left)?;
                        if self.pending_flow.is_some() { return Ok(Value::None); }
                        let r = self.eval(right)?;
                        if self.pending_flow.is_some() { return Ok(Value::None); }
                        apply_binary(*op, &l, &r, expr.line)
                    }
                }
            }
            ExprKind::Index(obj, idx) => {
                let base = self.eval(obj)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                let key = self.eval(idx)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                index_value(&base, &key, expr.line)
            }
            ExprKind::Slice { object, start, stop, step } => {
                let base = self.eval(object)?;
                let start = match start { Some(e) => Some(self.eval(e)?), None => None };
                let stop = match stop { Some(e) => Some(self.eval(e)?), None => None };
                let step = match step { Some(e) => Some(self.eval(e)?), None => None };
                if self.pending_flow.is_some() { return Ok(Value::None); }
                index_slice(&base, start.as_ref(), stop.as_ref(), step.as_ref(), expr.line)
            }
            ExprKind::Call(callee, arg_exprs) => {
                if let ExprKind::Get(receiver, name) = &callee.kind {
                    return self.eval_method_call(receiver, name, arg_exprs, expr.line);
                }
                let func = self.eval(callee)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                let mut args = Vec::with_capacity(arg_exprs.len());
                for arg in arg_exprs {
                    args.push(self.eval(arg)?);
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                }
                self.call_value(&func, args, expr.line)
            }
        }
    }

    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[Expr], line: usize) -> IResult<Value> {
        let mut args = Vec::with_capacity(arg_exprs.len());
        for arg in arg_exprs {
            args.push(self.eval(arg)?);
            if self.pending_flow.is_some() { return Ok(Value::None); }
        }
        if method == "sort" {
            return self.eval_sort_call(receiver, args, line);
        }
        // copy() is accepted on any value by value, and enum type/value
        // receivers are read by value too (variant reads are not places):
        // evaluate the receiver once and dispatch on the owned value.
        let by_value = method == "copy" || match receiver_root_name(receiver) {
            Some(root) => matches!(self.lookup(&root, line), Ok(Value::EnumType(_) | Value::EnumValue(_))),
            None => false,
        };
        if by_value {
            let mut owned = self.eval(receiver)?;
            if self.pending_flow.is_some() { return Ok(Value::None); }
            return call_method_on_value(&mut owned, method, &args, line);
        }
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                if self.pending_flow.is_some() { return Ok(Value::None); }
                // Mutate the actual binding in place; each level path-copies via Rc::make_mut.
                let target = self.place_mut(&root, &segments, line)?;
                return call_method_on_value(target, method, &args, line);
            }
        }
        let mut owned = self.eval(receiver)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
        call_method_on_value(&mut owned, method, &args, line)
    }

    /// `list.sort()` / `list.sort(key_function)`: stable, in place, returns `none`.
    /// Handled here (not in the free-function method dispatch) because calling a
    /// user-supplied key function needs the interpreter.
    fn eval_sort_call(&mut self, receiver: &Expr, args: Vec<Value>, line: usize) -> IResult<Value> {
        arity("sort()", &args, &[0, 1], line)?;
        let base = self.eval(receiver)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err(line, format!("sort() must be called on a list, got {}", other.type_name()))),
        };

        let mut keys: Vec<Value> = Vec::with_capacity(items.len());
        if args.is_empty() {
            keys.extend(items.iter().cloned());
        } else {
            for item in &items {
                keys.push(self.call_value(&args[0], vec![item.clone()], line)?);
            }
        }
        // Keys must be mutually comparable in our ordering (all numbers or all strings);
        // checking up front lets the sort comparator stay infallible.
        if !keys.is_empty()
            && !keys.iter().all(|k| matches!(k, Value::Number(_)))
            && !keys.iter().all(|k| matches!(k, Value::Str(_)))
        {
            return Err(err(line, "sort() keys must be all numbers or all strings"));
        }
        if keys.iter().any(|k| matches!(k, Value::Number(n) if n.is_nan())) {
            return Err(err(line, "cannot compare NaN"));
        }

        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|a, b| {
            let ord = compare_values(&keys[*a], &keys[*b], 0).unwrap_or(Ordering::Equal);
            ord.then_with(|| a.cmp(b))
        });
        let sorted: Vec<Value> = order.iter().map(|i| items[*i].clone()).collect();

        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                let target = self.place_mut(&root, &segments, line)?;
                *target.make_list_mut().map_err(|e| err(line, e))? = sorted;
                return Ok(Value::None);
            }
        }
        let mut owned = base;
        *owned.make_list_mut().map_err(|e| err(line, e))? = sorted;
        Ok(Value::None)
    }

    /// Evaluate a dotted head path (`a.b.c`) with ordinary lookup rules:
    /// a variable lookup followed by attribute reads.
    fn eval_head_path(&mut self, head: &[String], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(&head[0], line)?;
        for seg in &head[1..] {
            cur = get_attribute(&cur, seg, line)?;
        }
        Ok(cur)
    }

    fn construct_enum_variant(&mut self, decl: &Rc<EnumTypeVal>, variant_name: &str, fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        let vdecl = match decl.variant(variant_name) {
            Some(v) => v.clone(),
            None => return Err(err(line, format!("enum {} has no variant '{}'", decl.name, variant_name))),
        };
        // Field initializers are evaluated left-to-right in source order;
        // each must name a declared field exactly once.
        let mut provided: Vec<(String, Value)> = Vec::new();
        for (fname, fexpr) in fields {
            let value = self.eval(fexpr)?;
            if self.pending_flow.is_some() { return Ok(Value::None); }
            if !vdecl.fields.contains(fname) {
                return Err(err(line, format!("variant {}.{} has no field '{}'", decl.name, variant_name, fname)));
            }
            if provided.iter().any(|(n, _)| n == fname) {
                return Err(err(line, format!("duplicate field '{}' in variant {}.{}", fname, decl.name, variant_name)));
            }
            provided.push((fname.clone(), value));
        }
        for f in &vdecl.fields {
            if !provided.iter().any(|(n, _)| n == f) {
                return Err(err(line, format!("missing field '{}' for variant {}.{}", f, decl.name, variant_name)));
            }
        }
        // Stored in declaration order regardless of source order.
        let ordered: Vec<(String, Value)> = vdecl.fields.iter().map(|f| {
            let v = provided.iter().find(|(n, _)| n == f).expect("missing checked above");
            (f.clone(), v.1.clone())
        }).collect();
        Ok(Value::EnumValue(Rc::new(EnumVal { enum_type: decl.clone(), variant: variant_name.to_string(), fields: ordered })))
    }

    fn eval_construct(&mut self, head: &[String], fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        if head.len() >= 2 {
            let variant = &head[head.len() - 1];
            // The path before the variant name is evaluated first.
            let prefix = self.eval_head_path(&head[..head.len() - 1], line)?;
            match &prefix {
                Value::EnumType(decl) => {
                    let decl = decl.clone();
                    return self.construct_enum_variant(&decl, variant, fields, line);
                }
                Value::RecordType(rt) => {
                    return Err(err(line, format!("record type {} has no variants", rt.name)));
                }
                _ => {}
            }
        }
        // Otherwise the whole head is evaluated as an ordinary expression
        // and must yield a record type value (a separate feature, spec
        // 4.10); an enum type value names the missing variant instead.
        let whole = self.eval_head_path(head, line)?;
        match &whole {
            Value::EnumType(decl) => {
                let first = decl.variants.first().map(|v| v.name.as_str()).unwrap_or("Variant");
                Err(err(line, format!("enum type {} requires a variant name (write {}.{} {{ ... }})", decl.name, decl.name, first)))
            }
            other => Err(err(line, format!("cannot construct record from {} (type {})", other.repr(), other.type_name()))),
        }
    }

    fn resolve_pattern(&mut self, pattern: &Pattern, line: usize) -> IResult<ResolvedPattern> {
        match pattern {
            Pattern::Wildcard => Ok(ResolvedPattern::Wildcard),
            Pattern::Binding(name) => Ok(ResolvedPattern::Binding(name.clone())),
            Pattern::NoneLit => Ok(ResolvedPattern::Literal(Value::None)),
            Pattern::BoolLit(b) => Ok(ResolvedPattern::Literal(Value::Bool(*b))),
            Pattern::NumberLit(n) => Ok(ResolvedPattern::Literal(Value::Number(*n))),
            Pattern::StrLit(s) => Ok(ResolvedPattern::Literal(Value::str(s.clone()))),
            Pattern::Variant { head, variant, fields } => {
                let prefix = self.eval_head_path(head, line)?;
                let decl = match prefix {
                    Value::EnumType(d) => d,
                    other => return Err(err(line, format!("variant pattern requires an enum type value, got {} (type {})", other.repr(), other.type_name()))),
                };
                let vdecl = match decl.variant(variant) {
                    Some(v) => v.clone(),
                    None => return Err(err(line, format!("enum {} has no variant '{}'", decl.name, variant))),
                };
                for (fname, _) in fields {
                    if !vdecl.fields.contains(fname) {
                        return Err(err(line, format!("variant {}.{} has no field '{}'", decl.name, variant, fname)));
                    }
                }
                let mut resolved_fields = Vec::with_capacity(fields.len());
                for (fname, sub) in fields {
                    resolved_fields.push((fname.clone(), self.resolve_pattern(sub, line)?));
                }
                Ok(ResolvedPattern::Variant { enum_type: decl, variant: variant.clone(), fields: resolved_fields })
            }
        }
    }

    fn eval_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], line: usize) -> IResult<Value> {
        // The scrutinee is evaluated once, first.
        let scrut = self.eval(scrutinee)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
        // Every variant pattern head is resolved, left to right, before
        // any arm is tested; head errors win over a matching earlier arm.
        let mut resolved: Vec<ResolvedPattern> = Vec::with_capacity(arms.len());
        for arm in arms {
            resolved.push(self.resolve_pattern(&arm.pattern, line)?);
        }
        for (arm, pat) in arms.iter().zip(resolved.iter()) {
            let mut bindings: Vec<(String, Value)> = Vec::new();
            if !match_resolved(pat, &scrut, &mut bindings) { continue; }
            // Bindings are assigned when the pattern matches, before the
            // guard and body; they stay assigned if the guard fails.
            for (name, value) in bindings {
                self.assign_var(&name, value);
            }
            let guard_ok = match &arm.guard {
                None => true,
                Some(guard) => {
                    let gv = self.eval(guard)?;
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                    gv.truthy()
                }
            };
            if !guard_ok { continue; }
            return match &arm.body {
                MatchBody::Expr(e) => self.eval(e),
                MatchBody::Block(stmts) => match self.exec_block(stmts)? {
                    Flow::Normal => Ok(Value::None),
                    flow => {
                        self.pending_flow = Some(flow);
                        Ok(Value::None)
                    }
                },
            };
        }
        Err(err(line, format!("no match for value {}", scrut.repr())))
    }
    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                if args.len() != f.params.len() {
                    let name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                    return Err(err(line, format!("function '{}' expects {} argument(s), got {}", name, f.params.len(), args.len())));
                }
                let f = f.clone();
                let mut frame = Frame { locals: HashMap::new(), captured: f.captured.clone() };
                // Bind the function's own name so (nested) recursion finds it without
                // storing a self-reference inside the function value (which would cycle).
                if let Some(name) = &f.name {
                    frame.locals.insert(name.clone(), Value::Function(f.clone()));
                }
                for (param, arg) in f.params.iter().zip(args) {
                    frame.locals.insert(param.clone(), arg);
                }
                self.frames.push(frame);
                let result = self.exec_block(&f.body);
                self.frames.pop();
                match result? {
                    Flow::Normal => Ok(Value::None),
                    Flow::Return(v) => Ok(v),
                    Flow::Break => Err(err(line, "'break' outside a loop")),
                    Flow::Continue => Err(err(line, "'continue' outside a loop")),
                }
            }
            Value::Builtin(name) => call_builtin(&name.clone(), &args, line, &self.script_args),
            other => Err(err(line, format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }
}

enum ResolvedPattern {
    Wildcard,
    Binding(String),
    Literal(Value),
    Variant { enum_type: Rc<EnumTypeVal>, variant: String, fields: Vec<(String, ResolvedPattern)> },
}

/// Test a resolved pattern against a value, collecting bindings in
/// pattern order. Bindings are only assigned by the caller when the
/// whole pattern matches.
fn match_resolved(pattern: &ResolvedPattern, value: &Value, out: &mut Vec<(String, Value)>) -> bool {
    match pattern {
        ResolvedPattern::Wildcard => true,
        ResolvedPattern::Binding(name) => {
            out.push((name.clone(), value.clone()));
            true
        }
        ResolvedPattern::Literal(lit) => lit == value,
        ResolvedPattern::Variant { enum_type, variant, fields } => {
            let Value::EnumValue(ev) = value else { return false };
            if !Rc::ptr_eq(&ev.enum_type, enum_type) || ev.variant != *variant { return false; }
            for (fname, sub) in fields {
                let Some(fv) = ev.field_value(fname) else { return false };
                if !match_resolved(sub, fv, out) { return false; }
            }
            true
        }
    }
}

fn enum_cannot_access(field: &str, enum_name: &str, line: usize) -> celeris_core::RuntimeError {
    err(line, format!("cannot access '.{}' on enum {} (match the value to extract its fields)", field, enum_name))
}

/// Attribute read semantics (spec 5.5): a map key, a nullary variant on an
/// enum type value, or an error for enum values and other types.
fn get_attribute(base: &Value, name: &str, line: usize) -> IResult<Value> {
    match base {
        Value::Map(pairs) => match map_get(pairs, &Value::str(name.to_string())) {
            Some(v) => Ok(v.clone()),
            None => Err(err(line, format!("key not found: {:?}", name))),
        },
        Value::EnumType(decl) => match decl.variant(name) {
            Some(v) if v.fields.is_empty() => Ok(Value::EnumValue(Rc::new(EnumVal {
                enum_type: decl.clone(),
                variant: name.to_string(),
                fields: Vec::new(),
            }))),
            Some(_) => Err(err(line, format!("variant {}.{} has fields; construct it with {}.{} {{ ... }}", decl.name, name, decl.name, name))),
            None => Err(err(line, format!("enum {} has no variant '{}'", decl.name, name))),
        },
        Value::EnumValue(ev) => Err(enum_cannot_access(name, &ev.enum_type.name, line)),
        other => Err(err(line, format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
    }
}

fn receiver_root_name(expr: &Expr) -> Option<String> {
    let mut cur = expr;
    loop {
        match &cur.kind {
            ExprKind::Var(name) => return Some(name.clone()),
            ExprKind::Index(object, _) | ExprKind::Get(object, _) => cur = object,
            _ => return None,
        }
    }
}
fn short(v: &Value) -> String {
    let s = v.repr();
    if s.chars().count() > 40 { format!("{}...", s.chars().take(40).collect::<String>()) } else { s }
}

/// Descend one segment into a uniquely-owned container, path-copying with `Rc::make_mut`.
fn descend_mut<'a>(cur: &'a mut Value, seg: &Segment, line: usize) -> IResult<&'a mut Value> {
    match seg {
        Segment::Index(key) => match cur {
            Value::List(_) => {
                let items = cur.make_list_mut().map_err(|e| err(line, e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items.get_mut(pos).ok_or_else(|| err(line, "index out of bounds"))
            }
            Value::Map(_) => {
                check_map_key(key, line)?;
                let pairs = cur.make_map_mut().map_err(|e| err(line, e))?;
                let pos = map_position(pairs, key).ok_or_else(|| err(line, format!("key not found: {}", key.repr())))?;
                Ok(&mut pairs[pos].1)
            }
            Value::Str(_) => Err(err(line, "cannot mutate through a string index (strings are immutable)")),
            other => Err(err(line, format!("cannot index {} (type {})", other.repr(), other.type_name()))),
        },
        Segment::Key(name) => match cur {
            Value::Map(_) => {
                let pairs = cur.make_map_mut().map_err(|e| err(line, e))?;
                let key = Value::str(name.clone());
                let pos = map_position(pairs, &key).ok_or_else(|| err(line, format!("key not found: {:?}", name)))?;
                Ok(&mut pairs[pos].1)
            }
            Value::EnumValue(ev) => Err(enum_cannot_access(name, &ev.enum_type.name, line)),
            other => Err(err(line, format!("cannot access '.{}' on {}", name, other.type_name()))),
        },
    }
}

fn set_final(parent: &mut Value, seg: &Segment, value: Value, line: usize) -> IResult<()> {
    match seg {
        Segment::Index(key) => match parent {
            Value::List(_) => {
                let items = parent.make_list_mut().map_err(|e| err(line, e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items[pos] = value;
                Ok(())
            }
            Value::Map(_) => {
                check_map_key(key, line)?;
                let pairs = parent.make_map_mut().map_err(|e| err(line, e))?;
                map_insert(pairs, key.clone(), value);
                Ok(())
            }
            Value::Str(_) => Err(err(line, "strings are immutable: cannot assign to a string index")),
            other => Err(err(line, format!("cannot assign index on {} (type {})", other.repr(), other.type_name()))),
        },
        Segment::Key(name) => match parent {
            Value::Map(_) => {
                let pairs = parent.make_map_mut().map_err(|e| err(line, e))?;
                map_insert(pairs, Value::str(name.clone()), value);
                Ok(())
            }
            Value::EnumValue(ev) => Err(err(line, format!("cannot assign '.{}' on {} (enum values are immutable; construct a new value)", name, ev.enum_type.name))),
            other => Err(err(line, format!("cannot assign '.{}' on {}", name, other.type_name()))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeris_core::{lexer, parser, RuntimeError};

    fn run_source(source: &str) -> IResult<Option<Value>> {
        let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let mut interp = Interpreter::new();
        interp.run_repl(&stmts)
    }

    #[test]
    fn caller_locals_are_not_visible_in_callee() {
        let err = run_source(
            "function helper() { return x }\nfunction outer() {\n  x = 41\n  return helper()\n}\nouter()",
        )
        .unwrap_err();
        assert!(err.msg.contains("undefined variable 'x'"), "{}", err.msg);
    }

    #[test]
    fn closure_does_not_capture_caller_locals() {
        let err = run_source(
            "function make() { return () => x }\nfunction caller() {\n  x = 7\n  return make()()\n}\ncaller()",
        )
        .unwrap_err();
        assert!(err.msg.contains("undefined variable 'x'"), "{}", err.msg);
    }

    #[test]
    fn lexical_closure_capture_still_works() {
        let value = run_source(
            "function make() {\n  n = 10\n  return (d) => n + d\n}\nmake()(5)",
        )
        .unwrap()
        .expect("value");
        assert!(matches!(value, Value::Number(n) if n == 15.0), "{}", value.repr());
    }

    #[test]
    fn globals_are_visible_inside_functions() {
        let value = run_source("g = 3\nfunction f() { return g }\nf()").unwrap().expect("value");
        assert!(matches!(value, Value::Number(n) if n == 3.0), "{}", value.repr());
    }

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg.contains("cannot compare NaN"), "{}", err.msg);
    }
}
