use celeris_core::ast::*;
use celeris_core::error::{err, IResult};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index};
use celeris_core::value::{map_get, map_insert, map_position, FunctionVal, ModuleVal, Value};
use celeris_stdlib::{call_builtin, call_method_on_value, is_builtin};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

enum Flow { Normal, Break, Continue, Return(Value) }

struct Frame {
    locals: HashMap<String, Value>,
    // By-value snapshot taken at `fn` definition time (clone of the visible locals).
    captured: HashMap<String, Value>,
    // Function-wide local names (statically determined, §6.4).
    local_names: HashSet<String>,
    captured_uninitialized: HashSet<String>,
    module_id: usize,
}

#[derive(Clone)]
enum Segment { Index(Value), Key(String) }

struct ModuleEnv {
    display: String,
    identity: String,
    #[allow(dead_code)]
    canonical: Option<PathBuf>,
    globals: HashMap<String, Value>,
    imports: HashMap<String, Value>,
    exports: HashMap<String, Value>,
    initialized: bool,
}

#[derive(Clone, PartialEq)]
enum RootClass { Local, Captured, Global(usize), Imported(usize) }

#[derive(Clone)]
enum ImportKind {
    Import { binding: String },
    From { items: Vec<(String, String)> },
}

#[derive(Clone)]
struct ImportDeclInfo {
    dotted: String,
    kind: ImportKind,
    dep_id: Option<usize>,
}

impl ImportDeclInfo {
    fn bindings(&self) -> Vec<String> {
        match &self.kind {
            ImportKind::Import { binding } => vec![binding.clone()],
            ImportKind::From { items } => items.iter().map(|(_, b)| b.clone()).collect(),
        }
    }
}

#[derive(Clone)]
struct LoadedModule {
    id: usize,
    stmts: Vec<Stmt>,
    decls: Vec<ImportDeclInfo>,
}

#[allow(dead_code)]
struct LoadFrame {
    id: usize,
    identity: String,
    display: String,
}

pub struct Interpreter {
    modules: Vec<ModuleEnv>,
    frames: Vec<Frame>,
    script_args: Vec<String>,
    current_module: usize,
    project_root: PathBuf,
    project_root_override: Option<PathBuf>,
    module_cache: HashMap<String, usize>,
    native_modules: HashMap<String, HashMap<String, Value>>,
}

impl Default for Interpreter { fn default() -> Self { Self::new() } }

impl Interpreter {
    pub fn new() -> Self {
        let root = ModuleEnv {
            display: "main".to_string(),
            identity: "repl:root".to_string(),
            canonical: None,
            globals: HashMap::new(),
            imports: HashMap::new(),
            exports: HashMap::new(),
            initialized: false,
        };
        Interpreter {
            modules: vec![root],
            frames: Vec::new(),
            script_args: Vec::new(),
            current_module: 0,
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_root_override: None,
            module_cache: HashMap::new(),
            native_modules: HashMap::new(),
        }
    }

    pub fn set_script_args(&mut self, args: Vec<String>) { self.script_args = args; }

    pub fn set_project_root(&mut self, root: PathBuf) {
        let root = absolutize_path(&root);
        self.project_root_override = Some(root.clone());
        self.project_root = root;
    }

    pub fn set_project_root_override(&mut self, root: Option<PathBuf>) {
        if let Some(root) = root { self.set_project_root(root); }
    }

    pub fn project_root(&self) -> &Path { &self.project_root }

    /// Register a native module by dotted name (extension point; no bundled
    /// native modules are registered by default, so `std.*` lookups fail
    /// with module-not-found). Registration is rejected for the reserved
    /// `std` namespace and for duplicate names (§10.2).
    pub fn register_native_module(&mut self, name: &str, exports: HashMap<String, Value>) -> Result<(), String> {
        if name == "std" || name.starts_with("std.") {
            return Err(format!("cannot register native module '{}': 'std' is reserved", name));
        }
        if self.native_modules.contains_key(name) {
            return Err(format!("cannot register native module '{}': already registered", name));
        }
        self.native_modules.insert(name.to_string(), exports);
        Ok(())
    }

