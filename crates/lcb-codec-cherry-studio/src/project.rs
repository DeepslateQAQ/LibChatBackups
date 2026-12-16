//! Cross-client projection happens before merge. Resolve permissions and
//! identities only against the source, never against a similarly named account
//! in a destination backup. Native-only tables are deliberately not importable
//! by coincidental kind/column names.
use crate::{files, invalid, stable_id, text, ID};
use lcb_core::{ensure_assistant, project_domains, resolve_models, Diagnostic, Document, Entity, Error, WriteOptions};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

const PORTABLE: &[&str] = &[
    "conversation", "message", "revision_group", "asset", "artifact", "assistant", "model",
    "provider", "mcp_server", "preference", "usage_event", "translation_history", "translate_language",
    "knowledge_base", "document", "prompt", "prompt_binding", "workspace",
    "painting", "painting_file_ref",
];

#[derive(Default)]
struct Losses(BTreeMap<(&'static str, &'static str), usize>);
impl Losses {
    fn add(&mut self, kind: &'static str, detail: &'static str) {
        *self.0.entry((kind, detail)).or_default() += 1;
    }

    fn add_count(&mut self, kind: &'static str, detail: &'static str, count: usize) {
        if count != 0 { *self.0.entry((kind, detail)).or_default() += count; }
    }
    fn report(self, doc: &mut Document) {
        for ((kind, detail), count) in self.0 {
            doc.diagnostics.push(Diagnostic::loss("unsupported_data", kind, detail).counted(count));
        }
    }
}

fn items(v: &Value) -> &[Value] { v.as_array().map_or(&[], Vec::as_slice) }

fn selected(data: &Value, fields: &[&str]) -> Value {
    let mut out = json!({});
    for &field in fields {
        if let Some(value) = data.get(field) { out[field] = value.clone(); }
    }
    out
}

fn uuid(id: &str, kind: &str, version: u8) -> String {
    if id.len() == 36 && Uuid::parse_str(id).is_ok_and(|n| n.get_version_num() == usize::from(version)) { return id.into(); }
    let mut bytes = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("urn:libchatbackups:cherry-studio/{kind}/{id}").as_bytes()).into_bytes();
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    Uuid::from_bytes(bytes).to_string()
}

fn group_chats(doc: &mut Document, losses: &mut Losses) -> Result<(), Error> {
    let groups: HashSet<_> = doc.of("group_chat").filter_map(|e| text(&e.data, "conversation_id").map(str::to_owned)).collect();
    let names: HashMap<_, _> = doc.of("assistant").filter_map(|e| Some((e.id.clone(), text(&e.data, "name")?.to_owned()))).collect();
    for e in &mut doc.entities {
        let d = &mut e.data;
        if e.kind == "conversation" {
            if groups.contains(&e.id) || d["group_chat_id"].is_string() || d["extras"]["groupChat.id"].is_string()
                || matches!(text(d, "conversation_kind"), Some("group" | "groupChat")) {
                d["group_chat_id"] = Value::Null;
                d["conversation_kind"] = "normal".into();
                d["assistant_id"] = Value::Null;
                losses.add("group_chat", "Group conversations became ordinary topics without speaker permissions.");
            }
            if d["extras"].as_object().is_some_and(|o| !o.is_empty()) || !items(&d["mcp_ids"]).is_empty() {
                losses.add("conversation", "Conversation-specific instructions and tool settings were omitted.");
            }
            if let Some(fields) = d.as_object_mut() { fields.remove("extras"); }
        } else if e.kind == "message" && d["role"] == "assistant" {
            if let Some(id) = text(d, "speaker_id") {
                let speaker = names.get(id).map(String::as_str).unwrap_or(id);
                let quote = json!({"kind":"text", "text":format!("> **{speaker}**:\n")});
                d["parts"].as_array_mut().ok_or_else(invalid)?.insert(0, quote);
                losses.add("group_chat", "Speaker identities were retained as quoted names.");
            }
        }
    }
    Ok(())
}

