//! Drift's transcript is an ordered list of revision groups, not a tree of
//! every possible combination of answers. Keep the actual version numbers,
//! and attach the following group to the selected revision only.

use lcb_core::{scoped_id, Database, Diagnostic, Document, Entity, Error};
use lcb_storage::StorageError;
use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub(crate) const TABLES: &[&str] = &[
    "conversation_rows",
    "message_rows",
    "conversation_mcp_server_rows",
    "message_part_rows",
    "provider_artifact_rows",
];

fn invalid() -> StorageError {
    StorageError::new("input.invalid", "Invalid Drift chat record")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Inconsistent chat ownership, context or revision selection")
}

fn string<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    data[field].as_str().filter(|s| !s.is_empty())
}

fn id<'a>(data: &'a Value, field: &str) -> Result<&'a str, StorageError> {
    string(data, field).ok_or_else(invalid)
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn decode(raw: &Value) -> Result<Value, StorageError> {
    Ok(serde_json::from_str(raw.as_str().ok_or_else(invalid)?)?)
}

fn extras(row: &Value) -> Result<Value, StorageError> {
    // Early schemas lack this column. Some migrations JSON-encoded a JSON
    // string, which both clients decode a second time.
    let raw = &row["extras_json"];
    if raw.is_null() || raw == "" {
        return Ok(json!({}));
    }
    let mut value = decode(raw)?;
    if value.is_string() {
        value = decode(&value)?;
    }
    if !value.is_object() {
        return Err(invalid());
    }
    Ok(value)
}

fn millis(value: &Value) -> Option<i64> {
    value.as_i64().map(|us| us.div_euclid(1000))
}

// Keep the original microseconds while the millisecond view is unchanged.
// Imported timestamps may use truncation towards zero before the Unix epoch.
pub(super) fn micros(ms: Option<&Value>, us: &Value) -> Result<Option<i64>, Error> {
    match ms {
        None => Ok(us.as_i64()),
        Some(Value::Null) => Ok(None),
        Some(value) => {
            let ms = value.as_i64().ok_or_else(invalid)?;
            if let Some(us) = us.as_i64().filter(|us| us.div_euclid(1000) == ms || us / 1000 == ms) {
                return Ok(Some(us));
            }
            Ok(Some(ms.checked_mul(1000).ok_or_else(invalid)?))
        }
    }
}

fn created(data: &Value) -> Result<Option<i64>, Error> {
    micros(data.get("created_ms"), &data["created_us"])
}

fn updated(data: &Value) -> Result<Option<i64>, Error> {
    micros(data.get("updated_ms"), &data["updated_us"])
}

const USAGE: [(&str, &str); 6] = [
    ("prompt", "promptTokens"),
    ("completion", "completionTokens"),
    ("cached", "cachedTokens"),
    ("total", "totalTokens"),
    ("reasoning", "reasoningTokens"),
    ("cache_write", "cacheWriteTokens"),
];

pub(super) fn finish_usage(extras: &mut Value) -> Value {
    let Some(mut finish) = extras.as_object_mut().and_then(|obj| obj.remove("tokens.finish")) else {
        return Value::Null;
    };
    let Some(obj) = finish.as_object_mut() else {
        extras["tokens.finish"] = finish;
        return Value::Null;
    };
    let mut usage = json!({});
    for (key, column) in USAGE {
        if let Some(count) = obj.remove(column) {
            usage[key] = count;
        }
    }
    if !obj.is_empty() {
        usage["native"] = finish;
    }
    usage
}

fn message(row: Value) -> Result<Entity, Error> {
    let cid = id(&row, "conversation_id")?;
    let mid = id(&row, "id")?;
    let role = id(&row, "role")?;
    if !row["timestamp"].is_i64() || !row["version"].is_i64() || !row["message_order"].is_i64() {
        return Err(invalid().into());
    }
    let mut extra = extras(&row)?;
    let mut usage = Value::Null;
    for (key, field) in [("prompt", "prompt_tokens"), ("completion", "completion_tokens"),
                         ("cached", "cached_tokens"), ("total", "total_tokens")] {
        if !row[field].is_null() {
            usage[key] = row[field].clone();
        }
    }
    let mut data = json!({
        "conversation_id":cid, "original_id":mid, "role":role.to_ascii_lowercase(),
        "created_ms":millis(&row["timestamp"]), "created_us":row["timestamp"],
        "updated_ms":millis(&row["updated_at"]), "updated_us":row["updated_at"],
        "group_id":row["group_id"], "version":row["version"], "speaker_id":row["sender_id"],
        "model_id":row["model_id"], "provider_id":row["provider_id"],
        "duration_ms":row["duration_ms"], "translation":row["translation"],
        "reasoning_segments_json":row["reasoning_segments_json"],
        "reasoning_start_ms":millis(&row["reasoning_start_at"]),
        "reasoning_start_us":row["reasoning_start_at"],
        "reasoning_finished_ms":millis(&row["reasoning_finished_at"]),
        "reasoning_finished_us":row["reasoning_finished_at"],
        "is_streaming":row["is_streaming"] == 1, "parts":[], "artifacts":[],
    });
    data["last_usage"] = finish_usage(&mut extra);
    data["usage"] = usage;
    data["extras"] = extra;
    let scoped = scoped_id(cid, mid);
    data["native"] = row;
    Ok(Entity::new("message", scoped, data))
}

pub(super) fn managed_path(uri: &str) -> Option<String> {
    let path = if let Some(encoded) = uri.strip_prefix("kelivo-file:///") {
        percent_decode_str(encoded).decode_utf8().ok()?.into_owned()
    } else {
        if uri.contains("://") && !uri.starts_with("file://") {
            return None;
        }
        let normalized = uri.trim_start_matches("file://").replace('\\', "/");
        let mut tail = normalized.as_str();
        loop {
            let (root, rest) = tail.split_once('/')?;
            if matches!(root, "upload" | "images" | "avatars" | "fonts" | "sessions" | "skills" | "workspaces" | "generations") {
                break tail.to_owned();
            }
            tail = rest;
        }
    };
    lcb_storage::canonical_member_name(&path).ok()
}

fn structured_part(kind: &str, payload: &str, paths: &HashMap<String, String>) -> Option<Value> {
    let Value::Object(mut event) = serde_json::from_str(payload).ok()? else { return None };
    let mut part = json!({});
    if kind == "tool_call" {
        part["kind"] = "tool".into();
        if let Some(arguments) = event.remove("arguments") {
            part["input_json"] = arguments.to_string().into();
        }
        for (wire, normalized) in [("id", "call_id"), ("name", "name"), ("metadata", "metadata"), ("status", "status")] {
            if let Some(value) = event.remove(wire) {
                part[normalized] = value;
            }
        }
        part["output"] = match event.remove("content") {
            Some(text @ Value::String(_)) => {
                let mut child = json!({"kind":"text"});
                child["text"] = text;
                Value::Array(vec![child])
            }
            Some(value) => {
                // Preserve a non-string native tool result as a typed value.
                let output = if value.is_null() { json!([]) } else { json!([{"kind":"text", "text":value.to_string()}]) };
                part["native"]["content"] = value;
                output
            }
            None => json!([]),
        };
    } else {
        let uri = event.get("uri")?.as_str().filter(|s| !s.is_empty())?;
        let asset = managed_path(uri).or_else(|| {
            let key = event.get("assetId")?.as_str()?;
            Some(paths.get(key).cloned().unwrap_or_else(|| key.to_owned()))
        });
        if kind == "file" && event.get("name")?.as_str()?.is_empty() {
            return None;
        }
        part["kind"] = kind.into();
        for (key, column) in [("uri", "uri"), ("name", "name"), ("mime", "mime"), ("unavailable", "unavailable"), ("generation_item_id", "generationItemId")] {
            if let Some(value) = event.remove(column) {
                part[key] = value;
            }
        }
        if let Some(asset) = asset {
            part["asset_id"] = asset.into();
        }
        // assetId is a database identity, not the archive member name.
        if let Some(db_id) = event.remove("assetId") {
            part["drift_asset_id"] = db_id;
            part["native"]["entry"] = part["asset_id"].clone();
        }
    }
    if !event.is_empty() {
        part["native"]["extra"] = Value::Object(event);
    }
    Some(part)
}

fn read_part(mut row: Value, paths: &HashMap<String, String>) -> Result<Value, StorageError> {
    let payload = row["payload"].take();
    let raw = payload.as_str().ok_or_else(invalid)?;
    let kind = id(&row, "kind")?;
    let mut part = match kind {
        "text" | "reasoning" => {
            let mut part = json!({"kind":kind});
            part["text"] = payload;
            part
        }
        "tool_call" | "image" | "file" => structured_part(kind, raw, paths).unwrap_or_else(|| {
            // Drift hydrates malformed parts as opaque records for lossless replay.
            json!({"kind":"unknown", "raw_kind":kind, "raw_payload":raw})
        }),
        _ => {
            let mut part = json!({"kind":"unknown", "raw_kind":kind});
            part["raw_payload"] = payload;
            part
        }
    };
    part["native"]["kind"] = kind.into();
    for key in ["part_id", "ordinal", "created_at", "updated_at"] {
        part["native"][key] = row[key].take();
    }
    Ok(part)
}

