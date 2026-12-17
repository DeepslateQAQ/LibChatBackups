//! Historical Kelivo-family chat payloads.
//!
//! The legacy wire formats are deliberately kept here rather than folded into
//! the Drift reader.  JSON1 uses ordinal revision selections, JSON2 stores
//! actual version numbers, and JSONL2 is JSON2 split into two streamed tables.
//! This module translates both directions through the portable Document graph.

use lcb_core::{parse_ms, scoped_id, Diagnostic, Document, Entity, Error, Members, ParseOptions};
use lcb_storage::json_records;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use super::{chats, invalid};

const JSON: &str = "chats.json";
const META: &str = "chats_meta.json";
const CONVERSATIONS: &str = "conversations.jsonl";
const MESSAGES: &str = "messages.jsonl";
const DELETED: &str = "deleted.json";

const DELETED_KEYS: &[&str] = &[
    "conversation", "message", "assistant", "worldBook", "quickPhrase",
    "mcpServer", "memory", "groupChat", "workspaceFile",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialect {
    Ordinal,
    Actual,
    Unknown,
}

struct Slot {
    key: String,
    subgroup: Option<String>,
    speaker: Option<String>,
    members: Vec<usize>,
}

fn bad() -> Error {
    Error::new("input.invalid", "Invalid historical Kelivo chat payload")
}

fn ambiguous() -> Error {
    Error::new("format.ambiguous", "Historical revision selection has no unique meaning")
}

fn unsupported() -> Error {
    Error::new("format.unsupported_version", "Unsupported historical Kelivo chat version")
}

fn object<'a>(value: &'a Value) -> Result<&'a Map<String, Value>, Error> {
    value.as_object().ok_or_else(bad)
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    value.get(key).and_then(Value::as_array).map(Vec::as_slice).ok_or_else(bad)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn nonnegative_i64(value: &Value, default: i64) -> Result<i64, Error> {
    match value {
        Value::Null => Ok(default),
        Value::Number(n) => {
            let value = n.as_i64().ok_or_else(bad)?;
            if value < 0 { Err(bad()) } else { Ok(value) }
        }
        _ => Err(bad()),
    }
}

fn parse_version(value: &Value) -> Result<u32, Error> {
    match value {
        Value::Null => Ok(1),
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(unsupported),
        _ => Err(unsupported()),
    }
}

fn group_key(value: &Value) -> String {
    text(value, "groupId").filter(|s| !s.is_empty()).unwrap_or_else(|| text(value, "id").unwrap_or_default()).to_owned()
}

fn subgroup(value: &Value) -> Option<String> {
    text(value, "subgroupId").filter(|s| !s.is_empty()).map(str::to_owned)
}

fn speaker(value: &Value) -> Option<String> {
    text(value, "speakerAssistantId").filter(|s| !s.is_empty()).map(str::to_owned)
}

fn version(value: &Value) -> Result<i64, Error> {
    nonnegative_i64(value.get("version").unwrap_or(&Value::Null), 0)
}

fn selection_map(conversation: &Value) -> Result<HashMap<String, i64>, Error> {
    let mut result = HashMap::new();
    let Some(value) = conversation.get("versionSelections") else { return Ok(result) };
    let map = value.as_object().ok_or_else(bad)?;
    for (key, value) in map {
        result.insert(key.clone(), value.as_i64().filter(|&n| n >= 0).ok_or_else(bad)?);
    }
    Ok(result)
}

fn strong_actual_evidence(conversations: &[Value], messages: &[Value], groups: &[Value], members: &[Value]) -> bool {
    if !groups.is_empty() || !members.is_empty() { return true; }
    messages.iter().any(|message| {
        message.get("subgroupId").is_some_and(|v| !v.is_null())
            || message.get("speakerAssistantId").is_some_and(|v| !v.is_null())
            || message.get("isPreset").is_some_and(|v| v == true)
    }) || conversations.iter().any(|conversation| text(conversation, "conversationKind") == Some("group"))
}

/// Determine the producer dialect without treating an unidentifiable JSON1
/// stream as a Kelivo-only file.  The caller may subsequently select either
/// client explicitly; `shared` is the important result for that case.
pub(crate) fn detect(files: &Members) -> Result<Option<&'static str>, Error> {
    if files.contains_key(META) || files.contains_key(CONVERSATIONS) || files.contains_key(MESSAGES) {
        let Some(meta) = files.get(META) else { return Err(bad()); };
        let meta = meta.json()?;
        let map = object(&meta)?;
        if map.get("format_version").and_then(Value::as_u64) != Some(2) { return Err(unsupported()); }
        if !files.contains_key(CONVERSATIONS) || !files.contains_key(MESSAGES) { return Err(bad()); }
        if !map.get("tables").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v == "conversations") && a.iter().any(|v| v == "messages")) {
            return Err(bad());
        }
        return Ok(Some("cuplivo"));
    }
    let Some(blob) = files.get(JSON) else { return Ok(None); };
    let root = blob.json()?;
    let map = object(&root)?;
    let root_version = parse_version(map.get("version").unwrap_or(&Value::Null))?;
    if !matches!(root_version, 1 | 2) { return Err(unsupported()); }
    let conversations = array(&root, "conversations")?;
    let messages = array(&root, "messages")?;
    let groups = map.get("groupChats").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let members = map.get("groupMembers").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if root_version == 2 || strong_actual_evidence(conversations, messages, groups, members) { return Ok(Some("cuplivo")); }
    match selection_dialect(root_version, conversations, messages)? {
        Dialect::Ordinal => Ok(Some("kelivo")),
        Dialect::Actual => Ok(Some("cuplivo")),
        Dialect::Unknown => Ok(Some("shared")),
    }
}

fn selection_dialect(
    root_version: u32,
    conversations: &[Value],
    messages: &[Value],
) -> Result<Dialect, Error> {
    if root_version == 2 {
        return Ok(Dialect::Actual);
    }
    // Some producers list one representative per group. All revisions owned
    // by this conversation contribute evidence, including unlisted ones.
    let mut groups: HashMap<(&str, &str), Vec<i64>> = HashMap::new();
    for message in messages {
        let owner = text(message, "conversationId").ok_or_else(bad)?;
        let key = text(message, "groupId").filter(|s| !s.is_empty())
            .or_else(|| text(message, "id")).ok_or_else(bad)?;
        groups.entry((owner, key)).or_default().push(version(message)?);
    }
    for versions in groups.values_mut() {
        versions.sort_unstable();
    }
    let mut dialect = Dialect::Unknown;
    for conversation in conversations {
        let owner = text(conversation, "id").ok_or_else(bad)?;
        for (key, requested) in selection_map(conversation)? {
            let Some(versions) = groups.get(&(owner, key.as_str())) else { continue };
            let actual = versions.binary_search(&requested).is_ok();
            let ordinal = usize::try_from(requested).ok().and_then(|i| versions.get(i));
            let evidence = match (actual, ordinal) {
                (true, Some(&n)) if n != requested => return Ok(Dialect::Unknown),
                (true, None) => Dialect::Actual,
                (false, Some(_)) => Dialect::Ordinal,
                _ => continue,
            };
            if dialect != Dialect::Unknown && dialect != evidence { return Err(ambiguous()); }
            dialect = evidence;
        }
    }
    Ok(dialect)
}

