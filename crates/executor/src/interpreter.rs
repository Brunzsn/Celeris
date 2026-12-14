use celeris_core::ast::*;
use celeris_core::error::{err, IResult, RuntimeError};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, FunctionVal, Value};
use celeris_stdlib::{call_builtin, call_method_on_value, is_builtin};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

enum Flow { Normal, Break, Continue, Return(Value) }

struct Frame {
    // Function-wide local slots (SPEC 6.4): every statically bound name is
    // present from frame entry; None is an uninitialized slot.
    locals: HashMap<String, Option<Value>>,
    // By-value snapshot taken at `fn` definition time (clone of the visible locals).
    captured: HashMap<String, Value>,
    // Captured names suppressed because an outer local was uninitialized at
    // definition time; reading one is the uninitialized-local error.
    captured_uninitialized: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Local,
    LocalUninitialized,
    Captured,
    CapturedUninitialized,
    Global,
    BuiltinOnly,
    Undefined,
}

fn uninitialized_error(line: usize, name: &str) -> RuntimeError {
    err(line, format!("local variable '{}' is used before assignment", name))
}

fn captured_mutation_error(line: usize, name: &str) -> RuntimeError {
    err(line, format!("cannot mutate captured binding '{}' (captured by value; use a cell)", name))
}

fn collect_pattern_bindings(pattern: &Expr, bound: &mut HashSet<String>) {
    match &pattern.kind {
        ExprKind::Var(name) => {
            bound.insert(name.clone());
        }
        ExprKind::List(items) => {
            for item in items {
                collect_pattern_bindings(item, bound);
            }
        }
        _ => {}
    }
}

fn collect_block_bindings(stmts: &[Stmt], bound: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Assign { target, op, .. } => match &target.kind {
                ExprKind::Var(name) => {
                    bound.insert(name.clone());
                }
                ExprKind::List(_) if *op == AssignOp::Set => collect_pattern_bindings(target, bound),
                _ => {}
            },
            StmtKind::If { then_body, else_body, .. } => {
                collect_block_bindings(then_body, bound);
                collect_block_bindings(else_body, bound);
            }
            StmtKind::While { body, .. } => collect_block_bindings(body, bound),
            StmtKind::For { pattern, body, .. } => {
                collect_pattern_bindings(pattern, bound);
                collect_block_bindings(body, bound);
            }
            StmtKind::FnDef { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::Expr(_) | StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue => {}
        }
    }
}

/// Statically determine every local name of a function (SPEC 6.4): parameters,
/// the function's own name, and every name bound anywhere in the body by a
/// bare or compound assignment, destructuring assignment, for pattern, or
/// nested function definition, recursively through nested blocks and loops.
/// Names bound inside a nested function body belong to that nested function.
fn collect_function_locals(name: Option<&str>, params: &[String], body: &[Stmt]) -> HashSet<String> {
    let mut locals = HashSet::new();
    if let Some(name) = name {
        locals.insert(name.to_string());
    }
    locals.extend(params.iter().cloned());
    collect_block_bindings(body, &mut locals);
    locals
}

#[derive(Clone)]
enum Segment { Index(Value), Key(String) }

pub struct Interpreter {
    globals: HashMap<String, Value>,
    frames: Vec<Frame>,
    script_args: Vec<String>,
}

impl Default for Interpreter { fn default() -> Self { Self::new() } }