fn read_artifact(mut row: Value) -> Result<Value, StorageError> {
    if !row["payload"].is_string() {
        return Err(invalid());
    }
    let mut artifact = json!({
        "kind":id(&row,"kind")?, "created_ms":millis(&row["created_at"]),
        "created_us":row["created_at"], "updated_ms":millis(&row["updated_at"]),
        "updated_us":row["updated_at"],
    });
    artifact["payload"] = row["payload"].take();
    Ok(artifact)
}

fn read_children(doc: &mut Document, db: &Database, messages: &HashMap<String, usize>) -> Result<(), Error> {
    let paths: HashMap<_, _> = doc.of("drift_asset").filter_map(|asset| {
        Some((asset.id.clone(), managed_path(string(&asset.data, "path")?)?))
    }).collect();
    // Parts and provider artifacts can be much larger than their owner rows.
    // Move each payload directly into its message instead of materializing a
    // second transcript, and check both halves of the composite owner key.
    for (sql, field) in [
        ("SELECT * FROM message_part_rows ORDER BY revision_id,ordinal", "parts"),
        ("SELECT * FROM provider_artifact_rows ORDER BY revision_id,kind", "artifacts"),
    ] {
        db.each(sql, &[], |row| {
            let index = *messages.get(id(&row, "revision_id")?).ok_or_else(invalid)?;
            let message = &mut doc.entities[index].data;
            if row["conversation_id"] != message["conversation_id"] {
                return Err(invalid());
            }
            let child = if field == "parts" { read_part(row, &paths)? } else { read_artifact(row)? };
            message[field].as_array_mut().ok_or_else(invalid)?.push(child);
            Ok(())
        })?;
    }
    Ok(())
}

fn conversation(row: Value) -> Result<Entity, Error> {
    let cid = id(&row, "id")?.to_owned();
    let suggestions = decode(&row["chat_suggestions_json"])?;
    let extra = extras(&row)?;
    if !row["title"].is_string() || !row["created_at"].is_i64() || !row["updated_at"].is_i64()
        || !suggestions.is_array() || list(&suggestions).iter().any(|s| !s.is_string()) {
        return Err(invalid().into());
    }
    let boundary = row["truncate_index"].as_i64().ok_or_else(invalid)?;
    let mut data = json!({
        "title":row["title"], "created_us":row["created_at"], "created_ms":millis(&row["created_at"]),
        "updated_us":row["updated_at"], "updated_ms":millis(&row["updated_at"]),
        "assistant_id":row["assistant_id"], "is_pinned":row["is_pinned"] == 1,
        "summary":row["summary"], "last_summarized_count":row["last_summarized_message_count"],
        "chat_model_provider":row["chat_model_provider"], "chat_model_id":row["chat_model_id"],
        "injected_memory_hash":row["injected_memory_hash"],
        "last_memory_extracted_order":row["last_memory_extracted_order"],
        "truncate_slot":(boundary >= 0).then_some(boundary), "mcp_ids":[],
        "conversation_kind":"normal", "active_node_id":null,
    });
    if let Some(group) = string(&extra, "groupChat.id") {
        data["conversation_kind"] = "group".into();
        data["group_chat_id"] = group.into();
    }
    data["suggestions"] = suggestions;
    data["extras"] = extra;
    data["native"] = row;
    Ok(Entity::new("conversation", cid, data))
}

#[derive(Default)]
struct Timeline {
    // The timeline position is the order of the first occurrence, even if a
    // revision was appended much later, after a follow-up question.
    position: HashMap<String, usize>,
    slots: Vec<Vec<usize>>,
}

impl Timeline {
    fn add(&mut self, key: &str, index: usize) {
        let position = *self.position.entry(key.to_owned()).or_insert_with(|| {
            self.slots.push(Vec::new());
            self.slots.len() - 1
        });
        self.slots[position].push(index);
    }

    fn link(&self, doc: &mut Document, owner: usize) -> Result<(), Error> {
        let conv = &doc.entities[owner];
        let cid = conv.id.clone();
        let mut choices = decode(&conv.data["native"]["version_selections_json"])?;
        let choices = choices.as_object_mut().ok_or_else(invalid)?;
        let mut parent = Value::Null;
        let mut stale = 0;
        for (position, members) in self.slots.iter().enumerate() {
            let first = &doc.entities[members[0]].data;
            let key = string(first, "group_id").unwrap_or(id(first, "original_id")?).to_owned();
            let choice = choices.remove(&key);
            let requested = choice.as_ref().and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()));
            let mut ids = Vec::with_capacity(members.len());
            let mut versions = Vec::with_capacity(members.len());
            let mut selected = None;
            let mut latest = (i64::MIN, members[0]);
            for &index in members {
                let message = &mut doc.entities[index];
                let version = message.data["version"].as_i64().ok_or_else(invalid)?;
                if requested == Some(version) { selected = Some(index); }
                if version > latest.0 { latest = (version, index); }
                versions.push(version);
                ids.push(Value::String(message.id.clone()));
                message.data["parent_id"] = parent.clone();
                message.data["position"] = position.into();
            }
            if members.len() > 1 && versions.iter().collect::<HashSet<_>>().len() != versions.len() {
                return Err(conflict());
            }
            if choice.is_some() && selected.is_none() { stale += 1; }
            let chosen = &doc.entities[selected.unwrap_or(latest.1)];
            parent = Value::String(chosen.id.clone());
            // NULL group_id denotes a genuine singleton, not a shared group of
            // every unversioned message. Keep its SQL representation intact.
            if members.len() > 1 || string(&chosen.data, "group_id").is_some() || choice.is_some() {
                let mut data = json!({"conversation_id":cid, "position":position,
                    "group_id":key, "selected_message_id":parent, "selection_explicit":selected.is_some(),
                    "speaker_id":chosen.data["speaker_id"], "version_numbers":versions});
                data["message_ids"] = Value::Array(ids);
                doc.push(Entity::new("revision_group", scoped_id(&cid, &key), data))?;
            }
        }
        stale += choices.len();
        if stale > 0 {
            doc.diagnostics.push(Diagnostic::loss("selection_unavailable", "revision_group",
                "A stored selection no longer identifies an available revision.").counted(stale));
        }
        doc.entities[owner].data["active_node_id"] = parent;
        Ok(())
    }
}

fn boundary(operations: &[Value], positions: &HashMap<String, usize>) -> Result<Option<usize>, Error> {
    // A fixed start includes its anchor. A clear hides the anchor as well.
    // Compression changes the prompt, not the visible history boundary.
    for op in operations.iter().rev() {
        if op["revoked"] == true { continue; }
        let offset = match id(op, "kind")? {
            "start" => 0,
            "clear" => 1,
            "compress" => continue,
            _ => return Err(invalid().into()),
        };
        let anchor = positions.get(id(op, "anchor")?).ok_or_else(conflict)?;
        return Ok(Some(anchor + offset));
    }
    Ok(None)
}

fn read_context(doc: &mut Document, db: &Database, timelines: &HashMap<String, (usize, Timeline)>) -> Result<(), Error> {
    if !db.query("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='extension_entity_rows'", &[])?.is_empty() {
        for mut row in db.query("SELECT * FROM extension_entity_rows WHERE kind='conversationContext' ORDER BY id", &[])? {
            let cid = id(&row, "id")?.to_owned();
            let (owner, timeline) = timelines.get(&cid).ok_or_else(conflict)?;
            if !row["owner_id"].is_null() && row["owner_id"] != cid { return Err(conflict()); }
            let operations = decode(&row["payload"].take())?;
            let ops = operations.as_array().ok_or_else(invalid)?;
            let slot = boundary(ops, &timeline.position)?;
            let conv = &mut doc.entities[*owner].data;
            if !ops.is_empty() {
                if conv["truncate_slot"].as_i64().is_some_and(|n| n > 0) { return Err(conflict()); }
                conv["truncate_slot"] = json!(slot);
                conv["native"]["context_boundary"] = json!(slot);
            }
            let mut data = json!({"conversation_id":cid, "sort_order":row["sort_order"],
                "updated_ms":millis(&row["updated_at"]), "updated_us":row["updated_at"]});
            data["operations"] = operations;
            data["native"] = row;
            doc.push(Entity::new("conversation_context", cid, data))?;
        }
    }
    Ok(())
}

fn reasoning_times(data: &mut Value) {
    if data["reasoning_start_us"].is_null() && data["reasoning_finished_us"].is_null() {
        return;
    }
    let parts = list(&data["parts"]);
    let Some(first) = parts.iter().position(|p| p["kind"] == "reasoning") else { return };
    let last = parts.iter().rposition(|p| p["kind"] == "reasoning").unwrap_or(first);
    for (index, field, wire) in [(first, "created_ms", "reasoning_start_ms"),
                                 (first, "created_us", "reasoning_start_us"),
                                 (last, "finished_ms", "reasoning_finished_ms"),
                                 (last, "finished_us", "reasoning_finished_us")] {
        let value = data[wire].take();
        data["parts"][index][field] = value;
    }
}

