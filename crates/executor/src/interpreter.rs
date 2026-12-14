use celeris_core::ast::*;
use celeris_core::error::{err_kind, IResult, RuntimeError};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, validate_map_key, FunctionVal, RecordTypeVal, RecordVal, Value};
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
            StmtKind::RecordDecl { name, fields } => {
                let typ = Rc::new(RecordTypeVal { name: name.clone(), fields: fields.clone() });
                self.assign_var(name, Value::RecordType(typ));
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
                ExprKind::Paren(inner) => { cur = inner; }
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

    /// Bind a destructuring pattern (a name, or a list of names, possibly nested) to a value.
    fn bind_pattern(&mut self, pattern: &Expr, value: &Value, line: usize) -> IResult<()> {
        match &pattern.kind {
            ExprKind::Paren(inner) => self.bind_pattern(inner, value, line),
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
        fn unwrap_paren<'a>(expr: &'a Expr) -> &'a Expr {
            match &expr.kind {
                ExprKind::Paren(inner) => unwrap_paren(inner),
                _ => expr,
            }
        }
        let target_kind_expr = unwrap_paren(target);
        if let ExprKind::List(_) = &target_kind_expr.kind {
            return self.bind_pattern(target, &new_value, line);
        }
        if let ExprKind::Var(name) = &target_kind_expr.kind {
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
            ExprKind::Paren(inner) => self.eval(inner),
            ExprKind::Construct { head, fields } => self.eval_construct(head, fields, expr.line),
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


    fn eval_construct(&mut self, head: &Expr, fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        // Prefix check: a dotted head whose prefix is a record type has no
        // variants (the prefix is evaluated first, like the whole head).
        if let ExprKind::Get(prefix_obj, _) = &head.kind {
            let prefix_val = self.eval(prefix_obj)?;
            if let Value::RecordType(rt) = prefix_val {
                return Err(err_kind(line, "type", format!("record type {} has no variants", rt.name)));
            }
        }
        let record_type: Rc<RecordTypeVal> = match self.eval(head)? {
            Value::RecordType(rt) => rt,
            other => return Err(err_kind(line, "type", format!("cannot construct record from {} (type {})", other.repr(), other.type_name()))),
        };
        // Initializers evaluate left-to-right in source order.
        let mut evaluated: Vec<(String, Value)> = Vec::with_capacity(fields.len());
        for (field_name, field_expr) in fields {
            let value = self.eval(field_expr)?;
            evaluated.push((field_name.clone(), value));
        }
        // Then field-name validation: duplicate/unknown in source order,
        // then the first missing field in declaration order.
        let mut seen: Vec<String> = Vec::new();
        for (field_name, _) in &evaluated {
            if seen.contains(field_name) {
                return Err(err_kind(line, "value", format!("duplicate field '{}' in record {}", field_name, record_type.name)));
            }
            if !record_type.fields.iter().any(|f| f == field_name) {
                return Err(err_kind(line, "key", format!("record {} has no field '{}'", record_type.name, field_name)));
            }
            seen.push(field_name.clone());
        }
        for declared in &record_type.fields {
            if !seen.contains(declared) {
                return Err(err_kind(line, "value", format!("missing field '{}' for record {}", declared, record_type.name)));
            }
        }
        let mut values: Vec<Value> = Vec::with_capacity(record_type.fields.len());
        for declared in &record_type.fields {
            let value = evaluated.iter().find(|(name, _)| name == declared).expect("validated above").1.clone();
            values.push(value);
        }
        Ok(Value::Record(Rc::new(RecordVal { typ: record_type, fields: values })))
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
        // Keys must be mutually comparable in our ordering (all numbers or all strings);
        // checking up front lets the sort comparator stay infallible.
        if !keys.is_empty()
            && !keys.iter().all(|k| matches!(k, Value::Number(_)))
            && !keys.iter().all(|k| matches!(k, Value::Str(_)))
        {
            return Err(err_kind(line, "type", "sort() keys must be all numbers or all strings"));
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

        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                let target = self.place_mut(&root, &segments, line)?;
                *target.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
                return Ok(Value::None);
            }
        }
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
        Value::Record(rec) => match rec.typ.fields.iter().position(|f| f == name) {
            Some(pos) => Ok(rec.fields[pos].clone()),
            None => Err(err_kind(line, "key", format!("record {} has no field '{}'", rec.typ.name, name))),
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
            Value::Record(_) => {
                let typ_name = match &*cur { Value::Record(rec) => rec.typ.name.clone(), _ => unreachable!() };
                let pos = match cur.record_field_position(name) {
                    Some(pos) => pos,
                    None => return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name))),
                };
                let rec = cur.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                Ok(&mut rec.fields[pos])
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
            Value::Record(_) => {
                let typ_name = match &*parent { Value::Record(rec) => rec.typ.name.clone(), _ => unreachable!() };
                let pos = match parent.record_field_position(name) {
                    Some(pos) => pos,
                    None => return Err(err_kind(line, "key", format!("record {} has no field '{}'", typ_name, name))),
                };
                let rec = parent.make_record_mut().map_err(|e| err_kind(line, "type", e))?;
                rec.fields[pos] = value;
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


    fn ok_value(source: &str) -> Value {
        run_source(source).unwrap().expect("expected a trailing value")
    }
    fn repr_of(source: &str) -> String { ok_value(source).repr() }
    fn err_contains(source: &str, needle: &str) {
        let err = run_source(source).unwrap_err();
        assert!(err.msg.contains(needle), "expected {:?} in {:?}", needle, err.msg);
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
    fn record_declaration_and_construction() {
        let src = "record Point { x, y, }\np = Point { y: 2, x: 1 }\n";
        assert_eq!(repr_of(&format!("{src}p")), "Point { x: 1, y: 2 }");
        assert_eq!(repr_of(&format!("{src}type(p)")), "\"Point\"");
        assert_eq!(repr_of(&format!("{src}p.x")), "1");
        assert_eq!(repr_of(&format!("{src}string(p)")), "\"Point { x: 1, y: 2 }\"");
        assert_eq!(
            repr_of("record Point { x, y }\nPoint { y: 2, x: none }"),
            "Point { x: none, y: 2 }"
        );
        assert_eq!(
            repr_of("record Point { x, y }\nPoint { x: 1, y: 2, }"),
            "Point { x: 1, y: 2 }"
        );
    }

    #[test]
    fn zero_field_record() {
        let src = "record Empty {}\ne = Empty {}";
        assert_eq!(repr_of(&format!("{src}\ne")), "Empty {}");
        assert_eq!(repr_of(&format!("{src}\ntype(e)")), "\"Empty\"");
        assert_eq!(repr_of(&format!("{src}\nboolean(e)")), "true");
        assert_eq!(repr_of(&format!("{src}\ne == Empty {{}}")), "true");
    }

    #[test]
    fn record_declaration_errors() {
        err_contains("record Point { x, x }", "duplicate field 'x' in record Point");
        err_contains("record Point { x, y, x }", "duplicate field 'x' in record Point");
        err_contains(
            "function f() { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "if true { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "while true { record Point { x } }",
            "record declarations are only allowed at the top level",
        );
        err_contains(
            "function f() {\n  if true {\n    record P { x }\n  }\n}",
            "record declarations are only allowed at the top level",
        );
    }

    #[test]
    fn construction_field_errors() {
        err_contains(
            "record Point { x, y }\np = Point { x: 1 }",
            "missing field 'y' for record Point",
        );
        err_contains(
            "record Point { x, y }\np = Point { x: 1, y: 2, z: 3 }",
            "record Point has no field 'z'",
        );
        err_contains(
            "record Point { x, y }\np = Point { x: 1, x: 2, y: 3 }",
            "duplicate field 'x' in record Point",
        );
        err_contains(
            "record Point { x }\np = Point {}",
            "missing field 'x' for record Point",
        );
    }

    #[test]
    fn construction_evaluation_order_and_head_alias() {
        let base = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x, y }\n";
        assert_eq!(repr_of(&format!("{base}p = Point {{ y: track(2), x: track(1) }}\nlog")), "[2, 1]");
        assert_eq!(
            repr_of(&format!("{base}p = Point {{ y: track(2), x: track(1) }}\np")),
            "Point { x: 1, y: 2 }"
        );
        err_contains("record Point { x }\np = Missing { x: missing_var }", "undefined variable 'Missing'");
        assert_eq!(
            repr_of("record Point { x }\nAlias = Point\nAlias { x: 9 }"),
            "Point { x: 9 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nholders = {\"Point\": Point}\nholders.Point { x: 3 }"),
            "Point { x: 3 }"
        );
    }

    #[test]
    fn construction_head_errors() {
        err_contains(
            "record Point { x }\np = Point.Circle { x: 1 }",
            "record type Point has no variants",
        );
        err_contains(
            "record Point { x }\nn = 42\np = n { x: 1 }",
            "cannot construct record from 42 (type number)",
        );
        err_contains(
            "record Point { x }\ns = \"hi\"\np = s { x: 1 }",
            "cannot construct record from \"hi\" (type string)",
        );
        err_contains(
            "record Point { x }\np = Point { x: 1 }\nq = p { x: 2 }",
            "cannot construct record from Point { x: 1 } (type Point)",
        );
    }

    #[test]
    fn record_type_value_semantics() {
        let src = "record Point { x }\n";
        assert_eq!(repr_of(&format!("{src}type(Point)")), "\"type\"");
        assert_eq!(repr_of(&format!("{src}string(Point)")), "\"<record Point>\"");
        assert_eq!(repr_of(&format!("{src}Point")), "<record Point>");
        assert_eq!(repr_of(&format!("{src}Point == Point")), "true");
        assert_eq!(repr_of(&format!("{src}Point == Point.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}boolean(Point)")), "true");
        err_contains(&format!("{src}Point.foo()"), "type has no method 'foo'");
        err_contains(&format!("{src}y = Point.foo"), "type has no attribute 'foo' (methods must be called)");
        err_contains(&format!("{src}Point()"), "cannot call value of type type (<record Point>)");
    }

    #[test]
    fn record_type_redeclaration_and_reassignment() {
        let src = "record Point { x }\nold_type = Point\nold_val = Point { x: 1 }\nrecord Point { x }\n";
        assert_eq!(repr_of(&format!("{src}old_type == Point")), "false");
        assert_eq!(repr_of(&format!("{src}old_type == old_type.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}old_val == Point {{ x: 1 }}")), "false");
        assert_eq!(repr_of(&format!("{src}old_val == old_val.copy()")), "true");
        assert_eq!(repr_of(&format!("{src}old_val")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src}type(old_val)")), "\"Point\"");
        let src2 = "record Point { x }\np = Point { x: 1 }\nPoint = 42\n";
        assert_eq!(repr_of(&format!("{src2}type(Point)")), "\"number\"");
        assert_eq!(repr_of(&format!("{src2}p")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src2}type(p)")), "\"Point\"");
    }

    #[test]
    fn field_read_and_unknown_field() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\n";
        assert_eq!(repr_of(&format!("{src}p.x")), "1");
        err_contains(&format!("{src}p.z"), "record Point has no field 'z'");
        err_contains(&format!("{src}p.z = 3"), "record Point has no field 'z'");
        err_contains(&format!("{src}p.z += 3"), "record Point has no field 'z'");
        err_contains("record Inner { v }\nrecord Outer { pos }\no = Outer { pos: Inner { v: 1 } }\no.pos.z = 2", "record Inner has no field 'z'");
    }

    #[test]
    fn record_method_restrictions_and_callable_field() {
        let src = "record R { cb, val }\nfunction inc(x) { return x + 1 }\nr = R { cb: inc, val: 41 }\n";
        assert_eq!(repr_of(&format!("{src}result = (r.cb)(r.val)\nresult")), "42");
        assert_eq!(repr_of(&format!("{src}f = r.cb\nf(41)")), "42");
        assert_eq!(repr_of(&format!("{src}r.copy().val")), "41");
        err_contains(&format!("{src}r.cb(41)"), "R has no method 'cb'");
        err_contains(&format!("{src}r.length()"), "R has no method 'length'");
        err_contains(&format!("{src}r.anything(1)"), "R has no method 'anything'");
    }


    #[test]
    fn parenthesized_mutating_receivers_discard_mutation() {
        // SPEC 7.1: a mutating COW method whose receiver is a parenthesized
        // expression (not a place) is applied to a temporary: the return
        // value is kept, the mutation is discarded.
        assert_eq!(repr_of("xs = [1]; (xs).append(2); xs"), "[1]");
        assert_eq!(repr_of("xs = [1]; xs.append(2); xs"), "[1, 2]");
        assert_eq!(repr_of("xs = [1, 2]; result = (xs).pop(); result"), "2");
        assert_eq!(repr_of("xs = [1, 2]; (xs).pop(); xs"), "[1, 2]");
        assert_eq!(repr_of("xs = [2, 1]; (xs).sort(); xs"), "[2, 1]");
        // Nested place-shaped receiver: (b.items) is parenthesized, so the
        // append/pop lands on a temporary list, not on b.items.
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; (b.items).append(2); b"), "Box { items: [1] }");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; result = (b.items).pop(); result"), "1");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; (b.items).pop(); b"), "Box { items: [1] }");
        assert_eq!(repr_of("record Box { items }\nb = Box { items: [1] }; b.items.append(2); b"), "Box { items: [1, 2] }");
    }

    #[test]
    fn records_in_try_catch_elif_and_fstrings() {
        // Record construction errors are catchable with stable kinds.
        assert_eq!(
            repr_of("record Point { x, y }\ntry { p = Point { x: 1 } } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"value\", \"missing field 'y' for record Point\"]"
        );
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\ntry { q = p.z } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"key\", \"record Point has no field 'z'\"]"
        );
        assert_eq!(
            repr_of("record Point { x }\nn = 42\ntry { q = n { x: 1 } } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"type\", \"cannot construct record from 42 (type number)\"]"
        );
        // finally runs after a caught record error.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\nresult = 0\ntry { q = p.z } catch e { result = 1 } finally { result += 10 }\nresult"),
            "11"
        );
        // elif chains (statement and expression) over record conditions.
        assert_eq!(
            repr_of("record Point { ok }\nresult = 0\nif (Point { ok: false }).ok { result = 1 } elif (Point { ok: true }).ok { result = 2 } else { result = 3 }\nresult"),
            "2"
        );
        assert_eq!(
            repr_of("record Point { ok }\nv = if (Point { ok: false }).ok { 1 } elif (Point { ok: true }).ok { 2 } else { 3 }\nv"),
            "2"
        );
        // Formatted strings interpolate records and record types by Display,
        // and construction literals work inside interpolations.
        let displayed = ok_value("record Point { x, y }\np = Point { x: 1, y: 2 }\nf\"p={p} type={Point} x={p.x}\"");
        match &displayed {
            Value::Str(s) => assert_eq!(&**s, "p=Point { x: 1, y: 2 } type=<record Point> x=1"),
            other => panic!("expected string, got {}", other.repr()),
        }
        let built = ok_value("record Point { x, y }\nf\"{Point { x: 7, y: 8 } }\"");
        match &built {
            Value::Str(s) => assert_eq!(&**s, "Point { x: 7, y: 8 }"),
            other => panic!("expected string, got {}", other.repr()),
        }
        // Comparisons remain non-associative; parenthesized grouping works.
        err_contains(
            "record Point { x }\np = Point { x: 1 }\nq = Point { x: 1 }\np == q == true",
            "comparison operators cannot be chained",
        );
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 1 }\nq = Point { x: 1 }\nresult = (p == q) == true\nresult"),
            "true"
        );
    }

    #[test]
    fn method_extraction_is_an_error_for_other_types() {
        err_contains("y = \"hi\".upper", "string has no attribute 'upper' (methods must be called)");
        err_contains("xs = [1]\ny = xs.append", "list has no attribute 'append' (methods must be called)");
        err_contains("y = (1).foo", "number has no attribute 'foo' (methods must be called)");
        err_contains("y = true.foo", "bool has no attribute 'foo' (methods must be called)");
        err_contains("y = none.foo", "none has no attribute 'foo' (methods must be called)");
        assert_eq!(repr_of("m = {\"a\": 1}\nm.a"), "1");
    }

    #[test]
    fn record_cow_simple_and_compound() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\nq = p\nq.x = 99\nq.y += 1\n";
        assert_eq!(repr_of(&format!("{src}p")), "Point { x: 1, y: 2 }");
        assert_eq!(repr_of(&format!("{src}q")), "Point { x: 99, y: 3 }");
        assert_eq!(repr_of(&format!("{src}result = [p, q]\nresult")), "[Point { x: 1, y: 2 }, Point { x: 99, y: 3 }]");
        assert_eq!(repr_of(&format!("{src}p.copy() == p")), "true");
    }

    #[test]
    fn record_cow_nested_and_list_fields() {
        let src = "record Inner { v }\nrecord Outer { pos, items }\ninner = Inner { v: 1 }\no1 = Outer { pos: inner, items: [10, 20] }\no2 = o1\no2.pos.v = 99\no2.items[0] = 77\no2.items.append(30)\no2.pos.v += 1\n";
        assert_eq!(repr_of(&format!("{src}o1")), "Outer { pos: Inner { v: 1 }, items: [10, 20] }");
        assert_eq!(repr_of(&format!("{src}o2")), "Outer { pos: Inner { v: 100 }, items: [77, 20, 30] }");
        assert_eq!(repr_of(&format!("{src}inner")), "Inner { v: 1 }");
        let src2 = "record Inner { v }\nrecord Outer { pos }\no = Outer { pos: Inner { v: 1 } }\narr = [o]\narr2 = arr.copy()\narr[0].pos.v = 55\n";
        assert_eq!(repr_of(&format!("{src2}arr")), "[Outer { pos: Inner { v: 55 } }]");
        assert_eq!(repr_of(&format!("{src2}arr2")), "[Outer { pos: Inner { v: 1 } }]");
        assert_eq!(repr_of(&format!("{src2}o")), "Outer { pos: Inner { v: 1 } }");
        let src3 = "record Box { items }\na = Box { items: [3, 1, 2] }\nb = a\na.items.sort()\n";
        assert_eq!(repr_of(&format!("{src3}a")), "Box { items: [1, 2, 3] }");
        assert_eq!(repr_of(&format!("{src3}b")), "Box { items: [3, 1, 2] }");
    }

    #[test]
    fn record_mutation_through_function_and_global() {
        let src = "record Point { x }\nfunction bump(p) { p.x += 10\n return p }\norig = Point { x: 1 }\nchanged = bump(orig)\n";
        assert_eq!(repr_of(&format!("{src}orig")), "Point { x: 1 }");
        assert_eq!(repr_of(&format!("{src}changed")), "Point { x: 11 }");
        let src2 = "record Box { items }\ng = Box { items: [] }\nfunction add() { g.items.append(5) }\nadd()\n";
        assert_eq!(repr_of(&format!("{src2}g")), "Box { items: [5] }");
        let src3 = "record Point { x }\nfunction make(v) { p = Point { x: v }\n return () => p.x }\n";
        assert_eq!(repr_of(&format!("{src3}make(7)()")), "7");
    }

    #[test]
    fn record_equality() {
        let src = "record Point { x, y }\np = Point { x: 1, y: 2 }\n";
        assert_eq!(repr_of(&format!("{src}p == Point {{ y: 2, x: 1 }}")), "true");
        assert_eq!(repr_of(&format!("{src}p != Point {{ x: 1, y: 3 }}")), "true");
        assert_eq!(repr_of(&format!("{src}p == {{\"x\": 1, \"y\": 2}}")), "false");
        assert_eq!(repr_of(&format!("{src}p == [1, 2]")), "false");
        assert_eq!(repr_of(&format!("{src}p == \"x\"")), "false");
        assert_eq!(
            repr_of("record A { x }\nrecord B { x }\nA { x: 1 } == B { x: 1 }"),
            "false"
        );
        assert_eq!(
            repr_of("record Inner { v }\nrecord Outer { pos }\nOuter { pos: Inner { v: 1 } } == Outer { pos: Inner { v: 1 } }"),
            "true"
        );
    }

    #[test]
    fn record_and_type_map_keys() {
        let src = "record Point { x, y }\nm = {}\nm[Point { x: 1, y: 2 }] = \"a\"\n";
        assert_eq!(repr_of(&format!("{src}m[Point {{ y: 2, x: 1 }}]")), "\"a\"");
        assert_eq!(repr_of(&format!("{src}m.get(Point {{ x: 9, y: 9 }}, \"missing\")")), "\"missing\"");
        assert_eq!(repr_of(&format!("{src}Point {{ x: 1, y: 2 }} in m")), "true");
        assert_eq!(repr_of(&format!("{src}Point {{ x: 9, y: 9 }} in m")), "false");
        assert_eq!(
            repr_of("record Point { x }\nlit = {Point { x: 1 }: \"lit\"}\nlit[Point { x: 1 }]"),
            "\"lit\""
        );
        let src2 = "record Point { x }\nm = {}\nm[Point] = \"typekey\"\n";
        assert_eq!(repr_of(&format!("{src2}m[Point.copy()]")), "\"typekey\"");
        assert_eq!(repr_of(&format!("{src2}Point in m")), "true");
        let src3 = "record Point { x }\nm = {Point { x: 1 }: \"a\", Point { x: 2 }: \"b\", Point { x: 1 }: \"c\"}\n";
        assert_eq!(repr_of(&format!("{src3}result = [m[Point {{ x: 1 }}], length(m)]\nresult")), "[\"c\", 2]");
        err_contains(
            "record Point { x }\nold = Point\nrecord Point { x }\nm = {old { x: 1 }: \"a\"}\nm[Point { x: 1 }]",
            "key not found:",
        );
    }

    #[test]
    fn nan_record_map_keys_rejected() {
        err_contains(
            "record Point { x, y }\nm = {Point { x: float(\"NaN\"), y: 1 }: 1}",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nm[Point { x: [float(\"NaN\")] }] = 1",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.get(rec)",
            "cannot use NaN as a map key",
        );
        err_contains(
            "record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nrec in m",
            "cannot use NaN as a map key",
        );
        err_contains(
            "m = {}\nm[float(\"NaN\")] = 1",
            "cannot use NaN as a map key",
        );
        err_contains("record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.set(rec, 1)", "cannot use NaN as a map key");
        err_contains("record Point { x }\nm = {}\nrec = Point { x: float(\"NaN\") }\nm.contains(rec)", "cannot use NaN as a map key");
        assert_eq!(repr_of("record Point { x }\nPoint { x: float(\"NaN\") }"), "Point { x: NaN }");
    }

    #[test]
    fn record_display_repr_and_truthiness() {
        let src = "record Inner { s }\nrecord Outer { inner, xs }\no = Outer { xs: [Inner { s: \"a\" }], inner: Inner { s: \"b\" }}\n";
        assert_eq!(repr_of(&format!("{src}o")), "Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }");
        let displayed = ok_value(&format!("{src}string(o)"));
        match &displayed {
            Value::Str(s) => assert_eq!(&**s, "Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }"),
            other => panic!("expected string, got {}", other.repr()),
        }
        assert_eq!(repr_of(&format!("{src}result = [o]\nresult")), "[Outer { inner: Inner { s: \"b\" }, xs: [Inner { s: \"a\" }] }]");
        assert_eq!(repr_of(&format!("{src}boolean(o)")), "true");
        assert_eq!(repr_of(&format!("{src}result = if o {{ 1 }} else {{ 2 }}\nresult")), "1");
        assert_eq!(repr_of("record User { name }\nUser { name: \"ada\" }"), "User { name: \"ada\" }");
    }

    #[test]
    fn record_restriction_errors() {
        let src = "record Point { x }\np = Point { x: 1 }\n";
        err_contains(&format!("{src}for i in p {{ print(i) }}"), "cannot iterate over Point");
        err_contains(&format!("{src}p[0]"), "cannot index Point { x: 1 } (type Point)");
        err_contains(&format!("{src}p[0:1]"), "cannot slice Point { x: 1 } (type Point)");
        err_contains(&format!("{src}length(p)"), "length() of Point { x: 1 } (type Point)");
        err_contains(&format!("{src}p < p"), "cannot compare Point and Point");
        err_contains(&format!("{src}p <= p"), "cannot compare Point and Point");
        err_contains(&format!("{src}min(p, p)"), "cannot compare Point and Point");
        err_contains(&format!("{src}max(p, p)"), "cannot compare Point and Point");
        err_contains(&format!("{src}enumerate(p)"), "enumerate() expects a list, string or map, got Point");
        err_contains(&format!("{src}p()"), "cannot call value of type Point (Point { x: 1 })");
        err_contains(&format!("{src}p[0] = 2"), "cannot assign index on Point { x: 1 } (type Point)");
        err_contains("record Point { x }\nlength(Point)", "length() of <record Point> (type type)");
        err_contains("record Point { x }\nfor i in Point { print(i) }", "cannot iterate over type");
        err_contains("record Point { x }\nPoint[0]", "cannot index <record Point> (type type)");
        err_contains("record Point { x }\nPoint < Point", "cannot compare type and type");
    }

    #[test]
    fn construction_block_header_positions() {
        let src = "record Point { ok, x }\nresult = 0\nif (Point { ok: true, x: 1 }).ok { result = 1 }\n";
        assert_eq!(repr_of(&format!("{src}result")), "1");
        assert_eq!(
            repr_of("record Point { ok }\nv = if (Point { ok: false }).ok { 10 } else { 20 }\nv"),
            "20"
        );
        let srcw = "record Point { ok, x }\ni = 0\nwhile (Point { ok: true, x: i }).x < 2 { i += 1 }\n";
        assert_eq!(repr_of(&format!("{srcw}i")), "2");
        assert_eq!(
            repr_of("record Outer { items }\ntotal = 0\nfor v in (Outer { items: [1, 2, 3] }).items { total += v }\ntotal"),
            "6"
        );
        err_contains(
            "record Point { ok }\nif Point { ok: true }.ok { print(1) }",
            "expected expression",
        );
        err_contains(
            "record Point { x }\nfor i in Point { x: 1 } { print(i) }",
            "expected expression",
        );
        err_contains(
            "record Point { x }\nwhile Point { x: 1 }.x { print(1) }",
            "expected expression",
        );
        // A variable at the end of a header condition is not mistaken
        // for a construction head: the brace opens the block.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 9 }\nq = Point { x: 9 }\nresult = 0\nif p == q { result = 1 }\nresult"),
            "1"
        );
        // Parenthesized on the right-hand side works; directly it does not.
        assert_eq!(
            repr_of("record Point { x }\np = Point { x: 9 }\nresult = 0\nif p == (Point { x: 9 }) { result = 1 }\nresult"),
            "1"
        );
        err_contains(
            "record Point { x }\np = Point { x: 9 }\nif p == Point { x: 9 } { print(1) }",
            "expected expression",
        );
    }

    #[test]
    fn construction_in_various_contexts() {
        assert_eq!(
            repr_of("record Point { x, y }\nfunction make() { return Point { x: 1, y: 2 } }\nmake()"),
            "Point { x: 1, y: 2 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nfunction identity(v) { return v }\nidentity(Point { x: 5 }).x"),
            "5"
        );
        assert_eq!(
            repr_of("record Point { x }\nxs = [Point { x: 3 }]\nxs[0]"),
            "Point { x: 3 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nm = {\"p\": Point { x: 5 }}\nm.p"),
            "Point { x: 5 }"
        );
        assert_eq!(
            repr_of("record Point { x }\nPoint { x: 1 }.x"),
            "1"
        );
        assert_eq!(
            repr_of("record Point { x }\nPoint { x: 1 }.copy()"),
            "Point { x: 1 }"
        );
    }

    #[test]
    fn map_dot_access_unchanged_with_records() {
        assert_eq!(
            repr_of("record Point { x }\nm = {\"fn\": Point { x: 9 }}\nm.fn.x"),
            "9"
        );
        assert_eq!(
            repr_of("function inc(x) { return x + 1 }\nm = {\"f\": inc}\ng = m.f\ng(41)"),
            "42"
        );
        err_contains(
            "function inc(x) { return x + 1 }\nm = {\"f\": inc}\nm.f(41)",
            "map has no method 'f'",
        );
        assert_eq!(
            repr_of("record Holder { m }\nh = Holder { m: {\"a\": 1} }\nh.m.a"),
            "1"
        );
        let src = "record Holder { m }\nh = Holder { m: {\"a\": 1} }\nh.m.a = 2\n";
        assert_eq!(repr_of(&format!("{src}h")), "Holder { m: {\"a\": 2} }");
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
}
