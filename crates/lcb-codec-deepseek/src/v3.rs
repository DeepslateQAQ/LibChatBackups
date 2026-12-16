//! Indexed v3 exports: the session index defines order and ownership, not ZIP
//! order. Retain the session envelope and index row separately from the messages.
use crate::{assets::Assets, conflict, fragments, invalid, members, missing, nonempty, timestamp};
use crate::source::{records, Layout, Source, INDEX, MANIFEST};
use lcb_core::{scoped_id, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

fn session_id(row: &Value) -> Result<&str, Error> {
    let id = nonempty(&row["id"])?;
    if matches!(id, "." | "..") || id.contains(['/', '\\', '\0']) { return Err(invalid()); }
    Ok(id)
}

pub(super) fn session_path(path: &str) -> Option<&str> {
    path.strip_prefix("chat_sessions/")?.strip_suffix(".json").filter(|id| !id.contains('/'))
}

pub(super) fn read(source: &Source, doc: &mut Document, assets: &mut Assets<'_>) -> Result<(), Error> {
    doc.native["format_version"] = 3.into();
    if source.layout == Layout::Session {
        let name = &source.entries[0];
        let raw = source.files[name].json()?;
        return session(doc, assets, raw, &source.member(name), 0, None);
    }
    let mut manifest = source.files.get(MANIFEST).ok_or_else(missing)?.json()?;
    members::remove_account_fields(doc, &mut manifest);
    doc.native["manifest"] = manifest;
    doc.native["manifest_member"] = source.member(MANIFEST).into();
    doc.native["index_member"] = source.member(INDEX).into();
    let mut indexed = HashSet::new();
    records(source.files.get(INDEX).ok_or_else(missing)?, |pos, mut entry| {
        members::remove_account_fields(doc, &mut entry);
        let id = session_id(&entry)?;
        if !indexed.insert(id.to_owned()) { return Err(conflict()); }
        let path = format!("chat_sessions/{id}.json");
        let raw = source.files.get(&path).ok_or_else(missing)?.json()?;
        session(doc, assets, raw, &source.member(&path), pos, Some(entry))
    })?;
    // An unindexed session is not a forward-compatible sidecar. Dropping it
    // here would turn a truncated export into an apparently complete one.
    if source.files.keys().filter_map(|p| session_path(p)).any(|id| !indexed.contains(id)) {
        return Err(conflict());
    }
    Ok(())
}

fn session(doc: &mut Document, assets: &mut Assets<'_>, mut raw: Value, member: &str,
           position: usize, index: Option<Value>) -> Result<(), Error> {
    members::remove_account_fields(doc, &mut raw);
    let cid = session_id(&raw)?.to_owned();
    let Some(Value::Array(messages)) = raw.as_object_mut().and_then(|row| row.shift_remove("messages")) else {
        return Err(invalid());
    };
    if !matches!(raw.get("title"), Some(Value::Null | Value::String(_))) || !raw["pinned"].is_boolean() {
        return Err(invalid());
    }
    if let Some(entry) = &index {
        if entry["message_count"].as_u64().ok_or_else(invalid)? != messages.len() as u64
            || ["id", "title", "pinned", "inserted_at", "updated_at"].iter().any(|&key| entry.get(key) != raw.get(key)) {
            return Err(conflict());
        }
    }
    let active = match raw.get("current_message_id") {
        Some(Value::Null) => None,
        Some(number) => {
            let id = number.as_u64().ok_or_else(invalid)?;
            if messages.is_empty() && id == 0 { None } else { Some(id) }
        }
        None => return Err(invalid()),
    };
    let mut conversation = json!({
        "original_id":cid, "title":raw["title"], "is_pinned":raw["pinned"], "position":position,
        "active_node_id":active.map(|id| scoped_id(&cid, &id.to_string())), "source_member":member
    });
    timestamp(&mut conversation, "created", &raw["inserted_at"], true)?;
    timestamp(&mut conversation, "updated", &raw["updated_at"], true)?;
    if let Some(entry) = index {
        conversation["index_entry"] = entry;
        conversation["source_index"] = position.into();
    }
    conversation["native"] = raw;
    doc.push(Entity::new("conversation", &cid, conversation))?;

    // IDs are monotonic along an edge, but member order need not be a
    // topological sort. Check the graph without recursive parent walks.
    let mut roles = HashMap::with_capacity(messages.len());
    for message in &messages {
        let id = message["id"].as_u64().ok_or_else(invalid)?;
        let role = match message["role"].as_str() {
            Some("USER") => "user",
            Some("ASSISTANT") => "assistant",
            _ => return Err(invalid()),
        };
        if roles.insert(id, role).is_some() { return Err(conflict()); }
    }
    if active.is_some_and(|id| !roles.contains_key(&id)) { return Err(conflict()); }
    for (pos, mut message) in messages.into_iter().enumerate() {
        members::remove_account_fields(doc, &mut message);
        let id = message["id"].as_u64().ok_or_else(invalid)?;
        let role = roles[&id];
        let parent = match message.get("parent_id") {
            Some(Value::Null) if role == "user" => None,
            Some(parent) => {
                let p = parent.as_u64().ok_or_else(invalid)?;
                if p >= id || roles.get(&p).is_none_or(|&r| r == role) { return Err(conflict()); }
                Some(scoped_id(&cid, &p.to_string()))
            }
            None => return Err(invalid()),
        };
        if !matches!(message["status"].as_str(), Some("WIP" | "FINISHED" | "CONTENT_FILTER" | "FAILED"
            | "INCOMPLETE" | "CONTEXT_LENGTH_EXCEEDED" | "TIMEOUT"))
            || !message["thinking_enabled"].is_boolean() || !message["search_enabled"].is_boolean()
            || !message["accumulated_token_usage"].is_u64() {
            return Err(invalid());
        }
        let mid = scoped_id(&cid, &id.to_string());
        let mut data = json!({
            "original_id":id, "conversation_id":cid, "parent_id":parent, "position":pos,
            "source_member":member, "source_index":pos, "role":role
        });
        fragments::project(assets, &cid, &mid, &message, &mut data, true)?;
        data["native"] = message;
        doc.push(Entity::new("message", mid, data))?;
    }
    Ok(())
}