pub(crate) fn read(doc: &mut Document, db: &Database) -> Result<(), Error> {
    doc.scope.insert("chats".into());
    let mut timelines = HashMap::new();
    let start = doc.entities.len();
    for row in db.query("SELECT * FROM conversation_rows ORDER BY rowid", &[])? {
        let conv = conversation(row)?;
        timelines.insert(conv.id.clone(), (doc.entities.len(), Timeline::default()));
        doc.push(conv)?;
    }
    for row in db.query("SELECT * FROM conversation_mcp_server_rows ORDER BY conversation_id,ordinal", &[])? {
        let (owner, _) = timelines.get(id(&row, "conversation_id")?).ok_or_else(conflict)?;
        doc.entities[*owner].data["mcp_ids"].as_array_mut().ok_or_else(invalid)?.push(id(&row, "server_id")?.into());
    }
    let mut messages = HashMap::new();
    let first_message = doc.entities.len();
    let mut failure = None;
    let mut push = |row| -> Result<(), Error> {
        let message = message(row)?;
        let (owner, timeline) = timelines.get_mut(id(&message.data, "conversation_id")?).ok_or_else(conflict)?;
        let mid = id(&message.data, "original_id")?;
        if messages.insert(mid.to_owned(), doc.entities.len()).is_some() { return Err(conflict()); }
        if doc.format == "cuplivo" && string(&message.data, "speaker_id").is_some() {
            doc.entities[*owner].data["conversation_kind"] = "group".into();
        }
        timeline.add(string(&message.data, "group_id").unwrap_or(mid), doc.entities.len());
        doc.push(message)
    };
    let result = db.each("SELECT * FROM message_rows ORDER BY conversation_id,message_order,id", &[], |row| {
        push(row).map_err(|error| {
            failure = Some(error);
            invalid()
        })
    });
    if let Some(error) = failure { return Err(error); }
    result?;
    read_children(doc, db, &messages)?;
    for index in first_message..doc.entities.len() {
        let data = &mut doc.entities[index].data;
        reasoning_times(data);
        // Quote targets can be in a later conversation. Only the ID changes;
        // the saved text and source offsets are immutable snapshots.
        if let Some(mut quotes) = data["extras"].as_object_mut().and_then(|obj| obj.remove("quotes")) {
            for quote in quotes.as_array_mut().ok_or_else(invalid)? {
                if let Some(target) = string(quote, "messageId").and_then(|mid| messages.get(mid)) {
                    quote["messageId"] = doc.entities[*target].id.as_str().into();
                }
            }
            doc.entities[index].data["extras"]["quotes"] = quotes;
        }
    }
    for owner in start..first_message {
        let (_, timeline) = timelines.get(&doc.entities[owner].id).ok_or_else(conflict)?;
        timeline.link(doc, owner)?;
    }
    read_context(doc, db, &timelines)
}

fn object(value: &Value) -> Value {
    if value.is_object() { value.clone() } else { json!({}) }
}

pub(super) fn encode_tool(part: &Value) -> Value {
    let mut event = object(&part["native"]["extra"]);
    for (field, native) in [("call_id", "id"), ("name", "name"), ("metadata", "metadata"), ("status", "status")] {
        if let Some(value) = part.get(field) {
            event[native] = value.clone();
        }
    }
    if let Some(input) = part.get("input_json") {
        event["arguments"] = match input.as_str() {
            Some(raw) => serde_json::from_str(raw).unwrap_or_else(|_| json!({"raw":raw})),
            None => input.clone(),
        };
    }
    let children = list(&part["output"]);
    if !children.is_empty() {
        let mut output = String::new();
        for (i, text) in children.iter().filter_map(|p| p["text"].as_str()).enumerate() {
            if i != 0 { output.push('\n'); }
            output.push_str(text);
        }
        // Non-string results are snapshots, not arguments. Only reuse their
        // native type if the normalized result has not been replaced.
        let original = &part["native"]["content"];
        event["content"] = if !original.is_null() && original.to_string() == output {
            original.clone()
        } else {
            output.into()
        };
    } else if part["native"].get("content") == Some(&Value::Null) && part.get("output").is_some() {
        event["content"] = Value::Null;
    }
    event
}

pub(super) fn encode_attachment(part: &Value) -> Result<Value, Error> {
    let mut file = object(&part["native"]["extra"]);
    let uri = string(part, "uri").or_else(|| string(part, "asset_id")).ok_or_else(invalid)?;
    file["uri"] = uri.into();
    if part["kind"] == "file" {
        let name = string(part, "name").or_else(|| uri.rsplit('/').next().filter(|n| !n.is_empty())).unwrap_or("file");
        file["name"] = name.into();
    }
    if let Some(mime) = part["mime"].as_str() { file["mime"] = mime.into(); }
    if part["unavailable"] == true || string(part, "uri").is_none() { file["unavailable"] = true.into(); }
    if part["asset_id"].is_string() && part["asset_id"] == part["native"]["entry"] && part["drift_asset_id"].is_string() {
        file["assetId"] = part["drift_asset_id"].clone();
    }
    if part["kind"] == "image" && part["generation_item_id"].is_string() {
        file["generationItemId"] = part["generation_item_id"].clone();
    }
    Ok(file)
}

fn encoded_part(part: &Value) -> Result<(&str, Value), Error> {
    let kind = id(part, "kind")?;
    Ok(match kind {
        "reasoning" | "text" => (kind, part["text"].as_str().unwrap_or_default().into()),
        "tool" => ("tool_call", encode_tool(part).to_string().into()),
        "image" | "file" => (kind, encode_attachment(part)?.to_string().into()),
        "unknown" if part["raw_payload"].is_string() => (id(part, "raw_kind")?, part["raw_payload"].clone()),
        _ => return Err(invalid().into()),
    })
}

pub(super) fn encode_finish(usage: &Value) -> Value {
    let mut finish = object(&usage["native"]);
    for (key, field) in USAGE {
        if let Some(count) = usage.get(key) { finish[field] = count.clone(); }
    }
    finish
}

fn encode_extras(data: &Value, ids: &HashMap<&str, &str>) -> Value {
    let mut extra = object(&data["extras"]);
    let usage = &data["last_usage"];
    if usage.is_object() {
        extra["tokens.finish"] = encode_finish(usage);
    }
    if let Some(quotes) = extra.get_mut("quotes").and_then(Value::as_array_mut) {
        for quote in quotes {
            if let Some(&mid) = string(quote, "messageId").and_then(|key| ids.get(key)) {
                quote["messageId"] = mid.into();
            }
        }
    }
    extra
}

fn reasoning_interval(data: &Value) -> Result<(Option<i64>, Option<i64>), Error> {
    let mut start = None;
    let mut end = None;
    for part in list(&data["parts"]).iter().filter(|part| part["kind"] == "reasoning") {
        if start.is_none() { start = created(part)?; }
        end = micros(part.get("finished_ms"), &part["finished_us"])?.or(end);
    }
    Ok((start.or(micros(data.get("reasoning_start_ms"), &data["reasoning_start_us"])?),
        end.or(micros(data.get("reasoning_finished_ms"), &data["reasoning_finished_us"])?)))
}

#[derive(Clone, Copy)]
struct Revision<'a> {
    group: Option<&'a str>,
    version: i64,
}

struct Output<'a> {
    db: &'a Database,
    ids: HashMap<&'a str, &'a str>,
    revisions: HashMap<&'a str, Revision<'a>>,
    selections: HashMap<&'a str, Map<String, Value>>,
    // Part IDs are global autoincrement row keys. Reuse them for native rows,
    // but allocate new ones for copied paths and collisions from another DB.
    part_ids: HashSet<i64>,
    next_part: i64,
}

impl<'a> Output<'a> {
    fn new(doc: &'a Document, db: &'a Database) -> Result<Self, Error> {
        let mut ids = HashMap::new();
        let mut next_part = 0;
        for message in doc.of("message") {
            ids.insert(message.id.as_str(), string(&message.data, "original_id").unwrap_or(&message.id));
            for part in list(&message.data["parts"]) {
                if let Some(key) = part["native"]["part_id"].as_i64() { next_part = next_part.max(key); }
            }
        }
        let mut result = Self { db, ids, revisions: HashMap::new(), selections: HashMap::new(),
            part_ids: HashSet::new(), next_part };
        for group in doc.of("revision_group") {
            let data = &group.data;
            let owner = id(data, "conversation_id")?;
            let key = string(data, "group_id").unwrap_or(&group.id);
            let members = list(&data["message_ids"]);
            let versions = list(&data["version_numbers"]);
            if members.len() != versions.len() || members.is_empty() { return Err(conflict()); }
            let mut latest = i64::MIN;
            let mut selected = None;
            for (member, number) in members.iter().zip(versions) {
                let version = number.as_i64().ok_or_else(conflict)?;
                let scoped = member.as_str().ok_or_else(conflict)?;
                latest = latest.max(version);
                if member == &data["selected_message_id"] { selected = Some(version); }
                if result.revisions.insert(scoped, Revision { group:Some(key), version }).is_some() {
                    return Err(conflict());
                }
            }
            // Omitting an implicit selection is correct only when Drift's
            // highest-version default still selects that exact revision.
            if let Some(version) = selected {
                if version != latest || data["selection_explicit"] == true ||
                    (members.len() > 1 && data["selection_explicit"].is_null()) {
                    let choices = result.selections.entry(owner).or_default();
                    if choices.insert(key.to_owned(), version.into()).is_some() { return Err(conflict()); }
                }
            }
        }
        Ok(result)
    }