fn provider(e: &mut Entity, losses: &mut Losses, exclude: bool) -> bool {
    let d = &e.data;
    let raw = &d["native"];
    let kind = text(d, "type").unwrap_or("openai").to_ascii_lowercase();
    let endpoint = match kind.as_str() {
        "openai" | "openai-compatible" | "openai_compatible" | "openai-chat-completions" if raw["useResponseApi"] != true => "openai-chat-completions",
        "openai" | "openai-compatible" | "openai_compatible" | "openai-response" | "openai-responses" => "openai-responses",
        "claude" | "anthropic" | "anthropic-messages" => "anthropic-messages",
        "gemini" | "google" | "google-generative-ai" | "google-generativeai" => "gemini-generate-content",
        _ => return false,
    };
    if raw["vertexAI"] == true || raw["useServiceAccount"] == true || !raw["oauthProvider"].is_null()
        || !raw["credential"].is_null() || !raw["oauthCredentials"].is_null()
        || ["authType", "authKind"].iter().any(|key| text(raw, key).is_some_and(|s| !matches!(s, "apiKey" | "api_key" | "apikey" | "none"))) {
        return false;
    }
    let mut next = selected(d, &["name", "enable", "base_url", "api_key"]);
    next["type"] = endpoint.into();
    if text(&next, "name").is_none() { next["name"] = e.id.clone().into(); }
    let keys = items(&raw["apiKeys"]);
    if raw["multiKeyEnabled"] == true {
        let mut entries = Vec::new();
        for (i, item) in keys.iter().enumerate() {
            let Some(key) = item.as_str().or_else(|| text(item, "key")).or_else(|| text(item, "apiKey")).filter(|s| !s.trim().is_empty()) else { return false };
            entries.push(json!({"id":stable_id("key", &format!("{}/{i}", e.id)), "key":key,
                "isEnabled":item["enabled"] != false && item["isEnabled"] != false}));
        }
        if entries.is_empty() { return false; }
        next["api_key"] = entries.iter().find(|k| k["isEnabled"] == true).map(|k| k["key"].clone()).unwrap_or_default();
        next["api_keys"] = entries.into();
        losses.add("provider", "Key rotation policies cannot be reproduced by Cherry Studio.");
    } else if !keys.is_empty() && !exclude {
        losses.add("provider", "Inactive alternative API keys were omitted.");
    }
    if ["customHeaders", "customBodies", "customBody"].iter().any(|&key| !items(&raw[key]).is_empty()) {
        losses.add("provider", "Custom provider request overrides were omitted.");
    }
    e.data = next;
    true
}

fn model_preference(name: &str) -> Option<&'static str> {
    Some(match name {
        "chatModelId" | "selected_model_v1" => "chat.default_model_id",
        "translateModeId" | "translateModelId" | "translate_model_v1" => "feature.translate.model_id",
        "compressModelId" | "compress_model_v1" => "chat.context_settings.compress.model_id",
        "imageGenerationModelId" | "image_model_v1" => "feature.paintings.default_model_id",
        _ => return None,
    })
}

fn preference(e: &mut Entity, models: &HashMap<String, String>) -> bool {
    let value = &e.data["value"];
    let (key, value) = if let Some(key) = model_preference(&e.id) {
        let value = match value {
            Value::String(id) if models.contains_key(id) => models[id].clone().into(),
            Value::Object(_) => match text(value, "provider_id").zip(text(value, "model_id")) {
                Some((p, m)) => format!("{p}::{m}").into(),
                None => Value::Null,
            },
            _ => value.clone(),
        };
        (key, value)
    } else {
        match e.id.as_str() {
            "theme_mode" | "themeMode" | "theme_mode_v1" | "ui.theme_mode" => {
                let Some(mode) = value.as_str() else { return false };
                let mode = mode.to_ascii_lowercase();
                if !matches!(mode.as_str(), "system" | "light" | "dark") { return false; }
                ("ui.theme_mode", mode.into())
            }
            "language" | "locale" | "app.language" if value.is_string() => ("app.language", value.clone()),
            "translateTargetLanguage" | "translate_target_lang_v1" if value.is_string() => ("feature.translate.page.target_language", value.clone()),
            _ => return false,
        }
    };
    e.id = key.into();
    e.data = json!({"key":key,"scope":"default","value":value});
    true
}

fn pairs(input: &Value) -> Value {
    if input.is_object() { return input.clone(); }
    let mut result = json!({});
    for pair in items(input) {
        if let Some(key) = text(pair, "key").or_else(|| text(pair, "name")) {
            if pair["value"].is_string() { result[key] = pair["value"].clone(); }
        }
    }
    result
}

fn mcp(e: &mut Entity, losses: &mut Losses) -> bool {
    let d = &e.data;
    let transport = match text(d, "transport").unwrap_or_default().to_ascii_lowercase().as_str() {
        "sse" => "sse", "stdio" => "stdio", "streamable_http" | "streamablehttp" | "http" => "streamableHttp",
        _ => return false,
    };
    if d["enable"] == true || !items(&d["tools"]).is_empty() || d["native"]["oauth"].is_object() {
        losses.add("mcp_server", "Tool definitions were imported disabled without prior grants or approvals.");
    }
    let mut next = selected(d, &["name", "command", "url", "args"]);
    next["transport"] = transport.into();
    next["enable"] = false.into();
    next["is_trusted"] = false.into();
    next["env"] = pairs(&d["env"]);
    next["headers"] = pairs(&d["headers"]);
    if text(&next, "name").is_none() { next["name"] = e.id.clone().into(); }
    e.data = next;
    true
}

