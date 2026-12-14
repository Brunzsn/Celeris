use celeris_core::ast::*;
use celeris_core::error::{err, IResult};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, FunctionVal, Value};
use celeris_stdlib::{call_builtin, call_method_on_value, is_builtin};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

enum Flow { Normal, Break, Continue, Return(Value) }

struct Frame {
    locals: HashMap<String, Value>,
    // By-value snapshot taken at `fn` definition time (clone of the visible locals).
    captured: HashMap<String, Value>,
    // Names not yet bound while call-time defaults are being evaluated
    // (parameters, plus body-assigned locals; see call_value_with_args).
    // Reading one is an uninitialized-local error rather than a
    // fall-through to a captured/global/builtin binding.
    uninitialized: HashSet<String>,
}

/// Arguments of a call after caller-side evaluation: positional values plus
/// keyword values kept in source order (SPEC §6.3).
struct EvaluatedArgs {
    positional: Vec<Value>,
    keywords: Vec<(String, Value)>,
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
            if frame.uninitialized.contains(name) {
                return Err(err(line, format!("local variable '{}' is used before assignment", name)));
            }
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
            frame.uninitialized.remove(name);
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
        if let Some(frame) = self.frames.last() {
            if frame.uninitialized.contains(root) && !frame.locals.contains_key(root) {
                return Err(err(line, format!("local variable '{}' is used before assignment", root)));
            }
        }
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

