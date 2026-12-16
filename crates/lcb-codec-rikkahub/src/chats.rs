//! Room stores a sequence of nodes. Revisions in one node share a parent;
//! only its selected message is the parent of the following node.
use crate::{invalid, messages, number, room_id, settings, text};
use lcb_core::{scoped_id, Database, Diagnostic, Document, Entity, Error};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

const DEFAULT_ASSISTANT: &str = "0950e2dc-9bd5-4801-afa3-aa887aa36b4e";

fn checked_id(value: &Value) -> Result<&str, Error> {
    let id = text(value)?;
    if id.len() != 36 || Uuid::parse_str(id).is_err() { return Err(invalid()); }
    Ok(id)
}

fn json_list(value: &Value) -> Result<Value, Error> {
    let s = text(value)?;
    if s.is_empty() { return Ok(json!([])); }
    let list: Value = serde_json::from_str(s)?;
    if !list.is_array() { return Err(invalid()); }
    Ok(list)
}

fn conversation(row: &Value, doc: &Document) -> Result<Entity, Error> {
    let id = checked_id(&row["id"])?;
    let owner = match text(&row["assistant_id"])? {
        "" => DEFAULT_ASSISTANT,
        _ => checked_id(&row["assistant_id"])?,
    };
    let mut data = json!({
        "title": text(&row["title"])?, "assistant_id": owner,
        "created_ms": row["create_at"].as_i64().ok_or_else(invalid)?,
        "updated_ms": row["update_at"].as_i64().ok_or_else(invalid)?,
        "is_pinned": row["is_pinned"].as_i64().ok_or_else(invalid)? != 0,
        "suggestions": json_list(&row["suggestions"])?,
        "extras": {},
    });
    for (wire,key) in [("mode_injection_ids", "prompt.instructionIds"), ("lorebook_ids", "prompt.worldBookIds")] {
        let list = json_list(&row[wire])?;
        if !list.as_array().is_some_and(|items| items.iter().all(Value::is_string)) { return Err(invalid()); }
        data["extras"][key] = list;
    }
    for (wire,key) in [("custom_system_prompt","prompt.system"), ("workspace_cwd", "workspace.cwd")] {
        let v = text(&row[wire])?;
        if !v.is_empty() { data["extras"][key] = v.into(); }
    }
    if !text(&row["folder_id"])?.is_empty() { data["folder_id"] = row["folder_id"].clone(); }
    if let Some(preview) = row.get("preview") { data["preview"] = text(preview)?.into(); }
    if let Some(config) = row.get("config") {
        let config = text(config)?;
        if !config.is_empty() {
            let mut config: Value = serde_json::from_str(config)?;
            let obj = config.as_object_mut().ok_or_else(invalid)?;
            if let Some(model) = obj.remove("chatModelId") {
                if let Some(entity) = model.as_str().and_then(|id| doc.find("model",id)) {
                    data["chat_model_id"] = entity.data["model_id"].clone();
                    data["chat_model_provider"] = entity.data["provider_id"].clone();
                } else { data["chat_model_id"] = model; }
            }
            if let Some(id) = obj.remove("workspaceId") {
                data["workspace_id"] = id.clone();
                data["extras"]["workspace.id"] = id;
            }
            if let Some(list) = obj.remove("enabledSkills") { data["extras"]["skills.ids"] = list; }
            if let Some(list) = obj.remove("mcpServers") { data["mcp_ids"] = list; }
            data["extras"]["config"] = config;
        }
    }
    Ok(Entity::new("conversation", id, data))
}

struct Nodes {
    owner: usize,
    previous: Option<i64>,
    embedded: bool,
    position: usize,
}

