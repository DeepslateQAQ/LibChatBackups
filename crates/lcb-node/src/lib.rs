//! N-API bridge over the statically linked LibChatBackups codec set.
//!
//! Every library operation returns a Promise backed by a libuv worker so the
//! JavaScript thread never blocks on ZIP, SQLite or hashing work. Byte inputs
//! are copied before the job starts; results return typed memory owned by the
//! module. All model JSON that crosses the boundary is text so that 64-bit
//! integers are never rounded by a JavaScript number (the ESM entry decodes it
//! with the shared lossless codec in `bindings/node/lib/precision.js`).
//!
//! Errors reject with an `Error` whose message is the JSON encoding of
//! `{code, message, diagnostics}`; the ESM entry lifts those fields onto the
//! thrown object. A closed document or plan reports `handle.closed`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use lcb_codecs::{
    detect as detect_input, formats as format_list, parse as parse_input, prepare as prepare_plan,
    validate_write_options, write as write_plan, Document, Edit, Entity, Error as LcbError, Input,
    Output, ParseOptions, Plan, WriteOptions, WriteResult,
};
use napi::bindgen_prelude::{AsyncTask, Env, Task, Uint8Array};
use napi::{Error as NapiError, Result as NapiResult, Status};
use napi_derive::napi;
use serde::Deserialize;
use serde_json::json;

type DocumentSlot = Arc<Mutex<Option<Document>>>;
type PlanSlot = Arc<Mutex<Option<Plan>>>;

fn closed() -> LcbError {
    LcbError::new("handle.closed", "The handle has been closed")
}

fn invalid(code: &'static str, message: &'static str) -> LcbError {
    LcbError::new(code, message)
}

fn encode_error(error: &LcbError) -> String {
    json!({
        "code": error.code,
        "message": error.message,
        "diagnostics": error.diagnostics,
    })
    .to_string()
}

fn wire(error: LcbError) -> NapiError {
    NapiError::new(Status::GenericFailure, encode_error(&error))
}

fn lock_slot<T>(slot: &Mutex<Option<T>>) -> Result<MutexGuard<'_, Option<T>>, LcbError> {
    slot.lock().map_err(|_| closed())
}

fn copy_buffers(buffers: &[Uint8Array]) -> Vec<Vec<u8>> {
    buffers.iter().map(|buffer| buffer.as_ref().to_vec()).collect()
}

/// JSON text in, JSON text out.
pub struct JsonJob {
    run: Option<Box<dyn FnOnce() -> Result<String, LcbError> + Send>>,
}

impl JsonJob {
    pub fn new<F>(run: F) -> Self
    where
        F: FnOnce() -> Result<String, LcbError> + Send + 'static,
    {
        Self { run: Some(Box::new(run)) }
    }
}

impl Task for JsonJob {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let run = self
            .run
            .take()
            .ok_or_else(|| NapiError::from_reason("The async job already ran"))?;
        run().map_err(wire)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(output)
    }
}

/// A chunk of asset bytes.
pub struct BytesJob {
    run: Option<Box<dyn FnOnce() -> Result<Vec<u8>, LcbError> + Send>>,
}

impl BytesJob {
    pub fn new<F>(run: F) -> Self
    where
        F: FnOnce() -> Result<Vec<u8>, LcbError> + Send + 'static,
    {
        Self { run: Some(Box::new(run)) }
    }
}

impl Task for BytesJob {
    type Output = Vec<u8>;
    type JsValue = Uint8Array;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let run = self
            .run
            .take()
            .ok_or_else(|| NapiError::from_reason("The async job already ran"))?;
        run().map_err(wire)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(Uint8Array::new(output))
    }
}

/// A written archive: optional bytes plus metadata JSON.
#[napi(object)]
pub struct WriteOutcome {
    pub bytes: Option<Uint8Array>,
    pub info_json: String,
}

pub struct OutcomeJob {
    run: Option<Box<dyn FnOnce() -> Result<(Option<Vec<u8>>, String), LcbError> + Send>>,
}

impl OutcomeJob {
    pub fn new<F>(run: F) -> Self
    where
        F: FnOnce() -> Result<(Option<Vec<u8>>, String), LcbError> + Send + 'static,
    {
        Self { run: Some(Box::new(run)) }
    }
}

