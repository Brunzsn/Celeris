use crate::ast::*;
use crate::value::{map_get, map_insert, map_position, FunctionVal, Value};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct RuntimeError {
    pub msg: String,
    pub line: usize,
}

impl RuntimeError {
    pub fn new(line: usize, msg: impl Into<String>) -> Self { RuntimeError { msg: msg.into(), line } }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line > 0 { write!(f, "line {}: {}", self.line, self.msg) } else { write!(f, "{}", self.msg) }
    }
}
impl std::error::Error for RuntimeError {}

pub type IResult<T> = Result<T, RuntimeError>;
fn err(line: usize, msg: impl Into<String>) -> RuntimeError { RuntimeError::new(line, msg) }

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
                Segment::Key(k) => index_value(&cur, &Value::str(k.clone()), line)?,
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

    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[Expr], line: usize) -> IResult<Value> {
        let mut args = Vec::with_capacity(arg_exprs.len());
        for arg in arg_exprs { args.push(self.eval(arg)?); }
        if method == "sort" {
            return self.eval_sort_call(receiver, args, line);
        }
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                // Mutate the actual binding in place; each level path-copies via Rc::make_mut.
                let target = self.place_mut(&root, &segments, line)?;
                return call_method_on_value(target, method, &args, line);
            }
        }
        let mut owned = self.eval(receiver)?;
        call_method_on_value(&mut owned, method, &args, line)
    }

    /// `list.sort()` / `list.sort(key_function)`: stable, in place, returns `none`.
    /// Handled here (not in the free-function method dispatch) because calling a
    /// user-supplied key function needs the interpreter.
    fn eval_sort_call(&mut self, receiver: &Expr, args: Vec<Value>, line: usize) -> IResult<Value> {
        arity("sort()", &args, &[0, 1], line)?;
        let base = self.eval(receiver)?;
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

/// Python-style slicing for lists and strings: [start:stop:step], all parts optional.
fn index_slice(base: &Value, start: Option<&Value>, stop: Option<&Value>, step: Option<&Value>, line: usize) -> IResult<Value> {
    let step: i64 = match step { Some(v) => to_i64(v, line, "slice step")?, None => 1 };
    if step == 0 { return Err(err(line, "slice step cannot be zero")); }

    // Collect the elements (or characters) to be sliced.
    enum Elems<'a> { List(&'a Vec<Value>), Chars(Vec<char>) }
    let elems = match base {
        Value::List(items) => Elems::List(items),
        Value::Str(s) => Elems::Chars(s.chars().collect()),
        other => return Err(err(line, format!("cannot slice {} (type {})", other.repr(), other.type_name()))),
    };
    let len = match &elems { Elems::List(items) => items.len(), Elems::Chars(chars) => chars.len() } as i64;

    let bound = |value: Option<&Value>, default: i64, line: usize| -> IResult<i64> {
        match value {
            None => Ok(default),
            Some(v) => {
                let i = to_i64(v, line, "slice index")?;
                Ok(if i < 0 { i + len } else { i })
            }
        }
    };
    let (lo, hi) = if step > 0 {
        (bound(start, 0, line)?.clamp(0, len), bound(stop, len, line)?.clamp(0, len))
    } else {
        // Negative step walks backwards; an omitted stop means "before index 0" (-1).
        let lo = bound(start, len - 1, line)?.clamp(-1, len - 1);
        let hi = match stop {
            None => -1,
            Some(_) => bound(stop, 0, line)?.clamp(-1, len - 1),
        };
        (lo, hi)
    };

    let pick = |i: usize, elems: &Elems| -> Value {
        match elems {
            Elems::List(items) => items[i].clone(),
            Elems::Chars(chars) => Value::str(chars[i].to_string()),
        }
    };
    if matches!(base, Value::List(_)) {
        let mut out = Vec::new();
        if step > 0 {
            let mut i = lo;
            while i < hi { out.push(pick(i as usize, &elems)); i += step; }
        } else {
            let mut i = lo;
            while i > hi { out.push(pick(i as usize, &elems)); i += step; }
        }
        Ok(Value::list(out))
    } else {
        let mut out = String::new();
        if step > 0 {
            let mut i = lo;
            while i < hi {
                if let Elems::Chars(chars) = &elems { out.push(chars[i as usize]); }
                i += step;
            }
        } else {
            let mut i = lo;
            while i > hi {
                if let Elems::Chars(chars) = &elems { out.push(chars[i as usize]); }
                i += step;
            }
        }
        Ok(Value::str(out))
    }
}

