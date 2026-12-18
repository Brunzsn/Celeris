//! Integration tests for isolate-neutral value transfer snapshots
//! (SPEC 10.7): round-trips, internal identity/cycles through cells,
//! channel shared handles, resolver hooks, and atomic rejections.

use levitas_core::value::{
    map_get, CellVal, ChannelVal, EnumTypeVal, EnumVal, EnumVariantVal, MapVal, ModuleVal, Number,
    RecordTypeVal, RecordVal, Captures, VmFunctionVal, NAN_MAP_KEY_MESSAGE,
};
use levitas_core::{
    register_snapshot_internal_edges, release_snapshot_internal_edges, Arity,
    DefaultTransferResolver, HostContext, HostError, HostType, NativeFnVal, NativeResult,
    TransferResolver, TransferSnapshot, Value, VmFunctionIdentity,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

fn assert_send<T: Send>() {}
fn assert_send_sync<T: Send + Sync>() {}

fn default_resolver() -> DefaultTransferResolver {
    DefaultTransferResolver
}

fn roundtrip(value: &Value) -> Value {
    let snap = TransferSnapshot::from_value(value).expect("snapshot build");
    snap.materialize(&default_resolver()).expect("materialize")
}

fn cell_rc(value: &Value) -> Rc<CellVal> {
    match value {
        Value::Cell(cell) => cell.clone(),
        other => panic!("expected cell, got {}", other.type_name()),
    }
}

fn vm_rc(value: &Value) -> Rc<VmFunctionVal> {
    match value {
        Value::VmFunction(func) => func.clone(),
        other => panic!("expected vm function, got {}", other.type_name()),
    }
}

fn vm_function(
    name: Option<&str>,
    proto_id: usize,
    module_id: usize,
    interpreter_id: u64,
    captures: Vec<Option<Value>>,
) -> Value {
    Value::VmFunction(Rc::new(VmFunctionVal {
        name: name.map(Rc::from),
        proto_id,
        captures: Captures::from(captures),
        module_id,
        module_identity: None,
        interpreter_id,
    }))
}

fn record_type(name: &str, fields: &[&str]) -> Rc<RecordTypeVal> {
    Rc::new(RecordTypeVal::new(name, fields.iter().map(|f| f.to_string()).collect()))
}

fn record_value(typ: &Rc<RecordTypeVal>, fields: Vec<Value>) -> Value {
    Value::Record(Rc::new(RecordVal { typ: typ.clone(), fields }))
}

fn enum_type(name: &str, variants: Vec<(&str, Vec<&str>)>) -> Rc<EnumTypeVal> {
    Rc::new(EnumTypeVal::new(
        name,
        variants
            .into_iter()
            .map(|(variant, fields)| EnumVariantVal::new(variant, fields.into_iter().map(|f| f.to_string()).collect()))
            .collect(),
    ))
}

fn enum_value(typ: &Rc<EnumTypeVal>, variant: &str, fields: Vec<(&str, Value)>) -> Value {
    Value::EnumValue(Rc::new(EnumVal::new(typ.clone(), variant, fields.into_iter().map(|(n, v)| (n.to_string(), v)).collect())))
}

fn dummy_native_a(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::None)
}

fn dummy_native_b(_ctx: &mut dyn HostContext, _args: &[Value]) -> NativeResult {
    Ok(Value::int(99))
}

fn native_function(module: &str, name: &str, interpreter_id: u64) -> Value {
    Value::NativeFunction(Rc::new(NativeFnVal {
        module: module.to_string(),
        name: name.to_string(),
        arity: Arity::exact(2),
        func: dummy_native_a,
        closure: None,
        async_func: None,
        async_closure: None,
        interpreter_id,
    }))
}

fn module_value() -> Value {
    Value::Module(Rc::new(ModuleVal {
        id: 3,
        display: "mymod".to_string(),
        identity: "file:mymod".to_string(),
        interpreter_id: 7,
    }))
}

fn host_value() -> Value {
    HostType::<i64>::new("thing").wrap(7).expect("host value")
}

fn assert_rejected(value: &Value, message: &str) {
    let err = TransferSnapshot::from_value(value).expect_err("transfer must be rejected");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), message);
}

const TASK_MSG: &str = "cannot transfer task across isolate boundary";
const MODULE_MSG: &str = "cannot transfer module namespace across isolate boundary";
const HOST_MSG: &str = "cannot transfer host value across isolate boundary";

#[test]
fn snapshot_and_channel_shared_are_thread_safe() {
    assert_send::<TransferSnapshot>();
    assert_send_sync::<levitas_core::ChannelShared>();
    assert_send_sync::<Arc<levitas_core::ChannelShared>>();

    // A snapshot can move to another thread and materialize there; the
    // materialized channel still refers to the same shared core.
    let ch = Value::channel(77);
    let shared = ch.as_channel_shared().expect("channel");
    let snap = TransferSnapshot::from_value(&Value::list(vec![ch.clone(), ch])).expect("snapshot");
    let moved = std::thread::spawn(move || {
        let dest = snap.materialize_default().expect("materialize on thread");
        match &dest {
            Value::List(items) => {
                let first = items[0].as_channel_shared().expect("dest channel");
                Arc::ptr_eq(&first, &shared) && items[0] == items[1]
            }
            _ => false,
        }
    });
    assert!(moved.join().expect("thread"));
}

