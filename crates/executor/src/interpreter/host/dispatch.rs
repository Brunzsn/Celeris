//! Host method/property/iterator dispatch and HostContext construction.

use super::*;

impl Interpreter {
    pub(crate) fn host_context(&mut self, line: usize) -> EngineHostContext<'_> {
        EngineHostContext { interp: self, line }
    }

    pub(crate) fn dispatch_host_method(&mut self, receiver: &Value, method: &str, args: &[Value], line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no method '{}'", other.type_name(), method))),
        };
        if let Value::Host(h) = receiver {
            if h.check_async_method_call_if_async(method, args.len()).map_err(|e| host_err(line, &e))? {
                // Async host method (SPEC 10.6): arity/closed checks run
                // at the call site now; the producer runs only when the
                // returned lazy task starts. Keywords were rejected by
                // the caller paths before dispatch (positional-only).
                for arg in args { self.register_cells_deep(arg); }
                // Owned copy required (#98 audit): the lazy task outlives
                // this call and runs the producer only when started, so
                // the argument slice cannot be borrowed into it.
                return Ok(self.engine_make_async_host_method_task(receiver.clone(), method.to_string(), args.to_vec(), line));
            }
        }
        let mut ctx = self.host_context(line);
        let result = host.call_method(&mut ctx, method, args).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            self.host_return_safepoint();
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

    pub(crate) fn host_property(&mut self, receiver: &Value, name: &str, line: usize) -> IResult<Value> {
        let host = match receiver {
            Value::Host(h) => h.clone(),
            other => return Err(err_kind(line, "type", format!("{} has no attribute '{}' (methods must be called)", other.type_name(), name))),
        };
        let mut ctx = self.host_context(line);
        let result = host.property(&mut ctx, name).map_err(|e| host_err(line, &e));
        if let Ok(value) = &result {
            self.register_cells_deep(value);
            self.host_return_safepoint();
        }
        result
    }

    pub(crate) fn host_iterator_step(&mut self, receiver: &Value, line: usize) -> IResult<Option<Value>> {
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
}