fn index_value(base: &Value, key: &Value, line: usize) -> IResult<Value> {
    match base {
        Value::List(items) => {
            let pos = resolve_index(key, items.len(), line)?;
            Ok(items[pos].clone())
        }
        Value::Str(s) => {
            let chars: Vec<char> = s.chars().collect();
            let pos = resolve_index(key, chars.len(), line)?;
            Ok(Value::str(chars[pos].to_string()))
        }
        Value::Map(pairs) => match map_get(pairs, key) {
            Some(v) => Ok(v.clone()),
            None => Err(err(line, format!("key not found: {}", key.repr()))),
        },
        other => Err(err(line, format!("cannot index {} (type {})", other.repr(), other.type_name()))),
    }
}

fn resolve_index(key: &Value, len: usize, line: usize) -> IResult<usize> {
    let i = to_i64(key, line, "index")?;
    let idx = if i < 0 { i + len as i64 } else { i };
    if idx < 0 || idx as usize >= len {
        return Err(err(line, format!("index out of bounds: {} (length {})", i, len)));
    }
    Ok(idx as usize)
}

fn to_i64(value: &Value, line: usize, what: &str) -> IResult<i64> {
    match value {
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 => Ok(*n as i64),
        Value::Number(_) => Err(err(line, format!("{} must be an integer", what))),
        other => Err(err(line, format!("{} must be a number, got {}", what, other.type_name()))),
    }
}

fn expect_number(value: &Value, line: usize, what: &str) -> IResult<f64> {
    match value { Value::Number(n) => Ok(*n), other => Err(err(line, format!("{} must be a number, got {}", what, other.type_name()))) }
}

fn compare_values(a: &Value, b: &Value, line: usize) -> IResult<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.partial_cmp(y).ok_or_else(|| err(line, "cannot compare NaN")),
        (Value::Str(x), Value::Str(y)) => Ok(x.cmp(y)),
        _ => Err(err(line, format!("cannot compare {} and {}", a.type_name(), b.type_name()))),
    }
}

fn apply_unary(op: UnaryOp, v: &Value, line: usize) -> IResult<Value> {
    match op {
        UnaryOp::Neg => Ok(Value::Number(-expect_number(v, line, "operand of '-'")?)),
        UnaryOp::Not => Ok(Value::Bool(!v.truthy())),
    }
}

fn repeat(value: &Value, count: i64, line: usize) -> IResult<Value> {
    if count <= 0 {
        return Ok(match value { Value::Str(_) => Value::str(""), _ => Value::list(vec![]) });
    }
    if count > 1_000_000 { return Err(err(line, "repeat count is too large")); }
    Ok(match value {
        Value::Str(s) => Value::str(s.repeat(count as usize)),
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len() * count as usize);
            for _ in 0..count { out.extend(items.iter().cloned()); }
            Value::list(out)
        }
        other => return Err(err(line, format!("cannot repeat {} (type {})", other.repr(), other.type_name()))),
    })
}