#[test]
fn ordinary_scalars_round_trip_by_value() {
    let roots = vec![
        Value::None,
        Value::Bool(true),
        Value::Bool(false),
        Value::int(i64::MIN),
        Value::int(9007199254740993),
        Value::float(1.5),
        Value::str("héllo\nworld"),
        Value::bytes(vec![0, 1, 127, 255]),
        Value::error("value", "boom"),
    ];
    let snap = TransferSnapshot::from_roots(&roots).expect("snapshot");
    let dest = snap.materialize_roots(&default_resolver()).expect("materialize");
    assert_eq!(dest.len(), roots.len());
    for (src, dst) in roots.iter().zip(dest.iter()) {
        assert_eq!(src, dst, "scalar {} round-trips", src.repr());
        assert_eq!(src.type_name(), dst.type_name());
    }
    // Error kind/message copy exactly (SPEC 10.7 Errors).
    if let Value::Error(payload) = &dest[8] {
        assert_eq!(payload.kind, "value");
        assert_eq!(payload.message, "boom");
    } else {
        panic!("expected error");
    }
    // Float bit patterns (including -0.0 and NaN) copy exactly.
    let neg_zero = roundtrip(&Value::float(-0.0));
    match neg_zero {
        Value::Number(Number::Float(f)) => assert!(f.is_sign_negative()),
        other => panic!("expected number, got {}", other.repr()),
    }
    let nan = roundtrip(&Value::float(f64::NAN));
    match nan {
        Value::Number(Number::Float(f)) => assert!(f.is_nan()),
        other => panic!("expected number, got {}", other.repr()),
    }
}

#[test]
fn nested_containers_records_and_enums_round_trip() {
    let point = record_type("Point", &["x", "y"]);
    let shape = enum_type("Shape", vec![("Circle", vec!["radius"]), ("Empty", vec![])]);
    let rec = record_value(&point, vec![Value::int(1), Value::str("a")]);
    let en = enum_value(&shape, "Circle", vec![("radius", rec.clone())]);
    let empty = enum_value(&shape, "Empty", vec![]);
    let map = Value::map(vec![
        (Value::str("point"), rec.clone()),
        (Value::str("shape"), en.clone()),
        (Value::int(3), Value::list(vec![empty.clone(), Value::error("type", "no")])),
    ])
    .expect("map");
    // Roots keep the type values beside the values using them: the
    // destination record/enum must share the destination type of the
    // corresponding standalone type root.
    let roots = vec![
        map,
        rec.clone(),
        en,
        empty,
        Value::RecordType(point.clone()),
        Value::EnumType(shape.clone()),
    ];
    let snap = TransferSnapshot::from_roots(&roots).expect("snapshot");
    let dest = snap.materialize_roots(&default_resolver()).expect("materialize");
    for (src, dst) in roots.iter().zip(dest.iter()) {
        assert_eq!(src.repr(), dst.repr());
    }
    // Destination nominal identity: fresh types (not the source Rc) but
    // internally shared within the one materialization.
    if let Value::Record(drec) = &dest[1] {
        assert!(!Rc::ptr_eq(&drec.typ, &point));
        assert_eq!(drec.typ.name(), "Point");
        assert_eq!(drec.typ.fields().to_vec(), vec!["x".to_string(), "y".to_string()]);
        if let Value::RecordType(dtype) = &dest[4] {
            assert!(Rc::ptr_eq(&drec.typ, dtype));
        } else { panic!("expected record type"); }
        // The nested record inside the enum/map shares the same type.
        if let Value::Map(pairs) = &dest[0] {
            let nested = map_get(pairs, &Value::str("point")).expect("point entry");
            if let Value::Record(nrec) = nested {
                assert!(Rc::ptr_eq(&nrec.typ, &drec.typ));
            } else { panic!("expected nested record"); }
        } else { panic!("expected map"); }
    } else { panic!("expected record"); }
    if let (Value::EnumValue(denv), Value::EnumType(dtype)) = (&dest[2], &dest[5]) {
        assert!(Rc::ptr_eq(denv.enum_type(), dtype));
        assert!(!Rc::ptr_eq(denv.enum_type(), &shape));
        assert_eq!(denv.variant(), "Circle");
    } else { panic!("expected enum + enum type"); }
    // A second materialization is a fresh destination declaration:
    // records from different transfers are not equal.
    let dest2 = snap.materialize_roots(&default_resolver()).expect("materialize again");
    assert_ne!(dest[1], dest2[1]);
    assert_eq!(dest[1].repr(), dest2[1].repr());
}

#[test]
fn distinct_declarations_with_equal_descriptors_stay_distinct() {
    let ty_a = record_type("Pair", &["v"]);
    let ty_b = record_type("Pair", &["v"]);
    let enum_a = enum_type("Kind", vec![("A", vec![])]);
    let enum_b = enum_type("Kind", vec![("A", vec![])]);
    let roots = vec![
        record_value(&ty_a, vec![Value::int(1)]),
        record_value(&ty_b, vec![Value::int(1)]),
        enum_value(&enum_a, "A", vec![]),
        enum_value(&enum_b, "A", vec![]),
    ];
    let dest = TransferSnapshot::from_roots(&roots)
        .expect("snapshot")
        .materialize_roots(&default_resolver())
        .expect("materialize");
    assert_ne!(dest[0], dest[1]);
    assert_ne!(dest[2], dest[3]);
    assert_eq!(dest[0].repr(), dest[1].repr());
}

