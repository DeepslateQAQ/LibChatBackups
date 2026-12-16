//! Conversation and message trees from personal exports and project snapshots.
//!
//! Claude writes `chat_messages` with an optional `parent_message_uuid`. A
//! zero UUID is the root sentinel; a conversation without parent pointers is a
//! source-ordered chain. Message bodies are projected by `content::parts`, so
//! this module never reinterprets blocks, attachments or artifacts.

use crate::business;
use crate::content;
use crate::{add_source, conflict, invalid, nonempty, records, stamp};
use lcb_core::{scoped_id, Blob, Document, Entity, Error};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

struct Tree {
    parents: Vec<Option<usize>>,
    index: HashMap<String, usize>,
}

pub(super) fn read(doc: &mut Document, blob: &Blob, member: &str) -> Result<(), Error> {
    records(blob, |index, raw| conversation(doc, raw, member, index))
}

fn conversation(
    doc: &mut Document,
    raw: Value,
    member: &str,
    index: usize,
) -> Result<(), Error> {
    if !raw.is_object() {
        return Err(invalid());
    }
    let cid = nonempty(&raw["uuid"]).ok_or_else(invalid)?.to_owned();
    let rows = raw["chat_messages"].as_array().ok_or_else(invalid)?;
    if doc.find("conversation", &cid).is_some() {
        if same(doc, &cid, &raw, rows, "chat_messages")? {
            duplicate(doc, &cid, rows, member, index)?;
            return Ok(());
        }
        return Err(conflict());
    }
    build(doc, &cid, &raw, rows, member, index)
}

/// A project snapshot carries one conversation and its project identity.
pub(super) fn snapshot(doc: &mut Document, blob: &Blob, member: &str) -> Result<(), Error> {
    let raw = blob.json()?;
    if !raw.is_object() {
        return Err(invalid());
    }
    let cid = nonempty(&raw["uuid"]).ok_or_else(invalid)?.to_owned();
    let rows = raw["messages"].as_array().ok_or_else(invalid)?;
    business::project_from_snapshot(doc, &raw["project"], member)?;
    if doc.find("conversation", &cid).is_some() {
        if same(doc, &cid, &raw, rows, "messages")? {
            // A snapshot is one object, so its provenance index is always zero.
            duplicate(doc, &cid, rows, member, 0)?;
            return Ok(());
        }
        return Err(conflict());
    }
    build_snapshot(doc, &cid, &raw, rows, member)
}

fn build(
    doc: &mut Document,
    cid: &str,
    raw: &Value,
    rows: &[Value],
    member: &str,
    index: usize,
) -> Result<(), Error> {
    let tree = tree(rows)?;
    let active = active(raw, cid, &tree)?;
    let mut data = json!({
        "original_id": cid, "source_member": member, "source_index": index,
        "active_node_id": active,
    });
    if let Some(title) = text(raw, "name")?.or(text(raw, "title")?) {
        data["title"] = title.into();
    }
    if let Some(summary) = text(raw, "summary")? {
        data["summary"] = summary.into();
    }
    if let Some(starred) = raw.get("is_starred").filter(|value| !value.is_null()) {
        data["starred"] = starred.as_bool().ok_or_else(invalid)?.into();
    }
    if let Some(model) = text(raw, "model")? {
        data["model"] = model.into();
    }
    if let Some(project) = nonempty(&raw["project_uuid"]) {
        data["project_id"] = project.into();
    }
    stamp(&mut data, raw, "created_at", "created")?;
    stamp(&mut data, raw, "updated_at", "updated")?;
    data["native"] = native_without(raw, "chat_messages");
    doc.push(Entity::new("conversation", cid, data))?;
    for (position, row) in rows.iter().enumerate() {
        push_message(doc, cid, &tree, rows, position, row, member, index)?;
    }
    Ok(())
}

