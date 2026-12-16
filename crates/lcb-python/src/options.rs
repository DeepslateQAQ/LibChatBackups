use pyo3::prelude::*;

#[pyclass(module = "libchatbackups", name = "WriteOptions")]
#[derive(Clone)]
pub struct PyWriteOptions {
    format: String,
    legacy: bool,
    strict: bool,
    exclude_credentials: bool,
    allow_plaintext: bool,
    password: Option<String>,
    encryption: Option<String>,
}

#[pymethods]
impl PyWriteOptions {
    #[new]
    #[pyo3(signature = (format, legacy = false, strict = true, exclude_credentials = false, allow_plaintext = false, password = None, encryption = None))]
    fn new(
        format: String,
        legacy: bool,
        strict: bool,
        exclude_credentials: bool,
        allow_plaintext: bool,
        password: Option<String>,
        encryption: Option<String>,
    ) -> Self {
        Self { format, legacy, strict, exclude_credentials, allow_plaintext, password, encryption }
    }

    #[getter]
    fn format(&self) -> &str {
        &self.format
    }

    #[getter]
    fn legacy(&self) -> bool {
        self.legacy
    }

    #[getter]
    fn strict(&self) -> bool {
        self.strict
    }

    #[getter]
    fn exclude_credentials(&self) -> bool {
        self.exclude_credentials
    }

    #[getter]
    fn allow_plaintext(&self) -> bool {
        self.allow_plaintext
    }

    #[getter]
    fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    #[getter]
    fn encryption(&self) -> Option<&str> {
        self.encryption.as_deref()
    }
}

impl PyWriteOptions {
    pub(crate) fn to_core(&self) -> lcb_codecs::WriteOptions {
        lcb_codecs::WriteOptions {
            format: self.format.clone(),
            legacy: self.legacy,
            strict: self.strict,
            exclude_credentials: self.exclude_credentials,
            allow_plaintext: self.allow_plaintext,
            password: self.password.clone(),
            encryption: self.encryption.clone(),
        }
    }
}

#[pyclass(module = "libchatbackups", name = "ParseOptions")]
#[derive(Clone, Default)]
pub struct PyParseOptions {
    format: Option<String>,
    password: Option<String>,
}

#[pymethods]
impl PyParseOptions {
    #[new]
    #[pyo3(signature = (format = None, password = None))]
    fn new(format: Option<String>, password: Option<String>) -> Self {
        Self { format, password }
    }

    #[getter]
    fn format(&self) -> Option<&str> {
        self.format.as_deref()
    }

    #[getter]
    fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }
}

impl PyParseOptions {
    pub(crate) fn to_core(&self) -> lcb_codecs::ParseOptions {
        lcb_codecs::ParseOptions { format: self.format.clone(), password: self.password.clone() }
    }
}