fn accounts(doc: &mut Document, losses: &mut Losses, options: &WriteOptions) {
    let mut providers = HashSet::new();
    let mut servers = HashSet::new();
    doc.entities.retain_mut(|e| match e.kind.as_str() {
        "provider" => {
            if provider(e, losses, options.exclude_credentials) { providers.insert(e.id.clone()); true }
            else { losses.add("provider", "An incompatible provider or authentication method was omitted."); false }
        }
        "mcp_server" => {
            if mcp(e, losses) { servers.insert(e.id.clone()); true }
            else { losses.add("mcp_server", "An unsupported server transport was omitted."); false }
        }
        _ => true,
    });
    doc.entities.retain_mut(|e| {
        if e.kind != "model" { return true; }
        let d = &e.data;
        let Some((p, logical)) = text(d, "provider_id").zip(text(d, "model_id")).filter(|(p, _)| providers.contains(*p)) else {
            losses.add("model", "A model without a compatible provider was omitted.");
            return false;
        };
        if text(d, "api_model_id").is_some_and(|s| s != logical) {
            losses.add("model", "Cherry Studio cannot preserve a separate request model alias.");
        }
        let mut next = selected(d, &["provider_id", "model_id", "api_model_id", "name", "context_length", "enable"]);
        for field in ["abilities", "input", "output"] {
            if d[field].is_array() {
                let values: Vec<_> = items(&d[field]).iter().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect();
                next[field] = json!(values);
            }
        }
        if text(&next, "name").is_none() { next["name"] = logical.into(); }
        if p.contains("::") { losses.add("model", "A reserved provider separator prevented a model binding."); return false; }
        e.data = next;
        true
    });
    resolve_models(doc);
    let mut models = HashMap::new();
    for e in doc.entities.iter_mut().filter(|e| e.kind == "model") {
        let id = format!("{}::{}", e.data["provider_id"].as_str().unwrap_or_default(), e.data["model_id"].as_str().unwrap_or_default());
        models.insert(std::mem::replace(&mut e.id, id.clone()), id);
    }
    doc.entities.retain_mut(|e| {
        if e.kind != "preference" || preference(e, &models) { return true; }
        if !e.data["value"].is_null() && !matches!(e.id.as_str(), "version" | "launchCount" | "settingsVersion") {
            losses.add("preference", "A source preference has no equivalent Cherry Studio key.");
        }
        false
    });
    let mut assistants = HashMap::new();
    for e in doc.entities.iter_mut().filter(|e| e.kind == "assistant") {
        let d = &e.data;
        let mut next = selected(d, &["name", "system_prompt", "provider_id", "model_id", "temperature", "top_p", "max_tokens", "stream_output", "search_enabled", "avatar_asset_id"]);
        if text(&next, "name").is_none() { next["name"] = doc.format.clone().into(); }
        let ids: Vec<_> = items(&d["mcp_ids"]).iter().filter_map(Value::as_str).filter(|id| servers.contains(*id)).collect();
        if !ids.is_empty() { next["mcp_ids"] = json!(ids); }
        if ids.len() != items(&d["mcp_ids"]).len() || ["tools", "skill_ids", "world_book_ids", "instruction_ids", "subagent_ids"].iter().any(|&key| !items(&d[key]).is_empty())
            || text(d, "workspace_id").is_some() || d["enable"] == true || d["use_global"] == true || d["native"]["enableProactiveCare"] == true {
            losses.add("assistant", "Memory, workspace, automation and tool privileges are not transferable.");
        }
        if text(d, "message_template").is_some() || !items(&d["native"]["presetMessages"]).is_empty() || !d["background"].is_null() {
            losses.add("assistant", "Assistant templates, preset messages or backgrounds cannot be represented.");
        }
        e.data = next;
        let id = uuid(&e.id, "assistant", 4);
        assistants.insert(std::mem::replace(&mut e.id, id.clone()), id);
    }
    for e in &mut doc.entities {
        if let Some(id) = text(&e.data, "assistant_id").and_then(|id| assistants.get(id)) { e.data["assistant_id"] = id.clone().into(); }
        if e.kind == "message" {
            if let Some(id) = text(&e.data, "model_id").and_then(|id| models.get(id)) { e.data["model_id"] = id.clone().into(); }
        }
        // A prompt template created above still names the source assistant.
        if e.kind == "prompt_binding" && e.data["target_type"] == "assistant" {
            if let Some(id) = text(&e.data, "target_id").and_then(|id| assistants.get(id)) {
                e.data["target_id"] = id.clone().into();
            }
        }
    }
}

