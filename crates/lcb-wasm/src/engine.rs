//! Synchronous engine operations exposed to the browser worker.

use crate::storage;
use lcb_codecs::{
    Archive, Blob, Document, Edit, Entity, Error, Input, ParseOptions, Plan, WriteOptions,
};
use serde_json::{json, Number, Value};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use wasm_bindgen::{JsCast, JsValue};

use js_sys::{Array, Function, Object, Reflect, Uint8Array};

thread_local! {
    static DOCUMENTS: RefCell<HashMap<u32, Document>> = RefCell::new(HashMap::new());
    static PLANS: RefCell<HashMap<u32, Plan>> = RefCell::new(HashMap::new());
    static OUTPUTS: RefCell<HashMap<u32, Blob>> = RefCell::new(HashMap::new());
    static NEXT_HANDLE: Cell<u32> = const { Cell::new(1) };
}

fn next_handle() -> u32 {
    NEXT_HANDLE.with(|cell| {
        let handle = cell.get();
        cell.set(handle.wrapping_add(1).max(1));
        handle
    })
}

fn closed() -> Error {
    Error::new("handle.closed", "The requested handle is closed")
}

fn invalid_request() -> Error {
    Error::new("input.invalid", "Invalid request")
}

fn edit_invalid() -> Error {
    Error::new("edit.invalid", "Invalid edit request")
}

fn to_json(value: &impl serde::Serialize) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|_| Error::new("input.invalid", "Invalid JSON data"))
}

fn parse_request(json: &str) -> Result<Value, Error> {
    let value: Value = serde_json::from_str(json).map_err(|_| invalid_request())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(invalid_request())
    }
}

fn field<'a>(request: &'a Value, name: &str) -> Result<&'a Value, Error> {
    request.get(name).ok_or_else(invalid_request)
}

fn string_field<'a>(request: &'a Value, name: &str) -> Result<&'a str, Error> {
    field(request, name)?.as_str().ok_or_else(invalid_request)
}

fn parse_u64(value: &Value) -> Result<u64, Error> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().filter(|v| *v >= 0).map(|v| v as u64))
            .or_else(|| {
                let real = number.as_f64()?;
                if real.is_finite() && real >= 0.0 && real.fract() == 0.0 && real <= 9_007_199_254_740_991.0 {
                    Some(real as u64)
                } else {
                    None
                }
            })
            .ok_or_else(invalid_request),
        Value::String(text)
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            text.parse::<u64>().map_err(|_| invalid_request())
        }
        _ => Err(invalid_request()),
    }
}

fn parse_usize(value: &Value) -> Result<usize, Error> {
    let number = parse_u64(value)?;
    usize::try_from(number).map_err(|_| Error::new("storage.unavailable", "The requested range does not fit in memory"))
}

fn parse_handle(value: &Value) -> Result<u32, Error> {
    u32::try_from(parse_u64(value)?).map_err(|_| invalid_request())
}

fn optional_handle(request: &Value, name: &str) -> Result<Option<u32>, Error> {
    match request.get(name) {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(parse_handle(value)?)),
    }
}

fn parse_options(request: &Value, key: &str) -> Result<ParseOptions, Error> {
    match request.get(key) {
        None | Some(Value::Null) => Ok(ParseOptions::default()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| Error::new("options.invalid", "Invalid parse options")),
    }
}

fn write_options(request: &Value) -> Result<WriteOptions, Error> {
    let value = field(request, "options")?;
    serde_json::from_value(value.clone())
        .map_err(|_| Error::new("options.invalid", "Invalid write options"))
}

fn buffer_value(buffers: &Array, index: u32) -> Result<JsValue, Error> {
    let value = buffers.get(index);
    if value.is_undefined() || value.is_null() {
        return Err(invalid_request());
    }
    Ok(value)
}

