//! Cherry's virtual roots are structural rows, not messages. Keep them with
//! the owner; all other nodes have scoped portable IDs, including inactive
//! branches. Agent bodies, unlike topic bodies, are stored one row per part.
use crate::stable_id as uuid;
use lcb_core::{scoped_id, Database, Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

pub(crate) const TABLES: &[&str] = &[
    "topic", "message", "chat_message_file_ref", "agent_session",
    "agent_session_context", "agent_session_context_checkpoint", "agent_session_message",
    "agent_session_message_part", "agent_session_tool_output", "agent_session_message_file_ref",
];

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Cherry Studio chat row or payload")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Inconsistent Cherry Studio conversation links")
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn req<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    string(value, key).ok_or_else(invalid)
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn take(value: &mut Value, field: &str) -> Value {
    value.as_object_mut().and_then(|m| m.remove(field)).unwrap_or_default()
}

fn put(value: &mut Value, field: &str, item: Value) {
    if !item.is_null() {
        value[field] = item;
    } else {
        take(value, field);
    }
}

fn obj(value: &Value) -> Value {
    if value.is_object() { value.clone() } else { json!({}) }
}

fn decode(value: Value) -> Result<Value, Error> {
    match value {
        Value::String(s) => Ok(serde_json::from_str(&s)?),
        Value::Null => Ok(Value::Null),
        _ => Err(invalid()),
    }
}

fn encoded(value: &Value) -> Value {
    if value.is_null() { Value::Null } else { value.to_string().into() }
}

fn is_session(e: &Entity) -> bool {
    e.data["conversation_kind"] == "agent_session"
}

// TopicIdSchema accepts UUIDv4 only. Use deterministic bits for repeat imports.
fn topic_uuid(id: &str) -> String {
    let name = format!("urn:libchatbackups:cherry-studio/topic/{id}");
    let mut bytes = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).into_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    Uuid::from_bytes(bytes).to_string()
}

pub(crate) fn conversation_id(e: &Entity) -> &str {
    let native = &e.data["native"];
    if native["source_id"] == e.id {
        string(native, "export_id").unwrap_or(&e.id)
    } else {
        &e.id
    }
}

fn allocate(used: &mut HashSet<String>, preferred: &str, kind: &str, key: &str) -> String {
    if !preferred.is_empty() && used.insert(preferred.to_owned()) {
        return preferred.to_owned();
    }
    let mut candidate = uuid(kind, key);
    let mut n = 0usize;
    while !used.insert(candidate.clone()) {
        n += 1;
        candidate = uuid(kind, &format!("{}:{key}/{n}", key.len()));
    }
    candidate
}

// SQL has two distinct global message key spaces. Reserve native keys before
// converting local (sometimes numeric) foreign IDs into globally unique ones.
pub(crate) fn message_ids(doc: &Document) -> HashMap<&str, String> {
    let sessions: HashSet<_> = doc.of("conversation").filter(|e| is_session(e)).map(|e| e.id.as_str()).collect();
    let mut used = [HashSet::new(), HashSet::new()];
    let mut ids = HashMap::new();
    for native in [true, false] {
        for e in doc.of("message").filter(|e| e.data["native"]["row"].is_object() == native) {
            let agent = sessions.contains(e.data["conversation_id"].as_str().unwrap_or_default());
            let raw = string(&e.data, "original_id").unwrap_or(&e.id);
            let preferred = if native || (raw.len() == 36 && Uuid::parse_str(raw).is_ok()) { raw } else { "" };
            let id = allocate(&mut used[usize::from(agent)], preferred, "message", &e.id);
            ids.insert(e.id.as_str(), id);
        }
    }
    ids
}

fn read_stats(data: &mut Value, mut stats: Value) {
    let mut usage = json!({});
    for (key, field) in [("inputTokens", "prompt"), ("outputTokens", "completion"), ("totalTokens", "total")] {
        put(&mut usage, field, take(&mut stats, key));
    }
    if let Some(details) = stats.get_mut("inputTokenDetails") {
        put(&mut usage, "cached", take(details, "cacheReadTokens"));
    }
    if usage != json!({}) { data["usage"] = usage; }
    put(data, "step_count", take(&mut stats, "requestCount"));
    put(data, "generation_time_ms", take(&mut stats, "timeCompletionMs"));
    if let Some(timing) = stats.get_mut("runtimeTiming") {
        put(data, "finished_ms", take(timing, "completedAt"));
    }
    put(&mut data["native"], "stats", stats);
}

fn write_stats(data: &Value) -> Value {
    let mut stats = obj(&data["native"]["stats"]);
    let usage = &data["usage"];
    for (key, field) in [("inputTokens", "prompt"), ("outputTokens", "completion"), ("totalTokens", "total")] {
        put(&mut stats, key, usage[field].clone());
    }
    if !usage["cached"].is_null() {
        if !stats["inputTokenDetails"].is_object() { stats["inputTokenDetails"] = json!({}); }
        stats["inputTokenDetails"]["cacheReadTokens"] = usage["cached"].clone();
    }
    put(&mut stats, "requestCount", data["step_count"].clone());
    put(&mut stats, "timeCompletionMs", data["generation_time_ms"].clone());
    if let Some(end) = data["finished_ms"].as_i64() {
        if !stats["runtimeTiming"].is_object() {
            stats["runtimeTiming"] = json!({"startedAt":data["created_ms"].as_i64().unwrap_or(end),"spans":[]});
        }
        stats["runtimeTiming"]["completedAt"] = end.into();
    }
    if stats == json!({}) && data["native"]["stats"].is_null() { Value::Null } else { encoded(&stats) }
}

// An output may be plain text, a structured result, an MCP content array,
// or a persisted output envelope. Do not stringify and then parse user text
// as JSON: the shape is part of the tool call's native representation.
fn read_output(part: &mut Value, mut result: Value, doc: &Document) -> Result<(), Error> {
    let mut output = Vec::new();
    let shape = if let Some(reference) = result.get("$persistedToolOutput") {
        let blobs = reference["blobRefs"].as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(reference));
        for blob in blobs {
            if let Some(id) = string(blob, "fileEntryId") {
                let mut item = json!({"kind":"file", "mime":"text/plain", "name":blob["vfsFilename"]});
                attach(&mut item, id, doc);
                output.push(item);
            }
        }
        part["native"]["envelope"] = result;
        "persisted"
    } else if result.is_string() {
        output.push(json!({"kind":"text","text":result}));
        "string"
    } else if result["content"].is_array() || result.is_array() {
        let (shape, items) = if result.is_array() {
            ("array", result)
        } else {
            let items = take(&mut result, "content");
            part["native"]["envelope"] = result;
            ("content", items)
        };
        if let Value::Array(items) = items {
            for item in items {
                if matches!(string(&item, "type"), Some("text" | "file" | "reasoning" | "image" | "dynamic-tool" | "data-video" | "data-code" | "data-error" | "data-translation" | "data-compact"))
                    || string(&item, "type").is_some_and(|t| t.starts_with("tool-")) {
                    output.push(read_part(item, doc)?);
                } else {
                    output.push(json!({"kind":"text", "text":item.to_string(), "native":{"json":true}}));
                }
            }
        }
        shape
    } else {
        output.push(json!({"kind":"text","text":result.to_string(),"native":{"json":true}}));
        "json"
    };
    part["native"]["shape"] = shape.into();
    part["output"] = output.into();
    Ok(())
}

fn attach(part: &mut Value, id: &str, doc: &Document) {
    part["asset_id"] = id.into();
    if let Some(asset) = doc.find("asset", id) {
        if let Some(entry) = string(&asset.data, "external_path").or_else(|| string(&asset.data, "entry")) {
            part["uri"] = entry.into();
        }
    }
    if !doc.assets.contains_key(id) { part["unavailable"] = true.into(); }
}

fn read_part(mut raw: Value, doc: &Document) -> Result<Value, Error> {
    let ty = req(&raw, "type")?.to_owned();
    let mut part = json!({});
    match ty.as_str() {
        "text" | "reasoning" => {
            part["kind"] = ty.as_str().into();
            put(&mut part, "text", take(&mut raw, "text"));
            if ty == "reasoning" {
                if let Some(meta) = raw.pointer_mut("/providerMetadata/cherry") {
                    let start = take(meta, "startedAt");
                    if let Some(ms) = start.as_i64() {
                        if let Some(end) = meta["thinkingMs"].as_i64().and_then(|t| ms.checked_add(t)) {
                            part["finished_ms"] = end.into();
                            take(meta, "thinkingMs");
                        }
                    }
                    put(&mut part, "created_ms", start);
                }
            }
        }
        "file" | "image" => {
            let mime = take(&mut raw, "mediaType");
            let kind = match mime.as_str().and_then(|s| s.split_once('/')).map(|v| v.0) {
                Some("image") => "image", Some("audio") => "audio", Some("video") => "video",
                _ if ty == "image" => "image", _ => "file",
            };
            part["kind"] = kind.into();
            put(&mut part, "mime", mime);
            put(&mut part, "name", take(&mut raw, "filename"));
            put(&mut part, "uri", take(&mut raw, "url"));
            if let Some(meta) = raw.pointer_mut("/providerMetadata/cherry") {
                if let Some(id) = take(meta, "fileEntryId").as_str() {
                    let original = take(&mut part, "uri");
                    attach(&mut part, id, doc);
                    if part["uri"].is_null() { put(&mut part, "uri", original); }
                    else if original != part["uri"] {
                        part["native"]["source_uri"] = part["uri"].clone();
                        put(&mut part["native"], "url", original);
                    }
                    part["native"]["asset"] = id.into();
                }
                if let Some(id) = take(meta, "workingFileEntryId").as_str() {
                    part["working_file"] = json!({"asset_id":id});
                }
            }
        }
        "data-video" => {
            part["kind"] = "video".into();
            put(&mut part, "uri", take(&mut raw["data"], "url"));
        }
        "data-translation" | "data-code" | "data-compact" | "data-error" => {
            part["kind"] = ty[5..].into();
            let field = if ty == "data-error" { "message" } else { "content" };
            put(&mut part, "text", take(&mut raw["data"], field));
        }
        t if t.starts_with("tool-") || t == "dynamic-tool" => {
            part["kind"] = "tool".into();
            put(&mut part, "call_id", take(&mut raw, "toolCallId"));
            let name = if let Some(name) = t.strip_prefix("tool-") { name.into() } else { take(&mut raw, "toolName") };
            put(&mut part, "name", name);
            if let Some(input) = raw.as_object_mut().and_then(|o| o.remove("input")) {
                part["input_json"] = input.to_string().into();
            }
            put(&mut part, "status", take(&mut raw, "state"));
            put(&mut part, "approval", take(&mut raw, "approval"));
            if let Some(result) = raw.as_object_mut().and_then(|o| o.remove("output")) {
                if result["$deferredToolResult"].is_object() {
                    part["native"]["deferred"] = result;
                } else {
                    read_output(&mut part, result, doc)?;
                }
            } else if let Some(text) = raw.get("errorText").and_then(Value::as_str) {
                part["output"] = json!([{"kind":"text","text":text}]);
                part["native"]["shape"] = "error".into();
            }
        }
        _ => {
            part["kind"] = "raw".into();
            part["raw_kind"] = ty.into();
            part["raw_payload"] = raw.to_string().into();
            return Ok(part);
        }
    }
    // Leave plain text free of native-only fields for common-prefix matching.
    if !matches!(ty.as_str(), "text" | "reasoning") || raw.as_object().is_some_and(|o| o.len() > 1) {
        part["native"]["payload"] = raw;
    }
    Ok(part)
}