    fn part_id(&mut self, part: &Value) -> Result<i64, Error> {
        if let Some(key) = part["native"]["part_id"].as_i64() {
            if self.part_ids.insert(key) { return Ok(key); }
        }
        self.next_part = self.next_part.checked_add(1).ok_or_else(conflict)?;
        Ok(self.next_part)
    }

    fn message(&mut self, message: &Entity, order: i64, fallback: i64) -> Result<(), Error> {
        let data = &message.data;
        let mid = *self.ids.get(message.id.as_str()).ok_or_else(conflict)?;
        let cid = id(data, "conversation_id")?;
        let timestamp = created(data)?.unwrap_or(fallback);
        let (start, end) = reasoning_interval(data)?;
        let usage = &data["usage"];
        let revision = self.revisions.get(message.id.as_str()).copied().unwrap_or(Revision {
            group: None, version: data["version"].as_i64().unwrap_or(0),
        });
        let fields = json!({
            "id":mid, "conversation_id":cid, "role":id(data,"role")?, "timestamp":timestamp,
            "model_id":data["model_id"], "provider_id":data["provider_id"], "total_tokens":usage["total"],
            "is_streaming":0, "reasoning_start_at":start, "reasoning_finished_at":end,
            "translation":data["translation"], "reasoning_segments_json":data["reasoning_segments_json"],
            "group_id":revision.group, "version":revision.version, "prompt_tokens":usage["prompt"],
            "completion_tokens":usage["completion"], "cached_tokens":usage["cached"],
            "duration_ms":data["duration_ms"].as_i64().or_else(|| data["generation_time_ms"].as_i64()),
            "message_order":order, "updated_at":updated(data)?, "sender_id":data["speaker_id"],
            "extras_json":encode_extras(data, &self.ids).to_string(),
        });
        self.db.insert("message_rows", &fields)?;
        let parts = list(&data["parts"]);
        let mut previous = -1;
        for part in parts {
            let (kind, payload) = encoded_part(part)?;
            let native = &part["native"];
            let ordinal = match native["ordinal"].as_i64() {
                Some(n) if n > previous => n,
                _ => previous.checked_add(1).ok_or_else(conflict)?,
            };
            previous = ordinal;
            let mut row = json!({"part_id":self.part_id(part)?, "conversation_id":cid, "revision_id":mid,
                "ordinal":ordinal, "kind":kind, "created_at":native["created_at"].as_i64().unwrap_or(timestamp),
                "updated_at":native["updated_at"].as_i64().unwrap_or(timestamp)});
            row["payload"] = payload;
            self.db.insert("message_part_rows", &row)?;
        }
        for artifact in list(&data["artifacts"]) {
            let kind = id(artifact, "kind")?;
            let payload = artifact["payload"].as_str().ok_or_else(invalid)?;
            self.db.insert("provider_artifact_rows", &json!({
                "conversation_id":cid, "revision_id":mid, "kind":kind, "payload":payload,
                "created_at":created(artifact)?.unwrap_or(timestamp), "updated_at":updated(artifact)?.unwrap_or(timestamp),
            }))?;
        }
        Ok(())
    }
}

fn remap_sources(operations: &mut [Value], ids: &HashMap<&str, &str>) {
    let remap = |value: &mut Value| {
        if let Some(&replacement) = value.as_str().and_then(|v| ids.get(v)) {
            *value = replacement.into();
        }
    };
    for op in operations {
        let Some(details) = op.get_mut("compressionDetails").and_then(Value::as_object_mut) else { continue };
        if let Some(sources) = details.get_mut("sourceRevisionIds").and_then(Value::as_array_mut) {
            for reference in sources { remap(reference); }
        }
        for key in ["imageSources", "toolSources"] {
            if let Some(sources) = details.get_mut(key).and_then(Value::as_object_mut) {
                for source in sources.values_mut() {
                    if let Some(reference) = source.get_mut("messageId") { remap(reference); }
                }
            }
        }
        if let Some(items) = details.get_mut("carried").and_then(|c| c.get_mut("items")).and_then(Value::as_array_mut) {
            for item in items {
                if let Some(reference) = item.get_mut("sourceMessageId") { remap(reference); }
                if let Some(replies) = item.pointer_mut("/reply/messageIds").and_then(Value::as_array_mut) {
                    for reference in replies { remap(reference); }
                }
            }
        }
    }
}

fn write_context(out: &Output<'_>, conv: &Entity, context: &Entity, messages: &[&Entity]) -> Result<(), Error> {
    let data = &context.data;
    let mut operations = data["operations"].as_array().ok_or_else(invalid)?.clone();
    // A merge may have changed raw group and revision IDs. Context operations
    // refer to those IDs, not to ordinals or positions in a rendered prompt.
    let mut groups = HashMap::new();
    let mut ids = HashMap::new();
    for message in messages {
        let original = &message.data["native"];
        let mid = out.ids[message.id.as_str()];
        let key = out.revisions.get(message.id.as_str()).and_then(|r| r.group).unwrap_or(mid);
        if let Some(previous) = string(original, "id") {
            ids.insert(previous, mid);
            groups.insert(string(original, "group_id").unwrap_or(previous), key);
        }
    }
    for op in &mut operations {
        for key in ["anchor", "appliedAfter"] {
            if let Some(&next) = string(op, key).and_then(|id| groups.get(id)) { op[key] = next.into(); }
        }
        if let Some(sources) = op.get_mut("groups").and_then(Value::as_array_mut) {
            for group in sources {
                if let Some(&next) = group.as_str().and_then(|id| groups.get(id)) { *group = next.into(); }
            }
        }
    }
    remap_sources(&mut operations, &ids);
    out.db.insert("extension_entity_rows", &json!({
        "kind":"conversationContext", "id":conv.id, "owner_id":conv.id,
        "sort_order":data["sort_order"].as_i64().unwrap_or(0),
        "updated_at":updated(data)?.or(updated(&conv.data)?).unwrap_or_default(),
        "payload":serde_json::to_string(&operations)?,
    }))?;
    Ok(())
}

fn write_conversation(out: &mut Output<'_>, conv: &Entity, context: Option<&Entity>) -> Result<i64, Error> {
    let data = &conv.data;
    let created = created(data)?.unwrap_or_default();
    let choices = out.selections.remove(conv.id.as_str()).unwrap_or_default();
    let has_context = context.is_some_and(|e| !list(&e.data["operations"]).is_empty());
    let truncate = if has_context { -1 } else { data["truncate_slot"].as_i64().unwrap_or(-1) };
    let fields = json!({
        "id":conv.id, "title":data["title"].as_str().unwrap_or_default(),
        "created_at":created, "updated_at":updated(data)?.unwrap_or(created),
        "is_pinned":i64::from(data["is_pinned"] == true), "assistant_id":data["assistant_id"],
        "truncate_index":truncate, "version_selections_json":Value::Object(choices).to_string(),
        "summary":data["summary"], "last_summarized_message_count":data["last_summarized_count"].as_i64().unwrap_or(0),
        "chat_suggestions_json":serde_json::to_string(list(&data["suggestions"]))?,
        "injected_memory_hash":data["injected_memory_hash"],
        "last_memory_extracted_order":data["last_memory_extracted_order"].as_i64().unwrap_or(-1),
        "chat_model_provider":data["chat_model_provider"], "chat_model_id":data["chat_model_id"],
        "extras_json":if data["extras"].is_object() { data["extras"].to_string() } else { "{}".to_owned() },
    });
    out.db.insert("conversation_rows", &fields)?;
    for (ordinal, server) in list(&data["mcp_ids"]).iter().enumerate() {
        out.db.insert("conversation_mcp_server_rows", &json!({
            "conversation_id":conv.id, "server_id":server, "ordinal":ordinal,
        }))?;
    }
    Ok(created)
}

// A revision added after a later turn retains its physical message_order.
// A changed graph, or two merged graphs with colliding physical positions,
// instead get a new contiguous order in the linearized path.
fn preserve_order(messages: &[&Entity]) -> bool {
    let mut seen = HashSet::with_capacity(messages.len());
    let mut first = None;
    let mut previous_slot = None;
    for message in messages {
        let d = &message.data;
        let Some(order) = d["native"]["message_order"].as_i64() else { return false };
        let Some(slot) = d["position"].as_i64() else { return false };
        if !seen.insert(order) { return false; }
        if previous_slot != Some(slot) {
            if first.is_some_and(|n| n >= order) { return false; }
            first = Some(order);
            previous_slot = Some(slot);
        } else if first.is_some_and(|n| n > order) {
            return false;
        }
    }
    true
}