fn blob_from_value(value: &JsValue) -> Result<Blob, Error> {
    if let Some(array) = value.dyn_ref::<Uint8Array>() {
        return Ok(Blob::from(array.to_vec()));
    }
    if let Some(buffer) = value.dyn_ref::<js_sys::ArrayBuffer>() {
        let array = Uint8Array::new(buffer);
        return Ok(Blob::from(array.to_vec()));
    }
    let has_size = Reflect::get(value, &JsValue::from_str("size"))
        .ok()
        .and_then(|v| v.as_f64())
        .is_some();
    let has_slice = Reflect::get(value, &JsValue::from_str("slice"))
        .ok()
        .is_some_and(|v| v.is_instance_of::<Function>());
    if has_size && has_slice {
        return storage::blob_from_file(value).map_err(Error::from);
    }
    Err(Error::new("input.invalid", "Unsupported input buffer"))
}

fn bytes_from_value(value: &JsValue) -> Result<Vec<u8>, Error> {
    if let Some(array) = value.dyn_ref::<Uint8Array>() {
        return Ok(array.to_vec());
    }
    if let Some(buffer) = value.dyn_ref::<js_sys::ArrayBuffer>() {
        return Ok(Uint8Array::new(buffer).to_vec());
    }
    let blob = blob_from_value(value)?;
    Ok(blob.bytes()?)
}

fn build_input(request: &Value, buffers: &Array) -> Result<Input, Error> {
    let input = field(request, "input")?;
    if let Some(files) = input.get("files") {
        let files = files.as_array().ok_or_else(invalid_request)?;
        let mut entries = Vec::with_capacity(files.len());
        for item in files {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(invalid_request)?;
            let index = parse_u64(item.get("buffer_index").ok_or_else(invalid_request)?)?;
            let index = u32::try_from(index).map_err(|_| invalid_request())?;
            let value = buffer_value(buffers, index)?;
            let blob = blob_from_value(&value)?;
            entries.push((name.to_owned(), blob));
        }
        let mut archive = Archive::new();
        let members = archive.files(entries)?;
        Ok(Input::Prepared {
            files: members,
            directories: archive.directories().to_vec(),
            raw: false,
        })
    } else {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(invalid_request)?;
        let index = parse_u64(input.get("buffer_index").ok_or_else(invalid_request)?)?;
        let index = u32::try_from(index).map_err(|_| invalid_request())?;
        let value = buffer_value(buffers, index)?;
        let blob = blob_from_value(&value)?;
        Ok(Input::from_blob(name, blob)?)
    }
}

struct Reply {
    json: String,
    bytes: Option<Vec<u8>>,
    handle: Option<u32>,
    length: Option<u64>,
}

impl Reply {
    fn json(json: String) -> Self {
        Self { json, bytes: None, handle: None, length: None }
    }

    fn into_js(self) -> Result<Object, JsValue> {
        let object = Object::new();
        Reflect::set(&object, &JsValue::from_str("json"), &JsValue::from_str(&self.json))?;
        if let Some(bytes) = self.bytes {
            let array = Uint8Array::from(bytes.as_slice());
            Reflect::set(&object, &JsValue::from_str("bytes"), &array)?;
        }
        if let Some(handle) = self.handle {
            Reflect::set(&object, &JsValue::from_str("handle"), &JsValue::from_f64(handle as f64))?;
        }
        if let Some(length) = self.length {
            Reflect::set(&object, &JsValue::from_str("length"), &JsValue::from_f64(length as f64))?;
        }
        Ok(object)
    }
}

fn js_error(error: Error) -> JsValue {
    let value = js_sys::Error::new(&error.message);
    let _ = Reflect::set(&value, &JsValue::from_str("name"), &JsValue::from_str("LcbError"));
    let _ = Reflect::set(&value, &JsValue::from_str("code"), &JsValue::from_str(&error.code));
    let diagnostics = serde_json::to_string(&error.diagnostics).unwrap_or_else(|_| "[]".into());
    let _ = Reflect::set(&value, &JsValue::from_str("diagnosticsJson"), &JsValue::from_str(&diagnostics));
    value.into()
}

