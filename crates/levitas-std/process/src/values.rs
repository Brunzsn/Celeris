//! Process status/result record construction and exit-status helpers.

use super::*;
use levitas_core::value::RecordTypeVal;

thread_local! {
    static PROCESS_RESULT_TYPE: Rc<RecordTypeVal> = Rc::new(RecordTypeVal::new(
        "ProcessResult",
        ["exit_code", "signal", "success", "timed_out", "stdout", "stderr"]
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
    ));
    static PROCESS_STATUS_TYPE: Rc<RecordTypeVal> = Rc::new(RecordTypeVal::new(
        "ProcessStatus",
        ["exit_code", "signal", "success", "timed_out"]
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
    ));
}

#[derive(Clone)]
pub(crate) struct ProcessStatusData {
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) success: bool,
    pub(crate) timed_out: bool,
}

pub(crate) struct ProcessResultData {
    pub(crate) status: ProcessStatusData,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) fn optional_int_value(value: Option<i32>) -> Value {
    match value {
        Some(n) => Value::int(i64::from(n)),
        None => Value::None,
    }
}

pub(crate) fn process_status_value(status: &ProcessStatusData) -> Value {
    PROCESS_STATUS_TYPE.with(|typ| {
        Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![
                optional_int_value(status.exit_code),
                optional_int_value(status.signal),
                Value::Bool(status.success),
                Value::Bool(status.timed_out),
            ],
        }))
    })
}

pub(crate) fn process_result_value(result: &ProcessResultData) -> Value {
    PROCESS_RESULT_TYPE.with(|typ| {
        Value::Record(Rc::new(RecordVal {
            typ: typ.clone(),
            fields: vec![
                optional_int_value(result.status.exit_code),
                optional_int_value(result.status.signal),
                Value::Bool(result.status.success),
                Value::Bool(result.status.timed_out),
                Value::bytes(result.stdout.clone()),
                Value::bytes(result.stderr.clone()),
            ],
        }))
    })
}

pub(crate) fn status_from_exit(status: &ExitStatus, timed_out: bool) -> ProcessStatusData {
    let mut exit_code = status.code();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let mut success = status.success();
    if timed_out {
        // A timed-out wait always kills the child; normalize the status so
        // scripts do not depend on the platform's artificial kill exit code.
        exit_code = None;
        success = false;
    }
    ProcessStatusData {
        exit_code,
        signal,
        success,
        timed_out,
    }
}

pub(crate) fn check_failure(
    status: &ProcessStatusData,
    label: &str,
    timeout_ms: Option<u64>,
) -> Result<(), HostError> {
    if status.success {
        return Ok(());
    }
    let message = if status.timed_out {
        format!(
            "{} timed out after {} ms",
            label,
            timeout_ms.unwrap_or(0)
        )
    } else if let Some(code) = status.exit_code {
        format!("{} exited with status {}", label, code)
    } else if let Some(signal) = status.signal {
        format!("{} terminated by signal {}", label, signal)
    } else {
        format!("{} failed without an exit status", label)
    };
    Err(HostError::new("process", message))
}