pub(crate) fn write(doc: &Document, db: &Database, _target: &str) -> Result<(), Error> {
    let mut out = Output::new(doc, db)?;
    let mut messages: HashMap<&str, Vec<&Entity>> = HashMap::new();
    let mut contexts = HashMap::new();
    for message in doc.of("message") {
        messages.entry(id(&message.data, "conversation_id")?).or_default().push(message);
    }
    for context in doc.of("conversation_context") {
        if contexts.insert(id(&context.data, "conversation_id")?, context).is_some() { return Err(conflict()); }
    }
    for conversation in doc.of("conversation") {
        let context = contexts.remove(conversation.id.as_str());
        let timestamp = write_conversation(&mut out, conversation, context)?;
        let rows = messages.remove(conversation.id.as_str()).unwrap_or_default();
        let original_order = preserve_order(&rows);
        for (ordinal, message) in rows.iter().enumerate() {
            let order = if original_order { message.data["native"]["message_order"].as_i64().ok_or_else(invalid)? }
                else { ordinal as i64 };
            out.message(message, order, timestamp)?;
        }
        if let Some(context) = context { write_context(&out, conversation, context, &rows)?; }
    }
    if !messages.is_empty() || !contexts.is_empty() { return Err(conflict()); }
    Ok(())
}

fn loss(report: &mut Vec<Diagnostic>, category: &str, count: usize, detail: &str) {
    if count > 0 {
        report.push(Diagnostic::loss("unsupported_data", category, detail).counted(count));
    }
}

fn remove(data: &mut Value, key: &str) -> Option<Value> {
    data.as_object_mut()?.remove(key)
}

fn readable(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        _ => Some(value.to_string()),
    }
}

fn project_tool(part: &mut Value, room: bool, report: &mut Vec<Diagnostic>) {
    if let Some(state) = remove(part, "approval").filter(|v| !v.is_null()) {
        // Room's Auto is the absence of an explicit decision. Only omit it
        // for executed history, never translate it into a target permission.
        let default_history = room && !list(&part["output"]).is_empty()
            && state["type"] == "auto" && state.as_object().is_some_and(|v| v.len() == 1);
        if !default_history {
            loss(report, "tool approval", 1, "The target cannot restore this tool approval state.");
        }
    }
    if !part["started_ms"].is_null() || !part["finished_ms"].is_null() {
        loss(report, "tool timing", 1, "Drift stores tools in sequence without individual start and finish times.");
    }
    if let Some(raw) = part["input_json"].as_str() {
        // RikkaHub UIMessagePart.Tool.inputAsJson uses input.ifBlank { "{}" }.
        if room && raw.trim().is_empty() {
            part["input_json"] = "{}".into();
        } else if serde_json::from_str::<serde::de::IgnoredAny>(raw).is_err() {
            loss(report, "tool arguments", 1, "Invalid JSON arguments were retained as literal text.");
        }
    }
    let Some(children) = part.get_mut("output").and_then(Value::as_array_mut) else { return };
    if children.len() <= 1 && children.iter().all(|p| p["kind"] == "text") { return; }
    let mut output = String::new();
    let mut stack: Vec<_> = std::mem::take(children).into_iter().rev().collect();
    let mut non_text = 0;
    while let Some(mut child) = stack.pop() {
        if child["kind"] != "text" { non_text += 1; }
        if let Some(value) = string(&child, "text").or_else(|| string(&child, "uri")).or_else(|| string(&child, "name")) {
            if !output.is_empty() { output.push('\n'); }
            output.push_str(value);
        }
        if let Some(Value::Array(more)) = remove(&mut child, "output") {
            stack.extend(more.into_iter().rev());
        }
    }
    if non_text > 0 {
        loss(report, "tool output attachment", non_text, "Structured tool output was reduced to readable text and references.");
    } else {
        loss(report, "tool output", 1, "Separate text results were joined into one tool event.");
    }
    if !output.is_empty() { children.push(json!({"kind":"text", "text":output})); }
}

fn project_parts(data: &mut Value, native: bool, room: bool, report: &mut Vec<Diagnostic>) -> Result<(), Error> {
    let mut reasoning_starts = 0;
    let mut reasoning_ends = 0;
    let parts = data["parts"].as_array_mut().ok_or_else(invalid)?;
    parts.retain_mut(|part| {
        if !native {
            remove(part, "native");
            if part["kind"] != "tool" && part["metadata"].as_object().is_some_and(|o| !o.is_empty()) {
                loss(report, "part metadata", 1, "The target cannot store this part's provider metadata.");
            }
        }
        match part["kind"].as_str().unwrap_or_default() {
            "text" => true,
            "reasoning" => {
                reasoning_starts += usize::from(!part["created_ms"].is_null() || !part["created_us"].is_null());
                reasoning_ends += usize::from(!part["finished_ms"].is_null() || !part["finished_us"].is_null());
                if string(part, "reasoning_type").is_some_and(|kind| kind != "reasoning_text") {
                    loss(report, "reasoning type", 1, "The reasoning text was kept without its specialized type.");
                }
                true
            }
            "tool" => { project_tool(part, room, report); true }
            "image" | "file" | "document" | "video" | "audio" => {
                if matches!(part["kind"].as_str(), Some("video" | "audio")) {
                    loss(report, "attachment part", 1, "Audio or video was kept as a file attachment.");
                    if part["mime"].is_null() {
                        part["mime"] = Value::from(if part["kind"] == "video" { "video/mp4" } else { "audio/mpeg" });
                    }
                    part["kind"] = "file".into();
                } else if part["kind"] == "document" {
                    part["kind"] = "file".into();
                }
                if string(part, "uri").is_none() && string(part, "asset_id").is_none() {
                    loss(report, "attachment", 1, "An attachment without a file reference was reduced to its visible description.");
                    let Some(text) = string(part, "text").or_else(|| string(part, "name")) else { return false };
                    *part = json!({"kind":"text", "text":text});
                }
                true
            }
            "unknown" if native && part["raw_kind"].is_string() && part["raw_payload"].is_string() => true,
            _ => {
                let server = part["kind"] == "server_tool";
                loss(report, if server { "server tool" } else { "message part" }, 1,
                    "The target has no equivalent part. Only readable output was retained.");
                let Some(mut text) = readable(&part["text"]).or_else(|| readable(&part["output_json"]))
                    .or_else(|| part["output"].as_str().map(str::to_owned)).or_else(|| readable(&part["uri"]))
                    .or_else(|| part["content"].as_str().map(str::to_owned)) else { return false };
                if let Some(title) = string(part, "title") { text = format!("{title}\n{text}"); }
                *part = json!({"kind":"text", "text":text});
                true
            }
        }
    });
    if !native && parts.is_empty() { parts.push(json!({"kind":"text", "text":""})); }
    if reasoning_starts > 1 || reasoning_ends > 1 {
        loss(report, "reasoning timeline", 1, "Individual reasoning intervals were reduced to one message interval.");
    }
    Ok(())
}

fn project_message(data: &mut Value, source: &str, legacy: bool, report: &mut Vec<Diagnostic>) -> Result<(), Error> {
    let native = matches!(source, "kelivo" | "cuplivo");
    if data["is_streaming"] == true {
        data["is_streaming"] = false.into();
        report.push(Diagnostic::info("value_defaulted", "streaming", "An unfinished response was restored as non-streaming."));
    }
    if !matches!(data["role"].as_str(), Some("user" | "assistant")) {
        report.push(Diagnostic::loss("historical_type_normalized", "message role",
            "An unsupported message role was mapped to assistant."));
        data["role"] = "assistant".into();
    }
    if data["created_ms"].is_null() && data["created_us"].is_null() {
        report.push(Diagnostic::loss("value_defaulted", "timestamp", "A message without a timestamp uses its conversation time."));
    }
    if let Some(annotations) = remove(data, "annotations") {
        loss(report, "annotation", list(&annotations).len(), "Drift does not represent message annotations.");
    }
    if !data["step_count"].is_null() {
        loss(report, "step count", 1, "The target cannot store a generation step count.");
    }
    if !data["model_snapshot"].is_null() {
        loss(report, "model snapshot", 1, "Only the historical provider and model identifiers can be stored.");
    }
    if !data["finished_ms"].is_null() || !data["finished_us"].is_null() {
        loss(report, "finish time", 1, "The target does not store a separate message completion timestamp.");
    }
    if !native {
        remove(data, "native");
        if let Some(extra) = data.get_mut("extras").and_then(Value::as_object_mut) {
            let previous = extra.len();
            extra.retain(|key, _| matches!(key.as_str(), "tokens.reasoning" | "tokens.cacheWrite" |
                "tokens.requests" | "tokens.byRequest" | "timing.firstTokenMs" | "timing.firstResponseMs"));
            loss(report, "message extras", previous - extra.len(), "The target does not understand these message properties.");
        }
        if let Some(usage) = data.get_mut("last_usage") { remove(usage, "native"); }
    }
    if !native || legacy {
        if let Some(artifacts) = data.get_mut("artifacts").and_then(Value::as_array_mut) {
            let previous = artifacts.len();
            artifacts.retain(|a| a["kind"] == "gemini_thought_signature" && a["payload"].is_string());
            artifacts.truncate(1);
            loss(report, "provider artifact", previous - artifacts.len(), "Only one Gemini thought signature can be transferred per message.");
        }
    }
    project_parts(data, native, source == "rikkahub", report)?;
    Ok(())
}