fn asset_id(doc: &Document, uri: &str) -> Option<String> {
    let path = chats::managed_path(uri)?;
    doc.assets.contains_key(&path).then_some(path)
}

fn attachment(doc: &Document, kind: &str, uri: &str, name: Option<&str>, mime: Option<&str>) -> Value {
    let mut part = json!({"kind": kind, "uri": uri});
    if let Some(id) = asset_id(doc, uri) { part["asset_id"] = id.into(); }
    if let Some(name) = name { part["name"] = name.into(); }
    if let Some(mime) = mime { part["mime"] = mime.into(); }
    part
}

fn marker_parts(doc: &Document, content: &str) -> (String, Vec<Value>) {
    let mut text_out = String::new();
    let mut parts = Vec::new();
    let mut i = 0;
    let mut fence = false;
    while i < content.len() {
        if content[i..].starts_with("```") {
            fence = !fence;
            text_out.push_str("```");
            i += 3;
            continue;
        }
        if !fence && content[i..].starts_with('`') {
            if let Some(end) = content[i + 1..].find('`') {
                let end = i + 1 + end + 1;
                text_out.push_str(&content[i..end]);
                i = end;
                continue;
            }
        }
        let Some(open) = (!fence).then(|| content[i..].strip_prefix("[image:").or_else(|| content[i..].strip_prefix("[file:"))).flatten() else {
            if let Some(ch) = content[i..].chars().next() { text_out.push(ch); i += ch.len_utf8(); } else { break; }
            continue;
        };
        let image = content[i..].starts_with("[image:");
        let Some(close_rel) = open.find(']') else {
            text_out.push('['); i += 1; continue;
        };
        let body = &open[..close_rel];
        if body.is_empty() || body.contains('\n') {
            text_out.push('['); i += 1; continue;
        }
        if image {
            parts.push(attachment(doc, "image", body.trim(), None, None));
        } else {
            let bits: Vec<_> = body.split('|').collect();
            let uri = bits.first().map(|s| s.trim()).unwrap_or_default();
            let name = bits.get(1).filter(|s| !s.is_empty()).copied().unwrap_or_else(|| uri.rsplit('/').next().unwrap_or("file"));
            let mime = bits.get(2).filter(|s| !s.is_empty()).copied().unwrap_or("application/octet-stream");
            parts.push(attachment(doc, "file", uri, Some(name), Some(mime)));
        }
        i += if image { 7 + close_rel + 1 } else { 6 + close_rel + 1 };
    }
    (text_out, parts)
}