type Rows = HashMap<String, Vec<Value>>;

fn grouped(db: &Database, sql: &str, field: &str) -> Result<Rows, Error> {
    let mut rows = Rows::new();
    db.each(sql, &[], |row| {
        let key = string(&row, field).ok_or_else(|| lcb_storage::StorageError::new(
            "input.invalid", "Missing Cherry Studio chat reference",
        ))?;
        rows.entry(key.to_owned()).or_default().push(row);
        Ok(())
    })?;
    Ok(rows)
}

// All of these are outgoing edges, not copies of message bodies. An asset
// present only in a relation (e.g. a legacy attachment) is kept explicitly.
fn file_links(parts: &[Value], avatar: Option<&str>, agent: bool) -> BTreeMap<(String, String), Value> {
    let mut refs = BTreeMap::new();
    if let Some(id) = avatar { refs.insert((id.to_owned(), "author_avatar".into()), Value::Null); }
    // Files nested in a tool result belong to that result whether Cherry kept
    // them in a `$persistedToolOutput` envelope or a foreign source left the
    // inline parts. Only message-level blocks are plain attachments.
    let mut stack = vec![(parts, false)];
    while let Some((items, output)) = stack.pop() {
        for p in items {
            if let Some(id) = string(p, "asset_id") {
                let role = if output && !agent { "tool_output" } else { "attachment" };
                refs.insert((id.to_owned(), role.into()), Value::Null);
            }
            if let Some(id) = string(&p["working_file"], "asset_id") {
                refs.insert((id.to_owned(), "attachment".into()), Value::Null);
            }
            if let Some(nested) = p["output"].as_array() {
                stack.push((nested, true));
            }
        }
    }
    refs
}

#[derive(Default)]
struct Children {
    parts: Rows,
    outputs: Rows,
    files: Rows,
    checkpoints: Rows,
}

impl Children {
    fn load(db: &Database, agent: bool) -> Result<Self, Error> {
        if !agent {
            return Ok(Self {
                files: grouped(db, "SELECT * FROM chat_message_file_ref ORDER BY rowid", "source_id")?,
                ..Self::default()
            });
        }
        Ok(Self {
            parts: grouped(db, "SELECT * FROM agent_session_message_part ORDER BY message_id,seq", "message_id")?,
            outputs: grouped(db, "SELECT * FROM agent_session_tool_output ORDER BY rowid", "message_id")?,
            files: grouped(db, "SELECT * FROM agent_session_message_file_ref ORDER BY rowid", "source_id")?,
            checkpoints: grouped(db, "SELECT * FROM agent_session_context_checkpoint ORDER BY rowid", "message_id")?,
        })
    }

    fn body(&mut self, doc: &Document, data: &mut Value, session: &str) -> Result<Vec<Value>, Error> {
        let mid = req(data, "original_id")?;
        let mut stored = BTreeMap::new();
        for row in self.outputs.remove(mid).unwrap_or_default() {
            if row["session_id"] != session { return Err(conflict()); }
            let key = (req(&row, "tool_call_id")?.to_owned(), row["part_id"].as_str().ok_or_else(invalid)?.to_owned());
            if stored.insert(key, row).is_some() { return Err(conflict()); }
        }
        let rows = self.parts.remove(mid).unwrap_or_default();
        let mut parts = Vec::with_capacity(rows.len());
        for mut row in rows {
            if row["session_id"] != session { return Err(conflict()); }
            let payload = decode(take(&mut row, "payload"))?;
            if payload["type"] != row["type"] { return Err(conflict()); }
            let mut part = read_part(payload, doc)?;
            if let Some(call) = string(&part, "call_id") {
                let marker = part.pointer("/native/deferred/$deferredToolResult")
                    .or_else(|| part.pointer("/native/payload/resultProviderMetadata/cherry/deferredToolOutput/$deferredToolResult"));
                let ref_id = marker.and_then(|v| string(v, "partId")).unwrap_or(req(&row, "id")?);
                let mut key = (call.to_owned(), ref_id.to_owned());
                let stored_row = stored.remove(&key).or_else(|| { key.1.clear(); stored.remove(&key) });
                if let Some(mut output) = stored_row {
                    let mut value = decode(take(&mut output, "output"))?;
                    if part["native"]["deferred"]["archivedProviderMetadata"] == true {
                        let body = take(&mut value, "output");
                        part["native"]["archive_envelope"] = value;
                        value = body;
                    }
                    read_output(&mut part, value, doc)?;
                    part["native"]["archive"] = output;
                }
            }
            part["native"]["row"] = row;
            parts.push(part);
        }
        if !stored.is_empty() {
            data["native"]["unlinked_outputs"] = Value::Array(stored.into_values().collect());
        }
        Ok(parts)
    }

    fn message(&mut self, doc: &Document, mut row: Value, agent: bool) -> Result<Value, Error> {
        let mut payload = decode(take(&mut row, "data"))?;
        if !payload.is_object() { return Err(invalid()); }
        let mut data = json!({"native":{},"original_id":row["id"]});
        for (column, field) in [("created_at","created_ms"), ("updated_at","updated_ms"), ("deleted_at","deleted_ms"),
            ("role","role"), ("status","status"), ("model_id","model_id"), ("compaction_summary","compaction_summary"),
            ("siblings_group_id","siblings_group_id")] {
            put(&mut data, field, take(&mut row, column));
        }
        take(&mut row, "fts_rowid");
        take(&mut row, "searchable_text");
        let mut snapshot = decode(take(&mut row, "message_snapshot"))?;
        if !snapshot.is_null() && !snapshot.is_object() { return Err(invalid()); }
        put(&mut data, "model_snapshot", take(&mut snapshot, "model"));
        put(&mut data, "avatar_asset_id", take(&mut snapshot, "avatarFileId"));
        put(&mut data["native"], "author", snapshot);
        let stats = decode(take(&mut row, "stats"))?;
        if !stats.is_null() && !stats.is_object() { return Err(invalid()); }
        read_stats(&mut data, stats);
        let inline = take(&mut payload, "parts");
        let mut parts = if agent { self.body(doc, &mut data, req(&row, "session_id")?)? } else { Vec::new() };
        if !inline.is_null() {
            let Value::Array(items) = inline else { return Err(invalid()); };
            if parts.is_empty() {
                for item in items { parts.push(read_part(item, doc)?); }
            } else if !items.is_empty() {
                return Err(conflict());
            }
        } else if !agent {
            data["native"]["no_parts_field"] = true.into();
        }
        let mid = req(&row, "id")?;
        if let Some(checkpoints) = self.checkpoints.remove(mid) {
            data["native"]["checkpoints"] = checkpoints.into();
            data["is_context_checkpoint"] = true.into();
        }
        if let Some(files) = self.files.remove(mid) {
            let bound = file_links(&parts, string(&data, "avatar_asset_id"), agent);
            let mut extra = Vec::new();
            for link in &files {
                let key = (req(link, "file_entry_id")?.to_owned(), req(link, "role")?.to_owned());
                if !bound.contains_key(&key) { extra.push(json!({"asset_id":key.0,"role":key.1})); }
            }
            if !extra.is_empty() { data["file_refs"] = extra.into(); }
            data["native"]["file_refs"] = files.into();
        }
        data["parts"] = parts.into();
        data["native"]["data"] = payload;
        data["native"]["row"] = row;
        Ok(data)
    }
}

fn read_owner(mut row: Value, id: &str, agent: bool) -> Value {
    let mut data = json!({"native":{},"conversation_kind":if agent {"agent_session"} else {"normal"}});
    for (column, field) in [("name","title"), ("created_at","created_ms"), ("updated_at","updated_ms"),
        ("last_activity_at","last_activity_ms"), ("deleted_at","deleted_ms"), ("assistant_id","assistant_id"),
        ("agent_id","agent_id"), ("workspace_id","workspace_id"), ("task_id","task_id"), ("model","chat_model_id"),
        ("description","description"), ("order_key","order_key"), ("owner_session_id","owner_session_id")] {
        put(&mut data, field, take(&mut row, column));
    }
    if row["id"] != id {
        data["native"]["source_id"] = id.into();
        data["native"]["export_id"] = row["id"].clone();
    }
    data["native"]["row"] = row;
    data
}

// Delivery and handoff keys are *soft* references in Cherry. Only resolve
// keys actually present in the source: an unresolved turn is recovery
// evidence and is not equivalent to a NULL turn.
fn session_links(data: &mut Value, sessions: &HashMap<String, String>, messages: &HashMap<String, String>) -> Result<(), Error> {
    let mut row = take(&mut data["native"], "row");
    if let Some(id) = string(&row, "delivery_sender_session_id").and_then(|id| sessions.get(id)) {
        data["delivery_sender_session_id"] = id.as_str().into();
        take(&mut row, "delivery_sender_session_id");
    }
    for (column, key) in [("reply_id", "reply_id"), ("delivery_turn_ref", "turn"), ("delivery_in_reply_to", "in_reply_to")] {
        if let Some(id) = string(&row, column).and_then(|id| messages.get(id)) {
            if key == "reply_id" { data["reply_id"] = id.as_str().into(); }
            else { data["delivery_links"][key]["reply_id"] = id.as_str().into(); }
            take(&mut row, column);
        }
    }
    if !row["delivery"].is_null() {
        let mut envelope = decode(take(&mut row, "delivery"))?;
        if !envelope.is_object() { return Err(invalid()); }
        for party in ["sender", "receiver"] {
            let Some(target) = envelope.get_mut(party) else { continue };
            if let Some(id) = string(target, "sessionId").and_then(|id| sessions.get(id)) {
                data["delivery_links"][party]["conversation_id"] = id.as_str().into();
                take(target, "sessionId");
            }
            if let Some(id) = string(target, "agentId") {
                data["delivery_links"][party]["agent_id"] = id.into();
                take(target, "agentId");
            }
        }
        if let Some(id) = string(&envelope, "sourceMessageId").and_then(|id| messages.get(id)) {
            data["delivery_links"]["source_message_id"] = id.as_str().into();
            take(&mut envelope, "sourceMessageId");
        }
        data["native"]["delivery"] = envelope;
    }
    data["native"]["row"] = row;
    Ok(())
}

