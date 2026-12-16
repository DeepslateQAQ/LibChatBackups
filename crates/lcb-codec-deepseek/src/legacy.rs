//! The legacy graph contains structural nodes as well as messages. Validate
//! both directions of every edge before collapsing empty ancestors in the
//! portable graph. The complete node envelopes remain on the conversation.
use crate::{assets::Assets, conflict, fragments, invalid, members, nonempty, timestamp};
use crate::source::{first_byte, records, Source};
use lcb_core::{scoped_id, Document, Entity, Error};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

struct Step {
    key: String,
    parent: Option<String>,
    original: Value,
    id: String,
}

#[derive(Default)]
struct Tree {
    steps: Vec<Step>,
    empty: Vec<Value>,
    active: Option<String>,
}

fn local_id(id: &Value) -> Result<String, Error> {
    if id.is_i64() || id.is_u64() { Ok(id.to_string()) } else { Ok(nonempty(id)?.to_owned()) }
}

fn tree(cid: &str, nodes: &Map<String, Value>, current: &Value) -> Result<Tree, Error> {
    let mut roots = Vec::new();
    let mut parents = HashMap::new();
    let mut order = HashMap::new();
    for (key, node) in nodes {
        if key.trim().is_empty() || !node.is_object() || node.get("message").is_none()
            || (!node["message"].is_null() && !node["message"].is_object()) {
            return Err(invalid());
        }
        if node.get("id").is_some() && local_id(&node["id"])? != *key { return Err(conflict()); }
        if let Some(children) = node.get("children") {
            let mut ids = Vec::new();
            for child in children.as_array().ok_or_else(invalid)? {
                let child = local_id(child)?;
                let (target, _) = nodes.get_key_value(&child).ok_or_else(conflict)?;
                if parents.insert(target, key).is_some() { return Err(conflict()); }
                ids.push(target);
            }
            order.insert(key, ids);
        }
    }
    for (key, node) in nodes {
        let declared = node.get("parent");
        if let Some(&parent) = parents.get(key) {
            if let Some(value) = declared {
                if value.is_null() || local_id(value)? != *parent { return Err(conflict()); }
            }
        } else if let Some(value) = declared.filter(|v| !v.is_null()) {
            let (parent, envelope) = nodes.get_key_value(&local_id(value)?).ok_or_else(conflict)?;
            if envelope.get("children").is_some() { return Err(conflict()); }
            order.entry(parent).or_default().push(key);
        } else {
            roots.push((key, None::<String>));
        }
    }
    let current = (!current.is_null()).then(|| local_id(current)).transpose()?;
    if current.as_ref().is_some_and(|key| !nodes.contains_key(key)) { return Err(conflict()); }
    let mut result = Tree::default();
    let mut visited = HashSet::with_capacity(nodes.len());
    roots.reverse();
    while let Some((key, parent)) = roots.pop() {
        if !visited.insert(key) { return Err(conflict()); }
        let node = &nodes[key];
        let original = node.get("id").cloned().unwrap_or_else(|| Value::String(key.clone()));
        let nearest = if node["message"].is_null() {
            result.empty.push(original);
            parent
        } else {
            let id = scoped_id(cid, key);
            result.steps.push(Step {key:key.clone(), parent, original, id:id.clone()});
            Some(id)
        };
        if current.as_ref() == Some(key) { result.active.clone_from(&nearest); }
        if let Some(children) = order.get(key) {
            roots.extend(children.iter().rev().map(|&child| (child, nearest.clone())));
        }
    }
    if visited.len() != nodes.len() { return Err(conflict()); }
    Ok(result)
}