fn usage(e: &mut Entity, messages: &HashSet<String>, losses: &mut Losses) -> bool {
    let d = &e.data;
    let room = e.kind == "usage_record";
    let message = text(d, "message_id").filter(|id| messages.contains(*id));
    let invocation = text(d, "provider_id").zip(text(d, "model_id")).is_some();
    if !invocation && message.is_none() { return false; }
    let timestamp = d["created_ms"].as_i64().or_else(|| d["timestamp"].as_i64().map(|t| t.div_euclid(1000))).unwrap_or_default();
    let mut row = json!({"timestamp":timestamp, "request_id":stable_id("request", &e.id), "request_count":1,
        "record_kind":if invocation { "invocation" } else { "legacy-aggregate" },
        "modality":"language", "api_key_attribution":"unknown", "message_id":message,
        "provider_id":d["provider_id"],"model_id":d["model_id"],"model_name":d["model_name"],
        "input_tokens":d[if room { "prompt_tokens" } else { "input_tokens" }],
        "output_tokens":d[if room { "completion_tokens" } else { "output_tokens" }],
        "cache_read_tokens":d[if room { "cached_tokens" } else { "cache_read_tokens" }]});
    if message.is_some() { row["message_kind"] = "chat".into(); }
    if let Some(id) = text(d, "assistant_id") { row["assistant_id"] = id.into(); row["source_type"] = "assistant".into(); }
    for key in ["reasoning_tokens", "cache_write_tokens", "duration_ms", "ttft_ms"] {
        if d[key].as_i64().is_some_and(|n| n >= 0) { row[key] = d[key].clone(); }
    }
    if let (Some(micros), Some(currency @ ("USD" | "CNY"))) = (d["cost_micros"].as_u64(), text(d, "currency")) {
        row["cost"] = (micros as f64 / 1_000_000.0).into();
        row["cost_currency"] = currency.into();
        row["cost_source"] = "computed".into();
    }
    for key in ["input_tokens", "output_tokens", "cache_read_tokens"] {
        if !row[key].as_u64().is_some_and(|n| n <= i64::MAX as u64) { row[key] = Value::Null; }
    }
    losses.add("usage", "Token records were kept without all source request metadata or local calendar fields.");
    e.kind = "usage_event".into();
    e.id = stable_id("usage", &e.id);
    e.data = row;
    true
}