fn read_family(doc: &mut Document, db: &Database, agent: bool) -> Result<(), Error> {
    let (owners_sql, messages_sql, column) = if agent {
        ("SELECT * FROM agent_session ORDER BY order_key,rowid", "SELECT * FROM agent_session_message ORDER BY session_id,created_at,rowid", "session_id")
    } else {
        ("SELECT * FROM topic ORDER BY order_key,rowid", "SELECT * FROM message ORDER BY topic_id,created_at,rowid", "topic_id")
    };
    let mut children = Children::load(db, agent)?;
    let mut contexts = if agent {
        grouped(db, "SELECT * FROM agent_session_context ORDER BY rowid", "session_id")?
    } else { Rows::new() };
    let owners = db.query(owners_sql, &[])?;
    let mut names = HashMap::new();
    let mut used: HashSet<String> = doc.of("conversation").map(|e| e.id.clone()).collect();
    for owner in &owners {
        let id = req(owner, "id")?;
        names.insert(id.to_owned(), allocate(&mut used, id, "session", id));
    }
    let mut messages = grouped(db, messages_sql, column)?;
    let mut session_messages = HashMap::new();
    if agent {
        for (session, rows) in &messages {
            let cid = names.get(session).ok_or_else(conflict)?;
            for row in rows {
                let mid = req(row, "id")?;
                session_messages.insert(mid.to_owned(), scoped_id(cid, mid));
            }
        }
    }
    for owner in owners {
        let original = req(&owner, "id")?.to_owned();
        let cid = &names[&original];
        let mut data = read_owner(owner, cid, agent);
        if let Some(parent) = string(&data, "owner_session_id") {
            data["owner_session_id"] = names.get(parent).ok_or_else(conflict)?.as_str().into();
        }
        if let Some(mut rows) = contexts.remove(&original) {
            for row in &mut rows {
                let key = req(row, "id")?.to_owned();
                let mut links = json!({});
                if let Some(id) = string(row, "handoff_cutoff_message_id").and_then(|id| session_messages.get(id)) {
                    links["reply_id"] = id.as_str().into();
                    take(row, "handoff_cutoff_message_id");
                }
                put(&mut links, "agent_durable_store_id", take(row, "durable_store_id"));
                put(&mut links, "agent_provider_id", take(row, "local_provider_id"));
                data["context_links"][&key] = links;
            }
            data["native"]["contexts"] = rows.into();
        }
        let rows = messages.remove(&original).unwrap_or_default();
        let mut roots = Vec::new();
        let mut body = Vec::new();
        let mut root_ids = HashSet::new();
        let mut live_root = false;
        for row in rows {
            if row["role"] == "root" {
                if !row["parent_id"].is_null() || (row["deleted_at"].is_null() && live_root) { return Err(conflict()); }
                live_root |= row["deleted_at"].is_null();
                root_ids.insert(req(&row, "id")?.to_owned());
                roots.push(children.message(doc, row, agent)?);
            } else { body.push(row); }
        }
        if !body.is_empty() && root_ids.is_empty() { return Err(conflict()); }
        if !roots.is_empty() { data["native"]["roots"] = roots.into(); }
        if let Some(active) = take(&mut data["native"]["row"], "active_node_id").as_str() {
            if root_ids.contains(active) {
                data["native"]["active_root"] = active.into();
            } else { data["active_node_id"] = scoped_id(cid, active).into(); }
        }
        let active = data["active_node_id"].as_str().map(str::to_owned);
        doc.push(Entity::new("conversation", cid, data))?;
        let mut parents: HashMap<String, Option<String>> = HashMap::new();
        // One sibling group per parent and native `siblings_group_id`. Roots
        // are structural and never members, but their raw IDs still scope the
        // messages beneath them.
        let mut siblings: BTreeMap<(String, i64), Vec<String>> = BTreeMap::new();
        for (position, row) in body.into_iter().enumerate() {
            let parent = req(&row, "parent_id")?.to_owned();
            let link = (!root_ids.contains(&parent)).then(|| scoped_id(cid, &parent));
            let mut data = children.message(doc, row, agent)?;
            data["conversation_id"] = cid.as_str().into();
            data["parent_id"] = link.into();
            data["position"] = position.into();
            if agent { session_links(&mut data, &names, &session_messages)?; }
            let mid = scoped_id(cid, req(&data, "original_id")?);
            parents.insert(mid.clone(), data["parent_id"].as_str().map(str::to_owned));
            if !agent {
                if let Some(group) = data["siblings_group_id"].as_i64().filter(|id| *id != 0) {
                    siblings.entry((parent, group)).or_default().push(mid.clone());
                }
            }
            doc.push(Entity::new("message", mid, data))?;
        }
        if !agent && !siblings.is_empty() {
            let mut selected = HashSet::new();
            let mut cursor = active.as_deref();
            while let Some(id) = cursor {
                if !selected.insert(id.to_owned()) { break; }
                cursor = parents.get(id).and_then(|parent| parent.as_deref());
            }
            for ((parent, group), members) in siblings {
                let chosen = members.iter().find(|id| selected.contains(id.as_str())).cloned();
                let explicit = chosen.is_some();
                let versions = (1..=members.len() as i64).map(Value::from).collect::<Vec<_>>();
                let id = scoped_id(cid, &format!("siblings/{parent}/{group}"));
                doc.push(Entity::new("revision_group", id, json!({
                    "conversation_id": cid,
                    "message_ids": members,
                    "version_numbers": versions,
                    "selected_message_id": chosen,
                    "selection_explicit": explicit,
                    "native": {"siblings_group_id": group, "parent_id": parent, "topic_id": original},
                })))?;
            }
        }
    }
    if !messages.is_empty() || !contexts.is_empty() || !children.parts.is_empty() || !children.outputs.is_empty()
        || !children.files.is_empty() || !children.checkpoints.is_empty() { return Err(conflict()); }
    Ok(())
}

pub(crate) fn read(doc: &mut Document, db: &Database) -> Result<(), Error> {
    doc.scope.insert("chats".into());
    read_family(doc, db, false)?;
    read_family(doc, db, true)
}

fn rewrite_ids(value: &mut Value, owner: &str, topics: &HashMap<String, String>, messages: &HashMap<String, String>) {
    if let Some(values) = value.as_array_mut() {
        for item in values { rewrite_ids(item, owner, topics, messages); }
        return;
    }
    let Some(fields) = value.as_object_mut() else { return };
    for (key, field) in fields {
        if matches!(key.as_str(), "native" | "raw" | "metadata" | "model_snapshot" | "input_json" | "raw_payload") { continue; }
        let ids = match lcb_core::reference_kind(owner, key) {
            Some("conversation") => topics,
            Some("message") => messages,
            _ => {
                if field.is_object() || field.is_array() { rewrite_ids(field, owner, topics, messages); }
                continue;
            }
        };
        let rewrite = |id: &mut Value| {
            if let Some(mapped) = id.as_str().and_then(|id| ids.get(id)) { *id = mapped.as_str().into(); }
        };
        if let Some(items) = field.as_array_mut() { items.iter_mut().for_each(rewrite); } else { rewrite(field); }
    }
}