#[test]
fn enum_declared_and_deviating_host_values_transfer_100() {
    // #100: snapshot format is unchanged (variant name + (name, value)
    // fields as Strings at the snapshot boundary). Declared-matching
    // host values round-trip and materialize as Declared storage;
    // deviating host values are rejected at materialize with the
    // exact pre-#100 messages.
    let et = enum_type("AB", vec![("V", vec!["a", "b"]), ("U", vec![])]);
    let declared = enum_value(&et, "V", vec![("a", Value::int(1)), ("b", Value::int(2))]);
    let nullary = enum_value(&et, "U", vec![]);
    if let Value::EnumValue(ev) = &declared {
        assert!(ev.is_declared());
        assert_eq!(ev.variant_index(), Some(0));
    } else { panic!("expected enum value"); }
    let roots = vec![declared.clone(), nullary.clone(), Value::EnumType(et.clone())];
    let dest = TransferSnapshot::from_roots(&roots)
        .expect("snapshot")
        .materialize_roots(&default_resolver())
        .expect("materialize");
    assert_eq!(dest[0].repr(), declared.repr());
    assert_eq!(dest[1].repr(), nullary.repr());
    if let (Value::EnumValue(denv), Value::EnumType(dtype)) = (&dest[0], &dest[2]) {
        assert!(Rc::ptr_eq(denv.enum_type(), dtype));
        assert!(denv.is_declared());
        assert_eq!(denv.variant_index(), Some(0));
        assert_eq!(denv.variant(), "V");
        assert_eq!(denv.field_value("a"), Some(&Value::int(1)));
        assert_eq!(denv.field_value("b"), Some(&Value::int(2)));
        assert_eq!(denv.field_count(), 2);
    } else { panic!("expected enum value + enum type"); }
    if let Value::EnumValue(denv) = &dest[1] {
        assert!(denv.is_declared());
        assert_eq!(denv.variant_index(), Some(1));
        assert_eq!(denv.field_count(), 0);
    } else { panic!("expected nullary enum value"); }

    // Deviating host values: out-of-order, duplicate stored names,
    // and an undeclared variant all fail materialization exactly as
    // before the storage change (snapshot builds, decode rejects).
    let deviating: Vec<Value> = vec![
        enum_value(&et, "V", vec![("b", Value::int(2)), ("a", Value::int(1))]),
        enum_value(&et, "V", vec![("b", Value::int(3)), ("b", Value::int(4))]),
        enum_value(&et, "V", vec![("a", Value::int(1))]),
        enum_value(&et, "V", vec![("a", Value::int(1)), ("b", Value::int(2)), ("z", Value::int(9))]),
    ];
    for value in &deviating {
        if let Value::EnumValue(ev) = value {
            assert!(!ev.is_declared(), "deviating host value must stay Custom: {}", value.repr());
        }
        let snap = TransferSnapshot::from_value(value).expect("snapshot builds for deviating value");
        let err = snap.materialize(&default_resolver()).expect_err("deviating enum must not materialize");
        assert_eq!(err.kind(), "value");
        assert_eq!(
            err.message(),
            "transfer snapshot enum 'AB.V' fields do not match the resolved enum type declaration"
        );
    }
    // The duplicate-stored-name value keeps first-match field access
    // before transfer is even attempted (#48 F1, through #100 Custom).
    if let Value::EnumValue(ev) = &deviating[1] {
        assert_eq!(ev.field_value("b"), Some(&Value::int(3)));
    }
    let undeclared = enum_value(&et, "Nope", vec![]);
    let snap = TransferSnapshot::from_value(&undeclared).expect("snapshot builds");
    let err = snap.materialize(&default_resolver()).expect_err("undeclared variant must not materialize");
    assert_eq!(err.kind(), "value");
    assert_eq!(
        err.message(),
        "transfer snapshot enum 'AB' variant 'Nope' is not declared by the resolved enum type"
    );
}

#[test]
fn map_identity_keys_survive_transfer() {
    let point = record_type("Key", &["v"]);
    let key_rec = record_value(&point, vec![Value::int(4)]);
    let ch = Value::channel(9);
    let func = vm_function(None, 3, 0, 5, vec![]);
    let map = Value::map(vec![
        (key_rec.clone(), Value::str("record")),
        (ch.clone(), Value::str("channel")),
        (func.clone(), Value::str("function")),
    ])
    .expect("map with identity keys");
    let roots = vec![map, key_rec, ch.clone(), func];
    let dest = TransferSnapshot::from_roots(&roots)
        .expect("snapshot")
        .materialize_roots(&default_resolver())
        .expect("materialize");
    let pairs = dest[0].map_pairs().expect("dest map");
    assert_eq!(map_get(pairs, &dest[1]), Some(&Value::str("record")));
    assert_eq!(map_get(pairs, &dest[2]), Some(&Value::str("channel")));
    assert_eq!(map_get(pairs, &dest[3]), Some(&Value::str("function")));
    // Channel keys match by shared identity even across the boundary.
    assert_eq!(map_get(pairs, &ch), Some(&Value::str("channel")));
}

#[test]
fn cells_are_fresh_independent_but_aliasing_is_preserved() {
    let cell = Value::cell(Value::int(1));
    let source = Value::list(vec![cell.clone(), cell.clone()]);
    let dest = roundtrip(&source);
    let items = dest.list_items().expect("dest list");
    assert!(Rc::ptr_eq(&cell_rc(&items[0]), &cell_rc(&items[1])));
    assert!(!Rc::ptr_eq(&cell_rc(&items[0]), &cell_rc(&cell)));
    assert_eq!(cell_rc(&items[0]).get(), Value::int(1));
    // Mutating the destination cell is visible through its dest alias
    // only; the source cell is untouched and never aliased.
    cell_rc(&items[0]).set(Value::int(99));
    assert_eq!(cell_rc(&items[1]).get(), Value::int(99));
    assert_eq!(cell_rc(&cell).get(), Value::int(1));
}

