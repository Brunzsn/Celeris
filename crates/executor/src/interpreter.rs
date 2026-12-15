use celeris_core::ast::*;
use celeris_core::error::{err_kind, IResult, RuntimeError};
use celeris_core::ops::{apply_binary, apply_unary, arity, compare_values, index_slice, index_value, resolve_index, to_byte};
use celeris_core::host::{
    validate_exports, Callback, CallbackScope, HostContext, HostError, NativeExport, NativeResult,
    NativeFnVal, NativeModule, ProcessStdio, ScriptStdio,
};
use celeris_core::value::{map_get, map_insert, map_position, validate_map_key, CellVal, EnumTypeVal, EnumVal, EnumVariantVal, FunctionVal, ModuleVal, RecordTypeVal, RecordVal, Value};
use celeris_stdlib::{call_builtin_with_stdio, call_method_on_value, is_builtin};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

static NEXT_INTERPRETER_ID: AtomicU64 = AtomicU64::new(1);

fn next_interpreter_id() -> u64 {
    NEXT_INTERPRETER_ID.fetch_add(1, AtomicOrdering::SeqCst)
}

fn host_err(line: usize, e: &HostError) -> RuntimeError {
    err_kind(line, e.kind(), e.message())
}

enum Flow { Normal, Break, Continue, Return(Value) }

/// Convert a completed call-frame control-flow outcome into a call result
/// (SPEC 6.2/6.3): normal falls off as none, return yields its value, and a
/// break/continue that targets no loop in this frame is an error.
fn flow_value_result(flow: Flow, line: usize) -> IResult<Value> {
    match flow {
        Flow::Normal => Ok(Value::None),
        Flow::Return(v) => Ok(v),
        Flow::Break => Err(err_kind(line, "value", "'break' outside a loop")),
        Flow::Continue => Err(err_kind(line, "value", "'continue' outside a loop")),
    }
}

struct Frame {
    // Function-wide local slots (SPEC 6.4): every statically bound name is
    // present from frame entry; None is an uninitialized slot.
    locals: HashMap<String, Option<Value>>,
    // By-value snapshot taken at `fn` definition time (clone of the visible locals).
    captured: HashMap<String, Value>,
    // Captured names suppressed because an outer local was uninitialized at
    // definition time; reading one is the uninitialized-local error.
    captured_uninitialized: HashSet<String>,
    module_id: usize,
}

/// Arguments of a call after caller-side evaluation: positional values plus
/// keyword values kept in source order (SPEC §6.3).
struct EvaluatedArgs {
    positional: Vec<Value>,
    keywords: Vec<(String, Value)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Local,
    LocalUninitialized,
    Captured,
    CapturedUninitialized,
    Global,
    Imported,
    BuiltinOnly,
    Undefined,
}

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
            StmtKind::Assign { target, op, value } => {
                match &target.kind {
                    ExprKind::Var(name) => {
                        bound.insert(name.clone());
                    }
                    ExprKind::List(_) if *op == AssignOp::Set => collect_pattern_bindings(target, bound),
                    _ => {}
                }
                collect_match_bindings_in_expr(value, bound);
            }
            StmtKind::If { cond, then_body, else_body } => {
                collect_match_bindings_in_expr(cond, bound);
                collect_block_bindings(then_body, bound);
                collect_block_bindings(else_body, bound);
            }
            StmtKind::While { cond, body } => {
                collect_match_bindings_in_expr(cond, bound);
                collect_block_bindings(body, bound);
            }
            StmtKind::For { pattern, iter, body } => {
                collect_pattern_bindings(pattern, bound);
                collect_match_bindings_in_expr(iter, bound);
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
            StmtKind::EnumDecl { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::RecordDecl { name, .. } => {
                bound.insert(name.clone());
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => {}
            StmtKind::Expr(expr) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Return(Some(expr)) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Throw(expr) => collect_match_bindings_in_expr(expr, bound),
            StmtKind::Break | StmtKind::Continue | StmtKind::Return(None) => {}
        }
    }
}

/// Collect names bound by match patterns anywhere in an expression
/// (SPEC 6.6: pattern bindings are function-wide locals). Nested
/// function bodies are not descended into; they collect their own locals.
fn collect_match_bindings_in_expr(expr: &Expr, bound: &mut HashSet<String>) {
    match &expr.kind {
        ExprKind::Match { scrutinee, arms } => {
            collect_match_bindings_in_expr(scrutinee, bound);
            for arm in arms {
                collect_match_pattern_bindings(&arm.pattern, bound);
                if let Some(guard) = &arm.guard {
                    collect_match_bindings_in_expr(guard, bound);
                }
                match &arm.body {
                    MatchBody::Expr(e) => collect_match_bindings_in_expr(e, bound),
                    MatchBody::Block(stmts) => collect_block_bindings(stmts, bound),
                }
            }
        }
        ExprKind::List(items) => {
            for item in items { collect_match_bindings_in_expr(item, bound); }
        }
        ExprKind::Map(pairs) => {
            for (k, v) in pairs {
                collect_match_bindings_in_expr(k, bound);
                collect_match_bindings_in_expr(v, bound);
            }
        }
        ExprKind::Unary(_, operand) => collect_match_bindings_in_expr(operand, bound),
        ExprKind::Binary(_, left, right) => {
            collect_match_bindings_in_expr(left, bound);
            collect_match_bindings_in_expr(right, bound);
        }
        ExprKind::Call(callee, args) => {
            collect_match_bindings_in_expr(callee, bound);
            for arg in args { collect_match_bindings_in_expr(&arg.expr, bound); }
        }
        ExprKind::Index(object, index) => {
            collect_match_bindings_in_expr(object, bound);
            collect_match_bindings_in_expr(index, bound);
        }
        ExprKind::Slice { object, start, stop, step } => {
            collect_match_bindings_in_expr(object, bound);
            for part in [start, stop, step].into_iter().flatten() {
                collect_match_bindings_in_expr(part, bound);
            }
        }
        ExprKind::Get(object, _) => collect_match_bindings_in_expr(object, bound),
        ExprKind::IfExpr { cond, then_expr, else_expr } => {
            collect_match_bindings_in_expr(cond, bound);
            collect_match_bindings_in_expr(then_expr, bound);
            collect_match_bindings_in_expr(else_expr, bound);
        }
        ExprKind::Construct { fields, .. } => {
            for (_, value) in fields { collect_match_bindings_in_expr(value, bound); }
        }
        ExprKind::FormattedString(parts) => {
            for part in parts {
                if let FormattedPart::Expr(e) = part {
                    collect_match_bindings_in_expr(e, bound);
                }
            }
        }
        ExprKind::Paren(inner) => collect_match_bindings_in_expr(inner, bound),
        ExprKind::Var(_) | ExprKind::NoneLit | ExprKind::BoolLit(_) | ExprKind::NumberLit(_) | ExprKind::StrLit(_) | ExprKind::BytesLit(_) | ExprKind::Function { .. } => {}
    }
}

fn collect_match_pattern_bindings(pattern: &Pattern, bound: &mut HashSet<String>) {
    match pattern {
        Pattern::Binding(name) => { bound.insert(name.clone()); }
        Pattern::Variant { fields, .. } => {
            for (_, sub) in fields { collect_match_pattern_bindings(sub, bound); }
        }
        _ => {}
    }
}

/// Statically determine every local name of a function (SPEC §6.4): parameters,
/// the function's own name, and every name bound anywhere in the body by a
/// bare or compound assignment, destructuring assignment, for pattern,
/// catch binding (SPEC §6.2/§6.4), match pattern binding (SPEC §6.6), or nested function definition,
/// recursively through nested blocks, loops, and try/catch/finally bodies.
/// Names bound inside a nested function body belong to that nested function.
fn collect_function_locals(name: Option<&str>, params: &[Param], body: &[Stmt]) -> HashSet<String> {
    let mut locals = HashSet::new();
    if let Some(name) = name {
        locals.insert(name.to_string());
    }
    locals.extend(params.iter().map(|p| p.name.clone()));
    for p in params {
        if let Some(default) = &p.default {
            collect_match_bindings_in_expr(default, &mut locals);
        }
    }
    collect_block_bindings(body, &mut locals);
    locals
}

#[derive(Clone)]
enum Segment { Index(Value), Key(String) }

pub struct Interpreter {
    id: u64,
    modules: Vec<ModuleEnv>,
    frames: Vec<Frame>,
    script_args: Vec<String>,
    current_module: usize,
    project_root: PathBuf,
    project_root_override: Option<PathBuf>,
    module_cache: HashMap<String, usize>,
    native_modules: HashMap<String, NativeModule>,
    stdio: Box<dyn ScriptStdio>,
    callback_scope: Rc<CallbackScope>,
    next_callback_id: u64,
    // Control flow (`return`/`break`/`continue`) raised inside a match
    // block arm body, which sits in expression position: evaluation of
    // enclosing expressions short-circuits (see eval) and the pending
    // flow is picked up by the enclosing statement.
    pending_flow: Option<Flow>,
    // Live-cell registry for the scoped Cell-rooted cycle collector
    // (SPEC 10.5): Weak handles only, keyed by cell allocation address.
    // Empty (and never allocated beyond the map itself) for cell-free
    // scripts, which therefore pay zero collector cost.
    live_cells: HashMap<usize, Weak<CellVal>>,
    // Creations (new handles) since the last sweep; mere uses/dispatches
    // of already-known cells never increment this (SPEC 10.5 trigger).
    cell_creations_since_sweep: usize,
    // Set once any cell has ever been registered; gates deep scans of
    // native/host results so cell-free scripts allocate/scan nothing.
    cells_ever_existed: bool,
    // Last thread-local cell creation epoch observed by a deep boundary
    // scan; catches the first cell arriving nested inside a native/host
    // container without making cell-free calls scan repeatedly.
    cell_creation_epoch_seen: u64,
    cell_sweep_count: u64,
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
            id: next_interpreter_id(),
            modules: vec![root],
            frames: Vec::new(),
            script_args: Vec::new(),
            current_module: 0,
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_root_override: None,
            module_cache: HashMap::new(),
            native_modules: HashMap::new(),
            stdio: Box::new(ProcessStdio::new()),
            callback_scope: Rc::new(RefCell::new(HashMap::new())),
            next_callback_id: 1,
            pending_flow: None,
            live_cells: HashMap::new(),
            cell_creations_since_sweep: 0,
            cells_ever_existed: false,
            cell_creation_epoch_seen: 0,
            cell_sweep_count: 0,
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

    /// This interpreter's unique identity. Values materialized for this
    /// interpreter (native functions, callbacks) are bound to it.
    pub fn interpreter_id(&self) -> u64 { self.id }

    /// Replace the standard I/O handles used by 'print', 'input', and
    /// standard-library I/O (SPEC 10.6). The default is the process
    /// stdin/stdout.
    pub fn set_stdio(&mut self, stdio: Box<dyn ScriptStdio>) {
        self.stdio = stdio;
    }