fn import_ids(doc: &mut Document) -> Result<(), Error> {
    let mut topics = HashMap::new();
    let mut used = HashSet::new();
    for e in doc.of("conversation") {
        let mut id = if e.id.len() == 36 && Uuid::parse_str(&e.id).is_ok_and(|id| id.get_version_num() == 4) {
            e.id.clone()
        } else { topic_uuid(&e.id) };
        let mut n = 0;
        while !used.insert(id.clone()) {
            n += 1;
            id = topic_uuid(&format!("{}:{}/{n}", e.id.len(), e.id));
        }
        topics.insert(e.id.clone(), id);
    }
    let mut messages = HashMap::new();
    let mut used = HashSet::new();
    for e in doc.entities.iter_mut().filter(|e| e.kind == "message") {
        let cid = topics.get(req(&e.data, "conversation_id")?).ok_or_else(conflict)?;
        let preferred = string(&e.data, "original_id").filter(|s| s.len() == 36 && Uuid::parse_str(s).is_ok()).unwrap_or("");
        let id = allocate(&mut used, preferred, "message", &e.id);
        messages.insert(e.id.clone(), scoped_id(cid, &id));
        e.data["original_id"] = id.into();
    }
    for e in &mut doc.entities {
        rewrite_ids(&mut e.data, &e.kind, &topics, &messages);
        let next = match e.kind.as_str() {
            "conversation" => topics.get(&e.id), "message" => messages.get(&e.id), _ => None,
        };
        if let Some(id) = next.filter(|id| **id != e.id) {
            e.id.clone_from(id);
            doc.dirty.insert((e.kind.clone(), id.clone()));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Losses(BTreeMap<&'static str, usize>);

impl Losses {
    fn add(&mut self, detail: &'static str) { *self.0.entry(detail).or_default() += 1; }

    fn times(&mut self, value: &mut Value) {
        for (ms, us, raw) in [("created_ms", "created_us", "created_raw"), ("updated_ms", "updated_us", "updated_raw"),
            ("finished_ms", "finished_us", "finished_raw")] {
            let micros = take(value, us);
            let raw = take(value, raw);
            let micros = micros.as_i64().or_else(|| micros.as_str()?.parse().ok());
            if value[ms].is_null() {
                if let Some(time) = micros.map(|n| n.div_euclid(1000)).or_else(|| lcb_core::parse_ms(&raw)) {
                    value[ms] = time.into();
                }
            }
            if micros.is_some_and(|n| n % 1000 != 0) || raw.as_str().is_some_and(|s| {
                s.split_once('.').is_some_and(|(_, fraction)| fraction.chars().take_while(char::is_ascii_digit).skip(3).any(|c| c != '0'))
                    || s.ends_with('Z') || s.get(10..).is_some_and(|time| time.contains(['+', '-']))
            }) {
                self.add("Cherry timestamps store milliseconds without source precision or timezone notation.");
            }
        }
    }

    fn parts(&mut self, parts: &mut Value, foreign: bool, owner: &str) -> Result<(), Error> {
        for (index, p) in parts.as_array_mut().ok_or_else(invalid)?.iter_mut().enumerate() {
            if foreign {
                take(p, "native");
                take(p, "working_file");
                self.times(p);
                if p["metadata"].as_object().is_some_and(|o| !o.is_empty()) {
                    self.add("Part-specific provider metadata cannot be carried over to a different provider.");
                }
                if p["kind"] == "document" { p["kind"] = "file".into(); }
                if p["kind"] == "server_tool" {
                    p["kind"] = "tool".into();
                    if !p["output"].is_array() {
                        if let Some(output) = string(p, "output_json").or_else(|| string(p, "output")).or_else(|| string(p, "text")) {
                            p["output"] = json!([{"kind":"text","text":output}]);
                        }
                    }
                    self.add("Server tool execution details were reduced to a historical tool call.");
                }
            }
            match req(p, "kind")? {
                "text" | "translation" | "code" | "error" | "compact" => {}
                "file" | "image" | "audio" | "video" => {
                    if foreign {
                        if string(p, "mime").is_none() {
                            p["mime"] = default_mime(req(p, "kind")?).into();
                        }
                        if string(p, "asset_id").is_none() && string(p, "uri").is_none() {
                            self.add("An attachment with no file reference was reduced to its description.");
                            let text = string(p, "text").or_else(|| string(p, "name")).unwrap_or_default();
                            *p = json!({"kind":"text","text":text});
                        } else if !p["width"].is_null() || !p["height"].is_null() || !p["duration"].is_null() {
                            self.add("File parts do not store source dimensions or playback duration.");
                        }
                    }
                }
                "reasoning" => {
                    if foreign && string(p, "reasoning_type").is_some_and(|t| !matches!(t, "reasoning_text" | "reasoning")) {
                        self.add("Reasoning text was retained without its source-specific subtype.");
                    }
                    if p["finished_ms"].is_number() && !p["created_ms"].is_number() {
                        self.add("Reasoning end times without a start cannot be encoded.");
                    }
                }
                "tool" => {
                    if foreign {
                        if string(p, "call_id").is_none() { p["call_id"] = uuid("tool", &format!("{owner}/{index}")).into(); }
                        if string(p, "name").is_none() { p["name"] = "tool".into(); }
                        if let Some(input) = p["input_json"].as_str() {
                            if let Ok(value) = serde_json::from_str::<Value>(input) {
                                p["input_json"] = value.to_string().into();
                            } else {
                                p["input_json"] = Value::String(input.into()).to_string().into();
                                self.add("Invalid tool arguments were retained as literal text.");
                            }
                        }
                        if let Some(items) = p["output"].as_array_mut() {
                            for child in items {
                                if child["kind"] == "raw" && child["raw_kind"] == "tool_result" {
                                    let text = take(child, "raw_payload");
                                    *child = json!({"kind":"text","text":text});
                                    self.add("Structured source tool results were retained as readable JSON.");
                                }
                            }
                        }
                        let state = match string(p, "status") {
                            Some("error" | "failed" | "output-error") => "output-error",
                            Some("output-denied") => "output-denied",
                            _ if p["output"].is_array() => "output-available",
                            _ => "input-available",
                        };
                        p["status"] = state.into();
                        if p.get("approval").is_some_and(|v| !v.is_null()) {
                            take(p, "approval");
                            self.add("Tool approvals cannot be transferred to a different execution environment.");
                        }
                    }
                    if p["output"].is_array() { self.parts(&mut p["output"], foreign, &format!("{owner}/{index}"))?; }
                }
                "raw" if !foreign => {}
                _ => {
                    self.add("Unsupported message parts were reduced to their readable content.");
                    let text = ["text", "content", "output_json", "uri", "name"].into_iter().find_map(|key| string(p, key)).unwrap_or_default();
                    *p = json!({"kind":"text", "text":text});
                }
            }
            if foreign && p["kind"] != "reasoning" && (!p["created_ms"].is_null() || !p["finished_ms"].is_null()) {
                self.add("Per-part timestamps other than reasoning timing are not represented.");
            }
            if foreign {
                // Keep only the fields a native read will produce. Otherwise
                // source-only details prevent detection of common prefixes.
                let fields = p.as_object_mut().ok_or_else(invalid)?;
                let keep: &[&str] = match fields.get("kind").and_then(Value::as_str) {
                    Some("reasoning") => &["text", "created_ms", "finished_ms"],
                    Some("tool") => &["call_id", "name", "input_json", "status", "output"],
                    Some("image" | "file" | "audio" | "video") => &["mime", "asset_id", "name", "uri", "unavailable"],
                    Some("translation") => &["text", "target_language"],
                    _ => &["text"],
                };
                fields.retain(|k, v| !v.is_null() && (k == "kind" || keep.contains(&k.as_str())));
                if p["unavailable"] == false { take(p, "unavailable"); }
            }
        }
        Ok(())
    }
}

fn project_groups(doc: &mut Document, losses: &mut Losses) {
    // A siblings group is local to a single parent, not a license to flatten
    // separate continuations. The active leaf carries the selected path.
    // Native groups keep their integer identity; foreign ones receive a
    // deterministic number that cannot collide with a preserved native ID.
    let mut used: HashSet<i64> = doc.of("revision_group")
        .filter_map(|group| group.data["native"]["siblings_group_id"].as_i64())
        .filter(|id| *id != 0)
        .collect();
    let mut groups = HashMap::new();
    let mut next = 1i64;
    for group in doc.of("revision_group") {
        let ids = array(&group.data["message_ids"]);
        let versions = array(&group.data["version_numbers"]);
        let synthetic = versions.iter().enumerate()
            .all(|(n, version)| version.as_i64() == Some(n as i64 + 1));
        let native = group.data["native"]["siblings_group_id"].as_i64().filter(|id| *id != 0);
        if ids.len() < 2 && native.is_none() { continue; }
        let value = match native {
            Some(id) => id,
            None => {
                while used.contains(&next) { next += 1; }
                used.insert(next);
                next
            }
        };
        for id in ids.iter().filter_map(Value::as_str) { groups.insert(id.to_owned(), value); }
        if native.is_none() || !synthetic {
            losses.add("Revision siblings remain branches, but Cherry has no per-revision version numbers.");
        }
    }
    for e in doc.entities.iter_mut().filter(|e| e.kind == "message") {
        // The projected group list is authoritative; an old copy of the
        // native integer must not resurrect a removed group.
        if !e.data["siblings_group_id"].is_null() { e.data["siblings_group_id"] = 0.into(); }
        if let Some(n) = groups.get(&e.id) { e.data["siblings_group_id"] = (*n).into(); }
    }
    doc.entities.retain(|e| e.kind != "revision_group");
}

pub(crate) fn project(doc: &mut Document) -> Result<(), Error> {
    let foreign = doc.format != crate::ID;
    let mut losses = Losses::default();
    let mut defaulted = 0usize;
    if foreign { import_ids(doc)?; }
    project_groups(doc, &mut losses);
    let models: HashSet<_> = doc.of("model").flat_map(|m| {
        let pair = string(&m.data, "provider_id").zip(string(&m.data, "model_id")).map(|(p, m)| format!("{p}::{m}"));
        std::iter::once(m.id.clone()).chain(pair)
    }).collect();
    for e in &mut doc.entities {
        if !matches!(e.kind.as_str(), "conversation" | "message") { continue; }
        let data = &mut e.data;
        if foreign {
            take(data, "native");
            losses.times(data);
            if data["created_ms"].is_null() { defaulted += 1; }
            for key in ["created_ms", "updated_ms"] {
                if data[key].is_null() {
                    let default = if key == "updated_ms" { data["finished_ms"].as_i64().or_else(|| data["created_ms"].as_i64()) } else { None };
                    data[key] = default.unwrap_or_default().into();
                }
            }
        }
        if e.kind == "conversation" {
            if foreign {
                data["conversation_kind"] = "normal".into();
                take(data, "order_key");
                if ["summary", "truncate_slot", "workspace_id", "folder_id", "project_id", "group_chat_id", "chat_model_id"]
                    .iter().any(|k| !data[*k].is_null() && data[*k] != "") || !array(&data["suggestions"]).is_empty() {
                    losses.add("Topic-level context, organization or model overrides cannot be restored.");
                }
                if let Some(title) = data["title"].as_str().filter(|s| s.encode_utf16().count() > 255) {
                    let mut units = 0;
                    data["title"] = title.chars().take_while(|c| { units += c.len_utf16(); units <= 255 }).collect::<String>().into();
                    losses.add("A topic title exceeded the 255-character limit.");
                }
            }
            continue;
        }
        if foreign {
            let duration = take(data, "duration_ms");
            if !duration.is_null() && data["generation_time_ms"].is_null() { data["generation_time_ms"] = duration; }
            if data["finished_ms"].is_null() { take(data, "finished_ms"); }
            for key in ["file_refs", "working_file", "avatar_asset_id", "compaction_summary", "reply_id"] { take(data, key); }
            if !matches!(string(data, "role"), Some("user" | "assistant" | "system")) {
                data["role"] = if data["role"] == "tool" { "assistant" } else { "system" }.into();
                losses.add("An unsupported message role was mapped to a Cherry content role.");
            }
            data["status"] = match string(data, "status") {
                Some("error" | "failed" | "FAILED" | "ERROR") => "error",
                Some("paused" | "interrupted" | "cancelled" | "stopped") => "paused",
                Some("pending" | "streaming") => "pending",
                _ => "success",
            }.into();
            if let Some(id) = string(data, "model_id") {
                let provider = string(data, "provider_id").unwrap_or_default();
                let qualified = if provider.is_empty() || id.starts_with(&format!("{provider}::")) { id.to_owned() } else { format!("{provider}::{id}") };
                if data["model_snapshot"].is_null() {
                    data["model_snapshot"] = json!({"id":id,"name":id,"provider":provider});
                }
                if models.contains(&qualified) { data["model_id"] = qualified.into(); }
                else { take(data, "model_id"); }
            }
            if let Some(translation) = take(data, "translation").as_str().filter(|s| !s.is_empty()) {
                data["parts"].as_array_mut().ok_or_else(invalid)?.push(json!({"kind":"translation","text":translation}));
            }
            if !array(&data["annotations"]).is_empty() || !array(&data["artifacts"]).is_empty() || data["is_context_checkpoint"] == true
                || data["last_usage"].is_object() || data["is_preset"] == true {
                losses.add("Some message annotations, checkpoints or historical metrics cannot be represented.");
            }
        }
        let fields = data.as_object_mut().ok_or_else(invalid)?;
        let parts = fields.get_mut("parts").ok_or_else(invalid)?;
        losses.parts(parts, foreign, &e.id)?;
    }
    if defaulted > 0 {
        doc.diagnostics.push(Diagnostic::loss("value_defaulted", "timestamp", "Missing creation times were represented by the Unix epoch.").counted(defaulted));
    }
    for (detail, count) in losses.0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "chats", detail).counted(count));
    }
    Ok(())
}

// The serialised tool result can itself contain ordered file and text parts.
// Keep provider envelopes separate from editable values, so removing a result
// never restores an old copy from the native payload.
fn write_output(p: &Value, files: &HashSet<String>) -> Result<Value, Error> {
    let native = &p["native"];
    let items = array(&p["output"]);
    let shape = string(native, "shape");
    if shape == Some("persisted") && items.iter().all(|v| v["asset_id"].is_string()) {
        let mut envelope = obj(&native["envelope"]);
        let reference = &mut envelope["$persistedToolOutput"];
        if let Some(blobs) = reference.get_mut("blobRefs").and_then(Value::as_array_mut) {
            if blobs.len() == items.len() {
                for (blob, item) in blobs.iter_mut().zip(items) { blob["fileEntryId"] = item["asset_id"].clone(); }
                return Ok(envelope);
            }
        } else if items.len() == 1 && reference.is_object() {
            reference["fileEntryId"] = items[0]["asset_id"].clone();
            return Ok(envelope);
        }
    }
    if let [item] = items {
        if item["kind"] == "text" && matches!(shape, None | Some("string" | "error" | "json")) {
            let text = item["text"].as_str().unwrap_or_default();
            return Ok(if shape == Some("json") {
                serde_json::from_str(text).unwrap_or_else(|_| text.into())
            } else { text.into() });
        }
    }
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let value = if item["native"]["json"] == true {
            let text = item["text"].as_str().unwrap_or_default();
            serde_json::from_str(text).unwrap_or_else(|_| text.into())
        } else { write_part(item, files)? };
        result.push(value);
    }
    if shape == Some("content") {
        let mut envelope = obj(&native["envelope"]);
        envelope["content"] = result.into();
        Ok(envelope)
    } else { Ok(result.into()) }
}

fn metadata(raw: &mut Value) -> Result<&mut Value, Error> {
    let provider = &mut raw["providerMetadata"];
    if !provider.is_null() && !provider.is_object() { return Err(invalid()); }
    let cherry = &mut provider["cherry"];
    if !cherry.is_null() && !cherry.is_object() { return Err(invalid()); }
    Ok(cherry)
}

fn default_mime(kind: &str) -> &'static str {
    match kind {
        "image" => "image/png", "audio" => "audio/mpeg", "video" => "video/mp4", _ => "application/octet-stream",
    }
}