#[test]
fn cell_self_cycle_round_trips() {
    let cell = Value::cell(Value::None);
    cell_rc(&cell).set(Value::list(vec![cell.clone()]));
    let dest = roundtrip(&cell);
    assert_eq!(dest.repr(), "<cell>");
    let interior = cell_rc(&dest).get();
    let items = interior.list_items().expect("interior list");
    assert!(Rc::ptr_eq(&cell_rc(&items[0]), &cell_rc(&dest)));
    // Source still points at itself.
    let src_items = cell_rc(&cell).get();
    let src_items = src_items.list_items().expect("source list");
    assert!(Rc::ptr_eq(&cell_rc(&src_items[0]), &cell_rc(&cell)));
}

#[test]
fn cell_mutual_cycle_through_list_and_map_round_trips() {
    let a = Value::cell(Value::None);
    let b = Value::cell(Value::None);
    cell_rc(&a).set(Value::list(vec![b.clone()]));
    cell_rc(&b).set(Value::map(vec![(Value::str("a"), a.clone())]).expect("map"));
    let dest = roundtrip(&a);
    let dest_b = {
        let interior = cell_rc(&dest).get();
        interior.list_items().expect("dest a list")[0].clone()
    };
    assert!(!Rc::ptr_eq(&cell_rc(&dest_b), &cell_rc(&b)));
    assert_eq!(cell_rc(&dest_b).get().type_name(), "map");
    let b_interior = cell_rc(&dest_b).get();
    let pairs = b_interior.map_pairs().expect("dest b map");
    let back = map_get(pairs, &Value::str("a")).expect("a entry");
    assert!(Rc::ptr_eq(&cell_rc(back), &cell_rc(&dest)));
    assert!(!Rc::ptr_eq(&cell_rc(back), &cell_rc(&a)));
}

#[test]
fn cycles_through_record_enum_and_closure_round_trip() {
    // Through a record field.
    let rect = record_type("Node", &["next"]);
    let cell = Value::cell(Value::None);
    let rec = record_value(&rect, vec![cell.clone()]);
    cell_rc(&cell).set(rec);
    let dest = roundtrip(&cell);
    match cell_rc(&dest).get() {
        Value::Record(drec) => assert!(Rc::ptr_eq(&cell_rc(&drec.fields[0]), &cell_rc(&dest))),
        other => panic!("expected record, got {}", other.repr()),
    }

    // Through an enum payload field.
    let et = enum_type("Box", vec![("Wrap", vec!["v"])]);
    let cell2 = Value::cell(Value::None);
    cell_rc(&cell2).set(enum_value(&et, "Wrap", vec![("v", cell2.clone())]));
    let dest2 = roundtrip(&cell2);
    match cell_rc(&dest2).get() {
        Value::EnumValue(denv) => {
            let inner = denv.field_value("v").expect("v field");
            assert!(Rc::ptr_eq(&cell_rc(inner), &cell_rc(&dest2)));
        }
        other => panic!("expected enum, got {}", other.repr()),
    }

    // Through a closure capture.
    let cell3 = Value::cell(Value::None);
    let closure = vm_function(Some("selfish"), 8, 0, 3, vec![Some(cell3.clone())]);
    cell_rc(&cell3).set(closure.clone());
    let dest3 = roundtrip(&cell3);
    let dest_closure = cell_rc(&dest3).get();
    assert!(!Rc::ptr_eq(&vm_rc(&dest_closure), &vm_rc(&closure)));
    assert!(Rc::ptr_eq(&vm_rc(&dest_closure), &vm_rc(&cell_rc(&dest3).get())));
    let captures = &vm_rc(&dest_closure).captures;
    let captured = captures[0].as_ref().expect("capture");
    assert!(Rc::ptr_eq(&cell_rc(captured), &cell_rc(&dest3)));
    assert_eq!(vm_rc(&dest_closure).name.as_deref(), Some("selfish"));
}

#[test]
fn closure_captures_round_trip_and_function_aliasing_is_preserved() {
    let cell = Value::cell(Value::str("shared"));
    let func = vm_function(
        Some("adder"),
        42,
        2,
        11,
        vec![Some(Value::int(10)), None, Some(cell.clone()), Some(Value::list(vec![cell.clone()]))],
    );
    let roots = vec![func.clone(), func];
    let dest = TransferSnapshot::from_roots(&roots)
        .expect("snapshot")
        .materialize_roots(&default_resolver())
        .expect("materialize");
    // Same source function twice -> same destination handle.
    assert!(Rc::ptr_eq(&vm_rc(&dest[0]), &vm_rc(&dest[1])));
    assert_ne!(dest[0], roots[0]);
    let df = vm_rc(&dest[0]);
    assert_eq!(df.name.as_deref(), Some("adder"));
    assert_eq!(df.proto_id, 42);
    assert_eq!(df.module_id, 2);
    assert_eq!(df.interpreter_id, 11);
    assert_eq!(df.captures[0], Some(Value::int(10)));
    assert_eq!(df.captures[1], None);
    let dcaptured = df.captures[2].as_ref().expect("cell capture");
    assert_eq!(cell_rc(dcaptured).get(), Value::str("shared"));
    assert!(!Rc::ptr_eq(&cell_rc(dcaptured), &cell_rc(&cell)));
    // The captured cell inside the captured list is the same dest cell.
    let list_cap = df.captures[3].clone().expect("list capture");
    let list_items = list_cap.list_items().expect("capture list");
    assert!(Rc::ptr_eq(&cell_rc(&list_items[0]), &cell_rc(dcaptured)));
    // Destination capture mutation does not touch the source.
    cell_rc(dcaptured).set(Value::str("changed"));
    assert_eq!(cell_rc(&cell).get(), Value::str("shared"));
}