fn business(doc: &mut Document, losses: &mut Losses) {
    let conversations: HashSet<_> = doc.of("conversation").map(|e| e.id.clone()).collect();
    let messages: HashSet<_> = doc.of("message").map(|e| e.id.clone()).collect();
    let mut bases = HashMap::new();
    let mut new = Vec::new();
    // Creation-library files are only retained when a mapped painting row
    // still references them after projection.
    let creation_assets = creation_files(doc);
    for e in doc.entities.iter_mut().filter(|e| matches!(e.kind.as_str(), "project" | "knowledge_base")) {
        let id = uuid(&e.id, &e.kind, 4);
        let name = text(&e.data, "name").unwrap_or(&e.id);
        let mut row = selected(&e.data, &["created_ms", "updated_ms"]);
        row["name"] = name.into();
        row["status"] = "completed".into();
        row["chunk_size"] = 1024.into();
        row["chunk_overlap"] = 200.into();
        bases.insert((e.kind.clone(), e.id.clone()), id.clone());
        if e.kind == "project" { losses.add("project", "Projects became knowledge bases without active instructions, sharing or chat membership."); }
        e.kind = "knowledge_base".into();
        e.id = id;
        e.data = row;
    }
    if doc.entities.iter().any(|e| e.kind == "asset" && creation_assets.contains(&e.id)) {
        // The retained creation image leaves the source library and becomes a
        // managed attachment for its painting row.
        doc.scope.insert("files".into());
    }
    let mut languages = HashSet::new();
    let mut workspace_paths = HashSet::new();
    doc.entities.retain_mut(|e| {
        let d = &e.data;
        match e.kind.as_str() {
            "asset" => {
                let path = text(d, "entry").unwrap_or_default();
                let creation = ["workspaces/", "skills/", "media_creation/", "generations/"]
                    .iter().any(|root| path.starts_with(root));
                if creation && !creation_assets.contains(&e.id) {
                    losses.add("asset", "Workspace, skill or creation library files do not have equivalent managed locations.");
                    doc.assets.remove(&e.id);
                    return false;
                }
                let mut fields = selected(d, &["entry", "ext", "name", "mime", "size", "sha256", "created_ms", "updated_ms"]);
                if !doc.assets.contains_key(&e.id) {
                    // A declared attachment without bytes stays a metadata-only
                    // row. Never invent a digest or a negative size for it.
                    fields["size"] = non_negative(&d["size"]).into();
                    fields["native"]["metadata_only"] = true.into();
                }
                e.data = fields;
            }
            "document" => {
                let owner = text(d, "knowledge_base_id").map(|id| ("knowledge_base".to_owned(), id.to_owned()))
                    .or_else(|| text(d, "project_id").map(|id| ("project".to_owned(), id.to_owned())));
                let base = owner.as_ref().and_then(|k| bases.get(k));
                let ty = if d["content"].is_string() { "note" } else if text(d, "uri").is_some_and(|url| url.starts_with("https://") || url.starts_with("http://")) { "url" } else { "" };
                if base.is_none() || ty.is_empty() {
                    losses.add("document", "A source document has no text or compatible knowledge base.");
                    return false;
                }
                let mut row = selected(d, &["created_ms", "updated_ms", if ty == "note" { "content" } else { "uri" }]);
                row["name"] = text(d, "name").unwrap_or(&e.id).into();
                row["knowledge_base_id"] = base.cloned().into();
                row["type"] = ty.into();
                row["status"] = "idle".into();
                e.id = uuid(&e.id, "document", 7);
                e.data = row;
            }
            "artifact" => {
                if !text(d, "conversation_id").is_some_and(|id| conversations.contains(id)) || !text(d, "asset_id").is_some_and(|id| doc.assets.contains_key(id)) {
                    losses.add("artifact", "An artifact lacking a topic or managed file could not be linked.");
                    return false;
                }
                let mut row = selected(d, &["conversation_id", "asset_id", "created_ms", "updated_ms", "size"]);
                row["title"] = text(d, "title").or_else(|| text(d, "name")).unwrap_or(&e.id).into();
                if d["message_id"].is_string() || !d["payload"].is_null() { losses.add("artifact", "Artifacts retain a topic and file but not separate payloads or message-level links."); }
                e.data = row;
            }
            "usage_record" | "usage_event" => {
                if !usage(e, &messages, losses) { losses.add("usage", "A usage event lacks both a provider/model pair and a linked message."); return false; }
            }
            "translation_history" => {
                let mut row = selected(d, &["created_ms", "updated_ms", "translated_text", "source_text"]);
                if let Some(language) = text(d, "target_language") {
                    let code = language.to_ascii_lowercase();
                    if languages.insert(code.clone()) { new.push(Entity::new("translate_language", &code, json!({"value":language,"emoji":""}))); }
                    row["target_language"] = code.into();
                }
                if text(d, "model_id").is_some() { losses.add("translation_history", "Translations have no separate model binding in Cherry Studio."); }
                e.data = row;
            }
            "workspace" => {
                let path = text(d, "host_path").or_else(|| text(d, "root"));
                losses.add("workspace", "Device-specific workspace directories, execution permissions and shell settings were not transferred.");
                let Some(path) = path.filter(|path| path.starts_with('/') && workspace_paths.insert((*path).to_owned())) else { return false };
                e.data = json!({"name":text(d, "name").unwrap_or(&e.id), "host_path":path, "kind":"user"});
            }
            "quick_phrase" | "instruction" => {
                let Some(body) = text(d, "content").or_else(|| text(d, "prompt")) else { losses.add("prompt", "Empty prompts were omitted."); return false };
                let id = stable_id(&e.kind, &e.id);
                let owner = text(d, "assistant_id");
                if let Some(owner) = owner {
                    new.push(Entity::new("prompt_binding", stable_id("prompt_binding", &id), json!({"prompt_id":id,"target_type":"assistant","target_id":owner})));
                }
                if e.kind == "instruction" { losses.add("prompt", "Automatic instructions became manual prompt templates."); }
                e.data = json!({"title":text(d,"title").unwrap_or(&e.id), "content":body, "visibility":if owner.is_some() {"restricted"} else {"global"}});
                e.kind = "prompt".into();
                e.id = id;
            }
            // These are native-only shapes. Only our own mappings above can
            // create target rows or grants for another application's entities.
            "translate_language" | "prompt_binding" | "prompt" => { losses.add("settings", "Source-only settings structures were omitted."); return false; }
            _ => {}
        }
        true
    });
    creations(doc, losses);
    doc.entities.extend(new);
}