    /// Register a native module descriptor (SPEC 10.2/10.6). Registration
    /// only records the descriptor: no namespace is allocated and no
    /// module code runs until first import. Rejected for the reserved
    /// `std` namespace, duplicate module names, and structurally invalid
    /// descriptors (bad names, duplicate exports, bad arities).
    pub fn register_native_module(&mut self, module: NativeModule) -> Result<(), String> {
        let name = module.name().to_string();
        if name == "std" || name.starts_with("std.") {
            return Err(format!("cannot register native module '{}': 'std' is reserved", name));
        }
        module.validate()?;
        if self.native_modules.contains_key(&name) {
            return Err(format!("cannot register native module '{}': already registered", name));
        }
        self.native_modules.insert(name, module);
        Ok(())
    }
    /// Track a cell handle in the live-cell registry (Weak only).
    /// Called when std.cell creates a cell, when a native/host call
    /// returns one, and when the interpreter dispatches a method on one
    /// (covering handles constructed by embedder Rust code).
    fn register_cell_value(&mut self, value: &Value) {
        if let Value::Cell(cell) = value {
            let ptr = Rc::as_ptr(cell) as usize;
            // Already-known live handles are free: no re-insert and no
            // trigger-counter increment on mere uses (method dispatch
            // calls this on every cell method call).
            if let Some(weak) = self.live_cells.get(&ptr) {
                if weak.upgrade().is_some() {
                    return;
                }
            }
            self.live_cells.insert(ptr, Rc::downgrade(cell));
            self.cells_ever_existed = true;
            self.cell_creations_since_sweep += 1;
        }
    }

    /// Deep variant used for values crossing the native boundary: track
    /// every cell in the returned graph (cycle-safe via a visited set).
    /// Only native/host boundaries take this path; ordinary script values
    /// and builtins never pay for the scan. Zero-cost gate (SPEC 13.3):
    /// a top-level cell registers in O(1) with no allocation, and
    /// container scans run only once some cell has ever existed
    /// (cells_ever_existed) - cell-free native/host results allocate
    /// no Vec/HashSet and are not traversed at all.
    fn register_cells_deep(&mut self, value: &Value) {
        match value {
            Value::Cell(_) => {
                self.register_cell_value(value);
                return;
            }
            Value::List(_) | Value::Map(_) | Value::Record(_) | Value::EnumValue(_) | Value::Function(_) => {
                // If no cell has ever been registered and no cell has been
                // constructed anywhere on this thread, a container cannot
                // contain one: keep cell-free native/host calls allocation-free.
                let epoch = celeris_core::value::cell_creation_epoch();
                if !self.cells_ever_existed && epoch == self.cell_creation_epoch_seen {
                    return;
                }
            }
            _ => return,
        }
        let epoch = celeris_core::value::cell_creation_epoch();
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<Value> = vec![value.clone()];
        while let Some(current) = stack.pop() {
            match &current {
                Value::Cell(cell) => {
                    self.register_cell_value(&current);
                    if seen.insert(Rc::as_ptr(cell) as usize) {
                        stack.push(cell.get());
                    }
                }
                Value::List(items) => {
                    if seen.insert(Rc::as_ptr(items) as usize) {
                        stack.extend(items.iter().cloned());
                    }
                }
                Value::Map(pairs) => {
                    if seen.insert(Rc::as_ptr(pairs) as usize) {
                        for (k, v) in pairs.iter() {
                            stack.push(k.clone());
                            stack.push(v.clone());
                        }
                    }
                }
                Value::Record(rec) => {
                    if seen.insert(Rc::as_ptr(rec) as usize) {
                        stack.extend(rec.fields.iter().cloned());
                    }
                }
                Value::EnumValue(ev) => {
                    if seen.insert(Rc::as_ptr(ev) as usize) {
                        stack.extend(ev.fields.iter().map(|(_, v)| v.clone()));
                    }
                }
                Value::Function(func) => {
                    if seen.insert(Rc::as_ptr(func) as usize) {
                        stack.extend(func.captured.values().cloned());
                    }
                }
                _ => {}
            }
        }
        self.cell_creation_epoch_seen = epoch;
    }

    /// Number of still-live registered cells (prunes dead Weak entries).
    pub fn live_cell_count(&mut self) -> usize {
        self.live_cells.retain(|_, weak| weak.upgrade().is_some());
        self.live_cells.len()
    }

    /// How many Cell-rooted collection sweeps have actually run.
    /// Cell-free scripts never run a sweep, so this stays 0 for them.
    pub fn cell_sweep_count(&self) -> u64 {
        self.cell_sweep_count
    }

    fn maybe_collect_cells(&mut self) {
        if self.live_cells.is_empty() || self.cell_creations_since_sweep < 16 {
            return;
        }
        self.collect_cell_cycles();
    }

    /// Run the scoped Cell-rooted cycle collector now (SPEC 10.5) and
    /// return how many unreachable cells were reclaimed.
    ///
    /// Trigger timing: automatically after statements once at least 16
    /// new cell creations accumulated since the last sweep (uses of
    /// already-known cells never count), forcibly at
    /// the end of run/module initialization, and on demand via this
    /// method. Sweeps never run when no cells exist.
    ///
    /// Algorithm (trial deletion over a temporary external-count map,
    /// no GC headers on ordinary values): discover every node reachable
    /// from live registered cells (Cell/List/Map/Record/Enum/Function;
    /// host values are opaque leaves). For each node compute external
    /// references as Rc::strong_count minus internal incoming edges
    /// minus the one holder reference this sweep keeps in its map.
    /// Nodes with external references are live roots; everything
    /// forward-reachable from them is live. The rest is unreachable
    /// garbage: clearing each garbage cell's interior breaks every
    /// cycle (every cycle passes through a cell), and dropping the
    /// sweep's holders then frees the whole unreachable graph.
    pub fn collect_cell_cycles(&mut self) -> usize {
        self.cell_creations_since_sweep = 0;
        if self.live_cells.is_empty() {
            return 0;
        }
        self.live_cells.retain(|_, weak| weak.upgrade().is_some());
        if self.live_cells.is_empty() {
            return 0;
        }
        self.cell_sweep_count += 1;
        let mut nodes: HashMap<usize, CycleNode> = HashMap::new();
        let mut work: Vec<usize> = Vec::new();
        {
            let seeds: Vec<(usize, CycleNode)> = self.live_cells.iter()
                .filter_map(|(ptr, weak)| weak.upgrade().map(|cell| (*ptr, CycleNode::Cell(cell))))
                .collect();
            for (ptr, node) in seeds {
                nodes.insert(ptr, node);
                work.push(ptr);
            }
        }
        while let Some(ptr) = work.pop() {
            let children: Vec<CycleNode> = {
                let Some(node) = nodes.get(&ptr) else { continue };
                let mut found = Vec::new();
                node.for_each_child(&mut |value| {
                    if let Some(child) = CycleNode::of(value) {
                        found.push(child);
                    }
                });
                found
            };
            for child in children {
                let child_ptr = child.ptr();
                if !nodes.contains_key(&child_ptr) {
                    nodes.insert(child_ptr, child);
                    work.push(child_ptr);
                }
            }
        }
        let mut incoming: HashMap<usize, usize> = HashMap::new();
        for node in nodes.values() {
            node.for_each_child(&mut |value| {
                if let Some(child_ptr) = CycleNode::ptr_of(value) {
                    if nodes.contains_key(&child_ptr) {
                        *incoming.entry(child_ptr).or_insert(0) += 1;
                    }
                }
            });
        }
        // External reference counts: strong count minus internal incoming
        // edges minus this sweep's single holder reference per node.
        let mut external_counts: HashMap<usize, usize> = HashMap::new();
        for (ptr, node) in &nodes {
            let internal = incoming.get(ptr).copied().unwrap_or(0);
            let external = node.strong_count().saturating_sub(internal + 1);
            external_counts.insert(*ptr, external);
        }
        let mut live: HashSet<usize> = HashSet::new();
        for (ptr, external) in &external_counts {
            if *external > 0 {
                live.insert(*ptr);
            }
        }
        let mut stack: Vec<usize> = live.iter().copied().collect();
        while let Some(ptr) = stack.pop() {
            let child_ptrs: Vec<usize> = {
                let Some(node) = nodes.get(&ptr) else { continue };
                let mut found = Vec::new();
                node.for_each_child(&mut |value| {
                    if let Some(child_ptr) = CycleNode::ptr_of(value) {
                        if nodes.contains_key(&child_ptr) {
                            found.push(child_ptr);
                        }
                    }
                });
                found
            };
            for child_ptr in child_ptrs {
                if live.insert(child_ptr) {
                    stack.push(child_ptr);
                }
            }
        }
        let mut reclaimed = 0;
        for (ptr, node) in &nodes {
            if !live.contains(ptr) {
                if let CycleNode::Cell(cell) = node {
                    cell.clear();
                    reclaimed += 1;
                }
            }
        }
        self.live_cells.retain(|ptr, _| nodes.contains_key(ptr) && live.contains(ptr));
        reclaimed
    }


    /// Register a bundled native module descriptor (SPEC 10.5/10.6). This is
    /// the internal counterpart of register_native_module for the
    /// reserved std.* namespace: embedder-registered modules are rejected
    /// there, bundled ones are accepted here. Registration only records
    /// the descriptor; the module materializes lazily, once, on first
    /// import (see load_module_graph).
    pub fn register_bundled_module(&mut self, module: NativeModule) -> Result<(), String> {
        let name = module.name().to_string();
        if !name.starts_with("std.") {
            return Err(format!("cannot register bundled module '{}': bundled modules live under 'std.'", name));
        }
        module.validate()?;
        if self.native_modules.contains_key(&name) {
            return Err(format!("cannot register native module '{}': already registered", name));
        }
        self.native_modules.insert(name, module);
        Ok(())
    }

    /// Enable every bundled standard-library module (std.math, std.json, std.cell)
    /// by registering their descriptors (SPEC 10.5/10.6). The CLI enables
    /// all bundled modules this way; an embedder may instead register a
    /// subset via register_bundled_module. An interpreter created with
    /// Interpreter::new() has no bundled modules enabled, so importing
    /// std.* is a module-not-found load error until this is called
    /// (capability scoping, SPEC 10.2/10.6).
    pub fn register_bundled_modules(&mut self) -> Result<(), String> {
        for module in celeris_stdlib::bundled_modules() {
            self.register_bundled_module(module)?;
        }
        Ok(())
    }

    fn make_callback(&mut self, callee: &Value) -> Callback {
        self.register_cells_deep(callee);
        let id = self.next_callback_id;
        self.next_callback_id += 1;
        self.callback_scope.borrow_mut().insert(id, callee.clone());
        Callback::scope_owned(Rc::downgrade(&self.callback_scope), self.id, id)
    }

    fn invoke_callback(&mut self, callback: &Callback, args: &[Value], line: usize) -> IResult<Value> {
        if callback.interpreter_id() != self.id {
            return Err(err_kind(line, "host", "callback belongs to a different interpreter"));
        }
        for arg in args {
            self.register_cells_deep(arg);
        }
        let callee = callback.resolve().map_err(|e| host_err(line, &e))?;
        self.call_value(&callee, args.to_vec(), line)
    }