struct RecordingNativeResolver {
    dest: Value,
    seen: RefCell<Vec<levitas_core::NativeFunctionIdentity>>,
}

impl TransferResolver for RecordingNativeResolver {
    fn resolve_native_function(
        &self,
        identity: &levitas_core::NativeFunctionIdentity,
    ) -> Result<Value, HostError> {
        self.seen.borrow_mut().push(identity.clone());
        Ok(self.dest.clone())
    }
}

#[test]
fn builtin_and_native_functions_rebind_by_identity() {
    let roots = vec![
        Value::Builtin("print".to_string()),
        Value::BuiltinRef("length"),
        Value::Builtin("print".to_string()),
    ];
    let dest = TransferSnapshot::from_roots(&roots)
        .expect("snapshot")
        .materialize_roots(&default_resolver())
        .expect("materialize");
    assert_eq!(dest[0], Value::Builtin("print".to_string()));
    assert_eq!(dest[1], Value::Builtin("length".to_string()));
    assert_eq!(dest[0], dest[2]);

    // Default native rebinding keeps module/export and source interpreter.
    let native = native_function("std.math", "idiv", 111);
    let dest_native = roundtrip(&native);
    assert_ne!(dest_native, native);
    if let Value::NativeFunction(nf) = &dest_native {
        assert_eq!(nf.module, "std.math");
        assert_eq!(nf.name, "idiv");
        assert_eq!(nf.interpreter_id, 111);
        assert_eq!(nf.arity, Arity::exact(2));
    } else { panic!("expected native function"); }

    // A resolver can supply the destination isolate's own native value;
    // aliasing of the source handle is preserved through the memo.
    let dest_value = Value::NativeFunction(Rc::new(NativeFnVal {
        module: "std.math".to_string(),
        name: "idiv".to_string(),
        arity: Arity::exact(2),
        func: dummy_native_b,
        closure: None,
        async_func: None,
        async_closure: None,
        interpreter_id: 999,
    }));
    let resolver = RecordingNativeResolver { dest: dest_value.clone(), seen: RefCell::new(Vec::new()) };
    let roots = vec![native.clone(), native];
    let snap = TransferSnapshot::from_roots(&roots).expect("snapshot");
    let dest = snap.materialize_roots(&resolver).expect("materialize");
    assert!(matches!(&dest[0], Value::NativeFunction(rc) if matches!(&dest_value, Value::NativeFunction(drc) if Rc::ptr_eq(rc, drc))));
    assert_eq!(dest[0], dest[1]);
    let seen = resolver.seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].module, "std.math");
    assert_eq!(seen[0].name, "idiv");
    assert_eq!(seen[0].source_interpreter_id, 111);
    assert_eq!(seen[0].qualified_name(), "std.math.idiv");
}

struct NamedModuleResolver {
    dest: Value,
    seen: RefCell<Vec<VmFunctionIdentity>>,
}

impl TransferResolver for NamedModuleResolver {
    fn resolve_named_module_function(
        &self,
        identity: &VmFunctionIdentity,
        _captures: &[Option<Value>],
    ) -> Result<Option<Value>, HostError> {
        self.seen.borrow_mut().push(identity.clone());
        Ok(Some(self.dest.clone()))
    }
}

#[test]
fn named_module_functions_resolve_through_the_named_hook() {
    let dest_binding = vm_function(Some("greet"), 999, 7, 999, vec![]);
    let source = vm_function(Some("greet"), 42, 7, 111, vec![Some(Value::int(5))]);
    let resolver = NamedModuleResolver { dest: dest_binding.clone(), seen: RefCell::new(Vec::new()) };
    let roots = vec![source.clone(), source];
    let snap = TransferSnapshot::from_roots(&roots).expect("snapshot");
    let dest = snap.materialize_roots(&resolver).expect("materialize");
    assert!(Rc::ptr_eq(&vm_rc(&dest[0]), &vm_rc(&dest_binding)));
    assert!(Rc::ptr_eq(&vm_rc(&dest[0]), &vm_rc(&dest[1])));
    let seen = resolver.seen.borrow();
    assert_eq!(seen.len(), 1, "named hook consulted once per snapshot node");
    assert_eq!(seen[0].proto_id, 42);
    assert_eq!(seen[0].module_id, 7);

    // Returning None (default) falls back to ordinary closure rebinding.
    let plain = roundtrip(&vm_function(Some("greet"), 42, 7, 111, vec![Some(Value::int(5))]));
    let pf = vm_rc(&plain);
    assert_eq!(pf.proto_id, 42);
    assert_eq!(pf.captures[0], Some(Value::int(5)));
}

struct MappingVmIdentityResolver;