fn non_negative(value: &Value) -> i64 {
    value.as_i64().filter(|size| *size >= 0)
        .or_else(|| value.as_u64().map(|size| size.min(i64::MAX as u64) as i64))
        .unwrap_or_default()
}

fn decoded(value: &Value) -> Value {
    match value.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        None => value.clone(),
    }
}

fn millis(value: &Value) -> Option<i64> {
    value.as_i64().map(|micros| micros.div_euclid(1000))
}

fn image_creation(data: &Value, field: &str) -> bool {
    text(data, field).is_some_and(|mode| mode.eq_ignore_ascii_case("image"))
        && text(data, "provider_id").is_some() && data["prompt"].is_string()
}

fn add_files(ids: &mut HashSet<String>, data: &Value, keys: &[&str]) {
    for key in keys {
        match &data[*key] {
            Value::String(id) => { ids.insert(id.clone()); }
            values @ Value::Array(_) => for id in items(values).iter().filter_map(Value::as_str) {
                ids.insert(id.to_owned());
            },
            _ => {}
        }
    }
}

// Assets a representable painting still points at. Non-image or incomplete
// creation files, and workspace or skill files, keep their previous loss.
fn creation_files(doc: &Document) -> HashSet<String> {
    let mut ids = HashSet::new();
    let batches: HashSet<&str> = doc.of("generation_batch")
        .filter(|e| image_creation(&e.data, "mode"))
        .map(|e| e.id.as_str())
        .collect();
    for batch in doc.of("generation_batch").filter(|e| batches.contains(e.id.as_str())) {
        add_files(&mut ids, &batch.data, &["asset_ids"]);
    }
    for item in doc.of("generation_item") {
        if item.data["generation_batch_id"].as_str().is_some_and(|id| batches.contains(id)) {
            add_files(&mut ids, &item.data, &["asset_id", "related_asset_ids"]);
        }
    }
    let entries: HashMap<&str, &str> = doc.of("asset").filter_map(|asset| {
        Some((asset.data["entry"].as_str()?, asset.id.as_str()))
    }).collect();
    for record in doc.of("media_creation_record").filter(|e| image_creation(&e.data, "kind")) {
        if let Some(files) = record.data["file_refs"].as_object() {
            for value in files.values() {
                if let Some(id) = text(value, "asset_id").or_else(|| value.as_str()) {
                    ids.insert(id.to_owned());
                }
            }
        }
        // A source without the derived reference map still names the same
        // managed entries in its ordered inputs and outputs.
        for field in ["inputs", "outputs"] {
            let value = decoded(&record.data[field]);
            let list = value.as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(&value));
            for item in list {
                for path in [item.as_str(), text(item, "path"), text(item, "posterPath")].into_iter().flatten() {
                    if let Some(id) = entries.get(path) { ids.insert((*id).to_owned()); }
                }
            }
        }
    }
    ids
}

fn add_creation_refs(mapped: &mut Vec<Entity>, painting: &str, refs: Vec<(String, String)>, clock: i64) {
    let mut seen = HashSet::new();
    for (asset, role) in refs {
        if !seen.insert((asset.clone(), role.clone())) { continue; }
        let id = stable_id("painting_ref", &format!("{painting}/{asset}/{role}"));
        mapped.push(Entity::new("painting_file_ref", id, json!({
            "file_entry_id":asset, "source_id":painting, "role":role,
            "created_ms":clock, "updated_ms":clock,
        })));
    }
}

fn creation_refs(data: &Value, entries: &HashMap<String, String>, assets: &HashSet<String>, losses: &mut Losses) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    for (field, role) in [("inputs", "input"), ("outputs", "output")] {
        let value = decoded(&data[field]);
        if value.is_null() { continue; }
        let list = value.as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(&value));
        for item in list {
            let mut linked = None;
            for path in [item.as_str(), text(item, "path"), text(item, "posterPath")].into_iter().flatten() {
                let reference = &data["file_refs"][path];
                linked = text(reference, "asset_id").map(str::to_owned)
                    .or_else(|| reference.as_str().map(str::to_owned))
                    .or_else(|| entries.get(path).cloned());
                if linked.is_some() { break; }
            }
            match linked.filter(|id| assets.contains(id)) {
                Some(id) => refs.push((id, role.to_owned())),
                None => losses.add("media creation", "A creation file reference could not be associated with a managed image."),
            }
        }
    }
    refs
}