fn decode_part(doc: &Document, kind: &str, payload: &str) -> Value {
    match kind {
        "text" | "reasoning" => json!({"kind": kind, "text": payload, "native":{"legacy_kind":kind}}),
        "tool_call" => {
            let parsed = serde_json::from_str::<Value>(payload).unwrap_or_else(|_| json!({"raw":payload}));
            let mut part = json!({"kind":"tool", "native":{"legacy_kind":"tool_call"}, "output":[]});
            if let Some(id) = parsed.get("id").and_then(Value::as_str) { part["call_id"] = id.into(); }
            if let Some(name) = parsed.get("name").and_then(Value::as_str) { part["name"] = name.into(); }
            if let Some(arguments) = parsed.get("arguments") { part["input_json"] = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".into()).into(); }
            if let Some(metadata) = parsed.get("metadata") { part["metadata"] = metadata.clone(); }
            if let Some(status) = parsed.get("status") { part["status"] = status.clone(); }
            if let Some(content) = parsed.get("content") {
                let output = if let Some(text) = content.as_str() { json!([{"kind":"text","text":text}]) } else { json!([{"kind":"text","text":content.to_string()}]) };
                part["output"] = output;
            }
            if let Some(mut extra) = parsed.as_object().cloned() {
                for key in ["id", "name", "arguments", "content", "metadata", "status"] { extra.remove(key); }
                if !extra.is_empty() { part["native"]["extra"] = Value::Object(extra); }
            }
            part
        }
        "image" | "file" => {
            let parsed = serde_json::from_str::<Value>(payload).unwrap_or_else(|_| json!({"uri":payload}));
            let uri = parsed.get("uri").and_then(Value::as_str).unwrap_or(payload);
            let name = parsed.get("name").and_then(Value::as_str);
            let mime = parsed.get("mime").and_then(Value::as_str);
            let mut part = attachment(doc, kind, uri, name, mime);
            if let Some(unavailable) = parsed.get("unavailable") { part["unavailable"] = unavailable.clone(); }
            if let Some(asset) = parsed.get("assetId") {
                part["drift_asset_id"] = asset.clone();
                part["native"]["entry"] = part["asset_id"].clone();
            }
            if let Some(mut extra) = parsed.as_object().cloned() {
                for key in ["uri", "name", "mime", "assetId", "unavailable"] { extra.remove(key); }
                if !extra.is_empty() { part["native"]["extra"] = Value::Object(extra); }
            }
            part
        }
        _ => json!({"kind":"unknown", "raw_kind":kind, "raw_payload":payload, "native":{"origin_family":"kelivo"}}),
    }
}

fn apply_tool_events(parts: &mut Vec<Value>, events: &[Value]) {
    for event in events {
        let Some(obj) = event.as_object() else { continue; };
        let id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
        let existing = parts.iter_mut().find(|part| part["kind"] == "tool" && part["call_id"] == id);
        let output = obj.get("content").map(|value| {
            if let Some(text) = value.as_str() { json!([{"kind":"text", "text":text}]) }
            else { json!([{"kind":"text", "text":value.to_string()}]) }
        }).unwrap_or_else(|| json!([]));
        if let Some(part) = existing {
            if obj.contains_key("content") { part["output"] = output; }
            if let Some(metadata) = obj.get("metadata") { part["metadata"] = metadata.clone(); }
        } else {
            let mut part = json!({"kind":"tool", "call_id":id, "name":obj.get("name").cloned().unwrap_or_default(), "output":output});
            if let Some(arguments) = obj.get("arguments") { part["input_json"] = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".into()).into(); }
            if let Some(metadata) = obj.get("metadata") { part["metadata"] = metadata.clone(); }
            parts.push(part);
        }
    }
}

const NUMERIC_EXTRAS: [(&str, &str); 4] = [
    ("firstTokenMs", "timing.firstTokenMs"),
    ("reasoningTokens", "tokens.reasoning"),
    ("cacheWriteTokens", "tokens.cacheWrite"),
    ("requestCount", "tokens.requests"),
];

fn raw_message_data(doc: &Document, raw: &Value, conversation: &str, position: usize) -> Result<Entity, Error> {
    let id = text(raw, "id").filter(|s| !s.is_empty()).ok_or_else(bad)?;
    let role = text(raw, "role").filter(|s| !s.is_empty()).ok_or_else(bad)?;
    let source_conversation = text(raw, "conversationId").ok_or_else(bad)?;
    if source_conversation != conversation { return Err(bad()); }
    let created_raw = raw.get("timestamp").cloned().unwrap_or(Value::Null);
    let created_ms = parse_ms(&created_raw).ok_or_else(bad)?;
    let mut parts = Vec::new();
    if let Some(raw_parts) = raw.get("parts").filter(|parts| !parts.is_null()) {
        let entries = raw_parts.as_array().ok_or_else(bad)?;
        for entry in entries {
            let kind = text(entry, "kind").ok_or_else(bad)?;
            let payload = text(entry, "payload").ok_or_else(bad)?;
            parts.push(decode_part(doc, kind, payload));
        }
    } else {
        let content = text(raw, "content").ok_or_else(bad)?;
        let (text, attachments) = marker_parts(doc, content);
        parts.push(json!({"kind":"text", "text":text}));
        parts.extend(attachments);
    }
    if let Some(reasoning) = text(raw, "reasoningText").filter(|s| !s.is_empty()) {
        if !parts.iter().any(|part| part["kind"] == "reasoning") {
            parts.insert(0, json!({"kind":"reasoning", "text":reasoning}));
        }
    }
    if let Some(start) = raw.get("reasoningStartAt").and_then(parse_ms) {
        if let Some(first) = parts.iter_mut().find(|p| p["kind"] == "reasoning") { first["created_ms"] = start.into(); }
    }
    if let Some(end) = raw.get("reasoningFinishedAt").and_then(parse_ms) {
        if let Some(last) = parts.iter_mut().rfind(|p| p["kind"] == "reasoning") { last["finished_ms"] = end.into(); }
    }
    let usage = if raw.get("promptTokens").is_some_and(|v| !v.is_null()) || raw.get("completionTokens").is_some_and(|v| !v.is_null()) || raw.get("cachedTokens").is_some_and(|v| !v.is_null()) || raw.get("totalTokens").is_some_and(|v| !v.is_null()) {
        json!({"prompt":raw.get("promptTokens").cloned().unwrap_or(Value::Null), "completion":raw.get("completionTokens").cloned().unwrap_or(Value::Null), "cached":raw.get("cachedTokens").cloned().unwrap_or(Value::Null), "total":raw.get("totalTokens").cloned().unwrap_or(Value::Null)})
    } else { Value::Null };
    let mut data = json!({
        "conversation_id": conversation, "original_id": id, "position": position,
        "role": role, "parts": parts, "created_ms": created_ms, "created_raw": created_raw,
        "model_id": raw.get("modelId").cloned().unwrap_or(Value::Null), "provider_id": raw.get("providerId").cloned().unwrap_or(Value::Null),
        "usage": usage, "translation": raw.get("translation").cloned().unwrap_or(Value::Null),
        "reasoning_segments_json": raw.get("reasoningSegmentsJson").cloned().unwrap_or(Value::Null),
        "duration_ms": raw.get("durationMs").cloned().unwrap_or(Value::Null),
        "is_preset": raw.get("isPreset").cloned().unwrap_or(Value::Bool(false)),
        "version": version(raw)?, "group_id": raw.get("groupId").cloned().unwrap_or(Value::Null),
        "subgroup_id": subgroup(raw), "speaker_id": speaker(raw), "artifacts": [],
        "native": raw,
    });
    if let Some(finish) = raw.get("finishUsage").filter(|v| !v.is_null()) {
        if !finish.is_object() { return Err(bad()); }
        data["last_usage"] = chats::finish_usage(&mut json!({"tokens.finish":finish}));
    }
    // Dispatches can outnumber requests with reported usage, including zero-token replies.
    if let Some(requests) = raw["requestUsages"].as_array().filter(|items| !items.is_empty()) {
        data["extras"]["tokens.byRequest"] = Value::Array(requests.clone());
    }
    for (source, target) in NUMERIC_EXTRAS {
        if let Some(value) = raw.get(source).filter(|v| v.is_number()) { data["extras"][target] = value.clone(); }
    }
    Ok(Entity::new("message", scoped_id(conversation, id), data))
}

fn validate_conversations(conversations: &[Value]) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for conversation in conversations {
        let map = object(conversation)?;
        let id = text(conversation, "id").filter(|s| !s.is_empty()).ok_or_else(bad)?;
        if !seen.insert(id) { return Err(bad()); }
        if !map.get("title").is_some_and(Value::is_string) { return Err(bad()); }
        for key in ["createdAt", "updatedAt"] {
            if map.get(key).and_then(parse_ms).is_none() { return Err(bad()); }
        }
        if !array(conversation, "messageIds")?.iter().all(Value::is_string) { return Err(bad()); }
        selection_map(conversation)?;
        for key in ["mcpServerIds", "chatSuggestions"] {
            if map.get(key).is_some_and(|value| !value.as_array().is_some_and(|items| items.iter().all(Value::is_string))) { return Err(bad()); }
        }
        if map.get("truncateIndex").is_some_and(|v| v.as_i64().is_none_or(|n| n < -1)) { return Err(bad()); }
    }
    Ok(())
}

fn validate_messages(messages: &[Value]) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for message in messages {
        let id = text(message, "id").filter(|s| !s.is_empty()).ok_or_else(bad)?;
        if !seen.insert(id) { return Err(bad()); }
        if text(message, "role").is_none() || text(message, "conversationId").is_none() { return Err(bad()); }
        if message.get("timestamp").and_then(parse_ms).is_none() { return Err(bad()); }
        version(message)?;
        if let Some(parts) = message.get("parts").filter(|parts| !parts.is_null()) { if !parts.is_array() { return Err(bad()); } }
        else if !message.get("content").is_some_and(Value::is_string) { return Err(bad()); }
        if message.get("isPreset").is_some_and(|v| !v.is_boolean()) { return Err(bad()); }
        for key in ["totalTokens", "promptTokens", "completionTokens", "cachedTokens", "durationMs"] {
            if let Some(value) = message.get(key) { nonnegative_i64(value, 0)?; }
        }
        for key in ["groupId", "subgroupId", "speakerAssistantId", "modelId", "providerId"] {
            if message.get(key).is_some_and(|v| !v.is_null() && !v.is_string()) { return Err(bad()); }
        }
    }
    Ok(())
}

fn jsonl_meta(files: &Members) -> Result<Value, Error> {
    let value = files.get(META).ok_or_else(bad)?.json()?;
    let map = object(&value)?;
    if map.get("format_version").and_then(Value::as_u64) != Some(2) { return Err(unsupported()); }
    if !map.get("tables").and_then(Value::as_array).is_some_and(|items| items.iter().any(|v| v == "conversations") && items.iter().any(|v| v == "messages")) { return Err(bad()); }
    if map.get("zip_tables").and_then(Value::as_object).is_none_or(|z| z.get("conversations") != Some(&Value::String(CONVERSATIONS.into())) || z.get("messages") != Some(&Value::String(MESSAGES.into()))) { return Err(bad()); }
    if map.get("conversation_count").and_then(Value::as_u64).is_none() || map.get("message_count").and_then(Value::as_u64).is_none() { return Err(bad()); }
    Ok(value)
}

fn read_jsonl_records(files: &Members, entry: &str, wrapper: &str, root: &mut Value) -> Result<Vec<Value>, Error> {
    let blob = files.get(entry).ok_or_else(bad)?;
    let mut result = Vec::new();
    json_records(blob, true, |mut value| {
        let invalid = || lcb_storage::StorageError::new("input.invalid", "Invalid JSONL record");
        let map = value.as_object_mut().ok_or_else(invalid)?;
        let payload = map.remove(wrapper).filter(Value::is_object).ok_or_else(invalid)?;
        if wrapper == "message" {
            let id = text(&payload, "id").ok_or_else(invalid)?;
            for (field, table) in [("toolEvents", "toolEvents"), ("geminiSignature", "geminiThoughtSigs")] {
                if let Some(data) = map.remove(field).filter(|v| !v.is_null()) { root[table][id] = data; }
            }
        }
        result.push(payload);
        Ok(())
    })?;
    Ok(result)
}