impl TransferResolver for MappingVmIdentityResolver {
    fn vm_function_identity(&self, func: &VmFunctionVal) -> Result<VmFunctionIdentity, HostError> {
        Ok(VmFunctionIdentity {
            name: func.name.as_ref().map(|name| (**name).to_string()),
            proto_id: func.proto_id + 1000,
            module_id: func.module_id,
            module_identity: func.module_identity.as_ref().map(|identity| (**identity).to_string()),
            source_interpreter_id: func.interpreter_id,
        })
    }
}

#[test]
fn build_hooks_determine_snapshot_function_identity() {
    let source = vm_function(None, 5, 1, 9, vec![]);
    let snap = TransferSnapshot::from_value_with(&source, &MappingVmIdentityResolver).expect("snapshot");
    let saw_mapped = snap.nodes().iter().any(|node| {
        matches!(node, levitas_core::TransferNode::VmFunction { identity, .. } if identity.proto_id == 1005)
    });
    assert!(saw_mapped);
    let dest = snap.materialize_default().expect("materialize");
    assert_eq!(vm_rc(&dest).proto_id, 1005);
}

#[test]
fn channel_handles_share_one_core_by_arc_identity() {
    let ch = Value::channel(3);
    let same = ch.clone();
    let other = Value::channel(3);
    assert_eq!(ch.type_name(), "channel");
    assert_eq!(format!("{}", ch), "<channel>");
    assert_eq!(ch.repr(), "<channel>");
    assert_eq!(format!("{:?}", ch.as_channel_shared().expect("channel")), "<channel>");
    assert_eq!(ch, same);
    assert_ne!(ch, other);

    // A separately constructed wrapper around the same Arc core is the
    // same channel even though the local Rc wrappers differ.
    let shared = ch.as_channel_shared().expect("channel");
    let rematerialized = Value::Channel(Rc::new(ChannelVal::from_shared(shared.clone())));
    assert_eq!(ch, rematerialized);
    assert_ne!(rematerialized, other);
    if let (Value::Channel(a), Value::Channel(b)) = (&ch, &rematerialized) {
        assert!(!Rc::ptr_eq(a, b));
        assert!(Arc::ptr_eq(a.shared(), b.shared()));
        assert!(a.same_channel(b));
        assert_eq!(a.id, 3);
        assert_eq!(b.id, 3);
    } else { panic!("expected channels"); }
    // Clone() of the handle and containers preserve the shared core.
    let cloned = ChannelVal::from_shared(shared.clone());
    assert!(cloned.same_channel(&ChannelVal::from_shared(shared.clone())));
    let list = Value::list(vec![ch.clone()]);
    assert_eq!(list.list_items().expect("list")[0], rematerialized);
    // Map-key identity follows the Arc core.
    let map = Value::map(vec![(ch.clone(), Value::int(1))]).expect("map");
    let pairs = map.map_pairs().expect("pairs");
    assert_eq!(map_get(pairs, &rematerialized), Some(&Value::int(1)));
    assert_eq!(map_get(pairs, &other), None);
}

#[test]
fn channel_snapshot_preserves_shared_identity_across_materializations() {
    let ch = Value::channel(21);
    let shared = ch.as_channel_shared().expect("channel");
    let source = Value::list(vec![ch.clone(), ch.clone()]);
    let snap = TransferSnapshot::from_value(&source).expect("snapshot");
    // The snapshot holds exactly one strong reference to the shared core
    // and enumerates it as a channel-graph internal edge.
    let handles = snap.channel_handles();
    assert_eq!(handles.len(), 1);
    assert!(Arc::ptr_eq(&handles[0], &shared));
    assert!(snap.contains_channel(&shared));
    assert!(!snap.contains_channel(&Value::channel(21).as_channel_shared().unwrap()));

    let dest1 = snap.materialize(&default_resolver()).expect("materialize 1");
    let dest2 = snap.materialize(&default_resolver()).expect("materialize 2");
    assert_eq!(dest1, dest2);
    let items1 = dest1.list_items().expect("dest1 list");
    let items2 = dest2.list_items().expect("dest2 list");
    assert_eq!(items1[0], ch);
    assert_eq!(items1[0], items2[0]);
    // Distinct local wrappers, same shared channel.
    if let (Value::Channel(a), Value::Channel(b)) = (&items1[0], &items2[0]) {
        assert!(!Rc::ptr_eq(a, b));
        assert!(Arc::ptr_eq(a.shared(), b.shared()));
    } else { panic!("expected channels"); }
    // Aliases within one materialization share the destination handle.
    assert_eq!(items1[0], items1[1]);
}

#[test]
fn snapshot_drop_releases_its_channel_strong_reference() {
    let ch = Value::channel(31);
    let shared = ch.as_channel_shared().expect("channel");
    let before = Arc::strong_count(&shared);
    {
        let snap = TransferSnapshot::from_value(&ch).expect("snapshot");
        assert_eq!(Arc::strong_count(&shared), before + 1);
        let dest = snap.materialize_default().expect("materialize");
        assert_eq!(Arc::strong_count(&shared), before + 2);
        drop(dest);
        assert_eq!(Arc::strong_count(&shared), before + 1);
    }
    assert_eq!(Arc::strong_count(&shared), before);
}