impl Task for OutcomeJob {
    type Output = (Option<Vec<u8>>, String);
    type JsValue = WriteOutcome;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let run = self
            .run
            .take()
            .ok_or_else(|| NapiError::from_reason("The async job already ran"))?;
        run().map_err(wire)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        let (bytes, info_json) = output;
        Ok(WriteOutcome { bytes: bytes.map(Uint8Array::new), info_json })
    }
}

/// Parse a document on a worker thread and answer with a live handle.
pub struct ParseJob {
    input_json: String,
    buffers: Vec<Vec<u8>>,
    options_json: Option<String>,
}

impl Task for ParseJob {
    type Output = Document;
    type JsValue = DocumentHandle;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let input = build_input(&self.input_json, &self.buffers).map_err(wire)?;
        let (options, protected_paths) =
            parse_parse_options(self.options_json.as_deref()).map_err(wire)?;
        let mut document = parse_input(&input, &options).map_err(wire)?;
        document.sources.extend(protected_paths);
        Ok(document)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(DocumentHandle::from_document(output))
    }
}

/// Prepare a plan on a worker thread and answer with a live handle.
pub struct PrepareJob {
    document: DocumentSlot,
    base: Option<DocumentSlot>,
    options_json: String,
}

impl Task for PrepareJob {
    type Output = Plan;
    type JsValue = PlanHandle;

    fn compute(&mut self) -> NapiResult<Self::Output> {
        let options = parse_write_options(&self.options_json).map_err(wire)?;
        // Order distinct locks consistently for concurrent A+B and B+A merges.
        // Merging a document with itself only needs one guard.
        let source = &self.document;
        let (document, base) = match &self.base {
            Some(base) if Arc::as_ptr(base) < Arc::as_ptr(source) => {
                let base = lock_slot(base).map_err(wire)?;
                (lock_slot(source).map_err(wire)?, Some(base))
            }
            Some(base) if !Arc::ptr_eq(source, base) => {
                let document = lock_slot(source).map_err(wire)?;
                (document, Some(lock_slot(base).map_err(wire)?))
            }
            _ => (lock_slot(source).map_err(wire)?, None),
        };
        let document = document.as_ref().ok_or_else(closed).map_err(wire)?;
        let base = match &base {
            Some(guard) => Some(guard.as_ref().ok_or_else(closed).map_err(wire)?),
            None => self.base.as_ref().map(|_| document),
        };
        prepare_plan(document, base, &options).map_err(wire)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> NapiResult<Self::JsValue> {
        Ok(PlanHandle::from_plan(output))
    }
}

#[napi]
pub struct DocumentHandle {
    slot: DocumentSlot,
}

impl DocumentHandle {
    fn from_document(document: Document) -> Self {
        Self { slot: Arc::new(Mutex::new(Some(document))) }
    }
}

#[napi]
impl DocumentHandle {
    #[napi(getter)]
    pub fn format(&self) -> NapiResult<String> {
        let document = lock_slot(&self.slot).map_err(wire)?;
        let document = document.as_ref().ok_or_else(closed).map_err(wire)?;
        Ok(document.format.clone())
    }

    #[napi(getter)]
    pub fn diagnostics_json(&self) -> NapiResult<String> {
        let document = lock_slot(&self.slot).map_err(wire)?;
        let document = document.as_ref().ok_or_else(closed).map_err(wire)?;
        serde_json::to_string(&document.diagnostics).map_err(|error| wire(error.into()))
    }