    fn active_module_id(&self) -> usize {
        if let Some(frame) = self.frames.last() { frame.module_id } else { self.current_module }
    }

    fn classify_root(&self, name: &str, line: usize) -> IResult<(RootClass, Value)> {
        if let Some(frame) = self.frames.last() {
            if let Some(v) = frame.locals.get(name) { return Ok((RootClass::Local, v.clone())); }
            if frame.local_names.contains(name) {
                return Err(err(line, format!("local variable '{}' is used before assignment", name)));
            }
            if frame.captured_uninitialized.contains(name) {
                return Err(err(line, format!("local variable '{}' is used before assignment", name)));
            }
            if let Some(v) = frame.captured.get(name) { return Ok((RootClass::Captured, v.clone())); }
        }
        let module_id = self.active_module_id();
        if let Some(env) = self.modules.get(module_id) {
            if let Some(v) = env.globals.get(name) { return Ok((RootClass::Global(module_id), v.clone())); }
            if let Some(v) = env.imports.get(name) { return Ok((RootClass::Imported(module_id), v.clone())); }
        }
        Err(err(line, format!("undefined variable '{}'", name)))
    }

    fn module_export_value(&self, mv: &ModuleVal, name: &str, line: usize) -> IResult<Value> {
        if let Some(env) = self.modules.get(mv.id) {
            if let Some(v) = env.exports.get(name) { return Ok(v.clone()); }
        }
        if name.starts_with('_') {
            Err(err(line, format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err(line, format!("module '{}' has no exported name '{}'", mv.display, name)))
        }
    }

    fn namespace_value(&self, module_id: usize) -> Value {
        let env = &self.modules[module_id];
        Value::Module(ModuleVal { id: module_id, display: env.display.clone(), identity: env.identity.clone() })
    }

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
        let decls = extract_import_decls(stmts);
        if !decls.is_empty() {
            self.load_repl_imports(stmts, &decls)?;
        }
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
        // §6.4/§9.6: frame locals (function-wide; uninitialized is an
        // error), then captures, then the defining module's own globals and
        // read-only imports, then builtins. Caller frames are never consulted.
        if let Some(frame) = self.frames.last() {
            if let Some(v) = frame.locals.get(name) { return Ok(v.clone()); }
            if frame.local_names.contains(name) {
                return Err(err(line, format!("local variable '{}' is used before assignment", name)));
            }
            if let Some(v) = frame.captured.get(name) { return Ok(v.clone()); }
            if frame.captured_uninitialized.contains(name) {
                return Err(err(line, format!("local variable '{}' is used before assignment", name)));
            }
        }
        let module_id = self.active_module_id();
        if let Some(env) = self.modules.get(module_id) {
            if let Some(v) = env.globals.get(name) { return Ok(v.clone()); }
            if let Some(v) = env.imports.get(name) { return Ok(v.clone()); }
        }
        if is_builtin(name) { return Ok(Value::Builtin(name.to_string())); }
        Err(err(line, format!("undefined variable '{}'", name)))
    }

    fn find_binding_mut(&mut self, name: &str) -> Option<&mut Value> {
        let module_id = self.active_module_id();
        if let Some(frame) = self.frames.last_mut() {
            if let Some(v) = frame.locals.get_mut(name) { return Some(v); }
            if let Some(v) = frame.captured.get_mut(name) { return Some(v); }
        }
        let env = &mut self.modules[module_id];
        if let Some(v) = env.globals.get_mut(name) { return Some(v); }
        env.imports.get_mut(name)
    }