#[test]
fn channels_nested_in_cells_closures_and_containers_are_enumerated() {
    let ch1 = Value::channel(41);
    let ch2 = Value::channel(42);
    let cell = Value::cell(Value::list(vec![ch1.clone()]));
    let closure = vm_function(None, 1, 0, 1, vec![Some(ch2.clone()), Some(cell.clone())]);
    let rect = record_type("Holder", &["ch"]);
    let rec = record_value(&rect, vec![ch1.clone()]);
    let snap = TransferSnapshot::from_roots(&[closure.clone(), rec]).expect("snapshot");
    let handles = snap.channel_handles();
    assert_eq!(handles.len(), 2);
    assert!(handles.iter().any(|h| Arc::ptr_eq(h, &ch1.as_channel_shared().unwrap())));
    assert!(handles.iter().any(|h| Arc::ptr_eq(h, &ch2.as_channel_shared().unwrap())));
    assert_eq!(snap.channels().count(), 2);

    let dest = snap.materialize_roots(&default_resolver()).expect("materialize");
    let df = vm_rc(&dest[0]);
    assert_eq!(df.captures[0], Some(ch2.clone()));
    let dcaptured_cell = cell_rc(df.captures[1].as_ref().expect("cell capture"));
    let cell_dest = dcaptured_cell.get();
    assert_eq!(cell_dest.list_items().expect("dest list")[0], ch1);
    if let Value::Record(drec) = &dest[1] {
        assert_eq!(drec.fields[0], ch1);
    } else { panic!("expected record"); }
}

#[test]
fn many_distinct_channels_enumerate_once_in_first_encounter_order() {
    const N: u64 = 512;
    let channels: Vec<Value> = (0..N).map(Value::channel).collect();
    let shared: Vec<_> = channels
        .iter()
        .map(|ch| ch.as_channel_shared().expect("channel"))
        .collect();
    let baseline: Vec<usize> = shared.iter().map(Arc::strong_count).collect();
    // Distinct channels first (in order), then aliases in reverse:
    // aliases must not append, reorder, or add edges.
    let mut items: Vec<Value> = channels.clone();
    items.extend(channels.iter().rev().cloned());
    items.push(channels[0].clone());
    let snap = TransferSnapshot::from_value(&Value::list(items)).expect("snapshot");

    let handles = snap.channel_handles();
    assert_eq!(handles.len(), N as usize);
    for (index, handle) in handles.iter().enumerate() {
        assert!(Arc::ptr_eq(handle, &shared[index]), "channel {index} out of first-encounter order");
    }
    drop(handles);
    let iterated: Vec<_> = snap.channels().collect();
    assert_eq!(iterated.len(), N as usize);
    assert!(iterated.iter().zip(&shared).all(|(handle, want)| Arc::ptr_eq(handle, want)));
    drop(iterated);

    for shared in &shared {
        assert!(snap.contains_channel(shared));
    }
    // A fresh core with the same id is a different channel.
    assert!(!snap.contains_channel(&Value::channel(0).as_channel_shared().expect("channel")));

    // The handle index holds no Arc clones of its own: exactly one
    // snapshot strong reference per distinct channel, aliases aside.
    for (index, shared) in shared.iter().enumerate() {
        assert_eq!(Arc::strong_count(shared), baseline[index] + 1, "channel {index}");
    }

    // Edge bookkeeping: exactly one internal edge per distinct
    // channel -- aliases neither double-count nor miss an edge.
    register_snapshot_internal_edges(&snap);
    for shared in &shared {
        assert_eq!(shared.internal_ref_count(), 1);
    }
    release_snapshot_internal_edges(&snap);
    for shared in &shared {
        assert_eq!(shared.internal_ref_count(), 0);
    }
}

#[test]
fn multiple_roots_preserve_order_and_cross_root_aliasing() {
    let cell = Value::cell(Value::int(0));
    let ch = Value::channel(55);
    let closure = vm_function(None, 9, 0, 4, vec![Some(cell.clone()), Some(ch.clone())]);
    let roots = vec![
        cell.clone(),
        Value::list(vec![cell.clone(), ch.clone()]),
        closure,
        ch.clone(),
        cell,
    ];
    let snap = TransferSnapshot::from_roots(&roots).expect("snapshot");
    let dest = snap.materialize_roots(&default_resolver()).expect("materialize");
    assert_eq!(snap.root_count(), 5);
    let root_cell = cell_rc(&dest[0]);
    let list_items = dest[1].list_items().expect("list root");
    assert!(Rc::ptr_eq(&cell_rc(&list_items[0]), &root_cell));
    assert!(Rc::ptr_eq(&cell_rc(&dest[4]), &root_cell));
    let df = vm_rc(&dest[2]);
    assert!(Rc::ptr_eq(&cell_rc(df.captures[0].as_ref().expect("capture")), &root_cell));
    assert_eq!(df.captures[1], Some(dest[3].clone()));
    assert_eq!(list_items[1], dest[3]);
    assert_eq!(dest[3], ch);
}

#[test]
fn unmaterialized_snapshot_drops_deterministically() {
    let cell = Value::cell(Value::None);
    cell_rc(&cell).set(Value::list(vec![cell.clone()]));
    let ch = Value::channel(66);
    let shared = ch.as_channel_shared().expect("channel");
    let before = Arc::strong_count(&shared);
    {
        let _snap = TransferSnapshot::from_roots(&[cell.clone(), ch.clone()]).expect("snapshot");
        assert!(Arc::strong_count(&shared) > before);
    }
    assert_eq!(Arc::strong_count(&shared), before);
    // Source graph untouched by building and dropping the snapshot.
    let interior = cell_rc(&cell).get();
    assert!(Rc::ptr_eq(&cell_rc(&interior.list_items().expect("list")[0]), &cell_rc(&cell)));
}