    #[napi]
    pub fn list(&self, kind: String, offset: i64, limit: i64) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let offset = usize::try_from(offset)
                .map_err(|_| invalid("options.invalid", "The offset must not be negative"))?;
            let limit = usize::try_from(limit)
                .map_err(|_| invalid("options.invalid", "The limit must not be negative"))?;
            let document = lock_slot(&slot)?;
            let document = document.as_ref().ok_or_else(closed)?;
            let rows = document.list(&kind, offset, limit)?;
            Ok(serde_json::to_string(&rows)?)
        }))
    }

    #[napi]
    pub fn get(&self, kind: String, id: String) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let document = lock_slot(&slot)?;
            let document = document.as_ref().ok_or_else(closed)?;
            Ok(serde_json::to_string(&document.get(&kind, &id)?)?)
        }))
    }

    /// `null` when no such record exists; used by the entry to preserve
    /// numeric fields across a put.
    #[napi]
    pub fn find_json(&self, kind: String, id: String) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let document = lock_slot(&slot)?;
            let document = document.as_ref().ok_or_else(closed)?;
            match document.find(&kind, &id) {
                Some(entity) => Ok(serde_json::to_string(entity)?),
                None => Ok("null".to_owned()),
            }
        }))
    }

    #[napi]
    pub fn read_asset(&self, id: String, offset: i64, length: i64) -> AsyncTask<BytesJob> {
        let slot = self.slot.clone();
        AsyncTask::new(BytesJob::new(move || {
            let offset = u64::try_from(offset)
                .map_err(|_| invalid("options.invalid", "The offset must not be negative"))?;
            let length = usize::try_from(length)
                .map_err(|_| invalid("options.invalid", "The length must not be negative"))?;
            let document = lock_slot(&slot)?;
            let document = document.as_ref().ok_or_else(closed)?;
            document.read_asset(&id, offset, length)
        }))
    }

    #[napi]
    pub fn summary(&self) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let document = lock_slot(&slot)?;
            let document = document.as_ref().ok_or_else(closed)?;
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            let mut asset_rows = 0usize;
            for entity in &document.entities {
                if entity.kind == "asset" {
                    asset_rows += 1;
                }
                *counts.entry(entity.kind.clone()).or_insert(0) += 1;
            }
            let count = document.assets.len();
            let bytes = document
                .assets
                .values()
                .fold(0u64, |total, blob| total.saturating_add(blob.len()));
            Ok(json!({
                "format": &document.format,
                "encrypted": document.encrypted,
                "counts": counts,
                "assets": {
                    "count": count,
                    "missing": asset_rows.saturating_sub(count),
                    "bytes": bytes,
                },
            })
            .to_string())
        }))
    }

    #[napi]
    pub fn apply(&self, edits_json: String, buffers: Vec<Uint8Array>) -> AsyncTask<JsonJob> {
        let buffers = copy_buffers(&buffers);
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let wire_edits: Vec<WireEdit> = serde_json::from_str(&edits_json)
                .map_err(|_| invalid("edit.invalid", "The edit batch is malformed"))?;
            let edits = wire_edits
                .into_iter()
                .map(|edit| edit.into_edit(&buffers))
                .collect::<Result<Vec<_>, LcbError>>()?;
            let mut document = lock_slot(&slot)?;
            let document = document.as_mut().ok_or_else(closed)?;
            document.apply(edits)?;
            Ok("null".to_owned())
        }))
    }

    #[napi]
    pub fn close(&self) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let mut document = lock_slot(&slot)?;
            if document.take().is_none() {
                return Err(closed());
            }
            Ok("null".to_owned())
        }))
    }
}

#[napi]
pub struct PlanHandle {
    slot: PlanSlot,
}

impl PlanHandle {
    fn from_plan(plan: Plan) -> Self {
        Self { slot: Arc::new(Mutex::new(Some(plan))) }
    }
}

#[napi]
impl PlanHandle {
    #[napi(getter)]
    pub fn format(&self) -> NapiResult<String> {
        let plan = lock_slot(&self.slot).map_err(wire)?;
        let plan = plan.as_ref().ok_or_else(closed).map_err(wire)?;
        Ok(plan.format().to_owned())
    }

    #[napi(getter)]
    pub fn counts_json(&self) -> NapiResult<String> {
        let plan = lock_slot(&self.slot).map_err(wire)?;
        let plan = plan.as_ref().ok_or_else(closed).map_err(wire)?;
        serde_json::to_string(&plan.counts).map_err(|error| wire(error.into()))
    }

    #[napi(getter)]
    pub fn diagnostics_json(&self) -> NapiResult<String> {
        let plan = lock_slot(&self.slot).map_err(wire)?;
        let plan = plan.as_ref().ok_or_else(closed).map_err(wire)?;
        serde_json::to_string(&plan.diagnostics).map_err(|error| wire(error.into()))
    }

    #[napi]
    pub fn close(&self) -> AsyncTask<JsonJob> {
        let slot = self.slot.clone();
        AsyncTask::new(JsonJob::new(move || {
            let mut plan = lock_slot(&slot)?;
            if plan.take().is_none() {
                return Err(closed());
            }
            Ok("null".to_owned())
        }))
    }
}

#[napi]
pub fn formats() -> AsyncTask<JsonJob> {
    AsyncTask::new(JsonJob::new(|| {
        let formats = format_list();
        serde_json::to_string(&formats).map_err(Into::into)
    }))
}