// Drift generations and Room media records are the only creation shapes a
// painting row can represent: one image prompt per row plus its input/output
// files. Topics, batches, nodes, parameters and run status are reported.
fn creations(doc: &mut Document, losses: &mut Losses) {
    let assets: HashSet<String> = doc.of("asset").map(|e| e.id.clone()).collect();
    let entries: HashMap<String, String> = doc.of("asset").filter_map(|e| {
        Some((text(&e.data, "entry")?.to_owned(), e.id.clone()))
    }).collect();
    let mut mapped = Vec::new();
    let mut outputs: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for entity in doc.entities.iter().filter(|e| e.kind == "generation_item") {
        let data = &entity.data;
        let Some(batch) = text(data, "generation_batch_id") else {
            losses.add("media creation", "A creation output without a generation batch was omitted.");
            continue;
        };
        let mut refs = Vec::new();
        if let Some(id) = text(data, "asset_id").filter(|id| assets.contains(*id)) {
            refs.push((id.to_owned(), "output".to_owned()));
        }
        for id in items(&data["related_asset_ids"]).iter().filter_map(Value::as_str)
            .filter(|id| assets.contains(*id))
        {
            refs.push((id.to_owned(), "output".to_owned()));
        }
        if refs.is_empty() {
            losses.add("media creation", "A creation output without a managed image file was omitted.");
        }
        outputs.entry(batch.to_owned()).or_default().extend(refs);
    }
    for entity in doc.entities.iter().filter(|e| e.kind == "generation_batch") {
        let data = &entity.data;
        if !text(data, "mode").is_some_and(|mode| mode.eq_ignore_ascii_case("image")) {
            losses.add("media creation", "Only image creations can be represented as Cherry Studio paintings.");
            continue;
        }
        let (Some(provider), Some(prompt)) = (text(data, "provider_id"), data["prompt"].as_str()) else {
            losses.add("media creation", "A creation without a provider or prompt cannot become a painting.");
            continue;
        };
        let created = millis(&data["created_at"]).or_else(|| data["created_ms"].as_i64()).unwrap_or_default();
        let updated = millis(&data["finished_at"]).unwrap_or(created).max(created);
        let id = stable_id("painting", &entity.id);
        mapped.push(Entity::new("painting", &id, json!({
            "provider_id":provider, "model_id":data["model_id"], "prompt":prompt,
            "created_ms":created, "updated_ms":updated,
        })));
        let mut refs: Vec<_> = items(&data["asset_ids"]).iter().filter_map(Value::as_str)
            .filter(|id| assets.contains(*id))
            .map(|id| (id.to_owned(), "input".to_owned()))
            .collect();
        refs.extend(outputs.remove(&entity.id).unwrap_or_default());
        add_creation_refs(&mut mapped, &id, refs, created);
        losses.add("media creation", "Creation topics, parameters and run status cannot be represented as Cherry Studio paintings.");
    }
    for entity in doc.entities.iter().filter(|e| e.kind == "media_creation_record") {
        let data = &entity.data;
        if !text(data, "kind").is_some_and(|kind| kind.eq_ignore_ascii_case("image")) {
            losses.add("media creation", "Only image creations can be represented as Cherry Studio paintings.");
            continue;
        }
        let (Some(provider), Some(prompt)) = (text(data, "provider_id"), data["prompt"].as_str()) else {
            losses.add("media creation", "A creation without a provider or prompt cannot become a painting.");
            continue;
        };
        let created = data["created_ms"].as_i64().unwrap_or_default();
        let updated = data["updated_ms"].as_i64().unwrap_or(created).max(created);
        let id = stable_id("painting", &entity.id);
        mapped.push(Entity::new("painting", &id, json!({
            "provider_id":provider, "model_id":data["model_id"], "prompt":prompt,
            "created_ms":created, "updated_ms":updated,
        })));
        let refs = creation_refs(data, &entries, &assets, losses);
        add_creation_refs(&mut mapped, &id, refs, created);
        losses.add("media creation", "Creation sessions, node selection, parameters and run status cannot be represented as Cherry Studio paintings.");
    }
    for refs in outputs.into_values() {
        if !refs.is_empty() {
            losses.add("media creation", "A creation output has no representable batch.");
        }
    }
    let mut topics = 0;
    let mut nodes = 0;
    for entity in &doc.entities {
        match entity.kind.as_str() {
            "generation_topic" | "media_creation_session" => topics += 1,
            "media_creation_node" => nodes += 1,
            _ => {}
        }
    }
    losses.add_count("media creation", "Creation topics and sessions cannot be represented as Cherry Studio paintings.", topics);
    losses.add_count("media creation", "Creation nodes and their selected record cannot be represented as Cherry Studio paintings.", nodes);
    doc.entities.retain(|e| !matches!(e.kind.as_str(),
        "generation_topic" | "generation_batch" | "generation_item"
        | "media_creation_session" | "media_creation_node" | "media_creation_record"));
    doc.entities.extend(mapped);
}