    /// Snapshot of the defining frame's visible bindings (its flattened
    /// captures plus its locals), captured by value into a new function.
    /// Caller frames are never included.
    fn snapshot_captured(&self) -> (HashMap<String, Value>, HashSet<String>) {
        let Some(frame) = self.frames.last() else { return (HashMap::new(), HashSet::new()); };
        let mut captured = frame.captured.clone();
        let mut uninitialized = frame.captured_uninitialized.clone();
        // Any function-wide local shadows a same-named captured entry, even
        // while still uninitialized (§6.4).
        for name in &frame.local_names {
            captured.remove(name);
            uninitialized.remove(name);
        }
        for (k, v) in &frame.locals { captured.insert(k.clone(), v.clone()); }
        for name in &frame.local_names {
            if !frame.locals.contains_key(name) {
                uninitialized.insert(name.clone());
            }
        }
        (captured, uninitialized)
    }

    /// Bare assignment: local to the innermost function call, own-module
    /// global at top level. Top-level assignment to a read-only imported
    /// binding is an error (§9.3); inside a function it is function-wide
    /// local and shadows the import.
    fn assign_var(&mut self, name: &str, value: Value, line: usize) -> IResult<()> {
        if let Some(frame) = self.frames.last_mut() {
            frame.locals.insert(name.to_string(), value);
            return Ok(());
        }
        let module_id = self.current_module;
        if self.modules[module_id].imports.contains_key(name) {
            return Err(err(line, format!("cannot assign to imported binding '{}'", name)));
        }
        self.modules[module_id].globals.insert(name.to_string(), value);
        Ok(())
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
                let (captured, captured_uninitialized) = self.snapshot_captured();
                let func = FunctionVal {
                    name: Some(name.clone()),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured,
                    captured_uninitialized,
                    module_id: self.active_module_id(),
                };
                self.assign_var(name, Value::Function(Rc::new(func)), stmt.line)?;
                Ok(Flow::Normal)
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => Ok(Flow::Normal),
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
        let (class, root_value) = self.classify_root(root, line)?;
        if !matches!(root_value, Value::Module(_)) {
            match class {
                RootClass::Captured => {
                    return Err(err(line, format!("cannot mutate captured binding '{}' (captured by value; use a cell)", root)));
                }
                RootClass::Imported(_) => {
                    return Err(err(line, format!("cannot mutate imported binding '{}' (read-only)", root)));
                }
                _ => {}
            }
        }
        let mut cur = self.find_binding_mut(root)
            .ok_or_else(|| err(line, format!("undefined variable '{}'", root)))?;
        for seg in segments {
            cur = descend_mut(cur, seg, line)?;
        }
        Ok(cur)
    }

    fn value_at_segment(&self, cur: &Value, seg: &Segment, line: usize) -> IResult<Value> {
        match seg {
            Segment::Index(v) => index_value(cur, v, line),
            Segment::Key(k) => match cur {
                Value::Module(mv) => self.module_export_value(mv, k, line),
                _ => index_value(cur, &Value::str(k.clone()), line),
            },
        }
    }

    fn value_at_place(&self, root_value: Value, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = root_value;
        for seg in segments {
            cur = self.value_at_segment(&cur, seg, line)?;
        }
        Ok(cur)
    }

