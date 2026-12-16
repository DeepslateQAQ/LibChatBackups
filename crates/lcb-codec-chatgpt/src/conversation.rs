//! The mapping is a graph of *nodes*, not a list of messages. The source
//! message ID may differ from its node key, and some nodes have no message.
use crate::{assets::Catalog, conflict, invalid, layout::Member, nonempty, parts, records};
use lcb_core::{scoped_id, Document, Entity, Error};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

fn id(value: &Value) -> Result<String, Error> {
    if let Some(s) = nonempty(value) {
        Ok(s.to_owned())
    } else if value.is_i64() || value.is_u64() {
        Ok(value.to_string())
    } else {
        Err(invalid())
    }
}

fn conversation_id(raw: &Value) -> Result<&Value, Error> {
    match (&raw["id"], &raw["conversation_id"]) {
        (Value::Null, Value::Null) => Err(invalid()),
        (Value::Null, other) | (other, Value::Null) => Ok(other),
        (a, b) if a == b => Ok(a),
        _ => Err(conflict()),
    }
}

// Work in decimal so e.g. 1.001 seconds doesn't become 1000 milliseconds.
// Preserve the source value as well as the two less precise portable clocks.
fn micros(raw: &Value) -> Option<i64> {
    let number;
    let text = match raw {
        Value::Number(n) => { number = n.to_string(); number.as_str() }
        Value::String(s) => s.trim(),
        _ => return None,
    };
    let (decimal, exponent) = match text.split_once(['e', 'E']) {
        Some((decimal, exponent)) => (decimal, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let unsigned = decimal.strip_prefix(['-', '+']).unwrap_or(decimal);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|d| d.is_ascii_digit()) {
        return None;
    }
    let digits = whole.len() as i64 + i64::from(exponent) + 6;
    if digits <= 0 { return Some(0) }
    let mut value = 0_i128;
    for d in whole.bytes().chain(fraction.bytes()).take(usize::try_from(digits).ok()?) {
        value = value.checked_mul(10)?.checked_add(i128::from(d - b'0'))?;
    }
    if value == 0 { return Some(0) }
    let trailing = (digits - (whole.len() + fraction.len()) as i64).max(0);
    value = value.checked_mul(10_i128.checked_pow(trailing.try_into().ok()?)?)?;
    i64::try_from(if decimal.starts_with('-') { -value } else { value }).ok()
}

fn timestamps(data: &mut Value, raw: &Value) -> Result<(), Error> {
    for (source, field) in [("create_time", "created"), ("update_time", "updated"), ("finish_time", "finished")] {
        let Some(time) = raw.get(source).filter(|v| !v.is_null()) else { continue };
        let us = micros(time).ok_or_else(invalid)?;
        data[format!("{field}_raw")] = time.clone();
        data[format!("{field}_us")] = us.into();
        data[format!("{field}_ms")] = (us / 1000).into();
    }
    Ok(())
}

struct Step {
    node: String,
    original: Value,
    scoped: String,
    parent: Option<String>,
}

struct Tree {
    steps: Vec<Step>,
    empty: Vec<String>,
    active: Option<String>,
}

fn tree(cid: &str, nodes: &Map<String, Value>, current: &Value) -> Result<Tree, Error> {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut parents = HashMap::new();
    // Honor explicit sibling order even if the mapping was serialized in a
    // different order. Allow an absent edge list, but not contradictory edges.
    for (key, node) in nodes {
        if key.trim().is_empty() || !node.is_object() || !node["id"].is_null() && id(&node["id"])? != *key {
            return Err(conflict());
        }
        if !node["children"].is_null() {
            let list = node["children"].as_array().ok_or_else(invalid)?;
            for child in list {
                let child = nonempty(child).ok_or_else(invalid)?;
                if !nodes.contains_key(child) || parents.insert(child, key.as_str()).is_some() {
                    return Err(conflict());
                }
                children.entry(key).or_default().push(child);
            }
        }
    }
    let mut roots = Vec::new();
    for (key, node) in nodes {
        let key = key.as_str();
        if let Some(parent) = node.get("parent") {
            if parent.is_null() {
                if parents.contains_key(key) { return Err(conflict()) }
            } else {
                let parent = nonempty(parent).ok_or_else(invalid)?;
                let owner = nodes.get(parent).ok_or_else(conflict)?;
                match parents.get(key) {
                    Some(p) if *p != parent => return Err(conflict()),
                    Some(_) => {}
                    None if !owner["children"].is_null() => return Err(conflict()),
                    None => {
                        children.entry(parent).or_default().push(key);
                        parents.insert(key, parent);
                    }
                }
            }
        }
        if !parents.contains_key(key) { roots.push((key, None)); }
    }
    let selection = if current.is_null() { None } else { Some(nonempty(current).ok_or_else(invalid)?) };
    if selection.is_some_and(|s| !nodes.contains_key(s)) { return Err(conflict()) }
    let mut ids = HashSet::new();
    let mut tree = Tree { steps: Vec::new(), empty: Vec::new(), active: None };
    roots.reverse();
    while let Some((key, mut parent)) = roots.pop() {
        let msg = &nodes[key]["message"];
        if msg.is_null() {
            tree.empty.push(key.to_owned());
        } else {
            let original = if msg["id"].is_null() { Value::from(key) } else { msg["id"].clone() };
            let local = id(&original)?;
            let scoped = scoped_id(cid, &local);
            if !ids.insert(local) { return Err(conflict()) }
            tree.steps.push(Step { node: key.to_owned(), original, scoped: scoped.clone(), parent });
            parent = Some(scoped);
        }
        if selection == Some(key) { tree.active.clone_from(&parent); }
        if let Some(list) = children.get(key) {
            roots.extend(list.iter().rev().map(|&child| (child, parent.clone())));
        }
    }
    // A component with no root is cyclic, even if it contains only empty nodes.
    if tree.steps.len() + tree.empty.len() != nodes.len() { return Err(conflict()) }
    Ok(tree)
}

fn message(files: &mut Catalog, cid: &str, step: Step, position: usize, raw: Value) -> Result<Entity, Error> {
    let role = nonempty(&raw["author"]["role"]).ok_or_else(invalid)?;
    if raw["fragments"].is_array() || !raw["metadata"].is_null() && !raw["metadata"].is_object() {
        return Err(invalid());
    }
    let mut data = json!({
        "conversation_id":cid, "original_id":step.original, "node_id":step.node,
        "parent_id":step.parent, "position":position, "role":role.to_lowercase(),
        "content_type":raw["content"]["content_type"]
    });
    timestamps(&mut data, &raw)?;
    for field in ["recipient", "channel", "status", "end_turn", "weight", "metadata"] {
        if let Some(value) = raw.get(field) { data[field] = value.clone(); }
    }
    if let Some(name) = nonempty(&raw["author"]["name"]) { data["name"] = name.into(); }
    if let Some(model) = nonempty(&raw["metadata"]["model_slug"]) {
        data["model_id"] = model.into();
        data["model_snapshot"] = json!({"id":model, "name":model});
    }
    let mut annotations = Vec::new();
    for key in ["citations", "content_references", "annotations"] {
        if let Some(list) = raw["metadata"][key].as_array() {
            annotations.extend(list.iter().cloned());
        }
    }
    if !annotations.is_empty() { data["annotations"] = Value::Array(annotations); }
    data["parts"] = Value::Array(parts::read(files, &raw)?);
    data["native"] = raw;
    Ok(Entity::new("message", step.scoped, data))
}

pub(super) fn read(doc: &mut Document, files: &mut Catalog, shards: Vec<Member>) -> Result<(), Error> {
    let mut seen = HashMap::new();
    for shard in shards {
        records(&shard.blob, |index, mut raw| {
            if raw["chat_messages"].is_array() && !raw["uuid"].is_null() {
                return Err(Error::new("format.ambiguous", "Overlapping conversation fingerprints"));
            }
            let original = conversation_id(&raw)?;
            let cid = id(original)?;
            let mapping = raw["mapping"].as_object().ok_or_else(invalid)?;
            let tree = tree(&cid, mapping, &raw["current_node"])?;
            let mut data = json!({
                "original_id":original, "title":raw["title"], "active_node_id":tree.active,
                "empty_node_ids":tree.empty, "position":seen.len(),
                "source_member":shard.source, "source_index":index
            });
            timestamps(&mut data, &raw)?;
            for (field, key) in [("is_starred", "starred"), ("is_archived", "archived"), ("is_pinned", "is_pinned"),
                                 ("default_model_slug", "default_model_slug"), ("summary", "summary")] {
                if let Some(value) = raw.get(field) { data[key] = value.clone(); }
            }
            let duplicate = seen.get(&cid).copied();
            // Store the source node envelopes on the conversation, and move
            // each message body into that message's native view exactly once.
            let nodes = raw["mapping"].as_object_mut().ok_or_else(invalid)?;
            let mut messages = Vec::with_capacity(tree.steps.len());
            for (position, step) in tree.steps.into_iter().enumerate() {
                let body = nodes.get_mut(&step.node).and_then(Value::as_object_mut)
                    .and_then(|node| node.shift_remove("message")).ok_or_else(invalid)?;
                if duplicate.is_some() {
                    let old = doc.find("message", &step.scoped).ok_or_else(conflict)?;
                    if old.data["native"] != body || old.data["node_id"] != step.node { return Err(conflict()) }
                } else {
                    messages.push(message(files, &cid, step, position, body)?);
                }
            }
            if let Some(position) = duplicate {
                let old: &mut Entity = &mut doc.entities[position];
                // Removing bodies from the native mapping makes an absent
                // message field indistinguishable from a moved body there.
                if old.data["native"] != raw || old.data["empty_node_ids"] != data["empty_node_ids"] {
                    return Err(conflict());
                }
                if old.data.get("additional_sources").is_none() { old.data["additional_sources"] = json!([]); }
                old.data["additional_sources"].as_array_mut().ok_or_else(invalid)?
                    .push(json!({"member":shard.source, "index":index}));
                return Ok(());
            }
            data["native"] = raw;
            seen.insert(cid.clone(), doc.entities.len());
            doc.push(Entity::new("conversation", cid, data))?;
            for message in messages { doc.push(message)?; }
            Ok(())
        })?;
    }
    Ok(())
}