fn part_text(part: &Value, text: &mut String) {
    if let Some(part) = part["text"].as_str() {
        if !text.is_empty() { text.push('\n'); }
        text.push_str(part);
    }
    for nested in array(&part["output"]) { part_text(nested, text); }
}

// The archived output-error keeps a bounded preview next to a lookup marker.
// Both are derived from the output row; neither may outlive an edited result.
fn preview(output: &Value) -> String {
    let mut text = String::new();
    for part in array(output) { part_text(part, &mut text); }
    let text = if text.is_empty() { output.to_string() } else { text };
    if text.chars().count() > 511 {
        let mut preview: String = text.chars().take(511).collect();
        preview.push('…');
        preview
    } else { text }
}

// Only the marker envelope is removed: an output alongside it is user data.
fn strip_output_marker(raw: &mut Value) {
    if raw["output"]["$deferredToolResult"].is_object() {
        take(raw, "output");
    }
}

fn strip_deferred(raw: &mut Value) {
    strip_output_marker(raw);
    if let Some(fields) = raw.as_object_mut() {
        let mut empty_provider = false;
        if let Some(provider) = fields.get_mut("resultProviderMetadata").and_then(Value::as_object_mut) {
            let mut empty_cherry = false;
            if let Some(cherry) = provider.get_mut("cherry").and_then(Value::as_object_mut) {
                cherry.remove("deferredToolOutput");
                empty_cherry = cherry.is_empty();
            }
            if empty_cherry { provider.remove("cherry"); }
            empty_provider = provider.is_empty();
        }
        if empty_provider { fields.remove("resultProviderMetadata"); }
    }
}

fn write_part(p: &Value, files: &HashSet<String>) -> Result<Value, Error> {
    let native = &p["native"];
    let mut raw = obj(&native["payload"]);
    let kind = req(p, "kind")?;
    match kind {
        "text" | "reasoning" => {
            raw["type"] = kind.into();
            raw["text"] = p["text"].as_str().unwrap_or_default().into();
            if kind == "reasoning" {
                if let Some(start) = p["created_ms"].as_i64() {
                    let meta = metadata(&mut raw)?;
                    meta["startedAt"] = start.into();
                    if let Some(end) = p["finished_ms"].as_i64() {
                        meta["thinkingMs"] = end.checked_sub(start).ok_or_else(invalid)?.into();
                    }
                }
            }
        }
        "video" if raw["type"] == "data-video" => {
            put(&mut raw["data"], "url", p["uri"].clone());
        }
        "file" | "image" | "audio" | "video" => {
            let mut uri = string(p, "uri").unwrap_or_default();
            let asset = string(p, "asset_id").filter(|id| files.contains(*id));
            if let Some(id) = asset {
                metadata(&mut raw)?["fileEntryId"] = id.into();
                if native["asset"] == id && native["source_uri"] == uri {
                    uri = string(native, "url").unwrap_or(uri);
                }
            }
            if let Some(id) = string(&p["working_file"], "asset_id").filter(|id| files.contains(*id)) {
                metadata(&mut raw)?["workingFileEntryId"] = id.into();
            }
            if raw["type"] != "image" { raw["type"] = "file".into(); }
            if !uri.is_empty() || native["payload"].is_null() { raw["url"] = uri.into(); }
            let mime = string(p, "mime").unwrap_or_else(|| default_mime(kind));
            if p["mime"].is_string() || native["payload"].is_null() { raw["mediaType"] = mime.into(); }
            put(&mut raw, "filename", p["name"].clone());
        }
        "translation" | "code" | "compact" | "error" => {
            raw["type"] = format!("data-{kind}").into();
            if !raw["data"].is_object() { raw["data"] = json!({}); }
            let field = if kind == "error" { "message" } else { "content" };
            put(&mut raw["data"], field, p["text"].clone());
            if kind == "translation" && raw["data"]["targetLanguage"].is_null() {
                raw["data"]["targetLanguage"] = p["target_language"].as_str().unwrap_or("").into();
            }
        }
        "tool" => {
            let name = string(p, "name").unwrap_or("tool");
            if string(&raw, "type").is_some_and(|s| s.starts_with("tool-")) {
                raw["type"] = format!("tool-{name}").into();
            } else {
                raw["type"] = "dynamic-tool".into();
                raw["toolName"] = name.into();
            }
            put(&mut raw, "toolCallId", p["call_id"].clone());
            if let Some(s) = p["input_json"].as_str() {
                raw["input"] = serde_json::from_str(s).unwrap_or_else(|_| s.into());
            }
            put(&mut raw, "approval", p["approval"].clone());
            let state = string(p, "status").unwrap_or(if p["output"].is_array() { "output-available" } else { "input-available" });
            raw["state"] = state.into();
            let archived = native["archive"].is_object();
            let deferred = native["deferred"].is_object();
            if p["output"].is_array() {
                if deferred && (!archived || state != "output-error") {
                    strip_deferred(&mut raw);
                    take(&mut raw, "errorText");
                    raw["output"] = native["deferred"].clone();
                } else if archived && state == "output-error" {
                    // The row owns the full edited output; the payload keeps
                    // only its lookup marker and a refreshed preview.
                    strip_output_marker(&mut raw);
                    raw["errorText"] = preview(&p["output"]).into();
                } else {
                    let result = write_output(p, files)?;
                    strip_deferred(&mut raw);
                    if state == "output-error" {
                        raw["errorText"] = if result.is_string() { result } else { result.to_string().into() };
                    } else {
                        take(&mut raw, "errorText");
                        raw["output"] = result;
                    }
                }
            } else if native["shape"].is_string() || archived || deferred
                || state == "output-error" || !raw["errorText"].is_null() {
                // Clearing an archived output deletes its row in agent_body;
                // no marker or preview may keep pointing at the removed row.
                strip_deferred(&mut raw);
                take(&mut raw, "errorText");
                raw["state"] = "input-available".into();
            }
        }
        "raw" => {
            raw = serde_json::from_str(req(p, "raw_payload")?)?;
            req(&raw, "type")?;
        }
        _ => return Err(invalid()),
    }
    Ok(raw)
}

fn snapshot(data: &Value, owner: &Entity, assistants: &HashMap<&str, &Value>) -> Value {
    let native = &data["native"];
    let mut author = obj(&native["author"]);
    let speaker = string(data, "speaker_id").or_else(|| string(&owner.data, "assistant_id"));
    if native["author"].is_object() || !data["model_snapshot"].is_null() || !data["avatar_asset_id"].is_null()
        || (data["role"] == "assistant" && !native["row"].is_object() && speaker.is_some()) {
        if !native["author"].is_object() {
            let id = speaker.unwrap_or_default();
            let name = assistants.get(id).and_then(|a| string(a, "name")).unwrap_or(id);
            author["id"] = id.into();
            author["name"] = name.into();
        }
        put(&mut author, "avatarFileId", data["avatar_asset_id"].clone());
        let model = &data["model_snapshot"];
        if native["row"].is_object() {
            put(&mut author, "model", model.clone());
        } else if model.is_object() {
            let id = string(model, "id").or_else(|| string(model, "model_id")).or_else(|| string(data, "model_id")).unwrap_or_default();
            let provider = string(model, "provider").or_else(|| string(model, "provider_id")).or_else(|| string(data, "provider_id")).unwrap_or_default();
            author["model"] = json!({"id":id,"name":string(model,"name").unwrap_or(id),"provider":provider});
            put(&mut author["model"], "group", model["group"].as_str().into());
        }
        encoded(&author)
    } else { Value::Null }
}

fn timestamps(row: &mut Value, data: &Value) {
    let created = data["created_ms"].as_i64().unwrap_or_default();
    row["created_at"] = created.into();
    row["updated_at"] = data["updated_ms"].as_i64().unwrap_or(created).into();
}

fn stored_ids(db: &Database, query: &str) -> Result<HashSet<String>, Error> {
    db.query(query, &[])?.into_iter().map(|mut row| match take(&mut row, "id") {
        Value::String(id) => Ok(id), _ => Err(invalid()),
    }).collect()
}