fn add_group_entities(doc: &mut Document, root: &Value) -> Result<(), Error> {
    let groups = root.get("groupChats").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let members = root.get("groupMembers").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let mut grouped: HashMap<&str, Vec<&Value>> = HashMap::new();
    for member in members {
        let id = text(member, "groupChatId").ok_or_else(bad)?;
        grouped.entry(id).or_default().push(member);
    }
    let mut seen = HashSet::new();
    for group in groups {
        let id = text(group, "id").filter(|s| !s.is_empty()).ok_or_else(bad)?;
        let conv = text(group, "conversationId").ok_or_else(bad)?;
        if !seen.insert(id) { return Err(bad()); }
        let mut rows = grouped.remove(id).unwrap_or_default();
        rows.sort_by_key(|m| m["sortOrder"].as_i64().unwrap_or(0));
        let member_ids: Vec<_> = rows.iter().filter_map(|member| text(member, "assistantId")).collect();
        let Some(owner) = doc.entities.iter_mut().find(|e| e.kind == "conversation" && e.id == conv) else { return Err(bad()) };
        owner.data["conversation_kind"] = "group".into();
        owner.data["group_chat_id"] = id.into();
        // Settings preferences may already describe the same roster; the chat
        // shape adds the conversation and members instead of a second entity.
        if let Some(entity) = doc.entities.iter_mut().find(|entity| entity.kind == "group_chat" && entity.id == id) {
            if !entity.data["conversation_id"].is_string() { entity.data["conversation_id"] = conv.into(); }
            if entity.data["name"].is_null() { entity.data["name"] = group.get("title").cloned().unwrap_or(Value::Null); }
            entity.data["members"] = json!(rows);
            if !member_ids.is_empty() { entity.data["member_ids"] = json!(member_ids); }
        } else {
            doc.push(Entity::new("group_chat", id, json!({"conversation_id":conv, "name":group.get("title"),
                "members":rows, "member_ids":member_ids, "created_ms":group.get("createdAt").and_then(parse_ms),
                "updated_ms":group.get("updatedAt").and_then(parse_ms), "native":group})))?;
        }
        for (index, member) in rows.iter().enumerate() {
            let member_key = text(member, "memberKey").unwrap_or_else(|| text(member, "assistantId").unwrap_or("member"));
            let member_id = scoped_id(id, &format!("{member_key}:{index}"));
            if doc.find("group_member", &member_id).is_some() { continue; }
            doc.push(Entity::new("group_member", member_id, json!({"group_chat_id":id, "member_key":member_key, "assistant_id":member.get("assistantId"), "sort_order":member.get("sortOrder").and_then(Value::as_i64).unwrap_or(index as i64), "native":member})))?;
        }
    }
    if !grouped.is_empty() { return Err(bad()); }
    Ok(())
}