fn integer_from_string(text: &str) -> Option<Number> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    // The JavaScript helper only turns unsafe integers back into tokens; safe
    // integers cross the boundary as numbers, never as decimal strings.
    let magnitude = text.strip_prefix('-').unwrap_or(text);
    if magnitude.len() < 16
        || (magnitude.len() == 16 && magnitude <= "9007199254740992")
    {
        return None;
    }
    if let Ok(value) = text.parse::<i64>() {
        return Some(Number::from(value));
    }
    if !text.starts_with('-') {
        if let Ok(value) = text.parse::<u64>() {
            return Some(Number::from(value));
        }
    }
    None
}

fn restore_integers(data: &mut Value, existing: &Value) {
    let replacement = match (&*data, existing) {
        (Value::String(text), Value::Number(_)) => integer_from_string(text),
        _ => None,
    };
    if let Some(number) = replacement {
        *data = Value::Number(number);
        return;
    }
    match (&mut *data, existing) {
        (Value::Object(new_map), Value::Object(old_map)) => {
            for (key, value) in new_map.iter_mut() {
                if let Some(old) = old_map.get(key) {
                    restore_integers(value, old);
                }
            }
        }
        (Value::Array(new_items), Value::Array(old_items)) => {
            for (index, value) in new_items.iter_mut().enumerate() {
                if let Some(old) = old_items.get(index) {
                    restore_integers(value, old);
                }
            }
        }
        _ => {}
    }
}

fn parse_edits(edits: &Value, doc: &Document, buffers: &Array) -> Result<Vec<Edit>, Error> {
    let edits = edits.as_array().ok_or_else(edit_invalid)?;
    let mut result = Vec::with_capacity(edits.len());
    for item in edits {
        let op = item.get("op").and_then(Value::as_str).ok_or_else(edit_invalid)?;
        match op {
            "put" => {
                let entity = item.get("entity").ok_or_else(edit_invalid)?;
                let kind = entity.get("kind").and_then(Value::as_str).ok_or_else(edit_invalid)?;
                let id = entity.get("id").and_then(Value::as_str).ok_or_else(edit_invalid)?;
                let mut data = entity.get("data").cloned().ok_or_else(edit_invalid)?;
                if !data.is_object() {
                    return Err(edit_invalid());
                }
                if let Some(existing) = doc.find(kind, id) {
                    restore_integers(&mut data, &existing.data);
                }
                result.push(Edit::Put(Entity::new(kind.to_owned(), id.to_owned(), data)));
            }
            "remove" => {
                let kind = item.get("kind").and_then(Value::as_str).ok_or_else(edit_invalid)?;
                let id = item.get("id").and_then(Value::as_str).ok_or_else(edit_invalid)?;
                result.push(Edit::Remove { kind: kind.to_owned(), id: id.to_owned() });
            }
            "replace_asset" => {
                let id = item.get("id").and_then(Value::as_str).ok_or_else(edit_invalid)?;
                let bytes = if let Some(index) = item.get("buffer_index") {
                    let index = parse_u64(index)?;
                    let index = u32::try_from(index).map_err(|_| edit_invalid())?;
                    let value = buffer_value(buffers, index).map_err(|_| edit_invalid())?;
                    bytes_from_value(&value).map_err(|_| edit_invalid())?
                } else if let Some(values) = item.get("bytes") {
                    let values = values.as_array().ok_or_else(edit_invalid)?;
                    let mut bytes = Vec::with_capacity(values.len());
                    for value in values {
                        bytes.push(
                            value
                                .as_u64()
                                .and_then(|n| u8::try_from(n).ok())
                                .ok_or_else(edit_invalid)?,
                        );
                    }
                    bytes
                } else {
                    return Err(edit_invalid());
                };
                result.push(Edit::ReplaceAsset { id: id.to_owned(), bytes });
            }
            _ => return Err(edit_invalid()),
        }
    }
    Ok(result)
}

fn reply_for_output(
    plan: &Plan,
    blob: Blob,
    stream: bool,
    seq: u64,
) -> Result<Reply, Error> {
    let mut meta = json!({
        "counts": &plan.counts,
        "diagnostics": &plan.diagnostics,
    });
    if stream {
        let handle = next_handle();
        let length = blob.len();
        OUTPUTS.with(|outputs| outputs.borrow_mut().insert(handle, blob));
        storage::mark_persistent_since(seq);
        meta["stream"] = Value::Bool(true);
        meta["length"] = json!(length);
        Ok(Reply {
            json: to_json(&meta)?,
            bytes: None,
            handle: Some(handle),
            length: Some(length),
        })
    } else {
        let bytes = blob.bytes()?;
        Ok(Reply { json: to_json(&meta)?, bytes: Some(bytes), handle: None, length: None })
    }
}