impl Nodes {
    fn push(&mut self, doc: &mut Document, node: &str, index: i64, choice: usize, values: Value) -> Result<(),Error> {
        let Value::Array(rows) = values else { return Err(invalid()) };
        if choice >= rows.len() || index < 0 || self.previous.is_some_and(|prev| prev >= index) {
            return Err(Error::new("input.conflict", "Invalid RikkaHub node order or revision selection"));
        }
        self.previous = Some(index);
        let id = doc.entities[self.owner].id.clone();
        let parent = doc.entities[self.owner].data["active_node_id"].clone();
        let mut ids = Vec::with_capacity(rows.len());
        let mut checkpoint = false;
        for (version, raw) in rows.into_iter().enumerate() {
            let msg = scoped_id(&id,checked_id(&raw["id"])?);
            let mut data = messages::decode(raw,doc)?;
            data["conversation_id"] = id.clone().into();
            data["parent_id"] = parent.clone();
            data["position"] = self.position.into();
            data["group_id"] = node.into();
            data["version"] = version.into();
            if choice == version { checkpoint = data["is_context_checkpoint"] == true; }
            doc.push(Entity::new("message", &msg, data))?;
            ids.push(msg);
        }
        let current = &ids[choice];
        let conv = &mut doc.entities[self.owner].data;
        conv["active_node_id"] = current.clone().into();
        if checkpoint {
            conv["truncate_slot"] = self.position.into();
            conv["native"]["checkpoint_slot"] = self.position.into();
        }
        doc.push(Entity::new("revision_group", node, json!({
            "conversation_id":id, "group_id":node, "position":self.position,
            "message_ids":ids, "version_numbers":(0..ids.len()).collect::<Vec<_>>(),
            "selected_message_id":current, "selection_explicit":true,
            "native":{"node_index":index}
        })))?;
        self.position += 1;
        Ok(())
    }
}

pub(super) fn read(doc: &mut Document, db: &Database) -> Result<(),Error> {
    let mut by_id = HashMap::new();
    crate::each(db, "SELECT * FROM ConversationEntity ORDER BY rowid", |mut row| {
        let entity = conversation(&mut row,doc)?;
        let id = entity.id.clone();
        let mut nodes = Nodes{owner:doc.entities.len(),previous:None,embedded:false,position:0};
        doc.push(entity)?;
        let Value::Array(embedded) = json_list(&row["nodes"])? else { return Err(invalid()) };
        nodes.embedded = !embedded.is_empty();
        for (i, mut n) in embedded.into_iter().enumerate() {
            let node = match n.get("id") {
                None => room_id("node",&format!("{id}:{i}")),
                Some(v) => checked_id(v)?.to_owned(),
            };
            let choice = match n.get("selectIndex") {
                None => 0,
                Some(v) => v.as_u64().and_then(|c| usize::try_from(c).ok()).ok_or_else(invalid)?,
            };
            let values = n.get_mut("messages").ok_or_else(invalid)?.take();
            nodes.push(doc,&node,i as i64,choice,values)?;
        }
        by_id.insert(id,nodes);
        Ok(())
    })?;
    crate::each(db, "SELECT * FROM message_node ORDER BY conversation_id,node_index,id", |row| {
        let owner = by_id.get_mut(text(&row["conversation_id"])?).ok_or_else(invalid)?;
        if owner.embedded { return Err(Error::new("input.conflict", "Mixed embedded and normalized RikkaHub nodes")); }
        let node = checked_id(&row["id"])?;
        let index = row["node_index"].as_i64().ok_or_else(invalid)?;
        let choice = row["select_index"].as_u64().and_then(|c| usize::try_from(c).ok()).ok_or_else(invalid)?;
        owner.push(doc,node,index,choice,json_list(&row["messages"])?)
    })
}

/// IDs are global in the target FTS and favorite indexes. Linearization can
/// create new branches after the initial pre-merge identity projection.
pub(super) struct Identities<'a> {
    pub(super) messages: HashMap<&'a str,String>,
    pub(super) nodes: HashMap<&'a str,String>,
    pub(super) groups: HashMap<&'a str,&'a Entity>,
    models: HashMap<(&'a str,&'a str),String>,
}

impl<'a> Identities<'a> {
    pub(super) fn new(doc: &'a Document) -> Self {
        let mut models = HashMap::new();
        for entity in doc.of("model") {
            let uuid = settings::model_uuid(entity);
            let provider = entity.data["provider_id"].as_str().unwrap_or_default();
            if let Some(name) = entity.data["model_id"].as_str() { models.insert((provider,name),uuid.clone()); }
            models.insert(("", entity.id.as_str()), uuid);
        }
        let mut groups = HashMap::new();
        for group in doc.of("revision_group") {
            for id in group.data["message_ids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                groups.insert(id,group);
            }
        }
        let mut nodes = HashMap::new();
        let mut messages = HashMap::new();
        let mut used = HashSet::new();
        for msg in doc.of("message") {
            let mid = msg.id.as_str();
            let raw = msg.data["original_id"].as_str().unwrap_or(mid);
            let mut target = room_id("message",raw);
            let mut salt = 0u64;
            while !used.insert(target.clone()) {
                target = room_id("message",&format!("{mid}:{salt}"));
                salt += 1;
            }
            messages.insert(mid,target);
            let node = match groups.get(mid) {
                Some(g) => room_id("node",&g.id),
                None => room_id("node",&format!("singleton:{mid}")),
            };
            nodes.insert(mid,node);
        }
        Self {messages,nodes,groups,models}
    }

