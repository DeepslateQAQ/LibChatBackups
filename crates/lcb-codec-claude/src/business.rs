//! Projects, memories and standalone artifacts.
//!
//! These records are independent of the conversation tree. Each reader is
//! idempotent for the same entity across volumes: an identical duplicate adds
//! its source and a differing duplicate is a source conflict. A project may
//! first arrive from a project snapshot, so the full record enriches it.

use crate::{add_source, clock, conflict, invalid, nonempty, records, stamp};
use lcb_core::{Blob, Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};

pub(super) fn projects(doc: &mut Document, blob: &Blob, member: &str) -> Result<(), Error> {
    records(blob, |index, mut raw| {
        let uuid = nonempty(&raw["uuid"]).ok_or_else(invalid)?.to_owned();
        let name = match raw.get("name") {
            Some(Value::String(name)) if !name.trim().is_empty() => name.clone(),
            _ => return Err(invalid()),
        };
        let docs = match raw.get("docs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err(invalid()),
        };
        // The documents are separate entities; do not retain a second copy.
        if let Some(object) = raw.as_object_mut() {
            object.remove("docs");
        }
        let mut data = json!({
            "original_id": uuid, "name": name,
            "source_member": member, "source_index": index,
        });
        for (source, target) in [
            ("description", "description"),
            ("prompt_template", "prompt_template"),
        ] {
            if let Some(value) = raw.get(source).filter(|value| !value.is_null()) {
                data[target] = value.as_str().ok_or_else(invalid)?.into();
            }
        }
        for (source, target) in [
            ("is_private", "private"),
            ("is_starter_project", "is_starter_project"),
        ] {
            if let Some(value) = raw.get(source).filter(|value| !value.is_null()) {
                data[target] = value.as_bool().ok_or_else(invalid)?.into();
            }
        }
        stamp(&mut data, &raw, "created_at", "created")?;
        stamp(&mut data, &raw, "updated_at", "updated")?;
        data["native"] = raw;
        upsert_project(doc, &uuid, data)?;
        for document in &docs {
            project_document(doc, &uuid, document, member, index)?;
        }
        Ok(())
    })
}

/// A snapshot carries only the project identity. A later full project record
/// fills the remaining fields; a contradictory name is a source conflict.
pub(super) fn project_from_snapshot(
    doc: &mut Document,
    project: &Value,
    member: &str,
) -> Result<(), Error> {
    let uuid = nonempty(&project["uuid"]).ok_or_else(invalid)?.to_owned();
    let name = match project.get("name") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.clone(),
        _ => return Err(invalid()),
    };
    let data = json!({
        "original_id": uuid, "name": name,
        "source_member": member, "native": project,
    });
    upsert_project(doc, &uuid, data)
}

fn upsert_project(doc: &mut Document, id: &str, data: Value) -> Result<(), Error> {
    if let Some(index) = doc
        .entities
        .iter()
        .position(|entity| entity.kind == "project" && entity.id == id)
    {
        let old = &mut doc.entities[index].data;
        if old["name"] != data["name"] {
            return Err(conflict());
        }
        for (key, value) in data.as_object().into_iter().flatten() {
            if old.get(key).is_none_or(Value::is_null) {
                old[key.as_str()] = value.clone();
            }
        }
        let incoming = data["native"].as_object().map_or(0, serde_json::Map::len);
        let current = old["native"].as_object().map_or(0, serde_json::Map::len);
        if incoming > current {
            old["native"] = data["native"].clone();
        }
        if let Some(member) = data["source_member"].as_str() {
            add_source(old, member, data["source_index"].as_u64().unwrap_or(0) as usize);
        }
        return Ok(());
    }
    doc.push(Entity::new("project", id, data))
}

fn project_document(
    doc: &mut Document,
    project: &str,
    raw: &Value,
    member: &str,
    index: usize,
) -> Result<(), Error> {
    if !raw.is_object() {
        return Err(invalid());
    }
    let uuid = nonempty(&raw["uuid"]).ok_or_else(invalid)?.to_owned();
    let name = raw["filename"]
        .as_str()
        .or_else(|| raw["name"].as_str())
        .ok_or_else(invalid)?;
    if name.trim().is_empty() {
        return Err(invalid());
    }
    let mut data = json!({
        "project_id": project, "original_id": uuid, "name": name,
        "source_member": member, "source_index": index,
    });
    if let Some(content) = raw.get("content").filter(|value| !value.is_null()) {
        data["content"] = content.as_str().ok_or_else(invalid)?.into();
    }
    stamp(&mut data, raw, "created_at", "created")?;
    stamp(&mut data, raw, "updated_at", "updated")?;
    data["native"] = raw.clone();
    merge_entity(doc, Entity::new("document", uuid, data))
}

