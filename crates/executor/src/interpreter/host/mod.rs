//! Engine host-context adapter and host bridge wiring.

use super::*;

mod callbacks;
mod dispatch;

pub(crate) struct EngineHostContext<'a> {
    interp: &'a mut Interpreter,
    line: usize,
}

impl HostContext for EngineHostContext<'_> {
    fn call(&mut self, callee: &Value, args: &[Value]) -> NativeResult {
        self.interp.register_cells_deep(callee);
        for arg in args {
            self.interp.register_cells_deep(arg);
        }
        let result = self.interp.call_value_slice(callee, args, self.line).map_err(|e| HostError::from(e));
        if let Ok(value) = &result {
            self.interp.register_cells_deep(value);
            self.interp.host_return_safepoint();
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
            self.interp.host_return_safepoint();
        }
        result
    }
    fn register_cell(&mut self, cell: &Value) {
        self.interp.register_cell_value(cell);
    }
    fn task_spawn(&mut self, task: &Value) -> NativeResult {
        self.interp.engine_task_spawn(task)
    }
    fn task_yield_now(&mut self) -> NativeResult {
        Ok(self.interp.engine_task_yield_now())
    }
    fn check_cancelled(&mut self) -> Result<(), HostError> {
        self.interp.engine_check_cancelled()
    }
    fn task_cancel(&mut self, task: &Value) -> NativeResult {
        self.interp.engine_task_cancel(task)
    }
    fn task_scope(&mut self, callable: &Value, args: &[Value], shielded: bool) -> NativeResult {
        self.interp.engine_task_scope(callable, args, shielded)
    }
    fn isolate_spawn(&mut self, callable: &Value, args: &[Value]) -> NativeResult {
        self.interp.engine_isolate_spawn(callable, args)
    }
    fn channel_new(&mut self, capacity: usize) -> NativeResult {
        Ok(self.interp.engine_channel_new(capacity))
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
    fn write_stderr(&mut self, text: &str) -> Result<(), HostError> {
        self.interp.stdio.write_stderr(text).map_err(|e| HostError::io(e.to_string()))
    }
    fn flush_stderr(&mut self) -> Result<(), HostError> {
        self.interp.stdio.flush_stderr().map_err(|e| HostError::io(e.to_string()))
    }
    fn read_line(&mut self, buf: &mut String) -> Result<usize, HostError> {
        self.interp.stdio.read_line(buf).map_err(|e| HostError::io(e.to_string()))
    }
}