struct Writer<'a> {
    db: &'a Database,
    files: HashSet<String>,
    models: HashSet<String>,
    assistants: HashMap<&'a str, &'a Value>,
    sessions: HashMap<&'a str, &'a str>,
    messages: HashMap<&'a str, String>,
    used: [HashSet<String>; 2],
    refs: [HashSet<String>; 2],
    parts: HashSet<String>,
    contexts: HashSet<String>,
}

impl<'a> Writer<'a> {
    fn new(doc: &'a Document, db: &'a Database) -> Result<Self, Error> {
        let sessions: HashMap<_,_> = doc.of("conversation").filter(|e| is_session(e))
            .map(|e| (e.id.as_str(), conversation_id(e))).collect();
        let messages = message_ids(doc);
        let mut used = [HashSet::new(), HashSet::new()];
        for e in doc.of("message") {
            let agent = sessions.contains_key(req(&e.data, "conversation_id")?);
            used[usize::from(agent)].insert(messages[&*e.id].clone());
        }
        Ok(Self {
            db, files: stored_ids(db, "SELECT id FROM file_entry")?,
            models: stored_ids(db, "SELECT id FROM user_model")?,
            assistants: doc.of("assistant").map(|e| (e.id.as_str(), &e.data)).collect(),
            sessions, messages, used, refs: Default::default(),
            parts: HashSet::new(), contexts: HashSet::new(),
        })
    }

    fn links(&mut self, data: &Value, mid: &str, agent: bool) -> Result<(), Error> {
        let mut refs = file_links(array(&data["parts"]), string(data, "avatar_asset_id"), agent);
        for item in array(&data["file_refs"]) {
            refs.insert((req(item, "asset_id")?.to_owned(), req(item, "role")?.to_owned()), Value::Null);
        }
        for row in array(&data["native"]["file_refs"]) {
            let key = (req(row, "file_entry_id")?.to_owned(), req(row, "role")?.to_owned());
            if let Some(slot) = refs.get_mut(&key) { *slot = row.clone(); }
        }
        let table = if agent { "agent_session_message_file_ref" } else { "chat_message_file_ref" };
        for ((asset, role), mut row) in refs {
            if !self.files.contains(&asset) { continue; }
            let key = format!("{}/{role}", scoped_id(mid, &asset));
            let id = allocate(&mut self.refs[usize::from(agent)], string(&row, "id").unwrap_or_default(), table, &key);
            if row.is_null() { timestamps(&mut row, data); }
            row["id"] = id.into();
            row["source_id"] = mid.into();
            row["file_entry_id"] = asset.into();
            row["role"] = role.into();
            self.db.insert(table, &row)?;
        }
        Ok(())
    }

    fn agent_body(&mut self, data: &Value, mid: &str, cid: &str, payloads: Vec<Value>) -> Result<(), Error> {
        let parts = array(&data["parts"]);
        // Preserve gaps in the source sequence until the part order changes.
        let mut last = None;
        let original_order = parts.iter().all(|part| {
            let seq = part["native"]["row"]["seq"].as_i64();
            let ordered = seq > last;
            last = seq;
            ordered
        });
        for (n, (p, mut payload)) in parts.iter().zip(payloads).enumerate() {
            let native = &p["native"];
            let mut row = obj(&native["row"]);
            let id = allocate(&mut self.parts, string(&row, "id").unwrap_or_default(), "part", &format!("{mid}/{n}"));
            if !native["row"].is_object() { timestamps(&mut row, data); }
            if !original_order { row["seq"] = n.into(); }
            row["session_id"] = cid.into();
            row["message_id"] = mid.into();
            row["type"] = payload["type"].clone();
            // A row is only reachable through a marker. Inlining the output
            // removed the marker, so writing a row would leave it unlinked.
            let marker = payload.pointer("/output/$deferredToolResult").is_some_and(Value::is_object)
                || payload.pointer("/resultProviderMetadata/cherry/deferredToolOutput/$deferredToolResult").is_some_and(Value::is_object);
            if native["archive"].is_object() && p["output"].is_array() && marker {
                let call = req(p, "call_id")?;
                let mut archive = native["archive"].clone();
                let mut output = write_output(p, &self.files)?;
                if native["archive_envelope"].is_object() {
                    let mut envelope = native["archive_envelope"].clone();
                    envelope["output"] = output;
                    output = envelope;
                }
                archive["output"] = output.to_string().into();
                archive["session_id"] = cid.into();
                archive["message_id"] = mid.into();
                archive["tool_call_id"] = call.into();
                if archive["part_id"] != "" { archive["part_id"] = id.as_str().into(); }
                self.db.insert("agent_session_tool_output", &archive)?;
                for path in ["/output/$deferredToolResult", "/resultProviderMetadata/cherry/deferredToolOutput/$deferredToolResult"] {
                    if let Some(marker) = payload.pointer_mut(path).filter(|v| v.is_object()) {
                        marker["messageId"] = mid.into();
                        marker["toolCallId"] = call.into();
                        if marker.get("partId").is_some() { marker["partId"] = id.as_str().into(); }
                        if marker.get("topicId").is_some() { marker["topicId"] = format!("agent-session:{cid}").into(); }
                    }
                }
            }
            row["id"] = id.into();
            row["payload"] = payload.to_string().into();
            self.db.insert("agent_session_message_part", &row)?;
        }
        for original in array(&data["native"]["unlinked_outputs"]) {
            let mut row = original.clone();
            row["session_id"] = cid.into();
            row["message_id"] = mid.into();
            self.db.insert("agent_session_tool_output", &row)?;
        }
        Ok(())
    }

    fn delivery(&self, row: &mut Value, data: &Value) -> Result<(), Error> {
        let links = &data["delivery_links"];
        if let Some(id) = string(data, "delivery_sender_session_id") {
            row["delivery_sender_session_id"] = self.sessions.get(id).copied().unwrap_or(id).into();
        }
        for (column, link) in [("reply_id", data), ("delivery_turn_ref", &links["turn"]), ("delivery_in_reply_to", &links["in_reply_to"])] {
            if let Some(id) = string(link, "reply_id") {
                row[column] = self.messages.get(id).ok_or_else(conflict)?.as_str().into();
            }
        }
        if data["native"]["delivery"].is_object() {
            let mut envelope = data["native"]["delivery"].clone();
            for party in ["sender", "receiver"] {
                if let Some(id) = string(&links[party], "conversation_id") {
                    envelope[party]["sessionId"] = self.sessions.get(id).copied().ok_or_else(conflict)?.into();
                }
                if let Some(id) = string(&links[party], "agent_id") { envelope[party]["agentId"] = id.into(); }
            }
            if let Some(id) = string(links, "source_message_id") {
                envelope["sourceMessageId"] = self.messages.get(id).ok_or_else(conflict)?.as_str().into();
            }
            row["delivery"] = encoded(&envelope);
        }
        Ok(())
    }

    fn message(&mut self, owner: &Entity, data: &Value, mid: &str, parent: Option<&str>, contexts: &HashMap<&str, String>) -> Result<(), Error> {
        let agent = is_session(owner);
        let cid = conversation_id(owner);
        let native = &data["native"];
        let mut row = obj(&native["row"]);
        let mut body = obj(&native["data"]);
        let mut parts = Vec::with_capacity(array(&data["parts"]).len());
        for (n, p) in array(&data["parts"]).iter().enumerate() {
            let mut payload = write_part(p, &self.files)?;
            if p["kind"] == "tool" && payload["toolCallId"].is_null() {
                payload["toolCallId"] = uuid("tool", &format!("{mid}/{n}")).into();
            }
            parts.push(payload);
        }
        row["id"] = mid.into();
        row["parent_id"] = parent.into();
        row["role"] = data["role"].clone();
        row["status"] = string(data, "status").unwrap_or("success").into();
        row["model_id"] = string(data, "model_id").filter(|id| self.models.contains(*id)).into();
        row["message_snapshot"] = snapshot(data, owner, &self.assistants);
        row["stats"] = write_stats(data);
        timestamps(&mut row, data);
        if agent {
            row["session_id"] = cid.into();
            row["data"] = encoded(&body);
            row["searchable_text"] = parts.iter().filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n").into();
            if parent.is_some() { self.delivery(&mut row, data)?; }
            for key in ["context_id", "input_context_id"] {
                if let Some(id) = string(&row, key).and_then(|id| contexts.get(id)) { row[key] = id.as_str().into(); }
            }
            self.db.insert("agent_session_message", &row)?;
            self.agent_body(data, mid, cid, parts)?;
            if data["is_context_checkpoint"] == true {
                for checkpoint in array(&native["checkpoints"]) {
                    let mut item = checkpoint.clone();
                    item["message_id"] = mid.into();
                    if let Some(id) = string(checkpoint, "context_id").and_then(|id| contexts.get(id)) {
                        item["context_id"] = id.as_str().into();
                    }
                    self.db.insert("agent_session_context_checkpoint", &item)?;
                }
            }
        } else {
            if !parts.is_empty() || native["no_parts_field"] != true { body["parts"] = parts.into(); }
            row["topic_id"] = cid.into();
            row["data"] = encoded(&body);
            row["siblings_group_id"] = data["siblings_group_id"].as_i64().unwrap_or_default().into();
            row["compaction_summary"] = data["compaction_summary"].clone();
            row["deleted_at"] = data["deleted_ms"].clone();
            self.db.insert("message", &row)?;
        }
        self.links(data, mid, agent)
    }

