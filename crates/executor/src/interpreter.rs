use celeris_core::ast::*;
use celeris_core::error::{err_kind, IResult, RuntimeError};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index, to_byte};
use celeris_core::value::{map_get, map_insert, map_position, validate_map_key, FunctionVal, Value};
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
    err_kind(line, "undefined", format!("local variable '{}' is used before assignment", name))
}

fn captured_mutation_error(line: usize, name: &str) -> RuntimeError {
    err_kind(line, "immutable", format!("cannot mutate captured binding '{}' (captured by value; use a cell)", name))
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
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                if let Some(name) = catch_binding {
                    bound.insert(name.clone());
                }
                collect_block_bindings(try_body, bound);
                if let Some(body) = catch_body {
                    collect_block_bindings(body, bound);
                }
                if let Some(body) = finally_body {
                    collect_block_bindings(body, bound);
                }
            }
            StmtKind::Expr(_) | StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue | StmtKind::Throw(_) => {}
        }
    }
}

/// Statically determine every local name of a function (SPEC 6.4): parameters,
/// the function's own name, and every name bound anywhere in the body by a
/// bare or compound assignment, destructuring assignment, for pattern,
/// catch binding (SPEC 6.2/6.4), or nested function definition,
/// recursively through nested blocks, loops, and try/catch/finally bodies.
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
            Flow::Break => Err(err_kind(0, "value", "'break' outside a loop")),
            Flow::Continue => Err(err_kind(0, "value", "'continue' outside a loop")),
            Flow::Return(_) => Err(err_kind(0, "value", "'return' outside a function")),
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
                    Flow::Break => return Err(err_kind(stmt.line, "value", "'break' outside a loop")),
                    Flow::Continue => return Err(err_kind(stmt.line, "value", "'continue' outside a loop")),
                    Flow::Return(_) => return Err(err_kind(stmt.line, "value", "'return' outside a function")),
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
        Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)))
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

    /// Execute a try/catch/finally statement. Errors from the try body (or a
    /// function called from it) are caught by the optional catch clause; the
    /// catch body never catches its own errors. The finally body runs exactly
    /// once on every exit path, and a non-normal finally outcome (return,
    /// break, continue, or a new error) overrides the pending completion.
    fn exec_try(
        &mut self,
        try_body: &[Stmt],
        catch_binding: &Option<String>,
        catch_body: &Option<Vec<Stmt>>,
        finally_body: &Option<Vec<Stmt>>,
    ) -> IResult<Flow> {
        enum Pending {
            Flow(Flow),
            Error(RuntimeError),
        }
        let mut pending = match self.exec_block(try_body) {
            Ok(flow) => Pending::Flow(flow),
            Err(error) => match catch_body {
                Some(body) => {
                    if let Some(name) = catch_binding {
                        let value = error.to_value();
                        self.assign_var(name, value);
                    }
                    match self.exec_block(body) {
                        Ok(flow) => Pending::Flow(flow),
                        Err(e) => Pending::Error(e),
                    }
                }
                None => Pending::Error(error),
            },
        };
        if let Some(body) = finally_body {
            match self.exec_block(body) {
                Ok(Flow::Normal) => {}
                Ok(flow) => pending = Pending::Flow(flow),
                Err(e) => pending = Pending::Error(e),
            }
        }
        match pending {
            Pending::Flow(flow) => Ok(flow),
            Pending::Error(e) => Err(e),
        }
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
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                self.exec_try(try_body, catch_binding, catch_body, finally_body)
            }
            StmtKind::Throw(expr) => {
                let value = self.eval(expr)?;
                match &value {
                    Value::Error(_) => Err(RuntimeError::from_value(&value, stmt.line).expect("error value checked above")),
                    Value::Str(s) => Err(err_kind(stmt.line, "user", (**s).clone())),
                    _ => Err(err_kind(stmt.line, "type", "can only throw an error or string")),
                }
            }
        }
    }

    fn iter_items(&self, value: &Value, line: usize) -> IResult<Vec<Value>> {
        match value {
            Value::List(items) => Ok(items.iter().cloned().collect()),
            Value::Map(pairs) => Ok(pairs.iter().map(|(k, _)| k.clone()).collect()),
            Value::Str(s) => Ok(s.chars().map(|c| Value::str(c.to_string())).collect()),
            Value::Bytes(data) => Ok(data.iter().map(|b| Value::int(i64::from(*b))).collect()),
            other => Err(err_kind(line, "type", format!("cannot iterate over {}", other.type_name()))),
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
                let frame = self.frames.last_mut().ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", root)))?;
                match frame.locals.get_mut(root) {
                    Some(Some(v)) => v,
                    Some(None) => return Err(uninitialized_error(line, root)),
                    None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
                }
            }
            RootKind::LocalUninitialized | RootKind::CapturedUninitialized => return Err(uninitialized_error(line, root)),
            RootKind::Captured => return Err(captured_mutation_error(line, root)),
            RootKind::Global => match self.globals.get_mut(root) {
                Some(v) => v,
                None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
            },
            RootKind::BuiltinOnly | RootKind::Undefined => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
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
                Segment::Key(k) => get_attribute(&cur, k, line)?,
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
                Segment::Key(k) => get_attribute(&cur, k, line)?,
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
                    other => return Err(err_kind(line, "type", format!("cannot destructure {} (type {}) as a list", other.repr(), other.type_name()))),
                };
                if items.len() != elems.len() {
                    return Err(err_kind(line, "value", format!("cannot destructure list of length {} into {} names", items.len(), elems.len())));
                }
                for (sub, item) in elems.iter().zip(items.iter()) {
                    self.bind_pattern(sub, item, line)?;
                }
                Ok(())
            }
            _ => Err(err_kind(line, "value", "invalid destructuring pattern")),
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
            return Err(err_kind(line, "value", "invalid assignment target"));
        };
        if segments.is_empty() { return Err(err_kind(line, "value", "invalid assignment target")); }
        // A builtin-only root is not a mutable place (SPEC 6.5), even for
        // the read half of a compound assignment.
        if op.binary().is_some() && self.root_kind(&root) == RootKind::BuiltinOnly {
            return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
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
            ExprKind::BytesLit(data) => Ok(Value::bytes(data.clone())),
            ExprKind::FormattedString(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        FormattedPart::Text(s) => out.push_str(s),
                        FormattedPart::Expr(e) => {
                            let v = self.eval(e)?;
                            out.push_str(&format!("{}", v));
                        }
                    }
                }
                Ok(Value::str(out))
            },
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
                    validate_map_key(&key, k.line)?;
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
                get_attribute(&base, name, expr.line)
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
        matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear" | "set" | "sort" | "reverse")
    }

    fn is_mutating_method(receiver: &Value, method: &str) -> bool {
        match receiver {
            Value::List(_) => matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear"),
            Value::Map(_) => matches!(method, "pop" | "remove" | "set" | "clear"),
            Value::Bytes(_) => matches!(method, "append" | "push" | "extend" | "pop" | "clear" | "reverse"),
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
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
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
                    RootKind::BuiltinOnly | RootKind::Undefined => Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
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
        // Keys must be mutually comparable in our ordering (all numbers, all
        // strings, or all bytes); checking up front lets the sort comparator
        // stay infallible.
        if !keys.is_empty()
            && !keys.iter().all(|k| matches!(k, Value::Number(_)))
            && !keys.iter().all(|k| matches!(k, Value::Str(_)))
            && !keys.iter().all(|k| matches!(k, Value::Bytes(_)))
        {
            return Err(err_kind(line, "type", "sort() keys must be all numbers, all strings, or all bytes"));
        }
        if keys.iter().any(|k| matches!(k, Value::Number(n) if n.is_nan())) {
            return Err(err_kind(line, "value", "cannot compare NaN"));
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
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
                }
                let base = self.read_place_by_value(&root, &segments, line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => return Err(err_kind(line, "type", format!("sort() must be called on a list, got {}", other.type_name()))),
                };
                if kind == RootKind::Captured {
                    return Err(captured_mutation_error(line, &root));
                }
                let sorted = self.sorted_items(&items, &args, line)?;
                let target = self.place_mut(&root, &segments, line)?;
                *target.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
                return Ok(Value::None);
            }
        }
        let base = self.eval(receiver)?;
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err_kind(line, "type", format!("sort() must be called on a list, got {}", other.type_name()))),
        };
        let sorted = self.sorted_items(&items, &args, line)?;
        let mut owned = base;
        *owned.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
        Ok(Value::None)
    }

    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                if args.len() != f.params.len() {
                    let name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                    return Err(err_kind(line, "arity", format!("function '{}' expects {} argument(s), got {}", name, f.params.len(), args.len())));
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
                    Flow::Break => Err(err_kind(line, "value", "'break' outside a loop")),
                    Flow::Continue => Err(err_kind(line, "value", "'continue' outside a loop")),
                }
            }
            Value::Builtin(name) => call_builtin(&name.clone(), &args, line, &self.script_args),
            other => Err(err_kind(line, "type", format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }
}