fn read_document(doc: &mut Document, root: Value, jsonl: bool, dialect: Dialect) -> Result<(), Error> {
    let map = object(&root)?;
    let root_version = parse_version(map.get("version").unwrap_or(&Value::Null))?;
    if !jsonl && !matches!(root_version, 1 | 2) { return Err(unsupported()); }
    let conversations = array(&root, "conversations")?;
    let messages = array(&root, "messages")?;
    validate_conversations(conversations)?;
    validate_messages(messages)?;
    let mut by_conversation: HashMap<&str, Vec<&Value>> = HashMap::new();
    let mut by_id = HashMap::new();
    for message in messages {
        by_conversation.entry(text(message, "conversationId").ok_or_else(bad)?).or_default().push(message);
        by_id.insert(text(message, "id").ok_or_else(bad)?, message);
    }
    for key in ["groupChats", "groupMembers"] {
        if map.get(key).is_some_and(|v| !v.is_null() && !v.is_array()) { return Err(bad()); }
    }
    let empty = Map::new();
    let tool_events = map.get("toolEvents").filter(|v| !v.is_null()).map(object).transpose()?.unwrap_or(&empty);
    let gemini = map.get("geminiThoughtSigs").filter(|v| !v.is_null()).map(object).transpose()?.unwrap_or(&empty);
    if tool_events.values().any(|v| !v.as_array().is_some_and(|events| events.iter().all(|e| e["name"].is_string())))
        || gemini.values().any(|v| !v.is_string()) { return Err(bad()); }
    for conversation in conversations {
        let cid = text(conversation, "id").ok_or_else(bad)?;
        let mut conv = json!({
            "title":text(conversation, "title").unwrap_or_default(),
            "created_ms":conversation.get("createdAt").and_then(parse_ms).ok_or_else(bad)?,
            "updated_ms":conversation.get("updatedAt").and_then(parse_ms).ok_or_else(bad)?,
            "created_raw":conversation.get("createdAt"), "updated_raw":conversation.get("updatedAt"),
            "is_pinned":conversation.get("isPinned").and_then(Value::as_bool).unwrap_or(false),
            "assistant_id":conversation.get("assistantId"),
            "mcp_ids":conversation.get("mcpServerIds").cloned().unwrap_or_else(|| json!([])),
            "summary":conversation.get("summary"), "last_summarized_count":conversation.get("lastSummarizedMessageCount"),
            "suggestions":conversation.get("chatSuggestions").cloned().unwrap_or_else(|| json!([])),
            "truncate_slot":null, "conversation_kind":conversation.get("conversationKind").cloned().unwrap_or_else(|| json!("normal")),
            "chat_model_provider":conversation.get("chatModelProvider"), "chat_model_id":conversation.get("chatModelId"),
            "injected_memory_hash":conversation.get("injectedMemoryHash"), "last_memory_extracted_order":conversation.get("lastMemoryExtractedOrder"),
            "extras":conversation.get("extras").cloned().unwrap_or_else(|| json!({})), "native":conversation,
            "active_node_id":null,
        });
        let trunc = conversation.get("truncateIndex").and_then(Value::as_i64).unwrap_or(-1);
        let mut raw_messages = by_conversation.remove(cid).unwrap_or_default();
        let mut ordered = Vec::with_capacity(raw_messages.len());
        let mut seen = HashSet::new();
        let mut missing = 0;
        for id in array(conversation, "messageIds")? {
            let id = id.as_str().ok_or_else(bad)?;
            if !seen.insert(id) { return Err(bad()); }
            let Some(&message) = by_id.get(id) else { missing += 1; continue };
            if message["conversationId"] != cid {
                return Err(Error::new("input.conflict", "A historical message belongs to another conversation"));
            }
            ordered.push(message);
        }
        // A full ID list determines display order. Cuplivo also stores a
        // representative per turn, in which case the message stream is authoritative.
        let complete_list = ordered.len() == raw_messages.len();
        if complete_list { raw_messages = ordered; }
        if missing > 0 {
            doc.diagnostics.push(Diagnostic::loss("selection_unavailable", "message reference",
                "Referenced historical messages were not supplied.").counted(missing));
            doc.diagnostics.push(Diagnostic::info("source_completeness_unknown", "message",
                "The historical transcript contains references to missing messages.").counted(missing));
        }
        if raw_messages.iter().any(|m| text(m, "speakerAssistantId").is_some_and(|s| !s.is_empty())) {
            conv["conversation_kind"] = "group".into();
        }
        let conv_index = doc.entities.len();
        doc.push(Entity::new("conversation", cid, conv))?;
        let start = doc.entities.len();
        for (position, raw) in raw_messages.iter().enumerate() {
            let mut entity = raw_message_data(doc, raw, cid, position)?;
            let mid = text(raw, "id").ok_or_else(bad)?;
            if let Some(events) = tool_events.get(mid).and_then(Value::as_array) {
                apply_tool_events(entity.data["parts"].as_array_mut().ok_or_else(bad)?, events);
            }
            if let Some(sig) = gemini.get(mid) {
                entity.data["artifacts"] = json!([{"kind":"gemini_thought_signature", "payload":sig}]);
            }
            doc.push(entity)?;
        }
        let choices = selection_map(conversation)?;
        let mut slots: Vec<Slot> = Vec::new();
        let mut slot_by_key: HashMap<(String, Option<String>, Option<String>), usize> = HashMap::new();
        for (position, raw) in raw_messages.iter().enumerate() {
            let lineage = (group_key(raw), subgroup(raw), speaker(raw));
            let index = if let Some(&index) = slot_by_key.get(&lineage) { index } else {
                let index = slots.len();
                slot_by_key.insert(lineage.clone(), index);
                slots.push(Slot { key:lineage.0, subgroup:lineage.1, speaker:lineage.2,
                    members:Vec::new() });
                index
            };
            slots[index].members.push(position);
        }
        // Resolve each stored selection across all parallel lineages that
        // share its group id, then map that choice onto each lineage.
        let mut by_group_id: HashMap<String, Vec<usize>> = HashMap::new();
        for slot in &slots {
            by_group_id.entry(slot.key.clone()).or_default().extend(slot.members.iter().copied());
        }
        let mut resolved = HashMap::new();
        for (key, &value) in &choices {
            let Some(mut ordered) = by_group_id.remove(key) else {
                if missing == 0 { return Err(Error::new("input.conflict", "A historical revision group is missing")); }
                continue;
            };
            ordered.sort_by_key(|&position| raw_messages[position]["version"].as_i64().unwrap_or(0));
            let actual: Vec<usize> = ordered.iter().copied()
                .filter(|&position| raw_messages[position]["version"].as_i64().unwrap_or(0) == value).collect();
            if actual.len() > 1 {
                doc.diagnostics.push(Diagnostic::loss("selection_unavailable", "revision_group",
                    "A historical revision selection matched multiple messages; the last one was retained."));
            }
            let ordinal = usize::try_from(value).ok().and_then(|index| ordered.get(index)).copied();
            let selected = match dialect {
                Dialect::Actual => actual.last().copied(),
                Dialect::Ordinal => ordinal,
                Dialect::Unknown => {
                    let actual = actual.last().copied();
                    if actual.is_some() && ordinal.is_some() && actual != ordinal { return Err(ambiguous()); }
                    actual.or(ordinal)
                }
            };
            if selected.is_none() {
                if missing == 0 { return Err(Error::new("input.conflict", "A historical revision selection does not identify an available message")); }
                doc.diagnostics.push(Diagnostic::loss("selection_unavailable", "revision_group",
                    "A selected historical revision is missing; the latest available revision was retained."));
            }
            resolved.insert(key.as_str(), selected.or_else(|| ordered.last().copied()).ok_or_else(bad)?);
        }
        let mut parent = Value::Null;
        for (position, slot) in slots.iter().enumerate() {
            let selected = resolved.get(slot.key.as_str()).copied().filter(|p| slot.members.contains(p));
            let latest = slot.members.iter().copied().max_by_key(|&p| raw_messages[p]["version"].as_i64().unwrap_or(0)).ok_or_else(bad)?;
            let chosen = selected.unwrap_or(latest);
            for &index in &slot.members {
                let data = &mut doc.entities[start + index].data;
                data["parent_id"] = parent.clone();
                data["position"] = position.into();
            }
            parent = doc.entities[start + chosen].id.clone().into();
            if slot.members.len() > 1 || selected.is_some() || slot.subgroup.is_some() || slot.speaker.is_some()
                || text(raw_messages[chosen], "groupId").is_some_and(|id| !id.is_empty()) {
                let ids: Vec<_> = slot.members.iter().map(|&i| &doc.entities[start + i].id).collect();
                let versions: Vec<_> = slot.members.iter().map(|&i| &doc.entities[start + i].data["version"]).collect();
                let group_id = scoped_id(cid, &format!("revision:{}:{}:{}", slot.key, slot.subgroup.as_deref().unwrap_or(""), slot.speaker.as_deref().unwrap_or("")));
                let data = json!({"conversation_id":cid, "position":position, "group_id":slot.key,
                    "subgroup_id":slot.subgroup, "speaker_id":slot.speaker, "message_ids":ids,
                    "version_numbers":versions, "selected_message_id":parent, "selection_explicit":selected.is_some()});
                doc.push(Entity::new("revision_group", group_id, data))?;
            }
        }
        let data = &mut doc.entities[conv_index].data;
        data["active_node_id"] = parent;
        if trunc >= 0 {
            let limit = usize::try_from(trunc).unwrap_or(usize::MAX);
            let boundary = if jsonl || (!complete_list && dialect == Dialect::Actual) { limit.min(slots.len()) }
                else { slots.iter().take_while(|slot| slot.members[0] < limit).count() };
            data["truncate_slot"] = boundary.into();
        }
    }
    if !by_conversation.is_empty() { return Err(bad()); }
    add_group_entities(doc, &root)?;
    Ok(())
}

pub(crate) fn read(doc: &mut Document, files: &Members, _options: &ParseOptions) -> Result<(), Error> {
    if let Some(deleted) = files.get(DELETED) {
        let ledger = deleted.json()?;
        if !object(&ledger)?.values().all(Value::is_array) { return Err(bad()); }
        doc.native["legacy_deleted"] = ledger;
    }
    let jsonl = files.contains_key(META);
    if jsonl {
        let meta = jsonl_meta(files)?;
        let mut root = json!({"version":2, "groupChats":meta["groupChats"], "groupMembers":meta["groupMembers"], "toolEvents":{}, "geminiThoughtSigs":{}});
        let conversations = read_jsonl_records(files, CONVERSATIONS, "conversation", &mut root)?;
        let messages = read_jsonl_records(files, MESSAGES, "message", &mut root)?;
        if meta["conversation_count"].as_u64() != Some(conversations.len() as u64) || meta["message_count"].as_u64() != Some(messages.len() as u64) { return Err(bad()); }
        root["conversations"] = Value::Array(conversations);
        root["messages"] = Value::Array(messages);
        doc.native["producer"] = "cuplivo".into();
        doc.native["legacy"] = json!({"container":"jsonl", "version":2});
        doc.native["format_version"] = 2.into();
        read_document(doc, root, true, Dialect::Actual)
    } else {
        let blob = files.get(JSON).ok_or_else(bad)?;
        let root = blob.json()?;
        let map = object(&root)?;
        let version = parse_version(map.get("version").unwrap_or(&Value::Null))?;
        let groups = map.get("groupChats").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let members = map.get("groupMembers").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let conversations = array(&root, "conversations")?;
        let messages = array(&root, "messages")?;
        let dialect = if version == 2 || strong_actual_evidence(conversations, messages, groups, members) { Dialect::Actual } else { selection_dialect(version, conversations, messages)? };
        match dialect {
            Dialect::Actual => doc.native["producer"] = "cuplivo".into(),
            Dialect::Ordinal => doc.native["producer"] = "kelivo".into(),
            Dialect::Unknown => {}
        }
        doc.native["legacy"] = json!({"container":"json", "version":version, "dialect":match dialect { Dialect::Ordinal => "ordinal", Dialect::Actual => "actual", Dialect::Unknown => "unknown" }});
        doc.native["format_version"] = version.into();
        read_document(doc, root, false, dialect)
    }
}

