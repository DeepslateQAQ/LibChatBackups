//! Offline, import-only reader for DeepSeek mapping exports and v3 session archives.
mod assets;
mod fragments;
mod legacy;
mod members;
mod source;
mod v3;

use chrono::DateTime;
use lcb_core::{Capabilities, Codec, Detection, Diagnostic, Document, Error, Input, ParseOptions, Registry};
use serde_json::{json, Value};
use source::Layout;

const ID: &str = "deepseek";

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(DeepSeek))
}

struct DeepSeek;

impl Codec for DeepSeek {
    fn id(&self) -> &'static str {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            versions: vec!["legacy".into(), "3".into()],
            containers: ["json", "archive", "shards", "empty"].map(String::from).into(),
            entities: vec!["conversation".into(), "message".into(), "asset".into(), "extension".into()],
            ..Default::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        let Some(source) = source::locate(input)? else {
            return Ok(Detection::miss(ID));
        };
        let mut result = match source.layout {
            Layout::Empty => {
                let mut hit = Detection::hit(ID, "empty", "Empty conversation array");
                hit.shared = true;
                hit
            }
            Layout::Legacy => Detection::hit(ID, source.container, "Timestamped mapping with DeepSeek message fragments"),
            Layout::Archive => Detection::hit(ID, source.container, "DeepSeek export manifest and session layout"),
            Layout::Session => Detection::hit(ID, source.container, "DeepSeek session with typed message fragments"),
        };
        if matches!(source.layout, Layout::Archive | Layout::Session) {
            result.format_version = Some(3);
        }
        Ok(result)
    }

    fn parse(&self, input: &Input, options: &ParseOptions) -> Result<Document, Error> {
        if options.format.as_deref().is_some_and(|format| format != ID) {
            return Err(mismatch());
        }
        let source = source::locate(input)?.ok_or_else(mismatch)?;
        if source.layout == Layout::Empty && options.format.is_none() {
            return Err(Error::new("format.ambiguous", "An empty array requires an explicit source format"));
        }
        let mut doc = Document::new(ID);
        doc.scope.insert("chats".into());
        doc.native["container"] = source.container.into();
        if source.layout != Layout::Archive {
            doc.diagnostics.push(Diagnostic::info(
                "source_completeness_unknown", "conversation",
                "The export has no index declaring the complete conversation set.",
            ));
        }
        let mut assets = assets::Assets::new(&source);
        match source.layout {
            Layout::Empty | Layout::Legacy => legacy::read(&source, &mut doc, &mut assets)?,
            Layout::Archive | Layout::Session => v3::read(&source, &mut doc, &mut assets)?,
        }
        members::read(&source, &mut doc, &mut assets)?;
        assets.finish(&mut doc)?;
        Ok(doc)
    }
}

fn mismatch() -> Error {
    Error::new("format.mismatch", "Input is not a DeepSeek export")
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid DeepSeek export data")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Inconsistent DeepSeek records or message tree")
}

fn missing() -> Error {
    Error::new("input.missing_part", "A required DeepSeek export member is missing")
}

fn nonempty(value: &Value) -> Result<&str, Error> {
    value.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(invalid)
}

// Keep the source clock (including the zone and any sub-microsecond digits),
// alongside the two portable integer views. Never round via a floating point epoch.
fn timestamp(data: &mut Value, field: &str, value: &Value, utc: bool) -> Result<(), Error> {
    let text = nonempty(value)?;
    if utc && (!text.ends_with('Z') || text.as_bytes().get(10) != Some(&b'T')) {
        return Err(invalid());
    }
    let parsed = DateTime::parse_from_rfc3339(text).map_err(|_| invalid())?;
    let us = parsed.timestamp_micros();
    data[format!("{field}_raw")] = value.clone();
    data[format!("{field}_us")] = json!(us);
    data[format!("{field}_ms")] = json!(us / 1000);
    Ok(())
}

#[cfg(test)]
mod tests;
