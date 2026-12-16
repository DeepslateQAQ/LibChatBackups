//! Normalize response trees without selecting a branch. Source order is
//! independent of timestamps and of the order in which parents are defined.

use crate::{conflict, invalid, parts, source::Import};
use chrono::DateTime;
use lcb_core::{parse_ms, scoped_id, Entity, Error};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn optional_id(value: &Value) -> Result<Option<&str>, Error> {
    if value.is_null() {
        Ok(None)
    } else {
        identifier(value).map(Some).ok_or_else(invalid)
    }
}

pub(super) fn array(value: &Value) -> Result<&[Value], Error> {
    match value {
        Value::Null => Ok(&[]),
        Value::Array(items) => Ok(items),
        _ => Err(invalid()),
    }
}

pub(super) fn timestamps(data: &mut Value, raw: &Value) -> Result<(), Error> {
    for (source, field) in [
        ("create_time", "created"), ("modify_time", "updated"),
        ("update_time", "updated"), ("finish_time", "finished"),
    ] {
        let Some(time) = raw.get(source).filter(|v| !v.is_null()) else { continue };
        let date = time.get("$date").unwrap_or(time);
        let plain = date.get("$numberLong").unwrap_or(date);
        let precise = plain.as_str().and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok());
        let ms = precise.as_ref().map(|t| t.timestamp_micros() / 1000)
            .or_else(|| parse_ms(plain)).ok_or_else(invalid)?;
        let us = precise.map(|t| t.timestamp_micros()).or_else(|| ms.checked_mul(1000));
        data[format!("{field}_raw")] = time.clone();
        data[format!("{field}_ms")] = ms.into();
        if let Some(us) = us {
            data[format!("{field}_us")] = us.into();
        }
    }
    Ok(())
}

fn copy_fields(data: &mut Value, raw: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = raw.get(key) {
            data[key] = value.clone();
        }
    }
}

// Some exports carry both `id` and `conversation_id`; they refer to the
// same conversation. A conflicting owner must never redirect a response.
fn conversation_id(raw: &Value) -> Result<&str, Error> {
    let id = optional_id(&raw["id"])?;
    let alias = optional_id(&raw["conversation_id"])?;
    if id.is_some() && alias.is_some() && id != alias {
        return Err(conflict());
    }
    id.or(alias).ok_or_else(invalid)
}

// Each explicit ancestry path is also evidence about the edges of earlier
// generations. Collect these constraints first so path-only and out-of-order
// responses work without a recursive walk. Registry validates the final graph.
fn parents<'a>(cid: &str, rows: &'a [Value]) -> Result<HashMap<&'a str, Option<&'a str>>, Error> {
    let mut edges = HashMap::with_capacity(rows.len());
    let mut link = |child, parent| {
        if Some(child) == parent || edges.insert(child, parent).is_some_and(|old| old != parent) {
            return Err(conflict());
        }
        Ok(())
    };
    for row in rows {
        let raw = &row["response"];
        let id = identifier(&raw["_id"]).ok_or_else(invalid)?;
        if optional_id(&raw["conversation_id"])?.is_some_and(|owner| owner != cid) {
            return Err(conflict());
        }
        let path = array(&raw["path"])?;
        let ancestors = if path.last().and_then(identifier) == Some(id) {
            &path[..path.len() - 1]
        } else {
            path
        };
        let mut parent = None;
        for ancestor in ancestors {
            let key = identifier(ancestor).ok_or_else(invalid)?;
            if parent.is_some() {
                link(key, parent)?;
            }
            parent = Some(key);
        }
        if parent.is_some() {
            link(id, parent)?;
        }
        if let Some(value) = raw.get("parent_response_id") {
            link(id, optional_id(value)?)?;
        }
    }
    Ok(edges)
}

