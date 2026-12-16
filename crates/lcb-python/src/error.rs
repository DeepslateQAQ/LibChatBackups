use crate::value::value_to_py;
use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use serde_json::Value;

// The class is re-exported from the package root; `module` only controls the
// displayed module name, not where the class is registered.
create_exception!(libchatbackups, LibChatBackupsError, PyException);

pub(crate) fn closed(py: Python<'_>, kind: &str) -> PyErr {
    from_core(py, lcb_codecs::Error::new("handle.closed", format!("This {kind} handle has been closed")))
}

pub(crate) fn from_core(py: Python<'_>, error: lcb_codecs::Error) -> PyErr {
    let message = if error.message.is_empty() { error.code.clone() } else { error.message };
    let err = LibChatBackupsError::new_err(message.clone());
    let value = err.value(py);
    let _ = value.setattr("code", error.code);
    let _ = value.setattr("message", message.clone());
    let diagnostics = serde_json::to_value(&error.diagnostics).unwrap_or(Value::Array(Vec::new()));
    if let Ok(report) = value_to_py(py, &diagnostics) {
        let _ = value.setattr("diagnostics", report);
    }
    err
}

pub(crate) fn invalid_edits(py: Python<'_>) -> PyErr {
    from_core(py, lcb_codecs::Error::new("edit.invalid", "The edit batch is not valid"))
}