    pub(super) fn model<'b>(&'b self, provider: &'b Value, id: &'b Value) -> Option<&'b str> {
        let name = id.as_str()?;
        let provider = provider.as_str().unwrap_or_default();
        self.models.get(&(provider,name)).or_else(||self.models.get(&("",name))).map(String::as_str)
            .or_else(|| (name.len() == 36 && Uuid::parse_str(name).is_ok()).then_some(name))
    }
}

/// Express a context boundary on the selected revision, never a hidden sibling.
pub(super) fn prepare(doc: &mut Document, legacy: bool) -> Result<(), Error> {
    if legacy { return Ok(()); }
    let mut boundaries = HashMap::new();
    let mut reset = HashSet::new();
    let mut selected = HashSet::new();
    for conv in doc.of("conversation") {
        let old = number(&conv.data["native"]["checkpoint_slot"]);
        let new = number(&conv.data["truncate_slot"]);
        if new == old { continue; }
        if old.is_some() { reset.insert(conv.id.clone()); }
        if let Some(slot) = new.filter(|n| *n>=0) { boundaries.insert(conv.id.clone(),slot); }
    }
    if boundaries.is_empty() && reset.is_empty() { return Ok(()); }
    for group in doc.of("revision_group") {
        let choice = text(&group.data["selected_message_id"])?;
        for id in group.data["message_ids"].as_array().ok_or_else(invalid)? {
            let id = text(id)?;
            if id != choice { selected.insert(id.to_owned()); }
        }
    }
    let mut approximated = 0;
    for msg in doc.entities.iter_mut().filter(|e| e.kind == "message") {
        let data = &mut msg.data;
        let cid = text(&data["conversation_id"] )?.to_owned();
        if reset.contains(&cid) && data["is_context_checkpoint"] == true { data["is_context_checkpoint"] = false.into(); }
        if boundaries.get(&cid).is_some_and(|slot| data["position"] == *slot) && !selected.contains(&msg.id) {
            if data["is_context_checkpoint"] != true {
                data["is_context_checkpoint"] = true.into();
                approximated += 1;
            }
            boundaries.remove(&cid);
        }
    }
    if approximated > 0 {
        doc.diagnostics.push(Diagnostic::loss("context_boundary_approximated", "context boundary", "A fixed context checkpoint replaced the source boundary.").counted(approximated));
    }
    if !boundaries.is_empty() {
        doc.diagnostics.push(Diagnostic::loss("context_boundary_approximated", "context boundary", "The empty context cannot be represented; visible history was kept.").counted(boundaries.len()));
    }
    Ok(())
}

fn config(data: &Value, ids: &Identities<'_>) -> Result<String, Error> {
    let extras = &data["extras"];
    let mut config = extras.get("config").filter(|v| v.is_object()).cloned().unwrap_or_else(||json!({}));
    if data.get("chat_model_id").is_some() {
        config["chatModelId"] = json!(ids.model(&data["chat_model_provider"],&data["chat_model_id"]));
    }
    if let Some(ws) = data.get("workspace_id").or_else(|| extras.get("workspace.id")) {
        config["workspaceId"] = json!(ws.as_str().filter(|s|!s.is_empty()).map(|s|room_id("workspace",s)));
    }
    if let Some(list) = extras.get("skills.ids") { config["enabledSkills"] = list.clone(); }
    if let Some(list) = data.get("mcp_ids") { config["mcpServers"] = uuid_list(list,"mcp_server")?; }
    if config.as_object().is_some_and(serde_json::Map::is_empty) && extras.get("config").is_none() {
        return Ok(String::new());
    }
    Ok(config.to_string())
}

fn uuid_list(values: &Value, kind: &str) -> Result<Value,Error> {
    if values.is_null() { return Ok(json!([])); }
    values.as_array().ok_or_else(invalid)?.iter().map(|v| Ok(Value::String(room_id(kind,text(v)?))))
        .collect::<Result<Vec<_>,_>>().map(Value::Array)
}

fn cut_utf16(s: &str, mut limit: usize) -> &str {
    for (i,c) in s.char_indices() {
        if c.len_utf16() > limit { return &s[..i]; }
        limit -= c.len_utf16();
    }
    s
}