fn dispatch(op: &str, json: &str, buffers: &Array, seq: u64) -> Result<Reply, Error> {
    match op {
        "formats" => {
            let formats = lcb_codecs::formats();
            Ok(Reply::json(to_json(&formats)?))
        }
        "detect" => {
            let request = parse_request(json)?;
            let input = build_input(&request, buffers)?;
            let detections = lcb_codecs::detect(&input)?;
            Ok(Reply::json(to_json(&detections)?))
        }
        "parse" => {
            let request = parse_request(json)?;
            let options = parse_options(&request, "options")?;
            let input = build_input(&request, buffers)?;
            let doc = lcb_codecs::parse(&input, &options)?;
            let handle = next_handle();
            let meta = json!({
                "handle": handle,
                "format": &doc.format,
                "diagnostics": &doc.diagnostics,
                "scope": &doc.scope,
                "encrypted": doc.encrypted,
            });
            DOCUMENTS.with(|documents| documents.borrow_mut().insert(handle, doc));
            storage::mark_persistent_since(seq);
            Ok(Reply::json(to_json(&meta)?))
        }
        "prepare" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let base_handle = optional_handle(&request, "base")?;
            let options = write_options(&request)?;
            let plan = DOCUMENTS.with(|documents| -> Result<Plan, Error> {
                let documents = documents.borrow();
                let doc = documents.get(&handle).ok_or_else(closed)?;
                let base = match base_handle {
                    Some(id) => Some(documents.get(&id).ok_or_else(closed)?),
                    None => None,
                };
                lcb_codecs::prepare(doc, base, &options)
            })?;
            let plan_handle = next_handle();
            let meta = json!({
                "handle": plan_handle,
                "counts": &plan.counts,
                "diagnostics": &plan.diagnostics,
                "format": plan.format(),
            });
            PLANS.with(|plans| plans.borrow_mut().insert(plan_handle, plan));
            storage::mark_persistent_since(seq);
            Ok(Reply::json(to_json(&meta)?))
        }
        "write" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let stream = request.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let plan = PLANS
                .with(|plans| plans.borrow().get(&handle).cloned())
                .ok_or_else(closed)?;
            let blob = lcb_codecs::render(&plan)?;
            reply_for_output(&plan, blob, stream, seq)
        }
        "convert" => {
            let request = parse_request(json)?;
            let options = write_options(&request)?;
            // Reject unavailable targets before touching or staging any input.
            lcb_codecs::validate_write_options(&options)?;
            let base_handle = optional_handle(&request, "base")?;
            if let Some(id) = base_handle {
                let present = DOCUMENTS.with(|documents| documents.borrow().contains_key(&id));
                if !present {
                    return Err(closed());
                }
            }
            let parse_options = parse_options(&request, "parse_options")?;
            let stream = request.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let input = build_input(&request, buffers)?;
            DOCUMENTS.with(|documents| -> Result<Reply, Error> {
                let documents = documents.borrow();
                let base = match base_handle {
                    Some(id) => Some(documents.get(&id).ok_or_else(closed)?),
                    None => None,
                };
                let doc = lcb_codecs::parse(&input, &parse_options)?;
                let plan = lcb_codecs::prepare(&doc, base, &options)?;
                let blob = lcb_codecs::render(&plan)?;
                reply_for_output(&plan, blob, stream, seq)
            })
        }
        "list" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let kind = string_field(&request, "kind")?;
            let offset = parse_usize(field(&request, "offset")?)?;
            let limit = parse_usize(field(&request, "limit")?)?;
            let entities = DOCUMENTS.with(|documents| -> Result<Vec<Entity>, Error> {
                let documents = documents.borrow();
                let doc = documents.get(&handle).ok_or_else(closed)?;
                doc.list(kind, offset, limit)
            })?;
            Ok(Reply::json(to_json(&entities)?))
        }
        "get" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let kind = string_field(&request, "kind")?;
            let id = string_field(&request, "id")?;
            let entity = DOCUMENTS.with(|documents| -> Result<Entity, Error> {
                let documents = documents.borrow();
                let doc = documents.get(&handle).ok_or_else(closed)?;
                doc.get(kind, id)
            })?;
            Ok(Reply::json(to_json(&entity)?))
        }
        "readAsset" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let id = string_field(&request, "id")?;
            let offset = parse_u64(field(&request, "offset")?)?;
            let length = parse_usize(field(&request, "length")?)?;
            let bytes = DOCUMENTS.with(|documents| -> Result<Vec<u8>, Error> {
                let documents = documents.borrow();
                let doc = documents.get(&handle).ok_or_else(closed)?;
                doc.read_asset(id, offset, length)
            })?;
            let mut reply = Reply::json(to_json(&json!({"length": bytes.len()}))?);
            reply.bytes = Some(bytes);
            Ok(reply)
        }
        "apply" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let edits_value = field(&request, "edits")?;
            let edits = DOCUMENTS.with(|documents| -> Result<Vec<Edit>, Error> {
                let documents = documents.borrow();
                let doc = documents.get(&handle).ok_or_else(closed)?;
                parse_edits(edits_value, doc, buffers)
            })?;
            DOCUMENTS.with(|documents| -> Result<(), Error> {
                let mut documents = documents.borrow_mut();
                let doc = documents.get_mut(&handle).ok_or_else(closed)?;
                doc.apply(edits)
            })?;
            Ok(Reply::json("{}".into()))
        }
        "readOutput" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let offset = parse_u64(field(&request, "offset")?)?;
            let length = parse_usize(field(&request, "length")?)?;
            let blob = OUTPUTS
                .with(|outputs| outputs.borrow().get(&handle).cloned())
                .ok_or_else(closed)?;
            let bytes = blob.read_at(offset, length)?;
            let mut reply = Reply::json(to_json(&json!({"length": bytes.len()}))?);
            reply.bytes = Some(bytes);
            Ok(reply)
        }
        "closeDocument" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let removed = DOCUMENTS.with(|documents| documents.borrow_mut().remove(&handle));
            if removed.is_none() {
                return Err(closed());
            }
            Ok(Reply::json("{}".into()))
        }
        "closePlan" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let removed = PLANS.with(|plans| plans.borrow_mut().remove(&handle));
            if removed.is_none() {
                return Err(closed());
            }
            Ok(Reply::json("{}".into()))
        }
        "closeOutput" => {
            let request = parse_request(json)?;
            let handle = parse_handle(field(&request, "handle")?)?;
            let removed = OUTPUTS.with(|outputs| outputs.borrow_mut().remove(&handle));
            if removed.is_none() {
                return Err(closed());
            }
            Ok(Reply::json("{}".into()))
        }
        _ => Err(Error::new("input.invalid", "Unknown operation")),
    }
}

#[wasm_bindgen::prelude::wasm_bindgen]
pub struct Engine;

#[wasm_bindgen::prelude::wasm_bindgen]
impl Engine {
    #[wasm_bindgen::prelude::wasm_bindgen(constructor)]
    pub fn new() -> Result<Engine, JsValue> {
        storage::install_factory();
        Ok(Engine)
    }

    pub fn call(&self, op: &str, json: &str, buffers: Array) -> Result<Object, JsValue> {
        let seq = storage::current_seq();
        let result = dispatch(op, json, &buffers, seq);
        storage::release_transients();
        match result {
            Ok(reply) => reply.into_js(),
            Err(error) => Err(js_error(error)),
        }
    }

    #[wasm_bindgen::prelude::wasm_bindgen(js_name = releaseStdLease)]
    pub fn release_std_lease(&self) {
        storage::release_transients();
    }
}

#[wasm_bindgen::prelude::wasm_bindgen(js_name = releaseStdLease)]
pub fn release_std_lease_export() {
    storage::release_transients();
}
