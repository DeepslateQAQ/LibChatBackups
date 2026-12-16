//! Wire parsing for the JSON arguments of the C ABI. Messages never repeat
//! caller data; only fixed descriptions and JSON error positions are returned.

use crate::invalid;
use lcb_codecs::{Edit, Entity, Error, Input, Output, ParseOptions, WriteOptions};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::PathBuf;

fn buffer<'a>(buffers: &[&'a [u8]], index: usize) -> Result<&'a [u8], Error> {
    buffers
        .get(index)
        .copied()
        .ok_or_else(|| invalid("A buffer index is out of range"))
}

fn buffer_index(value: &Value) -> Result<usize, Error> {
    let index = value
        .as_u64()
        .ok_or_else(|| invalid("A buffer index must be a non-negative integer"))?;
    usize::try_from(index).map_err(|_| invalid("A buffer index is out of range"))
}

fn text<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    message: &'static str,
) -> Result<&'a str, Error> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid(message))
}

fn path(object: &Map<String, Value>) -> Result<&str, Error> {
    let path = text(object, "path", "A path is required")?;
    if path.contains('\0') {
        return Err(invalid("A path cannot contain a NUL byte"));
    }
    Ok(path)
}

fn is_exact(map: &Map<String, Value>, keys: &[&str]) -> bool {
    map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key))
}

/// `{"path": "..."}`, `{"name": "...", "buffer_index": N}` or
/// `{"files": [{"name": "...", "buffer_index": N}, ...]}`.
pub(crate) fn input_from_json(value: &Value, buffers: &[&[u8]]) -> Result<Input, Error> {
    let map = value
        .as_object()
        .ok_or_else(|| invalid("The input must be a JSON object"))?;
    if is_exact(map, &["path"]) {
        return Ok(Input::Path(PathBuf::from(path(map)?)));
    }
    if is_exact(map, &["name", "buffer_index"]) {
        let name = text(map, "name", "A buffer name is required")?;
        let index = buffer_index(&map["buffer_index"])?;
        return Ok(Input::Bytes {
            name: name.to_owned(),
            bytes: buffer(buffers, index)?.to_vec(),
        });
    }
    if is_exact(map, &["files"]) {
        let entries = map["files"]
            .as_array()
            .filter(|entries| !entries.is_empty())
            .ok_or_else(|| invalid("The files array must contain at least one entry"))?;
        let mut files = Vec::with_capacity(entries.len());
        for entry in entries {
            let entry = entry
                .as_object()
                .filter(|entry| is_exact(entry, &["name", "buffer_index"]))
                .ok_or_else(|| invalid("Each file needs a name and buffer index"))?;
            let name = text(entry, "name", "A buffer name is required")?.to_owned();
            let index = buffer_index(&entry["buffer_index"])?;
            files.push((name, buffer(buffers, index)?.to_vec()));
        }
        return Ok(Input::Files(files));
    }
    Err(invalid("The input object does not have a supported shape"))
}

/// Parse options default when `options_json` is empty.
pub(crate) fn parse_options(bytes: &[u8]) -> Result<ParseOptions, Error> {
    if bytes.is_empty() {
        return Ok(ParseOptions::default());
    }
    let value = crate::json_value(bytes, "The parse options JSON is required")?;
    serde_json::from_value(value).map_err(|_| invalid("The parse options object is invalid"))
}

/// Write options are required and need a target format.
pub(crate) fn write_options(bytes: &[u8]) -> Result<WriteOptions, Error> {
    if bytes.is_empty() {
        return Err(invalid("Write options are required"));
    }
    let value = crate::json_value(bytes, "The write options JSON is required")?;
    let options: WriteOptions = serde_json::from_value(value)
        .map_err(|_| invalid("The write options object is invalid"))?;
    if options.format.trim().is_empty() {
        return Err(invalid("The write options require a target format"));
    }
    Ok(options)
}

/// `{"path": "...", "force": bool}` or `null` for returned bytes.
pub(crate) fn output_from_json(value: &Value) -> Result<Output, Error> {
    if value.is_null() {
        return Ok(Output::Bytes);
    }
    let map = value
        .as_object()
        .filter(|map| is_exact(map, &["path"]) || is_exact(map, &["path", "force"]))
        .ok_or_else(|| invalid("The output object needs a path and an optional force flag"))?;
    let force = match map.get("force") {
        None => false,
        Some(flag) => flag
            .as_bool()
            .ok_or_else(|| invalid("The force flag must be a boolean"))?,
    };
    Ok(Output::Path { path: PathBuf::from(path(map)?), force })
}

/// A JSON string argument such as `"conversation"`.
pub(crate) fn json_string(bytes: &[u8], required: &'static str) -> Result<String, Error> {
    let value = crate::json_value(bytes, required)?;
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid("A JSON string is required"))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WireEdit {
    Put { entity: Entity },
    Remove { kind: String, id: String },
    ReplaceAsset { id: String, buffer_index: usize },
}

/// Batch edits. `replace_asset` bytes are copied once from the referenced
/// caller buffer, which stays borrowed only for this call.
pub(crate) fn edits_from_json(bytes: &[u8], buffers: &[&[u8]]) -> Result<Vec<Edit>, Error> {
    if bytes.is_empty() {
        return Err(invalid("The edits JSON is required"));
    }
    let items: Vec<WireEdit> =
        serde_json::from_slice(bytes).map_err(|_| invalid("The edits array is invalid"))?;
    let mut edits = Vec::with_capacity(items.len());
    for item in items {
        edits.push(match item {
            WireEdit::Put { entity } => Edit::Put(entity),
            WireEdit::Remove { kind, id } => Edit::Remove { kind, id },
            WireEdit::ReplaceAsset { id, buffer_index } => Edit::ReplaceAsset {
                id,
                bytes: buffer(buffers, buffer_index)?.to_vec(),
            },
        });
    }
    Ok(edits)
}