fn short(v: &Value) -> String {
    let s = v.repr();
    if s.chars().count() > 40 { format!("{}...", s.chars().take(40).collect::<String>()) } else { s }
}

/// Attribute read (`obj.name`): map key, error `.message`/`.kind`, else an error.
fn get_attribute(base: &Value, name: &str, line: usize) -> IResult<Value> {
    match base {
        Value::Map(pairs) => match map_get(pairs, &Value::str(name.to_string())) {
            Some(v) => Ok(v.clone()),
            None => Err(err_kind(line, "key", format!("key not found: {:?}", name))),
        },
        Value::Error(payload) if name == "message" => Ok(Value::str(payload.message.clone())),
        Value::Error(payload) if name == "kind" => Ok(Value::str(payload.kind.clone())),
        other => Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
    }
}

/// Descend one segment into a uniquely-owned container, path-copying with `Rc::make_mut`.
fn descend_mut<'a>(cur: &'a mut Value, seg: &Segment, line: usize) -> IResult<&'a mut Value> {
    match seg {
        Segment::Index(key) => match cur {
            Value::List(_) => {
                let items = cur.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items.get_mut(pos).ok_or_else(|| err_kind(line, "index", "index out of bounds"))
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = map_position(pairs, key).ok_or_else(|| err_kind(line, "key", format!("key not found: {}", key.repr())))?;
                Ok(&mut pairs[pos].1)
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "cannot mutate through a string index (strings are immutable)")),
            Value::Bytes(_) => Err(err_kind(line, "immutable", "cannot mutate through a bytes index (bytes elements are numbers)")),
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot index {} (type {})", cur.repr(), cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot index {} (type {})", other.repr(), other.type_name()))),
        },
        Segment::Key(name) => match cur {
            Value::Map(_) => {
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                let key = Value::str(name.clone());
                let pos = map_position(pairs, &key).ok_or_else(|| err_kind(line, "key", format!("key not found: {:?}", name)))?;
                Ok(&mut pairs[pos].1)
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot access '.{}' on {}", name, cur.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot access '.{}' on {}", name, other.type_name()))),
        },
    }
}