fn timestamp(data: &Value, field: &str, fallback: Option<i64>) -> Result<Value, Error> {
    let raw = &data[format!("{field}_raw")];
    let ms = data.get(format!("{field}_ms"));
    if raw.is_string() && ms.and_then(Value::as_i64).is_some_and(|v| parse_ms(raw) == Some(v)) { return Ok(raw.clone()); }
    let us = chats::micros(ms, &data[format!("{field}_us")])?.or(fallback).unwrap_or(0);
    let time = chrono::DateTime::<chrono::Utc>::from_timestamp_micros(us).ok_or_else(bad)?;
    Ok(time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true).into())
}

fn marker_path(uri: &str) -> Option<String> {
    if uri.starts_with("http://") || uri.starts_with("https://") || uri.starts_with("data:") {
        return Some(uri.to_owned());
    }
    chats::managed_path(uri).map(|entry| format!("/{entry}"))
}

fn wire_part(part: &Value, events: &mut Vec<Value>) -> Result<Value, Error> {
    let kind = part["kind"].as_str().unwrap_or("unknown");
    match kind {
        "text" | "reasoning" => Ok(json!({"kind":kind, "payload":part["text"].as_str().unwrap_or_default()})),
        "tool" => {
            let mut event = chats::encode_tool(part);
            if !event["id"].is_string() { event["id"] = "".into(); }
            if !event["name"].is_string() { event["name"] = "".into(); }
            if event["arguments"].is_null() { event["arguments"] = json!({}); }
            let payload = event.to_string();
            events.push(event);
            Ok(json!({"kind":"tool_call", "payload":payload}))
        }
        "image" | "file" => Ok(json!({"kind":kind, "payload":chats::encode_attachment(part)?.to_string()})),
        "unknown" => Ok(json!({"kind":part["raw_kind"], "payload":part["raw_payload"]})),
        _ => Err(bad()),
    }
}

fn message_wire(entity: &Entity, conv: &Entity, doc: &Document, target: &str, tool_events: &mut Map<String, Value>, signatures: &mut Map<String, Value>) -> Result<Value, Error> {
    let data = &entity.data;
    let raw_id = data["original_id"].as_str().unwrap_or(&entity.id).to_owned();
    let mut output = if doc.format == target && doc.native["legacy"]["container"] == "json" { data["native"].as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({})) } else { json!({}) };
    output["id"] = raw_id.clone().into();
    output["role"] = data["role"].as_str().unwrap_or("assistant").into();
    output["conversationId"] = conv.id.clone().into();
    output["timestamp"] = timestamp(data, "created", chats::micros(conv.data.get("created_ms"), &conv.data["created_us"])?)?;
    output["modelId"] = data.get("model_id").cloned().unwrap_or(Value::Null);
    output["providerId"] = data.get("provider_id").cloned().unwrap_or(Value::Null);
    output["totalTokens"] = data["usage"]["total"].clone();
    output["promptTokens"] = data["usage"]["prompt"].clone();
    output["completionTokens"] = data["usage"]["completion"].clone();
    output["cachedTokens"] = data["usage"]["cached"].clone();
    output["isStreaming"] = false.into();
    output["translation"] = data.get("translation").cloned().unwrap_or(Value::Null);
    output["reasoningSegmentsJson"] = data.get("reasoning_segments_json").cloned().unwrap_or(Value::Null);
    output["groupId"] = data.get("group_id").cloned().unwrap_or_else(|| Value::String(raw_id.clone()));
    output["version"] = data["version"].as_i64().unwrap_or(0).into();
    if target == "cuplivo" {
        output["subgroupId"] = data.get("subgroup_id").cloned().unwrap_or(Value::Null);
        output["isPreset"] = data["is_preset"].as_bool().unwrap_or(false).into();
        output["speakerAssistantId"] = data.get("speaker_id").cloned().unwrap_or(Value::Null);
    } else if let Some(map) = output.as_object_mut() {
        // Kelivo JSON1 has no group speaker structure; projection moved the
        // speaker into the quoted text.
        for key in ["subgroupId", "speakerAssistantId", "isPreset", "conversationKind"] { map.remove(key); }
    }
    output["durationMs"] = data.get("duration_ms").cloned().unwrap_or(Value::Null);
    output["reasoningText"] = Value::Null;
    output["reasoningStartAt"] = Value::Null;
    output["reasoningFinishedAt"] = Value::Null;
    let mut content = Vec::new();
    let mut encoded_parts = Vec::new();
    let mut events = Vec::new();
    let parts = data["parts"].as_array().map(Vec::as_slice).unwrap_or_default();
    for part in parts {
        match part["kind"].as_str().unwrap_or("unknown") {
            "text" => content.push(part["text"].as_str().unwrap_or_default().to_owned()),
            "reasoning" => {
                let text = part["text"].as_str().unwrap_or_default().to_owned();
                if !text.is_empty() { output["reasoningText"] = if output["reasoningText"].is_null() { text.clone().into() } else { format!("{}\n\n{text}", output["reasoningText"].as_str().unwrap_or_default()).into() }; }
                if output["reasoningStartAt"].is_null() && (part["created_ms"].is_number() || part["created_us"].is_number()) {
                    output["reasoningStartAt"] = timestamp(part, "created", None)?;
                }
                if part["finished_ms"].is_number() || part["finished_us"].is_number() {
                    output["reasoningFinishedAt"] = timestamp(part, "finished", None)?;
                }
            }
            "image" | "file" | "video" | "audio" => {
                let uri = part["uri"].as_str().or_else(|| part["asset_id"].as_str().and_then(|id| doc.find("asset", id).and_then(|e| e.data["entry"].as_str()))).unwrap_or_default();
                let path = marker_path(uri);
                if let Some(path) = path { if part["kind"] == "image" { content.push(format!("[image:{path}]")); } else { content.push(format!("[file:{path}|{}|{}]", part["name"].as_str().unwrap_or("file"), part["mime"].as_str().unwrap_or("application/octet-stream"))); } }
            }
            _ => {}
        }
        encoded_parts.push(wire_part(part, &mut events)?);
    }
    output["parts"] = Value::Array(encoded_parts);
    output["content"] = content.join("\n\n").into();
    if !events.is_empty() { tool_events.insert(raw_id.clone(), Value::Array(events)); }
    if let Some(sig) = data["artifacts"][0]["payload"].as_str() { signatures.insert(raw_id, sig.into()); }
    if let Some(finish) = data.get("last_usage").filter(|v| v.is_object()) {
        output["finishUsage"] = chats::encode_finish(finish);
    } else if let Some(map) = output.as_object_mut() { map.remove("finishUsage"); }
    if let Some(requests) = data["extras"]["tokens.byRequest"].as_array().filter(|items| !items.is_empty()) {
        output["requestUsages"] = Value::Array(requests.clone());
    } else if let Some(map) = output.as_object_mut() { map.remove("requestUsages"); }
    for (target_key, source) in NUMERIC_EXTRAS {
        if let Some(value) = data["extras"].get(source).filter(|v| v.is_number()) { output[target_key] = value.clone(); }
        else if let Some(map) = output.as_object_mut() { map.remove(target_key); }
    }
    Ok(output)
}