pub(super) fn memories(doc: &mut Document, blob: &Blob, member: &str) -> Result<(), Error> {
    records(blob, |index, raw| {
        let account = nonempty(&raw["account_uuid"]).ok_or_else(invalid)?.to_owned();
        if let Some(value) = raw.get("conversations_memory").filter(|value| !value.is_null()) {
            let text = value.as_str().ok_or_else(invalid)?;
            memory(doc, &account, Scope::Account, None, None, text, None, member, index)?;
        }
        if let Some(value) = raw.get("project_memories").filter(|value| !value.is_null()) {
            let projects = value.as_object().ok_or_else(invalid)?;
            for (project, text) in projects {
                let text = text.as_str().ok_or_else(invalid)?;
                memory(
                    doc,
                    &account,
                    Scope::Project,
                    Some(project),
                    None,
                    text,
                    None,
                    member,
                    index,
                )?;
            }
        }
        if let Some(value) = raw.get("memory_files").filter(|value| !value.is_null()) {
            let files = value.as_array().ok_or_else(invalid)?;
            for file in files {
                let path = file["path"].as_str().filter(|path| !path.is_empty()).ok_or_else(invalid)?;
                let text = file["content"].as_str().ok_or_else(invalid)?;
                let mut updated = None;
                if let Some(value) = file.get("updated_at").filter(|value| !value.is_null()) {
                    updated = Some((value, clock(value)?.ok_or_else(invalid)?));
                }
                memory(
                    doc,
                    &account,
                    Scope::File,
                    None,
                    Some(path),
                    text,
                    updated,
                    member,
                    index,
                )?;
            }
        }
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum Scope {
    Account,
    Project,
    File,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Project => "project",
            Self::File => "file",
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn memory(
    doc: &mut Document,
    account: &str,
    scope: Scope,
    project: Option<&str>,
    path: Option<&str>,
    text: &str,
    updated: Option<(&Value, i64)>,
    member: &str,
    index: usize,
) -> Result<(), Error> {
    // Target memory layouts require active, non-blank entries with global or
    // assistant scope. Claude has no local assistant, so every source memory
    // maps to one shared entry and keeps its Claude scope alongside.
    if text.trim().is_empty() {
        doc.diagnostics.push(
            Diagnostic::loss(
                "memory_blank_content_unsupported",
                "memory",
                "A blank Claude memory was omitted.",
            )
            .counted(1),
        );
        return Ok(());
    }
    let key = project.or(path).unwrap_or("");
    let id = format!("claude:memory:{account}:{}:{key}", scope.name());
    let kind = if path == Some("/profile.md") { "identity" } else { "instruction" };
    let mut data = json!({
        "scope": "global", "claude_scope": scope.name(),
        "content": text, "text": text,
        "type": kind, "status": "active", "source": "manual",
        "source_member": member, "source_index": index,
    });
    if let Some(project) = project {
        data["project_id"] = project.into();
    }
    if let Some(path) = path {
        data["path"] = path.into();
    }
    if let Some((raw_time, micros)) = updated {
        data["updated_at"] = raw_time.clone();
        data["updated_us"] = micros.into();
        data["updated_ms"] = micros.div_euclid(1000).into();
    }
    merge_entity(doc, Entity::new("memory_entry", id, data))
}

pub(super) fn artifacts(doc: &mut Document, blob: &Blob, member: &str) -> Result<(), Error> {
    records(blob, |index, raw| {
        let uuid = nonempty(&raw["uuid"]).ok_or_else(invalid)?.to_owned();
        let mut data = json!({
            "kind": "artifact", "original_id": uuid,
            "source_member": member, "source_index": index,
        });
        for (source, target) in [
            ("title", "title"),
            ("type", "type"),
            ("url", "url"),
            ("content", "content"),
        ] {
            if let Some(value) = raw.get(source).filter(|value| !value.is_null()) {
                data[target] = value.as_str().ok_or_else(invalid)?.into();
            }
        }
        stamp(&mut data, &raw, "created_at", "created")?;
        stamp(&mut data, &raw, "updated_at", "updated")?;
        data["native"] = raw;
        merge_entity(doc, Entity::new("artifact", uuid, data))
    })
}

/// Merge an identical duplicate; a differing duplicate is a source conflict.
fn merge_entity(doc: &mut Document, entity: Entity) -> Result<(), Error> {
    if let Some(index) = doc
        .entities
        .iter()
        .position(|old| old.kind == entity.kind && old.id == entity.id)
    {
        let old = &mut doc.entities[index].data;
        if comparable(old) != comparable(&entity.data) {
            return Err(conflict());
        }
        if let Some(member) = entity.data["source_member"].as_str() {
            add_source(old, member, entity.data["source_index"].as_u64().unwrap_or(0) as usize);
        }
        return Ok(());
    }
    doc.push(entity)
}

/// Provenance differs between volumes; every business value must not.
fn comparable(data: &Value) -> Value {
    let mut copy = data.clone();
    if let Some(object) = copy.as_object_mut() {
        object.remove("source_member");
        object.remove("source_index");
        object.remove("additional_sources");
    }
    copy
}