// An association is never resolved by display name, except the explicit Room
// skill-name representation (and then only if the name is unique).
#[derive(Default)]
struct Bindings {
    prompts: HashSet<String>,
    names: HashMap<String, String>,
    servers: HashSet<String>,
    skills: HashMap<String, Option<String>>,
    instructions: HashSet<String>,
    books: HashSet<String>,
    workspaces: HashSet<String>,
    rosters: HashMap<String, String>,
    groups: HashSet<String>,
}

impl Bindings {
    fn new(doc: &Document) -> Self {
        let mut result = Self::default();
        for e in &doc.entities {
            match e.kind.as_str() {
                "assistant" => {
                    if e.data["allow_conversation_system_prompt"] == true { result.prompts.insert(e.id.clone()); }
                    if let Some(name) = string(&e.data, "name") { result.names.insert(e.id.clone(), name.to_owned()); }
                }
                "mcp_server" | "mcp" => { result.servers.insert(e.id.clone()); }
                "instruction" => { result.instructions.insert(e.id.clone()); }
                "world_book" => { result.books.insert(e.id.clone()); }
                "workspace" => { result.workspaces.insert(e.id.clone()); }
                "group_chat" => {
                    result.groups.insert(e.id.clone());
                    if let Some(cid) = string(&e.data, "conversation_id") {
                        result.rosters.insert(cid.to_owned(), e.id.clone());
                    }
                }
                "skill" => {
                    if let Some(name) = string(&e.data, "name") {
                        result.skills.entry(name.to_owned()).and_modify(|v| *v = None).or_insert_with(|| Some(e.id.clone()));
                    }
                }
                _ => ()
            }
        }
        for e in doc.of("skill") { result.skills.insert(e.id.clone(), Some(e.id.clone())); }
        result
    }

    fn filter(&self, data: &mut Value, report: &mut Vec<Diagnostic>) {
        let mut missing = 0;
        let allowed = string(data, "assistant_id").is_some_and(|id| self.prompts.contains(id));
        let extra = &mut data["extras"];
        if !allowed && remove(extra, "prompt.system").is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
            loss(report, "conversation prompt", 1, "The source assistant did not permit a conversation-specific system prompt.");
        }
        if string(extra, "workspace.id").is_some_and(|id| !self.workspaces.contains(id)) {
            remove(extra, "workspace.id");
            remove(extra, "workspace.cwd");
            remove(data, "workspace_id");
            missing += 1;
        }
        for (name, valid) in [("prompt.instructionIds", &self.instructions), ("prompt.worldBookIds", &self.books)] {
            if let Some(values) = data["extras"].get_mut(name).and_then(Value::as_array_mut) {
                let before = values.len();
                values.retain(|id| id.as_str().is_some_and(|s| valid.contains(s)));
                missing += before - values.len();
            }
        }
        if let Some(values) = data["extras"].get_mut("skills.ids").and_then(Value::as_array_mut) {
            let before = values.len();
            values.retain_mut(|id| {
                if let Some(Some(mapped)) = id.as_str().and_then(|s| self.skills.get(s)) {
                    if id.as_str() != Some(mapped.as_str()) { *id = mapped.as_str().into(); }
                    true
                } else { false }
            });
            missing += before - values.len();
        }
        if missing > 0 {
            report.push(Diagnostic::loss("identity_reference_unresolved", "conversation settings",
                "Unavailable workspace, prompt or skill bindings were removed.").counted(missing));
        }
    }
}

fn project_conversation(conv: &mut Entity, links: &Bindings, native: bool, target: &str, legacy: bool,
                        report: &mut Vec<Diagnostic>) -> Result<(), Error> {
    let data = &mut conv.data;
    if data["extras"].is_null() { data["extras"] = json!({}); }
    if !data["extras"].is_object() { return Err(invalid().into()); }
    if let Some(values) = data.get_mut("mcp_ids").and_then(Value::as_array_mut) {
        let mut seen = HashSet::new();
        let before = values.len();
        values.retain(|value| value.as_str().is_some_and(|key| !key.is_empty() &&
            (native || links.servers.contains(key)) && seen.insert(key.to_owned())));
        if before != values.len() {
            report.push(Diagnostic::loss("identity_reference_unresolved", "mcp server",
                "Unavailable or duplicate conversation MCP references were removed.").counted(before - values.len()));
        }
        if !native && !values.is_empty() {
            loss(report, "conversation MCP", 1, "The server association was retained; the assistant still controls available tools.");
        }
    }
    if !native {
        remove(data, "native");
        if let Some(workspace) = string(data, "workspace_id").map(str::to_owned) {
            data["extras"]["workspace.id"] = workspace.into();
        }
        let props = data["extras"].as_object_mut().ok_or_else(invalid)?;
        let nonempty = props.remove("config").is_some_and(|v| v.as_object().is_some_and(|m| !m.is_empty()));
        let before = props.len();
        props.retain(|key, _| matches!(key.as_str(), "workspace.id" | "workspace.cwd" | "skills.ids" |
            "prompt.system" | "prompt.instructionIds" | "prompt.worldBookIds"));
        loss(report, "conversation extras", before - props.len() + usize::from(nonempty),
            "The target cannot apply these conversation settings.");
        links.filter(data, report);
        if data["truncate_slot"].as_i64().is_some_and(|n| n >= 0) {
            report.push(Diagnostic::loss("context_boundary_approximated", "context boundary",
                "The selected checkpoint was mapped to a fixed revision-group boundary."));
        }
    }
    if target == "kelivo" {
        let props = data["extras"].as_object_mut().ok_or_else(invalid)?;
        let previous = props.len();
        props.retain(|key, _| !key.starts_with("proactiveCare.") && !key.starts_with("manualCompress."));
        loss(report, "cuplivo semantics", previous - props.len(), "The target does not implement proactive conversation controls.");
        let grouped = props.remove("groupChat.id").is_some() || data["group_chat_id"].is_string() || data["conversation_kind"] == "group";
        if grouped {
            data["conversation_kind"] = "normal".into();
            remove(data, "group_chat_id");
            loss(report, "group chat", 1, "The group conversation was kept as an ordinary conversation.");
        }
    } else if !legacy {
        let roster = string(data, "group_chat_id").or_else(|| string(&data["extras"], "groupChat.id"))
            .or_else(|| links.rosters.get(&conv.id).map(String::as_str)).map(str::to_owned);
        if let Some(key) = roster {
            if links.groups.contains(&key) {
                data["assistant_id"] = Value::Null;
                data["conversation_kind"] = "group".into();
                data["extras"]["groupChat.id"] = key.into();
            } else {
                remove(&mut data["extras"], "groupChat.id");
                remove(data, "group_chat_id");
                data["conversation_kind"] = "normal".into();
                report.push(Diagnostic::loss("identity_reference_unresolved", "group chat", "The referenced roster was not supplied."));
            }
        }
    }
    Ok(())
}

fn quote_speaker(data: &mut Value, links: &Bindings) {
    if data["role"] != "assistant" { return; }
    let Some(id) = string(data, "speaker_id") else { return };
    let name = links.names.get(id).map(String::as_str).unwrap_or(id);
    let prefix = format!("> **{name}**:\n>");
    let Some(parts) = data["parts"].as_array_mut() else { return };
    if let Some(part) = parts.iter_mut().find(|p| p["kind"] == "text") {
        let body = part["text"].as_str().unwrap_or_default();
        part["text"] = format!("{prefix} {}", body.replace('\n', "\n> ")).into();
    } else {
        parts.insert(0, json!({"kind":"text", "text":prefix}));
    }
}