fn preview(data: &Value) -> String {
    static NOISE: LazyLock<Regex> = LazyLock::new(|| Regex::new(
        r"(?m)```[\w-]*|`|\*\*|__|~~|^\s{0,3}#{1,6}\s+|^\s{0,3}>\s?|!?\[([^\]]*)\]\([^)]*\)"
    ).expect("constant preview regex"));
    if !matches!(data["role"].as_str(),Some("user" | "assistant")) || data["is_context_checkpoint"] == true {
        return String::new();
    }
    let mut plain = String::new();
    for p in data["parts"].as_array().into_iter().flatten().filter(|p|p["kind"] == "text") {
        if !plain.is_empty() { plain.push('\n'); }
        plain.push_str(cut_utf16(p["text"].as_str().unwrap_or_default(),2000));
        if plain.len() >= 8000 { break; }
    }
    let stripped = NOISE.replace_all(cut_utf16(&plain,2000),"$1");
    let flattened = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    cut_utf16(&flattened,100).to_owned()
}

// linearize() has assigned a dense logical position to every message. The
// iteration order within a position is the group's explicit message_ids order.
pub(super) fn write(doc: &Document, db: &Database, ids: &Identities<'_>, legacy: bool) -> Result<(),Error> {
    let mut by_conversation: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for entity in doc.of("message") {
        by_conversation.entry(text(&entity.data["conversation_id"]) ?).or_default().push(entity);
    }
    for conv in doc.of("conversation") {
        let data = &conv.data;
        let extras = &data["extras"];
        let id = room_id("conversation", &conv.id);
        let owner = data["assistant_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(DEFAULT_ASSISTANT);
        let created = number(&data["created_ms"]).unwrap_or_default();
        let mut row = json!({
            "id":id,"assistant_id":room_id("assistant",owner),"title":data["title"].as_str().unwrap_or_default(),
            "nodes":"[]", "create_at":created, "update_at":number(&data["updated_ms"]).unwrap_or(created),
            "suggestions":data.get("suggestions").filter(|v|v.is_array()).map(Value::to_string).unwrap_or_else(||"[]".into()),
            "is_pinned":i64::from(data["is_pinned"] == true),
            "custom_system_prompt":extras["prompt.system"].as_str().unwrap_or_default(),
            "mode_injection_ids":uuid_list(&extras["prompt.instructionIds"],"instruction")?.to_string(),
            "lorebook_ids":uuid_list(&extras["prompt.worldBookIds"],"world_book")?.to_string(),
            "workspace_cwd":extras["workspace.cwd"].as_str().unwrap_or_default(),
            "folder_id":data["folder_id"].as_str().unwrap_or_default(),
        });
        let msgs = by_conversation.remove(conv.id.as_str()).unwrap_or_default();
        let slots = msgs.chunk_by(|a,b| a.data["position"] == b.data["position"]);
        let selected = |msg: &&Entity| ids.groups.get(msg.id.as_str()).is_none_or(|g| g.data["selected_message_id"] == msg.id);
        if !legacy {
            row["config"] = config(data,ids)?.into();
            // Migration 34→35 has an eight-node lookback; ordinary saves
            // examine the selected conversation until they find a preview.
            let lookback = if doc.native["schema_version"].as_u64().is_some_and(|n|n < 35) && doc.format == crate::FORMAT { 8 } else { usize::MAX };
            let summary = msgs.chunk_by(|a,b| a.data["position"] == b.data["position"]).rev().take(lookback)
                .filter_map(|slot| slot.iter().copied().find(selected)).map(|m|preview(&m.data))
                .find(|s| !s.is_empty()).unwrap_or_default();
            row["preview"] = summary.into();
        }
        db.insert("ConversationEntity",&row)?;
        for (index,slot) in slots.enumerate() {
            let node = ids.nodes.get(slot[0].id.as_str()).ok_or_else(invalid)?;
            let choice = slot.iter().position(selected).ok_or_else(invalid)?;
            let mut encoded = Vec::with_capacity(slot.len());
            for msg in slot {
                let d = &msg.data;
                let model = ids.model(&d["provider_id"], &d["model_id"]);
                let mid = ids.messages.get(msg.id.as_str()).ok_or_else(invalid)?;
                encoded.push(messages::encode(d,mid,model)?);
            }
            db.insert("message_node",&json!({"id":node,"conversation_id":id,"node_index":index,
                "select_index":choice,"messages":serde_json::to_string(&encoded)?}))?;
        }
    }
    Ok(())
}