    /// Read a place by walking already-evaluated segments, mirroring the
    /// errors `eval` would produce for the same Var/Index/Get chain.
    /// Used by `sort` so receiver index expressions run exactly once.
    fn snapshot_place(&self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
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
                // Non-method calls: callee first, then every argument
                // expression left-to-right in source order (SPEC §6.3).
                let func = self.eval(callee)?;
                let args = self.eval_call_args(arg_exprs)?;
                self.call_value_with_args(&func, args, expr.line)
            }
        }
    }

    /// Evaluate call argument expressions left-to-right in source order,
    /// separating positional values from keyword values.
    fn eval_call_args(&mut self, arg_exprs: &[CallArg]) -> IResult<EvaluatedArgs> {
        let mut evaluated = EvaluatedArgs { positional: Vec::new(), keywords: Vec::new() };
        for arg in arg_exprs {
            let value = self.eval(&arg.expr)?;
            match &arg.keyword {
                Some(name) => evaluated.keywords.push((name.clone(), value)),
                None => evaluated.positional.push(value),
            }
        }
        Ok(evaluated)
    }

    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[CallArg], line: usize) -> IResult<Value> {
        // Method calls: arguments are evaluated first (left-to-right,
        // including keyword values), then the receiver (SPEC §6.3, §7.1).
        let args = self.eval_call_args(arg_exprs)?;
        if method == "sort" {
            return self.eval_sort_call(receiver, args, line);
        }
        // Methods are positional-only: reject keywords before the arity
        // check (and before any dispatch/mutation), but only after the
        // receiver has been evaluated/resolved, mirroring sort below.
        let reject_keywords = |args: &EvaluatedArgs| -> IResult<()> {
            if args.keywords.is_empty() {
                Ok(())
            } else {
                Err(err(line, format!("{}() does not accept keyword arguments", method)))
            }
        };
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                // Mutate the actual binding in place; each level path-copies via Rc::make_mut.
                let target = self.place_mut(&root, &segments, line)?;
                reject_keywords(&args)?;
                return call_method_on_value(target, method, &args.positional, line);
            }
        }
        let mut owned = self.eval(receiver)?;
        reject_keywords(&args)?;
        call_method_on_value(&mut owned, method, &args.positional, line)
    }

    /// `list.sort()` / `list.sort(key_function)`: stable, in place, returns `none`.
    /// Handled here (not in the free-function method dispatch) because calling a
    /// user-supplied key function needs the interpreter.
    fn eval_sort_call(&mut self, receiver: &Expr, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        // Arguments were already evaluated by the caller; the receiver is
        // evaluated next (exactly once), then the positional-only keyword
        // rejection runs before the arity check (SPEC §6.3, §7.1, §7.2).
        // For a place receiver, place_parts evaluates its index
        // sub-expressions once and the same segments are reused both to
        // snapshot the receiver and to write the sorted list back.
        let mut place: Option<(String, Vec<Segment>)> = None;
        let base = if matches!(receiver.kind, ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _)) {
            match self.place_parts(receiver)? {
                Some((root, segments)) => {
                    let snapshot = self.snapshot_place(&root, &segments, line)?;
                    place = Some((root, segments));
                    snapshot
                }
                None => self.eval(receiver)?,
            }
        } else {
            self.eval(receiver)?
        };
        if !args.keywords.is_empty() {
            return Err(err(line, "sort() does not accept keyword arguments"));
        }
        let args = args.positional;
        arity("sort()", &args, &[0, 1], line)?;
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

        if let Some((root, segments)) = &place {
            let target = self.place_mut(root, segments, line)?;
            *target.make_list_mut().map_err(|e| err(line, e))? = sorted;
            return Ok(Value::None);
        }
        let mut owned = base;
        *owned.make_list_mut().map_err(|e| err(line, e))? = sorted;
        Ok(Value::None)
    }

    /// Positional-only internal call (e.g. a `sort` key function): omitted
    /// optional parameters take their call-time defaults normally (§6.3).
    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        self.call_value_with_args(func, EvaluatedArgs { positional: args, keywords: Vec::new() }, line)
    }

    fn call_value_with_args(&mut self, func: &Value, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                let f = f.clone();
                let display_name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                // Names not yet bound while defaults run: every parameter
                // (later parameters included) plus names assigned anywhere
                // in the body, which are function-wide locals in default
                // expressions too (SPEC §6.3). Body locals are cleared
                // before the body itself runs, preserving the current
                // body scoping behavior (the separate §6.4 refactor).
                let mut uninitialized: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
                collect_body_locals(&f.body, &mut uninitialized);
                let mut frame = Frame {
                    locals: HashMap::new(),
                    captured: f.captured.clone(),
                    uninitialized,
                };
                // Bind the function's own name so (nested) recursion finds it without
                // storing a self-reference inside the function value (which would cycle).
                // Defaults and the body alike can read it (SPEC §6.3).
                if let Some(name) = &f.name {
                    frame.locals.insert(name.clone(), Value::Function(f.clone()));
                }
                // Argument binding (SPEC §6.3): steps 1-3 complete before any
                // default expression is evaluated or the body runs. Caller-side
                // argument expressions were already evaluated by the caller.
                let mut bound: HashSet<String> = HashSet::new();
                // Step 1: positional arguments bind leading parameters.
                if args.positional.len() > f.params.len() {
                    return Err(err(line, format!("function '{}' expects at most {} argument(s), got {}", display_name, f.params.len(), args.positional.len())));
                }
                for (param, arg) in f.params.iter().zip(args.positional) {
                    frame.locals.insert(param.name.clone(), arg);
                    frame.uninitialized.remove(&param.name);
                    bound.insert(param.name.clone());
                }
                // Step 2: keyword arguments, in source order.
                for (keyword, value) in args.keywords {
                    if !f.params.iter().any(|p| p.name == keyword) {
                        return Err(err(line, format!("function '{}' got an unexpected keyword argument '{}'", display_name, keyword)));
                    }
                    if bound.contains(&keyword) {
                        return Err(err(line, format!("function '{}' got multiple values for argument '{}'", display_name, keyword)));
                    }
                    frame.locals.insert(keyword.clone(), value);
                    frame.uninitialized.remove(&keyword);
                    bound.insert(keyword);
                }
                // Step 3: any required parameter still unbound is an error,
                // names in declaration order.
                let missing: Vec<String> = f.params.iter()
                    .filter(|p| p.default.is_none() && !bound.contains(&p.name))
                    .map(|p| format!("'{}'", p.name))
                    .collect();
                if !missing.is_empty() {
                    return Err(err(line, format!("function '{}' missing required argument(s): {}", display_name, missing.join(", "))));
                }
                // Step 4: defaults for omitted optional parameters, evaluated
                // at call time, left-to-right in declaration order, in this
                // frame after earlier parameters are bound. Never cached.
                self.frames.push(frame);
                let mut defaults_result: IResult<()> = Ok(());
                for param in &f.params {
                    if bound.contains(&param.name) { continue; }
                    if let Some(default) = &param.default {
                        match self.eval(default) {
                            Ok(value) => {
                                if let Some(frame) = self.frames.last_mut() {
                                    frame.locals.insert(param.name.clone(), value);
                                    frame.uninitialized.remove(&param.name);
                                }
                            }
                            Err(e) => { defaults_result = Err(e); break; }
                        }
                    }
                }
                if let Err(e) = defaults_result {
                    self.frames.pop();
                    return Err(e);
                }
                if let Some(frame) = self.frames.last_mut() {
                    frame.uninitialized.clear();
                }
                let result = self.exec_block(&f.body);
                self.frames.pop();
                match result? {
                    Flow::Normal => Ok(Value::None),
                    Flow::Return(v) => Ok(v),
                    Flow::Break => Err(err(line, "'break' outside a loop")),
                    Flow::Continue => Err(err(line, "'continue' outside a loop")),
                }
            }
            Value::Builtin(name) => {
                // Builtins are positional-only; keywords are rejected before
                // the arity check (SPEC §6.3, §8).
                if !args.keywords.is_empty() {
                    return Err(err(line, format!("{}() does not accept keyword arguments", name)));
                }
                call_builtin(&name.clone(), &args.positional, line, &self.script_args)
            }
            other => Err(err(line, format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }
}

