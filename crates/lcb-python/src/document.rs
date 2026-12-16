use crate::error::{closed, from_core, invalid_edits};
use crate::value::{py_to_value, serialize_to_py};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde_json::Value;
use std::sync::{Mutex, MutexGuard};

/// A parsed backup. Methods copy records out; editing is applied by identity.
#[pyclass(module = "libchatbackups", name = "Document")]
pub struct PyDocument {
    pub(crate) inner: Mutex<Option<lcb_codecs::Document>>,
}

impl PyDocument {
    pub(crate) fn new(document: lcb_codecs::Document) -> Self {
        Self { inner: Mutex::new(Some(document)) }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Option<lcb_codecs::Document>> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn with<R>(
        &self,
        py: Python<'_>,
        visit: impl FnOnce(&lcb_codecs::Document) -> PyResult<R>,
    ) -> PyResult<R> {
        let inner = self.lock();
        let document = inner.as_ref().ok_or_else(|| closed(py, "Document"))?;
        visit(document)
    }
}

#[pymethods]
impl PyDocument {
    #[getter]
    fn format(&self, py: Python<'_>) -> PyResult<String> {
        self.with(py, |document| Ok(document.format.clone()))
    }

    #[getter]
    fn diagnostics(&self, py: Python<'_>) -> PyResult<PyObject> {
        self.with(py, |document| serialize_to_py(py, &document.diagnostics))
    }

    #[pyo3(signature = (kind, offset = 0, limit = 100))]
    fn list(&self, py: Python<'_>, kind: &str, offset: usize, limit: usize) -> PyResult<Vec<PyObject>> {
        let records = self.with(py, |document| document.list(kind, offset, limit).map_err(|error| from_core(py, error)))?;
        records.iter().map(|record| serialize_to_py(py, record)).collect()
    }

    fn get(&self, py: Python<'_>, kind: &str, id: &str) -> PyResult<PyObject> {
        let record = self.with(py, |document| document.get(kind, id).map_err(|error| from_core(py, error)))?;
        serialize_to_py(py, &record)
    }

    #[pyo3(signature = (id, offset = 0, length = None))]
    fn read_asset(&self, py: Python<'_>, id: &str, offset: u64, length: Option<usize>) -> PyResult<PyObject> {
        let bytes = self.with(py, |document| {
            document
                .read_asset(id, offset, length.unwrap_or(usize::MAX))
                .map_err(|error| from_core(py, error))
        })?;
        Ok(PyBytes::new(py, &bytes).into_any().unbind())
    }

    fn apply(&self, py: Python<'_>, edits: &Bound<'_, PyAny>) -> PyResult<()> {
        let payload = py_to_value(edits)?;
        let payload = if payload.is_object() { Value::Array(vec![payload]) } else { payload };
        let edits: Vec<lcb_codecs::Edit> =
            serde_json::from_value(payload).map_err(|_| invalid_edits(py))?;
        let mut inner = self.lock();
        let document = inner.as_mut().ok_or_else(|| closed(py, "Document"))?;
        document.apply(edits).map_err(|error| from_core(py, error))
    }

    fn close(&self) {
        self.lock().take();
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        _ty: Option<&Bound<'_, PyAny>>,
        _value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }

    fn __repr__(&self) -> String {
        match self.lock().as_ref() {
            Some(document) => format!("<Document format={:?}>", document.format),
            None => "<Document closed>".to_string(),
        }
    }
}