fn build_snapshot(
    doc: &mut Document,
    cid: &str,
    raw: &Value,
    rows: &[Value],
    member: &str,
) -> Result<(), Error> {
    let tree = tree(rows)?;
    let active = active(raw, cid, &tree)?;
    let mut data = json!({
        "original_id": cid, "source_member": member, "source_index": 0,
        "active_node_id": active,
    });
    if let Some(title) = text(raw, "title")?.or(text(raw, "name")?) {
        data["title"] = title.into();
    }
    if let Some(summary) = text(raw, "summary")? {
        data["summary"] = summary.into();
    }
    if let Some(starred) = raw.get("is_starred").filter(|value| !value.is_null()) {
        data["starred"] = starred.as_bool().ok_or_else(invalid)?.into();
    }
    if let Some(model) = text(raw, "model")? {
        data["model"] = model.into();
    }
    if let Some(project) = nonempty(&raw["project"]["uuid"]) {
        data["project_id"] = project.into();
    }
    stamp(&mut data, raw, "created_at", "created")?;
    stamp(&mut data, raw, "updated_at", "updated")?;
    data["native"] = native_without(raw, "messages");
    doc.push(Entity::new("conversation", cid, data))?;
    for (position, row) in rows.iter().enumerate() {
        push_snapshot_message(doc, cid, &tree, rows, position, row, member)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_message(
    doc: &mut Document,
    cid: &str,
    tree: &Tree,
    rows: &[Value],
    position: usize,
    row: &Value,
    member: &str,
    index: usize,
) -> Result<(), Error> {
    let uuid = nonempty(&row["uuid"]).ok_or_else(invalid)?;
    let parent = parent_id(cid, tree, rows, position);
    let mut data = json!({
        "conversation_id": cid, "original_id": uuid, "parent_id": parent,
        "position": position, "role": role(row)?,
        "source_member": member, "source_index": index,
    });
    if let Some(sender) = text(row, "sender")? {
        data["sender"] = sender.into();
    }
    stamp(&mut data, row, "created_at", "created")?;
    stamp(&mut data, row, "updated_at", "updated")?;
    data["parts"] = Value::Array(content::parts(row, doc, cid, uuid)?);
    data["native"] = row.clone();
    doc.push(Entity::new("message", scoped_id(cid, uuid), data))
}

#[allow(clippy::too_many_arguments)]
fn push_snapshot_message(
    doc: &mut Document,
    cid: &str,
    tree: &Tree,
    rows: &[Value],
    position: usize,
    row: &Value,
    member: &str,
) -> Result<(), Error> {
    let uuid = nonempty(&row["uuid"]).ok_or_else(invalid)?;
    let parent = parent_id(cid, tree, rows, position);
    let mut data = json!({
        "conversation_id": cid, "original_id": uuid, "parent_id": parent,
        "position": position, "role": role(row)?,
        "source_member": member, "source_index": 0,
    });
    if let Some(sender) = text(row, "sender")? {
        data["sender"] = sender.into();
    }
    stamp(&mut data, row, "updated_at", "updated")?;
    stamp(&mut data, row, "created_at", "created")?;
    if data.get("created_raw").is_none() {
        stamp(&mut data, &row["content"], "timestamp", "created")?;
    }
    for (source, target) in [
        ("turnInputTokens", "input_tokens"),
        ("turnOutputTokens", "output_tokens"),
    ] {
        if let Some(value) = row["content"].get(source).filter(|value| !value.is_null()) {
            data[target] = value.as_u64().ok_or_else(invalid)?.into();
        }
    }
    data["parts"] = Value::Array(content::parts(row, doc, cid, uuid)?);
    data["native"] = row.clone();
    doc.push(Entity::new("message", scoped_id(cid, uuid), data))
}

fn parent_id(cid: &str, tree: &Tree, rows: &[Value], position: usize) -> Option<String> {
    tree.parents[position]
        .and_then(|parent| nonempty(&rows[parent]["uuid"]))
        .map(|parent| scoped_id(cid, parent))
}

fn active(raw: &Value, cid: &str, tree: &Tree) -> Result<Option<String>, Error> {
    let Some(value) = raw.get("current_leaf_message_uuid").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let leaf = value.as_str().ok_or_else(invalid)?;
    if zero(leaf) {
        return Ok(None);
    }
    if !tree.index.contains_key(leaf) {
        return Err(conflict());
    }
    Ok(Some(scoped_id(cid, leaf)))
}

fn tree(rows: &[Value]) -> Result<Tree, Error> {
    let mut index = HashMap::with_capacity(rows.len());
    for (position, row) in rows.iter().enumerate() {
        if !row.is_object() {
            return Err(invalid());
        }
        let uuid = nonempty(&row["uuid"]).ok_or_else(invalid)?;
        if index.insert(uuid.to_owned(), position).is_some() {
            return Err(conflict());
        }
    }
    // A source with parent pointers is a tree. Without any pointer field the
    // list order is the only parent relationship the export provides.
    let pointers = rows.iter().any(|row| row.get("parent_message_uuid").is_some());
    let mut parents = vec![None; rows.len()];
    for position in 0..rows.len() {
        if !pointers {
            if position > 0 {
                parents[position] = Some(position - 1);
            }
            continue;
        }
        match rows[position].get("parent_message_uuid") {
            None | Some(Value::Null) => {}
            Some(Value::String(parent)) => {
                if zero(parent) {
                    continue;
                }
                let Some(&parent) = index.get(parent.as_str()) else {
                    return Err(conflict());
                };
                if parent == position {
                    return Err(conflict());
                }
                parents[position] = Some(parent);
            }
            Some(_) => return Err(invalid()),
        }
    }
    // Iterative coloring keeps long transcripts from exhausting the stack.
    let mut state = vec![0u8; rows.len()];
    for start in 0..rows.len() {
        if state[start] == 2 {
            continue;
        }
        let mut node = Some(start);
        let mut path = Vec::new();
        while let Some(current) = node {
            match state[current] {
                2 => break,
                1 => return Err(conflict()),
                _ => {}
            }
            state[current] = 1;
            path.push(current);
            node = parents[current];
        }
        for current in path {
            state[current] = 2;
        }
    }
    Ok(Tree { parents, index })
}

/// A duplicate conversation must be identical in every business value, not
/// merely share an ID. Provenance is compared separately.
fn same(
    doc: &Document,
    cid: &str,
    raw: &Value,
    rows: &[Value],
    list: &str,
) -> Result<bool, Error> {
    let Some(old) = doc.find("conversation", cid) else {
        return Ok(false);
    };
    if old.data["native"] != native_without(raw, list) {
        return Ok(false);
    }
    let tree = tree(rows)?;
    let mut existing = HashMap::new();
    for entity in doc
        .entities
        .iter()
        .filter(|entity| entity.kind == "message" && entity.data["conversation_id"] == cid)
    {
        existing.insert(entity.id.as_str(), entity);
    }
    if existing.len() != rows.len() {
        return Ok(false);
    }
    for (position, row) in rows.iter().enumerate() {
        let uuid = nonempty(&row["uuid"]).ok_or_else(invalid)?;
        let id = scoped_id(cid, uuid);
        let Some(message) = existing.get(id.as_str()) else {
            return Ok(false);
        };
        if message.data["position"].as_u64() != Some(position as u64)
            || message.data["native"] != *row
            || message.data["parent_id"].as_str() != parent_id(cid, &tree, rows, position).as_deref()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn duplicate(
    doc: &mut Document,
    cid: &str,
    rows: &[Value],
    member: &str,
    index: usize,
) -> Result<(), Error> {
    let Some(position) = doc
        .entities
        .iter()
        .position(|entity| entity.kind == "conversation" && entity.id == cid)
    else {
        return Ok(());
    };
    add_source(&mut doc.entities[position].data, member, index);
    for row in rows {
        let Some(uuid) = nonempty(&row["uuid"]) else {
            continue;
        };
        let id = scoped_id(cid, uuid);
        if let Some(position) = doc
            .entities
            .iter()
            .position(|entity| entity.kind == "message" && entity.id == id)
        {
            add_source(&mut doc.entities[position].data, member, index);
        }
    }
    Ok(())
}

fn native_without(raw: &Value, key: &str) -> Value {
    let mut map = Map::new();
    if let Some(object) = raw.as_object() {
        for (name, value) in object {
            if name != key {
                map.insert(name.clone(), value.clone());
            }
        }
    }
    Value::Object(map)
}

fn text<'a>(raw: &'a Value, key: &str) -> Result<Option<&'a str>, Error> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid()),
    }
}

fn role(row: &Value) -> Result<String, Error> {
    let sender = text(row, "sender")?
        .or(text(row, "role")?)
        .or(text(&row["content"], "role")?)
        .ok_or_else(invalid)?;
    if sender.trim().is_empty() {
        return Err(invalid());
    }
    Ok(match sender.to_ascii_lowercase().as_str() {
        "human" | "user" => "user".into(),
        "assistant" | "claude" => "assistant".into(),
        "system" => "system".into(),
        "tool" => "tool".into(),
        other => other.into(),
    })
}

/// Claude's root sentinel is a UUID whose significant digits are all zero.
/// Its version and variant nibbles keep the conventional 4/8 shape.
fn zero(value: &str) -> bool {
    matches!(value,
        "00000000-0000-0000-0000-000000000000" | "00000000000000000000000000000000"
        | "00000000-0000-4000-8000-000000000000" | "00000000000040008000000000000000")
}