#[napi]
pub fn detect(input_json: String, buffers: Vec<Uint8Array>) -> AsyncTask<JsonJob> {
    let buffers = copy_buffers(&buffers);
    AsyncTask::new(JsonJob::new(move || {
        let input = build_input(&input_json, &buffers)?;
        let detections = detect_input(&input)?;
        Ok(serde_json::to_string(&detections)?)
    }))
}

#[napi]
pub fn parse(
    input_json: String,
    buffers: Vec<Uint8Array>,
    options_json: Option<String>,
) -> AsyncTask<ParseJob> {
    AsyncTask::new(ParseJob {
        input_json,
        buffers: copy_buffers(&buffers),
        options_json,
    })
}

#[napi]
pub fn prepare(
    document: &DocumentHandle,
    base: Option<&DocumentHandle>,
    options_json: String,
) -> AsyncTask<PrepareJob> {
    AsyncTask::new(PrepareJob {
        document: document.slot.clone(),
        base: base.map(|handle| handle.slot.clone()),
        options_json,
    })
}

#[napi]
pub fn write(plan: &PlanHandle, output_json: Option<String>) -> AsyncTask<OutcomeJob> {
    let slot = plan.slot.clone();
    AsyncTask::new(OutcomeJob::new(move || {
        let output = parse_output(output_json.as_deref())?;
        let plan = lock_slot(&slot)?;
        let plan = plan.as_ref().ok_or_else(closed)?;
        let result = write_plan(plan, output)?;
        let info = write_info(&result)?;
        Ok((result.bytes, info))
    }))
}

#[napi]
pub fn convert(
    input_json: String,
    buffers: Vec<Uint8Array>,
    parse_options_json: Option<String>,
    options_json: String,
    output_json: Option<String>,
    base: Option<&DocumentHandle>,
) -> AsyncTask<OutcomeJob> {
    let buffers = copy_buffers(&buffers);
    let base = base.map(|handle| handle.slot.clone());
    AsyncTask::new(OutcomeJob::new(move || {
        let input = build_input(&input_json, &buffers)?;
        let (parse_options, protected_paths) = parse_parse_options(parse_options_json.as_deref())?;
        let options = parse_write_options(&options_json)?;
        let output = parse_output(output_json.as_deref())?;
        let base_slot = match &base {
            Some(slot) => Some(lock_slot(slot)?),
            None => None,
        };
        let base_document = match &base_slot {
            Some(document) => Some(document.as_ref().ok_or_else(closed)?),
            None => None,
        };
        validate_write_options(&options)?;
        let mut document = parse_input(&input, &parse_options)?;
        document.sources.extend(protected_paths);
        let plan = prepare_plan(&document, base_document, &options)?;
        let result = write_plan(&plan, output)?;
        let info = write_info(&result)?;
        Ok((result.bytes, info))
    }))
}