fn apply_binary(op: BinaryOp, l: &Value, r: &Value, line: usize) -> IResult<Value> {
    match op {
        BinaryOp::Eq => Ok(Value::Bool(l == r)),
        BinaryOp::In => match r {
            Value::List(items) => Ok(Value::Bool(items.iter().any(|v| v == l))),
            Value::Map(pairs) => Ok(Value::Bool(map_get(pairs, l).is_some())),
            Value::Str(haystack) => match l {
                Value::Str(needle) => Ok(Value::Bool(haystack.contains(needle.as_str()))),
                other => Err(err(line, format!("left side of 'in' for a string must be a string, got {}", other.type_name()))),
            },
            other => Err(err(line, format!("right side of 'in' must be a list, map or string, got {}", other.type_name()))),
        },
        BinaryOp::NotEq => Ok(Value::Bool(l != r)),
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            let ord = compare_values(l, r, line)?;
            Ok(Value::Bool(match op {
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::LtEq => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            }))
        }
        BinaryOp::Add => match (l, r) {
            (Value::Number(_), Value::Number(_)) => Ok(Value::Number(expect_number(l, line, "operand")? + expect_number(r, line, "operand")?)),
            (Value::Str(a), Value::Str(b)) => Ok(Value::str(format!("{}{}", a, b))),
            (Value::List(a), Value::List(b)) => {
                let mut out: Vec<Value> = (**a).clone();
                out.extend(b.iter().cloned());
                Ok(Value::list(out))
            }
            _ => Err(err(line, format!("cannot add {} and {}", l.type_name(), r.type_name()))),
        },
        BinaryOp::Mul => {
            if matches!(l, Value::Number(_)) && matches!(r, Value::Number(_)) {
                return Ok(Value::Number(expect_number(l, line, "operand")? * expect_number(r, line, "operand")?));
            }
            match (l, r) {
                (Value::Str(_), Value::Number(_)) | (Value::List(_), Value::Number(_)) => repeat(l, to_i64(r, line, "repeat count")?, line),
                (Value::Number(_), Value::Str(_)) | (Value::Number(_), Value::List(_)) => repeat(r, to_i64(l, line, "repeat count")?, line),
                _ => Err(err(line, format!("cannot multiply {} and {}", l.type_name(), r.type_name()))),
            }
        }
        BinaryOp::Sub | BinaryOp::Div | BinaryOp::Rem | BinaryOp::Pow => {
            let x = expect_number(l, line, "left operand")?;
            let y = expect_number(r, line, "right operand")?;
            Ok(Value::Number(match op {
                BinaryOp::Sub => x - y,
                BinaryOp::Div => if y == 0.0 { return Err(err(line, "division by zero")); } else { x / y },
                BinaryOp::Rem => if y == 0.0 { return Err(err(line, "division by zero (in '%')")); } else { x % y },
                _ => x.powf(y),
            }))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuiting in eval"),
    }
}

// ---- methods ------------------------------------------------------------

fn arity(what: &str, args: &[Value], allowed: &[usize], line: usize) -> IResult<()> {
    if allowed.contains(&args.len()) { return Ok(()); }
    let expected = allowed.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" or ");
    Err(err(line, format!("{} expects {} argument(s), got {}", what, expected, args.len())))
}

fn call_method_on_value(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    if method == "copy" {
        arity("copy()", args, &[0], line)?;
        return Ok(receiver.clone());
    }
    match receiver {
        Value::List(_) => list_method(receiver, method, args, line),
        Value::Map(_) => map_method(receiver, method, args, line),
        Value::Str(_) => string_method(receiver, method, args, line),
        other => Err(err(line, format!("{} has no method '{}'", other.type_name(), method))),
    }
}