fn replace_ids(value: &mut Value, ids: &HashMap<String, String>) {
    match value {
        Value::String(id) => if let Some(new) = ids.get(id.as_str()) { *id = new.clone(); },
        Value::Array(items) => for item in items { replace_ids(item, ids); },
        Value::Object(fields) => for value in fields.values_mut() { replace_ids(value, ids); },
        _ => {}
    }
}

fn model_field(key: &str) -> bool {
    matches!(key, "model_id" | "chat_model_id" | "subagent_model_id"
        | "favoriteModels" | "favorite_models" | "pinned_models")
        || key.ends_with("_model_id") || key.ends_with("ModelId")
}

fn rewrite_model_refs(value: &mut Value, ids: &HashMap<String, String>) {
    match value {
        Value::Array(items) => for item in items { rewrite_model_refs(item, ids); },
        Value::Object(fields) => {
            for (key, child) in fields.iter_mut() {
                if matches!(key.as_str(), "native" | "raw" | "metadata" | "model_snapshot" | "input_json"
                    | "raw_payload" | "text" | "content" | "title" | "prompt" | "error" | "arguments" | "payload") { continue; }
                if model_field(key) { replace_ids(child, ids); }
                else if child.is_object() || child.is_array() { rewrite_model_refs(child, ids); }
            }
        }
        _ => {}
    }
}

fn preference_model(id: &str) -> bool {
    id.ends_with("model_id") || id.ends_with("_model") || id.ends_with("ModelId")
        || matches!(id, "favoriteModels" | "favorite_models" | "pinned_models" | "pinned_models_v1")
}

// A merge may rename a model row to a collision UUID before this codec sees
// it. Cherry keys `user_model` by `providerId::modelId`, so restore the
// canonical key after projection and merge, then carry its references along.
pub(super) fn remap_models(doc: &mut Document) -> Result<(), Error> {
    let mut groups: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for (index, entity) in doc.entities.iter().enumerate().filter(|(_, e)| e.kind == "model") {
        let (Some(provider), Some(model)) = (text(&entity.data, "provider_id"), text(&entity.data, "model_id")) else { continue };
        groups.entry(format!("{provider}::{model}")).or_default().push((index, entity.id.clone()));
    }
    let canonical: HashSet<String> = groups.keys().cloned().collect();
    let mut rekey = HashMap::new();
    let mut remove = HashSet::new();
    let mut collapsed = 0usize;
    for (desired, entries) in groups {
        let survivor = entries.iter().position(|(_, id)| id == &desired).unwrap_or(0);
        let (keep_index, keep_id) = entries[survivor].clone();
        if keep_id != desired {
            if !canonical.contains(&keep_id) { rekey.insert(keep_id.clone(), desired.clone()); }
            doc.entities[keep_index].id = desired.clone();
            doc.dirty.insert(("model".to_owned(), keep_id));
            doc.dirty.insert(("model".to_owned(), desired.clone()));
        }
        for (n, (index, id)) in entries.iter().enumerate() {
            if n == survivor { continue; }
            remove.insert(*index);
            if !canonical.contains(id) { rekey.insert(id.clone(), desired.clone()); }
            doc.dirty.insert(("model".to_owned(), id.clone()));
            if doc.entities[*index].data != doc.entities[keep_index].data { collapsed += 1; }
        }
    }
    if !remove.is_empty() {
        let mut index = 0usize;
        doc.entities.retain(|_| { let keep = !remove.contains(&index); index += 1; keep });
    }
    if collapsed != 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "model",
            "Models sharing a provider and logical ID were collapsed onto the canonical model key.").counted(collapsed));
    }
    if rekey.is_empty() { return Ok(()); }
    for entity in &mut doc.entities {
        rewrite_model_refs(&mut entity.data, &rekey);
        if entity.kind == "preference" && preference_model(&entity.id) {
            if let Some(value) = entity.data.get_mut("value") { replace_ids(value, &rekey); }
        }
    }
    Ok(())
}

pub(super) fn apply(doc: &mut Document, options: &WriteOptions) -> Result<(), Error> {
    if doc.format == ID {
        project_domains(doc, &crate::rows::kinds());
        return files::identify(doc);
    }
    let mut losses = Losses::default();
    group_chats(doc, &mut losses)?;
    business(doc, &mut losses);
    project_domains(doc, PORTABLE);
    ensure_assistant(doc);
    accounts(doc, &mut losses, options);
    files::identify(doc)?;
    // Only the projected preferences above may affect a target's settings.
    doc.native = json!({});
    losses.report(doc);
    Ok(())
}
