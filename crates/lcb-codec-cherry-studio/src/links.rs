//! Native association rows are projected onto their owners. The projected
//! reference list is authoritative; only row identity, flags and clocks are
//! reused on write. This also preserves removal of the last link in a list.
use crate::{chat, invalid, invalid_reference, rows, stable_id, text};
use lcb_core::{scoped_id, Database, Document, Entity, Error};
use lcb_storage::quote_ident;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub(super) const TABLES: &[&str] = &[
    "agent_avatar_file_ref", "assistant_avatar_file_ref", "provider_logo_file_ref",
    "agent_knowledge_base", "assistant_knowledge_base", "agent_mcp_server",
    "assistant_mcp_server", "agent_skill", "pin",
];

struct Join {
    owner: &'static str,
    source: &'static str,
    target: &'static str,
    field: &'static str,
}

fn join(table: &str) -> Join {
    let owner = if table.starts_with("agent_") { "agent" } else if table.starts_with("assistant_") { "assistant" } else { "provider" };
    let source = if table.ends_with("_file_ref") { "source_id" } else if owner == "agent" { "agent_id" } else { "assistant_id" };
    let (target, field) = if table.ends_with("_file_ref") { ("file_entry_id", "avatar_asset_id") }
        else if table.ends_with("knowledge_base") { ("knowledge_base_id", "knowledge_base_ids") }
        else if table.ends_with("skill") { ("skill_id", "skill_ids") }
        else { ("mcp_server_id", "mcp_ids") };
    Join { owner, source, target, field }
}

fn session(e: &Entity) -> bool { e.data["conversation_kind"] == "agent_session" }

