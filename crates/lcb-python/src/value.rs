use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyByteArray, PyByteArrayMethods, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use serde_json::{Map, Number, Value};

/// Convert a serialized record to plain Python lists, dicts and scalars.
pub(crate) fn value_to_py(py: Python<'_>, value: &Value) -> PyResult<PyObject> {
    Ok(match value {
        Value::Null => py.None(),
        Value::Bool(flag) => PyBool::new(py, *flag).to_owned().into_any().unbind(),
        Value::Number(number) => number_to_py(py, number)?,
        Value::String(text) => text.as_str().into_pyobject(py)?.into_any().unbind(),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(value_to_py(py, item)?)?;
            }
            list.into_any().unbind()
        }
        Value::Object(fields) => {
            let dict = PyDict::new(py);
            for (key, item) in fields {
                dict.set_item(key, value_to_py(py, item)?)?;
            }
            dict.into_any().unbind()
        }
    })
}

pub(crate) fn serialize_to_py<T: serde::Serialize>(py: Python<'_>, value: &T) -> PyResult<PyObject> {
    let value = serde_json::to_value(value)
        .map_err(|_| PyRuntimeError::new_err("Could not serialize the result"))?;
    value_to_py(py, &value)
}

fn number_to_py(py: Python<'_>, number: &Number) -> PyResult<PyObject> {
    if let Some(value) = number.as_i64() {
        return Ok(value.into_pyobject(py)?.into_any().unbind());
    }
    if let Some(value) = number.as_u64() {
        return Ok(value.into_pyobject(py)?.into_any().unbind());
    }
    let value = number
        .as_f64()
        .ok_or_else(|| PyValueError::new_err("The result contains a number Python cannot represent"))?;
    Ok(value.into_pyobject(py)?.into_any().unbind())
}

/// Convert a Python value for an edit payload. Only JSON-compatible shapes are
/// accepted; asset replacement bytes use the same integer sequence serde
/// expects for `Vec<u8>`.
pub(crate) fn py_to_value(object: &Bound<'_, PyAny>) -> PyResult<Value> {
    if object.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(flag) = object.downcast::<PyBool>() {
        return Ok(Value::Bool(flag.extract()?));
    }
    if object.downcast::<PyInt>().is_ok() {
        if let Ok(value) = object.extract::<i64>() {
            return Ok(Value::Number(value.into()));
        }
        if let Ok(value) = object.extract::<u64>() {
            return Ok(Value::Number(value.into()));
        }
        return Err(PyValueError::new_err("An integer edit value is outside the 64-bit range"));
    }
    if object.downcast::<PyFloat>().is_ok() {
        let value: f64 = object.extract()?;
        let number = Number::from_f64(value)
            .ok_or_else(|| PyValueError::new_err("NaN and infinity are not valid edit values"))?;
        return Ok(Value::Number(number));
    }
    if object.downcast::<PyString>().is_ok() {
        return Ok(Value::String(object.extract()?));
    }
    if let Ok(bytes) = object.downcast::<PyBytes>() {
        return Ok(Value::Array(bytes.as_bytes().iter().map(|byte| Value::from(*byte)).collect()));
    }
    if let Ok(bytes) = object.downcast::<PyByteArray>() {
        return Ok(Value::Array(bytes.to_vec().iter().map(|byte| Value::from(*byte)).collect()));
    }
    if let Ok(dict) = object.downcast::<PyDict>() {
        let mut fields = Map::new();
        for (key, item) in dict.iter() {
            let key: String = key
                .extract()
                .map_err(|_| PyTypeError::new_err("Edit object keys must be strings"))?;
            fields.insert(key, py_to_value(&item)?);
        }
        return Ok(Value::Object(fields));
    }
    if let Ok(list) = object.downcast::<PyList>() {
        return Ok(Value::Array(list.iter().map(|item| py_to_value(&item)).collect::<PyResult<_>>()?));
    }
    if let Ok(tuple) = object.downcast::<PyTuple>() {
        return Ok(Value::Array(tuple.iter().map(|item| py_to_value(&item)).collect::<PyResult<_>>()?));
    }
    Err(PyTypeError::new_err("Edit values must be JSON-compatible Python objects"))
}

pub(crate) fn bytes_from_py(object: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    if let Ok(bytes) = object.downcast::<PyBytes>() {
        return Ok(bytes.as_bytes().to_vec());
    }
    if let Ok(bytes) = object.downcast::<PyByteArray>() {
        return Ok(bytes.to_vec());
    }
    Err(PyTypeError::new_err("Expected a bytes or bytearray value"))
}
