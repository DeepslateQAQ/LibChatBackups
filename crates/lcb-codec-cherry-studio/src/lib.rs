//! Cherry Studio desktop direct backups (v7). Only trusted schema resources
//! are used to construct the output database; the input is never mutated.
mod chat;
mod files;
mod layout;
mod links;
mod project;
mod rows;
mod schema;
mod settings;

use lcb_core::{Blob, Capabilities, Codec, Detection, Diagnostic, Document, Error, Input, ParseOptions, Plan, Registry, WriteOptions};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

const ID: &str = "cherry-studio";

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(Cherry))
}

struct Cherry;

impl Codec for Cherry {
    fn id(&self) -> &'static str { ID }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            write: true,
            versions: vec!["7".into()],
            containers: vec!["zip".into()],
            entities: rows::kinds().into_iter().map(str::to_owned).collect(),
            ..Default::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        layout::detect(input)
    }

    fn parse(&self, input: &Input, _: &ParseOptions) -> Result<Document, Error> {
        let (mut doc, db, resources) = layout::read(input)?;
        files::read(&mut doc, &db, resources)?;
        rows::read(&mut doc, &db)?;
        chat::read(&mut doc, &db)?;
        links::read(&mut doc, &db)?;
        Ok(doc)
    }

    fn project(&self, doc: &mut Document, options: &WriteOptions) -> Result<(), Error> {
        project::apply(doc, options)?;
        chat::project(doc)
    }

    fn prepare(&self, doc: &Document, options: &WriteOptions) -> Result<Plan, Error> {
        let mut doc = doc.clone();
        // The registry has already projected and, for a merge, rekeyed conflicts.
        project::remap_models(&mut doc)?;
        files::scrub_resources(&mut doc, options.exclude_credentials)?;
        files::project(&mut doc)?;
        links::validate(&doc)?;
        doc.validate()?;
        doc.diagnostics.push(Diagnostic::info(
            "restore_replaces_data", "backup",
            "Restoring this backup replaces the entire Cherry Studio database, cache and declared resources.",
        ));
        let doc = Arc::new(doc);
        let snapshot = doc.clone();
        Ok(Plan::new(&doc, options, move || encode(&snapshot)))
    }
}

fn encode(doc: &Document) -> Result<Blob, Error> {
    let db = schema::create()?;
    // Native graphs include forward and cyclic references. Commit checks the
    // complete graph before FTS rebuilding; a failure discards this private DB.
    db.batch("BEGIN; PRAGMA defer_foreign_keys = ON;")?;
    rows::write(doc, &db)?;
    files::write(doc, &db)?;
    links::write(doc, &db)?;
    chat::write(doc, &db)?;
    db.batch("COMMIT;")?;
    layout::write(doc, schema::finish(db)?)
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Cherry Studio data or resource declarations")
}

fn invalid_reference() -> Error {
    Error::new("edit.invalid", "Invalid Cherry Studio business record or reference")
}

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.as_str().filter(|s| !s.is_empty())
}

// cache.json properties use a reserved identity that cannot collide with a
// SQL preference (whose "cache:" keys are scoped during unpack).
fn cache_preference(e: &lcb_core::Entity) -> bool {
    e.kind == "preference" && e.id.starts_with("cache:")
}

fn stable_id(domain: &str, id: &str) -> String {
    let name = format!("urn:libchatbackups:cherry-studio/{domain}/{id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

#[cfg(test)]
mod tests;