    fn host_context(&mut self, line: usize) -> EngineHostContext<'_> {
        EngineHostContext { interp: self, line }
    }

    fn dispatch_host_method(&mut self, receiver: &Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
        };
        let mut ctx = self.host_context(line);
        let result = host.call_method(&mut ctx, method, args).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            // The iterator protocol wraps each stepped value in a
            // [true, value] pair list (core host bridge), so also
            // register the payload element directly (O(1) for a cell).
            if method == "next" {
                if let Value::List(items) = value {
                    if let Some(payload) = items.get(1) {
                        self.register_cells_deep(payload);
                    }
                }
            }
        }
        result
    }

    fn host_property(&mut self, receiver: &Value, name: &str, line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
        };
        let mut ctx = self.host_context(line);
        let result = host.property(&mut ctx, name).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
        }
        result
    }

    fn get_attribute_ctx(&mut self, base: &Value, name: &str, line: usize) -> IResult<Value> {
        match base {
            Value::Host(_) => self.host_property(base, name, line),
            _ => get_attribute(base, name, line),
        }
    }

    fn host_iterator_step(&mut self, receiver: &Value, line: usize) -> IResult<Option<Value>> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            _ => return Err(err_kind(line, "type", "cannot iterate over host")),
        };
        let result = host.step().map_err(|e| host_err(line, &e));
        if let Ok(Some(value)) = &result {
            self.register_cells_deep(value);
        }
        result
    }

    fn active_module_id(&self) -> usize {
        if let Some(frame) = self.frames.last() { frame.module_id } else { self.current_module }
    }

    fn module_export_value(&self, mv: &ModuleVal, name: &str, line: usize) -> IResult<Value> {
        if mv.interpreter_id != self.id {
            return Err(err_kind(line, "host", "module belongs to a different interpreter"));
        }
        if let Some(env) = self.modules.get(mv.id) {
            if env.identity != mv.identity {
                return Err(err_kind(line, "host", "module belongs to a different interpreter"));
            }
            if let Some(v) = env.exports.get(name) { return Ok(v.clone()); }
        } else if !mv.identity.is_empty() {
            return Err(err_kind(line, "host", "module belongs to a different interpreter"));
        }
        if name.starts_with('_') {
            Err(err_kind(line, "value", format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err_kind(line, "key", format!("module '{}' has no exported name '{}'", mv.display, name)))
        }
    }

    fn namespace_value(&self, module_id: usize) -> Value {
        let env = &self.modules[module_id];
        Value::Module(ModuleVal {
            id: module_id,
            display: env.display.clone(),
            identity: env.identity.clone(),
            interpreter_id: self.id,
        })
    }


    pub fn run(&mut self, stmts: &[Stmt]) -> IResult<()> {
        let result = match self.exec_block(stmts) {
            Ok(Flow::Normal) => Ok(()),
            Ok(Flow::Break) => Err(err_kind(0, "value", "'break' outside a loop")),
            Ok(Flow::Continue) => Err(err_kind(0, "value", "'continue' outside a loop")),
            Ok(Flow::Return(_)) => Err(err_kind(0, "value", "'return' outside a function")),
            Err(e) => Err(e),
        };
        self.collect_cell_cycles();
        result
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
                let value = self.eval(expr)?;
                if let Some(flow) = self.pending_flow.take() {
                    return Err(match flow {
                        Flow::Break => err_kind(stmt.line, "value", "'break' outside a loop"),
                        Flow::Continue => err_kind(stmt.line, "value", "'continue' outside a loop"),
                        Flow::Return(_) => err_kind(stmt.line, "value", "'return' outside a function"),
                        Flow::Normal => err_kind(stmt.line, "value", "internal error"),
                    });
                }
                last = Some(value);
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
        self.maybe_collect_cells();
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
        let module_id = self.active_module_id();
        if let Some(env) = self.modules.get(module_id) {
            if let Some(v) = env.globals.get(name) { return Ok(v.clone()); }
            if let Some(v) = env.imports.get(name) { return Ok(v.clone()); }
        }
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
        let module_id = self.active_module_id();
        if let Some(env) = self.modules.get(module_id) {
            if env.globals.contains_key(name) { return RootKind::Global; }
            if env.imports.contains_key(name) { return RootKind::Imported; }
        }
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

    // Bare assignment (SPEC 6.4/9.6): local slot in a function, own-module
    // global at top level. Top-level assignment to a read-only imported
    // binding is an error; inside a function it is a function-wide local.
    fn assign_var(&mut self, name: &str, value: Value, line: usize) -> IResult<()> {
        if let Some(frame) = self.frames.last_mut() {
            frame.locals.insert(name.to_string(), Some(value));
            return Ok(());
        }
        let module_id = self.current_module;
        if self.modules[module_id].imports.contains_key(name) {
            return Err(err_kind(line, "immutable", format!("cannot assign to imported binding '{}'", name)));
        }
        self.modules[module_id].globals.insert(name.to_string(), value);
        Ok(())
    }

    fn exec_block(&mut self, stmts: &[Stmt]) -> IResult<Flow> {
        for stmt in stmts {
            let flow = self.exec_stmt(stmt)?;
            if !matches!(flow, Flow::Normal) { return Ok(flow); }
            self.maybe_collect_cells();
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
        line: usize,
    ) -> IResult<Flow> {
        enum Pending {
            Flow(Flow),
            Error(RuntimeError),
        }
        let mut pending = match self.exec_block(try_body) {
            Ok(flow) => Pending::Flow(flow),
            Err(error) => match catch_body {
                Some(body) => {
                    // Binding the caught error can itself fail at module top
                    // level (e.g. the catch name is a read-only import in the
                    // REPL root); that failure becomes the pending error and
                    // the finally body below still runs.
                    let bind_error = match catch_binding {
                        Some(name) => self.assign_var(name, error.to_value(), line).err(),
                        None => None,
                    };
                    match bind_error {
                        Some(e) => Pending::Error(e),
                        None => match self.exec_block(body) {
                            Ok(flow) => Pending::Flow(flow),
                            Err(e) => Pending::Error(e),
                        },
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
                self.assign_var(name, Value::EnumType(Rc::new(decl)), stmt.line)?;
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
                // Iterator host values are consumed lazily, one native
                // step per iteration, with no snapshot or prefetch
                // (SPEC 6.1/10.3). iter_value is held for the whole loop
                // and dropped on every exit path, releasing the iterator
                // when it was the only handle.
                if matches!(&iter_value, Value::Host(h) if h.descriptor().is_iterator()) {
                    loop {
                        let Some(item) = self.host_iterator_step(&iter_value, stmt.line)? else { break };
                        self.bind_pattern(pattern, &item, stmt.line)?;
                        if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                        match self.exec_block(body)? {
                            Flow::Normal | Flow::Continue => {}
                            Flow::Break => break,
                            flow @ Flow::Return(_) => return Ok(flow),
                        }
                    }
                    return Ok(Flow::Normal);
                }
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
                self.assign_var(name, Value::RecordType(typ), stmt.line)?;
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
                    module_id: self.active_module_id(),
                    interpreter_id: self.id,
                };
                self.assign_var(name, Value::Function(Rc::new(func)), stmt.line)?;
                Ok(Flow::Normal)
            }
            StmtKind::Import { .. } | StmtKind::FromImport { .. } => Ok(Flow::Normal),
            StmtKind::Return(expr) => {
                let value = match expr { Some(e) => self.eval(e)?, None => Value::None };
                if let Some(flow) = self.pending_flow.take() { return Ok(flow); }
                Ok(Flow::Return(value))
            }
            StmtKind::Break => Ok(Flow::Break),
            StmtKind::Continue => Ok(Flow::Continue),
            StmtKind::Try { try_body, catch_binding, catch_body, finally_body } => {
                self.exec_try(try_body, catch_binding, catch_body, finally_body, stmt.line)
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
        // Resolve the root binding (SPEC §6.5 step 5): an initialized local
        // or a module global is a mutable place; a captured binding is
        // read-only; an uninitialized local is an error; a builtin-only or
        // undefined root is not a place at all.
        let module_id = self.active_module_id();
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
            RootKind::Captured => {
                // A captured namespace still reports the module read-only
                // error (via descend_mut/set_final) rather than captured.
                let is_module = matches!(self.frames.last().and_then(|f| f.captured.get(root)), Some(Value::Module(_)));
                if !is_module { return Err(captured_mutation_error(line, root)); }
                let frame = self.frames.last_mut().ok_or_else(|| err_kind(line, "undefined", format!("undefined variable '{}'", root)))?;
                match frame.captured.get_mut(root) {
                    Some(v) => v,
                    None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
                }
            }
            RootKind::Imported => {
                let module_id = self.active_module_id();
                let is_module = matches!(self.modules[module_id].imports.get(root), Some(Value::Module(_)));
                if !is_module {
                    return Err(err_kind(line, "immutable", format!("cannot mutate imported binding '{}' (read-only)", root)));
                }
                match self.modules[module_id].imports.get_mut(root) {
                    Some(v) => v,
                    None => return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
                }
            }
            RootKind::Global => match self.modules[module_id].globals.get_mut(root) {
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

    fn read_place(&mut self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = match seg {
                Segment::Index(v) => index_value(&cur, v, line)?,
                Segment::Key(k) => match &cur {
                    Value::Module(mv) => self.module_export_value(mv, k, line)?,
                    _ => self.get_attribute_ctx(&cur, k, line)?,
                },
            };
        }
        Ok(cur)
    }

    // Read a place receiver by value with normal expression Get/Index
    // semantics, reusing already-evaluated segments (no re-evaluation).
    fn read_place_by_value(&mut self, root: &str, segments: &[Segment], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(root, line)?;
        for seg in segments {
            cur = match seg {
                Segment::Index(v) => index_value(&cur, v, line)?,
                Segment::Key(k) => match &cur {
                    Value::Module(mv) => self.module_export_value(mv, k, line)?,
                    _ => self.get_attribute_ctx(&cur, k, line)?,
                },
            };
        }
        Ok(cur)
    }

    /// Bind a destructuring pattern (a name, or a list of names, possibly nested) to a value.
    fn bind_pattern(&mut self, pattern: &Expr, value: &Value, line: usize) -> IResult<()> {
        match &pattern.kind {
            ExprKind::Paren(inner) => self.bind_pattern(inner, value, line),
            ExprKind::Var(name) => { self.assign_var(name, value.clone(), line)?; Ok(()) }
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
        if self.pending_flow.is_some() { return Ok(()); }
        if let ExprKind::List(_) = &target.kind {
            return self.bind_pattern(target, &new_value, line);
        }
        if let ExprKind::Var(name) = &target.kind {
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
            return Err(err_kind(line, "value", "invalid assignment target"));
        };
        if self.pending_flow.is_some() { return Ok(()); }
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
            ExprKind::Paren(inner) => self.eval(inner),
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
                    validate_map_key(&key, k.line)?;
                    let value = self.eval(v)?;
                    if self.pending_flow.is_some() { return Ok(Value::None); }
                    map_insert(&mut built, key, value);
                }
                Value::map(built).map_err(|e| err_kind(expr.line, e.kind(), e.message()))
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
                    interpreter_id: self.id,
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
                match &base {
                    Value::Module(mv) => self.module_export_value(mv, name, expr.line),
                    Value::Host(_) => self.host_property(&base, name, expr.line),
                    _ => get_attribute(&base, name, expr.line),
                }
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
                // Non-method calls: callee first, then every argument
                // expression left-to-right in source order (SPEC §6.3).
                let func = self.eval(callee)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                let args = self.eval_call_args(arg_exprs)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                self.call_value_with_args(&func, args, expr.line)
            }
        }
    }


    /// Construction literals (SPEC 3.3): the head is evaluated first. A
    /// dotted head whose prefix (the path before the last segment)
    /// evaluates to an enum type value constructs that variant; a
    /// record-type prefix has no variants. Otherwise the whole head is
    /// evaluated as an ordinary expression: a record type value
    /// constructs a record, an enum type value names the missing
    /// variant, and anything else cannot construct a record.
    fn eval_construct(&mut self, head: &Expr, fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        if let Some(segs) = dotted_path_segments(head) {
            if segs.len() >= 2 {
                let variant = &segs[segs.len() - 1];
                let prefix = self.eval_head_path(&segs[..segs.len() - 1], line)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                match &prefix {
                    Value::EnumType(decl) => {
                        let decl = decl.clone();
                        return self.construct_enum_variant(&decl, variant, fields, line);
                    }
                    Value::RecordType(rt) => {
                        return Err(err_kind(line, "type", format!("record type {} has no variants", rt.name)));
                    }
                    _ => {}
                }
            }
        } else if let ExprKind::Get(prefix_obj, _) = &head.kind {
            let prefix_val = self.eval(prefix_obj)?;
            if self.pending_flow.is_some() { return Ok(Value::None); }
            if let Value::RecordType(rt) = prefix_val {
                return Err(err_kind(line, "type", format!("record type {} has no variants", rt.name)));
            }
        }
        match self.eval(head)? {
            Value::EnumType(decl) => {
                let first = decl.variants.first().map(|v| v.name.as_str()).unwrap_or("Variant");
                Err(err_kind(line, "type", format!("enum type {} requires a variant name (write {}.{} {{ ... }})", decl.name, decl.name, first)))
            }
            Value::RecordType(rt) => self.construct_record_value(rt, fields, line),
            other => Err(err_kind(line, "type", format!("cannot construct record from {} (type {})", other.repr(), other.type_name()))),
        }
    }

    fn construct_record_value(&mut self, record_type: Rc<RecordTypeVal>, fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        // Initializers evaluate left-to-right in source order.
        let mut evaluated: Vec<(String, Value)> = Vec::with_capacity(fields.len());
        for (field_name, field_expr) in fields {
            let value = self.eval(field_expr)?;
            if self.pending_flow.is_some() { return Ok(Value::None); }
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

    // Mutating methods of copy-on-write containers. Shared-handle values
    // (future cells/host values) are deliberately not listed: their methods
    // act on the shared interior through the cloned handle, even when the
    // binding is captured.
    // Mutating method names regardless of receiver type, used to reject
    // mutating calls on a builtin-only root (an unbound builtin is not a
    // mutable place, SPEC §6.5, so such a call reports the root undefined).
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

    fn eval_method_call(&mut self, receiver: &Expr, method: &str, arg_exprs: &[CallArg], line: usize) -> IResult<Value> {
        // Method calls: arguments are evaluated first (left-to-right,
        // including keyword values), then the receiver (SPEC §6.3, §7.1).
        let args = self.eval_call_args(arg_exprs)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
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
                Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", method)))
            }
        };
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
            self.register_cell_value(&owned);
            reject_keywords(&args)?;
            return call_method_on_value(&mut owned, method, &args.positional, line);
        }
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                if self.pending_flow.is_some() { return Ok(Value::None); }
                let kind = self.root_kind(&root);
                if kind == RootKind::BuiltinOnly && Self::is_mutating_method_name(method) {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
                }
                let mut receiver_value = self.read_place_by_value(&root, &segments, line)?;
                if self.pending_flow.is_some() { return Ok(Value::None); }
                // Cells act through their shared handle (SPEC 7.1): track the
                // handle so the collector sees it even if embedder code made it.
                self.register_cell_value(&receiver_value);
                if matches!(receiver_value, Value::Module(_)) && method != "copy" {
                    return self.call_module_export_value(&receiver_value, method, args, line);
                }
                reject_keywords(&args)?;
                if method != "copy" && matches!(receiver_value, Value::Host(_)) {
                    return self.dispatch_host_method(&receiver_value, method, &args.positional, line);
                }
                if !Self::is_mutating_method(&receiver_value, method) {
                    return call_method_on_value(&mut receiver_value, method, &args.positional, line);
                }
                if let Ok(root_value) = self.lookup(&root, line) {
                    if let Value::Module(mv) = &root_value {
                        if let Some(Segment::Key(k)) = segments.first() {
                            return Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k)));
                        }
                    }
                }
                return match kind {
                    RootKind::Captured => Err(captured_mutation_error(line, &root)),
                    RootKind::Imported => Err(err_kind(line, "immutable", format!("cannot mutate imported binding '{}' (read-only)", root))),
                    RootKind::Local | RootKind::Global => {
                        let target = self.place_mut(&root, &segments, line)?;
                        call_method_on_value(target, method, &args.positional, line)
                    }
                    RootKind::LocalUninitialized | RootKind::CapturedUninitialized => Err(uninitialized_error(line, &root)),
                    RootKind::BuiltinOnly | RootKind::Undefined => Err(err_kind(line, "undefined", format!("undefined variable '{}'", root))),
                };
            }
        }
        let mut owned = self.eval(receiver)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
        if matches!(owned, Value::Module(_)) && method != "copy" {
            return self.call_module_export_value(&owned, method, args, line);
        }
        self.register_cell_value(&owned);
        reject_keywords(&args)?;
        if method != "copy" && matches!(owned, Value::Host(_)) {
            return self.dispatch_host_method(&owned, method, &args.positional, line);
        }
        call_method_on_value(&mut owned, method, &args.positional, line)
    }

    fn call_module_export_value(&mut self, receiver: &Value, name: &str, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        let mv = match receiver {
            Value::Module(mv) => mv.clone(),
            _ => unreachable!("call_module_export_value on non-module"),
        };
        if let Some(env) = self.modules.get(mv.id) {
            if let Some(v) = env.exports.get(name) {
                let v = v.clone();
                return self.call_value_with_args(&v, args, line);
            }
        }
        if name.starts_with('_') {
            Err(err_kind(line, "value", format!("name '{}' in module '{}' is private", name, mv.display)))
        } else {
            Err(err_kind(line, "key", format!("module '{}' has no exported name '{}': module has no method '{}'", mv.display, name, name)))
        }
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
    fn eval_sort_call(&mut self, receiver: &Expr, args: EvaluatedArgs, line: usize) -> IResult<Value> {
        // The receiver is resolved first (the caller already evaluated
        // the argument expressions left-to-right, SPEC §6.3, and each
        // receiver path below evaluates it exactly once): a host
        // receiver dispatches through its type descriptor, whose static
        // lookup and declared arity govern (SPEC §10.6); the list-sort
        // keyword and [0, 1] arity gates apply only to non-host,
        // non-module receivers (keywords are still rejected before the
        // arity check on those paths, kind "arity").
        if let ExprKind::Var(_) | ExprKind::Index(_, _) | ExprKind::Get(_, _) = receiver.kind {
            if let Some((root, segments)) = self.place_parts(receiver)? {
                if self.pending_flow.is_some() { return Ok(Value::None); }
                let kind = self.root_kind(&root);
                if kind == RootKind::BuiltinOnly {
                    return Err(err_kind(line, "undefined", format!("undefined variable '{}'", root)));
                }
                let base = self.read_place_by_value(&root, &segments, line)?;
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
                }
                if matches!(base, Value::Module(_)) {
                    return self.call_module_export_value(&base, "sort", EvaluatedArgs { positional: args.positional, keywords: Vec::new() }, line);
                }
                if matches!(base, Value::Host(_)) {
                    return self.dispatch_host_method(&base, "sort", &args.positional, line);
                }
                arity("sort()", &args.positional, &[0, 1], line)?;
                let items: Vec<Value> = match &base {
                    Value::List(items) => (**items).clone(),
                    other => return Err(err_kind(line, "type", format!("sort() must be called on a list, got {}", other.type_name()))),
                };
                if let Ok(root_value) = self.lookup(&root, line) {
                    if let Value::Module(mv) = &root_value {
                        if let Some(Segment::Key(k)) = segments.first() {
                            return Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, k)));
                        }
                    }
                }
                if kind == RootKind::Imported {
                    return Err(err_kind(line, "immutable", format!("cannot mutate imported binding '{}' (read-only)", root)));
                }
                if kind == RootKind::Captured {
                    return Err(captured_mutation_error(line, &root));
                }
                let sorted = self.sorted_items(&items, &args.positional, line)?;
                let target = self.place_mut(&root, &segments, line)?;
                *target.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
                return Ok(Value::None);
            }

        }
        let base = self.eval(receiver)?;
        if self.pending_flow.is_some() { return Ok(Value::None); }
        if !args.keywords.is_empty() {
            return Err(err_kind(line, "arity", "sort() does not accept keyword arguments"));
        }
        if matches!(base, Value::Module(_)) {
            return self.call_module_export_value(&base, "sort", EvaluatedArgs { positional: args.positional, keywords: Vec::new() }, line);
        }
        if matches!(base, Value::Host(_)) {
            return self.dispatch_host_method(&base, "sort", &args.positional, line);
        }
        arity("sort()", &args.positional, &[0, 1], line)?;
        let items: Vec<Value> = match &base {
            Value::List(items) => (**items).clone(),
            other => return Err(err_kind(line, "type", format!("sort() must be called on a list, got {}", other.type_name()))),
        };
        let sorted = self.sorted_items(&items, &args.positional, line)?;
        let mut owned = base;
        *owned.make_list_mut().map_err(|e| err_kind(line, "type", e))? = sorted;
        Ok(Value::None)
    }

    /// Evaluate a dotted head path (`a.b.c`) with ordinary lookup rules:
    /// a variable lookup followed by attribute reads.
    fn eval_head_path(&mut self, head: &[String], line: usize) -> IResult<Value> {
        let mut cur = self.lookup(&head[0], line)?;
        for seg in &head[1..] {
            // Module namespace segments read frozen exports (like the
            // evaluator's Get arm); other values use attribute reads.
            cur = match &cur {
                Value::Module(mv) => self.module_export_value(mv, seg, line)?,
                _ => get_attribute(&cur, seg, line)?,
            };
        }
        Ok(cur)
    }

    fn construct_enum_variant(&mut self, decl: &Rc<EnumTypeVal>, variant_name: &str, fields: &[(String, Expr)], line: usize) -> IResult<Value> {
        let vdecl = match decl.variant(variant_name) {
            Some(v) => v.clone(),
            None => return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name, variant_name))),
        };
        // Field initializers evaluate left-to-right in source order,
        // then field-name validation (shared with record construction):
        // duplicate/unknown in source order, then missing in decl order.
        let mut provided: Vec<(String, Value)> = Vec::new();
        for (fname, fexpr) in fields {
            let value = self.eval(fexpr)?;
            if self.pending_flow.is_some() { return Ok(Value::None); }
            provided.push((fname.clone(), value));
        }
        let mut seen: Vec<String> = Vec::new();
        for (fname, _) in &provided {
            if seen.contains(fname) {
                return Err(err_kind(line, "value", format!("duplicate field '{}' in variant {}.{}", fname, decl.name, variant_name)));
            }
            if !vdecl.fields.contains(fname) {
                return Err(err_kind(line, "type", format!("variant {}.{} has no field '{}'", decl.name, variant_name, fname)));
            }
            seen.push(fname.clone());
        }
        for f in &vdecl.fields {
            if !provided.iter().any(|(n, _)| n == f) {
                return Err(err_kind(line, "value", format!("missing field '{}' for variant {}.{}", f, decl.name, variant_name)));
            }
        }
        // Stored in declaration order regardless of source order.
        let ordered: Vec<(String, Value)> = vdecl.fields.iter().map(|f| {
            let v = provided.iter().find(|(n, _)| n == f).expect("missing checked above");
            (f.clone(), v.1.clone())
        }).collect();
        Ok(Value::EnumValue(Rc::new(EnumVal { enum_type: decl.clone(), variant: variant_name.to_string(), fields: ordered })))
    }


    fn resolve_pattern(&mut self, pattern: &Pattern, line: usize) -> IResult<ResolvedPattern> {
        match pattern {
            Pattern::Wildcard => Ok(ResolvedPattern::Wildcard),
            Pattern::Binding(name) => Ok(ResolvedPattern::Binding(name.clone())),
            Pattern::NoneLit => Ok(ResolvedPattern::Literal(Value::None)),
            Pattern::BoolLit(b) => Ok(ResolvedPattern::Literal(Value::Bool(*b))),
            Pattern::NumberLit(n) => Ok(ResolvedPattern::Literal(Value::Number(*n))),
            Pattern::StrLit(s) => Ok(ResolvedPattern::Literal(Value::str(s.clone()))),
            Pattern::BytesLit(data) => Ok(ResolvedPattern::Literal(Value::bytes(data.clone()))),
            Pattern::Variant { head, variant, fields } => {
                let prefix = self.eval_head_path(head, line)?;
                let decl = match prefix {
                    Value::EnumType(d) => d,
                    other => return Err(err_kind(line, "type", format!("variant pattern requires an enum type value, got {} (type {})", other.repr(), other.type_name()))),
                };
                let vdecl = match decl.variant(variant) {
                    Some(v) => v.clone(),
                    None => return Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name, variant))),
                };
                for (fname, _) in fields {
                    if !vdecl.fields.contains(fname) {
                        return Err(err_kind(line, "type", format!("variant {}.{} has no field '{}'", decl.name, variant, fname)));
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
                self.assign_var(&name, value, line)?;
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
        Err(err_kind(line, "value", format!("no match for value {}", scrut.repr())))
    }
    fn exec_top_block(&mut self, stmts: &[Stmt], entry: bool) -> IResult<()> {
        for stmt in stmts {
            // Entry-module top-level flow errors carry line 0, matching
            // the plain-run rendering (SPEC 11.1 'Error: msg' form) that
            // file mode has always produced; dependency modules keep
            // their statement lines.
            let flow_line = if entry { 0 } else { stmt.line };
            match self.exec_stmt(stmt)? {
                Flow::Normal => self.maybe_collect_cells(),
                Flow::Break => return Err(err_kind(flow_line, "value", "'break' outside a loop")),
                Flow::Continue => return Err(err_kind(flow_line, "value", "'continue' outside a loop")),
                Flow::Return(_) => return Err(err_kind(flow_line, "value", "'return' outside a function")),
            }
        }
        self.collect_cell_cycles();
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
        let dep_id = decl.dep_id.ok_or_else(|| err_kind(0, "value", "internal error: unresolved import"))?;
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
                                return Err(err_kind(0, "value", format!("name '{}' in module '{}' is private", export_name, dep_display)));
                            }
                            return Err(err_kind(0, "key", format!("module '{}' has no exported name '{}'", dep_display, export_name)));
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
            .ok_or_else(|| err_kind(0, "value", "internal error: module not loaded"))?
            .clone();
        let decls = lm.decls.clone();
        for decl in &decls {
            let dep_id = decl.dep_id.ok_or_else(|| err_kind(0, "value", "internal error: unresolved import"))?;
            self.init_module(loaded, dep_id)?;
            self.bind_import_decl(module_id, decl)?;
        }
        let prev = self.current_module;
        self.current_module = module_id;
        let result = self.exec_top_block(&lm.stmts, module_id == 0);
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
                return Err(err_kind(0, "value", format!("circular import: {}", names.join(" -> "))));
            }
            if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
            let mapped = mapped_module_path(root, &segments);
            let Some(module) = self.native_modules.get(dotted).cloned() else {
                return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
            };
            // Lazy materialization (SPEC 10.6): registration recorded
            // only the descriptor; the init hook (if any) runs now, once
            // per interpreter, and its failure aborts loading before the
            // importing module's body runs.
            let declared: Vec<NativeExport> = match module.init_hook() {
                Some(hook) => {
                    let mut ctx = self.host_context(0);
                    let produced = hook(&mut ctx).map_err(|e| host_err(0, &e))?;
                    validate_exports(dotted, &produced).map_err(|m| err_kind(0, "host", m))?;
                    produced
                }
                None => module.exports().to_vec(),
            };
            let mut exports: HashMap<String, Value> = HashMap::new();
            for export in declared {
                match export {
                    NativeExport::Function { name, arity, func } => {
                        let value = Value::NativeFunction(Rc::new(NativeFnVal {
                            module: dotted.to_string(),
                            name: name.clone(),
                            arity,
                            func,
                            interpreter_id: self.id,
                        }));
                        exports.insert(name, value);
                    }
                    NativeExport::Constant { name, value } => {
                        exports.insert(name, value);
                    }
                }
            }
            let export_values: Vec<Value> = exports.values().cloned().collect();
            for value in &export_values {
                self.register_cells_deep(value);
            }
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
                    return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err_kind(0, "io", format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let identity = canonical_identity(&canonical);
        if let Some(pos) = stack.iter().position(|f| f.identity == identity) {
            let mut names: Vec<String> = stack[pos..].iter().map(|f| f.display.clone()).collect();
            names.push(stack[pos].display.clone());
            return Err(err_kind(0, "value", format!("circular import: {}", names.join(" -> "))));
        }
        if let Some(id) = self.module_cache.get(&identity) { return Ok(*id); }
        let source = match std::fs::read_to_string(&mapped) {
            Ok(s) => s,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Err(err_kind(0, "io", format!("module '{}' not found (expected {})", dotted, mapped.display())));
                }
                return Err(err_kind(0, "io", format!("cannot read module '{}' ({}): {}", dotted, mapped.display(), e)));
            }
        };
        let stmts = (|| -> IResult<Vec<Stmt>> {
            let tokens = celeris_core::lexer::lex(&source)
                .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", mapped.display(), e.line, e.col, e.msg)))?;
            celeris_core::parser::parse(tokens)
                .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", mapped.display(), e.line, e.col, e.msg)))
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
                return Err(err_kind(0, "value", format!("duplicate import binding '{}'", binding)));
            }
            if self.modules[0].globals.contains_key(&binding) {
                return Err(err_kind(0, "value", format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
        for decl in &resolved {
            let dep_id = decl.dep_id.ok_or_else(|| err_kind(0, "value", "internal error: unresolved import"))?;
            self.init_module(loaded, dep_id)?;
            self.bind_import_decl(0, decl)?;
        }
        Ok(())
    }

    pub fn run_entry_file(&mut self, path: &Path) -> IResult<()> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| err_kind(0, "io", format!("cannot read '{}': {}", path.display(), e)))?;
        let tokens = celeris_core::lexer::lex(&source)
            .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", path.display(), e.line, e.col, e.msg)))?;
        let stmts = celeris_core::parser::parse(tokens)
            .map_err(|e| err_kind(0, "parse", format!("{}:{}:{}: {}", path.display(), e.line, e.col, e.msg)))?;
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
        let identity = canonical_identity(&canonical);
        self.run_entry_inner(stmts, stem, identity, Some(canonical), root)
    }

    /// Run already-parsed source text as the entry module in the current
    /// project-root environment (SPEC 10.6 embedding entry point). The
    /// project root is the override set on this interpreter, or the
    /// interpreter's current project root; 'display_name' names the
    /// source in diagnostics and module identity.
    pub fn run_parsed_source(&mut self, stmts: &[Stmt], display_name: &str) -> IResult<()> {
        let root = self.project_root_override.clone().unwrap_or_else(|| self.project_root.clone());
        let identity = format!("source:{}", display_name);
        self.run_entry_inner(stmts, display_name.to_string(), identity, None, root)
    }

    fn run_entry_inner(&mut self, stmts: &[Stmt], stem: String, identity: String, canonical: Option<PathBuf>, root: PathBuf) -> IResult<()> {
        let decls = extract_import_decls(stmts);
        self.pending_flow = None;
        self.project_root = root.clone();
        {
            let env = &mut self.modules[0];
            env.display = stem.clone();
            env.identity = identity.clone();
            env.canonical = canonical;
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
        let result = self.init_module(&loaded, 0);
        self.collect_cell_cycles();
        result
    }

    /// Load a module by dotted name in this interpreter's project-root
    /// environment (SPEC 10.6/9.2): resolve through the native registry
    /// first, then the project-root file mapping, initialize it (and its
    /// dependencies) once, and return its namespace value.
    pub fn load_module_by_name(&mut self, dotted: &str) -> IResult<Value> {
        if dotted.is_empty() || dotted.split('.').any(|seg| seg.is_empty() || !seg.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            return Err(err_kind(0, "value", format!("invalid module name '{}'", dotted)));
        }
        let root = self.project_root.clone();
        let mut loaded: Vec<LoadedModule> = Vec::new();
        let mut stack: Vec<LoadFrame> = Vec::new();
        let result = (|| -> IResult<usize> {
            let id = self.load_module_graph(&mut loaded, &mut stack, dotted, &root)?;
            if self.modules[id].initialized {
                return Ok(id);
            }
            for lm in loaded.iter() {
                validate_import_decls(&lm.stmts, &lm.decls)?;
            }
            self.init_module(&loaded, id)?;
            Ok(id)
        })();
        match result {
            Ok(id) => Ok(self.namespace_value(id)),
            Err(e) => {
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
                Err(e)
            }
        }
    }

    /// The entry/root module's binding for 'name' (its own globals first,
    /// then its imported bindings), if any. Used by embedders to retrieve
    /// function values defined by a run entry point.
    pub fn get_global(&self, name: &str) -> Option<Value> {
        let env = self.modules.get(0)?;
        env.globals.get(name).or_else(|| env.imports.get(name)).cloned()
    }

    /// Read exported binding 'name' from a module namespace value owned
    /// by this interpreter. A namespace belonging to another interpreter
    /// is a catchable 'host' error (SPEC 10.6 identity rule).
    pub fn module_export(&self, module: &Value, name: &str) -> IResult<Value> {
        match module {
            Value::Module(mv) => self.module_export_value(mv, name, 0),
            other => Err(err_kind(0, "type", format!("{} is not a module", other.repr()))),
        }
    }

    /// Call a function value from Rust with positional arguments only
    /// (SPEC 10.6 'call_function'): omitted optional user-function
    /// parameters take their defaults, and script errors cross the
    /// boundary as 'HostError' with their original kind and message.
    /// A function defined by a different interpreter (including one that
    /// has been dropped) is a catchable 'host' error.
    pub fn call_function(&mut self, func: &Value, args: &[Value]) -> NativeResult {
        // Values handed in from Rust are a native boundary too: register any
        // nested cells so Cell-rooted cycles they participate in are tracked
        // (SPEC 10.5/10.6).
        self.register_cells_deep(func);
        for arg in args {
            self.register_cells_deep(arg);
        }
        let result = self.call_value(func, args.to_vec(), 0).map_err(HostError::from);
        if let Ok(value) = &result {
            self.register_cells_deep(value);
        }
        result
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
                if f.interpreter_id != 0 && f.interpreter_id != self.id {
                    return Err(err_kind(line, "host", "cannot call function from a different interpreter"));
                }
                let display_name = f.name.clone().unwrap_or_else(|| "<function>".to_string());
                // Function entry creates every static local slot uninitialized
                // (SPEC §6.4); the function's own name and parameters are then
                // initialized. Binding the own name here lets nested functions
                // recurse without a self-reference inside the function value.
                // Defaults are evaluated in this frame below, so later
                // parameters and body locals read as uninitialized (SPEC §6.3).
                let mut locals: HashMap<String, Option<Value>> = collect_function_locals(f.name.as_deref(), &f.params, &f.body).into_iter().map(|name| (name, None)).collect();
                if let Some(name) = &f.name {
                    locals.insert(name.clone(), Some(Value::Function(f.clone())));
                }
                // Argument binding (SPEC §6.3): steps 1-3 complete before any
                // default expression is evaluated or the body runs. Caller-side
                // argument expressions were already evaluated by the caller.
                let mut bound: HashSet<String> = HashSet::new();
                // Step 1: positional arguments bind leading parameters.
                if args.positional.len() > f.params.len() {
                    return Err(err_kind(line, "arity", format!("function '{}' expects at most {} argument(s), got {}", display_name, f.params.len(), args.positional.len())));
                }
                for (param, arg) in f.params.iter().zip(args.positional) {
                    locals.insert(param.name.clone(), Some(arg));
                    bound.insert(param.name.clone());
                }
                // Step 2: keyword arguments, in source order.
                for (keyword, value) in args.keywords {
                    if !f.params.iter().any(|p| p.name == keyword) {
                        return Err(err_kind(line, "arity", format!("function '{}' got an unexpected keyword argument '{}'", display_name, keyword)));
                    }
                    if bound.contains(&keyword) {
                        return Err(err_kind(line, "arity", format!("function '{}' got multiple values for argument '{}'", display_name, keyword)));
                    }
                    locals.insert(keyword.clone(), Some(value));
                    bound.insert(keyword);
                }
                // Step 3: any required parameter still unbound is an error,
                // names in declaration order.
                let missing: Vec<String> = f.params.iter()
                    .filter(|p| p.default.is_none() && !bound.contains(&p.name))
                    .map(|p| format!("'{}'", p.name))
                    .collect();
                if !missing.is_empty() {
                    return Err(err_kind(line, "arity", format!("function '{}' missing required argument(s): {}", display_name, missing.join(", "))));
                }
                let frame = Frame { locals, captured: f.captured.clone(), captured_uninitialized: f.captured_uninitialized.clone(), module_id: f.module_id };
                self.frames.push(frame);
                let mut defaults_result: IResult<()> = Ok(());
                for param in &f.params {
                    if bound.contains(&param.name) { continue; }
                    if let Some(default) = &param.default {
                        match self.eval(default) {
                            Ok(value) => {
                                // A block arm inside a default expression can raise
                                // return/break/continue via pending_flow. It belongs
                                // to this call frame, never to the caller's loop or
                                // function (SPEC 6.3/6.6).
                                if let Some(flow) = self.pending_flow.take() {
                                    self.frames.pop();
                                    return flow_value_result(flow, line);
                                }
                                if let Some(frame) = self.frames.last_mut() {
                                    frame.locals.insert(param.name.clone(), Some(value));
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
                let result = self.exec_block(&f.body);
                self.frames.pop();
                flow_value_result(result?, line)
            }
            Value::NativeFunction(nf) => {
                let nf = nf.clone();
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("native function {}() does not accept keyword arguments", nf.qualified_name())));
                }
                if nf.interpreter_id != 0 && nf.interpreter_id != self.id {
                    return Err(err_kind(line, "host", format!("cannot call native function {} from a different interpreter", nf.qualified_name())));
                }
                nf.arity.check(&nf.name, args.positional.len()).map_err(|e| host_err(line, &e))?;
                let mut ctx = self.host_context(line);
                let result = (nf.func)(&mut ctx, &args.positional).map_err(|e| host_err(line, &e));
                if let Ok(value) = &result {
                    self.register_cells_deep(value);
                }
                result
            }
            Value::Builtin(name) => {
                // Builtins are positional-only; keywords are rejected before
                // the arity check (SPEC §6.3, §8; kind "arity", §11.4).
                if !args.keywords.is_empty() {
                    return Err(err_kind(line, "arity", format!("{}() does not accept keyword arguments", name)));
                }
                call_builtin_with_stdio(&name.clone(), &args.positional, line, &self.script_args, &mut *self.stdio)
            }
            other => Err(err_kind(line, "type", format!("cannot call value of type {} ({})", other.type_name(), short(other)))),
        }
    }
}

struct EngineHostContext<'a> {
    interp: &'a mut Interpreter,
    line: usize,
}

