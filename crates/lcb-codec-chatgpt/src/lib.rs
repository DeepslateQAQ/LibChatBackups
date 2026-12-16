//! Read-only importer for ChatGPT personal data exports. The registry stages the
//! primary ZIP; only ChatGPT's volume names can trigger another archive read.
mod assets;
mod conversation;
mod layout;
mod members;
mod parts;
#[cfg(test)]
mod tests;

use lcb_core::{Blob, Capabilities, Codec, Detection, Diagnostic, Document, Error, Input, ParseOptions, Registry};
use lcb_storage::{json_records, StorageError};
use serde_json::Value;

const ID: &str = "chatgpt";

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(ChatGpt))
}

struct ChatGpt;

impl Codec for ChatGpt {
    fn id(&self) -> &'static str {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            containers: ["json", "archive", "shards", "privacy_portal", "empty"]
                .map(String::from).into(),
            entities: ["conversation", "message", "asset", "artifact", "preference", "share", "extension"]
                .map(String::from).into(),
            ..Default::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        let Some(export) = layout::discover(input)? else {
            return Ok(Detection::miss(ID));
        };
        if export.container == "empty" {
            let mut hit = Detection::hit(ID, "empty", "Empty conversation array");
            hit.shared = true;
            return Ok(hit);
        }
        Ok(Detection::hit(ID, export.container, "ChatGPT mapping messages with author roles and typed content"))
    }

    fn parse(&self, input: &Input, options: &ParseOptions) -> Result<Document, Error> {
        if options.format.as_deref().is_some_and(|id| id != ID) {
            return Err(mismatch());
        }
        let export = layout::discover(input)?.ok_or_else(mismatch)?;
        if export.container == "empty" && options.format.is_none() {
            return Err(Error::new("format.ambiguous", "An empty array requires an explicit format"));
        }
        let mut doc = Document::new(ID);
        doc.scope.insert("chats".into());
        doc.native["container"] = export.container.into();
        if export.completeness_unknown {
            doc.diagnostics.push(Diagnostic::info(
                "source_completeness_unknown", "conversation",
                "The selected input does not establish whether all export volumes were included.",
            ));
        }
        let mut files = assets::Catalog::default();
        members::read(&mut doc, &mut files, export.companions)?;
        conversation::read(&mut doc, &mut files, export.shards)?;
        files.finish(&mut doc)?;
        Ok(doc)
    }
}

fn mismatch() -> Error {
    Error::new("format.mismatch", "Expected ChatGPT conversation records")
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid ChatGPT export record")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Conflicting ChatGPT records or references")
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

// Bridge the storage visitor without erasing an application error or its diagnostics.
fn records(blob: &Blob, mut visit: impl FnMut(usize, Value) -> Result<(), Error>) -> Result<(), Error> {
    let mut failure = None;
    let mut index = 0;
    let result = json_records(blob, false, |value| {
        if let Err(err) = visit(index, value) {
            failure = Some(err);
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
