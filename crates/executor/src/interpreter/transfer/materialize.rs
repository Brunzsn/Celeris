//! Destination materialization of prepared module-environment transfers.

use super::*;

impl PreparedModuleTransfer {
    /// Materialize into `dest`. `dest` must share the source compiled
    /// program (see `Interpreter::share_compiled_program_from`) and
    /// have the same native module descriptors registered (the child
    /// factory/configuration responsibility). On error `dest` may hold
    /// partially allocated environments and must be discarded.
    pub fn materialize_into(mut self, dest: &mut Interpreter) -> Result<MaterializedModuleTransfer, HostError> {
        let has_vm_function = self
            .snapshot
            .nodes()
            .iter()
            .any(|n| matches!(n, TransferNode::VmFunction { .. }));
        if has_vm_function && dest.vm_protos.len() != self.proto_count {
            return Err(HostError::host(format!(
                "destination interpreter does not share the source compiled program ({} protos, expected {})",
                dest.vm_protos.len(),
                self.proto_count
            )));
        }
        if !dest.vm_protos.is_empty() && dest.vm_protos.len() != self.proto_count {
            return Err(HostError::host(format!(
                "destination interpreter has an incompatible compiled program ({} protos, expected {})",
                dest.vm_protos.len(),
                self.proto_count
            )));
        }
        for entry in &self.modules {
            if dest.loader.module_cache.contains_key(&entry.identity) {
                return Err(HostError::host(format!(
                    "destination interpreter already contains module '{}'",
                    entry.display
                )));
            }
        }

        // Allocate destination environments first so every copied
        // function can be rebound to its destination module id.
        let mut module_map: HashMap<usize, usize> = HashMap::new();
        for entry in &self.modules {
            let dest_id = dest.loader.modules.len();
            let mut env = ModuleEnv::new(entry.display.clone(), Rc::from(entry.identity.as_str()), entry.canonical.clone());
            for name in &entry.global_names {
                env.ensure_global_slot(name);
            }
            dest.loader.modules.push(env);
            dest.loader.module_cache.insert(entry.identity.clone(), dest_id);
            module_map.insert(entry.source_id, dest_id);
        }

        // Freshly initialize each referenced native module in the
        // destination (one instance per destination interpreter).
        let mut native_map: HashMap<String, usize> = HashMap::new();
        let mut native_exports: HashMap<String, HashMap<String, Value>> = HashMap::new();
        for name in &self.native_modules {
            let dest_id = dest.ensure_native_module(name)?;
            native_map.insert(name.clone(), dest_id);
            native_exports.insert(name.clone(), dest.loader.modules[dest_id].exports.clone());
        }

        let dest_interpreter_id = dest.id;
        let values = {
            let resolver = DestResolver {
                dest_interpreter_id,
                module_map: module_map.clone(),
                env_bound: &self.env_bound,
                native_exports,
                canonical: RefCell::new(HashMap::new()),
            };
            self.snapshot.materialize_roots(&resolver)?
        };

        // Fill globals, frozen exports, and symbolic import wiring.
        let mut namespaces: HashMap<usize, Value> = HashMap::new();
        let mut displays: Vec<(usize, String)> = Vec::new();
        for entry in &self.modules {
            let dest_id = module_map[&entry.source_id];
            displays.push((entry.source_id, entry.display.clone()));
            let mut slots: Vec<Option<Value>> = Vec::with_capacity(entry.global_roots.len());
            for root in &entry.global_roots {
                slots.push(root.map(|r| values[r].clone()));
            }
            dest.loader.modules[dest_id].global_slots = slots;
            if entry.source_initialized {
                let mut exports: HashMap<String, Value> = HashMap::new();
                for (name, root) in &entry.export_roots {
                    exports.insert(name.clone(), values[*root].clone());
                }
                dest.loader.modules[dest_id].exports = exports;
            } else {
                // Source module had not frozen exports yet (e.g. an
                // entry module spawning mid-execution): freeze the
                // destination copy from its copied globals, exactly
                // the snapshot a completed initialization would take.
                let env = &dest.loader.modules[dest_id];
                let mut exports: HashMap<String, Value> = HashMap::new();
                for (idx, name) in entry.global_names.iter().enumerate() {
                    if !name.starts_with('_') {
                        if let Some(Some(value)) = env.global_slots.get(idx) {
                            exports.insert(name.clone(), value.clone());
                        }
                    }
                }
                dest.loader.modules[dest_id].exports = exports;
            }
        }
        // Second pass: symbolic import wiring, now that every
        // destination dependency's exports are in place.
        for entry in &self.modules {
            let dest_id = module_map[&entry.source_id];
            for imp in &entry.imports {
                let (value, dep_dest_id) = if let Some(native_name) = &imp.native_name {
                    let nid = native_map.get(native_name).copied().ok_or_else(|| {
                        HostError::host(format!("native module '{}' was not materialized in the destination", native_name))
                    })?;
                    let v = match &imp.export {
                        None => dest.namespace_value(nid),
                        Some(export) => dest.loader.modules[nid].exports.get(export).cloned().ok_or_else(|| {
                            HostError::host(format!("native module '{}' has no export '{}' in the destination isolate", native_name, export))
                        })?,
                    };
                    (v, nid)
                } else {
                    let did = module_map.get(&imp.dep).copied().ok_or_else(|| {
                        HostError::host("imported module is missing from the transfer graph")
                    })?;
                    let v = match &imp.export {
                        None => dest.namespace_value(did),
                        Some(export) => dest.loader.modules[did].exports.get(export).cloned().ok_or_else(|| {
                            HostError::host(format!("module holding binding '{}' has no export '{}' in the destination isolate", imp.binding, export))
                        })?,
                    };
                    (v, did)
                };
                dest.loader.modules[dest_id].imports.insert(imp.binding.clone(), value);
                // Preserve symbolic sources in the destination so a
                // nested spawn from this isolate can re-transfer the
                // same module graph (SPEC 10.7 nested isolates).
                dest.loader.modules[dest_id]
                    .import_sources
                    .insert(imp.binding.clone(), (dep_dest_id, imp.export.clone()));
            }
            dest.loader.modules[dest_id].initialized = true;
            namespaces.insert(entry.source_id, dest.namespace_value(dest_id));
        }

        let callable = values[self.callable_root].clone();
        let args: Vec<Value> = self.arg_roots.iter().map(|r| values[*r].clone()).collect();
        // Destination adoption (SPEC 10.7): materialized channel
        // wrappers were never charged by a producer, so the charged
        // deep path charges each new wrapper one external reference
        // in the destination isolate, released when it dies there.
        // If this transfer was handed across a spawn thread, its
        // snapshot's internal channel edges are released after the
        // external charges land (and by Drop on any error path).
        // One batch adoption across every root of this
        // materialization (globals, exports, callable, args), in
        // the same order as before: a single seen set means aliased
        // roots sharing a large graph are scanned once, not once
        // per root (#61). callable/args are clones of values
        // entries, so rooting through values covers them too.
        let mut root_indices: Vec<usize> = Vec::new();
        for entry in &self.modules {
            root_indices.extend(entry.global_roots.iter().flatten().copied());
            root_indices.extend(entry.export_roots.iter().map(|(_, r)| *r));
        }
        root_indices.push(self.callable_root);
        root_indices.extend(self.arg_roots.iter().copied());
        let roots: Vec<&Value> = root_indices.iter().map(|r| &values[*r]).collect();
        dest.adopt_values_deep_roots(&roots);
        self.release_channel_edges();

        Ok(MaterializedModuleTransfer {
            callable,
            args,
            module_map,
            native_map,
            namespaces,
            displays,
        })
    }
}