fn list_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(receiver.list_items().unwrap().len() as f64)) }
        "append" | "push" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            receiver.make_list_mut().map_err(|e| err(line, e))?.push(args[0].clone());
            Ok(Value::None)
        }
        "extend" => {
            arity("extend()", args, &[1], line)?;
            let extra = match &args[0] { Value::List(items) => (**items).clone(), other => return Err(err(line, format!("extend() expects a list, got {}", other.type_name()))) };
            receiver.make_list_mut().map_err(|e| err(line, e))?.extend(extra);
            Ok(Value::None)
        }
        "pop" => {
            arity("pop()", args, &[0, 1], line)?;
            let items = receiver.make_list_mut().map_err(|e| err(line, e))?;
            if items.is_empty() { return Err(err(line, "pop from empty list")); }
            let pos = if args.is_empty() { items.len() - 1 } else { resolve_index(&args[0], items.len(), line)? };
            Ok(items.remove(pos))
        }
        "insert" => {
            arity("insert()", args, &[2], line)?;
            let raw = to_i64(&args[0], line, "insert index")?;
            let items = receiver.make_list_mut().map_err(|e| err(line, e))?;
            let pos = if raw < 0 { (items.len() as i64 + raw).max(0) } else { raw.min(items.len() as i64) } as usize;
            items.insert(pos, args[1].clone());
            Ok(Value::None)
        }
        "remove" => {
            arity("remove()", args, &[1], line)?;
            let items = receiver.make_list_mut().map_err(|e| err(line, e))?;
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => { items.remove(pos); Ok(Value::None) }
                None => Err(err(line, format!("remove: value not in list: {}", args[0].repr()))),
            }
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_list_mut().map_err(|e| err(line, e))?.clear(); Ok(Value::None) }
        "index" => {
            arity("index()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            match items.iter().position(|v| v == &args[0]) {
                Some(pos) => Ok(Value::Number(pos as f64)),
                None => Err(err(line, format!("index: value not in list: {}", args[0].repr()))),
            }
        }
        "count" => {
            arity("count()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            Ok(Value::Number(items.iter().filter(|v| *v == &args[0]).count() as f64))
        }
        "get" => {
            arity("get()", args, &[1], line)?;
            let items = receiver.list_items().unwrap();
            let pos = resolve_index(&args[0], items.len(), line)?;
            Ok(items[pos].clone())
        }
        _ => Err(err(line, format!("list has no method '{}'", method))),
    }
}

fn map_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    match method {
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(receiver.map_pairs().unwrap().len() as f64)) }
        "keys" => { arity("keys()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, _)| k.clone()).collect())) }
        "values" => { arity("values()", args, &[0], line)?; Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(_, v)| v.clone()).collect())) }
        "items" => {
            arity("items()", args, &[0], line)?;
            Ok(Value::list(receiver.map_pairs().unwrap().iter().map(|(k, v)| Value::list(vec![k.clone(), v.clone()])).collect()))
        }
        "get" => {
            arity("get()", args, &[1, 2], line)?;
            match map_get(receiver.map_pairs().unwrap(), &args[0]) {
                Some(v) => Ok(v.clone()),
                None => Ok(if args.len() == 2 { args[1].clone() } else { Value::None }),
            }
        }
        "pop" | "remove" => {
            arity(&format!("{}()", method), args, &[1, 2], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err(line, e))?;
            match map_position(pairs, &args[0]) {
                Some(pos) => Ok(pairs.remove(pos).1),
                None if args.len() == 2 => Ok(args[1].clone()),
                None => Err(err(line, format!("key not found: {}", args[0].repr()))),
            }
        }
        "set" => {
            arity("set()", args, &[2], line)?;
            let pairs = receiver.make_map_mut().map_err(|e| err(line, e))?;
            map_insert(pairs, args[0].clone(), args[1].clone());
            Ok(Value::None)
        }
        "contains" | "has" => {
            arity(&format!("{}()", method), args, &[1], line)?;
            Ok(Value::Bool(map_get(receiver.map_pairs().unwrap(), &args[0]).is_some()))
        }
        "clear" => { arity("clear()", args, &[0], line)?; receiver.make_map_mut().map_err(|e| err(line, e))?.clear(); Ok(Value::None) }
        _ => Err(err(line, format!("map has no method '{}'", method))),
    }
}