impl HostContext for EngineHostContext<'_> {
    fn call(&mut self, callee: &Value, args: &[Value]) -> NativeResult {
        self.interp.register_cells_deep(callee);
        for arg in args {
            self.interp.register_cells_deep(arg);
        }
        let result = self.interp.call_value(callee, args.to_vec(), self.line).map_err(|e| HostError::from(e));
        if let Ok(value) = &result {
            self.interp.register_cells_deep(value);
        }
        result
    }
    fn callback(&mut self, callee: &Value) -> Callback {
        self.interp.make_callback(callee)
    }
    fn invoke(&mut self, callback: &Callback, args: &[Value]) -> NativeResult {
        let result = self.interp.invoke_callback(callback, args, self.line).map_err(|e| HostError::from(e));
        if let Ok(value) = &result {
            self.interp.register_cells_deep(value);
        }
        result
    }
    fn register_cell(&mut self, cell: &Value) {
        self.interp.register_cell_value(cell);
    }
    fn interpreter_id(&self) -> u64 {
        self.interp.id
    }
    fn write_stdout(&mut self, text: &str) -> Result<(), HostError> {
        self.interp.stdio.write(text).map_err(|e| HostError::io(e.to_string()))
    }
    fn flush_stdout(&mut self) -> Result<(), HostError> {
        self.interp.stdio.flush().map_err(|e| HostError::io(e.to_string()))
    }
    fn read_line(&mut self, buf: &mut String) -> Result<usize, HostError> {
        self.interp.stdio.read_line(buf).map_err(|e| HostError::io(e.to_string()))
    }
}