    fn read_place(&self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = self.value_at_segment(&cur, seg, line)?;
        }
        Ok(cur)
    }

    /// Bind a destructuring pattern (a name, or a list of names, possibly nested) to a value.
    fn bind_pattern(&mut self, pattern: &Expr, value: &Value, line: usize) -> IResult<()> {
        match &pattern.kind {
            ExprKind::Var(name) => { self.assign_var(name, value.clone(), line)?; Ok(()) }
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
            self.assign_var(name, computed, line)?;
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
                let (captured, captured_uninitialized) = self.snapshot_captured();
                let func = FunctionVal {
                    name: name.clone(),
                    params: params.clone(),
                    body: Rc::new(body.clone()),
                    captured,
                    captured_uninitialized,
                    module_id: self.active_module_id(),
                };
                Ok(Value::Function(Rc::new(func)))
            }
            ExprKind::IfExpr { cond, then_expr, else_expr } => {
                if self.eval(cond)?.truthy() { self.eval(then_expr) } else { self.eval(else_expr) }
            }
            ExprKind::Get(obj, name) => {
                let base = self.eval(obj)?;
                match &base {
                    Value::Module(mv) => self.module_export_value(mv, name, expr.line),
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
        if method == "copy" {
            let mut owned = self.eval(receiver)?;
            return call_method_on_value(&mut owned, method, &args, line);
        }
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                let (class, root_value) = self.classify_root(&root, line)?;
                let receiver_value = self.value_at_place(root_value.clone(), &segments, line)?;
                if matches!(receiver_value, Value::Module(_)) {
                    return self.call_module_export_value(&receiver_value, method, args, line);
                }
                if method == "sort" {
                    return self.eval_sort(receiver_value, Some((root, segments, class, root_value)), args, line);
                }
                if is_mutating_method(&receiver_value, method) {
                    if let Value::Module(mv) = &root_value {
                        if let Some(Segment::Key(k)) = segments.first() {
                            return Err(err(line, format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k)));
                        }
                    } else {
                        match class {
                            RootClass::Captured => {
                                return Err(err(line, format!("cannot mutate captured binding '{}' (captured by value; use a cell)", root)));
                            }
                            RootClass::Imported(_) => {
                                return Err(err(line, format!("cannot mutate imported binding '{}' (read-only)", root)));
                            }
                            _ => {}
                        }
                    }
                    let target = self.place_mut(&root, &segments, line)?;
                    return call_method_on_value(target, method, &args, line);
                }
                let mut owned = receiver_value;
                return call_method_on_value(&mut owned, method, &args, line);
            }
        }
        let owned = self.eval(receiver)?;
        if matches!(owned, Value::Module(_)) {
            return self.call_module_export_value(&owned, method, args, line);
        }
        if method == "sort" {
            return self.eval_sort(owned, None, args, line);
        }
        let mut owned = owned;
        call_method_on_value(&mut owned, method, &args, line)
    }

    fn call_module_export_value(&mut self, receiver: &Value, name: &str, args: Vec<Value>, line: usize) -> IResult<Value> {
        let mv = match receiver {
            Value::Module(mv) => mv.clone(),
            _ => unreachable!("call_module_export_value on non-module"),
        };
        if let Some(env) = self.modules.get(mv.id) {
            if let Some(v) = env.exports.get(name) {
                let v = v.clone();
                return self.call_value(&v, args, line);
            }
        }
        if name.starts_with('_') {
            Err(err(line, format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err(line, format!("module '{}' has no exported name '{}': module has no method '{}'", mv.display, name, name)))
        }
    }

    fn eval_sort(&mut self, base: Value, place: Option<(String, Vec<Segment>, RootClass, Value)>, args: Vec<Value>, line: usize) -> IResult<Value> {
        arity("sort()", &args, &[0, 1], line)?;
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err(line, format!("sort() must be called on a list, got {}", other.type_name()))),
        };
        if let Some((root, segments, class, root_value)) = &place {
            if let Value::Module(mv) = root_value {
                if let Some(Segment::Key(k)) = segments.first() {
                    return Err(err(line, format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k)));
                }
            } else {
                match class {
                    RootClass::Captured => {
                        return Err(err(line, format!("cannot mutate captured binding '{}' (captured by value; use a cell)", root)));
                    }
                    RootClass::Imported(_) => {
                        return Err(err(line, format!("cannot mutate imported binding '{}' (read-only)", root)));
                    }
                    _ => {}
                }
            }
        }
        let mut keys: Vec<Value> = Vec::with_capacity(items.len());
        if args.is_empty() {
            keys.extend(items.iter().cloned());
        } else {
            for item in &items {
                keys.push(self.call_value(&args[0], vec![item.clone()], line)?);
            }
        }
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
        if let Some((root, segments, _, _)) = &place {
            let target = self.place_mut(root, segments, line)?;
            *target.make_list_mut().map_err(|e| err(line, e))? = sorted;
        }
        Ok(Value::None)
    }

    fn exec_top_block(&mut self, stmts: &[Stmt]) -> IResult<()> {
        for stmt in stmts {
            match self.exec_stmt(stmt)? {
                Flow::Normal => {}
                Flow::Break => return Err(err(stmt.line, "'break' outside a loop")),
                Flow::Continue => return Err(err(stmt.line, "'continue' outside a loop")),
                Flow::Return(_) => return Err(err(stmt.line, "'return' outside a function")),
            }
        }
        Ok(())
    }

    fn freeze_exports(&mut self, module_id: usize) {
        let env = &mut self.modules[module_id];
        env.exports = env.globals.iter()
            .filter(|(name, _)| !name.starts_with('_'))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        env.initialized = true;
    }

    fn bind_import_decl(&mut self, importer_id: usize, decl: &ImportDeclInfo) -> IResult<()> {
        let dep_id = decl.dep_id.ok_or_else(|| err(0, "internal error: unresolved import"))?;
        match &decl.kind {
            ImportKind::Import { binding } => {
                let value = self.namespace_value(dep_id);
                self.modules[importer_id].imports.insert(binding.clone(), value);
                Ok(())
            }
            ImportKind::From { items } => {
                let dep_display = self.modules[dep_id].display.clone();
                for (export_name, binding) in items {
                    let value = match self.modules[dep_id].exports.get(export_name) {
                        Some(v) => v.clone(),
                        None => {
                            if export_name.starts_with('_') {
                                return Err(err(0, format!("name '{}' in module '{}' is private", export_name, dep_display)));
                            }
                            return Err(err(0, format!("module '{}' has no exported name '{}'", dep_display, export_name)));
                        }
                    };
                    self.modules[importer_id].imports.insert(binding.clone(), value);
                }
                Ok(())
            }
        }
    }

    fn init_module(&mut self, loaded: &[LoadedModule], module_id: usize) -> IResult<()> {
        if self.modules[module_id].initialized { return Ok(()); }
        let lm = loaded.iter().find(|m| m.id == module_id)
            .ok_or_else(|| err(0, "internal error: module not loaded"))?
            .clone();
        let decls = lm.decls.clone();
        for decl in &decls {
            let dep_id = decl.dep_id.ok_or_else(|| err(0, "internal error: unresolved import"))?;
            self.init_module(loaded, dep_id)?;
            self.bind_import_decl(module_id, decl)?;
        }
        let prev = self.current_module;
        self.current_module = module_id;
        let result = self.exec_top_block(&lm.stmts);
        self.current_module = prev;
        result?;
        self.freeze_exports(module_id);
        Ok(())
    }

    fn load_module_graph(&mut self, loaded: &mut Vec<LoadedModule>, stack: &mut Vec<LoadFrame>, dotted: &str, root: &Path) -> IResult<usize> {
        let segments: Vec<&str> = dotted.split('.').collect();
        let is_native_name = segments.first() == Some(&"std") || self.native_modules.contains_key(dotted);
        if is_native_name {
            let identity = format!("native:{}", dotted);
            if let Some(pos) = stack.iter().position(|f| f.identity == identity) {
                let mut names: Vec<String> = stack[pos..].iter().map(|f| f.display.clone()).collect();
                names.push(stack[pos].display.clone());
                return Err(err(0, format!("circular import: {}", names.join(" -> "))));
            }
            if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
            let mapped = mapped_module_path(root, &segments);
            let Some(exports) = self.native_modules.get(dotted).cloned() else {
                return Err(err(0, format!("module '{}' not found (expected {})", dotted, mapped.display())));
            };
            let id = self.modules.len();
            self.modules.push(ModuleEnv {
                display: dotted.to_string(),
                identity: identity.clone(),
                canonical: None,
                globals: HashMap::new(),
                imports: HashMap::new(),
                exports: exports.into_iter().filter(|(name, _)| !name.starts_with('_')).collect(),
                initialized: true,
            });
            loaded.push(LoadedModule { id, stmts: Vec::new(), decls: Vec::new() });
            self.module_cache.insert(identity, id);
            return Ok(id);
        }
        let mapped = mapped_module_path(root, &segments);
        let canonical = match std::fs::canonicalize(&mapped) {
            Ok(p) => p,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound || !mapped.exists() {
                    return Err(err(0, format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err(0, format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let identity = canonical_identity(&canonical);
        if let Some(pos) = stack.iter().position(|f| f.identity == identity) {
            let mut names: Vec<String> = stack[pos..].iter().map(|f| f.display.clone()).collect();
            names.push(stack[pos].display.clone());
            return Err(err(0, format!("circular import: {}", names.join(" -> "))));
        }
        if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
        let source = match std::fs::read_to_string(&mapped) {
            Ok(s) => s,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Err(err(0, format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err(0, format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let stmts = (|| -> IResult<Vec<Stmt>> {
            let tokens = celeris_core::lexer::lex(&source)
                .map_err(|e| err(0, format!("{}:{}:{}: {}", mapped.display(), e.line, e.col, e.msg)))?;
            celeris_core::parser::parse(tokens)
                .map_err(|e| err(0, format!("{}:{}:{}: {}", mapped.display(), e.line, e.col, e.msg)))
        })()?;
        let id = self.modules.len();
        self.modules.push(ModuleEnv {
            display: dotted.to_string(),
            identity: identity.clone(),
            canonical: Some(canonical.clone()),
            globals: HashMap::new(),
            imports: HashMap::new(),
            exports: HashMap::new(),
            initialized: false,
        });
        let pos = loaded.len();
        loaded.push(LoadedModule { id, stmts, decls: Vec::new() });
        let decls = extract_import_decls(&loaded[pos].stmts);
        loaded[pos].decls = decls;
        stack.push(LoadFrame { id, identity: identity.clone(), display: dotted.to_string() });
        let dotted_list: Vec<String> = loaded[pos].decls.iter().map(|d| d.dotted.clone()).collect();
        for (i, dep_dotted) in dotted_list.iter().enumerate() {
            let dep_id = self.load_module_graph(loaded, stack, dep_dotted, root)?;
            loaded[pos].decls[i].dep_id = Some(dep_id);
        }
        stack.pop();
        self.module_cache.insert(identity, id);
        Ok(id)
    }

    fn load_repl_imports(&mut self, stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<()> {
        validate_import_decls(stmts, decls)?;
        let mut loaded: Vec<LoadedModule> = Vec::new();
        let result = self.load_repl_imports_inner(decls, &mut loaded);
        if result.is_err() {
            // Do not leave failed (never-initialized) modules in the session
            // cache: their statements live only in this call's `loaded` vec,
            // so a retry must reload them rather than find a cached id with
            // no program to initialize. Modules that did finish initializing
            // stay cached (initialized at most once, \u00a79.7).
            for lm in &loaded {
                if !self.modules[lm.id].initialized {
                    let stale: Vec<String> = self.module_cache.iter()
                        .filter(|(_, v)| **v == lm.id)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in stale {
                        self.module_cache.remove(&key);
                    }
                }
            }
        }
        result
    }

    fn load_repl_imports_inner(&mut self, decls: &[ImportDeclInfo], loaded: &mut Vec<LoadedModule>) -> IResult<()> {
        let root = self.project_root.clone();
        let mut stack: Vec<LoadFrame> = vec![LoadFrame { id: 0, identity: "repl:root".to_string(), display: "main".to_string() }];
        let mut resolved: Vec<ImportDeclInfo> = decls.to_vec();
        for decl in resolved.iter_mut() {
            let dep_id = self.load_module_graph(loaded, &mut stack, &decl.dotted.clone(), &root)?;
            decl.dep_id = Some(dep_id);
        }
        for lm in loaded.iter() {
            validate_import_decls(&lm.stmts, &lm.decls)?;
        }
        // The REPL root is one persistent module: an import binding that
        // already exists there (from an earlier input) cannot be rebound,
        // whether by the same or a different module (\u00a79.7).
        for binding in decls.iter().flat_map(|d| d.bindings()) {
            if self.modules[0].imports.contains_key(&binding) {
                return Err(err(0, format!("duplicate import binding '{}'", binding)));
            }
            if self.modules[0].globals.contains_key(&binding) {
                return Err(err(0, format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
        for decl in &resolved {
            let dep_id = decl.dep_id.ok_or_else(|| err(0, "internal error: unresolved import"))?;
            self.init_module(loaded, dep_id)?;
            self.bind_import_decl(0, decl)?;
        }
        Ok(())
    }

    pub fn run_entry_file(&mut self, path: &Path) -> IResult<()> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| err(0, format!("cannot read '{}': {}", path.display(), e)))?;
        let tokens = celeris_core::lexer::lex(&source)
            .map_err(|e| err(0, format!("{}:{}:{}: {}", path.display(), e.line, e.col, e.msg)))?;
        let stmts = celeris_core::parser::parse(tokens)
            .map_err(|e| err(0, format!("{}:{}:{}: {}", path.display(), e.line, e.col, e.msg)))?;
        self.run_parsed_entry(path, &stmts)
    }

    pub fn run_parsed_entry(&mut self, entry_path: &Path, stmts: &[Stmt]) -> IResult<()> {
        let entry_abs = absolutize_path(entry_path);
        let canonical = std::fs::canonicalize(&entry_abs).unwrap_or_else(|_| entry_abs.clone());
        let entry_dir = canonical.parent().map(|p| strip_verbatim_prefix(p)).unwrap_or_else(|| PathBuf::from("."));
        let stem = canonical.file_stem().and_then(|s| s.to_str()).unwrap_or("main").to_string();
        let decls = extract_import_decls(stmts);
        let root = if let Some(ov) = self.project_root_override.clone() {
            ov
        } else if decls.is_empty() {
            // Lazy (§9.2): no celeris.toml probes for single-file programs.
            entry_dir.clone()
        } else {
            find_project_root_from(&entry_dir)
        };
        self.project_root = root.clone();
        let identity = canonical_identity(&canonical);
        {
            let env = &mut self.modules[0];
            env.display = stem.clone();
            env.identity = identity.clone();
            env.canonical = Some(canonical.clone());
            env.globals.clear();
            env.imports.clear();
            env.exports.clear();
            env.initialized = false;
        }
        self.current_module = 0;
        self.module_cache.insert(identity.clone(), 0);
        let mut loaded: Vec<LoadedModule> = vec![LoadedModule { id: 0, stmts: stmts.to_vec(), decls: decls.clone() }];
        let mut stack: Vec<LoadFrame> = vec![LoadFrame { id: 0, identity: identity.clone(), display: stem.clone() }];
        let dotted_list: Vec<String> = decls.iter().map(|d| d.dotted.clone()).collect();
        for (i, dotted) in dotted_list.iter().enumerate() {
            let dep_id = self.load_module_graph(&mut loaded, &mut stack, dotted, &root)?;
            loaded[0].decls[i].dep_id = Some(dep_id);
        }
        for lm in loaded.iter() {
            validate_import_decls(&lm.stmts, &lm.decls)?;
        }
        self.init_module(&loaded, 0)
    }

    fn call_value(&mut self, func: &Value, args: Vec<Value>, line: usize) -> IResult<Value> {
        match func {
            Value::Function(f) => {
                if args.len() != f.params.len() {
                    let name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                    return Err(err(line, format!("function '{}' expects {} argument(s), got {}", name, f.params.len(), args.len())));
                }
                let f = f.clone();
                let local_names = collect_function_locals(&f.params, f.name.as_deref(), &f.body);
                let mut frame = Frame { locals: HashMap::new(), captured: f.captured.clone(), local_names, captured_uninitialized: f.captured_uninitialized.clone(), module_id: f.module_id };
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

fn canonical_identity(p: &Path) -> String {
    let text = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let text = p.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p.to_path_buf(),
    }
}

fn absolutize_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(p)
    }
}

fn find_project_root_from(start_dir: &Path) -> PathBuf {
    let mut dir = Some(start_dir);
    while let Some(d) = dir {
        if d.join("celeris.toml").is_file() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }
    start_dir.to_path_buf()
}

fn mapped_module_path(root: &Path, segments: &[&str]) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in &segments[..segments.len().saturating_sub(1)] {
        out.push(seg);
    }
    if let Some(last) = segments.last() {
        out.push(format!("{}.cel", last));
    }
    out
}

fn extract_import_decls(stmts: &[Stmt]) -> Vec<ImportDeclInfo> {
    let mut out = Vec::new();
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Import { module, alias } => {
                let dotted = module.join(".");
                let binding = alias.clone().unwrap_or_else(|| module.last().cloned().unwrap_or_default());
                out.push(ImportDeclInfo { dotted, kind: ImportKind::Import { binding }, dep_id: None });
            }
            StmtKind::FromImport { module, items } => {
                let dotted = module.join(".");
                let items = items.iter().map(|(name, alias)| (name.clone(), alias.clone().unwrap_or_else(|| name.clone()))).collect();
                out.push(ImportDeclInfo { dotted, kind: ImportKind::From { items }, dep_id: None });
            }
            _ => {}
        }
    }
    out
}

fn validate_import_decls(stmts: &[Stmt], decls: &[ImportDeclInfo]) -> IResult<()> {
    let mut seen: HashSet<String> = HashSet::new();
    for decl in decls {
        for binding in decl.bindings() {
            if !seen.insert(binding.clone()) {
                return Err(err(0, format!("duplicate import binding '{}'", binding)));
            }
        }
    }
    let mut own: HashSet<String> = HashSet::new();
    collect_stmts_locals(stmts, &mut own);
    for decl in decls {
        for binding in decl.bindings() {
            if own.contains(&binding) {
                return Err(err(0, format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
    }
    Ok(())
}

fn is_mutating_method(value: &Value, method: &str) -> bool {
    match value {
        Value::List(_) => matches!(method, "append" | "push" | "extend" | "pop" | "insert" | "remove" | "clear" | "sort"),
        Value::Map(_) => matches!(method, "pop" | "remove" | "set" | "clear"),
        _ => false,
    }
}

fn pattern_names_into(pattern: &Expr, out: &mut HashSet<String>) {
    match &pattern.kind {
        ExprKind::Var(name) => { out.insert(name.clone()); }
        ExprKind::List(items) => {
            for item in items { pattern_names_into(item, out); }
        }
        _ => {}
    }
}

fn collect_stmts_locals(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::Assign { target, op, .. } => match &target.kind {
                ExprKind::Var(name) => { out.insert(name.clone()); }
                ExprKind::List(_) if *op == AssignOp::Set => pattern_names_into(target, out),
                _ => {}
            },
            StmtKind::FnDef { name, .. } => { out.insert(name.clone()); }
            StmtKind::If { then_body, else_body, .. } => {
                collect_stmts_locals(then_body, out);
                collect_stmts_locals(else_body, out);
            }
            StmtKind::While { body, .. } => collect_stmts_locals(body, out),
            StmtKind::For { pattern, body, .. } => {
                pattern_names_into(pattern, out);
                collect_stmts_locals(body, out);
            }
            _ => {}
        }
    }
}

fn collect_function_locals(params: &[String], name: Option<&str>, body: &[Stmt]) -> HashSet<String> {
    let mut out = HashSet::new();
    for param in params { out.insert(param.clone()); }
    if let Some(name) = name { out.insert(name.to_string()); }
    collect_stmts_locals(body, &mut out);
    out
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
            Value::Module(mv) => Err(err(line, format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, name))),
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
            Value::Module(mv) => Err(err(line, format!("module '{}' is read-only: cannot assign '.{}'", mv.display, name))),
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

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg.contains("cannot compare NaN"), "{}", err.msg);
    }
}
