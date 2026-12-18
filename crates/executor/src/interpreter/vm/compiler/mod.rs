//! Static scope/capture analysis, fusion strategies, and linear bytecode
//! lowering for the register VM.

use super::bytecode::*;
use levitas_analysis::bindings::collect_function_locals_ref_sorted;
use levitas_core::error::{err_kind, IResult};
use levitas_core::ops::{apply_binary, apply_unary};
use levitas_core::value::{validate_map_key, EnumTypeVal, EnumVariantVal, RecordTypeVal, StrVal, Value};
use levitas_stdlib::builtin_static;
use levitas_syntax::ast::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

mod fuse;
mod scope;
mod lower;

use lower::*;
use scope::*;

#[derive(Debug, Clone, Default)]
pub struct ModuleContext {
    pub globals: HashMap<String, u16>,
    pub imports: HashSet<String>,
    pub dynamic: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RootOptions {
    pub flow_line_zero: bool,
    pub repl_result: bool,
}

/// Compile a whole module/snippet into immutable protos. Proto ids are
/// returned with root at index 0; the caller appends them to the
/// interpreter-wide proto table starting at `base_proto_id`.
pub fn compile_program(
    stmts: &[Stmt],
    module: &ModuleContext,
    options: RootOptions,
    base_proto_id: usize,
) -> IResult<Vec<Rc<Proto>>> {
    let mut graph = ScopeGraph::new();
    graph.analyze_block(0, stmts);
    let mut protos: Vec<Option<Proto>> = Vec::new();
    let root_local = compile_proto(
        &graph,
        0,
        None,
        &[],
        stmts,
        false,
        module,
        options,
        base_proto_id,
        &mut protos,
    )?;
    debug_assert_eq!(root_local, 0);
    let mut out = Vec::with_capacity(protos.len());
    for p in protos {
        out.push(Rc::new(p.expect("all protos filled")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use levitas_core::value::{ChannelShared, EnumTypeVal, ModuleVal, Number, RecordTypeVal, RecordVal};
    use std::sync::Arc;

    fn compile_source(source: &str) -> Vec<Rc<Proto>> {
        let stmts = levitas_syntax::parse_source(source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap()
    }

    // Bare FunctionBuilder for emit-level tests: only code/labels state is
    // exercised, so every other field is empty/default.
    fn bare_compiler<'a>(
        graph: &'a ScopeGraph,
        module: &'a ModuleContext,
        protos: &'a mut Vec<Option<Proto>>,
    ) -> FunctionBuilder<'a> {
        FunctionBuilder {
            graph,
            scope_id: 0,
            direct_call_locals: Vec::new(),
            safe_locals_ready: false,
            module,
            base_proto_id: 0,
            protos,
            is_function: false,
            is_async: false,
            flow_line_zero: false,
            has_repl_result: false,
            code: Vec::new(),
            raw_lines: Vec::new(),
            labels: Vec::new(),
            placed_label_positions: HashMap::new(),
            fixups: Vec::new(),
            constants: Vec::new(),
            const_index: HashMap::new(),
            names: Vec::new(),
            name_index: HashMap::new(),
            cmp_branches: Vec::new(),
            cmp_chains: Vec::new(),
            value_branches: Vec::new(),
            pair_branches: Vec::new(),
            index_paths: Vec::new(),
            pattern_branches: Vec::new(),
            compound_globals: Vec::new(),
            bind_locals: Vec::new(),
            calls: Vec::new(),
            methods: Vec::new(),
            assigns: Vec::new(),
            constructs: Vec::new(),
            prepares: Vec::new(),
            slices: Vec::new(),
            formats: Vec::new(),
            attr_paths: Vec::new(),
            index_computed: Vec::new(),
            binary_srcs: Vec::new(),
            raises: Vec::new(),
            patterns: Vec::new(),
            variant_heads: Vec::new(),
            for_metas: Vec::new(),
            finally_metas: Vec::new(),
            handlers: Vec::new(),
            children: Vec::new(),
            try_count: 0,
            next_reg: 0,
            max_regs: 1,
            stmt_used_temp: false,
            stmt_temp_high: 0,
            stmt_nesting: 0,
            pre_body_clear_floor: None,
            long_jumps: false,
            root_flow_line: 0,
            loops: Vec::new(),
            trailing_clear: None,
            finally_stack: Vec::new(),
            finally_body_loop_depths: Vec::new(),
        }
    }

    #[test]
    fn method_meta_interns_id_and_flags_but_keeps_original_name() {
        // #144: compile-time tags replace per-call string matching,
        // while the written name (incl. aliases) is preserved verbatim
        // for arity / "has no method" diagnostics.
        let protos = compile_source(
            "xs.append(1)\nxs.push(2)\nxs.length()\nxs.copy()\nxs.sort()\nxs.foo()\ns.trim()\ns.strip()\n",
        );
        let tags: Vec<(&str, MethodId, MethodFlags)> = protos[0]
            .methods
            .iter()
            .map(|m| (m.method.as_str(), m.id, m.flags))
            .collect();
        assert_eq!(
            tags,
            vec![
                ("append", MethodId::Append, MethodFlags::MUTATING_NAME),
                ("push", MethodId::Push, MethodFlags::MUTATING_NAME),
                ("length", MethodId::Length, MethodFlags::READ_ONLY),
                ("copy", MethodId::Copy, MethodFlags::COPY.union(MethodFlags::READ_ONLY)),
                ("sort", MethodId::Sort, MethodFlags::SORT.union(MethodFlags::MUTATING_NAME)),
                ("foo", MethodId::Unknown, MethodFlags::empty()),
                ("trim", MethodId::Trim, MethodFlags::READ_ONLY),
                ("strip", MethodId::Strip, MethodFlags::READ_ONLY),
            ]
        );
    }

    #[test]
    fn constant_pool_distinguishes_int_float_and_signed_zero() {
        // First-encounter order: 2 repeats its index, 2.0 is a distinct
        // float constant, -0.0 keeps its sign bit, and 0.0 repeats.
        let protos = compile_source("a = 2\nb = 2.0\nc = 2\nd = 0.0\ne = -0.0\nf = 0.0\n");
        let shape: Vec<String> = protos[0]
            .constants
            .iter()
            .filter_map(|v| match v {
                Value::Number(Number::Int(i)) => Some(format!("int:{i}")),
                Value::Number(Number::Float(f)) => Some(format!("float:{:x}", f.to_bits())),
                _ => None,
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "int:2".to_string(),
                format!("float:{:x}", 2.0f64.to_bits()),
                format!("float:{:x}", 0.0f64.to_bits()),
                format!("float:{:x}", (-0.0f64).to_bits()),
            ]
        );
    }

    #[test]
    fn const_key_matches_same_constant() {
        let nan_a = f64::from_bits(0x7ff8_0000_0000_0001);
        let nan_b = f64::from_bits(0x7ff8_0000_0000_0002);
        let record_ty = Rc::new(RecordTypeVal::new("P", vec!["x".to_string()]));
        let enum_ty = Rc::new(EnumTypeVal::new("E", vec![]));
        let channel_core = Arc::new(ChannelShared::new(3));
        // Nested NaN containers are excluded: `Value` equality never matches
        // them (NaN != NaN), so no canonical key represents them; there
        // `add_const`'s `same_constant` check on a key hit falls through and
        // appends a fresh entry, preserving the old scan behavior.
        let corpus: Vec<Value> = vec![
            Value::None,
            Value::Bool(true),
            Value::Bool(false),
            Value::int(2),
            Value::float(2.0),
            Value::float(0.0),
            Value::float(-0.0),
            Value::float(nan_a),
            Value::float(nan_a),
            Value::float(nan_b),
            Value::str("s"),
            Value::str("s"),
            Value::str("t"),
            Value::bytes(vec![1, 2]),
            Value::bytes(vec![1, 2]),
            Value::Builtin("print".to_string()),
            Value::BuiltinRef("print"),
            // Nested numbers follow `Value` equality: 2 and 2.0 match here.
            Value::list(vec![Value::int(2)]),
            Value::list(vec![Value::float(2.0)]),
            Value::list(vec![Value::float(1.5)]),
            Value::list(vec![Value::float(1.5)]),
            Value::list(vec![Value::int(1), Value::str("x")]),
            Value::map(vec![(Value::int(1), Value::str("a")), (Value::str("k"), Value::int(3))])
                .unwrap(),
            // Map equality is order-insensitive and 1.0 matches the int key 1.
            Value::map(vec![(Value::str("k"), Value::int(3)), (Value::float(1.0), Value::str("a"))])
                .unwrap(),
            Value::error("value", "boom"),
            Value::error("value", "boom"),
            Value::Record(Rc::new(RecordVal {
                typ: record_ty.clone(),
                fields: vec![Value::int(1)],
            })),
            Value::Record(Rc::new(RecordVal {
                typ: record_ty.clone(),
                fields: vec![Value::float(1.0)],
            })),
            Value::EnumType(enum_ty.clone()),
            Value::EnumType(enum_ty.clone()),
            Value::EnumType(Rc::new(EnumTypeVal::new("E", vec![]))),
            // Module equality ignores id/display.
            Value::Module(Rc::new(ModuleVal {
                id: 0,
                display: "m".to_string(),
                identity: "m".to_string(),
                interpreter_id: 7,
            })),
            Value::Module(Rc::new(ModuleVal {
                id: 9,
                display: "other".to_string(),
                identity: "m".to_string(),
                interpreter_id: 7,
            })),
            // Distinct task allocations are distinct constants.
            Value::task(1),
            Value::task(1),
            // Channel wrappers over one shared core are the same constant.
            Value::channel_with_shared(channel_core.clone()),
            Value::channel_with_shared(channel_core.clone()),
        ];
        for a in &corpus {
            for b in &corpus {
                assert_eq!(
                    same_constant(a, b),
                    const_key(a) == const_key(b),
                    "key equivalence mismatch: {a:?} vs {b:?}"
                );
            }
        }
        // NaN payloads and signed zero are distinct top-level constants.
        assert!(same_constant(&Value::float(nan_a), &Value::float(nan_a)));
        assert!(!same_constant(&Value::float(nan_a), &Value::float(nan_b)));
        assert!(!same_constant(&Value::float(-0.0), &Value::float(0.0)));
    }

    #[test]
    fn constant_and_name_pools_scale_linearly() {
        use std::time::{Duration, Instant};
        const COUNT: usize = 20_000;
        const PAD: &str = "padding-padding-padding-padding-";
        // Distinct string/int/float literals and identifiers in straight-line
        // statements (a single giant list literal would overflow the u16
        // temp registers), then a short repeat of the first entries to
        // exercise index hits. Strings share a long common prefix, so the
        // old linear pool scan paid that prefix comparison on every probe.
        let mut source = String::new();
        fn emit(source: &mut String, i: usize) {
            source.push_str(&format!(
                "sink = \"{PAD}{i:05}\"\nsink = u{i}\nsink = {i}\nsink = {i}.5\n"
            ));
        }
        for i in 0..COUNT {
            emit(&mut source, i);
        }
        for i in 0..100 {
            emit(&mut source, i);
        }
        let stmts = levitas_syntax::parse_source(&source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        let started = Instant::now();
        let protos = compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "compile must stay linear in distinct constants/names, took {:?}",
            started.elapsed()
        );
        let proto = &protos[0];
        let strings: Vec<&str> = proto
            .constants
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(strings.len(), COUNT);
        for (i, s) in strings.iter().enumerate() {
            assert_eq!(*s, format!("{PAD}{i:05}"));
        }
        let ints = proto
            .constants
            .iter()
            .filter(|v| matches!(v, Value::Number(Number::Int(_))))
            .count();
        let floats = proto
            .constants
            .iter()
            .filter(|v| matches!(v, Value::Number(Number::Float(_))))
            .count();
        assert_eq!((ints, floats), (COUNT, COUNT));
        // First-encounter order is the source order, despite the repeat tail.
        assert_eq!(proto.names.len(), COUNT);
        for (i, n) in proto.names.iter().enumerate() {
            assert_eq!(n, &format!("u{i}"));
        }
    }

    #[test]
    fn function_scope_preserves_slot_order_and_duplicate_semantics() {
        fn param(name: &str) -> Param {
            Param { name: name.to_string(), default: None }
        }
        fn assign(name: &str) -> Stmt {
            Stmt {
                line: 1,
                kind: StmtKind::Assign {
                    target: Box::new(Expr { line: 1, kind: ExprKind::Var(name.to_string()) }),
                    op: AssignOp::Set,
                    value: Expr { line: 1, kind: ExprKind::NoneLit },
                },
            }
        }
        fn assert_sorted_consistent(scope: &ScopeInfo) {
            let names = scope.local_names.borrow();
            let sorted: Vec<&str> = scope
                .locals_sorted
                .iter()
                .map(|&s| names[s as usize].as_str())
                .collect();
            let mut expected = sorted.clone();
            expected.sort_unstable();
            assert_eq!(sorted, expected);
            for (slot, name) in names.iter().enumerate() {
                assert_eq!(scope.local_slot(name), Some(slot as u16), "slot for {name}");
            }
        }

        // Named function: slot 0 is the function/self name, then parameters
        // in declaration order (a parameter repeating the function name or
        // an earlier parameter is silently dropped -- first occurrence
        // wins), then the remaining body locals in sorted order. Body
        // bindings that merely rebind a parameter/function name add no slot.
        // Parsed source rejects duplicate parameters earlier (parser layer);
        // this pins the compiler layer's own first-wins rule for
        // programmatically built ASTs.
        let body = vec![assign("zed"), assign("alpha"), assign("b"), assign("dup")];
        let params = vec![param("b"), param("a"), param("b"), param("dup"), param("a")];
        let mut graph = ScopeGraph::new();
        let id = graph.create_function_scope(0, Some("dup"), &params, &body);
        {
            let scope = &graph.scopes[id];
            assert_eq!(&*scope.local_names.borrow(), &["dup", "b", "a", "alpha", "zed"]);
            assert_eq!(scope.self_slot, Some(0));
            assert_sorted_consistent(scope);
        }

        // Anonymous function: no self slot; duplicate parameters keep the
        // first occurrence's position.
        let body = vec![assign("zed"), assign("alpha"), assign("y")];
        let params = vec![param("y"), param("x"), param("y")];
        let mut graph = ScopeGraph::new();
        let id = graph.create_function_scope(0, None, &params, &body);
        {
            let scope = &graph.scopes[id];
            assert_eq!(&*scope.local_names.borrow(), &["y", "x", "alpha", "zed"]);
            assert_eq!(scope.self_slot, None);
            assert_sorted_consistent(scope);
        }
    }

    #[test]
    fn compiled_function_slots_match_scope_order() {
        let protos = compile_source(
            "function dup(b, a, dup) {\nzed = b\nalpha = a\nreturn zed\n}\n",
        );
        let proto = protos
            .iter()
            .find(|p| p.name.as_deref() == Some("dup"))
            .expect("function proto");
        assert_eq!(proto.local_names, ["dup", "b", "a", "alpha", "zed"]);
        assert_eq!(proto.self_slot, Some(0));
        assert_eq!(proto.local_count, 5);
        let slots: Vec<(&str, u16)> =
            proto.params.iter().map(|p| (p.name.as_str(), p.slot)).collect();
        assert_eq!(slots, [("b", 1), ("a", 2), ("dup", 0)]);
    }

    #[test]
    fn call_metadata_and_reads_self_are_precomputed() {
        // No defaults and no self reference: call setup may skip
        // bound storage, the missing scan, and self materialization.
        let protos = compile_source("function plain(a, b) { return a + b }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("plain")).expect("plain proto");
        assert!(!proto.has_defaults);
        assert!(!proto.needs_bound_params);
        assert_eq!(proto.required_count, 2);
        assert_eq!(proto.required_until, 2);
        assert!(!proto.reads_self);

        // Recursive reference reads the self slot.
        let protos = compile_source("function rec(n) { if n == 0 { return 0 } return rec(n - 1) }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("rec")).expect("rec proto");
        assert!(proto.reads_self);

        // A nested closure capturing the enclosing name reads the
        // enclosing self slot through its capture source.
        let protos = compile_source("function outer(n) { inner = (m) => outer(m); return inner }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("outer")).expect("outer proto");
        assert!(proto.reads_self);

        // Defaults: bound storage is required and nothing is required.
        let protos = compile_source("function d(a=1, b=2) { return a + b }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("d")).expect("d proto");
        assert!(proto.has_defaults);
        assert!(proto.needs_bound_params);
        assert_eq!(proto.required_count, 0);
        assert_eq!(proto.required_until, 0);
        assert!(!proto.reads_self);

        // A parameter occupying the self slot stays conservative:
        // self materialization is kept (it is overwritten by the
        // parameter binding, exactly as before).
        let protos = compile_source("function dup(dup) { return dup }\n");
        let proto = protos.iter().find(|p| p.name.as_deref() == Some("dup")).expect("dup proto");
        assert!(proto.reads_self);
    }

    #[test]
    fn function_scope_scales_linearly_with_many_params_and_locals() {
        use std::time::{Duration, Instant};
        const PARAMS: usize = 8_000;
        const LOCALS: usize = 8_000;
        const PAD: &str = "padding-padding-padding-";
        // Parameters in reverse order: slot order must remain declaration
        // order, not sorted order. Locals are bound in ascending order and
        // collected sorted, so they follow ascending in `local_names`.
        let params: Vec<Param> = (0..PARAMS)
            .rev()
            .map(|i| Param { name: format!("param_{PAD}{i:05}"), default: None })
            .collect();
        let body: Vec<Stmt> = (0..LOCALS)
            .map(|i| Stmt {
                line: 1,
                kind: StmtKind::Assign {
                    target: Box::new(Expr {
                        line: 1,
                        kind: ExprKind::Var(format!("local_{PAD}{i:05}")),
                    }),
                    op: AssignOp::Set,
                    value: Expr { line: 1, kind: ExprKind::NoneLit },
                },
            })
            .collect();
        let mut graph = ScopeGraph::new();
        let started = Instant::now();
        let id = graph.create_function_scope(0, Some("scale_fn"), &params, &body);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "function-scope setup must stay linear in params+locals, took {elapsed:?}"
        );
        let scope = &graph.scopes[id];
        assert_eq!(scope.self_slot, Some(0));
        let names = scope.local_names.borrow();
        assert_eq!(names.len(), 1 + PARAMS + LOCALS);
        assert_eq!(names[0], "scale_fn");
        for i in 0..PARAMS {
            assert_eq!(names[1 + i], format!("param_{PAD}{:05}", PARAMS - 1 - i));
        }
        for i in 0..LOCALS {
            assert_eq!(names[1 + PARAMS + i], format!("local_{PAD}{i:05}"));
        }
        drop(names);
        assert_eq!(scope.local_slot("scale_fn"), Some(0));
        assert_eq!(scope.local_slot(&format!("param_{PAD}{:05}", PARAMS - 1)), Some(1));
        assert_eq!(scope.local_slot(&format!("param_{PAD}{:05}", 0)), Some(PARAMS as u16));
        assert_eq!(
            scope.local_slot(&format!("local_{PAD}{:05}", 0)),
            Some((PARAMS + 1) as u16)
        );
        assert_eq!(
            scope.local_slot(&format!("local_{PAD}{:05}", LOCALS - 1)),
            Some((PARAMS + LOCALS) as u16)
        );
    }

    #[test]
    fn clear_temps_emit_merges_only_without_label_at_end() {
        let graph = ScopeGraph::new();
        let module = ModuleContext::default();
        let mut protos: Vec<Option<Proto>> = Vec::new();
        let clear = |base: u32, end: u32| compact_word(OP_CLEAR_TEMPS, base, end, 0);

        // No label at the code end (an unplaced label never blocks): the
        // second clear folds into the first as the union range —
        // smallest base, largest exclusive end (#152).
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            let _unplaced = c.add_label();
            c.emit(OP_CLEAR_TEMPS, 5, 8, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 6, 0, 1);
            assert_eq!(c.code, vec![clear(3, 8)]);
            assert_eq!(c.trailing_clear, Some((0, 3, 8)));
        }

        // An unbounded (end=0) clear stays unbounded when merged.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 9, 0, 1);
            assert_eq!(c.code, vec![clear(3, 0)]);
            assert_eq!(c.trailing_clear, Some((0, 3, 0)));
        }

        // A label placed at the code end blocks the fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let at_end = c.add_label();
            c.place_label(at_end);
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // Two labels sharing the placed position block it too, still
        // counted by multiplicity.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let first = c.add_label();
            c.place_label(first);
            let second = c.add_label();
            c.place_label(second);
            assert_eq!(c.placed_label_positions, HashMap::from([(1, 2)]));
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // A label placed elsewhere does not block the fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            let elsewhere = c.add_label();
            c.place_label(elsewhere);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 9, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0)]);
        }

        // Re-placing a label moves its position; the old position no
        // longer blocks (it is no longer an entry in labels). The
        // intervening LOAD_NONE also ends trailing-clear tracking, so
        // a following clear appends instead of folding (the manual
        // pop below is test-only surgery; production never pops a
        // non-clear word).
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let moved = c.add_label();
            c.place_label(moved);
            c.emit(OP_LOAD_NONE, 0, 0, 0, 1);
            c.place_label(moved);
            assert_eq!(c.placed_label_positions, HashMap::from([(2, 1)]));
            c.code.pop();
            c.raw_lines.pop();
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(c.code, vec![clear(5, 0), clear(3, 0)]);
        }