fn string_method(receiver: &mut Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
    let text = match receiver { Value::Str(s) => (**s).clone(), _ => unreachable!() };
    let need_str = |v: &Value, what: &str| -> IResult<String> {
        match v { Value::Str(s) => Ok((**s).clone()), other => Err(err(line, format!("{} must be a string, got {}", what, other.type_name()))) }
    };
    match method {
        "upper" => { arity("upper()", args, &[0], line)?; Ok(Value::str(text.to_uppercase())) }
        "lower" => { arity("lower()", args, &[0], line)?; Ok(Value::str(text.to_lowercase())) }
        "strip" | "trim" => { arity(&format!("{}()", method), args, &[0], line)?; Ok(Value::str(text.trim().to_string())) }
        "lstrip" => { arity("lstrip()", args, &[0], line)?; Ok(Value::str(text.trim_start().to_string())) }
        "rstrip" => { arity("rstrip()", args, &[0], line)?; Ok(Value::str(text.trim_end().to_string())) }
        "length" => { arity("length()", args, &[0], line)?; Ok(Value::Number(text.chars().count() as f64)) }
        "split" => {
            arity("split()", args, &[0, 1], line)?;
            if args.is_empty() {
                Ok(Value::list(text.split_whitespace().map(|p| Value::str(p.to_string())).collect()))
            } else {
                let sep = need_str(&args[0], "split() separator")?;
                if sep.is_empty() { return Err(err(line, "split() separator must not be empty")); }
                Ok(Value::list(text.split(&sep).map(|p| Value::str(p.to_string())).collect()))
            }
        }
        "join" => {
            arity("join()", args, &[1], line)?;
            match &args[0] {
                Value::List(items) => {
                    let parts: Vec<String> = items.iter().map(|v| match v { Value::Str(s) => (**s).clone(), other => format!("{}", other) }).collect();
                    Ok(Value::str(parts.join(&text)))
                }
                other => Err(err(line, format!("join() expects a list, got {}", other.type_name()))),
            }
        }
        "replace" => {
            arity("replace()", args, &[2], line)?;
            let from = need_str(&args[0], "replace() first argument")?;
            let to = need_str(&args[1], "replace() second argument")?;
            Ok(Value::str(text.replace(&from, &to)))
        }
        "contains" => { arity("contains()", args, &[1], line)?; Ok(Value::Bool(text.contains(&need_str(&args[0], "contains() argument")?))) }
        "starts_with" => { arity("starts_with()", args, &[1], line)?; Ok(Value::Bool(text.starts_with(&need_str(&args[0], "starts_with() argument")?))) }
        "ends_with" => { arity("ends_with()", args, &[1], line)?; Ok(Value::Bool(text.ends_with(&need_str(&args[0], "ends_with() argument")?))) }
        "find" => {
            arity("find()", args, &[1], line)?;
            let needle = need_str(&args[0], "find() argument")?;
            match text.find(&needle) {
                Some(byte) => Ok(Value::Number(text[..byte].chars().count() as f64)),
                None => Ok(Value::Number(-1.0)),
            }
        }
        _ => Err(err(line, format!("string has no method '{}'", method))),
    }
}

// ---- builtins -----------------------------------------------------------

pub fn is_builtin(name: &str) -> bool {
    matches!(name, "print" | "length" | "type" | "string" | "integer" | "float" | "boolean" | "enumerate" | "range" | "input" | "args" | "now" | "abs" | "min" | "max" | "exit")
}

