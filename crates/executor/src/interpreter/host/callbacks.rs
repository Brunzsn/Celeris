//! Host callback creation and invocation bridge.

use super::*;

impl Interpreter {
    pub(crate) fn make_callback(&mut self, callee: &Value) -> Callback {
        self.register_cells_deep(callee);
        let id = self.next_callback_id;
        self.next_callback_id += 1;
        self.callback_scope.borrow_mut().insert(id, callee.clone());
        Callback::scope_owned(Rc::downgrade(&self.callback_scope), self.id, id)
    }

    pub(crate) fn invoke_callback(&mut self, callback: &Callback, args: &[Value], line: usize) -> IResult<Value> {
        if callback.interpreter_id() != self.id {
            return Err(err_kind(line, "host", "callback belongs to a different interpreter"));
        }
        if let Err(e) = callback.check_origin_thread() {
            return Err(host_err(line, &e));
        }
        for arg in args {
            self.register_cells_deep(arg);
        }
        let callee = callback.resolve().map_err(|e| host_err(line, &e))?;
        self.call_value_slice(&callee, args, line)
    }
}