impl Interpreter {
    pub fn new() -> Self { Interpreter { globals: HashMap::new(), frames: Vec::new(), script_args: Vec::new() } }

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
                last = Some(self.eval(expr)?);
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
        // Lookup order (SPEC 6.4): current frame local slot (error if
        // uninitialized), then captured snapshot, then module globals, then
        // builtins. Caller frames are never consulted.
        if let Some(frame) = self.frames.last() {
            if let Some(slot) = frame.locals.get(name) {
                return match slot {
                    Some(v) => Ok(v.clone()),
                    None => Err(uninitialized_error(line, name)),
                };
            }
            if let Some(v) = frame.captured.get(name) { return Ok(v.clone()); }
            if frame.captured_uninitialized.contains(name) {
                return Err(uninitialized_error(line, name));
            }
        }
        if let Some(v) = self.globals.get(name) { return Ok(v.clone()); }
        if is_builtin(name) { return Ok(Value::Builtin(name.to_string())); }
        Err(err(line, format!("undefined variable '{}'", name)))
    }

    fn root_kind(&self, name: &str) -> RootKind {
        if let Some(frame) = self.frames.last() {
            if let Some(slot) = frame.locals.get(name) {
                return if slot.is_some() { RootKind::Local } else { RootKind::LocalUninitialized };
            }
            if frame.captured.contains_key(name) { return RootKind::Captured; }
            if frame.captured_uninitialized.contains(name) { return RootKind::CapturedUninitialized; }
        }
        if self.globals.contains_key(name) { return RootKind::Global; }
        if is_builtin(name) { return RootKind::BuiltinOnly; }
        RootKind::Undefined
    }

    // By-value snapshot at definition time (SPEC 6.4): current captured
    // entries plus initialized locals; any local slot shadows a same-named
    // captured entry, and uninitialized locals suppress theirs. Globals are
    // not copied and caller frames are never included.
    fn snapshot_captured(&self) -> (HashMap<String, Value>, HashSet<String>) {
        let Some(frame) = self.frames.last() else { return (HashMap::new(), HashSet::new()); };
        let mut captured = frame.captured.clone();
        let mut uninitialized = frame.captured_uninitialized.clone();
        for (name, slot) in &frame.locals {
            captured.remove(name);
            match slot {
                Some(v) => {
                    captured.insert(name.clone(), v.clone());
                    uninitialized.remove(name);
                }
                None => {
                    uninitialized.insert(name.clone());
                }
            }
        }
        (captured, uninitialized)
    }

    // Bare assignment (SPEC 6.4): local slot in a function, global at top level.
    fn assign_var(&mut self, name: &str, value: Value) {
        if let Some(frame) = self.frames.last_mut() {
            frame.locals.insert(name.to_string(), Some(value));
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
            StmtKind::Expr(expr) => { self.eval(expr)?; Ok(Flow::Normal) }
            StmtKind::Assign { target, op, value } => { self.exec_assign(target, *op, value, stmt.line)?; Ok(Flow::Normal) }
            StmtKind::If { cond, then_body, else_body } => {
                if self.eval(cond)?.truthy() { self.exec_block(then_body) } else { self.exec_block(else_body) }
            }
            StmtKind::While { cond, body } => {
                loop {
                    if !self.eval(cond)?.truthy() { break; }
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
                let (captured, captured_uninitialized) = self.snapshot_captured();
                let func = FunctionVal {
                    name: Some(name.clone()),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured,
                    captured_uninitialized,
                };
                self.assign_var(name, Value::Function(Rc::new(func)));
                Ok(Flow::Normal)
            }
            StmtKind::Return(expr) => {
                let value = match expr { Some(e) => self.eval(e)?, None => Value::None };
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
        // Resolve the root binding (SPEC 6.5 step 5): an initialized local
        // or a module global is a mutable place; a captured binding is
        // read-only; an uninitialized local is an error; a builtin-only or
        // undefined root is not a place at all.
        let mut cur: &mut Value = match self.root_kind(root) {
            RootKind::Local => {
                let frame = self.frames.last_mut().ok_or_else(|| err(line, format!("undefined variable '{}'", root)))?;
                match frame.locals.get_mut(root) {
                    Some(Some(v)) => v,
                    Some(None) => return Err(uninitialized_error(line, root)),
                    None => return Err(err(line, format!("undefined variable '{}'", root))),
                }
            }
            RootKind::LocalUninitialized | RootKind::CapturedUninitialized => return Err(uninitialized_error(line, root)),
            RootKind::Captured => return Err(captured_mutation_error(line, root)),
            RootKind::Global => match self.globals.get_mut(root) {
                Some(v) => v,
                None => return Err(err(line, format!("undefined variable '{}'", root))),
            },
            RootKind::BuiltinOnly | RootKind::Undefined => return Err(err(line, format!("undefined variable '{}'", root))),
        };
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
                Segment::Key(k) => index_value(&cur, &Value::str(k.clone()), line)?,
            };
        }
        Ok(cur)
    }

    // Read a place receiver by value with normal expression Get/Index
    // semantics, reusing already-evaluated segments (no re-evaluation).
    fn read_place_by_value(&self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = match seg {
                Segment::Index(v) => index_value(&cur, v, line)?,
                Segment::Key(k) => match &cur {
                    Value::Map(pairs) => match map_get(pairs, &Value::str(k.clone())) {
                        Some(v) => v.clone(),
                        None => return Err(err(line, format!("key not found: {:?}", k))),
                    },
                    other => return Err(err(line, format!("{} has no attribute '{}' (methods must be called)", other.type_name(), k))),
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
        if segments.is_empty() { return Err(err(line, "invalid assignment target")); }
        // A builtin-only root is not a mutable place (SPEC 6.5), even for
        // the read half of a compound assignment.
        if op.binary().is_some() && self.root_kind(&root) == RootKind::BuiltinOnly {
            return Err(err(line, format!("undefined variable '{}'", root)));
        }
        let computed = match op.binary() {
            None => new_value,
            Some(bop) => {
                let old = self.read_place(&root, &segments, line)?;
                apply_binary(bop, &old, &new_value, line)?
            }
        };
        let last = segments.len() - 1;
        let parent = self.place_mut(&root, &segments[..last], line)?;
        set_final(parent, &segments[last], computed, line)
    }

    // ---- evaluation -----------------------------------------------------

    fn eval(&mut self, expr: &Expr) -> IResult<Value> {
        match &expr.kind {
            ExprKind::NoneLit => Ok(Value::None),
            ExprKind::BoolLit(b) => Ok(Value::Bool(*b)),
            ExprKind::NumberLit(n) => Ok(Value::Number(*n)),
            ExprKind::StrLit(s) => Ok(Value::str(s.clone())),
            ExprKind::Var(name) => self.lookup(name, expr.line),
            ExprKind::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items { values.push(self.eval(item)?); }
                Ok(Value::list(values))
            }
            ExprKind::Map(pairs) => {
                let mut built: Vec<(Value, Value)> = Vec::new();
                for (k, v) in pairs {
                    let key = self.eval(k)?;
                    let value = self.eval(v)?;
                    map_insert(&mut built, key, value);
                }
                Ok(Value::map(built))
            }
            ExprKind::Function { name, params, body } => {
                let (captured, captured_uninitialized) = self.snapshot_captured();
                let func = FunctionVal {
                    name: name.clone(),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured,
                    captured_uninitialized,
                };
                Ok(Value::Function(Rc::new(func)))
            }
            ExprKind::IfExpr { cond, then_expr, else_expr } => {
                if self.eval(cond)?.truthy() { self.eval(then_expr) } else { self.eval(else_expr) }
            }
            ExprKind::Get(obj, name) => {
                let base = self.eval(obj)?;
                match &base {
                    Value::Map(pairs) => match map_get(pairs, &Value::str(name.clone())) {
                        Some(v) => Ok(v.clone()),
                        None => Err(err(expr.line, format!("key not found: {:?}", name))),
                    },
                    other => Err(err(expr.line, format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
                }
            }
            ExprKind::Unary(op, operand) => {
                let v = self.eval(operand)?;
                Ok(apply_unary(*op, &v, expr.line)?)
            }
            ExprKind::Binary(op, left, right) => {
                match op {
                    BinaryOp::And => {
                        if !self.eval(left)?.truthy() { return Ok(Value::Bool(false)); }
                        return Ok(Value::Bool(self.eval(right)?.truthy()));
                    }
                    BinaryOp::Or => {
                        if self.eval(left)?.truthy() { return Ok(Value::Bool(true)); }
                        return Ok(Value::Bool(self.eval(right)?.truthy()));
                    }
                    _ => {
                        let l = self.eval(left)?;
                        let r = self.eval(right)?;
                        apply_binary(*op, &l, &r, expr.line)
                    }
                }
            }
            ExprKind::Index(obj, idx) => {
                let base = self.eval(obj)?;
                let key = self.eval(idx)?;
                index_value(&base, &key, expr.line)
            }
            ExprKind::Slice { object, start, stop, step } => {
                let base = self.eval(object)?;
                let start = match start { Some(e) => Some(self.eval(e)?), None => None };
                let stop = match stop { Some(e) => Some(self.eval(e)?), None => None };
                let step = match step { Some(e) => Some(self.eval(e)?), None => None };
                index_slice(&base, start.as_ref(), stop.as_ref(), step.as_ref(), expr.line)
            }
            ExprKind::Call(callee, arg_exprs) => {
                if let ExprKind::Get(receiver, name) = &callee.kind {
                    return self.eval_method_call(receiver, name, arg_exprs, expr.line);
                }
                let func = self.eval(callee)?;
                let mut args = Vec::with_capacity(arg_exprs.len());
                for arg in arg_exprs { args.push(self.eval(arg)?); }
                self.call_value(&func, args, expr.line)
            }
        }
    }

    // Mutating methods of copy-on-write containers. Shared-handle values
    // (future cells/host values) are deliberately not listed: their methods
    // act on the shared interior through the cloned handle, even when the
    // binding is captured.
    // Mutating method names regardless of receiver type, used to reject
    // mutating calls on a builtin-only root (an unbound builtin is not a
    // mutable place, SPEC 6.5, so such a call reports the root undefined).
    fn is_mutating_method_name(method: &str) -> bool {
        matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear" | "set" | "sort")
    }

    fn is_mutating_method(receiver: &Value, method: &str) -> bool {
        match receiver {
            Value::List(_) => matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear"),
            Value::Map(_) => matches!(method, "pop" | "remove" | "set" | "clear"),
            _ => false,
        }
    }

    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[Expr], line: usize) -> IResult<Value> {
        let mut args = Vec::with_capacity(arg_exprs.len());
        for arg in arg_exprs { args.push(self.eval(arg)?); }
        if method == "sort" {
            return self.eval_sort_call(receiver, args, line);
        }
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                let kind = self.root_kind(&root);
                if kind == RootKind::BuiltinOnly && Self::is_mutating_method_name(method) {
                    return Err(err(line, format!("undefined variable '{}'", root)));
                }
                let mut receiver_value = self.read_place_by_value(&root, &segments, line)?;
                if !Self::is_mutating_method(&receiver_value, method) {
                    return call_method_on_value(&mut receiver_value, method, &args, line);
                }
                return match kind {
                    RootKind::Captured => Err(captured_mutation_error(line, &root)),
                    RootKind::Local | RootKind::Global => {
                        let target = self.place_mut(&root, &segments, line)?;
                        call_method_on_value(target, method, &args, line)
                    }
                    RootKind::LocalUninitialized | RootKind::CapturedUninitialized => Err(uninitialized_error(line, &root)),
                    RootKind::BuiltinOnly | RootKind::Undefined => Err(err(line, format!("undefined variable '{}'", root))),
                };
            }
        }
        let mut owned = self.eval(receiver)?;
        call_method_on_value(&mut owned, method, &args, line)
    }

    fn sorted_items(&mut self, items: &[Value], args: &[Value], line: usize) -> IResult<Vec<Value>> {
        let mut keys: Vec<Value> = Vec::with_capacity(items.len());
        if args.is_empty() {
            keys.extend(items.iter().cloned());
        } else {
            for item in items {
                keys.push(self.call_value(&args[0], vec![item.clone()], line)?);
            }
        }
        // Keys must be mutually comparable; checking up front keeps the
        // sort comparator infallible.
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
        Ok(order.iter().map(|i| items[*i].clone()).collect())
    }

    // list.sort(): stable, in place through a mutable place, returns none.
    // Handled here because a user-supplied key function needs the interpreter.
    fn eval_sort_call(&mut self, receiver: &Expr, args: Vec<Value>, line: usize) -> IResult<Value> {
        arity("sort()", &args, &[0, 1], line)?;
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                let kind = self.root_kind(&root);
                if kind == RootKind::BuiltinOnly {
                    return Err(err(line, format!("undefined variable '{}'", root)));
                }
                let base = self.read_place_by_value(&root, &segments, line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => return Err(err(line, format!("sort() must be called on a list, got {}", other.type_name()))),
                };
                if kind == RootKind::Captured {
                    return Err(captured_mutation_error(line, &root));
                }
                let sorted = self.sorted_items(&items, &args, line)?;
                let target = self.place_mut(&root, &segments, line)?;
                *target.make_list_mut().map_err(|e| err(line, e))? = sorted;
                return Ok(Value::None);
            }
        }
        let base = self.eval(receiver)?;
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err(line, format!("sort() must be called on a list, got {}", other.type_name()))),
        };
        let sorted = self.sorted_items(&items, &args, line)?;
        let mut owned = base;
        *owned.make_list_mut().map_err(|e| err(line, e))? = sorted;
        Ok(Value::None)
    }

    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                if args.len() != f.params.len() {
                    let name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                    return Err(err(line, format!("function '{}' expects {} argument(s), got {}", name, f.params.len(), args.len())));
                }
                let f = f.clone();
                // Function entry creates every static local slot uninitialized
                // (SPEC 6.4); the function's own name and parameters are then
                // initialized. Binding the own name here lets nested functions
                // recurse without a self-reference inside the function value.
                let mut locals: HashMap<String, Option<Value>> = collect_function_locals(f.name.as_deref(), &f.params, &f.body).into_iter().map(|name| (name, None)).collect();
                if let Some(name) = &f.name {
                    locals.insert(name.clone(), Some(Value::Function(f.clone())));
                }
                for (param, arg) in f.params.iter().zip(args) {
                    locals.insert(param.clone(), Some(arg));
                }
                let frame = Frame { locals, captured: f.captured.clone(), captured_uninitialized: f.captured_uninitialized.clone() };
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

    fn run_value(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing expression value")
    }

    fn assert_number(source: &str, expected: f64) {
        match run_value(source) {
            Value::Number(n) => assert_eq!(n, expected),
            other => panic!("expected number {}, got {}", expected, other.repr()),
        }
    }

    fn assert_bool(source: &str, expected: bool) {
        match run_value(source) {
            Value::Bool(b) => assert_eq!(b, expected),
            other => panic!("expected bool {}, got {}", expected, other.repr()),
        }
    }

    fn assert_repr(source: &str, expected: &str) {
        assert_eq!(run_value(source).repr(), expected);
    }

    fn assert_error(source: &str, expected: &str) {
        let e = run_source(source).unwrap_err();
        assert!(e.msg.contains(expected), "expected error containing {:?}, got {:?}", expected, e.msg);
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

    #[test]
    fn static_local_read_before_assignment_does_not_fall_back_to_global() {
        assert_error(r#"
g = 99
function f() {
  result = g
  g = 1
  return result
}
f()
"#, "local variable 'g' is used before assignment");
        assert_error(r#"
g = 99
function f() {
  if true { result = g }
  g = 1
  return result
}
f()
"#, "local variable 'g' is used before assignment");
    }

    #[test]
    fn bare_assignment_in_function_writes_local_not_global() {
        assert_number(r#"
g = 99
function f() {
  g = 1
  return g
}
f()
"#, 1.0);
        assert_number(r#"
g = 99
function f() {
  g = 1
  return g
}
f()
g
"#, 99.0);
    }

    #[test]
    fn compound_assignment_to_global_name_is_uninitialized_local() {
        assert_error(r#"
x = 100
function f() {
  x += 1
  return x
}
f()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn compound_assignment_updates_initialized_local_and_top_level_global() {
        assert_number(r#"
function f() {
  x = 10
  x += 5
  x *= 2
  return x
}
f()
"#, 30.0);
        assert_number(r#"
x = 10
x += 5
x
"#, 15.0);
    }

    #[test]
    fn parameter_shadows_captured_and_global() {
        assert_number(r#"
x = 100
function outer() {
  x = 10
  function inner(x) { return x }
  return inner(5)
}
outer()
"#, 5.0);
    }

    #[test]
    fn local_assignment_shadows_captured_without_changing_outer() {
        assert_repr(r#"
function outer() {
  x = 10
  function inner() {
    x = 20
    return x
  }
  y = inner()
  return [y, x]
}
outer()
"#, "[20, 10]");
    }

    #[test]
    fn uninitialized_local_shadows_captured_value() {
        assert_error(r#"
function grand() {
  x = 7
  function mid() {
    result = x
    x = 20
    return result
  }
  return mid()
}
grand()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn captured_value_shadows_global() {
        assert_number(r#"
v = 99
function outer() {
  v = 10
  function inner() { return v }
  return inner()
}
outer()
"#, 10.0);
    }

    #[test]
    fn closure_snapshot_ignores_later_reassignment() {
        assert_number(r#"
function make() {
  n = 10
  f = () => n
  n = 99
  return f()
}
make()
"#, 10.0);
    }

    #[test]
    fn closure_snapshot_is_cow_isolated_from_later_mutation() {
        assert_repr(r#"
function make() {
  xs = [1, 2]
  f = () => xs
  xs.append(3)
  xs[0] = 99
  return f()
}
make()
"#, "[1, 2]");
    }

    #[test]
    fn closure_captures_each_loop_iteration_by_value() {
        assert_repr(r#"
function make() {
  fs = []
  for x in [1, 2, 3] { fs.append(() => x) }
  return [fs[0](), fs[1](), fs[2]()]
}
make()
"#, "[1, 2, 3]");
    }

    #[test]
    fn uninitialized_outer_local_suppresses_capture() {
        assert_error(r#"
function outer() {
  function inner() { return y }
  y = 42
  return inner()
}
outer()
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn uninitialized_capture_suppresses_outer_captured_value() {
        assert_error(r#"
function grand() {
  y = 7
  function outer() {
    function inner() { return y }
    y = 42
    return inner()
  }
  return outer()
}
grand()
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn nested_closure_capture_merging_precedence() {
        assert_number(r#"
function a() {
  x = 1
  y = 10
  function b() {
    x = 2
    function c() { return x + y }
    return c()
  }
  return b()
}
a()
"#, 12.0);
    }

    #[test]
    fn nested_named_function_recursion() {
        assert_number(r#"
function outer() {
  function fact(n) {
    if n <= 1 { return 1 }
    return n * fact(n - 1)
  }
  return fact(5)
}
outer()
"#, 120.0);
    }

    #[test]
    fn named_function_expression_recursion() {
        assert_number(r#"
fact = function fact(n) {
  if n <= 1 { return 1 }
  return n * fact(n - 1)
}
fact(5)
"#, 120.0);
    }

    #[test]
    fn top_level_mutual_recursion_via_globals() {
        assert_bool(r#"
function is_even(n) {
  if n == 0 { return true }
  return is_odd(n - 1)
}
function is_odd(n) {
  if n == 0 { return false }
  return is_even(n - 1)
}
is_even(10)
"#, true);
    }

    #[test]
    fn globals_are_looked_up_dynamically_not_captured() {
        assert_number(r#"
g = 1
function f() { return g }
g = 2
f()
"#, 2.0);
        assert_number(r#"
g = 1
function outer() {
  function inner() { return g }
  return inner
}
f = outer()
g = 2
f()
"#, 2.0);
    }


    #[test]
    fn global_container_mutation_from_function_persists() {
        assert_repr(r#"
g = [1]
function f() {
  g.append(2)
  g[0] = 99
  return g
}
f()
g
"#, "[99, 2]");
        assert_number(r#"
m = {}
function f() { m["k"] = 7 }
f()
m["k"]
"#, 7.0);
    }

    #[test]
    fn global_container_mutation_is_cow_isolated_from_alias() {
        assert_repr(r#"
g = [1]
h = g
function f() { g.append(2) }
f()
h
"#, "[1]");
    }

    #[test]
    fn captured_index_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [1, 2]
  function inner() { xs[0] = 99 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn captured_key_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  m = {"k": 1}
  function inner() { m.k = 2 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'm' (captured by value; use a cell)");
    }

    #[test]
    fn captured_compound_place_assignment_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [10]
  function inner() { xs[0] += 5 }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn captured_mutating_methods_are_read_only() {
        assert_error(r#"
function outer() {
  xs = [1]
  function inner() { xs.append(2) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
        assert_error(r#"
function outer() {
  xs = [1]
  function inner() { return xs.pop() }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
        assert_error(r#"
function outer() {
  m = {}
  function inner() { m.set("k", 1) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'm' (captured by value; use a cell)");
    }

    #[test]
    fn captured_sort_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [3, 1, 2]
  function inner() { xs.sort() }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn mutating_method_through_captured_place_is_read_only() {
        assert_error(r#"
function outer() {
  xs = [[1]]
  function inner() { xs[0].append(2) }
  inner()
}
outer()
"#, "cannot mutate captured binding 'xs' (captured by value; use a cell)");
    }

    #[test]
    fn read_only_methods_on_captured_values_are_allowed() {
        assert_repr(r#"
function outer() {
  xs = [1, 2, 3]
  m = {"a": 5}
  s = "hi"
  function inner() {
    return [xs.length(), xs.get(1), m.get("a"), m.keys().length(), s.upper(), xs.copy().length()]
  }
  return inner()
}
outer()
"#, "[3, 2, 5, 1, \"HI\", 3]");
    }

    #[test]
    fn copy_of_captured_value_is_locally_mutable() {
        assert_repr(r#"
function outer() {
  xs = [1, 2]
  function inner() {
    ys = xs.copy()
    ys.append(3)
    return ys
  }
  return [inner(), xs]
}
outer()
"#, "[[1, 2, 3], [1, 2]]");
    }

    #[test]
    fn place_assignment_to_uninitialized_local_errors() {
        assert_error(r#"
function f() {
  xs[0] = 1
  xs = [9]
  return xs
}
f()
"#, "local variable 'xs' is used before assignment");
    }

    #[test]
    fn compound_place_assignment_updates_local_and_global() {
        assert_repr(r#"
function f() {
  xs = [10]
  xs[0] += 5
  return xs
}
f()
"#, "[15]");
        assert_repr(r#"
g = [10]
function f() { g[0] += 5 }
f()
g
"#, "[15]");
    }

    #[test]
    fn local_mutating_methods_and_sort_persist() {
        assert_repr(r#"
function f() {
  xs = [3, 1, 2]
  xs.sort()
  xs.append(4)
  return xs
}
f()
"#, "[1, 2, 3, 4]");
        assert_repr(r#"
g = [3, 1, 2]
function f() { g.sort() }
f()
g
"#, "[1, 2, 3]");
    }


    #[test]
    fn destructuring_binds_nested_locals() {
        assert_number(r#"
function f() {
  [a, [b, c]] = [1, [2, 3]]
  return a + b + c
}
f()
"#, 6.0);
        assert_number(r#"
[a, [b, c]] = [1, [2, 3]]
a + b + c
"#, 6.0);
    }

    #[test]
    fn destructuring_errors_are_exact() {
        assert_error("[a, b] = 5", "cannot destructure 5 (type number) as a list");
        assert_error("[a, b] = [1, 2, 3]", "cannot destructure list of length 3 into 2 names");
        assert_error("[a, [b, c]] = [1, [2]]", "cannot destructure list of length 1 into 2 names");
        assert_error("[a, [b, c]] = [1, 2]", "cannot destructure 2 (type number) as a list");
    }

    #[test]
    fn destructuring_evaluates_rhs_first_and_binds_locals() {
        assert_repr(r#"
log = []
function rhs() {
  log.append(1)
  return [10, 20]
}
[a, b] = rhs();
result = [log, a, b]
result
"#, "[[1], 10, 20]");
        assert_number(r#"
x = 99
function f() {
  [x, y] = [1, 2]
  return x + y
}
f()
"#, 3.0);
    }

    #[test]
    fn destructuring_read_before_assignment_is_uninitialized_local() {
        assert_error(r#"
v = 99
function f() {
  result = v;
  [v] = [1]
  return result
}
f()
"#, "local variable 'v' is used before assignment");
    }

    #[test]
    fn invalid_destructuring_pattern_ast_is_rejected() {
        let stmt = Stmt {
            line: 1,
            kind: StmtKind::Assign {
                target: Box::new(Expr {
                    line: 1,
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(1.0) }]),
                }),
                op: AssignOp::Set,
                value: Expr {
                    line: 1,
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(2.0) }]),
                },
            },
        };
        let mut interp = Interpreter::new();
        let e = interp.run(&[stmt]).unwrap_err();
        assert!(e.msg.contains("invalid destructuring pattern"), "{}", e.msg);
    }

    #[test]
    fn invalid_assignment_target_ast_is_rejected() {
        let stmt = Stmt {
            line: 1,
            kind: StmtKind::Assign {
                target: Box::new(Expr {
                    line: 1,
                    kind: ExprKind::Call(Box::new(Expr { line: 1, kind: ExprKind::Var("f".to_string()) }), vec![]),
                }),
                op: AssignOp::Set,
                value: Expr { line: 1, kind: ExprKind::NumberLit(2.0) },
            },
        };
        let mut interp = Interpreter::new();
        let e = interp.run(&[stmt]).unwrap_err();
        assert!(e.msg.contains("invalid assignment target"), "{}", e.msg);
    }

    #[test]
    fn non_rooted_place_assignment_is_invalid_target() {
        assert_error(r#"
function make() { return [1, 2] }
make()[0] = 99
"#, "invalid assignment target");
    }

    #[test]
    fn builtin_only_and_undefined_roots_are_not_places() {
        assert_error("print[0] = 99", "undefined variable 'print'");
        assert_error("print.foo = 99", "undefined variable 'print'");
        assert_error("missing[0] = 99", "undefined variable 'missing'");
    }

    #[test]
    fn place_assignment_evaluation_order_rhs_then_indices_left_to_right() {
        assert_repr(r#"
log = []
function rhs() {
  log.append("rhs")
  return 99
}
function idx1() {
  log.append("i1")
  return 0
}
function idx2() {
  log.append("i2")
  return 1
}
a = [[0, 0], [0, 0]]
a[idx1()][idx2()] = rhs()
log
"#, "[\"rhs\", \"i1\", \"i2\"]");
    }

    #[test]
    fn place_assignment_path_copies_for_cow_isolation() {
        assert_repr(r#"
a = [[1, 2], [3]]
b = a
b[0][1] = 99;
[a, b]
"#, "[[[1, 2], [3]], [[1, 99], [3]]]");
    }

    #[test]
    fn intermediate_and_final_place_errors() {
        assert_error(r#"
m = {}
m["k"][0] = 1
"#, "key not found: \"k\"");
        assert_error("a = [1]\na[5] = 2", "index out of bounds: 5 (length 1)");
        assert_error(r#"
s = "hi"
s[0] = "x"
"#, "strings are immutable: cannot assign to a string index");
        assert_error(r#"
s = "hi"
s[0].x = 1
"#, "cannot mutate through a string index (strings are immutable)");
    }

    #[test]
    fn map_final_place_assignment_inserts_new_key() {
        assert_number(r#"
m = {}
m["k"] = 1
m["k"]
"#, 1.0);
    }

    #[test]
    fn loop_variable_remains_bound_after_loop() {
        assert_repr(r#"
function f() {
  total = 0
  for x in [1, 2, 3] { total += x }
  return [total, x]
}
f()
"#, "[6, 3]");
        assert_number(r#"
for x in [1, 2] {}
x
"#, 2.0);
    }

    #[test]
    fn loop_variable_is_static_local_before_loop() {
        assert_error(r#"
x = 99
function f() {
  result = x
  for x in [1] {}
  return result
}
f()
"#, "local variable 'x' is used before assignment");
    }

    #[test]
    fn for_pattern_destructuring_remains_bound() {
        assert_repr(r#"
function f() {
  total = 0
  for [a, b] in [[1, 2], [3, 4]] { total += a + b }
  return [total, a, b]
}
f()
"#, "[10, 3, 4]");
    }

    #[test]
    fn no_block_scope_if_bindings_remain_in_frame() {
        assert_number(r#"
function f() {
  if true { y = 5 }
  return y
}
f()
"#, 5.0);
        assert_number(r#"
function f() {
  n = 0
  while n < 1 {
    z = 9
    n += 1
  }
  return z
}
f()
"#, 9.0);
    }

    #[test]
    fn nested_function_bindings_do_not_leak_to_enclosing() {
        assert_error(r#"
function outer() {
  function inner() {
    z = 5
    return z
  }
  inner()
  return z
}
outer()
"#, "undefined variable 'z'");
    }

    #[test]
    fn nested_function_name_is_enclosing_local_before_definition() {
        assert_error(r#"
function outer() {
  result = inner
  function inner() { return 1 }
  return result
}
outer()
"#, "local variable 'inner' is used before assignment");
    }

    #[test]
    fn builtins_can_be_shadowed_by_parameters_and_locals() {
        assert_number(r#"
function f(print) { return print }
f(42)
"#, 42.0);
        assert_number(r#"
function g() {
  length = 5
  return length
}
g()
"#, 5.0);
    }

    #[test]
    fn uninitialized_local_never_falls_back_to_builtin() {
        assert_error(r#"
function f() {
  x = print
  print = 42
  return x
}
f()
"#, "local variable 'print' is used before assignment");
    }

    #[test]
    fn builtin_is_a_first_class_value() {
        assert_repr(r#"
p = print
p
"#, "<builtin print>");
    }


    #[test]
    fn builtin_only_root_mutating_method_calls_are_undefined() {
        for source in [
            "print.append(1)",
            "print.push(1)",
            "print.extend([1])",
            "print.pop()",
            "print.insert(0, 1)",
            "print.remove(1)",
            "print.clear()",
            "print.set(\"k\", 1)",
            "print.sort()",
        ] {
            assert_error(source, "undefined variable 'print'");
        }
    }

    #[test]
    fn bound_builtin_name_mutating_methods_work() {
        assert_repr(r#"
print = [1]
print.append(2)
print
"#, "[1, 2]");
        assert_repr(r#"
function f(print) {
  print.append(2)
  return print
}
f([1])
"#, "[1, 2]");
        assert_repr(r#"
function f() {
  print = [1]
  print.append(2)
  return print
}
f()
"#, "[1, 2]");
    }

}