fn tombstones(doc: &Document) -> Value {
    let mut output = Map::new();
    for &key in DELETED_KEYS { output.insert(key.into(), Value::Array(Vec::new())); }
    for entity in doc.of("tombstone") {
        let scope = entity.data["scope"].as_str().unwrap_or("message");
        let key = match scope { "conversation" => "conversation", "message" => "message", "assistant" => "assistant", "world_book" | "worldBook" => "worldBook", "quick_phrase" | "quickPhrase" => "quickPhrase", "mcp_server" | "mcpServer" => "mcpServer", "memory" | "memory_entry" => "memory", "group_chat" | "groupChat" => "groupChat", "workspace" | "workspace_file" | "workspaceFile" => "workspaceFile", _ => continue };
        if let Some(id) = entity.data["entity_id"].as_str() { output.get_mut(key).and_then(Value::as_array_mut).expect("static tombstone key").push(id.into()); }
    }
    Value::Object(output)
}

fn group_wire(group: &Entity, conversation: &Entity) -> (Value, Vec<Value>) {
    let mut output = group.data["native"].as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({}));
    output["id"] = group.id.clone().into();
    output["conversationId"] = conversation.id.clone().into();
    output["title"] = group.data["name"].clone();
    let members = group.data["members"].as_array().cloned().unwrap_or_else(|| {
        let mut rows = vec![json!({"groupChatId":group.id, "memberKey":"user", "assistantId":null, "sortOrder":0})];
        for (index, id) in group.data["member_ids"].as_array().into_iter().flatten().enumerate() {
            rows.push(json!({"groupChatId":group.id, "memberKey":id, "assistantId":id, "sortOrder":index+1}));
        }
        rows
    });
    (output, members)
}

pub(crate) fn write(doc: &Document, target: &str, _settings: &Value, files: &mut Members) -> Result<(), Error> {
    if !matches!(target, "kelivo" | "cuplivo") { return Err(invalid()); }
    let mut by_conversation: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for message in doc.of("message") {
        by_conversation.entry(text(&message.data, "conversation_id").ok_or_else(bad)?).or_default().push(message);
    }
    // linearize() places the group's members together in message_ids order.
    let mut groups = HashMap::new();
    for group in doc.of("revision_group") {
        let key = group.data["message_ids"][0].as_str().ok_or_else(bad)?;
        groups.insert(key, &group.data);
    }
    let mut conversations = Vec::new();
    let mut messages = Vec::new();
    let mut tool_events = Map::new();
    let mut signatures = Map::new();
    for conversation in doc.of("conversation") {
        let members = by_conversation.remove(conversation.id.as_str()).unwrap_or_default();
        let mut message_ids = Vec::new();
        let mut selections = Map::new();
        let trunc = conversation.data["truncate_slot"].as_u64();
        let mut truncate = -1;
        for (position, slot) in members.chunk_by(|a, b| a.data["position"] == b.data["position"]).enumerate() {
            if trunc == Some(position as u64) { truncate = message_ids.len() as i64; }
            let group = groups.get(slot[0].id.as_str()).copied();
            let selected = match group {
                Some(data) => slot.iter().position(|msg| data["selected_message_id"] == msg.id).ok_or_else(bad)?,
                None => 0,
            };
            let mut ordinal = 0;
            let version = |index: usize| group.map_or_else(|| slot[index].data["version"].as_i64().unwrap_or(0),
                |data| data["version_numbers"][index].as_i64().unwrap_or(0));
            let chosen = version(selected);
            let key = group.and_then(|d| text(d, "group_id")).or_else(|| text(&slot[0].data, "group_id"))
                .or_else(|| text(&slot[0].data, "original_id")).unwrap_or(&slot[0].id);
            for (index, message) in slot.iter().enumerate() {
                let mut wire = message_wire(message, conversation, doc, target, &mut tool_events, &mut signatures)?;
                let number = version(index);
                ordinal += i64::from(number < chosen);
                wire["groupId"] = key.into();
                wire["version"] = number.into();
                if target == "kelivo" || index == selected { message_ids.push(wire["id"].clone()); }
                messages.push(wire);
            }
            if let Some(data) = group {
                let explicit = data["selection_explicit"] != false;
                let non_default = ordinal + 1 < slot.len() as i64;
                if non_default || (explicit && (slot.len() > 1 || data["lineage_split"] == true
                    || (target == "cuplivo" && (data["subgroup_id"].is_string() || data["speaker_id"].is_string())))) {
                    selections.insert(key.to_owned(), Value::from(if target == "cuplivo" { chosen } else { ordinal }));
                }
            }
        }
        if trunc.is_some() && truncate < 0 { truncate = message_ids.len() as i64; }
        let mut output = if doc.format == target && doc.native["legacy"]["container"] == "json" { conversation.data["native"].as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({})) } else { json!({}) };
        output["id"] = conversation.id.clone().into();
        output["title"] = conversation.data["title"].clone();
        output["createdAt"] = timestamp(&conversation.data, "created", None)?;
        output["updatedAt"] = timestamp(&conversation.data, "updated", chats::micros(conversation.data.get("created_ms"), &conversation.data["created_us"])?)?;
        output["messageIds"] = Value::Array(message_ids);
        output["isPinned"] = conversation.data["is_pinned"].as_bool().unwrap_or(false).into();
        output["mcpServerIds"] = conversation.data.get("mcp_ids").cloned().filter(|value| !value.is_null()).unwrap_or_else(|| json!([]));
        output["assistantId"] = conversation.data.get("assistant_id").cloned().unwrap_or(Value::Null);
        output["truncateIndex"] = truncate.into();
        output["versionSelections"] = Value::Object(selections);
        output["summary"] = conversation.data.get("summary").cloned().unwrap_or(Value::Null);
        output["lastSummarizedMessageCount"] = conversation.data["last_summarized_count"].as_i64().unwrap_or(0).into();
        output["chatModelProvider"] = conversation.data["chat_model_provider"].clone();
        output["chatModelId"] = conversation.data["chat_model_id"].clone();
        output["injectedMemoryHash"] = conversation.data["injected_memory_hash"].clone();
        output["lastMemoryExtractedOrder"] = conversation.data["last_memory_extracted_order"].as_i64().unwrap_or(-1).into();
        output["chatSuggestions"] = conversation.data.get("suggestions").cloned().unwrap_or_else(|| json!([]));
        output["extras"] = conversation.data.get("extras").cloned().unwrap_or_else(|| json!({}));
        if target == "cuplivo" { output["conversationKind"] = conversation.data.get("conversation_kind").cloned().unwrap_or_else(|| json!("normal")); }
        conversations.push(output);
    }
    let mut root = json!({"version": if target == "cuplivo" {2} else {1}, "conversations":conversations, "messages":messages, "toolEvents":Value::Object(tool_events), "geminiThoughtSigs":Value::Object(signatures)});
    if target == "cuplivo" {
        let mut groups = Vec::new();
        let mut members = Vec::new();
        for group in doc.of("group_chat") {
            let owner = doc.of("conversation").find(|conv| group.data["conversation_id"] == conv.id || conv.data["extras"]["groupChat.id"] == group.id);
            if let Some(owner) = owner {
                let (wire, rows) = group_wire(group, owner);
                groups.push(wire);
                members.extend(rows);
            }
        }
        root["groupChats"] = Value::Array(groups);
        root["groupMembers"] = Value::Array(members);
        let ledger = if doc.of("tombstone").next().is_some() { tombstones(doc) }
            else { doc.native.get("legacy_deleted").cloned().unwrap_or_else(|| tombstones(doc)) };
        files.insert(DELETED.into(), lcb_core::Blob::from(serde_json::to_vec(&ledger)?));
    }
    files.insert(JSON.into(), lcb_core::Blob::from(serde_json::to_vec_pretty(&root)?));
    Ok(())
}

