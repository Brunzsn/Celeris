//! Public-API regression tests for the map hash side-index (#148):
//! at 64/256/1024 entries every maintained operation (get, position,
//! insert-new, replace, remove, clear, string-key dot access) must
//! agree exactly with the linear free-function scans over the
//! ordered pairs, insertion order must be preserved, and a COW
//! alias must never observe another alias's mutations. The private
//! index-state transitions and retained-entry counts are covered by
//! the unit tests in value.rs.

use levitas_core::value::{map_get, map_get_str, map_position, MapVal};
use levitas_core::Value;
use std::rc::Rc;

fn int_map(n: i64) -> Value {
    Value::map((0..n).map(|i| (Value::int(i), Value::int(i * 10))).collect())
        .expect("distinct int keys")
}

fn assert_matches_linear(m: &Value, key: &Value) {
    let pairs = m.map_pairs().expect("map");
    assert_eq!(m.map_get(key), map_get(pairs, key), "get parity for {}", key.repr());
    assert_eq!(
        m.map_position(key),
        map_position(pairs, key),
        "position parity for {}",
        key.repr()
    );
}

#[test]
fn large_int_map_lookup_parity_at_scale() {
    for n in [64i64, 256, 1024] {
        let m = int_map(n);
        // First, middle, last and absent keys, in int and float
        // spellings (integral floats are the same key as ints).
        for key in [
            Value::int(0),
            Value::int(n / 2),
            Value::int(n - 1),
            Value::int(n),
            Value::int(-1),
            Value::float((n - 1) as f64),
            Value::float(0.5),
            Value::str("0"),
            Value::Bool(true),
            Value::None,
        ] {
            assert_matches_linear(&m, &key);
        }
        assert_eq!(m.map_get(&Value::int(n - 1)), Some(&Value::int((n - 1) * 10)));
        assert_eq!(m.map_get(&Value::int(n)), None);
        // Order is the construction order.
        let keys: Vec<i64> = m
            .map_pairs()
            .expect("map")
            .iter()
            .map(|(k, _)| match k {
                Value::Number(levitas_core::Number::Int(i)) => *i,
                other => panic!("unexpected key {other:?}"),
            })
            .collect();
        assert_eq!(keys, (0..n).collect::<Vec<_>>());
    }
}

#[test]
fn large_map_insert_replace_remove_clear() {
    let mut m = int_map(256);
    // Replace existing: same position, same length.
    m.map_insert(Value::float(255.0), Value::str("last")).unwrap();
    assert_eq!(m.map_pairs().expect("map").len(), 256);
    assert_eq!(m.map_position(&Value::int(255)), Some(255));
    assert_eq!(m.map_get(&Value::int(255)), Some(&Value::str("last")));
    // Append new at the end.
    m.map_insert(Value::int(10000), Value::int(7)).unwrap();
    assert_eq!(m.map_position(&Value::int(10000)), Some(256));
    // Remove first/middle/last/absent; order of survivors intact.
    assert_eq!(m.map_remove(&Value::int(0)).unwrap(), Some(Value::int(0)));
    assert_eq!(m.map_position(&Value::int(1)), Some(0));
    assert_eq!(m.map_remove(&Value::int(128)).unwrap(), Some(Value::int(1280)));
    assert_eq!(m.map_remove(&Value::int(10000)).unwrap(), Some(Value::int(7)));
    assert_eq!(m.map_remove(&Value::int(10000)).unwrap(), None);
    assert_eq!(m.map_pairs().expect("map").len(), 254);
    for key in [0, 1, 127, 129, 255] {
        assert_matches_linear(&m, &Value::int(key));
    }
    // Non-map receivers error with the make_map_mut* message shape.
    let mut not_map = Value::int(1);
    assert_eq!(not_map.map_insert(Value::int(1), Value::int(2)), Err("expected map, got number".to_string()));
    assert_eq!(not_map.map_remove(&Value::int(1)), Err("expected map, got number".to_string()));
    assert_eq!(not_map.map_clear(), Err("expected map, got number".to_string()));
    assert_eq!(not_map.map_get(&Value::int(1)), None);
    // Clear and recreate on the same value.
    m.map_clear().unwrap();
    assert!(m.map_pairs().expect("map").is_empty());
    assert_eq!(m.map_get(&Value::int(1)), None);
    m.map_insert(Value::str("fresh"), Value::int(1)).unwrap();
    assert_eq!(m.map_get_str("fresh"), Some(&Value::int(1)));
}