pub(super) fn conversation(import: &mut Import<'_>, index: usize, mut record: Value) -> Result<(), Error> {
    let object = record.as_object_mut().ok_or_else(invalid)?;
    let raw = object.shift_remove("conversation").ok_or_else(invalid)?;
    let Some(Value::Array(rows)) = object.shift_remove("responses") else { return Err(invalid()) };
    let cid = conversation_id(&raw)?.to_owned();
    let active = optional_id(&raw["leaf_response_id"])?.map(|id| scoped_id(&cid, id));
    let mut data = json!({
        "original_id":cid, "active_node_id":active, "position":index,
        "source_member":import.member, "source_index":index
    });
    if !raw["title"].is_null() && !raw["title"].is_string()
        || !raw["starred"].is_null() && !raw["starred"].is_boolean()
    {
        return Err(invalid());
    }
    timestamps(&mut data, &raw)?;
    copy_fields(&mut data, &raw, &[
        "title", "starred", "archived", "is_pinned", "summary", "project_id", "temporary",
    ]);
    data["native"] = raw;
    if !object.is_empty() {
        data["native_wrapper"] = record;
    }
    import.doc.push(Entity::new("conversation", &cid, data))?;

    let edges = parents(&cid, &rows)?;
    // Move the raw JSON (including new provider fields) into its owner rather
    // than storing a second complete transcript on the conversation.
    let parent_ids: Vec<_> = rows.iter().map(|row| {
        identifier(&row["response"]["_id"]).and_then(|id| edges.get(id).copied().flatten())
            .map(|parent| scoped_id(&cid, parent))
    }).collect();
    for (position, (wrapper, parent)) in rows.into_iter().zip(parent_ids).enumerate() {
        message(import, &cid, index, position, parent, wrapper)?;
    }
    Ok(())
}

fn message(
    import: &mut Import<'_>, cid: &str, index: usize, position: usize,
    parent: Option<String>, mut wrapper: Value,
) -> Result<(), Error> {
    let raw = wrapper.as_object_mut().and_then(|w| w.shift_remove("response")).ok_or_else(invalid)?;
    let original = identifier(&raw["_id"]).ok_or_else(invalid)?;
    let mid = scoped_id(cid, original);
    let sender = identifier(&raw["sender"]).ok_or_else(invalid)?;
    let role = match sender.trim().to_ascii_lowercase().as_str() {
        "human" | "user" => "user",
        "system" => "system",
        "tool" => "tool",
        // The export also uses model names (e.g. grok-4) as assistant senders.
        _ => "assistant",
    };
    let mut data = json!({
        "original_id":original, "conversation_id":cid, "parent_id":parent,
        "role":role, "sender":sender, "position":position, "source_member":import.member,
        "source_index":index, "response_index":position
    });
    if let Some(model) = identifier(&raw["model"]) {
        data["model_id"] = model.into();
        data["model_snapshot"] = json!({"id":model, "name":model});
    } else if !raw["model"].is_null() && !raw["model"].is_string() {
        return Err(invalid());
    }
    timestamps(&mut data, &raw)?;
    copy_fields(&mut data, &raw, &["status", "path", "generated_image_urls", "citations"]);
    parts::read(import, &mid, &raw, &mut data)?;
    data["native"] = raw;
    data["native_wrapper"] = wrapper;
    import.doc.push(Entity::new("message", mid, data))
}

pub(super) fn business(
    import: &mut Import<'_>, key: &str, index: usize, mut record: Value,
) -> Result<(), Error> {
    let (kind, id_key, fields): (&str, &str, &[&str]) = match key {
        "projects" => ("project", "project_id", &[
            "name", "title", "description", "summary", "conversation_ids", "instructions", "document_ids",
        ]),
        "tasks" => ("task", "task_id", &[
            "name", "title", "prompt", "enabled", "status", "project_id", "conversation_id", "schedule",
        ]),
        "media_posts" => ("media_post", "post_id", &[
            "original_prompt", "media_type", "link", "title", "conversation_id", "project_id",
        ]),
        _ => return Err(invalid()),
    };
    let raw = if record[kind].is_object() {
        record.as_object_mut().and_then(|w| w.shift_remove(kind)).ok_or_else(invalid)?
    } else {
        record.take()
    };
    let id = identifier(&raw["id"]).or_else(|| identifier(&raw[id_key]))
        .or_else(|| identifier(&raw["_id"])).ok_or_else(invalid)?.to_owned();
    let mut data = json!({"original_id":id, "source_member":import.member, "source_index":index});
    copy_fields(&mut data, &raw, fields);
    timestamps(&mut data, &raw)?;
    if kind == "media_post" {
        import.assets.post(&mut import.doc, &raw, &id)?;
        data["asset_id"] = id.as_str().into();
    }
    if !record.is_null() {
        data["native_wrapper"] = record;
    }
    data["native"] = raw;
    import.doc.push(Entity::new(kind, id, data))
}