fn call_builtin(name: &str, args: &[Value], line: usize, script_args: &[String]) -> IResult<Value> {
    match name {
        "print" => {
            let parts: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
            println!("{}", parts.join(" "));
            Ok(Value::None)
        }
        "length" => {
            arity("length()", args, &[1], line)?;
            let n = match &args[0] {
                Value::Str(s) => s.chars().count(),
                Value::List(items) => items.len(),
                Value::Map(pairs) => pairs.len(),
                other => return Err(err(line, format!("length() of {} (type {})", other.repr(), other.type_name()))),
            };
            Ok(Value::Number(n as f64))
        }
        "type" => { arity("type()", args, &[1], line)?; Ok(Value::str(args[0].type_name())) }
        "string" => { arity("string()", args, &[1], line)?; Ok(Value::str(format!("{}", args[0]))) }
        "boolean" => { arity("boolean()", args, &[1], line)?; Ok(Value::Bool(args[0].truthy())) }
        "integer" => { arity("integer()", args, &[1], line)?; Ok(Value::Number(to_int(&args[0], line)? as f64)) }
        "float" => { arity("float()", args, &[1], line)?; Ok(Value::Number(to_float(&args[0], line)?)) }
        "abs" => { arity("abs()", args, &[1], line)?; Ok(Value::Number(expect_number(&args[0], line, "abs() argument")?.abs())) }
        "min" | "max" => {
            if args.is_empty() { return Err(err(line, format!("{}() expects at least 1 argument, got 0", name))); }
            let mut best = args[0].clone();
            for cand in &args[1..] {
                let ord = compare_values(cand, &best, line)?;
                if (name == "min" && ord == Ordering::Less) || (name == "max" && ord == Ordering::Greater) { best = cand.clone(); }
            }
            Ok(best)
        }
        "enumerate" => {
            arity("enumerate()", args, &[1], line)?;
            let items: Vec<Value> = match &args[0] {
                Value::List(items) => (**items).clone(),
                Value::Str(s) => s.chars().map(|c| Value::str(c.to_string())).collect(),
                Value::Map(pairs) => pairs.iter().map(|(k, _)| k.clone()).collect(),
                other => return Err(err(line, format!("enumerate() expects a list, string or map, got {}", other.type_name()))),
            };
            Ok(Value::list(items.into_iter().enumerate().map(|(i, v)| Value::list(vec![Value::Number(i as f64), v])).collect()))
        }
        "range" => {
            arity("range()", args, &[1, 2, 3], line)?;
            let nums: Vec<i64> = args.iter().map(|a| to_i64(a, line, "range() argument")).collect::<Result<_, _>>()?;
            let (start, stop, step) = match nums.len() { 1 => (0, nums[0], 1), 2 => (nums[0], nums[1], 1), _ => (nums[0], nums[1], nums[2]) };
            if step == 0 { return Err(err(line, "range() step must not be zero")); }
            if (stop - start).saturating_mul(step) < 0 { return Ok(Value::list(vec![])); }
            let estimate = ((stop - start) / step).abs();
            if estimate > 10_000_000 { return Err(err(line, "range() is too large")); }
            let mut out = Vec::new();
            let mut i = start;
            while (step > 0 && i < stop) || (step < 0 && i > stop) { out.push(Value::Number(i as f64)); i += step; }
            Ok(Value::list(out))
        }
        "input" => {
            arity("input()", args, &[0, 1], line)?;
            if let Some(prompt) = args.first() {
                print!("{}", prompt);
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
            let mut buf = String::new();
            match std::io::stdin().read_line(&mut buf) {
                Ok(_) => Ok(Value::str(buf.trim_end_matches(['\n', '\r']).to_string())),
                Err(e) => Err(err(line, format!("input() failed: {}", e))),
            }
        }
        "now" => { arity("now()", args, &[0], line)?; Ok(Value::Number(now_ms())) }
        "args" => { arity("args()", args, &[0], line)?; Ok(Value::list(script_args.iter().cloned().map(Value::str).collect())) }
        "exit" => {
            arity("exit()", args, &[0, 1], line)?;
            let code = if args.is_empty() { 0 } else { to_i64(&args[0], line, "exit() argument")? as i32 };
            std::process::exit(code);
        }
        _ => Err(err(line, format!("unknown builtin '{}'", name))),
    }
}

fn now_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

fn to_int(value: &Value, line: usize) -> IResult<i64> {
    match value {
        Value::Number(n) if n.is_finite() => Ok(n.trunc() as i64),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Str(s) => {
            let trimmed = s.trim();
            match trimmed.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(n.trunc() as i64),
                _ => Err(err(line, format!("invalid integer: {:?}", &**s))),
            }
        }
        other => Err(err(line, format!("cannot convert {} to integer", other.type_name()))),
    }
}

fn to_float(value: &Value, line: usize) -> IResult<f64> {
    match value {
        Value::Number(n) => Ok(*n),
        Value::Bool(b) => Ok(f64::from(*b as u8)),
        Value::Str(s) => match s.trim().parse::<f64>() {
            Ok(n) => Ok(n),
            Err(_) => Err(err(line, format!("invalid float: {:?}", &**s))),
        },
        other => Err(err(line, format!("cannot convert {} to float", other.type_name()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer, parser};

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