fn role(message: &Value) -> Result<&'static str, Error> {
    let mut role = match message.get("role").and_then(Value::as_str) {
        Some("USER" | "user") => Some("user"),
        Some("ASSISTANT" | "assistant") => Some("assistant"),
        Some(_) => return Err(invalid()),
        None => None,
    };
    for fragment in message["fragments"].as_array().ok_or_else(invalid)? {
        let hint = match fragment["type"].as_str() {
            Some("REQUEST") => "user",
            Some("THINK" | "RESPONSE" | "TEMPLATE_RESPONSE") => "assistant",
            _ => continue,
        };
        if role.replace(hint).is_some_and(|r| r != hint) { return Err(conflict()); }
    }
    Ok(role.unwrap_or_else(|| {
        if message["files"].as_array().is_some_and(|files| !files.is_empty()) { "user" } else { "unknown" }
    }))
}

pub(super) fn read(source: &Source, doc: &mut Document, assets: &mut Assets<'_>) -> Result<(), Error> {
    let mut seen = HashMap::<String, usize>::new();
    for name in &source.entries {
        let blob = &source.files[name];
        let member = source.member(name);
        let mut add = |index: usize, mut raw: Value| -> Result<(), Error> {
            if raw["chat_messages"].is_array() && raw["uuid"].is_string() {
                return Err(Error::new("format.ambiguous", "Contradictory conversation fingerprints"));
            }
            members::remove_account_fields(doc, &mut raw);
            let cid = local_id(&raw["id"])?;
            let current = raw.get("current_node").unwrap_or(&raw["current_message_id"]);
            let tree = tree(&cid, raw["mapping"].as_object().ok_or_else(invalid)?, current)?;
            let mut data = json!({
                "original_id":raw["id"], "title":raw["title"], "position":seen.len(),
                "active_node_id":tree.active, "empty_node_ids":tree.empty,
                "source_member":member, "source_index":index
            });
            for (field, target) in [("inserted_at", "created"), ("updated_at", "updated")] {
                if !raw[field].is_null() { timestamp(&mut data, target, &raw[field], false)?; }
            }
            if let Some(pin) = raw.get("pinned").or_else(|| raw.get("is_pinned")) {
                data["is_pinned"] = pin.as_bool().ok_or_else(invalid)?.into();
            }
            let duplicate = seen.get(&cid).copied();
            let nodes = raw["mapping"].as_object_mut().ok_or_else(invalid)?;
            let mut messages = Vec::with_capacity(tree.steps.len());
            for (position, step) in tree.steps.into_iter().enumerate() {
                let mut body = nodes.get_mut(&step.key).and_then(Value::as_object_mut)
                    .and_then(|n| n.shift_remove("message")).ok_or_else(invalid)?;
                members::remove_account_fields(doc, &mut body);
                if body["author"]["role"].is_string() && body["content"]["content_type"].is_string() {
                    return Err(Error::new("format.ambiguous", "Contradictory mapping message fingerprints"));
                }
                if duplicate.is_some() {
                    let previous = doc.find("message", &step.id).ok_or_else(conflict)?;
                    if previous.data["native"] != body { return Err(conflict()); }
                    continue;
                }
                let mut msg = json!({
                    "original_id":step.original, "node_id":step.key, "conversation_id":cid,
                    "parent_id":step.parent, "role":role(&body)?, "position":position,
                    "source_member":member, "source_index":index
                });
                fragments::project(assets, &cid, &step.id, &body, &mut msg, false)?;
                msg["native"] = body;
                messages.push(Entity::new("message", step.id, msg));
            }
            if let Some(pos) = duplicate {
                let existing = &mut doc.entities[pos].data;
                if existing["native"] != raw { return Err(conflict()); }
                if existing.get("additional_sources").is_none() { existing["additional_sources"] = json!([]); }
                existing["additional_sources"].as_array_mut().ok_or_else(invalid)?
                    .push(json!({"member":member, "index":index}));
                return Ok(());
            }
            data["native"] = raw;
            seen.insert(cid.clone(), doc.entities.len());
            doc.push(Entity::new("conversation", cid, data))?;
            for message in messages { doc.push(message)?; }
            Ok(())
        };
        if first_byte(blob)? == Some(b'{') { add(0, blob.json()?)?; }
        else { records(blob, add)?; }
    }
    Ok(())
}
