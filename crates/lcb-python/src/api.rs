use crate::document::PyDocument;
use crate::error::{closed, from_core};
use crate::options::{PyParseOptions, PyWriteOptions};
use crate::plan::PyPlan;
use crate::value::{bytes_from_py, serialize_to_py};
use lcb_codecs::Output;
use pyo3::exceptions::{PyIOError, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{
    PyAnyMethods, PyBool, PyByteArray, PyByteArrayMethods, PyBytes, PyDict, PyInt, PyList,
    PySequence, PyString, PyTuple,
};
use std::ffi::OsString;
use std::path::PathBuf;

fn input_from_py(source: &Bound<'_, PyAny>, name: Option<String>) -> PyResult<lcb_codecs::Input> {
    if let Ok(bytes) = source.downcast::<PyBytes>() {
        return Ok(lcb_codecs::Input::Bytes {
            name: name.unwrap_or_else(|| "input".to_string()),
            bytes: bytes.as_bytes().to_vec(),
        });
    }
    if let Ok(bytes) = source.downcast::<PyByteArray>() {
        return Ok(lcb_codecs::Input::Bytes {
            name: name.unwrap_or_else(|| "input".to_string()),
            bytes: bytes.to_vec(),
        });
    }
    if source.is_instance_of::<PyString>() || source.hasattr("__fspath__")? {
        let path: PathBuf = source.extract()?;
        return Ok(lcb_codecs::Input::Path(path));
    }
    if source.downcast::<PySequence>().is_ok() {
        return files_from_pairs(source);
    }
    Err(PyTypeError::new_err(
        "source must be a path-like object, bytes, or a list of (name, bytes) pairs",
    ))
}

fn files_from_pairs(source: &Bound<'_, PyAny>) -> PyResult<lcb_codecs::Input> {
    let mut files = Vec::new();
    for item in source.try_iter()? {
        let item = item?;
        let pair = if let Ok(tuple) = item.downcast::<PyTuple>() {
            tuple.clone().into_any()
        } else if let Ok(list) = item.downcast::<PyList>() {
            list.clone().into_any()
        } else {
            return Err(PyTypeError::new_err("Each source entry must be a (name, bytes) pair"));
        };
        if pair.len()? != 2 {
            return Err(PyTypeError::new_err("Each source entry must be a (name, bytes) pair"));
        }
        let name: String = pair
            .get_item(0)?
            .extract()
            .map_err(|_| PyTypeError::new_err("Source entry names must be strings"))?;
        let bytes = bytes_from_py(&pair.get_item(1)?)?;
        files.push((name, bytes));
    }
    if files.is_empty() {
        return Err(PyValueError::new_err("The source file list is empty"));
    }
    Ok(lcb_codecs::Input::Files(files))
}

fn destination_from_py<'a, 'py>(
    output: Option<&'a Bound<'py, PyAny>>,
    force: bool,
) -> PyResult<(Output, Option<&'a Bound<'py, PyAny>>)> {
    let Some(output) = output else { return Ok((Output::Bytes, None)) };
    if output.is_instance_of::<PyString>() || output.hasattr("__fspath__")? {
        return Ok((Output::Path { path: output.extract()?, force }, None));
    }
    if output.is_callable() || output.hasattr("write")? {
        return Ok((Output::Bytes, Some(output)));
    }
    Err(PyTypeError::new_err("output must be None, a path-like object, or a bytes writer"))
}

fn write_result(
    py: Python<'_>,
    result: lcb_codecs::WriteResult,
    writer: Option<&Bound<'_, PyAny>>,
) -> PyResult<PyObject> {
    let dict = PyDict::new(py);
    dict.set_item("counts", serialize_to_py(py, &result.counts)?)?;
    dict.set_item("diagnostics", serialize_to_py(py, &result.diagnostics)?)?;
    if let Some(bytes) = result.bytes {
        let payload = PyBytes::new(py, &bytes);
        drop(bytes);
        if let Some(writer) = writer {
            feed_writer(writer, &payload)?;
        }
        dict.set_item("bytes", payload)?;
    } else if let Some(path) = result.path {
        dict.set_item("path", path.as_os_str())?;
    } else {
        return Err(PyRuntimeError::new_err("The writer returned no result"));
    }
    Ok(dict.into_any().unbind())
}

fn feed_writer(writer: &Bound<'_, PyAny>, payload: &Bound<'_, PyBytes>) -> PyResult<()> {
    if writer.is_callable() {
        writer.call1((payload,))?;
        return Ok(());
    }
    // A file-like object's write() may accept only part of a buffer. Bound
    // subsequent slices by its capacity to avoid copying the entire tail.
    let bytes = payload.as_bytes();
    let mut position = 0;
    let mut chunk = payload.clone();
    while position < bytes.len() {
        let result = writer.call_method1("write", (&chunk,))?;
        let length = chunk.as_bytes().len();
        // Custom sinks may return None or a status object instead of a count.
        let written = if result.is_instance_of::<PyInt>() && !result.is_instance_of::<PyBool>() {
            result.extract::<usize>()?
        } else {
            length
        };
        if written == 0 || written > length {
            return Err(PyIOError::new_err("The output writer returned an invalid byte count"));
        }
        position += written;
        if position < bytes.len() {
            let end = (position + written).min(bytes.len());
            chunk = PyBytes::new(payload.py(), &bytes[position..end]);
        }
    }
    if writer.hasattr("flush")? {
        writer.call_method0("flush")?;
    }
    Ok(())
}

#[pyfunction]
fn formats(py: Python<'_>) -> PyResult<PyObject> {
    serialize_to_py(py, &lcb_codecs::formats())
}

#[pyfunction]
#[pyo3(signature = (source, name = None))]
fn detect(py: Python<'_>, source: &Bound<'_, PyAny>, name: Option<String>) -> PyResult<PyObject> {
    let input = input_from_py(source, name)?;
    let detections = py
        .allow_threads(move || lcb_codecs::detect(&input))
        .map_err(|error| from_core(py, error))?;
    serialize_to_py(py, &detections)
}

#[pyfunction]
#[pyo3(signature = (source, options = None, name = None))]
fn parse(
    py: Python<'_>,
    source: &Bound<'_, PyAny>,
    options: Option<PyRef<'_, PyParseOptions>>,
    name: Option<String>,
) -> PyResult<PyDocument> {
    let input = input_from_py(source, name)?;
    let options = options.map(|options| options.to_core()).unwrap_or_default();
    let document = py
        .allow_threads(move || lcb_codecs::parse(&input, &options))
        .map_err(|error| from_core(py, error))?;
    Ok(PyDocument::new(document))
}

#[pyfunction]
#[pyo3(signature = (document, options, base = None))]
fn prepare(
    py: Python<'_>,
    document: PyRef<'_, PyDocument>,
    options: PyRef<'_, PyWriteOptions>,
    base: Option<PyRef<'_, PyDocument>>,
) -> PyResult<PyPlan> {
    if base.as_ref().is_some_and(|base| std::ptr::eq(&**base, &*document)) {
        return Err(from_core(
            py,
            lcb_codecs::Error::new("input.conflict", "The existing backup must be a separate document"),
        ));
    }
    let document_ref = document.lock();
    let document = document_ref.as_ref().ok_or_else(|| closed(py, "Document"))?;
    let base_ref = base.as_ref().map(|base| base.lock());
    let base = match base_ref.as_deref() {
        Some(Some(document)) => Some(document),
        Some(None) => return Err(closed(py, "Document")),
        None => None,
    };
    let plan = lcb_codecs::prepare(document, base, &options.to_core())
        .map_err(|error| from_core(py, error))?;
    Ok(PyPlan::new(plan))
}

#[pyfunction]
#[pyo3(signature = (plan, output = None, force = false))]
fn write(
    py: Python<'_>,
    plan: PyRef<'_, PyPlan>,
    output: Option<&Bound<'_, PyAny>>,
    force: bool,
) -> PyResult<PyObject> {
    let plan = plan.core(py)?;
    let (destination, writer) = destination_from_py(output, force)?;
    let result = py
        .allow_threads(move || lcb_codecs::write(&plan, destination))
        .map_err(|error| from_core(py, error))?;
    write_result(py, result, writer)
}

#[pyfunction]
#[pyo3(signature = (source, options, output = None, parse_options = None, base = None, name = None, force = false))]
#[allow(clippy::too_many_arguments)]
fn convert(
    py: Python<'_>,
    source: &Bound<'_, PyAny>,
    options: PyRef<'_, PyWriteOptions>,
    output: Option<&Bound<'_, PyAny>>,
    parse_options: Option<PyRef<'_, PyParseOptions>>,
    base: Option<PyRef<'_, PyDocument>>,
    name: Option<String>,
    force: bool,
) -> PyResult<PyObject> {
    let input = input_from_py(source, name)?;
    let parse_options = parse_options.map(|options| options.to_core()).unwrap_or_default();
    let write_options = options.to_core();
    let (destination, writer) = destination_from_py(output, force)?;
    // The callback may inspect or close the base. Release its lock before
    // entering Python again, including when translating conversion errors.
    let result = {
        let base_ref = base.as_ref().map(|base| base.lock());
        let base = match base_ref.as_deref() {
            Some(Some(document)) => Some(document),
            Some(None) => return Err(closed(py, "Document")),
            None => None,
        };
        lcb_codecs::convert(&input, &parse_options, base, &write_options, destination)
    }
    .map_err(|error| from_core(py, error))?;
    write_result(py, result, writer)
}

/// Entry point shared by the `lcb` and `rikkelivo` console scripts.
#[pyfunction]
fn run_cli(py: Python<'_>, argv: Vec<OsString>) -> i32 {
    py.allow_threads(move || lcb_cli::run(argv))
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(formats, module)?)?;
    module.add_function(wrap_pyfunction!(detect, module)?)?;
    module.add_function(wrap_pyfunction!(parse, module)?)?;
    module.add_function(wrap_pyfunction!(prepare, module)?)?;
    module.add_function(wrap_pyfunction!(write, module)?)?;
    module.add_function(wrap_pyfunction!(convert, module)?)?;
    module.add_function(wrap_pyfunction!(run_cli, module)?)?;
    Ok(())
}
