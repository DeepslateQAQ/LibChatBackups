//! Read-only codec for the standalone Grok personal export, not X account archives.
//!
//! Grok has a single backend JSON per export. The registry opens the primary
//! ZIP; files beside that JSON are interpreted only within its own prefix.
//! Neither nested archives nor URLs in responses are additional input sources.

mod assets;
mod backend;
mod parts;
mod records;
mod source;

#[cfg(test)]
mod tests;

use lcb_core::{Capabilities, Codec, Detection, Document, Error, Input, ParseOptions, Registry};

const ID: &str = "xai";
const BACKEND: &str = "prod-grok-backend.json";
const ASSETS: &str = "prod-mc-asset-server/";

/// Register the xAI import format. Writing uses the registry's read-only error.
pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(Grok))
}

struct Grok;

impl Codec for Grok {
    fn id(&self) -> &'static str {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            containers: ["json", "archive"].map(String::from).into(),
            entities: [
                "conversation", "message", "asset", "project", "task", "media_post", "extension",
            ]
            .map(String::from)
            .into(),
            ..Capabilities::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        let files = input.members()?;
        let Some(source) = source::select(input, &files)? else {
            return Ok(Detection::miss(ID));
        };
        Ok(source.detection())
    }

    fn parse(&self, input: &Input, options: &ParseOptions) -> Result<Document, Error> {
        if options.format.as_deref().is_some_and(|id| id != ID) {
            return Err(mismatch());
        }
        let files = input.members()?;
        let source = source::select(input, &files)?.ok_or_else(mismatch)?;
        source.parse(&files)
    }
}

fn mismatch() -> Error {
    Error::new("format.mismatch", "Expected a Grok backend export")
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Grok export record")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Conflicting Grok identities or relationships")
}