#[test]
fn empty_snapshot_has_no_roots() {
    let snap = TransferSnapshot::from_roots(&[]).expect("empty snapshot");
    assert!(snap.is_empty());
    assert_eq!(snap.materialize_roots(&default_resolver()).expect("empty materialize").len(), 0);
    let err = snap.materialize(&default_resolver()).expect_err("single materialize needs one root");
    assert_eq!(err.kind(), "value");
}

#[test]
fn task_module_and_host_rejections_are_exact_and_atomic() {
    // Tasks: root, nested container, map value/key, cell, closure, record.
    assert_rejected(&Value::task(1), TASK_MSG);
    assert_rejected(&Value::list(vec![Value::int(1), Value::task(1)]), TASK_MSG);
    assert_rejected(&Value::map(vec![(Value::str("t"), Value::task(1))]).expect("map"), TASK_MSG);
    assert_rejected(&Value::map(vec![(Value::task(1), Value::int(1))]).expect("map"), TASK_MSG);
    assert_rejected(&Value::cell(Value::task(1)), TASK_MSG);
    assert_rejected(&vm_function(None, 1, 0, 0, vec![Some(Value::task(1))]), TASK_MSG);
    let rect = record_type("R", &["f"]);
    assert_rejected(&record_value(&rect, vec![Value::task(1)]), TASK_MSG);

    // Module namespaces used as data.
    assert_rejected(&module_value(), MODULE_MSG);
    assert_rejected(&Value::list(vec![module_value()]), MODULE_MSG);
    assert_rejected(&Value::cell(module_value()), MODULE_MSG);
    assert_rejected(&vm_function(None, 1, 0, 0, vec![Some(module_value())]), MODULE_MSG);
    assert_rejected(&Value::map(vec![(Value::str("m"), module_value())]).expect("map"), MODULE_MSG);

    // Local host values (all current host values).
    assert_rejected(&host_value(), HOST_MSG);
    assert_rejected(&Value::list(vec![host_value()]), HOST_MSG);
    assert_rejected(&Value::cell(host_value()), HOST_MSG);
    assert_rejected(&vm_function(None, 1, 0, 0, vec![Some(host_value())]), HOST_MSG);
    assert_rejected(&record_value(&rect, vec![host_value()]), HOST_MSG);

    // Atomic build: a failing later root releases the channel reference
    // an earlier root put into the discarded arena and leaves sources alone.
    let ch = Value::channel(88);
    let shared = ch.as_channel_shared().expect("channel");
    let before = Arc::strong_count(&shared);
    let err = TransferSnapshot::from_roots(&[ch.clone(), Value::list(vec![Value::task(2)])])
        .expect_err("build fails");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), TASK_MSG);
    assert_eq!(Arc::strong_count(&shared), before);
    // ...and a valid transfer still works afterwards.
    assert_eq!(roundtrip(&ch), ch);
}

struct FailingNativeResolver;

impl TransferResolver for FailingNativeResolver {
    fn resolve_native_function(
        &self,
        _identity: &levitas_core::NativeFunctionIdentity,
    ) -> Result<Value, HostError> {
        Err(HostError::value("destination native unavailable"))
    }
}

struct FailingVmIdentityResolver;

impl TransferResolver for FailingVmIdentityResolver {
    fn vm_function_identity(&self, _func: &VmFunctionVal) -> Result<VmFunctionIdentity, HostError> {
        Err(HostError::host("cannot identify function"))
    }
}

#[test]
fn materialize_failures_are_atomic() {
    // Resolver failure mid-materialization returns no partial roots.
    let native = native_function("std.math", "idiv", 1);
    let cell = Value::cell(native.clone());
    let snap = TransferSnapshot::from_roots(&[cell, native]).expect("snapshot");
    let err = snap.materialize_roots(&FailingNativeResolver).expect_err("materialize fails");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), "destination native unavailable");

    // Destination map validation (NaN key) also aborts materialization.
    let raw_bad_map = Value::Map(Rc::new(MapVal::new(vec![(Value::float(f64::NAN), Value::int(1))])));
    let snap = TransferSnapshot::from_value(&raw_bad_map).expect("snapshot of raw map");
    let err = snap.materialize_default().expect_err("NaN key rejected");
    assert_eq!(err.kind(), "value");
    assert_eq!(err.message(), NAN_MAP_KEY_MESSAGE);

    // Build-hook failures propagate their HostError unchanged.
    let closure = vm_function(None, 1, 0, 0, vec![]);
    let err = TransferSnapshot::from_value_with(&closure, &FailingVmIdentityResolver)
        .expect_err("identify fails");
    assert_eq!(err.kind(), "host");
    assert_eq!(err.message(), "cannot identify function");
}

#[test]
fn errors_inside_containers_and_cells_copy_by_value() {
    let cell = Value::cell(Value::error("io", "disk gone"));
    let source = Value::list(vec![cell.clone(), Value::error("user", "thrown")]);
    let dest = roundtrip(&source);
    let items = dest.list_items().expect("dest list");
    assert_eq!(items[1], Value::error("user", "thrown"));
    assert_eq!(cell_rc(&items[0]).get(), Value::error("io", "disk gone"));
    assert_ne!(cell_rc(&items[0]).get(), Value::error("io", "other"));
}

#[test]
fn cleared_cell_snapshots_as_cell_holding_none() {
    let cell = Value::cell(Value::int(1));
    cell_rc(&cell).clear();
    let dest = roundtrip(&cell);
    assert_eq!(cell_rc(&dest).get(), Value::None);
    assert!(!Rc::ptr_eq(&cell_rc(&dest), &cell_rc(&cell)));
}