    fn owner(&mut self, owner: &Entity, messages: &[&Entity], order: usize) -> Result<(), Error> {
        let agent = is_session(owner);
        let data = &owner.data;
        let cid = conversation_id(owner);
        let native = &data["native"];
        let mut row = obj(&native["row"]);
        let mut roots = HashMap::new();
        let mut live = None;
        for root in array(&native["roots"]) {
            let original = req(root, "original_id")?;
            let id = allocate(&mut self.used[usize::from(agent)], original, "root", &scoped_id(cid, original));
            if root["deleted_ms"].is_null() { live = Some(id.clone()); }
            roots.insert(original, id);
        }
        let create_root = live.is_none() && (!native["row"].is_object() || !messages.is_empty());
        if create_root { live = Some(allocate(&mut self.used[usize::from(agent)], "", "root", cid)); }
        let active = if let Some(node) = string(data, "active_node_id") {
            Some(self.messages.get(node).ok_or_else(conflict)?.as_str())
        } else if let Some(root) = string(native, "active_root") {
            Some(roots.get(root).ok_or_else(conflict)?.as_str())
        } else if !native["row"].is_object() && messages.is_empty() { live.as_deref() } else { None };
        row["id"] = cid.into();
        row["active_node_id"] = active.into();
        row["name"] = data["title"].as_str().unwrap_or_default().into();
        row["order_key"] = string(data, "order_key").map(str::to_owned).unwrap_or_else(|| crate::rows::order(order)).into();
        timestamps(&mut row, data);
        row["last_activity_at"] = data["last_activity_ms"].as_i64().unwrap_or_else(|| row["updated_at"].as_i64().unwrap_or_default()).into();
        row["deleted_at"] = data["deleted_ms"].clone();
        let mut contexts = HashMap::new();
        if agent {
            for key in ["workspace_id", "agent_id", "task_id"] { row[key] = data[key].clone(); }
            row["model"] = data["chat_model_id"].clone();
            row["description"] = data["description"].as_str().unwrap_or_default().into();
            row["owner_session_id"] = string(data, "owner_session_id").map(|id| self.sessions.get(id).copied().ok_or_else(conflict)).transpose()?.into();
            self.db.insert("agent_session", &row)?;
            for context in array(&native["contexts"]) {
                let id = req(context, "id")?;
                contexts.insert(id, allocate(&mut self.contexts, id, "context", &scoped_id(cid, id)));
            }
            for context in array(&native["contexts"]) {
                let mut item = context.clone();
                item["session_id"] = cid.into();
                let links = &data["context_links"][req(context, "id")?];
                item["durable_store_id"] = links["agent_durable_store_id"].clone();
                item["local_provider_id"] = links["agent_provider_id"].clone();
                if let Some(id) = string(links, "reply_id") {
                    item["handoff_cutoff_message_id"] = self.messages.get(id).ok_or_else(conflict)?.as_str().into();
                }
                for key in ["id", "parent_context_id"] {
                    if let Some(id) = string(context, key).and_then(|id| contexts.get(id)) { item[key] = id.as_str().into(); }
                }
                self.db.insert("agent_session_context", &item)?;
            }
        } else {
            row["assistant_id"] = data["assistant_id"].clone();
            self.db.insert("topic", &row)?;
        }
        for root in array(&native["roots"]) {
            self.message(owner, root, &roots[req(root, "original_id")?], None, &contexts)?;
        }
        if create_root {
            let root = json!({"role":"root", "parts":[], "created_ms":data["created_ms"], "updated_ms":data["created_ms"]});
            self.message(owner, &root, live.as_deref().ok_or_else(conflict)?, None, &contexts)?;
        }
        for message in messages {
            let original_parent = string(&message.data["native"]["row"], "parent_id");
            let parent = if let Some(id) = string(&message.data, "parent_id") {
                self.messages.get(id).ok_or_else(conflict)?.clone()
            } else {
                original_parent.and_then(|p| roots.get(p)).or(live.as_ref()).ok_or_else(conflict)?.clone()
            };
            let mid = self.messages.get(&*message.id).ok_or_else(conflict)?.clone();
            self.message(owner, &message.data, &mid, Some(&parent), &contexts)?;
        }
        Ok(())
    }
}