fn set_final(parent: &mut Value, seg: &Segment, value: Value, line: usize) -> IResult<()> {
    match seg {
        Segment::Index(key) => match parent {
            Value::List(_) => {
                let items = parent.make_list_mut().map_err(|e| err_kind(line, "type", e))?;
                let pos = resolve_index(key, items.len(), line)?;
                items[pos] = value;
                Ok(())
            }
            Value::Map(_) => {
                validate_map_key(key, line)?;
                let pairs = parent.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                map_insert(pairs, key.clone(), value);
                Ok(())
            }
            Value::Str(_) => Err(err_kind(line, "immutable", "strings are immutable: cannot assign to a string index")),
            Value::Bytes(data) => {
                let len = data.len();
                let pos = resolve_index(key, len, line)?;
                let byte = to_byte(&value, line)?;
                let data = parent.make_bytes_mut().map_err(|e| err_kind(line, "type", e))?;
                data[pos] = byte;
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign index on {} (type {})", parent.repr(), parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign index on {} (type {})", other.repr(), other.type_name()))),
        },
        Segment::Key(name) => match parent {
            Value::Map(_) => {
                let pairs = parent.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                map_insert(pairs, Value::str(name.clone()), value);
                Ok(())
            }
            Value::Error(_) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {}", name, parent.type_name()))),
            other => Err(err_kind(line, "type", format!("cannot assign '.{}' on {}", name, other.type_name()))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeris_core::value::Number;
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
            Value::Number(n) => assert_eq!(n, Number::Float(expected)),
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
        assert!(matches!(value, Value::Number(Number::Int(15))), "{}", value.repr());
    }

    #[test]
    fn globals_are_visible_inside_functions() {
        let value = run_source("g = 3\nfunction f() { return g }\nf()").unwrap().expect("value");
        assert!(matches!(value, Value::Number(Number::Int(3))), "{}", value.repr());
    }

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg.contains("cannot compare NaN"), "{}", err.msg);
    }

    fn eval_value(source: &str) -> Value {
        match run_source(source) {
            Ok(Some(v)) => v,
            Ok(None) => panic!("no trailing value for source: {}", source),
            Err(e) => panic!("source failed: {} (error: {})", source, e.msg),
        }
    }

    fn eval_display(source: &str) -> String { format!("{}", eval_value(source)) }

    fn eval_repr(source: &str) -> String { eval_value(source).repr() }

    fn assert_display(source: &str, expected: &str) {
        assert_eq!(eval_display(source), expected, "source: {}", source);
    }

    fn assert_int(source: &str, expected: i64) {
        let v = eval_value(source);
        assert!(matches!(v, Value::Number(Number::Int(n)) if n == expected), "source {} got {}", source, v.repr());
    }

    fn assert_float(source: &str, expected: f64) {
        let v = eval_value(source);
        assert!(matches!(v, Value::Number(Number::Float(f)) if f == expected), "source {} got {}", source, v.repr());
    }

    #[test]
    fn number_literals_have_exact_subtypes() {
        assert_int("9223372036854775807", i64::MAX);
        assert_int("42", 42);
        assert_float("1.0", 1.0);
        assert_float(".5", 0.5);
        assert_float("1e3", 1000.0);
        assert_float("1e+3", 1000.0);
        assert_float("1e-2", 0.01);
        assert_display("type(1)", "number");
        assert_display("type(1.0)", "number");
        assert_error("9223372036854775808", "integer literal out of range");
        assert_error("99999999999999999999999999", "integer literal out of range");
        assert_error("-9223372036854775808", "integer literal out of range");
    }

    #[test]
    fn number_formatting() {
        for (src, expected) in [
            ("0.0", "0"), ("-0.0", "0"), ("4 / 2", "2"), ("string(1.0)", "1"),
            ("1.5", "1.5"), ("0.5 + 0.25", "0.75"), ("1e20", "100000000000000000000"),
            ("float(\"inf\")", "inf"), ("float(\"-inf\")", "-inf"), ("float(\"NaN\")", "NaN"),
            ("9223372036854775807", "9223372036854775807"),
            ("-9223372036854775807 - 1", "-9223372036854775808"),
        ] {
            assert_display(src, expected);
        }
        assert_float("4 / 2", 2.0);
    }

    #[test]
    fn exact_mixed_equality() {
        for (src, expected) in [
            ("9007199254740993 == 9007199254740992.0", "false"),
            ("9007199254740993 != 9007199254740992.0", "true"),
            ("9007199254740993 == 9007199254740993", "true"),
            ("1 == 1.0", "true"),
            ("1.0 == 1", "true"),
            ("-0.0 == 0", "true"),
            ("0.0 == -0.0", "true"),
            ("float(\"NaN\") == float(\"NaN\")", "false"),
            ("float(\"NaN\") != float(\"NaN\")", "true"),
            ("[9007199254740993] == [9007199254740992.0]", "false"),
            ("[1] == [1.0]", "true"),
            ("{1: \"a\"} == {1.0: \"a\"}", "true"),
            ("9223372036854775807 == 9223372036854775808.0", "false"),
            ("(-9223372036854775807 - 1) == -9223372036854775808.0", "true"),
            ("1 == 1.5", "false"),
        ] {
            assert_display(src, expected);

        }
    }

    #[test]
    fn exact_mixed_ordering_and_min_max() {
        for (src, expected) in [
            ("9007199254740993 > 9007199254740992.0", "true"),
            ("9007199254740993 < 9007199254740992.0", "false"),
            ("9007199254740993 <= 9007199254740992.0", "false"),
            ("9007199254740992.0 < 9007199254740993", "true"),
            ("1 < 1.5", "true"),
            ("-1 > -1.5", "true"),
            ("-1 < -1.5", "false"),
            ("1 <= 1.0", "true"),
            ("1 >= 1.0", "true"),
            ("9223372036854775807 < 9223372036854775808.0", "true"),
            ("max(9007199254740992.0, 9007199254740993)", "9007199254740993"),
            ("min(3, 1, 2)", "1"),
            ("max(\"a\", \"b\")", "b"),
        ] {
            assert_display(src, expected);
        }
        // Ties keep the earlier argument, preserving its subtype.
        assert_int("max(1, 1.0)", 1);
        assert_float("max(1.0, 1)", 1.0);
        assert_float("min(2.0, 2)", 2.0);
        assert_int("min(1, 2.5)", 1);
        assert_error("float(\"NaN\") < 1", "cannot compare NaN");
        assert_error("1 < float(\"NaN\")", "cannot compare NaN");
        assert_error("min(float(\"NaN\"), 1)", "cannot compare NaN");
        assert_error("1 < \"a\"", "cannot compare number and string");
        assert_error("\"a\" < 1", "cannot compare string and number");
        assert_error("min(1, \"a\")", "cannot compare");
        assert_error("min()", "min() expects at least 1 argument, got 0");
        assert_error("max()", "max() expects at least 1 argument, got 0");
    }

    #[test]
    fn map_keys_exact_across_subtypes() {
        assert_display("m = {1: \"a\"}\nm[1.0]", "a");
        assert_display("m = {1.0: \"a\"}\nm[1]", "a");
        assert_display("length({1: \"a\", 1.0: \"b\"})", "1");
        assert_display("{1: \"a\", 1.0: \"b\"}[1]", "b");
        assert_display("1.0 in {1: \"a\"}", "true");
        assert_display("9007199254740992.0 in {9007199254740993: \"a\"}", "false");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm[1.0] = \"c\"\nm"), "{1: \"c\", 2: \"b\"}");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm[1.0] = \"c\"\nm.keys()"), "[1, 2]");
        assert_display("m = {1: \"a\"}\nm.get(1.0)", "a");
        assert_display("m = {}\nm.get(1.0, \"d\")", "d");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nm.set(1.0, \"c\")\nm"), "{1: \"c\", 2: \"b\"}");
        assert_display("m = {1: \"a\"}\nm.contains(1.0)", "true");
        assert_display("m = {1: \"a\"}\nm.has(1.0)", "true");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nx = m.pop(1.0); [x, m]"), "[\"a\", {2: \"b\"}]");
        assert_eq!(eval_repr("m = {1: \"a\", 2: \"b\"}\nx = m.remove(1.0); [x, m]"), "[\"a\", {2: \"b\"}]");
        assert_error("{9007199254740993: \"a\"}[9007199254740992.0]", "key not found");
        // NaN keys are rejected everywhere a key is used.
        assert_error("{float(\"NaN\"): 1}", "cannot use NaN as a map key");
        assert_error("{[float(\"NaN\")]: 1}", "cannot use NaN as a map key");
        assert_error("m = {}\nm[float(\"NaN\")] = 1", "cannot use NaN as a map key");
        assert_error("float(\"NaN\") in {1: 2}", "cannot use NaN as a map key");
        assert_error("m = {1: 2}\nm.get(float(\"NaN\"))", "cannot use NaN as a map key");
        assert_error("m = {1: 2}\nm.set(float(\"NaN\"), 3)", "cannot use NaN as a map key");
    }
    #[test]
    fn checked_exact_arithmetic() {
        assert_int("9223372036854775807 - 1", 9223372036854775806);
        assert_display("9007199254740993 * 3", "27021597764222979");
        assert_int("2 ** 62", 4611686018427387904);
        assert_int("2 ** 10", 1024);
        assert_int("(-2) ** 3", -8);
        assert_int("0 ** 0", 1);
        assert_int("5 % 3", 2);
        assert_int("-5 % 3", -2);
        assert_int("5 % -3", 2);
        assert_display("5.5 % 2", "1.5");
        assert_int("x = -9223372036854775807 - 1\nx % -1", 0);
        assert_float("x = -9223372036854775807 - 1\nx / -1", 9223372036854775808.0);
        assert_float("5 / 2", 2.5);
        assert_float("2 ** -1", 0.5);
        assert_float("4 ** 0.5", 2.0);
        assert_float("2.0 ** 3", 8.0);
        assert_float("1 + 0.5", 1.5);
        assert_float("2 * 1.5", 3.0);
        assert_float("9223372036854775807 + 1.0", 9223372036854775808.0);
        assert_float("x = 4\nx /= 2\nx", 2.0);
        assert_int("x = 2\nx **= 10\nx", 1024);
        assert_error("9223372036854775807 + 1", "integer overflow");
        assert_error("9223372036854775807 * 2", "integer overflow");
        assert_error("4611686018427387904 * 2", "integer overflow");
        assert_error("(-9223372036854775807 - 1) - 1", "integer overflow");
        assert_error("x = -9223372036854775807 - 1; -x", "integer overflow");
        assert_error("x = 9223372036854775807\nx += 1", "integer overflow");
        assert_error("2 ** 63", "integer overflow");
        assert_error("10 ** 19", "integer overflow");
        assert_error("1 / 0", "division by zero");
        assert_error("1 / 0.0", "division by zero");
        assert_error("1 / -0.0", "division by zero");
        assert_error("5 % 0", "division by zero (in '%')");
        assert_error("5.5 % 0.0", "division by zero (in '%')");
    }

    #[test]
    fn arithmetic_type_errors() {
        assert_error("\"a\" + 1", "cannot add string and number");
        assert_error("1 + \"a\"", "cannot add number and string");
        assert_error("\"a\" * \"b\"", "cannot multiply string and string");
        assert_error("[1] * \"b\"", "cannot multiply list and string");
        assert_error("\"a\" - 1", "left operand must be a number, got string");
        assert_error("1 - \"a\"", "right operand must be a number, got string");
        assert_error("\"a\" / 2", "left operand must be a number, got string");
        assert_error("1 / \"a\"", "right operand must be a number, got string");
        assert_error("\"a\" ** 2", "left operand must be a number, got string");
        assert_error("1 ** \"a\"", "right operand must be a number, got string");
        assert_error("-\"a\"", "operand of '-' must be a number, got string");
        assert_error("-[1]", "operand of '-' must be a number, got list");
    }

    #[test]
    fn repetition_counts() {
        assert_display("\"ab\" * 3", "ababab");
        assert_display("3 * \"ab\"", "ababab");
        assert_eq!(eval_repr("[1, 2] * 2"), "[1, 2, 1, 2]");
        assert_display("\"a\" * 0", "");
        assert_display("\"a\" * -3", "");
        assert_eq!(eval_repr("[1] * 0"), "[]");
        assert_display("\"a\" * 2.0", "aa");
        assert_error("\"a\" * 2.5", "repeat count must be an integer");
        assert_int("length(\"a\" * 1000000)", 1000000);
        assert_error("\"a\" * 1000001", "repeat count is too large");
        assert_error("9223372036854775807 * \"a\"", "repeat count is too large");
    }

    #[test]
    fn integer_requirement_applications() {
        assert_int("[10, 20, 30][1.0]", 20);
        assert_display("\"abc\"[1.0]", "b");
        assert_int("[10, 20, 30].get(1.0)", 20);
        assert_int("l = [10, 20, 30]\nl.pop(1.0)", 20);
        assert_eq!(eval_repr("l = [1, 3]\nl.insert(1.0, 2)\nl"), "[1, 2, 3]");
        assert_eq!(eval_repr("[1, 2, 3, 4][1.0:3.0]"), "[2, 3]");
        assert_eq!(eval_repr("[1, 2, 3, 4, 5][::2.0]"), "[1, 3, 5]");
        assert_display("\"abcd\"[1.0:3.0]", "bc");
        assert_eq!(eval_repr("l = [1, 2]\nl[1.0] = 99\nl"), "[1, 99]");
        assert_eq!(eval_repr("[0, 1, 2][::9223372036854775807]"), "[0]");
        assert_eq!(eval_repr("s = -9223372036854775807 - 1; [0, 1, 2][::s]"), "[2]");
        assert_error("[1][1.5]", "index must be an integer");
        assert_error("[1][\"a\"]", "index must be a number, got string");
        assert_error("[1][9007199254740993]", "index out of bounds: 9007199254740993 (length 1)");
        assert_error("[1][9007199254740992.0]", "index out of bounds: 9007199254740992 (length 1)");
        assert_error("[1, 2, 3][::1.5]", "slice step must be an integer");
        assert_error("[1, 2, 3][\"a\":]", "slice index must be a number, got string");
        assert_error("l = [1]\nl.insert(1.5, 9)", "insert index must be an integer");
        assert_error("exit(1.5)", "exit() argument must be an integer");
        assert_error("exit(\"a\")", "exit() argument must be a number, got string");
    }

    #[test]
    fn bitwise_operators_and_precedence() {
        for (src, expected) in [
            ("5 & 3", "1"), ("5 | 3", "7"), ("5 ^ 3", "6"), ("~5", "-6"), ("~0", "-1"),
            ("~~5", "5"), ("1 << 4", "16"), ("256 >> 4", "16"), ("-8 >> 2", "-2"),
            ("-1 >> 1", "-1"), ("1 << 62", "4611686018427387904"), ("255 & 15", "15"),
            ("1 << 63", "-9223372036854775808"),
            // precedence: | loosest here, then ^, then &, then shifts, then +;
            // unary ~ applies after ** on its operand; comparisons are loosest.
            ("1 | 2 & 3", "3"), ("1 ^ 3 & 1", "0"), ("1 | 2 ^ 3", "1"),
            ("4 & 1 << 2", "4"), ("1 << 2 + 1", "8"), ("1 + 2 << 1", "6"),
            ("1 | 2 == 3", "true"), ("1 & 3 == 1", "true"),
            ("~2 ** 2", "-5"), ("-2 ** 2", "-4"), ("2 ** -1", "0.5"), ("2 ** ~0", "0.5"),
            ("--5", "5"), ("~1 + 1", "-1"),
        ] {
            assert_display(src, expected);
        }
        assert_int("5 & 3", 1);
        assert_int("1 << 4", 16);
        assert_int("~0", -1);
        // Integral floats satisfy the integer rule for bitwise operands.
        assert_display("5.0 & 3", "1");
        assert_display("5 & 3.0", "1");
        assert_display("~1.0", "-2");
        assert_display("1 << 4.0", "16");
        assert_error("1.5 & 1", "bitwise operand must be an integer");
        assert_error("1 & 1.5", "bitwise operand must be an integer");
        assert_error("~1.5", "bitwise operand must be an integer");
        assert_error("\"a\" & 1", "bitwise operand must be a number, got string");
        assert_error("1 | \"a\"", "bitwise operand must be a number, got string");
        assert_error("~\"a\"", "bitwise operand must be a number, got string");
        assert_error("1.5 << 1", "bitwise operand must be an integer");
        assert_error("1 << 1.5", "bitwise operand must be an integer");
        assert_error("1 << 64", "shift count out of range");
        assert_error("1 << -1", "shift count out of range");
        assert_error("1 >> 64.0", "shift count out of range");
        assert_error("1 << 9223372036854775807", "shift count out of range");
    }
    #[test]
    fn builtin_numeric_conversions() {
        assert_int("integer(1.9)", 1);
        assert_int("integer(-1.9)", -1);
        assert_int("integer(1.0)", 1);
        assert_int("integer(42)", 42);
        assert_int("integer(true)", 1);
        assert_int("integer(false)", 0);
        assert_int("integer(9223372036854775807)", i64::MAX);
        assert_int("integer(\" 42 \")", 42);
        assert_int("integer(\"42.9\")", 42);
        assert_int("integer(\"-42.9\")", -42);
        assert_int("integer(\"4e2\")", 400);
        assert_int("integer(\"+7\")", 7);
        assert_error("integer(1e30)", "cannot convert number to integer");
        assert_error("integer(float(\"inf\"))", "cannot convert number to integer");
        assert_error("integer(float(\"NaN\"))", "cannot convert number to integer");
        assert_error("integer(9223372036854775808.0)", "cannot convert number to integer");
        assert_error("integer(\"abc\")", "invalid integer: \"abc\"");
        assert_error("integer(\"9999999999999999999\")", "invalid integer: \"9999999999999999999\"");
        assert_error("integer(none)", "cannot convert none to integer");
        assert_error("integer([1])", "cannot convert list to integer");

        assert_float("float(1)", 1.0);
        assert_float("float(1.5)", 1.5);
        assert_float("float(true)", 1.0);
        assert_float("float(false)", 0.0);
        assert_float("float(\" 1.5 \")", 1.5);
        assert_display("float(\"inf\")", "inf");
        assert_float("float(9223372036854775807)", 9223372036854775808.0);
        assert_error("float(\"abc\")", "invalid float: \"abc\"");
        assert_error("float(none)", "cannot convert none to float");
        assert_error("float([1])", "cannot convert list to float");

        assert_int("abs(-5)", 5);
        assert_float("abs(-5.5)", 5.5);
        assert_int("abs(5)", 5);
        assert_display("abs(-0.0)", "0");
        assert_error("abs(-9223372036854775807 - 1)", "integer overflow");
        assert_error("abs(\"a\")", "abs() argument must be a number, got string");
    }

    #[test]
    fn range_length_enumerate_and_indices_are_exact() {
        assert_eq!(eval_repr("range(3)"), "[0, 1, 2]");
        assert_eq!(eval_repr("range(1, 4)"), "[1, 2, 3]");
        assert_eq!(eval_repr("range(5, 0, -2)"), "[5, 3, 1]");
        assert_eq!(eval_repr("range(0)"), "[]");
        assert_eq!(eval_repr("range(5, 0)"), "[]");
        assert_eq!(eval_repr("range(0, 10, 3)"), "[0, 3, 6, 9]");
        assert_eq!(eval_repr("range(1.0, 4.0)"), "[1, 2, 3]");
        assert_eq!(eval_repr("range(9007199254740993, 9007199254740996)"), "[9007199254740993, 9007199254740994, 9007199254740995]");
        match eval_value("range(9007199254740993, 9007199254740996)") {
            Value::List(items) => assert!(matches!(items[0], Value::Number(Number::Int(9007199254740993))), "{:?}", items[0]),
            other => panic!("expected list, got {}", other.repr()),
        }
        assert_error("range(1.5)", "range() argument must be an integer");
        assert_error("range(\"a\")", "range() argument must be a number, got string");
        assert_error("range(0, 10, 0)", "range() step must not be zero");
        assert_error("range(0, 10000001)", "range() is too large");
        assert_error("range(9223372036854775807, -9223372036854775807, -1)", "range() is too large");

        assert_int("length([1, 2])", 2);
        assert_int("length(\"abc\")", 3);
        assert_int("length({1: \"a\"})", 1);
        assert_eq!(eval_repr("enumerate([10, 20])"), "[[0, 10], [1, 20]]");
        match eval_value("enumerate([10, 20])") {
            Value::List(items) => match &items[0] {
                Value::List(pair) => assert!(matches!(pair[0], Value::Number(Number::Int(0))), "{:?}", pair[0]),
                other => panic!("expected pair list, got {}", other.repr()),
            },
            other => panic!("expected list, got {}", other.repr()),
        }
        assert_error("enumerate(1)", "enumerate() expects a list, string, map or bytes, got number");
        assert_int("[10, 20].index(20)", 1);
        assert_int("[1, 1, 2].count(1)", 2);
        assert_int("\"abc\".find(\"b\")", 1);
        assert_int("\"abc\".find(\"z\")", -1);
        assert_int("[1, 2].length()", 2);
        assert_int("\"abc\".length()", 3);
    }

    #[test]
    fn sort_uses_exact_mixed_ordering() {
        assert_eq!(
            eval_repr("l = [9007199254740993, 9007199254740992.0]\nl.sort()\nl"),
            "[9007199254740992, 9007199254740993]"
        );
    }

    #[test]
    fn numeric_errors_carry_spec_kinds() {
        // Error-kind mechanism (upstream err_kind): numeric/runtime sites keep
        // their messages/lines and carry the SPEC 6.2/11.4 kind categories.
        let cases: &[(&str, &str)] = &[
            ("x = 9223372036854775807 + 1", "value:integer overflow"),
            ("x = -9223372036854775807 - 1; x = -x", "value:integer overflow"),
            ("x = 1 / 0", "zero_division:division by zero"),
            ("x = 5 % 0", "zero_division:division by zero (in '%')"),
            ("x = 1.5 & 1", "value:bitwise operand must be an integer"),
            ("x = \"a\" & 1", "type:bitwise operand must be a number, got string"),
            ("x = ~1.5", "value:bitwise operand must be an integer"),
            ("x = 1 << 64", "value:shift count out of range"),
            ("x = integer(1e30)", "value:cannot convert number to integer"),
            ("x = integer(\"abc\")", "value:invalid integer: \"abc\""),
            ("x = integer(none)", "type:cannot convert none to integer"),
            ("x = float(\"abc\")", "value:invalid float: \"abc\""),
            ("x = float(none)", "type:cannot convert none to float"),
            ("x = abs(\"a\")", "type:abs() argument must be a number, got string"),
            ("x = abs(-9223372036854775807 - 1)", "value:integer overflow"),
            ("x = range(0, 10000001)", "value:range() is too large"),
            ("x = range(0, 10, 0)", "value:range() step must not be zero"),
            ("x = \"a\" * 1000001", "value:repeat count is too large"),
            ("x = \"a\" + 1", "type:cannot add string and number"),
            ("x = 1 < \"a\"", "type:cannot compare number and string"),
            ("x = float(\"NaN\") < 1", "value:cannot compare NaN"),
            ("x = [1][5]", "index:index out of bounds: 5 (length 1)"),
            ("x = [1][1.5]", "value:index must be an integer"),
            ("m = {}; m[float(\"NaN\")] = 1", "value:cannot use NaN as a map key"),
            ("x = exit(1.5)", "value:exit() argument must be an integer"),
        ];
        for &(stmt, expected) in cases {
            let source = format!(
                "s = \"\"\ntry {{ {} }} catch e {{ s = e.kind + \":\" + e.message }}\ns",
                stmt
            );
            assert_eq!(eval_display(&source), expected, "source: {}", source);
        }
    }

    fn value_of(source: &str) -> Value {
        run_source(source).unwrap().expect("value")
    }

    #[test]
    fn trailing_operators_evaluate_on_next_line() {
        assert!(matches!(value_of("x = 10 -\n3\nx"), Value::Number(Number::Int(7))));
        assert!(matches!(value_of("x = 2 **\n3\nx"), Value::Number(Number::Int(8))));
        assert!(matches!(value_of("x = 1\nx +=\n5\nx"), Value::Number(Number::Int(6))));
        assert!(matches!(value_of("x = 1\nx *=\n4\nx"), Value::Number(Number::Int(4))));
        assert!(matches!(value_of("x = true and\nfalse\nx"), Value::Bool(false)));
        assert!(matches!(value_of("x = not\nfalse\nx"), Value::Bool(true)));
        assert!(matches!(value_of("x = -\n5\nx"), Value::Number(Number::Int(-5))));
        assert!(matches!(value_of("x = 2 in\n[1, 2]\nx"), Value::Bool(true)));
        assert!(matches!(value_of("x = 1 ==\n1\nx"), Value::Bool(true)));
    }

    #[test]
    fn fluent_chain_on_next_lines_evaluates() {
        assert!(matches!(value_of("s = \"  ABC \"\n.strip()\n.lower()\ns"), Value::Str(s) if s.as_str() == "abc"));
        assert!(matches!(value_of("s = \"  AB \"\nt = s.\nstrip()\nt"), Value::Str(s) if s.as_str() == "AB"));
        assert!(matches!(value_of("x = .5\nx"), Value::Number(Number::Float(0.5))));
    }

    #[test]
    fn else_and_brace_on_next_line_evaluate() {
        assert!(matches!(value_of("x = 0\nif false { x = 1 }\nelse { x = 2 }\nx"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("x = 0\nif false { x = 1 }\nelse if true { x = 3 }\nelse { x = 2 }\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("x = 0\nif true\n{\n x = 3\n}\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("x = 0\nwhile x < 2\n{\n x += 1\n}\nx"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("x = 0\nfor i in [1, 2]\n{\n x += i\n}\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("function f()\n{\n return 9\n}\nf()"), Value::Number(Number::Int(9))));
        assert!(matches!(value_of("x = 0\nif false { x = 1 } else\n{ x = 4 }\nx"), Value::Number(Number::Int(4))));
    }

    #[test]
    fn paren_or_bracket_on_new_line_starts_new_statement_when_run() {
        // If "(note)" were parsed as a call of callee, callee would append 1.
        let log = value_of("log = []\nfunction callee(x) { log.append(1) return 0 }\nfunction note() { log.append(2) return 0 }\ncallee\n(note)\nlog");
        assert_eq!(log.repr(), "[]");
        // If "[0]" indexed the result of f(), this would be a runtime error.
        assert!(matches!(value_of("function f() { return 5 }\nf()\n[0]\n7"), Value::Number(Number::Int(7))));
        // x = y is complete before the destructuring assignment on the next line.
        assert!(matches!(value_of("pair = [7, 8]\nx = 0\n[a, b] = pair\na + b"), Value::Number(Number::Int(15))));
    }

    #[test]
    fn leading_operators_when_run() {
        let err = run_source("a = 1\n+ a\n").unwrap_err();
        assert!(err.msg.contains("2:1: expected expression, found Plus"), "{}", err.msg);
        let err = run_source("a = true\nand false\n").unwrap_err();
        assert!(err.msg.contains("2:1: expected expression, found 'and'"), "{}", err.msg);
        // "- x" is a separate unary-negation statement, so x keeps its value.
        assert!(matches!(value_of("x = 5\n- x\nx"), Value::Number(Number::Int(5))));
    }

    #[test]
    fn return_same_line_vs_next_line_when_run() {
        assert!(matches!(value_of("function f() { return 5 }\nf()"), Value::Number(Number::Int(5))));
        assert!(matches!(value_of("function f() {\n return\n 5\n}\nf()"), Value::None));
        assert!(matches!(value_of("function f(c) { return if c { 1 } else { 2 } }\nf(true)"), Value::Number(Number::Int(1))));
        assert!(matches!(value_of("function f(c) { return if c { 1 } else { 2 } }\nf(false)"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("function f() { return function() { return 7 } }\ng = f()\ng()"), Value::Number(Number::Int(7))));
        let err = run_source("return 5\n").unwrap_err();
        assert!(err.msg.contains("'return' outside a function"), "{}", err.msg);
    }

    #[test]
    fn multiline_containers_and_comments_when_run() {
        assert_eq!(value_of("x = [\n1,\n2,\n]\nx").repr(), "[1, 2]");
        assert!(matches!(value_of("m = {\"a\":\n42}\nm[\"a\"]"), Value::Number(Number::Int(42))));
        assert!(matches!(value_of("m = {\n\"b\": 2\n}\nm[\"b\"]"), Value::Number(Number::Int(2))));
        assert!(matches!(value_of("y = max(\n3,\n9\n)\ny"), Value::Number(Number::Int(9))));
        assert!(matches!(value_of("x = (10\n+ 5)\nx"), Value::Number(Number::Int(15))));
        assert!(matches!(value_of("x = 1 /* multi\nline */ + 2\nx"), Value::Number(Number::Int(3))));
        assert!(matches!(value_of("function f() {\n return /* c\n*/ 5\n}\nf()"), Value::Number(Number::Int(5))));
    }

    #[test]
    fn if_expression_and_arrow_continuations_when_run() {
        assert!(matches!(value_of("x = if true {\n 10\n}\nelse {\n 20\n}\nx"), Value::Number(Number::Int(10))));
        assert!(matches!(value_of("x = if false {\n 10\n}\nelse {\n 20\n}\nx"), Value::Number(Number::Int(20))));
        assert!(matches!(value_of("f = x =>\n x + 1\nf(4)"), Value::Number(Number::Int(5))));
        assert!(matches!(value_of("g = (a, b) => a +\n b\ng(1, 2)"), Value::Number(Number::Int(3))));
    }

    #[test]
    fn semicolons_when_run() {
        assert!(matches!(value_of("x = 1; y = 2;;\nx + y"), Value::Number(Number::Int(3))));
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
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(1)) }]),
                }),
                op: AssignOp::Set,
                value: Expr {
                    line: 1,
                    kind: ExprKind::List(vec![Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(2)) }]),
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
                value: Expr { line: 1, kind: ExprKind::NumberLit(Number::Int(2)) },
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



    fn display_of(source: &str) -> String {
        let value = run_source(source).unwrap_or_else(|e| panic!("run failed: {e}")).expect("value");
        format!("{value}")
    }

    #[test]
    fn elif_statement_selects_each_branch_and_else() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three"), (4, "other")] {
            let source = format!(
                "x = {x}\nresult = \"unset\"\nif x == 1 {{\n  result = \"one\"\n}} elif x == 2 {{\n  result = \"two\"\n}} elif x == 3 {{\n  result = \"three\"\n}} else {{\n  result = \"other\"\n}}\nresult"
            );
            assert_eq!(display_of(&source), expected, "x={x}");
        }
    }

    #[test]
    fn bitwise_and_numbers_with_newline_continuations() {
        // Trailing bitwise/shift operators continue onto the next line.
        assert_int("x = 5 &\n3\nx", 1);
        assert_int("x = 1 |\n2 & 3\nx", 3);
        assert_int("x = 1 <<\n4\nx", 16);
        assert_int("x = 256 >>\n4\nx", 16);
        assert_int("x = ~\n5\nx", -6);
        assert_int("x = 9007199254740992 +\n1\nx", 9007199254740993);
        // Inside parentheses newlines are ignored, even before an operator.
        assert_int("x = (5 &\n3)\nx", 1);
        assert_int("x = (1\n| 2)\nx", 3);
        // Fluent chains on following lines compose with number results.
        assert_int("x = \" 42 \"\n.strip()\n.length()\nx", 2);
        assert_display("x = 4 /\n2\nx", "2");
        assert_display("x = 1 <\n2\nx", "true");
        // A leading bitwise/comparison operator does not continue the statement.
        assert_error("x = 5\n& 3\nx", "expected expression");
        assert_error("x = 1\n| 2\nx", "expected expression");
        // Chaining is still rejected across newlines.
        assert_error("x = 1 <\n2 <\n3\nx", "comparison operators cannot be chained");
        assert_error("x = 1 ==\n1 ==\ntrue\nx", "comparison operators cannot be chained");
    }
    #[test]
    fn bytes_values_are_exact_integers_and_keys() {
        assert_int("b = b\"\\x00\\xff\"\nb[1]", 255);
        assert_int("b\"\\xff\"[0] & 15", 15);
        assert_int("length(b\"abc\")", 3);
        assert_int("enumerate(b\"ab\")[1][0]", 1);
        assert_int("enumerate(b\"ab\")[1][1]", 98);
        assert_eq!(eval_repr("b = b\"ab\" + b\"cd\"\nb"), "b\"abcd\"");
        assert_eq!(eval_repr("l = [b\"b\", b\"a\"]\nl.sort()\nl"), "[b\"a\", b\"b\"]");
        assert_display("m = {b\"k\": 1}\nm[b\"k\"]", "1");
        assert_eq!(eval_repr("b = bytes([65.0, 66])\nb"), "b\"AB\"");
        assert_error("b = bytes([256])", "byte value must be in 0..255");
        assert_error("b = bytes([1.5])", "byte must be an integer");
    }
    #[test]
    fn chained_comparisons_are_rejected_through_interpreter() {
        let cases: &[(&str, &str)] = &[
            ("1 < 2 < 3", "1:7: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("a < b == c", "1:7: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("a == b < c", "1:8: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("x in ys in zs", "1:9: comparison operators cannot be chained; use parentheses to group comparisons"),
            ("not a == b == c", "1:12: comparison operators cannot be chained; use parentheses to group comparisons"),
            (
                "a = 1\nb = 2\nc = 3\na == b == c",
                "4:8: comparison operators cannot be chained; use parentheses to group comparisons",
            ),
        ];
        for &(source, expected) in cases {
            let err = run_source(source).unwrap_err();
            assert_eq!(err.msg, expected, "source: {:?}", source);
        }
    }
    #[test]
    fn normal_comparisons_equality_and_membership_still_work() {
        let cases: &[(&str, bool)] = &[
            ("1 < 2", true),
            ("2 <= 2", true),
            ("3 > 4", false),
            ("3 >= 3", true),
            ("1 != 2", true),
            ("1 == 1", true),
            ("1 + 2 == 3", true),
            ("2 * 3 > 5", true),
            ("1 + 2 < 3 + 4", true),
            ("1 < 2 and 2 < 3", true),
            ("1 < 2 and 3 < 2", false),
            ("not 1 == 1", false),
            ("not 1 == 2", true),
            ("not 1 in [1, 2]", false),
            ("2 in [1, 2, 3]", true),
            ("4 in [1, 2, 3]", false),
            ("ys = [1, 2]\n2 in ys and 1 in ys", true),
            ("\"a\" in \"abc\"", true),
        ];
        for &(source, expected) in cases {
            let value = run_source(source).unwrap().expect("value");
            assert!(
                matches!(value, Value::Bool(actual) if actual == expected),
                "{:?} evaluated to {}, expected {}",
                source,
                value.repr(),
                expected
            );
        }
    }

    #[test]
    fn for_loop_in_keyword_still_parses() {
        let value = run_source("total = 0\nfor x in [1, 2, 3] { total = total + x }\ntotal")
            .unwrap()
            .expect("value");
        assert!(matches!(value, Value::Number(Number::Int(6))), "{}", value.repr());
    }

    #[test]
    fn parenthesized_comparisons_still_work() {
        let cases: &[(&str, bool)] = &[
            ("(1 < 2) == true", true),
            ("(1 < 2) == false", false),
            ("(1 == 1) == true", true),
            ("not (1 == 1) == false", true),
            ("(2 in [1, 2]) == true", true),
            ("x = 3; (x == 3) == true", true),
            ("a = 1; b = 1; c = true; (a == b) == c", true),
        ];
        for &(source, expected) in cases {
            let value = run_source(source).unwrap().expect("value");
            assert!(
                matches!(value, Value::Bool(actual) if actual == expected),
                "{:?} evaluated to {}, expected {}",
                source,
                value.repr(),
                expected
            );
        }
    }

    fn nan_key_error(source: &str) {
        let err = run_source(source).unwrap_err();
        assert_eq!(err.msg, "cannot use NaN as a map key", "source: {source}");
        assert_eq!(err.kind, "value", "source: {source}");
    }

    fn nan_ok(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing expression value")
    }

    #[test]
    fn nan_map_keys_rejected_in_literals_and_indexing() {
        for source in [
            // Map literals: direct, nested list, map-as-key carrying NaN as a value.
            "m = {float(\"NaN\"): 1}",
            "m = {[float(\"NaN\")]: 1}",
            "m = {[1, [float(\"NaN\")]]: 1}",
            "m = {{\"a\": float(\"NaN\")}: 1}",
            "m = {{\"a\": [float(\"NaN\")]}: 1}",
            "m = {[{\"a\": float(\"NaN\")}]: 1}",
            "m = {\"a\": 1, float(\"NaN\"): 2}",
            // Index reads.
            "m = {\"a\": 1}\nm[float(\"NaN\")]",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]]",
            "m = {\"a\": 1}\nm[[1, [float(\"NaN\")]]]",
            "m = {\"a\": 1}\nm[{\"a\": float(\"NaN\")}]",
            // Index assignment: final and intermediate segments.
            "m = {\"a\": 1}\nm[float(\"NaN\")] = 2",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]] = 2",
            "m = {\"a\": 1}\nm[{\"b\": [float(\"NaN\")]}] = 2",
            "m = {\"a\": {\"b\": 1}}\nm[[float(\"NaN\")]][\"b\"] = 2",
            "m = {\"a\": {\"b\": 1}}\nm[\"a\"][[float(\"NaN\")]][\"b\"] = 2",
            // Compound assignment: final and intermediate segments.
            "m = {\"a\": 1}\nm[float(\"NaN\")] += 2",
            "m = {\"a\": 1}\nm[[float(\"NaN\")]] += 2",
            "m = {\"a\": {\"b\": 1}}\nm[\"a\"][[float(\"NaN\")]][\"b\"] += 2",
            // Membership against a map.
            "m = {\"a\": 1}\nfloat(\"NaN\") in m",
            "m = {\"a\": 1}\n[float(\"NaN\")] in m",
            "m = {\"a\": 1}\n{\"x\": float(\"NaN\")} in m",
        ] {
            nan_key_error(source);
        }
    }

    #[test]
    fn nan_map_keys_rejected_in_map_methods() {
        for source in [
            "m = {\"a\": 1}\nm.get(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.get(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.get([float(\"NaN\")], 0)",
            "m = {\"a\": 1}\nm.set(float(\"NaN\"), 2)",
            "m = {\"a\": 1}\nm.set([1, float(\"NaN\")], 2)",
            "m = {\"a\": 1}\nm.set({\"x\": float(\"NaN\")}, 2)",
            "m = {\"a\": 1}\nm.contains(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.has([float(\"NaN\")])",
            "m = {\"a\": 1}\nm.pop(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.pop(float(\"NaN\"))",
            "m = {\"a\": 1}\nm.remove(float(\"NaN\"), 0)",
            "m = {\"a\": 1}\nm.remove([float(\"NaN\")])",
            "m = {\"a\": {}}\nm[\"a\"].set(float(\"NaN\"), 1)",
            "m = {\"a\": {\"b\": 1}}\nm[[float(\"NaN\")]].get(\"b\")",
            "{}.get(float(\"NaN\"), 0)",
            "{}.set(float(\"NaN\"), 1)",
        ] {
            nan_key_error(source);
        }
    }

    #[test]
    fn nan_variable_keys_rejected_everywhere() {
        let prelude = "nan = float(\"NaN\")\n";
        for tail in [
            "m = {nan: 1}",
            "m = {[nan]: 1}",
            "m = {\"a\": 1}\nm[nan]",
            "m = {\"a\": 1}\nm[[nan]]",
            "d = {\"a\": 1}\nd[nan] = 1",
            "d = {\"a\": 1}\nd[[nan]] = 1",
            "d = {\"a\": 1}\nd[nan] += 1",
            "m = {\"a\": 1}\nnan in m",
            "m = {\"a\": 1}\nm.get(nan)",
            "m = {\"a\": 1}\nm.get(nan, 0)",
            "m = {\"a\": 1}\nm.set(nan, 1)",
            "m = {\"a\": 1}\nm.contains(nan)",
            "m = {\"a\": 1}\nm.has(nan)",
            "m = {\"a\": 1}\nm.pop(nan, 0)",
            "m = {\"a\": 1}\nm.remove(nan)",
        ] {
            nan_key_error(&format!("{prelude}{tail}"));
        }
    }

    #[test]
    fn nan_values_and_safe_keys_still_work() {
        // NaN as a map value, in a list, and in a nested map value is fine.
        assert!(matches!(nan_ok("m = {\"a\": float(\"NaN\")}\nm[\"a\"]"), Value::Number(n) if n.is_nan()));
        assert!(matches!(nan_ok("[float(\"NaN\"), 1][0]"), Value::Number(n) if n.is_nan()));
        assert!(matches!(nan_ok("m = {\"k\": {\"a\": float(\"NaN\")}}\nm[\"k\"][\"a\"]"), Value::Number(n) if n.is_nan()));
        // Safe composite keys: lists and maps without NaN.
        assert!(matches!(nan_ok("m = {[1, [2, 3]]: 5}\nm[[1, [2, 3]]]"), Value::Number(Number::Int(5))));
        assert!(matches!(nan_ok("m = {{\"a\": 1}: 5}\nm[{\"a\": 1}]"), Value::Number(Number::Int(5))));
        // Safe scalar keys: bool, none, string, non-integer float, function.
        assert!(matches!(nan_ok("m = {true: 1, none: 2, \"x\": 3, 1.5: 4}\nm[true] + m[none] + m[\"x\"] + m[1.5]"), Value::Number(Number::Int(10))));
        assert!(matches!(nan_ok("function f() { return 1 }\nm = {f: 7}\nm[f]"), Value::Number(Number::Int(7))));
        // Duplicate folding and ordinary map operations are unchanged.
        assert!(matches!(nan_ok("m = {\"a\": 1, \"a\": 2}\nm[\"a\"] + length(m)"), Value::Number(Number::Int(3))));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.get(\"missing\", 42)"), Value::Number(Number::Int(42))));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.contains(\"a\")"), Value::Bool(true)));
        assert!(matches!(nan_ok("m = {}\nm.set(\"a\", 3)\nm[\"a\"]"), Value::Number(Number::Int(3))));
        assert!(matches!(nan_ok("\"a\" in {\"a\": 1}"), Value::Bool(true)));
        // Equality and list membership are unchanged (NaN != NaN, not rejected).
        assert!(matches!(nan_ok("float(\"NaN\") == float(\"NaN\")"), Value::Bool(false)));
        assert!(matches!(nan_ok("[float(\"NaN\")] == [float(\"NaN\")]"), Value::Bool(false)));
        assert!(matches!(nan_ok("float(\"NaN\") in [float(\"NaN\")]"), Value::Bool(false)));
        assert!(matches!(nan_ok("{\"a\": float(\"NaN\")} == {\"a\": float(\"NaN\")}"), Value::Bool(false)));
    }

    #[test]
    fn non_map_nan_uses_keep_existing_errors() {
        let err = run_source("[10, 20][float(\"NaN\")]").unwrap_err();
        assert!(err.msg.contains("index must be an integer"), "{}", err.msg);
        let err = run_source("\"ab\"[float(\"NaN\")]").unwrap_err();
        assert!(err.msg.contains("index must be an integer"), "{}", err.msg);
        let err = run_source("{\"a\": 1}[\"b\"]").unwrap_err();
        assert!(err.msg.contains("key not found"), "{}", err.msg);
    }

    fn run_on(interp: &mut Interpreter, source: &str) -> IResult<Option<Value>> {
        let tokens = lexer::lex(source).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        let stmts = parser::parse(tokens).map_err(|e| RuntimeError::new(0, e.to_string()))?;
        interp.run_repl(&stmts)
    }

    #[test]
    fn failed_nan_key_operations_do_not_mutate_the_map() {
        let mut interp = Interpreter::new();
        run_on(&mut interp, "d = {\"a\": 1}").unwrap();
        for source in [
            "d[float(\"NaN\")] = 2",
            "d[[float(\"NaN\")]] = 2",
            "d[float(\"NaN\")] += 2",
            "d.set(float(\"NaN\"), 2)",
            "d.pop(float(\"NaN\"), 0)",
            "d.remove(float(\"NaN\"), 0)",
        ] {
            let err = run_on(&mut interp, source).unwrap_err();
            assert_eq!(err.msg, "cannot use NaN as a map key", "source: {source}");
            assert_eq!(err.kind, "value", "source: {source}");
            let len = run_on(&mut interp, "length(d)").unwrap().expect("length");
            assert!(matches!(len, Value::Number(Number::Int(1))), "source: {source}");
            let a = run_on(&mut interp, "d[\"a\"]").unwrap().expect("d[a]");
            assert!(matches!(a, Value::Number(Number::Int(1))), "source: {source}");
        }
    }

    #[test]
    fn nan_key_validation_happens_after_rhs_and_index_evaluation() {
        // SPEC 6.5: RHS first, then index sub-expressions, then validation.
        let mut interp = Interpreter::new();
        run_on(
            &mut interp,
            "log = []\nfunction rhs() {\n  log.append(\"rhs\")\n  return 2\n}\nfunction idx() {\n  log.append(\"idx\")\n  return [float(\"NaN\")]\n}\nd = {}",
        )
        .unwrap();
        let err = run_on(&mut interp, "d[idx()] = rhs()").unwrap_err();
        assert_eq!(err.msg, "cannot use NaN as a map key");
        assert_eq!(err.kind, "value");
        let order = run_on(&mut interp, "log[0] + \",\" + log[1]").unwrap().expect("order");
        assert!(matches!(&order, Value::Str(s) if s.as_str() == "rhs,idx"), "{}", order.repr());
        let len = run_on(&mut interp, "length(d)").unwrap().expect("length");
        assert!(matches!(len, Value::Number(Number::Int(0))));
    }

    #[test]
    fn elif_statement_without_else_and_first_truthy_wins() {
        assert_eq!(
            display_of("result = \"unset\"\nif true {\n  result = \"first\"\n} elif true {\n  result = \"elif\"\n} else {\n  result = \"else\"\n}\nresult"),
            "first"
        );
        assert_eq!(
            display_of("result = \"unset\"\nif false {\n  result = \"first\"\n} elif false {\n  result = \"elif\"\n}\nresult"),
            "unset"
        );
    }

    #[test]
    fn elif_expression_chains_and_missing_else_is_none() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three")] {
            let source = format!("x = {x}\ny = if x == 1 {{ \"one\" }} elif x == 2 {{ \"two\" }} elif x == 3 {{ \"three\" }} else {{ \"other\" }}\ny");
            assert_eq!(display_of(&source), expected, "x={x}");
        }
        assert_eq!(display_of("x = 9\ny = if x == 1 { \"one\" } elif x == 2 { \"two\" } else { \"other\" }\ny"), "other");
        let missing = run_source("y = if false { \"one\" } elif false { \"two\" }\ny").expect("run").expect("value");
        assert!(matches!(missing, Value::None), "{}", missing.repr());
        assert_eq!(display_of("y = if false { \"one\" } elif false { \"two\" }\ny"), "none");
    }

    #[test]
    fn elif_mixes_with_else_if_in_statements_and_expressions() {
        assert_eq!(
            display_of("x = 3\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n} else if x == 2 {\n  result = \"two\"\n} elif x == 3 {\n  result = \"three\"\n} else {\n  result = \"other\"\n}\nresult"),
            "three"
        );
        assert_eq!(
            display_of("x = 3\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n} elif x == 2 {\n  result = \"two\"\n} else if x == 3 {\n  result = \"three\"\n} else {\n  result = \"other\"\n}\nresult"),
            "three"
        );
        assert_eq!(display_of("x = 3\ny = if x == 1 { 1 } else if x == 2 { 2 } elif x == 3 { 3 } else { 4 }\ny"), "3");
        assert_eq!(display_of("x = 3\ny = if x == 9 { 9 } elif x == 8 { 8 } else if x == 3 { 33 } else { 44 }\ny"), "33");
        assert_eq!(
            display_of("x = 2\ny = if x == 1 { \"one\" } elif x == 2 { \"two\" }\ny"),
            display_of("x = 2\ny = if x == 1 { \"one\" } else if x == 2 { \"two\" }\ny")
        );
    }

    #[test]
    fn elif_conditions_run_in_order_only_until_truthy() {
        let source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\nx = 0\nif check(\"a\", false) {\n  x = 1\n} elif check(\"b\", true) {\n  x = 2\n} elif check(\"c\", true) {\n  x = 3\n} else {\n  x = 4\n}\n[x, log]";
        assert_eq!(display_of(source), "[2, {\"a\": true, \"b\": true}]");
        let expr_source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\ny = if check(\"d\", true) { \"picked\" } elif check(\"e\", true) { \"no\" } else { \"else\" }\nresult = [y, log]\nresult";
        assert_eq!(display_of(expr_source), "[\"picked\", {\"d\": true}]");
        let falsy_source = "log = {}\nfunction check(name, result) {\n  log[name] = true\n  return result\n}\nz = if check(\"f\", false) { \"no\" } elif check(\"g\", false) { \"no\" }\nresult = [z, log]\nresult";
        assert_eq!(display_of(falsy_source), "[none, {\"f\": true, \"g\": true}]");
    }

    #[test]
    fn elif_expression_evaluates_only_the_selected_branch() {
        let source = "log = {}\nfunction boom() {\n  log[\"boom\"] = true\n  return \"boom\"\n}\na = if true { \"ok\" } elif boom() == \"boom\" { \"bad\" } else { boom() }\nb = if false { boom() } elif true { \"elif-ok\" } else { boom() }\nresult = [a, b, log]\nresult";
        assert_eq!(display_of(source), "[\"ok\", \"elif-ok\", {}]");
    }

    #[test]
    fn elif_and_else_may_start_a_new_line_after_the_closing_brace() {
        let stmt = "x = 2\nresult = \"unset\"\nif x == 1 {\n  result = \"one\"\n}\nelif x == 2 {\n  result = \"two\"\n}\nelse {\n  result = \"other\"\n}\nresult";
        assert_eq!(display_of(stmt), "two");
        let expr = "x = 2\ny = if x == 1 { \"one\" }\nelif x == 2 { \"two\" }\nelse { \"other\" }\ny";
        assert_eq!(display_of(expr), "two");
    }

    #[test]
    fn elif_conditions_use_truthiness() {
        let source = "a = if 0 { \"zero\" } elif true { \"no\" } else { \"else\" }\nb = if none { \"no\" } elif \"\" { \"empty\" } else { \"else\" }\nc = if false { \"no\" } elif none { \"no\" } else { \"else\" }\nresult = [a, b, c]\nresult";
        assert_eq!(display_of(source), "[\"zero\", \"empty\", \"else\"]");
        let stmt = "result = \"unset\"\nif 0 {\n  result = \"zero\"\n} elif true {\n  result = \"no\"\n}\nresult";
        assert_eq!(display_of(stmt), "zero");
    }

    #[test]
    fn elif_inside_functions_loops_and_return() {
        let classify = "function classify(n) {\n  if n < 0 {\n    return \"neg\"\n  } elif n == 0 {\n    return \"zero\"\n  } elif n == 1 {\n    return \"one\"\n  }\n  return \"big\"\n}\n[classify(-1), classify(0), classify(1), classify(2)]";
        assert_eq!(display_of(classify), "[\"neg\", \"zero\", \"one\", \"big\"]");
        let ret = "function f(x) {\n  return if x == 1 { \"one\" } elif x == 2 { \"two\" } else { \"other\" }\n}\n[f(1), f(2), f(3)]";
        assert_eq!(display_of(ret), "[\"one\", \"two\", \"other\"]");
        let break_loop = "x = 0\nwhile true {\n  x = x + 1\n  if x == 1 {\n    y = \"one\"\n  } elif x == 2 {\n    break\n  } else {\n    y = \"other\"\n  }\n}\n[x, y]";
        assert_eq!(display_of(break_loop), "[2, \"one\"]");
    }

    #[test]
    fn identifiers_containing_elif_are_not_keywords() {
        assert_eq!(display_of("elifx = 5\nmyelif = 6\nelifx + myelif"), "11");
    }

    #[test]
    fn elif_else_on_new_lines_evaluate() {
        for (x, expected) in [(1, "one"), (2, "two"), (3, "three"), (4, "other")] {
            let source = format!(
                "x = {x}\nresult = \"unset\"\nif x == 1 {{\n  result = \"one\"\n}}\nelif x == 2 {{\n  result = \"two\"\n}}\nelif x == 3 {{\n  result = \"three\"\n}}\nelse {{\n  result = \"other\"\n}}\nresult"
            );
            assert_eq!(display_of(&source), expected, "x={x}");
        }
        assert!(matches!(value_of("x = 2\ny = if x == 1 { 10 }\nelif x == 2 { 20 }\nelse { 30 }\ny"), Value::Number(Number::Int(20))));
    }

    #[test]
    fn catch_finally_on_new_lines_evaluate() {
        assert!(matches!(value_of("result = \"\"\ntry { throw \"boom\" }\ncatch e { result = e.message }\nresult"), Value::Str(s) if s.as_str() == "boom"));
        assert!(matches!(value_of("result = \"\"\ntry { throw \"boom\" }\ncatch e { result = e.kind }\nresult"), Value::Str(s) if s.as_str() == "user"));
        assert!(matches!(value_of("x = 0\ntry { x = 1 }\nfinally { x = x + 10 }\nx"), Value::Number(Number::Int(11))));
        assert!(matches!(value_of("x = 0\ntry { throw \"e\" }\ncatch e { x = 2 }\nfinally { x = x + 10 }\nx"), Value::Number(Number::Int(12))));
        assert!(matches!(value_of("result = \"\"\ntry\n{\n throw\n \"zap\"\n}\ncatch e\n{\n result = e.message\n}\nresult"), Value::Str(s) if s.as_str() == "zap"));
    }

    #[test]
    fn return_inside_catch_and_newline_rule() {
        assert!(matches!(value_of("function f() {\n try { throw \"x\" }\n catch e { return 7 }\n return 9\n}\nf()"), Value::Number(Number::Int(7))));
        assert!(matches!(value_of("function f() {\n try { throw \"x\" }\n catch e { return\n 7 }\n return 9\n}\nf()"), Value::None));
    }

    #[test]
    fn chained_comparisons_across_lines_are_rejected_when_run() {
        let err = run_source("a = 1\nb = 2\nc = 3\na == b\n== c").unwrap_err();
        assert_eq!(err.msg, "5:1: comparison operators cannot be chained; use parentheses to group comparisons");
        let err = run_source("x = (1 < 2\n< 3)").unwrap_err();
        assert!(err.msg.contains("comparison operators cannot be chained"), "{}", err.msg);
    }
    #[test]
    fn formatted_strings_with_newline_termination_when_run() {
        assert!(matches!(value_of("name = \"ada\"\nx = f\"hi {name}\"\nx"), Value::Str(s) if s.as_str() == "hi ada"));
        assert!(matches!(value_of("x = f\"a\" +\n\"b\"\nx"), Value::Str(s) if s.as_str() == "ab"));
        assert!(matches!(value_of("s = \" AB \"\nx = f\" {s} \"\n.strip()\nx"), Value::Str(s) if s.as_str() == "AB"));
        assert!(matches!(value_of("name = \"ada\"\nx = [\nf\"{name}\",\n]\nx[0]"), Value::Str(s) if s.as_str() == "ada"));
        assert!(matches!(value_of("v = 3\nx = f\"outer {f'inner {v}'}\"\nx"), Value::Str(s) if s.as_str() == "outer inner 3"));
    }

    #[test]
    fn catch_binding_is_function_wide_local_before_try() {
        assert_error(r#"
e = "global"
function f() {
  result = e
  try { throw "boom" } catch e { }
  return result
}
f()
"#, "local variable 'e' is used before assignment");
    }

    #[test]
    fn catch_binding_binds_error_locally_and_remains_after_try() {
        assert_repr(r#"
function f() {
  try { throw "boom" } catch e { note = e.kind }
  return [e.kind, e.message, note]
}
f()
"#, "[\"user\", \"boom\", \"user\"]");
        assert_repr(r#"
e = "global"
function f() {
  try { throw "x" } catch e { }
  return e.kind
}
f()
"#, "\"user\"");
    }

    #[test]
    fn elif_branches_share_the_function_frame() {
        assert_repr(r#"
function f(x) {
  if x == 1 { y = "one" } elif x == 2 { y = "two" } else { y = "other" }
  return y
}
[f(1), f(2), f(3)]
"#, "[\"one\", \"two\", \"other\"]");
        assert_error(r#"
y = "global"
function f(x) {
  result = y
  if x == 1 { y = "one" } elif x == 2 { y = "two" }
  return result
}
f(2)
"#, "local variable 'y' is used before assignment");
    }

    #[test]
    fn finally_return_flow_and_finally_bindings_remain_bound() {
        assert_repr(r#"
g = []
function f() {
  try { g.append("t"); return 7 } finally { g.append("f") }
}
r = f()
result = [r, g]
result
"#, "[7, [\"t\", \"f\"]]");
        assert_number(r#"
function f() {
  try { throw "x" } catch e { } finally { z = 5 }
  return z
}
f()
"#, 5.0);
    }

    #[test]
    fn closure_captures_catch_binding_and_uninitialized_catch_suppresses() {
        assert_repr(r#"
function f() {
  try { throw "hi" } catch e { g = () => e.message }
  return g()
}
f()
"#, "\"hi\"");
        assert_error(r#"
function f() {
  g = () => e
  try { throw "hi" } catch e { }
  return g()
}
f()
"#, "local variable 'e' is used before assignment");
    }

    #[test]
    fn scoping_error_kinds_match_upstream_catalogue() {
        assert_repr(r#"
function outer() {
  xs = [1]
  function inner() {
    try { xs.append(2) } catch e { return [e.kind, e.message] }
    return ["no-error"]
  }
  return inner()
}
outer()
"#, "[\"immutable\", \"cannot mutate captured binding 'xs' (captured by value; use a cell)\"]");
        assert_repr(r#"
x = 99
function f() {
  try { result = x; x = 1 } catch e { return [e.kind, e.message] }
  return "no-error"
}
f()
"#, "[\"undefined\", \"local variable 'x' is used before assignment\"]");
        assert_repr(r#"
result = "none"
try { print.append(1) } catch e { result = [e.kind, e.message] }
result
"#, "[\"undefined\", \"undefined variable 'print'\"]");
    }

}