/// Collect names bound anywhere in a statement list (nested blocks and
/// loops included, nested function bodies excluded), for default-expression
/// lookup during a call (SPEC §6.3).
fn collect_body_locals(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            // Any bare or compound assignment target, or destructuring
            // pattern, makes the name a function-wide local for defaults.
            StmtKind::Assign { target, op, .. } => match &target.kind {
                ExprKind::Var(name) => { out.insert(name.clone()); }
                ExprKind::List(_) if *op == AssignOp::Set => collect_pattern_locals(target, out),
                _ => {}
            },
            StmtKind::If { then_body, else_body, .. } => {
                collect_body_locals(then_body, out);
                collect_body_locals(else_body, out);
            }
            StmtKind::While { body, .. } => collect_body_locals(body, out),
            StmtKind::For { pattern, body, .. } => {
                collect_pattern_locals(pattern, out);
                collect_body_locals(body, out);
            }
            StmtKind::FnDef { name, .. } => { out.insert(name.clone()); }
            StmtKind::Expr(_) | StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue => {}
        }
    }
}

fn collect_pattern_locals(pattern: &Expr, out: &mut HashSet<String>) {
    match &pattern.kind {
        ExprKind::Var(name) => { out.insert(name.clone()); }
        ExprKind::List(items) => {
            for item in items {
                collect_pattern_locals(item, out);
            }
        }
        _ => {}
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

    fn eval_value(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }

    fn eval_repr(source: &str) -> String {
        eval_value(source).repr()
    }

    fn err_contains(source: &str, needle: &str) {
        let err = run_source(source).unwrap_err();
        assert!(err.msg.contains(needle), "expected {:?} in {:?} (source: {})", needle, err.msg, source);
    }

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg.contains("cannot compare NaN"), "{}", err.msg);
    }

    #[test]
    fn defaults_and_keyword_combinations() {
        let source = "function f(a, b=2, c=3) { return [a, b, c] };[f(1), f(1, 5), f(1, c=9), f(a=1, c=9), f(c=9, a=1), f(1, 5, c=9), f(b=8, a=1), f(a=1, b=7, c=6)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 5, 3], [1, 2, 9], [1, 2, 9], [1, 2, 9], [1, 5, 9], [1, 8, 3], [1, 7, 6]]");
    }

    #[test]
    fn required_params_can_be_supplied_by_keyword_in_any_order() {
        let source = "function f(a, b, c=30) { return [a, b, c] };[f(c=3, b=2, a=1), f(1, b=2), f(b=2, a=1)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 2, 30], [1, 2, 30]]");
    }

    #[test]
    fn defaults_read_earlier_params_and_earlier_defaults() {
        let source = "function f(a, b=a+1, c=b+1) { return [a, b, c] }\nfunction g(a=2, b=a*10) { return b };[f(1), f(3), f(a=10), g(), g(5)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [3, 4, 5], [10, 11, 12], 20, 50]");
    }

    #[test]
    fn defaults_are_fresh_per_call() {
        let source = "function counter(xs=[]) { xs.append(1); return xs };[counter(), counter(), counter()]";
        assert_eq!(eval_repr(source), "[[1], [1], [1]]");
        // A fresh default list is not shared with a supplied argument either.
        let source2 = "function f(xs=[9]) { return xs }\na=f()\na.append(8);[f(), a]";
        assert_eq!(eval_repr(source2), "[[9], [9, 8]]");
    }

    #[test]
    fn defaults_not_evaluated_at_definition_time() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a=mark(1), b=mark(2)) { return [a, b] }\nlog";
        assert_eq!(eval_repr(source), "[]");
    }

    #[test]
    fn defaults_evaluated_left_to_right_only_when_omitted() {
        let prefix = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a=mark(1), b=mark(2), c=mark(3)) { return [a, b, c] }\n";
        // All omitted: declaration order.
        assert_eq!(eval_repr(&format!("{}r=f();[r, log]", prefix)), "[[1, 2, 3], [1, 2, 3]]");
        // Leading supplied positionally: its default is skipped.
        assert_eq!(eval_repr(&format!("{}r=f(9);[r, log]", prefix)), "[[9, 2, 3], [2, 3]]");
        // Supplied by keyword (out of declaration order): only the rest run,
        // still in declaration order.
        assert_eq!(eval_repr(&format!("{}r=f(c=99);[r, log]", prefix)), "[[1, 2, 99], [1, 2]]");
        assert_eq!(eval_repr(&format!("{}r=f(b=20);[r, log]", prefix)), "[[1, 20, 3], [1, 3]]");
        // All supplied: no default runs at all.
        assert_eq!(eval_repr(&format!("{}r=f(7, 8, 9);[r, log]", prefix)), "[[7, 8, 9], []]");
        assert_eq!(eval_repr(&format!("{}r=f(a=7, b=8, c=9);[r, log]", prefix)), "[[7, 8, 9], []]");
    }

    #[test]
    fn supplied_arguments_skip_defaults_that_would_raise() {
        assert_eq!(eval_repr("function f(a=missing_name) { return a }\nf(3)"), "3");
        assert_eq!(eval_repr("function f(a=1/0) { return a }\nf(9)"), "9");
        assert_eq!(eval_repr("function f(a=1, b=missing_name) { return [a, b] }\nf(b=4)"), "[1, 4]");
    }

    #[test]
    fn default_errors_propagate_from_the_call() {
        err_contains("function f(a=missing_name) { return a }\nf()", "undefined variable 'missing_name'");
        err_contains("function f(a=1/0) { return a }\nf()", "division by zero");
    }

    #[test]
    fn default_reading_later_param_is_uninitialized_local() {
        err_contains("function f(a=b, b=2) { return a }\nf()", "local variable 'b' is used before assignment");
        // No fall-through to a same-named global.
        err_contains("b=99\nfunction f(a=b, b=2) { return a }\nf()", "local variable 'b' is used before assignment");
        // Also when the later parameter is a method receiver in a default.
        err_contains("function f(a=b.append(1), b=[]) { return a }\nf()", "local variable 'b' is used before assignment");
    }

    #[test]
    fn default_reading_body_local_is_uninitialized_local() {
        err_contains("function f(a=local) { local=5; return a }\nf()", "local variable 'local' is used before assignment");
        err_contains("local=99\nfunction f(a=local) { local=5; return a }\nf()", "local variable 'local' is used before assignment");
    }

    #[test]
    fn default_may_read_globals_and_builtins() {
        // Global assigned after definition but before the call.
        assert_eq!(eval_repr("function f(a=g) { return a }\ng=42\nf()"), "42");
        assert_eq!(eval_repr("function f(a=length([1, 2, 3])) { return a }\nf()"), "3");
        assert_eq!(eval_repr("function f(a=string(7)) { return a }\nf()"), "\"7\"");
    }

    #[test]
    fn default_reads_functions_own_name() {
        let value = eval_value("function f(a=f) { return a == f }\nf()");
        assert!(matches!(value, Value::Bool(true)), "{}", value.repr());
        assert_eq!(eval_repr("function f(a=f) { return type(a) }\nf()"), "\"function\"");
        // The own-name default can drive recursion.
        let source = "function count(n, me=count) { if n == 0 { return 0 } return 1 + me(n - 1) }\ncount(3)";
        assert_eq!(eval_repr(source), "3");
    }

    #[test]
    fn too_many_positional_arguments_errors() {
        err_contains("function f(a, b=2) { return a }\nf(1, 2, 3)", "function 'f' expects at most 2 argument(s), got 3");
        err_contains("g=(a)=>a\ng(1, 2)", "function '<function>' expects at most 1 argument(s), got 2");
        err_contains("g=function foo(a) { return a }\ng(1, 2)", "function 'foo' expects at most 1 argument(s), got 2");
        err_contains("function f() { return 1 }\nf(1)", "function 'f' expects at most 0 argument(s), got 1");
    }

    #[test]
    fn missing_required_argument_errors() {
        err_contains("function f(a, b) { return a }\nf(1)", "function 'f' missing required argument(s): 'b'");
        err_contains("function f(a, b, c=3) { return a }\nf()", "function 'f' missing required argument(s): 'a', 'b'");
        err_contains("function f(a, b=2, c=3) { return a }\nf(c=9)", "function 'f' missing required argument(s): 'a'");
        err_contains("g=(a, b)=>a\ng(1)", "function '<function>' missing required argument(s): 'b'");
    }

    #[test]
    fn unexpected_keyword_argument_errors() {
        err_contains("function f(a) { return a }\nf(1, zz=2)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("function f(a) { return a }\nf(zz=2)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("g=(a)=>a\ng(a=1, zz=2)", "function '<function>' got an unexpected keyword argument 'zz'");
    }

    #[test]
    fn multiple_values_for_argument_errors() {
        err_contains("function f(a, b=2) { return a }\nf(1, a=5)", "function 'f' got multiple values for argument 'a'");
        err_contains("function f(a, b=2) { return a }\nf(1, 2, b=5)", "function 'f' got multiple values for argument 'b'");
    }

    #[test]
    fn binding_error_precedence_follows_spec_steps() {
        // Step 1 (too many positional) before step 2 (unknown keyword).
        err_contains("function f(a) { return a }\nf(1, 2, zz=3)", "function 'f' expects at most 1 argument(s), got 2");
        // Step 2 (unknown keyword) before step 3 (missing required).
        err_contains("function f(a, b=2) { return a }\nf(zz=1)", "function 'f' got an unexpected keyword argument 'zz'");
    }

    #[test]
    fn binding_checks_complete_before_any_default_runs() {
        // Each default below would raise division by zero; the binding error
        // must win, proving defaults (and the body) never ran.
        err_contains("function f(a=1/0) { return a }\nf(1, 2)", "function 'f' expects at most 1 argument(s), got 2");
        err_contains("function f(a=1/0) { return a }\nf(zz=1)", "function 'f' got an unexpected keyword argument 'zz'");
        err_contains("function f(a, b=1/0) { return a }\nf(1, a=2)", "function 'f' got multiple values for argument 'a'");
        err_contains("function f(r, a=1/0) { return r }\nf()", "function 'f' missing required argument(s): 'r'");
        // Unknown keyword also beats a default side effect: the mark() call
        // in the default must not happen, proven by a raising default above.
    }

    #[test]
    fn defaults_capture_enclosing_bindings_at_definition_time() {
        // Nested definition: default reads the enclosing local.
        assert_eq!(eval_repr("function make() { n=10; function inner(a=n+1) { return a } return inner() }\nmake()"), "11");
        // Snapshot is taken at definition time: later reassignment in the
        // defining scope is not visible to the default.
        assert_eq!(eval_repr("function make() { n=10; function inner(a=n) { return a } n=99; return inner() }\nmake()"), "10");
        // A default that is itself a closure captures the enclosing local.
        assert_eq!(eval_repr("function make() { n=5; function inner(f=()=>n) { return f() } return inner() }\nmake()"), "5");
        // A default can call a function captured from the enclosing scope.
        assert_eq!(eval_repr("function make() { function helper(x) { return x*3 } function inner(a=helper(4)) { return a } return inner() }\nmake()"), "12");
        // Enclosing parameters are captured into defaults too, whether the
        // inner function is a definition or a function expression.
        assert_eq!(eval_repr("function make(n) { function inner(a=n) { return a } return inner() }\nmake(7)"), "7");
        assert_eq!(eval_repr("function make() { n=10; g=function(a=n) { return a }; return g() }\nmake()"), "10");
        // Default is a lambda with its own default, closing over an outer local.
        assert_eq!(eval_repr("function make() { n=2; function inner(f=(x=n)=>x*10) { return f() } return inner() }\nmake()"), "20");
    }

    #[test]
    fn nested_function_defaults_capture_like_the_body() {
        let source = "function make() { n=10; return (d=n) => d + 1 }\nmake()()";
        assert_eq!(eval_repr(source), "11");
        let source2 = "function make() { n=10; f=(d=n) => d + 1; n=99; return f() }\nmake()";
        assert_eq!(eval_repr(source2), "11");
    }

    #[test]
    fn lambda_and_function_expression_defaults() {
        let source = "g=(a, b=2)=>[a, b]\nh=x=>x*2;[g(1), g(1, 9), g(b=5, a=1), h(21)]";
        assert_eq!(eval_repr(source), "[[1, 2], [1, 9], [1, 5], 42]");
        // Parenthesized arrow with only defaults, and with no parameters.
        assert_eq!(eval_repr("g=(a=5)=>a;[g(), g(9), g(a=3)]"), "[5, 9, 3]");
        assert_eq!(eval_repr("g=()=>7\ng()"), "7");
        // Anonymous and named function expressions.
        assert_eq!(eval_repr("g=function(a, b=a+1) { return [a, b] };[g(1), g(b=9, a=1)]"), "[[1, 2], [1, 9]]");
        assert_eq!(eval_repr("g=function foo(a, b=2) { return [a, b] }\ng(a=1)"), "[1, 2]");
        // Single-identifier arrow still works unchanged.
        assert_eq!(eval_repr("g=x=>x+1\ng(41)"), "42");
    }

    #[test]
    fn trailing_commas_in_params_and_args() {
        let source = "function f(a, b=2,) { return [a, b] }\ng=(a, b=3,)=>[a, b];[f(1,), f(1, b=9,), g(1,), g(b=4, a=2,)]";
        assert_eq!(eval_repr(source), "[[1, 2], [1, 9], [1, 3], [2, 4]]");
    }

    #[test]
    fn arbitrary_default_expressions() {
        // Lists, maps, calls with keyword arguments, and lambdas as defaults.
        assert_eq!(eval_repr("function f(a=[1, 2]) { return a }\nf()"), "[1, 2]");
        assert_eq!(eval_repr("function f(d={\"k\": 3}) { return d[\"k\"] }\nf()"), "3");
        assert_eq!(eval_repr("function g(u, v=10) { return u+v }\nfunction f(a=g(u=1, v=2)) { return a }\nf()"), "3");
        assert_eq!(eval_repr("function f(c=(x=4)=>x*2) { return c() }\nf()"), "8");
        assert_eq!(eval_repr("function f(c=(x)=>(y=3)=>x+y) { return c(10)() }\nf()"), "13");
    }

    #[test]
    fn duplicate_parameter_parse_errors() {
        err_contains("function f(a, a) { return a }", "duplicate parameter 'a'");
        err_contains("function f(a, b=1, a=2) { return a }", "duplicate parameter 'a'");
        err_contains("x=function(a, a) { return a }", "duplicate parameter 'a'");
        err_contains("g=(a, b, a)=>a", "duplicate parameter 'a'");
        err_contains("g=(a=1, a)=>a", "duplicate parameter 'a'");
    }

    #[test]
    fn required_after_default_parse_errors() {
        err_contains("function f(a=1, b) { return b }", "required parameter 'b' cannot follow parameter 'a' with a default value");
        err_contains("function f(a, b=1, c) { return c }", "required parameter 'c' cannot follow parameter 'b' with a default value");
        err_contains("x=function(a=1, b) { return b }", "required parameter 'b' cannot follow parameter 'a' with a default value");
        err_contains("g=(a=1, b)=>b", "required parameter 'b' cannot follow parameter 'a' with a default value");
        // Defaults-only and required-then-defaults remain valid.
        assert_eq!(eval_repr("function f(a=1, b=2) { return [a, b] }\nf()"), "[1, 2]");
    }

    #[test]
    fn call_argument_parse_errors() {
        err_contains("function f(a, b=2) { return a }\nf(a=1, 2)", "positional argument follows keyword argument");
        err_contains("function f(a=1) { return a }\nf(a=1, a=2)", "duplicate keyword argument 'a'");
        err_contains("function f(timeout=1) { return timeout }\nf(timeout=1, timeout=2)", "duplicate keyword argument 'timeout'");
        // The same grammar rules apply inside method calls.
        err_contains("xs=[]\nxs.append(x=1, x=2)", "duplicate keyword argument 'x'");
        err_contains("xs=[]\nxs.append(x=1, 2)", "positional argument follows keyword argument");
    }

    #[test]
    fn equality_in_calls_and_defaults_is_not_a_keyword_argument() {
        // `==` must not be mistaken for keyword `=`.
        assert_eq!(eval_repr("function f(a) { return a }\nf(1 == 1)"), "true");
        assert_eq!(eval_repr("function f(a=1 == 1) { return a }\nf()"), "true");
        assert_eq!(eval_repr("function f(a) { return a }\nf(a=1 == 2)"), "false");
    }

    #[test]
    fn builtins_are_positional_only() {
        err_contains("print(length(x=[1]))", "length() does not accept keyword arguments");
        // Keyword rejection wins over the arity check (type wants 1 positional).
        err_contains("x=type(a=1, b=2)", "type() does not accept keyword arguments");
        err_contains("x=length([1], extra=2)", "length() does not accept keyword arguments");
        err_contains("print(x=1)", "print() does not accept keyword arguments");
        // Also when the builtin is reached through a variable alias.
        err_contains("g=length\nprint(g(x=[1]))", "length() does not accept keyword arguments");
        // Argument expressions are still evaluated before the rejection:
        // `missing_name` as the keyword value errors first.
        err_contains("x=length(v=missing_name)", "undefined variable 'missing_name'");
    }

    #[test]
    fn builtin_methods_are_positional_only() {
        err_contains("xs=[]\nxs.append(x=1)", "append() does not accept keyword arguments");
        err_contains("s=\"hi\"\nprint(s.length(x=1))", "length() does not accept keyword arguments");
        err_contains("xs=[1]\nprint(xs.pop(x=0))", "pop() does not accept keyword arguments");
        err_contains("xs=[2, 1]\nxs.sort(key=1)", "sort() does not accept keyword arguments");
        err_contains("xs=[2, 1]\nxs.sort(1, 2, key=3)", "sort() does not accept keyword arguments");
        err_contains("xs=[]\nprint(xs.copy(x=1))", "copy() does not accept keyword arguments");
        // Keyword rejection wins over arity (append wants exactly 1 argument).
        err_contains("xs=[]\nxs.append(1, x=2)", "append() does not accept keyword arguments");
    }

    #[test]
    fn evaluation_order_callee_then_arguments() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction getf() { log.append(\"callee\"); return (x, y)=>x }\ngetf()(mark(\"a1\"), mark(\"a2\"))\nlog";
        assert_eq!(eval_repr(source), "[\"callee\", \"a1\", \"a2\"]");
    }

    #[test]
    fn evaluation_order_keyword_values_in_source_order() {
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction f(a, b=0, c=0) { return [a, b, c] }\nr=f(mark(1), c=mark(3), b=mark(2));[r, log]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 3, 2]]");
    }

    #[test]
    fn evaluation_order_method_arguments_before_receiver() {
        // Temporary receiver: the receiver call runs after the argument.
        let source = "log=[]\nfunction mark(v) { log.append(v); return v }\nfunction getlist() { log.append(\"recv\"); return [] }\ngetlist().append(mark(\"arg\"))\nlog";
        assert_eq!(eval_repr(source), "[\"arg\", \"recv\"]");
        // Place receiver: index sub-expressions run after the arguments.
        let source2 = "log=[]\nlists=[[1]]\nfunction idx() { log.append(\"idx\"); return 0 }\nfunction mark(v) { log.append(v); return 9 }\nlists[idx()].append(mark(\"arg\"));[lists, log]";
        assert_eq!(eval_repr(source2), "[[[1, 9]], [\"arg\", \"idx\"]]");
    }

    #[test]
    fn evaluation_order_sort_arguments_before_receiver() {
        let source = "log=[]\nfunction getlist() { log.append(\"recv\"); return [2, 1] }\nfunction keyfn() { log.append(\"arg\"); return (x)=>x }\ngetlist().sort(keyfn())\nlog";
        assert_eq!(eval_repr(source), "[\"arg\", \"recv\"]");
        // Place receiver: arguments first, then receiver index expressions
        // exactly once, and the sorted list is written back in place.
        let source2 = "log=[]\nlists=[[3, 1, 2]]\nfunction idx() { log.append(\"idx\"); return 0 }\nfunction keyfn() { log.append(\"arg\"); return (x)=>x }\nlists[idx()].sort(keyfn());[lists, log]";
        assert_eq!(eval_repr(source2), "[[[1, 2, 3]], [\"arg\", \"idx\"]]");
    }

    #[test]
    fn function_values_display_unchanged() {
        assert_eq!(eval_repr("function foo(a) { return a }\nstring(foo)"), "\"<fn foo>\"");
        assert_eq!(eval_repr("g=(a)=>a\nstring(g)"), "\"<function>\"");
        assert_eq!(eval_repr("g=function bar(a) { return a }\nstring(g)"), "\"<fn bar>\"");
        assert_eq!(eval_repr("string(length)"), "\"<builtin length>\"");
    }

    #[test]
    fn existing_calls_and_recursion_still_work() {
        assert_eq!(eval_repr("function fib(n) { if n < 2 { return n } return fib(n-1) + fib(n-2) }\nfib(10)"), "55");
        // Too few arguments for a plain function now uses the §6.3 message.
        err_contains("function f(a, b) { return a }\nf(1)", "function 'f' missing required argument(s): 'b'");
        err_contains("function f(a, b) { return a }\nf(1, 2, 3)", "function 'f' expects at most 2 argument(s), got 3");
        // Non-callable values keep their existing error shape.
        err_contains("x=1\nx()", "cannot call value of type number");
    }

    #[test]
    fn sort_key_function_receives_defaults() {
        // Internal positional calls fill omitted optional parameters.
        let source = "xs=[3, 1, 2]\nxs.sort((x, unused=0)=>x)\nxs";
        assert_eq!(eval_repr(source), "[1, 2, 3]");
    }

    #[test]
    fn keyword_argument_can_supply_every_parameter() {
        let source = "function f(a=1, b=2, c=3) { return [a, b, c] };[f(), f(c=30, b=20, a=10)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [10, 20, 30]]");
    }
}