pub(crate) fn write(doc: &Document, db: &Database) -> Result<(), Error> {
    let mut writer = Writer::new(doc, db)?;
    let mut by_owner = HashMap::<&str, Vec<&Entity>>::new();
    for message in doc.of("message") {
        by_owner.entry(req(&message.data, "conversation_id")?).or_default().push(message);
    }
    for (order, owner) in doc.of("conversation").enumerate() {
        let mut messages = by_owner.remove(&*owner.id).unwrap_or_default();
        messages.sort_by_key(|e| e.data["position"].as_i64().unwrap_or_default());
        writer.owner(owner, &messages, order)?;
    }
    if !by_owner.is_empty() { return Err(conflict()); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcb_core::{Blob, Edit};

    fn database() -> Result<Database, Error> {
        let db = crate::schema::create()?;
        db.batch("INSERT INTO agent_workspace (id,name,path,order_key,created_at,updated_at)
                  VALUES ('work','Sample','/sample','a0',1,1);
                  INSERT INTO file_entry (id,origin,name,ext,size,created_at,updated_at)
                  VALUES ('pic','internal','sample','png',3,1,1), ('copy','internal','copy','png',3,1,1);")?;
        Ok(db)
    }

    fn read_chats(db: &Database) -> Result<Document, Error> {
        let mut doc = Document::new(crate::ID);
        doc.add_asset("pic", "Data/Files/pic.png", Blob::from(vec![1,2,3]))?;
        doc.add_asset("copy", "Data/Files/copy.png", Blob::from(vec![2,3,4]))?;
        read(&mut doc, db)?;
        doc.validate()?;
        Ok(doc)
    }

    fn export(doc: &mut Document) -> Result<Database, Error> {
        project(doc)?;
        doc.validate()?;
        let db = database()?;
        db.batch("BEGIN; PRAGMA defer_foreign_keys=ON;")?;
        write(doc, &db)?;
        db.batch("COMMIT;")?;
        db.verify()?;
        Ok(db)
    }

    #[test]
    fn topic_edits_rebuild_branches_files_and_search() -> Result<(), Error> {
        let db = database()?;
        db.batch(r#"
            INSERT INTO topic (id,name,order_key,active_node_id,last_activity_at,created_at,updated_at)
              VALUES ('t','Topic','a0','b',7,1,7);
            INSERT INTO message (id,topic_id,role,parent_id,status,siblings_group_id,created_at,updated_at,data) VALUES
              ('root','t','root',NULL,'success',0,1,1,'{"parts":[]}'),
              ('q','t','user','root','success',0,2,2,'{"future":42,"parts":[{"type":"text","text":"before","extra":true},{"type":"file","mediaType":"image/png","url":"file:///old.png","providerMetadata":{"cherry":{"fileEntryId":"pic","workingFileEntryId":"copy"}}}]}'),
              ('a','t','assistant','q','success',8,3,5,'{"parts":[{"type":"text","text":"first"}]}'),
              ('b','t','assistant','q','success',8,4,7,'{"parts":[{"type":"text","text":"second"}]}');
            UPDATE message SET stats='{"inputTokens":9,"totalTokens":11,"timeThinkingMs":6}',
               message_snapshot='{"id":"a","name":"Author","avatarFileId":"pic","model":{"id":"x","provider":"p","name":"X"}}' WHERE id='a';
            INSERT INTO chat_message_file_ref VALUES ('f1','pic','q','attachment',5,7),('f2','copy','q','attachment',5,7),('f3','pic','a','author_avatar',5,7);
        "#)?;
        let mut doc = read_chats(&db)?;
        assert_eq!(doc.of("message").count(), 3);
        let group = doc.of("revision_group").next().expect("native sibling group").clone();
        assert_eq!(group.data["selected_message_id"], scoped_id("t", "b"));
        assert_eq!(group.data["native"]["siblings_group_id"], 8);
        let mut owner = doc.get("conversation", "t")?;
        let mut q = doc.get("message", &scoped_id("t", "q"))?;
        let mut a = doc.get("message", &scoped_id("t", "a"))?;
        assert_eq!(q.data["parts"][1]["asset_id"], "pic");
        assert_eq!(q.data["parts"][1]["uri"], "Data/Files/pic.png");
        assert_eq!(a.data["usage"]["prompt"], 9);
        assert_eq!(owner.data["active_node_id"], scoped_id("t", "b"));
        owner.data["active_node_id"] = a.id.as_str().into();
        q.data["parts"][0]["text"] = "changed".into();
        q.data["parts"][1]["asset_id"] = "copy".into();
        q.data["parts"][1]["uri"] = "Data/Files/copy.png".into();
        take(&mut a.data, "model_snapshot");
        take(&mut a.data, "usage");
        // Removing one revision also removes the group that still lists it;
        // the active path and the projected group must stay consistent.
        doc.apply(vec![Edit::Put(owner), Edit::Put(q), Edit::Put(a),
            Edit::Remove {kind:"message".into(),id:scoped_id("t","b")},
            Edit::Remove {kind:"revision_group".into(),id:group.id}])?;
        let out = export(&mut doc)?;
        let rows = out.query("SELECT id,role,parent_id,searchable_text,data,stats,message_snapshot FROM message ORDER BY created_at", &[])?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["id"], "root");
        assert_eq!(rows[1]["parent_id"], "root");
        assert_eq!(rows[1]["searchable_text"], "changed");
        let payload = decode(rows[1]["data"].clone())?;
        assert_eq!(payload["future"], 42);
        assert_eq!(payload["parts"][0]["extra"], true);
        assert_eq!(payload["parts"][1]["providerMetadata"]["cherry"]["fileEntryId"], "copy");
        assert_eq!(decode(rows[2]["stats"].clone())?, json!({"timeThinkingMs":6}));
        assert!(decode(rows[2]["message_snapshot"].clone())?.get("model").is_none());
        assert_eq!(out.query("SELECT active_node_id FROM topic", &[])?[0]["active_node_id"], "a");
        assert_eq!(out.query("SELECT id FROM chat_message_file_ref ORDER BY id", &[])?, vec![json!({"id":"f2"}), json!({"id":"f3"})]);
        Ok(())
    }

    #[test]
    fn sibling_groups_emit_portable_revisions_and_keep_native_ids() -> Result<(), Error> {
        let db = database()?;
        db.batch(r#"
            INSERT INTO topic (id,name,order_key,active_node_id,last_activity_at,created_at,updated_at)
              VALUES ('t','Topic','a0','b1',9,1,9);
            INSERT INTO message (id,topic_id,role,parent_id,status,siblings_group_id,created_at,updated_at,data) VALUES
              ('root','t','root',NULL,'success',0,1,1,'{"parts":[]}'),
              ('q','t','user','root','success',0,2,2,'{"parts":[]}'),
              ('a1','t','assistant','q','success',8,3,3,'{"parts":[]}'),
              ('a2','t','assistant','q','success',8,4,4,'{"parts":[]}'),
              ('b1','t','assistant','a2','success',9,5,5,'{"parts":[]}'),
              ('b2','t','assistant','a2','success',9,6,6,'{"parts":[]}'),
              ('c1','t','assistant','q','success',10,7,7,'{"parts":[]}'),
              ('c2','t','assistant','q','success',10,8,8,'{"parts":[]}');
        "#)?;
        let mut doc = read_chats(&db)?;
        assert_eq!(doc.of("revision_group").count(), 3);
        let groups: Vec<_> = doc.of("revision_group").cloned().collect();
        let group = |native: i64| groups.iter().find(|g| g.data["native"]["siblings_group_id"] == native).unwrap();
        let first = group(8);
        assert_eq!(first.data["conversation_id"], "t");
        assert_eq!(first.data["message_ids"], json!([scoped_id("t","a1"), scoped_id("t","a2")]));
        assert_eq!(first.data["version_numbers"], json!([1,2]));
        assert_eq!(first.data["selected_message_id"], scoped_id("t","a2"));
        assert_eq!(first.data["selection_explicit"], true);
        let second = group(9);
        assert_eq!(second.data["message_ids"], json!([scoped_id("t","b1"), scoped_id("t","b2")]));
        assert_eq!(second.data["selected_message_id"], scoped_id("t","b1"));
        let inactive = group(10);
        assert_eq!(inactive.data["message_ids"], json!([scoped_id("t","c1"), scoped_id("t","c2")]));
        assert!(inactive.data["selected_message_id"].is_null());
        assert_eq!(inactive.data["selection_explicit"], false);

        let out = export(&mut doc)?;
        let rows = out.query("SELECT id,siblings_group_id FROM message WHERE topic_id='t' ORDER BY created_at", &[])?;
        let group_of = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap()["siblings_group_id"].clone();
        assert_eq!(group_of("a1"), 8);
        assert_eq!(group_of("a2"), 8);
        assert_eq!(group_of("b1"), 9);
        assert_eq!(group_of("c2"), 10);
        assert_eq!(out.query("SELECT active_node_id FROM topic", &[])?, [json!({"active_node_id":"b1"})]);
        let reread = read_chats(&out)?;
        assert_eq!(reread.of("revision_group").count(), 3);
        assert_eq!(reread.find("revision_group", &group(8).id).unwrap().data["selected_message_id"], scoped_id("t","a2"));
        Ok(())
    }

    fn archived_error_database() -> Result<Database, Error> {
        let db = database()?;
        db.batch(r#"
            INSERT INTO agent_session (id,name,workspace_id,order_key,last_activity_at,created_at,updated_at,active_node_id,last_pos)
              VALUES ('s','Session','work','a0',4,1,4,'m',2);
            INSERT INTO agent_session_message (id,session_id,role,parent_id,status,data,created_at,updated_at) VALUES
              ('r','s','root',NULL,'success','{}',1,1),
              ('u','s','user','r','success','{}',2,2),
              ('m','s','assistant','u','success','{}',3,4);
            INSERT INTO agent_session_message_part (id,session_id,message_id,seq,type,payload,pos,created_at,updated_at) VALUES
              ('p','s','m',1,'dynamic-tool','{"type":"dynamic-tool","toolName":"fetch","toolCallId":"c","state":"output-error","errorText":"old preview…","resultProviderMetadata":{"cherry":{"deferredToolOutput":{"$deferredToolResult":{"topicId":"agent-session:s","messageId":"m","toolCallId":"c"}}}}}',1,3,4);
            INSERT INTO agent_session_tool_output (message_id,tool_call_id,part_id,session_id,output,created_at,updated_at) VALUES
              ('m','c','','s','{"isError":true,"content":[{"type":"text","text":"old full"}],"resultProviderMetadata":{"messageId":"m","toolCallId":"c"}}',3,4);
        "#)?;
        Ok(db)
    }

    #[test]
    fn clearing_an_archived_agent_error_removes_its_marker_and_preview() -> Result<(), Error> {
        let db = archived_error_database()?;
        let mut doc = read_chats(&db)?;
        let mut message = doc.get("message", &scoped_id("s","m"))?;
        assert_eq!(message.data["parts"][0]["output"][0]["text"], "old full");
        take(&mut message.data["parts"][0], "output");
        doc.apply(vec![Edit::Put(message)])?;
        let out = export(&mut doc)?;
        assert!(out.query("SELECT 1 FROM agent_session_tool_output", &[])?.is_empty());
        let payload = decode(out.query("SELECT payload FROM agent_session_message_part WHERE message_id='m'", &[])?[0]["payload"].clone())?;
        assert!(payload.get("errorText").is_none());
        assert!(payload.pointer("/resultProviderMetadata/cherry/deferredToolOutput").is_none());
        assert_eq!(payload["state"], "input-available");
        Ok(())
    }

    #[test]
    fn editing_an_archived_agent_error_refreshes_preview_and_lookup() -> Result<(), Error> {
        let db = archived_error_database()?;
        let mut doc = read_chats(&db)?;
        let mut message = doc.get("message", &scoped_id("s","m"))?;
        message.data["parts"][0]["output"][0]["text"] = "new full".into();
        doc.apply(vec![Edit::Put(message)])?;
        let out = export(&mut doc)?;
        let stored = decode(out.query("SELECT output FROM agent_session_tool_output", &[])?[0]["output"].clone())?;
        assert_eq!(stored["content"][0]["text"], "new full");
        let payload = decode(out.query("SELECT payload FROM agent_session_message_part WHERE message_id='m'", &[])?[0]["payload"].clone())?;
        assert_eq!(payload["errorText"], "new full");
        assert_eq!(payload.pointer("/resultProviderMetadata/cherry/deferredToolOutput/$deferredToolResult/messageId").and_then(Value::as_str), Some("m"));
        assert_eq!(payload.pointer("/resultProviderMetadata/cherry/deferredToolOutput/$deferredToolResult/toolCallId").and_then(Value::as_str), Some("c"));
        Ok(())
    }

    #[test]
    fn agent_parts_are_ordered_and_deferred_results_follow_their_part() -> Result<(), Error> {
        let db = database()?;
        db.batch(r#"
            INSERT INTO agent_session (id,name,workspace_id,order_key,last_activity_at,created_at,updated_at,active_node_id,last_pos)
              VALUES ('s','Session','work','a0',4,1,4,'m',9);
            INSERT INTO agent_session_context (id,session_id,runtime_kind,created_at,updated_at) VALUES ('ctx','s','claude-code',1,1);
            INSERT INTO agent_session_message (id,session_id,role,parent_id,status,data,created_at,updated_at,reply_id,context_id) VALUES
              ('r','s','root',NULL,'success','{}',1,1,NULL,NULL),
              ('u','s','user','r','success','{}',2,2,'m','ctx'),
              ('m','s','assistant','u','success','{"modelSelection":"explicit"}',3,4,NULL,'ctx');
            INSERT INTO agent_session_message_part (id,session_id,message_id,seq,type,payload,pos,created_at,updated_at) VALUES
              ('p3','s','m',8,'dynamic-tool','{"type":"dynamic-tool","toolName":"fetch","toolCallId":"c","state":"output-available","input":{"id":12},"output":{"$deferredToolResult":{"toolCallId":"c","messageId":"m","partId":"p3"}}}',8,3,4),
              ('p2','s','m',5,'text','{"type":"text","text":"visible"}',5,3,4),
              ('p1','s','m',1,'reasoning','{"type":"reasoning","text":"excluded","providerMetadata":{"cherry":{"startedAt":9,"thinkingMs":4}}}',4,3,4),
              ('p4','s','m',9,'file','{"type":"file","url":"file:///sample.png","mediaType":"image/png","providerMetadata":{"cherry":{"fileEntryId":"pic"}}}',9,3,4);
            INSERT INTO agent_session_tool_output (message_id,session_id,tool_call_id,part_id,output,created_at,updated_at)
              VALUES ('m','s','c','p3','{"content":[{"type":"text","text":"result"}],"extra":true}',3,4);
            INSERT INTO agent_session_context_checkpoint VALUES ('ctx','m','{"turn":4}',3,4);
            INSERT INTO agent_session_message_file_ref VALUES ('ref','pic','m','attachment',3,4);
        "#)?;
        let mut doc = read_chats(&db)?;
        let mut m = doc.get("message", &scoped_id("s","m"))?;
        assert_eq!(m.data["parts"][0]["finished_ms"], 13);
        assert_eq!(m.data["parts"][2]["output"][0]["text"], "result");
        assert_eq!(doc.get("message", &scoped_id("s","u"))?.data["reply_id"], m.id);
        m.data["parts"][2]["output"][0]["text"] = "replacement".into();
        m.data["parts"][1]["text"] = "indexed".into();
        doc.apply(vec![Edit::Put(m)])?;
        let out = export(&mut doc)?;
        let rows = out.query("SELECT searchable_text,data FROM agent_session_message WHERE id='m'", &[])?;
        assert_eq!(rows[0]["searchable_text"], "indexed");
        assert_eq!(decode(rows[0]["data"].clone())?, json!({"modelSelection":"explicit"}));
        let parts = out.query("SELECT seq,pos,payload FROM agent_session_message_part ORDER BY seq", &[])?;
        assert_eq!(parts[2]["seq"], 8);
        assert_eq!(parts[2]["pos"], 8);
        assert_eq!(decode(parts[2]["payload"].clone())?["output"]["$deferredToolResult"]["partId"], "p3");
        let output = out.query("SELECT output FROM agent_session_tool_output WHERE part_id='p3'", &[])?;
        assert_eq!(decode(output[0]["output"].clone())?, json!({"content":[{"type":"text","text":"replacement"}],"extra":true}));
        assert_eq!(out.query("SELECT * FROM agent_session_context_checkpoint", &[])?.len(), 1);
        assert_eq!(out.query("SELECT * FROM agent_session_message_file_ref", &[])?[0]["id"], "ref");
        let reread = read_chats(&out)?;
        assert_eq!(reread.get("message", &scoped_id("s","m"))?.data["parts"][2]["output"][0]["text"], "replacement");
        Ok(())
    }

    #[test]
    fn projected_local_ids_and_nested_file_refs_are_distinct() -> Result<(), Error> {
        let mut doc = Document::new("deepseek");
        for cid in ["chat-a", "chat-b"] {
            let node = scoped_id(cid,"1");
            doc.push(Entity::new("conversation", cid, json!({"active_node_id":node,"title":"Topic"})))?;
            doc.push(Entity::new("message", node, json!({
                "conversation_id":cid,"role":"assistant","original_id":1,
                "native":{"row":{"unexpected":"foreign"}},
                "parts":[{"kind":"tool","call_id":"x","name":"example","input_json":"{}",
                    "output":[{"kind":"image","uri":"Data/Files/pic.png","asset_id":"pic","native":{"payload":{"unrelated":1}}}]}],
            })))?;
        }
        let out = export(&mut doc)?;
        assert_eq!(out.query("SELECT * FROM topic t JOIN (SELECT topic_id FROM message WHERE role='root') r ON t.id=r.topic_id", &[])?.len(), 2);
        let messages = out.query("SELECT m.id,m.data FROM message m JOIN topic t ON t.active_node_id=m.id AND t.id=m.topic_id", &[])?;
        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0]["id"], messages[1]["id"]);
        assert!(!messages[0]["data"].as_str().unwrap().contains("unrelated"));
        assert_eq!(out.query("SELECT * FROM chat_message_file_ref WHERE file_entry_id='pic'", &[])?.len(), 2);
        assert_eq!(read_chats(&out)?.of("message").count(), 2);
        Ok(())
    }
}
