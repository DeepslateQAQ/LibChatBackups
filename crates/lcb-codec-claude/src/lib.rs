//! Read-only importer for local Claude personal exports and project snapshots.
mod business;
mod content;
mod conversation;
mod layout;
mod source;

#[cfg(test)]
mod tests;

use chrono::DateTime;
use lcb_core::{
    Blob, Capabilities, Codec, Detection, Document, Error, Input, ParseOptions, Registry,
};
use lcb_storage::{json_records, StorageError};
use serde_json::Value;

const ID: &str = "claude";

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(Claude))
}

struct Claude;

impl Codec for Claude {
    fn id(&self) -> &'static str {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            containers: ["json", "archive", "volumes", "project_snapshot", "empty"]
                .map(String::from)
                .into(),
            entities: [
                "conversation",
                "message",
                "project",
                "document",
                "memory_entry",
                "artifact",
                "asset",
            ]
            .map(String::from)
            .into(),
            ..Capabilities::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        let Some(source) = source::select(input)? else {
            return Ok(Detection::miss(ID));
        };
        Ok(source.detection())
    }

    fn parse(&self, input: &Input, options: &ParseOptions) -> Result<Document, Error> {
        if options.format.as_deref().is_some_and(|format| format != ID) {
            return Err(mismatch());
        }
        let source = source::select(input)?.ok_or_else(mismatch)?;
        if source.is_empty() && options.format.as_deref() != Some(ID) {
            return Err(Error::new(
                "format.ambiguous",
                "An empty array requires an explicit source format",
            ));
        }
        source.parse()
    }
}

fn mismatch() -> Error {
    Error::new("format.mismatch", "Expected a Claude personal export or project snapshot")
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Claude export record")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Conflicting Claude records or references")
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

/// Visit one record of a JSON array without erasing an application error or
/// its diagnostics.
fn records(
    blob: &Blob,
    mut visit: impl FnMut(usize, Value) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut failure = None;
    let mut index = 0;
    let result = json_records(blob, false, |value| {
        if let Err(error) = visit(index, value) {
            failure = Some(error);
            return Err(StorageError::new("input.invalid", "Record rejected"));
        }
        index += 1;
        Ok(())
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(result?),
    }
}

/// Parse one RFC 3339 clock. Claude writes microseconds in ISO strings.
fn clock(value: &Value) -> Result<Option<i64>, Error> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => DateTime::parse_from_rfc3339(text)
            .map(|time| Some(time.timestamp_micros()))
            .map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

/// Copy a source clock as its raw value plus the portable microsecond and
/// millisecond fields used by the shared model.
fn stamp(data: &mut Value, raw: &Value, field: &str, prefix: &str) -> Result<(), Error> {
    let Some(value) = raw.get(field).filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let micros = clock(value)?.ok_or_else(invalid)?;
    data[format!("{prefix}_raw")] = value.clone();
    data[format!("{prefix}_us")] = micros.into();
    data[format!("{prefix}_ms")] = micros.div_euclid(1000).into();
    Ok(())
}

/// Record another member that carried the same entity unchanged.
fn add_source(data: &mut Value, member: &str, index: usize) {
    if member.is_empty() {
        return;
    }
    let source = serde_json::json!({"member": member, "index": index});
    if data.get("additional_sources").is_none_or(Value::is_null) {
        data["additional_sources"] = Value::Array(Vec::new());
    }
    if let Some(list) = data["additional_sources"].as_array_mut() {
        if !list.contains(&source) {
            list.push(source);
        }
    }
}