fn split_lineages(doc: &mut Document) -> Result<(), Error> {
    let mut remap = HashMap::new();
    let mut affected = HashSet::new();
    for group in doc.entities.iter_mut().filter(|e| e.kind == "revision_group") {
        let id_entity = group.id.clone();
        let data = &mut group.data;
        let owner = id(data, "conversation_id")?;
        let subgroup = string(data, "subgroup_id");
        let speaker = string(data, "speaker_id");
        // Drift already assigns a stable group ID to each speaker turn. Only
        // the historical reader partitions one such ID into several lineages.
        if subgroup.is_none() && (speaker.is_none() || doc.native["legacy"].is_null()) { continue; }
        let key = string(data, "group_id").unwrap_or(&id_entity);
        let name = format!("urn:libchatbackups:lineage/{}/{}:{}:{}:{}",
            owner.len(), owner, key, subgroup.unwrap_or(""), speaker.unwrap_or(""));
        let new_id = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
        affected.insert(owner.to_owned());
        for member in list(&data["message_ids"]) {
            remap.insert(member.as_str().ok_or_else(conflict)?.to_owned(), new_id.clone());
        }
        data["group_id"] = new_id.into();
        data["lineage_split"] = true.into();
        remove(data, "subgroup_id");
    }
    for message in doc.entities.iter_mut().filter(|e| e.kind == "message") {
        if let Some(group) = remap.remove(&message.id) {
            message.data["group_id"] = group.into();
            remove(&mut message.data, "subgroup_id");
        }
    }
    if !affected.is_empty() {
        loss(&mut doc.diagnostics, "group lineage", affected.len(), "Parallel speaker lineages were stored in independent revision groups.");
    }
    Ok(())
}

fn project_context(doc: &mut Document, legacy: bool, native: bool) -> Result<(), Error> {
    if doc.of("conversation_context").next().is_none() && !doc.dirty.iter().any(|(kind, _)| kind == "conversation_context") {
        return Ok(());
    }
    let mut contexts = HashMap::new();
    let mut positions: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut changed = HashSet::new();
    for (index, e) in doc.entities.iter().enumerate() {
        match e.kind.as_str() {
            "conversation_context" => {
                let owner = id(&e.data, "conversation_id")?;
                if contexts.insert(owner.to_owned(), index).is_some() { return Err(conflict()); }
            }
            "message" => {
                let owner = id(&e.data, "conversation_id")?;
                let key = string(&e.data, "group_id").or_else(|| string(&e.data, "original_id")).unwrap_or(&e.id);
                let map = positions.entry(owner.to_owned()).or_default();
                let fallback = map.len();
                map.entry(key.to_owned()).or_insert(e.data["position"].as_u64().map_or(fallback, |n| n as usize));
                if doc.dirty.contains(&(e.kind.clone(), e.id.clone())) {
                    changed.insert(scoped_id(owner, key));
                }
            }
            _ => ()
        }
    }
    let mut dropped = HashSet::new();
    let mut revoked = 0;
    let mut lost = 0;
    let empty = HashMap::new();
    for index in 0..doc.entities.len() {
        let conv = &doc.entities[index];
        if conv.kind != "conversation" { continue; }
        let cid = conv.id.clone();
        let original = conv.data["native"].get("context_boundary");
        let override_slot = original.is_some_and(|v| *v != conv.data["truncate_slot"]);
        let derived = original.is_some();
        let Some(ctx) = contexts.remove(&cid) else {
            // The portable slot is a derived view of the operation list. A
            // removal must not recreate that operation as a legacy cutoff.
            if derived && !override_slot && doc.dirty.contains(&("conversation_context".into(), cid)) {
                doc.entities[index].data["truncate_slot"] = Value::Null;
            }
            continue;
        };
        let ops = doc.entities[ctx].data["operations"].as_array_mut().ok_or_else(invalid)?;
        if !native || override_slot {
            lost += ops.len();
            dropped.insert(ctx);
            continue;
        }
        if !ops.is_empty() || derived {
            let order = positions.get(&cid).unwrap_or(&empty);
            let mut deactivated = HashSet::<String>::new();
            for op in &mut *ops {
                if op["revoked"] == true { continue; }
                let detached = ["anchor", "appliedAfter"].iter().any(|field| {
                    string(op, field).is_some_and(|key| !order.contains_key(key))
                });
                let stale = op["kind"] == "compress" && list(&op["groups"]).iter().filter_map(Value::as_str)
                    .any(|key| !order.contains_key(key) || changed.contains(&scoped_id(&cid, key)));
                let dependent = list(&op["dependencies"]).iter().filter_map(Value::as_str).any(|key| deactivated.contains(key));
                if detached || stale || dependent {
                    if let Some(key) = string(op, "id") { deactivated.insert(key.to_owned()); }
                    op["revoked"] = true.into();
                    revoked += 1;
                }
            }
            let slot = boundary(ops, order)?;
            if legacy { lost += ops.len(); }
            doc.entities[index].data["truncate_slot"] = json!(slot);
        }
        if legacy { dropped.insert(ctx); }
    }
    if !contexts.is_empty() { return Err(conflict()); }
    if !dropped.is_empty() {
        let mut index = 0;
        doc.entities.retain(|e| {
            let keep = !dropped.contains(&index);
            index += 1;
            if !keep { doc.dirty.insert((e.kind.clone(), e.id.clone())); }
            keep
        });
    }
    loss(&mut doc.diagnostics, "conversation context", lost,
        "The operation history was omitted; only an available fixed boundary can be preserved.");
    loss(&mut doc.diagnostics, "conversation context", revoked,
        "Context operations invalidated by changed revisions were revoked.");
    Ok(())
}