fn write_info(result: &WriteResult) -> Result<String, LcbError> {
    Ok(json!({
        "path": result.path.as_ref().map(|path| path.to_string_lossy().into_owned()),
        "counts": result.counts,
        "diagnostics": result.diagnostics,
    })
    .to_string())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WirePath {
    Text(String),
    Bytes(Vec<u8>),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WireParseOptions {
    format: Option<String>,
    password: Option<String>,
    #[serde(rename = "protectedPaths")]
    protected_paths: Vec<WirePath>,
}

#[derive(Deserialize)]
struct WireInput {
    #[serde(default)]
    path: Option<WirePath>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    buffer_index: Option<usize>,
    #[serde(default)]
    files: Option<Vec<WireFile>>,
}

#[derive(Deserialize)]
struct WireFile {
    name: String,
    buffer_index: usize,
}

#[derive(Deserialize)]
struct WireOutput {
    path: WirePath,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WireEdit {
    Put { entity: Entity },
    Remove { kind: String, id: String },
    ReplaceAsset { id: String, buffer_index: usize },
}

impl WireEdit {
    fn into_edit(self, buffers: &[Vec<u8>]) -> Result<Edit, LcbError> {
        match self {
            WireEdit::Put { entity } => Ok(Edit::Put(entity)),
            WireEdit::Remove { kind, id } => Ok(Edit::Remove { kind, id }),
            WireEdit::ReplaceAsset { id, buffer_index } => {
                let bytes = buffers
                    .get(buffer_index)
                    .cloned()
                    .ok_or_else(|| invalid("edit.invalid", "The edit references a missing buffer"))?;
                Ok(Edit::ReplaceAsset { id, bytes })
            }
        }
    }
}

fn buffer_at(buffers: &[Vec<u8>], index: usize) -> Result<Vec<u8>, LcbError> {
    buffers
        .get(index)
        .cloned()
        .ok_or_else(|| invalid("input.invalid", "The input references a missing buffer"))
}

fn raw_path(bytes: Vec<u8>, code: &'static str, message: &'static str) -> Result<PathBuf, LcbError> {
    if bytes.is_empty() {
        return Err(invalid(code, message));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        let _ = bytes;
        Err(invalid(code, message))
    }
}

fn protected_path(path: WirePath) -> Result<PathBuf, LcbError> {
    match path {
        WirePath::Text(text) if text.is_empty() => {
            Err(invalid("options.invalid", "A protected path is empty"))
        }
        WirePath::Text(text) => Ok(PathBuf::from(text)),
        WirePath::Bytes(bytes) => raw_path(
            bytes,
            "options.invalid",
            "A protected path is invalid on this platform",
        ),
    }
}

fn build_input(input_json: &str, buffers: &[Vec<u8>]) -> Result<Input, LcbError> {
    let wire: WireInput = serde_json::from_str(input_json)
        .map_err(|_| invalid("input.invalid", "The input description is malformed"))?;
    if let Some(files) = wire.files {
        if files.is_empty() {
            return Err(invalid("input.invalid", "The file collection is empty"));
        }
        let mut entries = Vec::with_capacity(files.len());
        for file in files {
            entries.push((file.name, buffer_at(buffers, file.buffer_index)?));
        }
        return Ok(Input::Files(entries));
    }
    if let Some(path) = wire.path {
        let path = match path {
            WirePath::Text(text) => PathBuf::from(text),
            WirePath::Bytes(bytes) => raw_path(
                bytes,
                "input.invalid",
                "The input path is invalid on this platform",
            )?,
        };
        return Ok(Input::Path(path));
    }
    if let Some(name) = wire.name {
        let index = wire
            .buffer_index
            .ok_or_else(|| invalid("input.invalid", "A named input requires a buffer"))?;
        return Ok(Input::Bytes { name, bytes: buffer_at(buffers, index)? });
    }
    match wire.buffer_index {
        Some(index) => Ok(Input::Bytes {
            name: "input".to_owned(),
            bytes: buffer_at(buffers, index)?,
        }),
        None => Err(invalid("input.invalid", "The input description is ambiguous")),
    }
}

fn parse_parse_options(json: Option<&str>) -> Result<(ParseOptions, Vec<PathBuf>), LcbError> {
    let text = match json {
        Some(text) if !text.trim().is_empty() && text.trim() != "null" => text,
        _ => "{}",
    };
    let wire: WireParseOptions = serde_json::from_str(text)
        .map_err(|_| invalid("options.invalid", "The parse options are not valid"))?;
    let mut protected = Vec::with_capacity(wire.protected_paths.len());
    for path in wire.protected_paths {
        protected.push(protected_path(path)?);
    }
    Ok((
        ParseOptions { format: wire.format, password: wire.password },
        protected,
    ))
}

fn parse_write_options(json: &str) -> Result<WriteOptions, LcbError> {
    serde_json::from_str(json)
        .map_err(|_| invalid("options.invalid", "The write options are not valid"))
}

fn parse_output(json: Option<&str>) -> Result<Output, LcbError> {
    let text = match json {
        Some(text) if !text.trim().is_empty() && text.trim() != "null" => text,
        _ => return Ok(Output::Bytes),
    };
    let wire: WireOutput = serde_json::from_str(text)
        .map_err(|_| invalid("options.invalid", "The output description is malformed"))?;
    let path = match wire.path {
        WirePath::Text(text) => {
            if text.trim().is_empty() {
                return Err(invalid("options.invalid", "The output path is empty"));
            }
            PathBuf::from(text)
        }
        WirePath::Bytes(bytes) => {
            if bytes.is_empty() {
                return Err(invalid("options.invalid", "The output path is empty"));
            }
            raw_path(
                bytes,
                "options.invalid",
                "The output path is invalid on this platform",
            )?
        }
    };
    Ok(Output::Path { path, force: wire.force })
}
