//! Python bindings for the shared LibChatBackups engine.

mod api;
mod document;
mod error;
mod options;
mod plan;
mod value;

use document::PyDocument;
use error::LibChatBackupsError;
use options::{PyParseOptions, PyWriteOptions};
use plan::PyPlan;
use pyo3::prelude::*;

#[pymodule]
fn _native(py: Python<'_>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    module.add("LibChatBackupsError", py.get_type::<LibChatBackupsError>())?;
    module.add_class::<PyDocument>()?;
    module.add_class::<PyPlan>()?;
    module.add_class::<PyWriteOptions>()?;
    module.add_class::<PyParseOptions>()?;
    api::register(module)
}