enum ResolvedPattern {
    Wildcard,
    Binding(String),
    Literal(Value),
    Variant { enum_type: Rc<EnumTypeVal>, variant: String, fields: Vec<(String, ResolvedPattern)> },
}

/// One node of the Cell-reachable candidate graph traversed by the
/// scoped collector (SPEC 10.5). Host values are deliberately absent:
/// they are opaque leaves the collector never traces through.
enum CycleNode {
    Cell(Rc<CellVal>),
    List(Rc<Vec<Value>>),
    Map(Rc<Vec<(Value, Value)>>),
    Record(Rc<RecordVal>),
    Enum(Rc<EnumVal>),
    Function(Rc<FunctionVal>),
}

impl CycleNode {
    fn of(value: &Value) -> Option<CycleNode> {
        match value {
            Value::Cell(rc) => Some(CycleNode::Cell(rc.clone())),
            Value::List(rc) => Some(CycleNode::List(rc.clone())),
            Value::Map(rc) => Some(CycleNode::Map(rc.clone())),
            Value::Record(rc) => Some(CycleNode::Record(rc.clone())),
            Value::EnumValue(rc) => Some(CycleNode::Enum(rc.clone())),
            Value::Function(rc) => Some(CycleNode::Function(rc.clone())),
            _ => None,
        }
    }
    fn ptr_of(value: &Value) -> Option<usize> {
        match value {
            Value::Cell(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::List(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Map(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Record(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::EnumValue(rc) => Some(Rc::as_ptr(rc) as usize),
            Value::Function(rc) => Some(Rc::as_ptr(rc) as usize),
            _ => None,
        }
    }
    fn ptr(&self) -> usize {
        match self {
            CycleNode::Cell(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::List(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Map(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Record(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Enum(rc) => Rc::as_ptr(rc) as usize,
            CycleNode::Function(rc) => Rc::as_ptr(rc) as usize,
        }
    }
    fn strong_count(&self) -> usize {
        match self {
            CycleNode::Cell(rc) => Rc::strong_count(rc),
            CycleNode::List(rc) => Rc::strong_count(rc),
            CycleNode::Map(rc) => Rc::strong_count(rc),
            CycleNode::Record(rc) => Rc::strong_count(rc),
            CycleNode::Enum(rc) => Rc::strong_count(rc),
            CycleNode::Function(rc) => Rc::strong_count(rc),
        }
    }
    fn for_each_child(&self, f: &mut dyn FnMut(&Value)) {
        match self {
            CycleNode::Cell(cell) => cell.with_interior(|interior| {
                if let Some(value) = interior {
                    f(value);
                }
            }),
            CycleNode::List(items) => {
                for item in items.iter() { f(item); }
            }
            CycleNode::Map(pairs) => {
                for (key, value) in pairs.iter() { f(key); f(value); }
            }
            CycleNode::Record(rec) => {
                for field in rec.fields.iter() { f(field); }
            }
            CycleNode::Enum(ev) => {
                for (_, field) in ev.fields.iter() { f(field); }
            }
            CycleNode::Function(func) => {
                for value in func.captured.values() { f(value); }
            }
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
                return Err(err_kind(0, "value", format!("duplicate import binding '{}'", binding)));
            }
        }
    }
    let mut own: HashSet<String> = HashSet::new();
    collect_block_bindings(stmts, &mut own);
    for decl in decls {
        for binding in decl.bindings() {
            if own.contains(&binding) {
                return Err(err_kind(0, "value", format!("cannot bind import name '{}': already defined in this module", binding)));
            }
        }
    }
    Ok(())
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
    err_kind(line, "immutable", format!("cannot access '.{}' on enum {} (match the value to extract its fields)", field, enum_name))
}

/// Attribute read (`obj.name`, spec 5.5): map key, error `.message`/`.kind`,
/// a nullary variant on an enum type value, or an error.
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
        Value::EnumType(decl) => match decl.variant(name) {
            Some(v) if v.fields.is_empty() => Ok(Value::EnumValue(Rc::new(EnumVal {
                enum_type: decl.clone(),
                variant: name.to_string(),
                fields: Vec::new(),
            }))),
            Some(_) => Err(err_kind(line, "type", format!("variant {}.{} has fields; construct it with {}.{} {{ ... }}", decl.name, name, decl.name, name))),
            None => Err(err_kind(line, "type", format!("enum {} has no variant '{}'", decl.name, name))),
        },
        Value::EnumValue(ev) => Err(enum_cannot_access(name, &ev.enum_type.name, line)),
        other => Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
    }
}

/// If `expr` is a pure dotted name path (`a.b.c`, parens transparent),
/// return its segments in order; otherwise None.
fn dotted_path_segments(expr: &Expr) -> Option<Vec<String>> {
    fn collect(expr: &Expr, out: &mut Vec<String>) -> bool {
        match &expr.kind {
            ExprKind::Paren(inner) => collect(inner, out),
            ExprKind::Var(name) => { out.push(name.clone()); true }
            ExprKind::Get(object, name) => collect(object, out) && { out.push(name.clone()); true },
            _ => false,
        }
    }
    let mut segs = Vec::new();
    if collect(expr, &mut segs) && !segs.is_empty() { Some(segs) } else { None }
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
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot mutate '.{}'", mv.display, name))),
            Value::Map(_) => {
                let pairs = cur.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                let key = Value::str(name.clone());
                let pos = map_position(pairs, &key).ok_or_else(|| err_kind(line, "key", format!("key not found: {:?}", name)))?;
                Ok(&mut pairs[pos].1)
            }
            Value::EnumValue(ev) => Err(enum_cannot_access(name, &ev.enum_type.name, line)),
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
            Value::Module(mv) => Err(err_kind(line, "immutable", format!("module '{}' is read-only: cannot assign '.{}'", mv.display, name))),
            Value::Map(_) => {
                let pairs = parent.make_map_mut().map_err(|e| err_kind(line, "type", e))?;
                map_insert(pairs, Value::str(name.clone()), value);
                Ok(())
            }
            Value::EnumValue(ev) => Err(err_kind(line, "immutable", format!("cannot assign '.{}' on {} (enum values are immutable; construct a new value)", name, ev.enum_type.name))),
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
    use celeris_core::value::Number;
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
    fn record_declaration_and_literal_across_lines() {
        assert_eq!(
            repr_of("record Point {\n    x,\n    y\n}\np = Point {\n    x: 1,\n    y: 2\n}\np"),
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
    fn records_with_exact_numbers_and_paren_dispatch() {
        // Exact integer fields keep full i64 precision (SPEC 4.1/4.4).
        assert_eq!(repr_of("record Point { x }\nPoint { x: 9007199254740993 }"), "Point { x: 9007199254740993 }");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 9007199254740993 }\np.x + 1"), "9007199254740994");
        assert_eq!(repr_of("record Point { x }\nPoint { x: 9007199254740993 } == Point { x: 9007199254740992.0 }"), "false");
        // Whole-number floats equal the corresponding integers, including
        // as record fields and as record map keys.
        assert_eq!(repr_of("record Point { x }\nPoint { x: 1 } == Point { x: 1.0 }"), "true");
        assert_eq!(repr_of("record Point { x }\nm = {Point { x: 1 }: \"intkey\"}\nm[Point { x: 1.0 }]"), "\"intkey\"");
        // Bitwise operators work on exact integer fields.
        assert_eq!(repr_of("record Point { x }\nPoint { x: 12 }.x & 10"), "8");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n~p.x"), "-13");
        // Checked exact overflow inside a record place assignment.
        assert_eq!(
            repr_of("record Point { x }\ntry { q = Point { x: 9223372036854775807 }\n q.x += 1 } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"value\", \"integer overflow\"]"
        );
        // Parenthesized record reads and copies dispatch normally.
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n(p).x"), "12");
        assert_eq!(repr_of("record Point { x }\np = Point { x: 12 }\n(p.copy()).x"), "12");
        assert_eq!(repr_of("record Point { x }\n(Point { x: 5 }).x"), "5");
        // Mutating a captured record field list through a closure is
        // rejected as a captured binding (kind immutable, SPEC 6.4/7.1),
        // while read-only methods on captured records still work.
        assert_eq!(
            repr_of("record Box { items }\nfunction make(b) { return () => b.items.append(1) }\ntry { make(Box { items: [] })() } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"immutable\", \"cannot mutate captured binding 'b' (captured by value; use a cell)\"]"
        );
        assert_eq!(
            repr_of("record Box { items }\nfunction make(b) { return () => b.items.length() }\nmake(Box { items: [1, 2] })()"),
            "2"
        );
    }

    #[test]
    fn records_with_defaults_and_kwargs() {
        // A record-typed default is constructed fresh at call time on every
        // call (never cached/shared): mutating one call's default record
        // does not leak into the next call.
        let fresh = "record Point { x }\nfunction f(p = Point { x: 1 }) { p.x += 1\n return p }\na = f()\nb = f()\na.x = 99\nresult = [a, b]\nresult";
        assert_eq!(repr_of(fresh), "[Point { x: 99 }, Point { x: 2 }]");
        // The default is not evaluated at definition time, and is evaluated
        // once per call that omits the argument.
        let base = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\nfunction g(p = Point { x: track(7) }) { return p.x }\n";
        assert_eq!(repr_of(&format!("{base}log")), "[]");
        assert_eq!(repr_of(&format!("{base}g()\ng()\nlog")), "[7, 7]");
        // A default may read an earlier parameter holding a record.
        assert_eq!(
            repr_of("record Point { x, y }\nfunction h(p, q = Point { x: p.x + 1, y: 0 }) { return q }\nh(Point { x: 4, y: 9 })"),
            "Point { x: 5, y: 0 }"
        );
        // Records pass positionally and by keyword, in any keyword order.
        let kw = "record Point { x, y }\nfunction make(p, q = Point { x: 0, y: 0 }) { return q }\n";
        assert_eq!(repr_of(&format!("{kw}make(Point {{ x: 1, y: 2 }})")), "Point { x: 0, y: 0 }");
        assert_eq!(repr_of(&format!("{kw}make(Point {{ x: 1, y: 2 }}, q = Point {{ x: 3, y: 4 }})")), "Point { x: 3, y: 4 }");
        assert_eq!(repr_of(&format!("{kw}make(q = Point {{ x: 5, y: 6 }}, p = Point {{ x: 1, y: 2 }})")), "Point { x: 5, y: 6 }");
        err_contains(&format!("{kw}make(p = Point {{ x: 1, y: 2 }}, z = 1)"), "unexpected keyword argument 'z'");
        // Argument evaluation order: positional first, then the keyword
        // value, whose record construction initializers run left-to-right.
        let order = "log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x, y }\nfunction take(a, q) { return q }\ntake(track(1), q = Point { x: track(2), y: track(3) })\nlog";
        assert_eq!(repr_of(order), "[1, 2, 3]");
        // An arrow default may construct a record; captured records work as defaults.
        assert_eq!(repr_of("record Point { x }\ng = (p = Point { x: 3 }) => p.x\ng()"), "3");
        assert_eq!(repr_of("record Point { x }\nfunction make(p) { return (q = p) => q.x }\nmake(Point { x: 9 })()"), "9");
        // Method calls reject keywords (after receiver resolution, before
        // dispatch); positional calls on records still report no method.
        let rec = "record Point { x }\np = Point { x: 1 }\n";
        err_contains(&format!("{rec}p.copy(v = 1)"), "copy() does not accept keyword arguments");
        err_contains(&format!("{rec}p.foo(v = 1)"), "foo() does not accept keyword arguments");
        err_contains(&format!("{rec}p.foo(1)"), "Point has no method 'foo'");
        // Method arguments evaluate before the receiver is read: the
        // track() side effect happens even though reading p.z then fails.
        assert_eq!(
            repr_of("log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\np = Point { x: 1 }\ntry { p.z.copy(track(7)) } catch e { result = [e.kind, e.message] }\nresult"),
            "[\"key\", \"record Point has no field 'z'\"]"
        );
        assert_eq!(
            repr_of("log = []\nfunction track(v) { log.append(v)\n return v }\nrecord Point { x }\np = Point { x: 1 }\ntry { p.z.copy(track(7)) } catch e { result = log }\nresult"),
            "[7]"
        );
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
        err_contains(&format!("{src}enumerate(p)"), "enumerate() expects a list, string, map or bytes, got Point");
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

    fn eval_value(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }

    fn eval_repr(source: &str) -> String {
        eval_value(source).repr()
    }

    #[test]
    fn sort_rejects_nan_keys() {
        let err = run_source("values = [float(\"NaN\"), 1]\nvalues.sort()").unwrap_err();
        assert!(err.msg.contains("cannot compare NaN"), "{}", err.msg);
    }

    fn eval_display(source: &str) -> String { format!("{}", eval_value(source)) }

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
    fn default_expression_control_flow_stays_in_callee_frame() {
        // A break/continue block arm in a default belongs to the callee frame:
        // it is an outside-loop error, never control flow for the caller's loop.
        assert_error(
            "function f(x = match 1 { _ => { break } }) {\n}\nwhile true {\n  f()\n  break\n}\n",
            "'break' outside a loop",
        );
        assert_error(
            "function f(x = match 1 { _ => { continue } }) {\n}\nwhile true {\n  f()\n  break\n}\n",
            "'continue' outside a loop",
        );
        // A return in a default returns from the callee, not the caller.
        assert_repr(
            "function f(x = match 1 { _ => { return 5 } }) {\n}\nfunction g() {\n  y = f()\n  return [y, \"g\"]\n}\ng()",
            "[5, \"g\"]",
        );
        // Returning from a default skips later defaults and the body.
        assert_repr(
            "function f(a = match 1 { _ => { return 7 } }, b = 1 / 0) { return a }\nf()",
            "7",
        );
        // The outside-loop error is catchable and finally still runs.
        assert_repr(
            "function f(x = match 1 { _ => { break } }) {\n}\nwhile true {\n  try { f() } catch e { result = [e.kind, e.message]\n  break }\n}\nresult",
            "[\"value\", \"'break' outside a loop\"]",
        );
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

    #[test]
    fn multiline_params_defaults_and_kwargs() {
        // Parameter list spread over lines, with defaults and a trailing comma.
        let source = "function f(\n  a,\n  b=2,\n  c=3,\n) { return [a, b, c] }\n[f(1), f(1, 5), f(c=9, a=1)]";
        assert_eq!(eval_repr(source), "[[1, 2, 3], [1, 5, 3], [1, 2, 9]]");
        // Newline after '=' in a default continues the default expression.
        assert_eq!(eval_repr("function f(a =\n 2 + 3) { return a }\n[f(), f(9)]"), "[5, 9]");
        // A default list spread over lines inside the parameter list.
        assert_eq!(eval_repr("function f(a=[1,\n2]) { return a }\nf()"), "[1, 2]");
        // Multiline call: newline after '(', after commas, around a keyword
        // argument's '=', and a trailing comma after the keyword argument.
        let source2 = "function f(a, b=2, c=3) { return [a, b, c] }\nf(\n 1,\n c=9,\n b=8,\n)";
        assert_eq!(eval_repr(source2), "[1, 8, 9]");
        assert_eq!(eval_repr("function f(a, b=2) { return [a, b] }\n[f(a =\n 1), f(1, b\n= 7)]"), "[[1, 2], [1, 7]]");
        // Parenthesized arrow with multiline parameters and a default.
        assert_eq!(eval_repr("g = (\n a,\n b=a+1,\n) => [a, b]\ng(1)"), "[1, 2]");
        // Parameter error positions point at the offending name's line.
        err_contains("function f(a,\na) { return a }", "2:1: duplicate parameter 'a'");
        err_contains("function f(a=1,\nb=2,\nc) { return c }", "required parameter 'c' cannot follow parameter 'b' with a default value");
    }

    #[test]
    fn newline_before_postfix_starts_a_new_statement() {
        // '(' on a new line does not call the previous expression.
        assert_eq!(eval_repr("f = (x) => x + 1\nx = f\n(5)\nx"), "<function>");
        // '[' on a new line does not index the previous expression
        // (indexing 5 would be a runtime error).
        assert_eq!(eval_repr("x = 5\n[0]\nx"), "5");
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
    fn binding_and_keyword_errors_are_catchable_with_arity_kind() {
        let prefix = "function f(a, b=2) { return a }\nxs=[]\n";
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, 2, 3) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' expects at most 2 argument(s), got 3\"]");
        assert_eq!(eval_repr("function g(a, b) { return a }\ntry { y = g(1) } catch e { result = [e.kind, e.message] }\nresult"), "[\"arity\", \"function 'g' missing required argument(s): 'b'\"]");
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, zz=2) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' got an unexpected keyword argument 'zz'\"]");
        assert_eq!(eval_repr(&format!("{}try {{ y = f(1, a=2) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"function 'f' got multiple values for argument 'a'\"]");
        assert_eq!(eval_repr("try { y = length(x=[1]) } catch e { result = [e.kind, e.message] }\nresult"), "[\"arity\", \"length() does not accept keyword arguments\"]");
        assert_eq!(eval_repr(&format!("{}try {{ xs.append(v=1) }} catch e {{ result = [e.kind, e.message] }}\nresult", prefix)), "[\"arity\", \"append() does not accept keyword arguments\"]");
    }

    #[test]
    fn defaults_raising_errors_are_catchable_with_their_kind() {
        assert_eq!(eval_repr("function f(a=1/0) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"zero_division\", \"division by zero\"]");
        assert_eq!(eval_repr("function f(a=1+\"x\") { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"type\", \"cannot add number and string\"]");
        assert_eq!(eval_repr("function f(a=missing_xyz) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"undefined\", \"undefined variable 'missing_xyz'\"]");
        assert_eq!(eval_repr("function boom() { throw \"bang\" }\nfunction f(a=boom()) { return a }\ntry { y=f() } catch e { result=[e.kind, e.message] }\nresult"), "[\"user\", \"bang\"]");
    }

    #[test]
    fn elif_and_try_with_defaulted_functions() {
        // elif statements dispatch on a parameter supplied by its default.
        let source = "function f(a=2) { if a == 1 { return 1 } elif a == 2 { return 2 } else { return 3 } };[f(), f(1), f(9)]";
        assert_eq!(eval_repr(source), "[2, 1, 3]");
        // A function defined in an elif branch, with defaults and keywords.
        let source2 = "x=2\nif x == 1 { function gg(a=1) { return a } } elif x == 2 { function gg(a=4) { return a } } else { function gg(a=3) { return a } }\ngg()";
        assert_eq!(eval_repr(source2), "4");
        // An arrow with defaults defined in an elif branch.
        let source3 = "x=2\nif x == 1 { g=(a=1)=>a } elif x == 2 { g=(a=2, b=a+10)=>[a, b] } else { g=(a=3)=>a }\ng(b=5, a=1)";
        assert_eq!(eval_repr(source3), "[1, 5]");
        // finally runs on a caught binding error raised by a defaulted call.
        let source4 = "function f(a, b) { return a }\nresult=\"\"\ntry { y=f(1) } catch e { result=e.kind } finally { result=result+\"!\" }\nresult";
        assert_eq!(eval_repr(source4), "\"arity!\"");
        // A named function expression with defaults, defined and called in try.
        let source5 = "try { g=function fact(n, acc=1) { if n == 0 { return acc } return fact(n-1, acc=acc*n) } y=g(5) } catch e { y=e.message }\ny";
        assert_eq!(eval_repr(source5), "120");
        // An elif expression is a valid default expression.
        let source6 = "function f(a=if false { 1 } elif true { 2 } else { 3 }) { return a };[f(), f(9)]";
        assert_eq!(eval_repr(source6), "[2, 9]");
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
    fn cell_free_deep_registration_is_gated_and_free() {
        let mut interp = Interpreter::new();
        // No cell has ever existed: container results (native/host
        // boundaries) must not be scanned, allocated for, or registered.
        interp.register_cells_deep(&Value::int(1));
        interp.register_cells_deep(&Value::list(vec![Value::int(1), Value::list(vec![Value::int(2)])]));
        interp.register_cells_deep(&Value::str("x"));
        assert!(interp.live_cells.is_empty());
        assert_eq!(interp.cell_creations_since_sweep, 0);
        assert!(!interp.cells_ever_existed);
        // A top-level cell still registers O(1) and flips the gate.
        let top = Value::cell(Value::int(1));
        interp.register_cells_deep(&top);
        assert!(interp.cells_ever_existed);
        assert_eq!(interp.live_cell_count(), 1);
        // Re-registering a known handle is a no-op for the trigger.
        let known = Value::cell(Value::int(2));
        interp.register_cell_value(&known);
        let creations = interp.cell_creations_since_sweep;
        interp.register_cell_value(&known);
        interp.register_cell_value(&known);
        assert_eq!(interp.cell_creations_since_sweep, creations);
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
    fn numeric_defaults_and_keyword_arguments() {
        assert_int("function f(x=1, y=0.5) { return x }\nf()", 1);
        assert_float("function f(x=1, y=0.5) { return y }\nf()", 0.5);
        assert_eq!(eval_repr("function f(x=1, y=0.5) { return [x, y] }\nf(x=9007199254740993)"), "[9007199254740993, 0.5]");
        assert_eq!(eval_repr("function f(x=1, y=0.5) { return [x, y] }\nf(y=2.5)"), "[1, 2.5]");
        assert_int("function f(a=2, b=a * 3) { return b }\nf()", 6);
        assert_int("function f(a=2, b=a * 3) { return b }\nf(a=9007199254740993)", 27021597764222979);
        // Keyword binding failures carry the arity kind (SPEC 6.3).
        for (stmt, expected) in [
            ("function f(a) { return a }\nx = f(zz=2)", "arity:function 'f' got an unexpected keyword argument 'zz'"),
            ("function f(a, b=2) { return a }\nx = f(1, a=5)", "arity:function 'f' got multiple values for argument 'a'"),
            ("function f(a, b) { return a }\nx = f(1)", "arity:function 'f' missing required argument(s): 'b'"),
            ("x = length([1], extra=2)", "arity:length() does not accept keyword arguments"),
        ] {
            let source = format!(
                "s = \"\"\ntry {{ {} }} catch e {{ s = e.kind + \":\" + e.message }}\ns",
                stmt
            );
            assert_eq!(eval_display(&source), expected, "source: {}", source);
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

    // ---- method dispatch tests (SPEC 5.5, 6.3, 6.4, 7.1-7.6) ----

    fn val(source: &str) -> Value {
        run_source(source).unwrap().expect("trailing value")
    }
    fn err_msg(source: &str) -> String {
        run_source(source).unwrap_err().msg
    }
    fn num(n: f64) -> Value { Value::float(n) }
    fn list(items: Vec<Value>) -> Value { Value::list(items) }
    fn map_of(items: Vec<(Value, Value)>) -> Value { Value::map(items).expect("valid map") }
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
                map_of(vec![(s("a"), num(1.0))]),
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
                map_of(vec![(s("a"), num(1.0)), (s("b"), num(2.0))]),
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
                map_of(vec![(s("inner"), list(vec![num(1.0), num(2.0)]))]),
                map_of(vec![(s("inner"), list(vec![num(1.0)]))]),
                list(vec![map_of(vec![(s("v"), list(vec![num(1.0), num(5.0)]))])]),
                list(vec![map_of(vec![(s("v"), list(vec![num(1.0)]))])]),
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
                map_of(vec![(s("a"), num(1.0))]),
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
            map_of(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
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
            map_of(vec![(s("xs"), list(vec![num(1.0), num(2.0)]))])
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


    #[test]
    fn bytes_methods_use_place_dispatch() {
        // Local/global places mutate in place with COW alias isolation.
        assert_eq!(
            val(r#"b = b"hi"
c = b
b.append(33)
[b, c]"#),
            list(vec![Value::bytes(vec![104, 105, 33]), Value::bytes(vec![104, 105])])
        );
        assert_eq!(
            val(r#"m = {"b": b"a"}
m.b.extend(b"bc")
m"#),
            map_of(vec![(s("b"), Value::bytes(vec![97, 98, 99]))])
        );
        assert_eq!(
            val("g = b\"ab\"\nfunction f() { g.reverse() }\nf()\ng"),
            Value::bytes(vec![98, 97])
        );
        // Read-only bytes methods work on captured bindings; copy() works.
        assert_eq!(
            val(r#"function make() {
                b = b"hi"
                return () => [b.length(), b.get(0), b.hex(), b.copy()]
            }
            make()()"#),
            list(vec![num(2.0), num(104.0), s("6869"), Value::bytes(vec![104, 105])])
        );
        assert_eq!(val(r#"b"hi".copy()"#), Value::bytes(vec![104, 105]));
        // Captured bytes mutating methods are rejected.
        assert_eq!(
            err_msg(r#"function make() { b = b"hi"; return () => b.append(33) }
make()()"#),
            "cannot mutate captured binding 'b' (captured by value; use a cell)"
        );
        // Temporary and parenthesized receivers discard mutation, keep returns.
        assert_eq!(val(r#"b"hi".pop()"#), num(105.0));
        assert_eq!(
            val(r#"b = b"hi"
r = (b).append(33)
[r, b]"#),
            list(vec![Value::None, Value::bytes(vec![104, 105])])
        );
        assert_eq!(
            val(r#"b = b"hi"
r = (b).pop()
[r, b]"#),
            list(vec![num(105.0), Value::bytes(vec![104, 105])])
        );
        // Unknown-method and builtin-only-root errors for bytes names.
        assert_eq!(err_msg(r#"b"hi".foo()"#), "bytes has no method 'foo'");
        assert_eq!(err_msg("print.reverse()"), "undefined variable 'print'");
        assert_eq!(err_msg("b = b\"hi\"\nb[0].append(33)"), "number has no method 'append'");
        // sort() with bytes keys (items themselves and via a key function).
        assert_eq!(
            val("xs = [b\"b\", b\"a\"]\nxs.sort()\nxs"),
            list(vec![Value::bytes(vec![97]), Value::bytes(vec![98])])
        );
        assert_eq!(
            val(r#"function key(x) { if x == 1 { return b"b" } return b"a" }
xs = [1, 2]
xs.sort(key)
xs"#),
            list(vec![num(2.0), num(1.0)])
        );
    }

    #[test]
    fn method_keyword_arguments_are_rejected_before_arity() {
        assert_eq!(err_msg("xs = []\nxs.append(x=1)"), "append() does not accept keyword arguments");
        assert_eq!(err_msg("[1].copy(x=1)"), "copy() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [2, 1]\nxs.sort(1, key=2)"), "sort() does not accept keyword arguments");
        assert_eq!(err_msg("[10, 20].get(index=0)"), "get() does not accept keyword arguments");
        assert_eq!(err_msg("m = {}\nm.get(key=\"a\")"), "get() does not accept keyword arguments");
        assert_eq!(err_msg(r#"b = b"hi"
b.get(index=0)"#), "get() does not accept keyword arguments");
        assert_eq!(err_msg("\"x\".upper(y=1)"), "upper() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [1]\n(xs).append(x=2)"), "append() does not accept keyword arguments");
        assert_eq!(err_msg("xs = [2, 1]\n(xs).sort(key=1)"), "sort() does not accept keyword arguments");
        assert_eq!(err_msg("print(x=1)"), "print() does not accept keyword arguments");
        assert_eq!(err_msg("length(x=[1])"), "length() does not accept keyword arguments");
        // Keyword rejection carries kind "arity" and is catchable.
        assert_eq!(
            val(r#"r = "none"
try { xs = []
xs.append(x=1) } catch e { r = [e.kind, e.message] }
r"#),
            list(vec![s("arity"), s("append() does not accept keyword arguments")])
        );
        // Keyword values evaluate (in source order) before the receiver.
        assert_eq!(
            val(r#"log = []
function mark(v) { log.append(v); return v }
function getlist() { log.append("recv"); return [1] }
r = "none"
try { getlist().append(x=mark(1)) } catch e { r = e.message }
[r, log]"#),
            list(vec![s("append() does not accept keyword arguments"), list(vec![num(1.0), s("recv")])])
        );
        // User-function keyword arguments and defaults still work.
        assert_eq!(
            val("function f(a, b=2) { return [a, b] }\n[f(1, b=5), f(a=9), f(3)]"),
            list(vec![list(vec![num(1.0), num(5.0)]), list(vec![num(9.0), num(2.0)]), list(vec![num(3.0), num(2.0)])])
        );
    }
}
