use crate::error::closed;
use crate::value::serialize_to_py;
use pyo3::prelude::*;
use std::sync::{Mutex, MutexGuard};

/// A frozen projection of a document. Writing a plan never mutates it.
#[pyclass(module = "libchatbackups", name = "Plan")]
pub struct PyPlan {
    pub(crate) inner: Mutex<Option<lcb_codecs::Plan>>,
}

impl PyPlan {
    pub(crate) fn new(plan: lcb_codecs::Plan) -> Self {
        Self { inner: Mutex::new(Some(plan)) }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Option<lcb_codecs::Plan>> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn core(&self, py: Python<'_>) -> PyResult<lcb_codecs::Plan> {
        self.lock()
            .as_ref()
            .cloned()
            .ok_or_else(|| closed(py, "Plan"))
    }

    fn with<R>(&self, py: Python<'_>, visit: impl FnOnce(&lcb_codecs::Plan) -> PyResult<R>) -> PyResult<R> {
        let inner = self.lock();
        let plan = inner.as_ref().ok_or_else(|| closed(py, "Plan"))?;
        visit(plan)
    }
}

#[pymethods]
impl PyPlan {
    #[getter]
    fn format(&self, py: Python<'_>) -> PyResult<String> {
        self.with(py, |plan| Ok(plan.format().to_string()))
    }

    #[getter]
    fn counts(&self, py: Python<'_>) -> PyResult<PyObject> {
        self.with(py, |plan| serialize_to_py(py, &plan.counts))
    }

    #[getter]
    fn diagnostics(&self, py: Python<'_>) -> PyResult<PyObject> {
        self.with(py, |plan| serialize_to_py(py, &plan.diagnostics))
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
            Some(plan) => format!("<Plan format={:?}>", plan.format()),
            None => "<Plan closed>".to_string(),
        }
    }
}