#[test]
fn large_string_map_dot_access_parity() {
    let mut m = Value::map(
        (0..256)
            .map(|i| (Value::str_owned(format!("key{i}")), Value::int(i)))
            .collect(),
    )
    .expect("string keys");
    for name in ["key0", "key128", "key255", "key256", "missing", ""] {
        let pairs = m.map_pairs().expect("map");
        assert_eq!(m.map_get_str(name), map_get_str(pairs, name), "dot parity for {name:?}");
        assert_eq!(
            m.map_position_str(name),
            map_position(pairs, &Value::str(name)),
            "dot position parity for {name:?}"
        );
    }
    // Dot-style set of an existing key keeps position; a new key
    // appends; a non-string key named like a dot never matches.
    m.map_insert_str("key255", Value::str("tail")).unwrap();
    assert_eq!(m.map_pairs().expect("map").len(), 256);
    assert_eq!(m.map_position_str("key255"), Some(255));
    m.map_insert_str("newtail", Value::int(1)).unwrap();
    assert_eq!(m.map_position_str("newtail"), Some(256));
    m.map_insert(Value::int(255), Value::int(255)).unwrap();
    assert_eq!(m.map_get_str("key255"), Some(&Value::str("tail")));
    assert_eq!(m.map_get(&Value::int(255)), Some(&Value::int(255)));
}

#[test]
fn duplicate_keys_first_semantics_at_scale() {
    // Raw pairs bypassing the folding constructor are the only way
    // duplicates exist; lookups must keep first-match semantics and
    // inserts must replace the first entry (retaining its key).
    let mut pairs: Vec<(Value, Value)> = (0..100)
        .map(|i| (Value::str_owned(format!("pad{i}")), Value::int(i)))
        .collect();
    pairs.push((Value::str("dup"), Value::str("first")));
    pairs.push((Value::str("tail"), Value::int(0)));
    pairs.push((Value::str("dup"), Value::str("second")));
    let mut m = Value::Map(Rc::new(MapVal::new(pairs)));
    assert_eq!(m.map_get_str("dup"), Some(&Value::str("first")));
    assert_eq!(m.map_position(&Value::str("dup")), Some(100));
    m.map_insert_str("dup", Value::str("replaced")).unwrap();
    let built = m.map_pairs().expect("map");
    assert_eq!(built.len(), 103);
    assert_eq!(built[100], (Value::str("dup"), Value::str("replaced")));
    assert_eq!(built[102].1, Value::str("second"), "shadowed entry untouched");
    assert_eq!(m.map_get(&Value::str("dup")), Some(&Value::str("replaced")));
    // Removing the first duplicate exposes the shadowed second one
    // at its shifted position (linear-scan semantics).
    assert_eq!(m.map_remove(&Value::str("dup")).unwrap(), Some(Value::str("replaced")));
    assert_eq!(m.map_get(&Value::str("dup")), Some(&Value::str("second")));
    assert_eq!(m.map_position(&Value::str("dup")), Some(101));
}

#[test]
fn cow_shared_mutation_isolation_at_scale() {
    let base = int_map(256);
    assert!(base.map_get(&Value::int(255)).is_some(), "build base index");
    let mut alias = base.clone();
    // Every mutation flavour on the alias; base must be untouched.
    alias.map_insert(Value::int(255), Value::str("alias-tail")).unwrap();
    alias.map_insert(Value::int(9999), Value::int(1)).unwrap();
    assert_eq!(alias.map_remove(&Value::int(0)).unwrap(), Some(Value::int(0)));
    alias.map_insert_str("alias-only", Value::Bool(true)).unwrap();
    assert_eq!(base.map_pairs().expect("map").len(), 256);
    assert_eq!(base.map_get(&Value::int(255)), Some(&Value::int(2550)));
    assert_eq!(base.map_get(&Value::int(9999)), None);
    assert_eq!(base.map_get_str("alias-only"), None);
    assert_eq!(base.map_position(&Value::int(0)), Some(0));
    assert_eq!(alias.map_get(&Value::int(255)), Some(&Value::str("alias-tail")));
    assert_eq!(alias.map_position(&Value::int(1)), Some(0));
    assert_eq!(alias.map_get_str("alias-only"), Some(&Value::Bool(true)));
    // Clearing the alias likewise leaves base intact.
    alias.map_clear().unwrap();
    assert_eq!(base.map_pairs().expect("map").len(), 256);
    assert_eq!(base.map_get(&Value::int(128)), Some(&Value::int(1280)));
}

#[test]
fn large_map_equality_and_order() {
    let a = int_map(300);
    let reversed: Vec<(Value, Value)> =
        a.map_pairs().expect("map").iter().rev().cloned().collect();
    let b = Value::map(reversed).expect("valid");
    assert_eq!(a, b, "map equality is order-insensitive at scale");
    // Building/using the index does not change equality or order.
    assert!(a.map_get(&Value::int(299)).is_some());
    assert_eq!(a, b);
    assert_eq!(a.map_pairs().expect("map")[0].0, Value::int(0));
    let mut different = int_map(300);
    different.map_insert(Value::int(299), Value::int(-1)).unwrap();
    assert_ne!(a, different);
    let shorter = int_map(299);
    assert_ne!(a, shorter);
}