pub(crate) fn prepare(doc: &mut Document, target: &str) -> Result<(), Error> {
    if target != "kelivo" { return Ok(()); }
    // A sparse version can also be a valid ordinal for a different reply.
    // Keep JSON1 unambiguous when it is read again without a producer hint.
    let mut renumbered = 0;
    for group in doc.entities.iter_mut().filter(|e| e.kind == "revision_group") {
        let data = &mut group.data;
        let selected = array(data, "message_ids")?.iter().position(|id| id == &data["selected_message_id"]).ok_or_else(bad)?;
        let explicit = data["selection_explicit"] != false;
        let versions = data["version_numbers"].as_array_mut().ok_or_else(bad)?;
        let chosen = versions[selected].as_i64().ok_or_else(bad)?;
        let ordinal = versions.iter().filter(|n| n.as_i64().is_some_and(|v| v < chosen)).count();
        if chosen != ordinal as i64 && versions.iter().any(|n| n.as_i64() == Some(ordinal as i64))
            && (explicit || ordinal + 1 < versions.len()) {
            let mut order: Vec<_> = (0..versions.len()).collect();
            order.sort_by_key(|&i| versions[i].as_i64());
            for (rank, i) in order.into_iter().enumerate() { versions[i] = rank.into(); }
            renumbered += 1;
        }
    }
    if renumbered > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "revision numbers",
            "Sparse versions that conflicted with JSON1 selection ordinals were renumbered.").counted(renumbered));
    }
    let tombstones = doc.native["legacy_deleted"].as_object().map(|map| map.values().map(|v| v.as_array().map_or(0, Vec::len)).sum::<usize>()).unwrap_or(0);
    if tombstones > 0 { doc.diagnostics.push(Diagnostic::loss("unsupported_data", "tombstone", "Historical Kelivo JSON1 has no deletion ledger.").counted(tombstones)); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_usages_round_trip_through_drift_and_chat_message_json() {
        let requests = json!([
            {"promptTokens":0,"completionTokens":0,"totalTokens":0},
            {"promptTokens":6,"completionTokens":4,"totalTokens":10,"cachedTokens":2,
             "reasoningTokens":1,"cacheWriteTokens":3,"futureField":true}
        ]);
        let root = json!({
            "version":1,
            "conversations":[{"id":"c","title":"Chat","createdAt":1000,"updatedAt":2000,"messageIds":["a"]}],
            "messages":[{"id":"a","conversationId":"c","role":"assistant","timestamp":2000,"content":"ok",
                "requestUsages":requests,"requestCount":3,"finishUsage":{"totalTokens":10},
                "promptTokens":8,"completionTokens":5,"totalTokens":13,"cachedTokens":2,
                "reasoningTokens":1,"cacheWriteTokens":3}]
        });
        let mut doc = Document::new("kelivo");
        read_document(&mut doc, root, false, Dialect::Ordinal).unwrap();
        chats::project(&mut doc, "kelivo", false).unwrap();
        lcb_core::linearize(&mut doc).unwrap();
        let db = crate::schema::create("kelivo", 9).unwrap();
        chats::write(&doc, &db, "kelivo").unwrap();
        let mut restored = Document::new("kelivo");
        chats::read(&mut restored, &db).unwrap();
        let message = restored.of("message").next().unwrap();
        assert_eq!(message.data["extras"]["tokens.byRequest"], requests);
        assert_eq!(message.data["extras"]["tokens.requests"], 3);
        let conv = restored.of("conversation").next().unwrap();
        let wire = message_wire(message, conv, &restored, "kelivo", &mut Map::new(), &mut Map::new()).unwrap();
        assert_eq!(wire["requestUsages"], requests);
        assert_eq!(wire["requestCount"], 3);
        assert_eq!(wire["finishUsage"], json!({"totalTokens":10}));
        assert_eq!(wire["totalTokens"], 13);
        assert_eq!(wire["promptTokens"], 8);
        assert_eq!(wire["completionTokens"], 5);
        assert_eq!(wire["cachedTokens"], 2);
        assert_eq!(wire["reasoningTokens"], 1);
        assert_eq!(wire["cacheWriteTokens"], 3);
    }

    #[test]
    fn empty_request_usages_are_omitted_even_with_a_native_json_copy() {
        let mut doc = Document::new("kelivo");
        doc.native["legacy"]["container"] = "json".into();
        let conv = Entity::new("conversation", "c", json!({}));
        let raw = json!({"id":"a","conversationId":"c","role":"assistant","timestamp":2000,
            "content":"ok","requestUsages":[],"requestCount":0});
        let message = raw_message_data(&doc, &raw, "c", 0).unwrap();
        assert!(message.data["extras"].get("tokens.byRequest").is_none());
        let wire = message_wire(&message, &conv, &doc, "kelivo", &mut Map::new(), &mut Map::new()).unwrap();
        assert!(wire.get("requestUsages").is_none());
        assert_eq!(wire["requestCount"], 0);
        assert!(wire.get("finishUsage").is_none());
    }

    #[test]
    fn marker_parser_ignores_code_and_inline_literals() {
        let doc = Document::new("kelivo");
        let (text, parts) = marker_parts(&doc, "before [image:/upload/a.png] ` [file:x] `\n```\n[image:code]\n```");
        assert!(text.contains("[file:x]"));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["kind"], "image");
    }

    #[test]
    fn ordinal_and_actual_selection_are_distinct() {
        let messages = vec![
            json!({"id":"a0","conversationId":"c","groupId":"g","version":0}),
            json!({"id":"a2","conversationId":"c","groupId":"g","version":2}),
        ];
        let conversations = vec![json!({"id":"c","messageIds":["a0","a2"],"versionSelections":{"g":1}})];
        assert_eq!(selection_dialect(1, &conversations, &messages).unwrap(), Dialect::Ordinal);
    }
}