pub(crate) fn project(doc: &mut Document, target: &str, legacy: bool) -> Result<(), Error> {
    let native = matches!(doc.format.as_str(), "kelivo" | "cuplivo");
    project_context(doc, legacy, native)?;
    if !legacy || target == "kelivo" { split_lineages(doc)?; }
    let links = Bindings::new(doc);
    let mut decorated = 0;
    for entity in &mut doc.entities {
        match entity.kind.as_str() {
            "conversation" => project_conversation(entity, &links, native, target, legacy, &mut doc.diagnostics)?,
            "message" => {
                let data = &mut entity.data;
                project_message(data, &doc.format, legacy, &mut doc.diagnostics)?;
                if target == "kelivo" && data["role"] == "assistant" && string(data, "speaker_id").is_some()
                    && (legacy || doc.format == "cuplivo") {
                    quote_speaker(data, &links);
                    decorated += 1;
                }
            }
            _ => ()
        }
    }
    loss(&mut doc.diagnostics, "group speaker", decorated,
        "The target does not display group senders, so assistant replies were labeled with their speakers.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;
    use lcb_core::{linearize, Edit};

    fn transcript() -> Database {
        let db = schema::create("kelivo", 9).unwrap();
        db.batch(r#"
            INSERT INTO conversation_rows
                (id,title,created_at,updated_at,is_pinned,truncate_index,version_selections_json,
                 last_summarized_message_count,chat_suggestions_json,last_memory_extracted_order,extras_json)
            VALUES ('c','Title',101,103,0,1,'{"g":2}',0,'["hi"]',-1,'{"future":{"flag":true}}');
            INSERT INTO conversation_mcp_server_rows VALUES ('c','second',1),('c','first',0);
            INSERT INTO message_rows
                (id,conversation_id,role,timestamp,group_id,version,message_order,is_streaming,extras_json)
            VALUES ('q','c','user',0,NULL,0,1,0,'{}'),
                   ('a','c','assistant',1001,'g',2,4,0,'{"tokens.finish":{"totalTokens":7},"future":false}'),
                   ('next','c','user',2001,NULL,0,7,0,'{}'),
                   ('last','c','assistant',3001,'g',5,8,0,'{}');
            UPDATE message_rows SET reasoning_start_at=1002,reasoning_finished_at=1008,updated_at=1111,
                reasoning_segments_json='[]',prompt_tokens=1,total_tokens=9,translation='saved' WHERE id='a';
            INSERT INTO message_part_rows
                (conversation_id,revision_id,ordinal,kind,payload,created_at,updated_at)
            VALUES ('c','a',5,'tool_call','{"id":"call","name":"search","arguments":{"q":"hi"},"content":"found","metadata":{"state":1},"future":true}',200,300),
                   ('c','a',0,'reasoning','thinking',101,102),
                   ('c','a',7,'text','answer',201,301),
                   ('c','a',8,'custom','opaque',202,302),
                   ('c','next',0,'image','{"uri":"kelivo-file:///upload/a%20b.png","assetId":"asset","generationItemId":"item"}',202,302);
            INSERT INTO provider_artifact_rows VALUES ('c','a','gemini_thought_signature','signature',43,50),
                ('c','a','other','opaque',51,52);
        "#).unwrap();
        db
    }

    fn read_doc(db: &Database) -> Document {
        let mut doc = Document::new("kelivo");
        read(&mut doc, db).unwrap();
        doc.validate().unwrap();
        doc
    }

    #[test]
    fn late_revision_uses_actual_selection_and_preserves_unversioned_turns() {
        let mut doc = read_doc(&transcript());
        let conversation = &doc.find("conversation", "c").unwrap().data;
        assert_eq!(conversation["truncate_slot"], 1);
        assert_eq!(conversation["active_node_id"], scoped_id("c", "next"));
        assert_eq!(conversation["mcp_ids"], json!(["first","second"]));
        let group = &doc.find("revision_group", &scoped_id("c", "g")).unwrap().data;
        assert_eq!(group["version_numbers"], json!([2,5]));
        assert_eq!(group["selected_message_id"], scoped_id("c", "a"));
        let next = &doc.find("message", &scoped_id("c", "next")).unwrap().data;
        assert_eq!(next["parent_id"], scoped_id("c", "a"));
        assert_eq!(next["parts"][0]["asset_id"], "upload/a b.png");
        assert_eq!(next["parts"][0]["generation_item_id"], "item");
        let answer = &doc.find("message", &scoped_id("c", "a")).unwrap().data;
        assert_eq!(answer["usage"]["total"], 9);
        assert_eq!(answer["last_usage"]["total"], 7);
        assert_eq!(answer["parts"][0]["finished_us"], 1008);
        assert_eq!(answer["parts"][1]["output"][0]["text"], "found");
        assert_eq!(answer["artifacts"][1]["updated_us"], 52);
        project(&mut doc, "kelivo", false).unwrap();
        linearize(&mut doc).unwrap();
        let db = schema::create("kelivo", 9).unwrap();
        write(&doc, &db, "kelivo").unwrap();
        db.verify().unwrap();
        let rows = db.query("SELECT id,group_id,message_order FROM message_rows ORDER BY message_order", &[]).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[2], json!({"id":"next","group_id":null,"message_order":7}));
        let rows = db.query("SELECT * FROM message_rows WHERE id='a'", &[]).unwrap();
        assert_eq!(rows[0]["timestamp"], 1001);
        assert_eq!(rows[0]["updated_at"], 1111);
        assert_eq!(rows[0]["reasoning_start_at"], 1002);
        assert!(rows[0]["completion_tokens"].is_null());
        let reread = read_doc(&db);
        assert_eq!(reread.of("conversation").count(), 1);
        assert_eq!(reread.of("revision_group").next().unwrap().data["selected_message_id"], scoped_id("c", "a"));
        let parts = &reread.find("message", &scoped_id("c", "a")).unwrap().data["parts"];
        assert_eq!(parts[3]["raw_payload"], "opaque");
        assert_eq!(parts[1]["native"]["extra"]["future"], true);
    }

    #[test]
    fn room_tool_defaults_are_not_permissions_or_malformed_arguments() {
        let mut data = json!({"role":"assistant", "created_ms":0, "parts":[
            {"kind":"tool", "input_json":" \n", "approval":{"type":"auto"},
             "output":[{"kind":"text", "text":"done"}]},
            {"kind":"tool", "input_json":"broken", "approval":{"type":"denied"}},
            {"kind":"tool", "input_json":"{}", "approval":{"type":"auto"}, "output":[]},
            {"kind":"tool", "approval":{"future":true}, "output":[{"kind":"text", "text":"done"}]}
        ]});
        let mut report = Vec::new();
        project_message(&mut data, "rikkahub", false, &mut report).unwrap();
        let parts = &data["parts"];
        assert_eq!(encode_tool(&parts[0]), json!({"arguments":{}, "content":"done"}));
        assert_eq!(encode_tool(&parts[1])["arguments"], json!({"raw":"broken"}));
        assert_eq!(report.iter().filter(|d| d.category == "tool arguments").count(), 1);
        assert_eq!(report.iter().filter(|d| d.category == "tool approval").count(), 3);
    }

    #[test]
    fn request_usages_survive_projection_without_replacing_turn_or_finish_totals() {
        let requests = json!([{"totalTokens":0}, {"totalTokens":7,"cacheWriteTokens":2}]);
        let mut data = json!({
            "role":"assistant", "created_ms":0, "parts":[], "usage":{"total":12},
            "last_usage":{"total":7}, "extras":{"tokens.requests":3,"tokens.byRequest":requests}
        });
        let mut report = Vec::new();
        project_message(&mut data, "rikkahub", false, &mut report).unwrap();
        let extras = encode_extras(&data, &HashMap::new());
        assert_eq!(extras["tokens.byRequest"], requests);
        assert_eq!(extras["tokens.requests"], 3);
        assert_eq!(extras["tokens.finish"]["totalTokens"], 7);
        assert_eq!(data["usage"]["total"], 12);
        assert!(report.is_empty());
    }

    #[test]
    fn edits_replace_fields_without_replaying_sql_copies() {
        let mut doc = read_doc(&transcript());
        let mut answer = doc.get("message", &scoped_id("c", "a")).unwrap();
        remove(&mut answer.data, "translation");
        remove(&mut answer.data, "last_usage");
        answer.data["artifacts"] = json!([]);
        answer.data["parts"][1]["output"][0]["text"] = "replacement".into();
        answer.data["parts"][2]["text"] = "edited".into();
        let mut conversation = doc.get("conversation", "c").unwrap();
        conversation.data["mcp_ids"] = json!([]);
        conversation.data["truncate_slot"] = Value::Null;
        doc.apply(vec![Edit::Put(answer), Edit::Put(conversation)]).unwrap();
        project(&mut doc, "cuplivo", false).unwrap();
        linearize(&mut doc).unwrap();
        let db = schema::create("cuplivo", 8).unwrap();
        write(&doc, &db, "cuplivo").unwrap();
        let reread = read_doc(&db);
        let answer = &reread.find("message", &scoped_id("c", "a")).unwrap().data;
        assert!(answer["last_usage"].is_null());
        assert!(answer["translation"].is_null());
        assert_eq!(answer["artifacts"], json!([]));
        assert_eq!(answer["parts"][2]["text"], "edited");
        assert_eq!(answer["parts"][1]["output"][0]["text"], "replacement");
        let conv = &reread.find("conversation", "c").unwrap().data;
        assert!(conv["truncate_slot"].is_null());
        assert_eq!(conv["mcp_ids"], json!([]));
        assert_eq!(conv["extras"]["future"]["flag"], true);
    }

    #[test]
    fn context_is_not_written_twice_or_restored_after_removal() {
        let db = transcript();
        db.batch(r#"
            INSERT INTO extension_entity_rows VALUES
            ('conversationContext','c',0,'c','[{"kind":"clear","anchor":"q","revoked":false},{"kind":"start","anchor":"next","revoked":false},{"kind":"clear","anchor":"next","revoked":true}]',55);
        "#).unwrap();
        assert_eq!(read(&mut Document::new("kelivo"), &db).unwrap_err().code, "input.conflict");
        db.batch("UPDATE conversation_rows SET truncate_index=-1").unwrap();
        let mut doc = read_doc(&db);
        assert_eq!(doc.find("conversation", "c").unwrap().data["truncate_slot"], 2);
        project(&mut doc, "kelivo", false).unwrap();
        linearize(&mut doc).unwrap();
        let latest = schema::create("kelivo", 9).unwrap();
        write(&doc, &latest, "kelivo").unwrap();
        assert_eq!(latest.query("SELECT truncate_index FROM conversation_rows", &[]).unwrap()[0]["truncate_index"], -1);
        let mut copy = read_doc(&latest);
        assert_eq!(copy.of("conversation_context").count(), 1);
        copy.apply(vec![Edit::Remove { kind:"conversation_context".into(), id:"c".into() }]).unwrap();
        project(&mut copy, "kelivo", false).unwrap();
        assert!(copy.find("conversation", "c").unwrap().data["truncate_slot"].is_null());
        project(&mut doc, "kelivo", true).unwrap();
        assert_eq!(doc.of("conversation_context").count(), 0);
        assert_eq!(doc.find("conversation", "c").unwrap().data["truncate_slot"], 2);
    }

    #[test]
    fn downgrade_reports_annotation_and_tool_losses_without_echoing_content() {
        let mut doc = Document::new("rikkahub");
        doc.push(Entity::new("conversation", "c", json!({"assistant_id":"missing",
            "extras":{"prompt.system":"private","skills.ids":[]}, "mcp_ids":["unknown"]}))).unwrap();
        doc.push(Entity::new("message", "m", json!({"role":"system", "conversation_id":"c", "created_ms":0,
            "parts":[{"kind":"tool","input_json":"{}","output":[{"kind":"text","text":"one"},
                {"kind":"tool","output":[{"kind":"text","text":"two"}]}]},
                {"kind":"server_tool","text":"private"}, {"kind":"audio","uri":"https://example.test/audio"}],
            "annotations":[{"value":"private"}]}))).unwrap();
        project(&mut doc, "kelivo", false).unwrap();
        let conv = &doc.find("conversation", "c").unwrap().data;
        assert!(conv["extras"].get("prompt.system").is_none());
        assert_eq!(conv["extras"]["skills.ids"], json!([]));
        assert_eq!(conv["mcp_ids"], json!([]));
        let parts = &doc.find("message", "m").unwrap().data["parts"];
        assert_eq!(encode_tool(&parts[0])["content"], "one\ntwo");
        assert_eq!(parts[1], json!({"kind":"text","text":"private"}));
        assert_eq!(parts[2]["kind"], "file");
        for category in ["tool output attachment", "annotation", "server tool", "message role", "conversation prompt"] {
            assert!(doc.diagnostics.iter().any(|d| d.category == category));
        }
        assert!(doc.diagnostics.iter().all(|d| !d.detail.contains("private")));
    }
}
