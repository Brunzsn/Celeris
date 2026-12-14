use celeris_core::ast::*;
use celeris_core::error::{err_kind, IResult, RuntimeError};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, validate_map_key, FunctionVal, Value};
use celeris_stdlib::{call_builtin, call_method_on_value, is_builtin, is_mutating_method_name};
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

/// Which binding a place root resolves to, in lookup order (SPEC 6.4).
#[derive(Clone, Copy)]
enum RootKind { Local, Captured, Global, Missing }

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
        // Lexical scoping: only the current call frame is visible. Captured
        // variables were already flattened from the defining scope at function
        // creation time, so caller frames must never be consulted.
        if let Some(frame) = self.frames.last() {
            if let Some(v) = frame.locals.get(name) { return Ok(v.clone()); }
            if let Some(v) = frame.captured.get(name) { return Ok(v.clone()); }
        }
        if let Some(v) = self.globals.get(name) { return Ok(v.clone()); }
        if is_builtin(name) { return Ok(Value::Builtin(name.to_string())); }
        Err(err_kind(line, "undefined", format!("undefined variable '{}'", name)))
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
        let mut cur = self.find_binding_mut(root)
            .ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", root)))?;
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

    /// Resolve a place root to its binding source (locals, then captured
    /// snapshot, then module globals), mirroring `lookup` order.
    fn root_kind(&self, root: &str) -> RootKind {
        if let Some(frame) = self.frames.last() {
            if frame.locals.contains_key(root) { return RootKind::Local; }
            if frame.captured.contains_key(root) { return RootKind::Captured; }
        }
        if self.globals.contains_key(root) { RootKind::Global } else { RootKind::Missing }
    }

    /// Read a place's value from pre-evaluated segments, with the same
    /// errors as evaluating the receiver expression: a `Key` segment on a
    /// non-map is the SPEC 5.5 attribute error, not an indexing error.
    fn read_place_value(&self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = match seg {
                Segment::Index(v) => index_value(&cur, v, line)?,
                Segment::Key(k) => match &cur {
                    Value::Map(pairs) => match map_get(pairs, &Value::str(k.clone())) {
                        Some(v) => v.clone(),
                        None => return Err(err_kind(line, "key", format!("key not found: {:?}", k))),
                    },
                    other => return Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), k))),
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
            ExprKind::Paren(inner) => self.eval(inner),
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
                let func = FunctionVal {
                    name: name.clone(),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured: self.snapshot_captured(),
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

    /// Method dispatch (SPEC 7.1): arguments are evaluated first, left to
    /// right, then the receiver. `copy()` and every read-only (or unknown)
    /// method evaluate the receiver by value and never require a mutable
    /// place. Mutating copy-on-write methods resolve a place-rooted
    /// receiver (Var / Index / Get rooted at a Var) to its root binding:
    /// a local slot or module global is mutated in place (each container
    /// level path-copies via `Rc::make_mut`), a captured binding is
    /// rejected, and a builtin-only root is an undefined variable. A
    /// non-place receiver is evaluated to an owned temporary; the method
    /// is applied to it, its return value is kept, and the mutation is
    /// discarded.
    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[Expr], line: usize) -> IResult<Value> {
        let mut args = Vec::with_capacity(arg_exprs.len());
        for arg in arg_exprs { args.push(self.eval(arg)?); }
        if method == "sort" {
            return self.eval_sort_call(receiver, args, line);
        }
        if method == "copy" || !is_mutating_method_name(method) {
            let mut owned = self.eval(receiver)?;
            return call_method_on_value(&mut owned, method, &args, line);
        }
        if let Some((root, segments)) = self.place_parts(receiver)? {
            let root_kind = self.root_kind(&root);
            if matches!(root_kind, RootKind::Missing) {
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
            }
            // Read and validate the receiver by value first, with SPEC 5.5
            // receiver semantics (not assignment place semantics): a Get
            // segment on a non-map is the attribute error, a string index
            // yields a string the method then rejects by type, and so on.
            // This also surfaces arity / receiver-type errors. Only then
            // is a captured binding rejected, or a local/global place
            // mutated for real.
            let mut clone = self.read_place_value(&root, &segments, line)?;
            let _ = call_method_on_value(&mut clone, method, &args, line)?;
            if matches!(root_kind, RootKind::Captured) {
                return Err(err_kind(line, "value", format!("cannot mutate captured binding '{}' (captured by value; use a cell)", root)));
            }
            let target = self.place_mut(&root, &segments, line)?;
            return call_method_on_value(target, method, &args, line);
        }
        let mut owned = self.eval(receiver)?;
        call_method_on_value(&mut owned, method, &args, line)
    }

    /// `list.sort()` / `list.sort(key_function)`: stable, in place, returns `none`.
    /// Handled here (not in the free-function method dispatch) because calling a
    /// user-supplied key function needs the interpreter.
    fn eval_sort_call(&mut self, receiver: &Expr, args: Vec<Value>, line: usize) -> IResult<Value> {
        arity("sort()", &args, &[0, 1], line)?;
        // The receiver is handled after the arguments (already evaluated by
        // the caller). Place index sub-expressions are evaluated exactly
        // once here (via place_parts) and reused for the write-back below.
        let place = self.place_parts(receiver)?;
        if let Some((root, _)) = &place {
            if matches!(self.root_kind(root), RootKind::Missing) {
                return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
            }
        }
        let base = match &place {
            Some((root, segments)) => self.read_place_value(root, segments, line)?,
            None => self.eval(receiver)?,
        };
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err_kind(line, "type", format!("sort() must be called on a list, got {}", other.type_name()))),
        };

        let mut keys: Vec<Value> = Vec::with_capacity(items.len());
        if args.is_empty() {
            keys.extend(items.iter().cloned());
        } else {
            for item in &items {
                keys.push(self.call_value(&args[0], vec![item.clone()], line)?);
            }
        }
        // Keys must be mutually comparable in our ordering (all numbers, all
        // strings, or all bytes); checking up front lets the sort comparator
        // stay infallible. (There is no bytes value type on this branch yet.)
        if !keys.is_empty()
            && !keys.iter().all(|k| matches!(k, Value::Number(_)))
            && !keys.iter().all(|k| matches!(k, Value::Str(_)))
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
        let sorted: Vec<Value> = order.iter().map(|i| items[*i].clone()).collect();

        // Mutating semantics (SPEC 7.1/7.2): write back only into a mutable
        // place rooted at a local slot or module global.
        match place {
            Some((root, segments)) => match self.root_kind(&root) {
                RootKind::Captured => Err(err_kind(line, "value", format!("cannot mutate captured binding '{}' (captured by value; use a cell)", root))),
                RootKind::Missing => Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
                RootKind::Local | RootKind::Global => {
                    let target = self.place_mut(&root, &segments, line)?;
                    *target.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
                    Ok(Value::None)
                }
            },
            // Temporary receiver: the sorted result is discarded.
            None => Ok(Value::None),
        }
    }

    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                if args.len() != f.params.len() {
                    let name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                    return Err(err_kind(line, "arity", format!("function '{}' expects {} argument(s), got {}", name, f.params.len(), args.len())));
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
        assert!(matches!(value, Value::Number(n) if n == 6.0), "{}", value.repr());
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
        assert!(matches!(nan_ok("m = {[1, [2, 3]]: 5}\nm[[1, [2, 3]]]"), Value::Number(n) if n == 5.0));
        assert!(matches!(nan_ok("m = {{\"a\": 1}: 5}\nm[{\"a\": 1}]"), Value::Number(n) if n == 5.0));
        // Safe scalar keys: bool, none, string, non-integer float, function.
        assert!(matches!(nan_ok("m = {true: 1, none: 2, \"x\": 3, 1.5: 4}\nm[true] + m[none] + m[\"x\"] + m[1.5]"), Value::Number(n) if n == 10.0));
        assert!(matches!(nan_ok("function f() { return 1 }\nm = {f: 7}\nm[f]"), Value::Number(n) if n == 7.0));
        // Duplicate folding and ordinary map operations are unchanged.
        assert!(matches!(nan_ok("m = {\"a\": 1, \"a\": 2}\nm[\"a\"] + length(m)"), Value::Number(n) if n == 3.0));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.get(\"missing\", 42)"), Value::Number(n) if n == 42.0));
        assert!(matches!(nan_ok("m = {\"a\": 1}\nm.contains(\"a\")"), Value::Bool(true)));
        assert!(matches!(nan_ok("m = {}\nm.set(\"a\", 3)\nm[\"a\"]"), Value::Number(n) if n == 3.0));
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
            assert!(matches!(len, Value::Number(n) if n == 1.0), "source: {source}");
            let a = run_on(&mut interp, "d[\"a\"]").unwrap().expect("d[a]");
            assert!(matches!(a, Value::Number(n) if n == 1.0), "source: {source}");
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
        assert!(matches!(len, Value::Number(n) if n == 0.0));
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


    // ---- method dispatch tests (SPEC 5.5, 6.3, 6.4, 7.1-7.6) ----

    fn val(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }
    fn err_msg(source: &str) -> String {
        run_source(source).unwrap_err().msg
    }
    fn num(n: f64) -> Value { Value::Number(n) }
    fn list(items: Vec<Value>) -> Value { Value::list(items) }
    fn s(text: &str) -> Value { Value::str(text.to_string()) }

    #[test]
    fn readonly_methods_work_on_captured_bindings() {
        let got = val(r#"
            function make() {
                xs = [10, 20, 20]
                m = {"a": 1}
                s = " Hi "
                return () => [xs.length(), xs.count(20), xs.index(20), xs.get(-1), m.length(), m.keys(), m.get("a"), m.has("a"), s.strip(), s.upper(), xs.copy()]
            }
            make()()
        "#);
        assert_eq!(got, list(vec![
            num(3.0), num(2.0), num(1.0), num(20.0), num(1.0),
            list(vec![s("a")]), num(1.0), Value::Bool(true),
            s("Hi"), s(" HI "), list(vec![num(10.0), num(20.0), num(20.0)]),
        ]));
    }

    #[test]
    fn readonly_methods_work_on_temporaries_locals_and_globals() {
        assert_eq!(
            val(r#"[[10, 20].length(), {"a": 1}.get("a", 9), "ab".upper(), "abc"[0].upper(), [1, 2].pop()]"#),
            list(vec![num(2.0), num(1.0), s("AB"), s("A"), num(2.0)])
        );
        assert_eq!(
            val("g = [1, 2, 3]
function f(xs) { return [xs.length(), g.length(), xs.get(0)] }
f([9])"),
            list(vec![num(1.0), num(3.0), num(9.0)])
        );
        assert_eq!(val("[10, 20, 30].get(-1)"), num(30.0));
    }

    #[test]
    fn mutating_methods_on_local_places_inside_functions() {
        assert_eq!(
            val(r#"
                function f(xs) {
                    ys = [1]
                    ys.append(2)
                    xs.push(3)
                    m = {}
                    m.set("a", 1)
                    return [xs, ys, m]
                }
                f([9])
            "#),
            list(vec![
                list(vec![num(9.0), num(3.0)]),
                list(vec![num(1.0), num(2.0)]),
                Value::map(vec![(s("a"), num(1.0))]),
            ])
        );
    }

    #[test]
    fn mutating_methods_on_global_places_inside_functions_persist() {
        assert_eq!(
            val(r#"
                g = [1]
                m = {"a": 1}
                function f() {
                    g.append(2)
                    m.set("b", 2)
                }
                f();
                [g, m]
            "#),
            list(vec![
                list(vec![num(1.0), num(2.0)]),
                Value::map(vec![(s("a"), num(1.0)), (s("b"), num(2.0))]),
            ])
        );
    }

    #[test]
    fn mutating_nested_place_path_copies_and_isolates_aliases() {
        assert_eq!(
            val(r#"
                xs = [[1], [2]]
                ys = xs
                xs[0].append(99)
                m = {"inner": [1]}
                n = m
                m.inner.append(2)
                bag = [{"v": [1]}]
                bag2 = bag
                bag[0]["v"].append(5);
                [xs, ys, m, n, bag, bag2]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(99.0)]), list(vec![num(2.0)])]),
                list(vec![list(vec![num(1.0)]), list(vec![num(2.0)])]),
                Value::map(vec![(s("inner"), list(vec![num(1.0), num(2.0)]))]),
                Value::map(vec![(s("inner"), list(vec![num(1.0)]))]),
                list(vec![Value::map(vec![(s("v"), list(vec![num(1.0), num(5.0)]))])]),
                list(vec![Value::map(vec![(s("v"), list(vec![num(1.0)]))])]),
            ])
        );
    }

    #[test]
    fn captured_mutating_methods_are_rejected() {
        assert_eq!(
            err_msg("function make() { xs = [1, 2]; return () => xs.append(3) }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [1, 2]; return () => xs.pop() }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { m = {}; return () => m.set(\"a\", 1) }
make()()"),
            "cannot mutate captured binding 'm' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [[1]]; return () => xs[0].append(2) }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
        assert_eq!(
            err_msg("function make() { xs = [2, 1]; return () => xs.sort() }
make()()"),
            "cannot mutate captured binding 'xs' (captured by value; use a cell)"
        );
    }

    #[test]
    fn temp_receiver_mutation_is_discarded_but_return_value_kept() {
        assert_eq!(val("[1, 2, 3].pop()"), num(3.0));
        assert_eq!(val("([1, 2, 3]).pop()"), num(3.0));
        assert_eq!(
            val("base = [1, 2]\nfunction getbase() { return base }\n(getbase()).append(3)\nbase"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(val("{\"a\": 1}.pop(\"a\")"), num(1.0));
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().append(3)
base"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().pop()
base"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(
            val("base = [1, 2]
function getbase() { return base }
getbase().pop()"),
            num(2.0)
        );
    }

    #[test]
    fn builtin_only_and_undefined_roots() {
        assert_eq!(err_msg("print.append(1)"), "undefined variable 'print'");
        assert_eq!(err_msg("nope.append(1)"), "undefined variable 'nope'");
        assert_eq!(err_msg("nope.length()"), "undefined variable 'nope'");
        assert_eq!(err_msg("print.length()"), "function has no method 'length'");
        assert_eq!(val("print.copy()"), Value::Builtin("print".to_string()));
    }

    #[test]
    fn unknown_method_messages_by_receiver_type() {
        assert_eq!(err_msg("[1].foo()"), "list has no method 'foo'");
        assert_eq!(err_msg("{\"a\": 1}.foo()"), "map has no method 'foo'");
        assert_eq!(err_msg("\"x\".foo()"), "string has no method 'foo'");
        assert_eq!(err_msg("none.foo()"), "none has no method 'foo'");
        assert_eq!(err_msg("true.foo()"), "bool has no method 'foo'");
        assert_eq!(err_msg("(5).foo()"), "number has no method 'foo'");
        assert_eq!(err_msg("function f() { return 1 }
f.foo()"), "function has no method 'foo'");
        assert_eq!(err_msg("print.foo()"), "function has no method 'foo'");
        assert_eq!(err_msg("[1].has(1)"), "list has no method 'has'");
        // A mutating name on a bound non-container dispatches by type.
        assert_eq!(err_msg("s = \"x\"\ns.append(1)"), "string has no method 'append'");
        assert_eq!(err_msg("n = 5\nn.append(1)"), "number has no method 'append'");
    }

    #[test]
    fn copy_works_on_any_value_with_arity_check() {
        assert_eq!(
            val(r#"[(5).copy(), none.copy(), true.copy(), "x".copy(), [1].copy(), {"a": 1}.copy()]"#),
            list(vec![
                num(5.0), Value::None, Value::Bool(true), s("x"),
                list(vec![num(1.0)]),
                Value::map(vec![(s("a"), num(1.0))]),
            ])
        );
        assert_eq!(val("function f(x) { return x }
f.copy() == f"), Value::Bool(true));
        assert_eq!(
            val(r#"
                function make() {
                    xs = [1, 2]
                    function inner() { c = xs.copy(); c.append(9); return [c, xs.copy()] }
                    return inner
                }
                make()()
            "#),
            list(vec![
                list(vec![num(1.0), num(2.0), num(9.0)]),
                list(vec![num(1.0), num(2.0)]),
            ])
        );
        assert_eq!(err_msg("[1].copy(1)"), "copy() expects 0 argument(s), got 1");
        assert_eq!(err_msg("(5).copy(1, 2)"), "copy() expects 0 argument(s), got 2");
    }

    #[test]
    fn map_dot_call_is_always_method_dispatch() {
        assert_eq!(err_msg("m = {\"f\": (x) => x + 1}
m.f(1)"), "map has no method 'f'");
        assert_eq!(val("m = {\"f\": (x) => x + 1}
m[\"f\"](41)"), num(42.0));
        assert_eq!(val("m = {\"f\": (x) => x + 1}
m.get(\"f\")(41)"), num(42.0));
        assert_eq!(
            val("m = {\"length\": 99, \"a\": 1};
[m.length(), m.length, m.a]"),
            list(vec![num(2.0), num(99.0), num(1.0)])
        );
        assert_eq!(err_msg("m = {\"a\": 1}
m.b"), "key not found: \"b\"");
        assert_eq!(val("m = {\"f\": (x) => x}\ntype(m.f)"), s("function"));
    }

    #[test]
    fn attribute_extraction_is_an_error_for_non_maps() {
        assert_eq!(err_msg("xs = [1]\nxs.length"), "list has no attribute 'length' (methods must be called)");
        assert_eq!(err_msg("\"x\".upper"), "string has no attribute 'upper' (methods must be called)");
        assert_eq!(err_msg("(5).foo"), "number has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("none.foo"), "none has no attribute 'foo' (methods must be called)");
    }

    #[test]
    fn sort_is_stable_and_calls_key_in_item_order() {
        assert_eq!(
            val("xs = [3, 1, 2]\nxs.sort()\nxs"),
            list(vec![num(1.0), num(2.0), num(3.0)])
        );
        assert_eq!(
            val("xs = [\"b\", \"a\"]\nxs.sort()\nxs"),
            list(vec![s("a"), s("b")])
        );
        assert_eq!(
            val(r#"
                xs = [[1, "a"], [1, "b"], [0, "c"]]
                function byfirst(p) { return p[0] }
                xs.sort(byfirst)
                xs
            "#),
            list(vec![
                list(vec![num(0.0), s("c")]),
                list(vec![num(1.0), s("a")]),
                list(vec![num(1.0), s("b")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function key(x) { log.append(x); return 0 - x }
                xs = [3, 1, 2]
                xs.sort(key);
                [xs, log]
            "#),
            list(vec![
                list(vec![num(3.0), num(2.0), num(1.0)]),
                list(vec![num(3.0), num(1.0), num(2.0)]),
            ])
        );
        assert_eq!(val("xs = [2, 1]\nxs.sort() == none"), Value::Bool(true));
        assert_eq!(val("xs = []\nxs.sort()\nxs"), list(vec![]));
        assert_eq!(val("xs = []\nxs.sort((x) => x.foo)\nxs"), list(vec![]));
        assert_eq!(val("[2, 1].sort()"), Value::None);
    }

    #[test]
    fn sort_errors() {
        assert_eq!(err_msg("\"abc\".sort()"), "sort() must be called on a list, got string");
        assert_eq!(err_msg("(5).sort()"), "sort() must be called on a list, got number");
        assert_eq!(err_msg("m = {}\nm.sort()"), "sort() must be called on a list, got map");
        assert_eq!(
            err_msg("xs = [1, \"a\"]\nxs.sort()"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(
            err_msg("xs = [true, false]\nxs.sort()"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(
            err_msg("function key(x) { if x == 1 { return \"a\" } return 2 }
xs = [1, 2]
xs.sort(key)"),
            "sort() keys must be all numbers, all strings, or all bytes"
        );
        assert_eq!(err_msg("[1, 2].sort((x) => float(\"NaN\"))"), "cannot compare NaN");
        assert_eq!(
            err_msg("function key(x) { return x.foo }
xs = [1]
xs.sort(key)"),
            "number has no attribute 'foo' (methods must be called)"
        );
        assert_eq!(err_msg("[1].sort(1, 2)"), "sort() expects 0 or 1 argument(s), got 2");
    }

    #[test]
    fn sort_mutating_semantics_global_nested_temp() {
        assert_eq!(
            val("g = [2, 1]
function srt() { g.sort() }
srt()
g"),
            list(vec![num(1.0), num(2.0)])
        );
        assert_eq!(val("m = [[2, 1]]\nm[0].sort()\nm"), list(vec![list(vec![num(1.0), num(2.0)])]));
        assert_eq!(
            val("o = {\"xs\": [2, 1]}\no.xs.sort()\no"),
            Value::map(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
        );
        assert_eq!(
            val("base = [2, 1]
function getbase() { return base }
getbase().sort()
base"),
            list(vec![num(2.0), num(1.0)])
        );
        assert_eq!(
            val("xs = [2, 1]\nys = xs\nxs.sort();\n[xs, ys]"),
            list(vec![
                list(vec![num(1.0), num(2.0)]),
                list(vec![num(2.0), num(1.0)]),
            ])
        );
    }

    #[test]
    fn method_args_evaluate_before_receiver_left_to_right() {
        assert_eq!(
            val(r#"
                log = []
                function mark(v) { log.append(v); return v }
                function getlist() { log.append("recv"); return [10, 20] }
                r = getlist().get(mark(1));
                [r, log]
            "#),
            list(vec![num(20.0), list(vec![num(1.0), s("recv")])])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 0 }
                function argval() { log.append("arg"); return 99 }
                xs = [[1], [2]]
                xs[idx()].append(argval());
                [xs, log]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(99.0)]), list(vec![num(2.0)])]),
                list(vec![s("arg"), s("idx")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function idxf() { log.append("index"); return 1 }
                function valf() { log.append("value"); return 9 }
                xs = [0, 0]
                xs.insert(idxf(), valf());
                [xs, log]
            "#),
            list(vec![
                list(vec![num(0.0), num(9.0), num(0.0)]),
                list(vec![s("index"), s("value")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function getlist() { log.append("recv"); return [2, 1] }
                function getkey() { log.append("keyarg"); return (x) => 0 - x }
                getlist().sort(getkey())
                log
            "#),
            list(vec![s("keyarg"), s("recv")])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 0 }
                m = [[2, 1], [4, 3]]
                m[idx()].sort();
                [m, log]
            "#),
            list(vec![
                list(vec![list(vec![num(1.0), num(2.0)]), list(vec![num(4.0), num(3.0)])]),
                list(vec![s("idx")]),
            ])
        );
        assert_eq!(
            val(r#"
                log = []
                function idx() { log.append("idx"); return 1 }
                a = ["x", "yy"]
                r = a[idx()].length();
                [r, log]
            "#),
            list(vec![num(2.0), list(vec![s("idx")])])
        );
    }

    #[test]
    fn method_arity_errors_are_uniform() {
        assert_eq!(err_msg("[1].pop(1, 2)"), "pop() expects 0 or 1 argument(s), got 2");
        assert_eq!(err_msg("[1].get()"), "get() expects 1 argument(s), got 0");
        assert_eq!(err_msg("[1].append()"), "append() expects 1 argument(s), got 0");
        assert_eq!(err_msg("[1].length(1)"), "length() expects 0 argument(s), got 1");
        assert_eq!(err_msg("m = {}\nm.get()"), "get() expects 1 or 2 argument(s), got 0");
        assert_eq!(err_msg("m = {}\nm.pop(\"a\", 1, 2)"), "pop() expects 1 or 2 argument(s), got 3");
        assert_eq!(err_msg("\"x\".upper(1)"), "upper() expects 0 argument(s), got 1");
        assert_eq!(err_msg("\"a b\".split(\"x\", \"y\")"), "split() expects 0 or 1 argument(s), got 2");
    }

    #[test]
    fn list_method_semantics_edges() {
        assert_eq!(err_msg("[].pop()"), "pop from empty list");
        assert_eq!(err_msg("[].pop(0)"), "index out of bounds: 0 (length 0)");
        assert_eq!(
            val("xs = [1, 2]\nxs.insert(-99, 0)\nxs.insert(99, 3)\nxs"),
            list(vec![num(0.0), num(1.0), num(2.0), num(3.0)])
        );
        assert_eq!(err_msg("xs = [1]\nxs.insert(\"a\", 1)"), "insert index must be a number, got string");
        assert_eq!(err_msg("[1].extend(\"x\")"), "extend() expects a list, got string");
        assert_eq!(err_msg("xs = [1]\nxs.remove(9)"), "remove: value not in list: 9");
        assert_eq!(err_msg("xs = [1]\nxs.index(9)"), "index: value not in list: 9");
        assert_eq!(err_msg("[1].get(5)"), "index out of bounds: 5 (length 1)");
        assert_eq!(
            val("xs = [1]\nxs.extend(xs)\nxs"),
            list(vec![num(1.0), num(1.0)])
        );
        assert_eq!(
            val("xs = [1, 2, 3]\nr = xs.pop();\n[r, xs]"),
            list(vec![num(3.0), list(vec![num(1.0), num(2.0)])])
        );
        assert_eq!(val("xs = [1, 2]\nxs.clear()\nxs"), list(vec![]));
        assert_eq!(val("xs = []\nxs.append(1) == none"), Value::Bool(true));
    }

    #[test]
    fn map_method_semantics_and_nan_keys() {
        assert_eq!(
            val("m = {\"a\": 1};\n[m.get(\"x\"), m.get(\"x\", 7), m.get(\"a\"), m.contains(\"a\"), m.has(\"x\")]"),
            list(vec![Value::None, num(7.0), num(1.0), Value::Bool(true), Value::Bool(false)])
        );
        assert_eq!(
            val("m = {\"a\": 1, \"b\": 2, \"c\": 3}\nm.pop(\"b\")\nm.keys()"),
            list(vec![s("a"), s("c")])
        );
        assert_eq!(err_msg("m = {\"a\": 1}\nm.pop(\"x\")"), "key not found: \"x\"");
        assert_eq!(val("m = {\"a\": 1}\nm.pop(\"x\", 9)"), num(9.0));
        assert_eq!(
            val("m = {\"a\": 1, \"b\": 2}\nm.set(\"a\", 9)\nm.set(\"c\", 3)\nm.items()"),
            list(vec![
                list(vec![s("a"), num(9.0)]),
                list(vec![s("b"), num(2.0)]),
                list(vec![s("c"), num(3.0)]),
            ])
        );
        assert_eq!(val("m = {\"a\": 1}\nm.values()"), list(vec![num(1.0)]));
        assert_eq!(err_msg("m = {}\nm.get(float(\"NaN\"))"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.pop(float(\"NaN\"), 1)"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.set(float(\"NaN\"), 1)"), "cannot use NaN as a map key");
        assert_eq!(err_msg("m = {}\nm.contains([float(\"NaN\")])"), "cannot use NaN as a map key");
    }

    #[test]
    fn string_method_semantics_and_errors() {
        assert_eq!(
            val(r#"
                s = "  Hello World  ";
                [s.strip(), s.trim(), s.lstrip(), s.rstrip(), s.upper(), s.lower(), s.length()]
            "#),
            list(vec![
                s("Hello World"), s("Hello World"), s("Hello World  "), s("  Hello World"),
                s("  HELLO WORLD  "), s("  hello world  "), num(15.0),
            ])
        );
        assert_eq!(val("\"a  b c\".split()"), list(vec![s("a"), s("b"), s("c")]));
        assert_eq!(val("\"a,,b\".split(\",\")"), list(vec![s("a"), s(""), s("b")]));
        assert_eq!(val("\"-\".join([1, true, none])"), s("1-true-none"));
        assert_eq!(val("\"aaa\".replace(\"a\", \"b\")"), s("bbb"));
        assert_eq!(val("\"ab\".replace(\"\", \"-\")"), s("-a-b-"));
        assert_eq!(
            val("[\"hello\".contains(\"ell\"), \"hello\".starts_with(\"he\"), \"hello\".ends_with(\"lo\"), \"hello\".find(\"l\"), \"hello\".find(\"z\")]"),
            list(vec![Value::Bool(true), Value::Bool(true), Value::Bool(true), num(2.0), num(-1.0)])
        );
        assert_eq!(err_msg("\"x\".split(1)"), "split() separator must be a string, got number");
        assert_eq!(err_msg("\"x\".split(\"\")"), "split() separator must not be empty");
        assert_eq!(err_msg("\"x\".join(\"ab\")"), "join() expects a list, got string");
        assert_eq!(err_msg("\"x\".replace(1, \"y\")"), "replace() first argument must be a string, got number");
        assert_eq!(err_msg("\"x\".replace(\"y\", 1)"), "replace() second argument must be a string, got number");
        assert_eq!(err_msg("\"x\".contains(1)"), "contains() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".starts_with(1)"), "starts_with() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".ends_with(1)"), "ends_with() argument must be a string, got number");
        assert_eq!(err_msg("\"x\".find(1)"), "find() argument must be a string, got number");
    }


    #[test]
    fn sort_on_builtin_only_root_is_undefined_variable() {
        assert_eq!(err_msg("print.sort()"), "undefined variable 'print'");
        assert_eq!(err_msg("nope.sort()"), "undefined variable 'nope'");
        assert_eq!(err_msg("print.pop()"), "undefined variable 'print'");
        assert_eq!(err_msg("print.clear()"), "undefined variable 'print'");
    }

    #[test]
    fn mutating_method_receiver_uses_attribute_read_semantics() {
        assert_eq!(err_msg("xs = [1]\nxs.foo.append(1)"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("xs = [1]\nxs.foo.pop()"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("m = {\"xs\": [1]}\nm.xs.foo.append(1)"), "list has no attribute 'foo' (methods must be called)");
        assert_eq!(err_msg("s = \"abc\"\ns[0].append(1)"), "string has no method 'append'");
        assert_eq!(err_msg("m = {}\nm.foo.append(1)"), "key not found: \"foo\"");
        assert_eq!(err_msg("n = 5\nn[0].append(1)"), "cannot index 5 (type number)");
        assert_eq!(
            val("m = {\"xs\": [1]}\nm.xs.append(2)\nm"),
            Value::map(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
        );
    }

    #[test]
    fn parenthesized_receiver_is_a_temporary() {
        assert_eq!(
            val("xs = [1]\nr = (xs).append(2)\n[r, xs]"),
            list(vec![Value::None, list(vec![num(1.0)])])
        );
        assert_eq!(
            val("xs = [[1]]\n(xs[0]).append(2)\nxs"),
            list(vec![list(vec![num(1.0)])])
        );
        assert_eq!(val("xs = [10, 20]\n(xs).length()"), num(2.0));
        assert_eq!(
            val("xs = [1, 2]\nr = (xs).pop()\n[r, xs]"),
            list(vec![num(2.0), list(vec![num(1.0), num(2.0)])])
        );
        assert_eq!(
            val("xs = [2, 1]\n(xs).sort()\nxs"),
            list(vec![num(2.0), num(1.0)])
        );
        assert_eq!(val("m = {\"f\": (x) => x + 1}\n(m.f)(41)"), num(42.0));
        assert_eq!(val("function f(x) { return x + 1 }\n(f)(41)"), num(42.0));
        assert!(err_msg("xs = [1]\n(xs) = [9]").contains("invalid assignment target"));
    }
}