pub(super) fn read(doc: &mut Document, db: &Database) -> Result<(), Error> {
    let mut owners = HashMap::new();
    let mut conversations = HashMap::new();
    let mut messages = HashMap::new();
    for (i, e) in doc.entities.iter().enumerate() {
        match e.kind.as_str() {
            "agent" | "assistant" | "provider" => { owners.insert((e.kind.clone(), e.id.clone()), i); }
            "conversation" => { conversations.insert((session(e), chat::conversation_id(e).to_owned()), i); }
            _ => {}
        }
    }
    let sessions: HashSet<_> = doc.of("conversation").filter(|e| session(e)).map(|e| e.id.as_str()).collect();
    for e in doc.of("message") {
        let cid = text(&e.data, "conversation_id").ok_or_else(invalid)?;
        let mid = text(&e.data, "original_id").ok_or_else(invalid)?;
        messages.insert((sessions.contains(cid), mid.to_owned()), (e.id.clone(), cid.to_owned()));
    }
    for &table in TABLES {
        if table == "pin" { continue; }
        let link = join(table);
        let sql = format!("SELECT * FROM {} ORDER BY rowid", quote_ident(table));
        for row in db.query(&sql, &[])? {
            let source = text(&row, link.source).ok_or_else(invalid)?;
            let index = owners.get(&(link.owner.to_owned(), source.to_owned())).ok_or_else(invalid)?;
            let data = &mut doc.entities[*index].data;
            let target = text(&row, link.target).ok_or_else(invalid)?;
            if link.target == "file_entry_id" {
                data[link.field] = target.into();
            } else {
                if data[link.field].is_null() { data[link.field] = json!([]); }
                data[link.field].as_array_mut().ok_or_else(invalid)?.push(target.into());
            }
            data["native"]["links"][table][target] = row.clone();
        }
    }
    for row in db.query("SELECT * FROM pin ORDER BY rowid", &[])? {
        let ty = text(&row, "entity_type").ok_or_else(invalid)?;
        let owner = text(&row, "entity_id").ok_or_else(invalid)?;
        if let Some(i) = conversations.get(&(ty == "session", owner.to_owned())).filter(|_| matches!(ty, "session" | "topic")) {
            doc.entities[*i].data["is_pinned"] = true.into();
            doc.entities[*i].data["native"]["pin"] = row;
        } else {
            let id = text(&row, "id").ok_or_else(invalid)?.to_owned();
            doc.push(Entity::new("pin", id, row))?;
        }
    }
    let ids: HashMap<_, _> = conversations.into_iter().map(|(key, i)| (key, doc.entities[i].id.clone())).collect();
    for e in &mut doc.entities {
        let d = &mut e.data;
        match e.kind.as_str() {
            "artifact" => {
                let agent = d["session_id"].is_string();
                let id = text(d, if agent { "session_id" } else { "topic_id" }).ok_or_else(invalid)?;
                d["conversation_id"] = ids.get(&(agent, id.to_owned())).ok_or_else(invalid)?.clone().into();
                let fields = d.as_object_mut().ok_or_else(invalid)?;
                fields.remove("topic_id");
                fields.remove("session_id");
            }
            "usage_event" => {
                if let Some(mid) = text(d, "message_id") {
                    if let Some((scoped, cid)) = messages.get(&(d["message_kind"] == "agent-session", mid.to_owned())) {
                        d["message_id"] = scoped.clone().into();
                        d["conversation_id"] = cid.clone().into();
                    } else {
                        // Usage history can outlive a message. Do not accidentally
                        // attach it to an unrelated future message of the same ID.
                        d["native"]["detached_message"] = d["message_id"].take();
                    }
                }
                if d["source_type"] == "assistant" { d["assistant_id"] = d["source_id"].clone(); }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) struct Index<'a> {
    conversations: HashMap<&'a str, &'a Entity>,
    messages: HashMap<&'a str, String>,
    models: HashMap<(&'a str, &'a str), &'a str>,
    assets: HashMap<&'a str, &'a Entity>,
}

impl<'a> Index<'a> {
    pub(super) fn new(doc: &'a Document) -> Self {
        let models = doc.of("model").filter_map(|e| Some(((text(&e.data, "provider_id")?, text(&e.data, "model_id")?), e.id.as_str()))).collect();
        Self {
            conversations: doc.of("conversation").map(|e| (e.id.as_str(), e)).collect(),
            messages: chat::message_ids(doc), models,
            assets: doc.of("asset").filter(|e| e.data["native"]["resource"] != true).map(|e| (e.id.as_str(), e)).collect(),
        }
    }

    pub(super) fn model(&self, d: &Value) -> Result<Option<&'a str>, Error> {
        let Some(name) = text(d, "model_id") else { return Ok(None) };
        let provider = text(d, "provider_id").ok_or_else(invalid_reference)?;
        self.models.get(&(provider, name)).copied().map(Some).ok_or_else(invalid_reference)
    }

    pub(super) fn rewrite(&self, e: &Entity, row: &mut Value) -> Result<(), Error> {
        let d = &e.data;
        match e.kind.as_str() {
            "artifact" => {
                let cid = text(d, "conversation_id").ok_or_else(invalid_reference)?;
                let owner = self.conversations.get(cid).ok_or_else(invalid_reference)?;
                if session(owner) {
                    row["session_id"] = chat::conversation_id(owner).into();
                    if row["agent_id"].is_null() { row["agent_id"] = owner.data["agent_id"].clone(); }
                    if row["path"].is_null() || row["agent_id"].is_null() || !row["file_entry_id"].is_null() { return Err(invalid_reference()); }
                } else {
                    row["topic_id"] = chat::conversation_id(owner).into();
                    let file = text(d, "asset_id").ok_or_else(invalid_reference)?;
                    if let Some(asset) = self.assets.get(file) {
                        if asset.data["size"] != asset.data["native"]["file_entry"]["size"] { row["size"] = asset.data["size"].clone(); }
                        if row["title"].is_null() { row["title"] = asset.data["name"].clone(); }
                    } else if d["native"]["row"]["file_entry_id"] != file { return Err(invalid_reference()); }
                    if !row["path"].is_null() || !row["agent_id"].is_null() { return Err(invalid_reference()); }
                }
                if row["reported_at"].is_null() { row["reported_at"] = d["updated_ms"].as_i64().unwrap_or(0).into(); }
            }
            "usage_event" => {
                if let Some(id) = text(d, "message_id") {
                    row["message_id"] = self.messages.get(id).ok_or_else(invalid_reference)?.clone().into();
                } else if d["native"]["detached_message"].is_string() {
                    row["message_id"] = d["native"]["detached_message"].clone();
                }
                if d["source_type"] == "assistant" { row["source_id"] = d["assistant_id"].clone(); }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn validate(doc: &Document) -> Result<(), Error> {
    let refs = Index::new(doc);
    for e in &doc.entities {
        match e.kind.as_str() {
            "assistant" => { refs.model(&e.data)?; }
            "artifact" => {
                let d = &e.data;
                let mut row = json!({"agent_id":d["agent_id"], "path":d["path"], "file_entry_id":d["asset_id"]});
                refs.rewrite(e, &mut row)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn clock(row: &mut Value, d: &Value) {
    for (column, field) in [("created_at", "created_ms"), ("updated_at", "updated_ms")] {
        if row[column].is_null() { row[column] = d[field].as_i64().unwrap_or_default().into(); }
    }
}

pub(super) fn write(doc: &Document, db: &Database) -> Result<(), Error> {
    for &table in TABLES {
        if table == "pin" { continue; }
        let link = join(table);
        let mut used = HashSet::new();
        for owner in doc.of(link.owner) {
            let data = &owner.data;
            let targets = &data[link.field];
            if targets.is_null() { continue; }
            let list = if link.target == "file_entry_id" { std::slice::from_ref(targets) }
                else { targets.as_array().ok_or_else(invalid_reference)?.as_slice() };
            for target in list {
                let id = target.as_str().ok_or_else(invalid_reference)?;
                let old = &data["native"]["links"][table][id];
                let mut row = if old.is_object() { old.clone() } else { json!({}) };
                row[link.source] = owner.id.clone().into();
                row[link.target] = id.into();
                if link.target == "file_entry_id" {
                    let key = text(&row, "id").filter(|id| used.insert((*id).to_owned())).map(str::to_owned)
                        .unwrap_or_else(|| stable_id(table, &scoped_id(&owner.id, id)));
                    row["id"] = key.into();
                }
                clock(&mut row, data);
                db.insert(table, &row)?;
            }
        }
    }
    for (index, owner) in doc.of("conversation").filter(|e| e.data["is_pinned"] == true).enumerate() {
        let d = &owner.data;
        let mut row = d["native"]["pin"].clone();
        let id = chat::conversation_id(owner);
        if !row.is_object() { row = json!({}); }
        if row["entity_id"] != id { row["id"] = stable_id("pin", &owner.id).into(); }
        row["entity_type"] = if session(owner) { "session" } else { "topic" }.into();
        row["entity_id"] = id.into();
        if row["order_key"].is_null() { row["order_key"] = rows::order(index).into(); }
        clock(&mut row, d);
        db.insert("pin", &row)?;
    }
    for pin in doc.of("pin") {
        let mut row = pin.data.clone();
        row["id"] = pin.id.clone().into();
        db.insert("pin", &row)?;
    }
    Ok(())
}