        // Popping the trailing clear (for-loop fusion) does not move
        // labels: a label at the popped end still blocks the next fold.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 0, 0, 1);
            let at_end = c.add_label();
            c.place_label(at_end);
            assert_eq!(c.take_trailing_clear(), Some((5, 0)));
            assert!(c.code.is_empty());
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 7, 0, 0, 1);
            assert_eq!(c.code, vec![clear(3, 0), clear(7, 0)]);
        }

        // A WIDE clear (exclusive end above a byte, #152) never folds:
        // it takes the generic path and leaves no trailing compact
        // clear, so the next compact clear appends verbatim instead
        // of rewriting the WIDE instruction's tail word.
        {
            let mut c = bare_compiler(&graph, &module, &mut protos);
            c.emit(OP_CLEAR_TEMPS, 5, 300, 0, 1);
            c.emit(OP_CLEAR_TEMPS, 3, 0, 0, 1);
            assert_eq!(
                c.code,
                vec![wide_prefix(1), 300, compact_word(OP_CLEAR_TEMPS, 5, 0, 0), clear(3, 0)]
            );
        }
    }

    #[test]
    fn clear_temps_do_not_merge_across_placed_labels() {
        fn clear_positions(proto: &Proto) -> Vec<usize> {
            proto
                .code
                .iter()
                .enumerate()
                .filter_map(|(i, w)| ((*w & 0xFF) as u8 == OP_CLEAR_TEMPS).then_some(i))
                .collect()
        }
        // An if places its else/end labels at the merge point, so the
        // if-statement's own clear must not fold into the then-branch
        // clear: the false branch jumps straight to the second clear.
        let protos = compile_source("x = 1\nif x + 1 {\n y = x + 2\n}\nz = 3\n");
        assert_eq!(protos[0].code.len(), 13);
        assert_eq!(clear_positions(&protos[0]), vec![2, 7, 8, 11]);

        // Nested ifs stack three unmerged clears at the inner merge.
        let protos =
            compile_source("x = 1\nif x + 1 {\n if x + 2 {\n  y = x + 3\n }\n}\nz = 3\n");
        assert_eq!(protos[0].code.len(), 16);
        assert_eq!(clear_positions(&protos[0]), vec![2, 9, 10, 11, 14]);
    }

    #[test]
    fn for_bottom_clear_range_is_body_precise_and_skipped_when_temp_free() {
        // The fused bottom clear covers exactly the slots the loop
        // body (and header, via the enclosing-statement floor) could
        // have written — not the frame-wide register count (#152).
        fn bottom_clear(proto: &Proto) -> (Option<u16>, u16) {
            let m = proto
                .for_metas
                .iter()
                .find(|m| m.backedge_safepoint && m.loop_ip.is_some())
                .expect("bottom meta");
            (m.clear_base, m.clear_end)
        }
        let plain = compile_source("xs = []\nfor i in range(3) { xs.append(i) }\n");
        let (base, end) = bottom_clear(&plain[0]);
        let base = base.expect("append body writes temps");
        assert!(end > base, "clear end {end} must pass base {base}");

        // A later statement that raises the frame-wide max with many
        // element temps (index expressions need real registers,
        // unlike constant call args) must not widen the earlier
        // loop's clear.
        let wide = compile_source(
            "xs = []\nfor i in range(3) { xs.append(i) }\nbig = [xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0]]\n",
        );
        assert!(
            wide[0].max_registers > plain[0].max_registers,
            "wide program max {} must exceed plain max {}",
            wide[0].max_registers,
            plain[0].max_registers
        );
        assert_eq!(bottom_clear(&wide[0]), (Some(base), end));
        assert!(end < wide[0].max_registers, "clear end must stay below frame max");

        // Bodies that cannot write any temp carry no fused clear:
        // an empty body, and a body whose only statement writes a
        // local directly (no temp allocation anywhere).
        let empty = compile_source("for i in range(3) {}\n");
        assert_eq!(bottom_clear(&empty[0]), (None, 0));
        let direct = compile_source("function f() { s = 0\nfor i in range(3) { s = s + 1 }\nreturn s }\n");
        let f = direct
            .iter()
            .find(|p| p.name.as_deref() == Some("f"))
            .expect("f proto");
        assert_eq!(bottom_clear(f), (None, 0));

        // Header floor: range() arguments evaluated through a call
        // with many arg temps sit above the append body's own peak;
        // the bottom clear must still cover them (they were written
        // before the body started and only the loop-exit wrapper
        // clear would otherwise drop them).
        let header = compile_source(
            "function f(g) { xs = [3]\nfor i in range(g(xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0], xs[0])) { xs.append(i) }\nreturn xs }\n",
        );
        let f = header
            .iter()
            .find(|p| p.name.as_deref() == Some("f"))
            .expect("f proto");
        let (hbase, hend) = bottom_clear(f);
        let hbase = hbase.expect("append body writes temps");
        assert!(
            hend > hbase + 2,
            "header floor: end {hend} must exceed append-only peak {} (base {hbase})",
            hbase + 2
        );
    }

    #[test]
    fn clear_temps_label_check_scales_linearly() {
        use std::time::{Duration, Instant};
        const COUNT: usize = 20_000;
        // Each iteration emits one CLEAR_TEMPS (the if condition's
        // temp load, cleared at the if-statement boundary; the fused
        // self-assignments of #155 allocate no temps) and two labels
        // (else/end), so the old per-emit scan of every label was
        // O(S*L) in the iteration count.
        let mut source = String::from("acc = 0\n");
        for i in 0..COUNT {
            source.push_str(&format!(
                "acc = acc + {i}\nif acc + {i} {{\n acc = acc + {i}\n}}\n"
            ));
        }
        let stmts = levitas_syntax::parse_source(&source).unwrap();
        let mut global_names: Vec<String> =
            levitas_analysis::bindings::collect_bindings(&stmts).into_iter().collect();
        global_names.sort();
        let globals: HashMap<String, u16> = global_names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        let ctx = ModuleContext { globals, imports: HashSet::new(), dynamic: false };
        let started = Instant::now();
        let protos = compile_program(&stmts, &ctx, RootOptions::default(), 0).unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "compile must stay linear in statements*labels, took {elapsed:?}"
        );
        // Structural pin, counted over decoded instructions (raw word
        // filtering would miscount WIDE value words at this scale): 3
        // initial instructions (acc = 0) + 5 per iteration (1 fused
        // assign; if = temp load + cmp branch + fused assign + its
        // clear) + RETURN_NONE, exactly 1 + COUNT clears, and no
        // consecutive clears (fused assigns leave no then-branch
        // clear to pair with the if-statement clear, #155).
        let code = &protos[0].code;
        let mut insns = 0usize;
        let mut clears = 0usize;
        let mut consecutive = 0usize;
        let mut prev_clear = false;
        let mut ip = 0usize;
        while ip < code.len() {
            let (op, _a, _b, _c, next_ip, _word) =
                super::super::runtime::decode_instruction(code, ip).expect("valid bytecode");
            insns += 1;
            let is_clear = op == OP_CLEAR_TEMPS;
            if is_clear {
                clears += 1;
                if prev_clear {
                    consecutive += 1;
                }
            }
            prev_clear = is_clear;
            ip = if matches!(op, OP_JUMP_IF_FALSE_ABS | OP_JUMP_IF_BOUND_ABS) {
                next_ip + 1
            } else {
                next_ip
            };
        }
        assert_eq!(insns, 4 + 5 * COUNT);
        assert_eq!(clears, 1 + COUNT);
        assert_eq!(consecutive, 0);
    }
}

