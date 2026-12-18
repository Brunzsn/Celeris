//! Reachable module/value graph walk for module-environment transfers.

use super::*;

pub(crate) struct WalkState {
    pub(crate) included: BTreeSet<usize>,
    pub(crate) module_stack: Vec<usize>,
    pub(crate) natives: BTreeSet<String>,
    pub(crate) visited: HashSet<usize>,
}

pub(crate) fn queue_module(st: &mut WalkState, id: usize) {
    if st.included.insert(id) {
        st.module_stack.push(id);
    }
}

pub(crate) fn is_native_module(interp: &Interpreter, id: usize) -> bool {
    interp
        .loader.modules
        .get(id)
        .map(|env| env.identity.starts_with("native:"))
        .unwrap_or(false)
}

pub(crate) fn walk_value(interp: &Interpreter, st: &mut WalkState, value: &Value) -> Result<(), HostError> {
    match value {
        Value::VmFunction(func) => {
            // A foreign function indexes another interpreter's proto
            // and module tables; its ids are meaningless here (the
            // same ownership rule as calling one, SPEC 10.6).
            if func.interpreter_id != interp.id {
                return Err(HostError::host("cannot transfer function from a different interpreter"));
            }
            let ptr = Rc::as_ptr(func) as usize;
            if !st.visited.insert(ptr) {
                return Ok(());
            }
            if func.module_id >= interp.loader.modules.len() {
                return Err(HostError::host(format!(
                    "function refers to unknown module {}",
                    func.module_id
                )));
            }
            if is_native_module(interp, func.module_id) {
                st.natives.insert(interp.loader.modules[func.module_id].display.clone());
            } else {
                queue_module(st, func.module_id);
            }
            let captures: Vec<Option<Value>> = func.captures.iter().cloned().collect();
            for capture in captures.iter().flatten() {
                walk_value(interp, st, capture)?;
            }
            Ok(())
        }
        Value::NativeFunction(func) => {
            st.natives.insert(func.module.clone());
            Ok(())
        }
        Value::List(items) => {
            if !st.visited.insert(Rc::as_ptr(items) as usize) {
                return Ok(());
            }
            let items: Vec<Value> = items.iter().cloned().collect();
            for item in &items {
                walk_value(interp, st, item)?;
            }
            Ok(())
        }
        Value::Map(pairs) => {
            if !st.visited.insert(Rc::as_ptr(pairs) as usize) {
                return Ok(());
            }
            let pairs: Vec<(Value, Value)> = pairs.iter().cloned().collect();
            for (key, val) in &pairs {
                walk_value(interp, st, key)?;
                walk_value(interp, st, val)?;
            }
            Ok(())
        }
        Value::Record(rec) => {
            if !st.visited.insert(Rc::as_ptr(rec) as usize) {
                return Ok(());
            }
            let fields: Vec<Value> = rec.fields.clone();
            for field in &fields {
                walk_value(interp, st, field)?;
            }
            Ok(())
        }
        Value::EnumValue(ev) => {
            if !st.visited.insert(Rc::as_ptr(ev) as usize) {
                return Ok(());
            }
            let fields: Vec<Value> = ev.iter_fields().map(|(_, v)| v.clone()).collect();
            for field in &fields {
                walk_value(interp, st, field)?;
            }
            Ok(())
        }
        Value::Cell(cell) => {
            if !st.visited.insert(Rc::as_ptr(cell) as usize) {
                return Ok(());
            }
            let interior = cell.get();
            walk_value(interp, st, &interior)
        }
        // Module namespaces as data, tasks, host values, channels and
        // scalars contribute no module to the closure. Non-transferable
        // leaves are rejected later by the snapshot builder (exact SPEC
        // messages); channels transfer as shared handles.
        _ => Ok(()),
    }
}

pub(crate) fn process_module(interp: &Interpreter, st: &mut WalkState, id: usize) -> Result<(), HostError> {
    let env = interp.loader.modules.get(id).ok_or_else(|| {
        HostError::host(format!("transfer closure refers to unknown module {}", id))
    })?;
    if env.identity.starts_with("native:") {
        st.natives.insert(env.display.clone());
        return Ok(());
    }
    for slot in &env.global_slots {
        if let Some(value) = slot {
            walk_value(interp, st, value)?;
        }
    }
    for value in env.exports.values() {
        walk_value(interp, st, value)?;
    }
    for value in env.imports.values() {
        walk_value(interp, st, value)?;
    }
    // Import closure: every user module this module imports is
    // included, whether or not any reachable function uses it.
    let sources: Vec<(usize, Option<String>)> =
        env.import_sources.values().cloned().collect();
    for (dep, _) in sources {
        let dep_env = interp.loader.modules.get(dep).ok_or_else(|| {
            HostError::host(format!("module '{}' imports unknown module {}", env.display, dep))
        })?;
        if dep_env.identity.starts_with("native:") {
            st.natives.insert(dep_env.display.clone());
        } else {
            queue_module(st, dep);
        }
    }
    Ok(())
}
