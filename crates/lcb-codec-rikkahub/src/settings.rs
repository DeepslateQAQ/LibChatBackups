//! RikkaHub settings are one JSON object, not a copy of Android's preference store.
//! The graph owns the lists, model membership and scalar preferences. A native
//! row supplies only the fields that do not have a portable representation.
use crate::{invalid, room_id, FORMAT};
use lcb_core::{parse_ms, resolve_models, Diagnostic, Document, Entity, Error};
use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

const LISTS: &[(&str, &str)] = &[
    ("providers", "provider"), ("assistants", "assistant"), ("mcpServers", "mcp_server"),
    ("quickMessages", "quick_phrase"), ("modeInjections", "instruction"),
    ("assistantTags", "assistant_tag"), ("lorebooks", "world_book"),
    ("searchServices", "search_service"), ("ttsProviders", "speech_service"),
    ("asrProviders", "speech_service"),
];
const MODEL_KEYS: &[&str] = &[
    "chatModelId", "fastModelId", "titleModelId", "suggestionModelId", "memoryModelId",
    "imageGenerationModelId", "ocrModelId", "compressModelId", "translateModeId",
];
const AVATAR_IMAGE: &str = "me.rerere.rikkahub.data.model.Avatar.Image";
const AUTHORIZATION: &str = "Bearer {{apiKey}}";

fn fields(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "provider" => &[("type", "type"), ("name", "name"), ("enable", "enabled"),
            ("api_key", "apiKey"), ("base_url", "baseUrl")],
        "model" => &[("name", "displayName"), ("type", "type"), ("input", "inputModalities"),
            ("output", "outputModalities"), ("abilities", "abilities"), ("context_length", "contextLength")],
        "assistant" => &[("name", "name"), ("system_prompt", "systemPrompt"),
            ("enable", "enableMemory"), ("use_global", "useGlobalMemory"),
            ("allow_conversation_system_prompt", "allowConversationSystemPrompt"),
            ("temperature", "temperature"), ("top_p", "topP"), ("max_tokens", "maxTokens"),
            ("message_template", "messageTemplate"), ("stream_output", "streamOutput"),
            ("search_enabled", "enableWebSearch"), ("background", "background"),
            ("mcp_ids", "mcpServers"), ("workspace_id", "workspaceId"), ("skill_ids", "enabledSkills"),
            ("instruction_ids", "modeInjectionIds"), ("world_book_ids", "lorebookIds"),
            ("quick_phrase_ids", "quickMessageIds"), ("assistant_tag_ids", "tags")],
        "mcp_server" => &[("transport", "type"), ("url", "url")],
        "instruction" => &[("title", "name"), ("prompt", "content"), ("enable", "enabled")],
        "world_book" => &[("name", "name"), ("description", "description"),
            ("enable", "enabled"), ("entries", "entries")],
        "quick_phrase" => &[("title", "title"), ("content", "content")],
        "search_service" | "speech_service" => &[("name", "name"), ("api_key", "apiKey"),
            ("base_url", "baseUrl"), ("service_type", "type")],
        _ => &[("name", "name")],
    }
}

const MCP_FIELDS: &[(&str, &str)] = &[("name", "name"), ("enable", "enable"),
    ("headers", "headers"), ("tools", "tools")];

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn string(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn rows<'a>(root: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    match root.get(key) {
        None => Ok(&[]),
        Some(Value::Array(a)) if a.iter().all(Value::is_object) => Ok(a),
        _ => Err(invalid()),
    }
}

fn loss(report: &mut Vec<Diagnostic>, kind: &str, count: usize, detail: &str) {
    if count != 0 { report.push(Diagnostic::loss("unsupported_data", kind, detail).counted(count)); }
}

fn unresolved(report: &mut Vec<Diagnostic>, category: &str, count: usize) {
    if count != 0 {
        report.push(Diagnostic::loss("identity_reference_unresolved", category,
            "An absent or ambiguous active reference was cleared.").counted(count));
    }
}

fn migrated(report: &mut Vec<Diagnostic>, category: &str, count: usize) {
    if count != 0 {
        report.push(Diagnostic::info("historical_type_normalized", category,
            "Applied RikkaHub's native settings migration.").counted(count));
    }
}

fn model_id(provider: &str, logical: &str) -> String {
    let ns = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"rikkelivo-model");
    Uuid::new_v5(&ns, format!("{provider}:{logical}").as_bytes()).to_string()
}

pub(crate) fn model_uuid(e: &Entity) -> String {
    if e.id.len() == 36 && Uuid::parse_str(&e.id).is_ok() { return e.id.to_ascii_lowercase(); }
    model_id(&room_id("provider", text(&e.data, "provider_id")), text(&e.data, "model_id"))
}

fn identity(row: &Value, kind: &str, index: usize) -> Result<String, Error> {
    match row.get("id") {
        Some(id) => string(id).map(str::to_owned).ok_or_else(invalid),
        // Serialized default values can be absent. Reproduce the app's generated
        // IDs deterministically, including the owner for nested lists.
        None => Ok(room_id(kind, &format!("default:{index}"))),
    }
}

fn copy_fields(data: &mut Value, raw: &Value, mapping: &[(&str, &str)]) {
    for &(field, key) in mapping {
        if let Some(value) = raw.get(key) { data[field] = value.clone(); }
    }
}

fn unpack(kind: &str, raw: Value) -> Value {
    let mut data = json!({});
    copy_fields(&mut data, &raw, fields(kind));
    if kind == "assistant" {
        if let Some(url) = raw["avatar"].get("url") { data["avatar"] = url.clone(); }
        if let Some(tools) = raw["localTools"].as_array() {
            data["tools"] = tools.iter().filter_map(|t| t.as_str().or_else(|| t["type"].as_str()))
                .map(Value::from).collect();
        }
    } else if kind == "mcp_server" {
        if raw["commonOptions"].is_object() {
            copy_fields(&mut data, &raw["commonOptions"], MCP_FIELDS);
        } else {
            copy_fields(&mut data, &raw, MCP_FIELDS);
            if let Some(enabled) = raw.get("enabled") { data["enable"] = enabled.clone(); }
        }
    }
    data["native"] = raw;
    data
}

// Native migrations V1/V2 are deliberately limited to discriminators at their
// specified locations. Arbitrary tool payloads, metadata and prompt JSON are opaque.
fn migrate_parts(parts: &mut Value) -> usize {
    let Some(parts) = parts.as_array_mut() else { return 0 };
    let mut changes = 0;
    for part in parts {
        let name = text(part, "type");
        let short = name.strip_prefix("me.rerere.ai.ui.UIMessagePart.")
            .or_else(|| name.strip_prefix("UIMessagePart.")).unwrap_or(name);
        let replacement = match short {
            "Text" => Some("text"), "Image" => Some("image"), "Audio" => Some("audio"),
            "Video" => Some("video"), "Document" => Some("document"), "Search" => Some("search"),
            "Reasoning" => Some("reasoning"), "Tool" => Some("tool"), "ToolCall" => Some("tool_call"),
            "ToolResult" => Some("tool_result"), _ => None,
        };
        if let Some(kind) = replacement { part["type"] = kind.into(); changes += 1; }
        if let Some(output) = part.get_mut("output") { changes += migrate_parts(output); }
    }
    changes
}

fn migrate_assistant(raw: &mut Value, id: &str, extracted: &mut Vec<Value>, report: &mut Vec<Diagnostic>) -> Result<(), Error> {
    if let Some(presets) = raw.get_mut("presetMessages") {
        let mut n = 0;
        for preset in presets.as_array_mut().ok_or_else(invalid)? {
            if let Some(parts) = preset.get_mut("parts") { n += migrate_parts(parts); }
        }
        migrated(report, "assistant preset part", n);
    }
    let row = raw.as_object_mut().ok_or_else(invalid)?;
    if let Some(quick) = row.remove("quickMessages") {
        let Value::Array(quick) = quick else { return Err(invalid()) };
        let mut ids = Vec::with_capacity(quick.len());
        for (index, mut item) in quick.into_iter().enumerate() {
            if !item.is_object() { return Err(invalid()); }
            if string(&item["id"]).is_none() {
                item["id"] = room_id("quick-message", &format!("{id}:{index}")).into();
            }
            ids.push(item["id"].clone());
            extracted.push(item);
        }
        row.insert("quickMessageIds".into(), ids.into());
        migrated(report, "quick message", 1);
    }
    if let Some(flag) = row.remove("allowConversationPromptInjection") {
        if flag == true {
            row.insert("modeInjectionIds".into(), json!([]));
            row.insert("lorebookIds".into(), json!([]));
        }
        migrated(report, "assistant injection flag", 1);
    }
    Ok(())
}

fn quota(enabled: bool, path: &str, result: &str) -> Value {
    let url = if path.starts_with("http") { path.to_owned() } else { format!("{{{{baseUrl}}}}{path}") };
    json!({"enabled":enabled, "url":url, "resultPath":result,
        "headers":[{"name":"Authorization", "value":AUTHORIZATION}]})
}

fn migrate_quota(provider: &mut Value) -> usize {
    let Some(row) = provider.as_object_mut() else { return 0 };
    let mut count = 0;
    if let Some(Value::Object(old)) = row.remove("balanceOption") {
        if row.get("type").is_some_and(|v| v == "openai") && !row.contains_key("quotaQuery") {
            row.insert("quotaQuery".into(), quota(
                old.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                old.get("apiPath").and_then(Value::as_str).unwrap_or("/credits"),
                old.get("resultPath").and_then(Value::as_str).unwrap_or("data.total_usage")));
        }
        count += 1;
    }
    if let Some(models) = row.get_mut("models").and_then(Value::as_array_mut) {
        for model in models {
            if let Some(nested) = model.get_mut("providerOverwrite") { count += migrate_quota(nested); }
        }
    }
    count
}

fn read_provider(doc: &mut Document, mut provider: Value, id: String) -> Result<(), Error> {
    migrated(&mut doc.diagnostics, "provider quota", migrate_quota(&mut provider));
    let models = match provider.as_object_mut().ok_or_else(invalid)?.remove("models") {
        None => Vec::new(),
        Some(Value::Array(a)) => a,
        _ => return Err(invalid()),
    };
    doc.push(Entity::new("provider", &id, unpack("provider", provider)))?;
    // Room allows two independently configured models to use the same request
    // name. Their UUIDs, not the ambiguous request name, are their logical IDs.
    let mut counts = HashMap::new();
    for m in &models { *counts.entry(text(m, "modelId").to_owned()).or_insert(0usize) += 1; }
    for (index, m) in models.into_iter().enumerate() {
        if !m.is_object() { return Err(invalid()); }
        let mid = identity(&m, &format!("model:{id}"), index)?;
        let mut data = unpack("model", m);
        let request = text(&data["native"], "modelId").to_owned();
        data["provider_id"] = id.as_str().into();
        if request.is_empty() || counts[&request] > 1 {
            data["model_id"] = mid.as_str().into();
            if data["native"].get("modelId").is_some() { data["api_model_id"] = request.into(); }
        } else {
            data["model_id"] = request.into();
        }
        doc.push(Entity::new("model", mid, data))?;
    }
    Ok(())
}

pub(crate) fn decode(doc: &mut Document, settings: &Value) -> Result<(), Error> {
    let object = settings.as_object().ok_or_else(invalid)?;
    if settings["init"] == true { return Err(invalid()); }
    doc.scope.insert("settings".into());
    if !doc.native["settings"].is_object() { doc.native["settings"] = settings.clone(); }
    for (index, row) in rows(settings, "providers")?.iter().enumerate() {
        read_provider(doc, row.clone(), identity(row, "provider", index)?)?;
    }
    let mut extracted = Vec::new();
    let mut quick_ids = HashSet::new();
    for &(key, kind) in &LISTS[1..] {
        for (index, row) in rows(settings, key)?.iter().enumerate() {
            let id = identity(row, key, index)?;
            let mut raw = row.clone();
            if kind == "assistant" {
                migrate_assistant(&mut raw, &id, &mut extracted, &mut doc.diagnostics)?;
            } else if kind == "mcp_server" {
                let short = match text(&raw, "type") {
                    "me.rerere.rikkahub.data.mcp.McpServerConfig.SseTransportServer" => Some("sse"),
                    "me.rerere.rikkahub.data.mcp.McpServerConfig.StreamableHTTPServer" => Some("streamable_http"),
                    _ => None,
                };
                if let Some(short) = short {
                    raw["type"] = short.into();
                    migrated(&mut doc.diagnostics, "mcp server", 1);
                }
            }
            let mut data = unpack(kind, raw);
            match kind {
                "assistant" => {
                    if let Some(value) = row.get("chatModelId") {
                        if let Some(m) = value.as_str().and_then(|v| doc.find("model", v)) {
                            data["provider_id"] = m.data["provider_id"].clone();
                            data["model_id"] = m.data["model_id"].clone();
                        } else { data["model_id"] = value.clone(); }
                    }
                }
                "quick_phrase" => { quick_ids.insert(id.clone()); }
                "speech_service" => data["type"] = if key == "asrProviders" { "asr" } else { "tts" }.into(),
                _ => {}
            }
            doc.push(Entity::new(kind, id, data))?;
        }
    }
    for item in extracted {
        let id = string(&item["id"]).ok_or_else(invalid)?.to_owned();
        if quick_ids.insert(id.clone()) { doc.push(Entity::new("quick_phrase", id, unpack("quick_phrase", item)))?; }
    }
    for (key, value) in object {
        if LISTS.iter().any(|&(name, _)| key == name) { continue; }
        doc.push(Entity::new("preference", key, json!({"value":value})))?;
    }
    Ok(())
}

fn prompt(input: &str) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\{\{?)([a-zA-Z_]+)(\}\}?)").unwrap());
    VAR.replace_all(input, |c: &Captures<'_>| {
        if &c[1] == "{{" || &c[3] == "}}" { return c[0].to_owned(); }
        let key = match &c[2] {
            "assistant_name" => "char", "nickname" => "user",
            s @ ("user" | "char" | "cur_date" | "cur_time" | "cur_datetime" | "model_id" | "model_name"
                | "locale" | "timezone" | "system_version" | "device_info" | "battery_level") => s,
            _ => return c[0].to_owned(),
        };
        format!("{{{{{key}}}}}")
    }).into_owned()
}

fn credential(raw: &Value, report: &mut Vec<Diagnostic>) -> Value {
    if raw.is_null() { return Value::Null; }
    let expiry = parse_ms(&raw["expiresAt"]).filter(|&ms| ms > 0);
    if raw.get("requiresLogin").is_some_and(|v| v != false) || expiry.is_none()
        || string(&raw["accessToken"]).is_none() || string(&raw["refreshToken"]).is_none()
    {
        loss(report, "oauth credential", 1, "The source account needs login or lacks a refresh token or usable expiry; it remains signed out.");
        return Value::Null;
    }
    let mut out = json!({"accessToken":raw["accessToken"], "refreshToken":raw["refreshToken"], "expiresAt":expiry});
    for key in ["accountId", "email", "plan"] {
        if let Some(v) = raw[key].as_str() { out[key] = v.into(); }
    }
    let lost = ["sessionId", "deviceId", "organizationId", "organizationName"].iter()
        .filter(|&&key| string(&raw[key]).is_some()).count();
    loss(report, "oauth metadata", lost, "Device, organization or cache identities have no native account field.");
    out
}

fn pairs(input: &Value, report: &mut Vec<Diagnostic>) -> Value {
    let pairs: Vec<_> = items(input).iter().filter_map(|item| {
        let key = string(&item["name"]).or_else(|| string(&item["key"]))?;
        let value = item["value"].as_str()?;
        Some(json!({"name":key, "value":value}))
    }).collect();
    loss(report, "request parameters", items(input).len() - pairs.len(), "A request parameter has no native name/value representation.");
    pairs.into()
}

fn request_options(out: &mut Value, raw: &Value, report: &mut Vec<Diagnostic>) {
    if let Some(headers) = raw.get("customHeaders") { out["customHeaders"] = pairs(headers, report); }
    if let Some(body) = raw.get("customBody") {
        let fields: Vec<_> = items(body).iter().filter_map(|item| {
            let key = string(&item["key"]).or_else(|| string(&item["name"]))?;
            let value = item.get("value")?;
            Some(json!({"key":key, "value":value}))
        }).collect();
        loss(report, "request body", items(body).len() - fields.len(), "A custom request parameter had no key or value.");
        out["customBodies"] = fields.into();
    }
}

// Only copy protocol-specific fields on matched native types. In particular a
// service account, multi-key configuration or an unknown OAuth identity cannot
// silently fall through to the default OpenAI API-key provider.
fn provider_row(data: &Value, drift: bool, report: &mut Vec<Diagnostic>) -> Option<Value> {
    let raw = &data["native"];
    let oauth = if drift { string(&raw["oauthProvider"]) } else { None };
    let provider_type = text(data, "type").to_ascii_lowercase();
    let service = drift && (raw["vertexAI"] == true || raw["useServiceAccount"] == true
        || string(&raw["serviceAccountJson"]).is_some() || raw["serviceAccountJson"].is_object());
    let kind = match oauth {
        Some(name @ ("chatgpt" | "grok")) => name,
        Some(_) => return None,
        None => match provider_type.as_str() {
            "google" | "gemini" | "google-generative-ai" | "google-generativeai" => "google",
            "claude" | "anthropic" => "claude",
            "openai" | "openai-compatible" | "openai_compatible" | "openai-response" | "openai-responses" => "openai",
            "" if service => "google",
            "" => "openai",
            _ => return None,
        },
    };
    if drift && (!raw["oauthProvider"].is_null() && !raw["oauthProvider"].is_string()
        || raw["multiKeyEnabled"] == true || (!raw["oauthCredentials"].is_null() && oauth.is_none())
        || ["authType", "authKind"].iter().any(|&key| string(&raw[key]).is_some_and(|s|
            !matches!(s, "apiKey" | "api_key" | "apikey" | "none") && !(s == "oauth" && oauth.is_some()))))
    { return None; }
    let mut out = json!({"type":kind, "name":text(data,"name"), "enabled":data["enable"].as_bool().unwrap_or(true)});
    if drift {
        loss(report, "provider auth", items(&raw["apiKeys"]).len(), "Inactive alternate API keys were not migrated.");
        request_options(&mut out, raw, report);
    }
    if oauth.is_some() {
        if service { return None; }
        out["credential"] = credential(&raw["oauthCredentials"], report);
        return Some(out);
    }
    if service && kind != "google" { return None; }
    let mut key = text(data, "api_key");
    let keys = items(&data["api_keys"]);
    if !keys.is_empty() {
        let mut active = keys.iter().filter(|k| k["isEnabled"] != false && string(&k["key"]).is_some());
        let first = active.next();
        if active.next().is_some() { return None; }
        key = first.map_or("", |k| text(k, "key"));
        loss(report, "provider auth", keys.len() - usize::from(first.is_some()), "Inactive alternate API keys were not migrated.");
    }
    out["apiKey"] = key.into();
    if let Some(url) = string(&data["base_url"]) { out["baseUrl"] = url.into(); }
    if drift && (raw.get("balanceEnabled").is_some() || raw.get("balanceApiPath").is_some()) {
        out["quotaQuery"] = quota(raw["balanceEnabled"] == true,
            string(&raw["balanceApiPath"]).unwrap_or("/credits"),
            string(&raw["balanceResultPath"]).unwrap_or("data.total_usage"));
        if raw["balanceHeaders"].is_array() {
            out["quotaQuery"]["headers"] = pairs(&raw["balanceHeaders"], report);
        }
        if let Some(method) = string(&raw["balanceMethod"]) {
            let method = method.to_ascii_uppercase();
            if matches!(method.as_str(), "GET" | "POST") {
                out["quotaQuery"]["method"] = method.into();
            } else {
                out["quotaQuery"]["enabled"] = false.into();
                loss(report, "provider quota", 1, "An unsupported quota request method was disabled.");
            }
        }
        if let Some(body) = raw["balanceBody"].as_str() { out["quotaQuery"]["body"] = body.into(); }
    }
    match kind {
        "google" if service => {
            let parsed;
            let account = if let Some(s) = raw["serviceAccountJson"].as_str() {
                parsed = serde_json::from_str::<Value>(s).ok()?;
                &parsed
            } else { &raw["serviceAccountJson"] };
            if string(&account["type"]).is_some_and(|s| s != "service_account") { return None; }
            out["vertexAI"] = true.into();
            out["useServiceAccount"] = true.into();
            out["privateKey"] = string(&account["private_key"])?.into();
            out["serviceAccountEmail"] = string(&account["client_email"])?.into();
            out["projectId"] = string(&raw["projectId"]).or_else(|| string(&account["project_id"]))?.into();
            out["location"] = string(&raw["location"]).or_else(|| string(&account["location"])).unwrap_or("us-central1").into();
        }
        "claude" if drift => {
            out["promptCaching"] = (raw["claudePromptCachingEnabled"] == true).into();
            out["promptCacheTtl"] = if raw["claudePromptCachingTtl"] == "1h" { "1h" } else { "5m" }.into();
        }
        "openai" => {
            if drift {
                if let Some(path) = string(&raw["chatPath"]) { out["chatCompletionsPath"] = path.into(); }
                if let Some(path) = string(&raw["responsesPath"]) { out["responsesPath"] = path.into(); }
            }
            out["useResponseApi"] = ((drift && raw["useResponseApi"] == true)
                || matches!(provider_type.as_str(), "openai-response" | "openai-responses")).into();
        }
        _ => {}
    }
    Some(out)
}

fn model_row(data: &Value, drift: bool, report: &mut Vec<Diagnostic>) -> Value {
    let request = string(&data["api_model_id"]).unwrap_or_else(|| text(data, "model_id"));
    let mut row = json!({"modelId":request, "displayName":string(&data["name"]).unwrap_or_else(||text(data,"model_id"))});
    row["type"] = match text(data, "type").to_ascii_lowercase().as_str() {
        "image" => "IMAGE", "embedding" => "EMBEDDING", "" | "chat" => "CHAT",
        _ => {
            loss(report, "model type", 1, "An unsupported model type is represented as chat.");
            "CHAT"
        }
    }.into();
    for (source, target, valid) in [
        ("input", "inputModalities", ["TEXT", "IMAGE"]),
        ("output", "outputModalities", ["TEXT", "IMAGE"]),
        ("abilities", "abilities", ["TOOL", "REASONING"]),
    ] {
        let list = items(&data[source]);
        let mut names: Vec<String> = list.iter().filter_map(Value::as_str).map(str::to_ascii_uppercase)
            .filter(|s| valid.contains(&s.as_str())).collect();
        loss(report, "model capabilities", list.len() - names.len(), "A model capability is unavailable in RikkaHub.");
        if names.is_empty() && source != "abilities" { names.push("TEXT".into()); }
        row[target] = names.into();
    }
    if let Some(length) = data["context_length"].as_i64().or_else(|| data["native"]["contextLength"].as_i64()) {
        if length > 0 && i32::try_from(length).is_ok() { row["contextLength"] = length.into(); }
    }
    if drift { request_options(&mut row, &data["native"], report); }
    row
}

fn presets(id: &str, raw: &Value, report: &mut Vec<Diagnostic>) -> Value {
    let mut result = Vec::new();
    for (i, preset) in items(raw).iter().enumerate() {
        let role = match text(preset, "role") {
            s @ ("assistant" | "user" | "system") => s,
            _ => {
                loss(report, "preset role", 1, "An unknown preset role was mapped to user.");
                "user"
            }
        };
        let pid = string(&preset["id"]).map_or_else(|| room_id("preset", &format!("{id}:{i}")), |s| room_id("preset", s));
        result.push(json!({"id":pid, "role":role, "annotations":[],
            "parts":[{"type":"text", "text":text(preset,"content"), "metadata":null}]}));
    }
    result.into()
}

fn assistant_row(e: &Entity, drift: bool, report: &mut Vec<Diagnostic>) -> Value {
    let data = &e.data;
    let raw = &data["native"];
    let mut row = json!({
        "name":text(data,"name"), "enableMemory":data["enable"] == true, "useGlobalMemory":false,
        "autoConsolidateMemory":drift && raw["autoOrganizeMemory"] == true,
        "allowConversationSystemPrompt":data["allow_conversation_system_prompt"] == true,
        "enableRecentChatsReference":drift && (raw["allowPastConversationRecall"] == true || raw["enableRecentChatsReference"] == true),
        "systemPrompt":if drift { prompt(text(data,"system_prompt")) } else { text(data,"system_prompt").to_owned() },
        "localTools":[], "mcpServers":items(&data["mcp_ids"]), "enabledSkills":items(&data["skill_ids"]),
        "modeInjectionIds":items(&data["instruction_ids"]), "lorebookIds":items(&data["world_book_ids"]),
        "quickMessageIds":items(&data["quick_phrase_ids"]), "tags":items(&data["assistant_tag_ids"]),
        "chatModelId":null
    });
    for (field, key) in [("temperature", "temperature"), ("top_p", "topP"), ("max_tokens", "maxTokens"),
        ("message_template", "messageTemplate"), ("stream_output", "streamOutput"),
        ("search_enabled", "enableWebSearch"), ("background", "background"), ("workspace_id", "workspaceId")]
    {
        if let Some(value) = data.get(field).filter(|v| !v.is_null()) { row[key] = value.clone(); }
    }
    if let Some(url) = string(&data["avatar"]) { row["avatar"] = json!({"type":AVATAR_IMAGE, "url":url}); }
    if drift {
        for key in ["useAssistantAvatar", "useGradientBackground"] { row[key] = (raw[key] == true).into(); }
        row["enableTimeReminder"] = (raw["enableTimeInjection"] == true || raw["appendCurrentTimeToUserMessage"] == true).into();
        if raw["limitContextMessages"] == true {
            if let Some(limit) = raw["contextMessageSize"].as_i64().filter(|n| (1..=i32::MAX as i64).contains(n)) {
                row["contextMessageLimit"] = limit.into();
            } else { loss(report, "assistant context", 1, "The source context limit could not be represented."); }
        }
        if raw.get("presetMessages").is_some() { row["presetMessages"] = presets(&e.id, &raw["presetMessages"], report); }
        request_options(&mut row, raw, report);
        loss(report, "assistant regex", items(&raw["regexRules"]).len(), "Assistant regex rules have different matching semantics.");
        if raw["enableProactiveCare"] == true || raw["subagentEnabled"] == true || !items(&data["subagent_ids"]).is_empty() {
            loss(report, "assistant automation", 1, "Subagents and proactive scheduling cannot be represented.");
        }
    }
    // A newly created assistant must never receive RikkaHub's implicit list of
    // local tools. Carry over only the passive clock tool with matching scope.
    let tools = items(&data["tools"]);
    let kept = usize::from(drift && tools.iter().any(|v| v == "time_info"));
    if kept != 0 { row["localTools"] = json!([{"type":"time_info"}]); }
    loss(report, "assistant tools", tools.len() - kept, "Local tool permissions with no exact counterpart were not granted.");
    loss(report, "assistant knowledge", items(&data["knowledge_base_ids"]).len(), "Knowledge base links cannot be attached to a RikkaHub assistant.");
    row
}

fn mcp_row(data: &Value, report: &mut Vec<Diagnostic>) -> Option<Value> {
    let transport = match string(&data["transport"]).or_else(|| string(&data["type"]))? {
        "sse" => "sse",
        "streamable_http" | "streamable-http" | "streamableHttp" | "http" => "streamable_http",
        _ => return None,
    };
    let url = string(&data["url"]).or_else(|| string(&data["base_url"]))?;
    if data["enable"] != false || !items(&data["tools"]).is_empty() || !data["native"]["oauth"].is_null() {
        loss(report, "MCP permissions", 1, "The MCP definition is disabled; device authorizations and tool grants were not copied.");
    }
    let mut headers = Vec::new();
    if let Some(map) = data["headers"].as_object() {
        for (key, value) in map {
            if value.is_string() { headers.push(json!({"first":key, "second":value})); }
        }
    } else {
        for pair in items(&data["headers"]) {
            let key = string(&pair["key"]).or_else(|| string(&pair["name"]));
            if let Some((name, value)) = key.zip(pair["value"].as_str()) {
                headers.push(json!({"first":name, "second":value}));
            }
        }
    }
    Some(json!({"type":transport, "url":url, "commonOptions":{
        "enable":false, "name":text(data,"name"), "headers":headers, "tools":[]}}))
}

fn preference_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "selected_model_v1" => "chatModelId",
        "fast_model_v1" => "fastModelId",
        "title_model_v1" => "titleModelId",
        "suggestion_model_v1" => "suggestionModelId",
        "translate_model_v1" => "translateModeId",
        "ocr_model_v1" => "ocrModelId",
        "compress_model_v1" => "compressModelId",
        "memory_model_v1" => "memoryModelId",
        "image_model_v1" => "imageGenerationModelId",
        "title_prompt_v1" => "titlePrompt",
        "suggestion_prompt_v1" => "suggestionPrompt",
        "translate_prompt_v1" => "translatePrompt",
        "ocr_prompt_v1" => "ocrPrompt",
        "compress_prompt_v1" => "compressPrompt",
        "title_generation_enabled_v1" => "enableAutoTitle",
        "suggestion_generation_enabled_v1" => "enableSuggestion",
        "translate_target_lang_v1" => "translateTargetLanguage",
        "translate_thinking_budget_v1" => "translateThinkingBudget",
        "current_assistant_id_v1" => "assistantId",
        "pinned_models_v1" => "favoriteModels",
        "tts_selected_service_id_v1" => "selectedTTSProviderId",
        "asr_selected_service_id_v1" => "selectedASRProviderId",
        _ => return None,
    })
}

fn display_field(key: &str) -> Option<&'static str> {
    Some(match key {
        "user_name" | "user_name_v1" | "user_nickname_v1" => "userNickname",
        "user_avatar" | "user_avatar_v1" | "user_avatar_path_v1" => "userAvatar",
        "show_user_avatar_v1" => "showUserAvatar",
        "show_model_name_v1" => "showModelName",
        "show_model_icon_v1" => "showModelIcon",
        "show_token_usage_v1" => "showTokenUsage",
        "show_thinking_content_v1" => "showThinkingContent",
        "show_message_time_v1" => "showDateTimeInMessage",
        "code_block_auto_wrap_v1" => "codeBlockAutoWrap",
        "show_line_numbers_v1" => "showLineNumbers",
        "send_on_enter_v1" => "sendOnEnter",
        "enable_latex_rendering_v1" => "enableLatexRendering",
        _ => return None,
    })
}

const ASSOCIATIONS: &[(&str, &str)] = &[
    ("instruction_injections_active_ids_by_assistant_v1", "instruction_ids"),
    ("world_books_active_ids_by_assistant_v1", "world_book_ids"),
    ("assistant_tag_map_v1", "assistant_tag_ids"),
];

fn preferences(doc: &mut Document, drift: bool) -> Result<(), Error> {
    let mut display = Map::new();
    let mut order = HashMap::new();
    let mut links = HashMap::new();
    let mut lost = 0;
    let mut per_chat_disabled = false;
    let mut ocr_disabled = false;
    doc.entities.retain_mut(|e| {
        if e.kind != "preference" { return true; }
        let key = e.id.as_str();
        let value = e.data["value"].take();
        if drift {
            if key == "providers_order_v1" {
                for (i, id) in items(&value).iter().filter_map(Value::as_str).enumerate() {
                    order.entry(id.to_owned()).or_insert(i);
                }
                return false;
            }
            if let Some(&(_, field)) = ASSOCIATIONS.iter().find(|&&(k, _)| k == key) {
                links.insert(field, value);
                return false;
            }
            if let Some(field) = display_field(key) {
                let mapped = match field {
                    "userAvatar" if value.is_string() => Some(json!({"type":AVATAR_IMAGE,"url":value})),
                    "userNickname" if value.is_string() => Some(value),
                    _ if value.is_boolean() => Some(value),
                    _ => None,
                };
                if let Some(mapped) = mapped { display.insert(field.into(), mapped); } else { lost += 1; }
                return false;
            }
            if let Some(name) = preference_key(key) {
                let mapped = if name.ends_with("Prompt") { Value::String(prompt(value.as_str().unwrap_or_default())) } else { value };
                e.id = name.into();
                e.data = json!({"value":mapped});
                return true;
            }
            if key == "per_chat_model_enabled_v1" || key == "ocr_enabled_v1" {
                let disabled = value.as_bool() == Some(false);
                if key == "per_chat_model_enabled_v1" { per_chat_disabled = disabled; }
                else { ocr_disabled = disabled; }
                if disabled || !value.is_boolean() { lost += 1; }
                return false;
            }
        }
        lost += 1;
        false
    });
    if ocr_disabled {
        let mut suppressed = 0;
        doc.entities.retain(|e| {
            let drop = e.kind == "preference" && e.id == "ocrModelId";
            if drop && !(e.data["value"].is_null() || e.data["value"].as_str() == Some("")) {
                suppressed += 1;
            }
            !drop
        });
        lost += suppressed;
    }
    if per_chat_disabled {
        let mut suppressed = 0;
        for e in doc.entities.iter_mut().filter(|e| e.kind == "conversation") {
            if string(&e.data["chat_model_id"]).is_some()
                || string(&e.data["chat_model_provider"]).is_some()
            {
                suppressed += 1;
            }
            if let Some(fields) = e.data.as_object_mut() {
                fields.remove("chat_model_id");
                fields.remove("chat_model_provider");
            }
            if let Some(config) = e.data.pointer_mut("/extras/config").and_then(Value::as_object_mut) {
                config.remove("chatModelId");
                config.remove("chatModelProvider");
            }
        }
        lost += suppressed;
    }
    loss(&mut doc.diagnostics, "preference", lost, "Preferences with no native RikkaHub equivalent were not copied.");
    if !display.is_empty() {
        doc.push(Entity::new("preference", "displaySetting", json!({"value":display})))?;
    }
    if !order.is_empty() {
        // Stable sort preserves the source order of unordered providers as
        // well as every unrelated entity kind (including model membership).
        doc.entities.sort_by_key(|e| {
            if e.kind == "provider" { order.get(&e.id).copied().unwrap_or(usize::MAX) }
            else { usize::MAX }
        });
    }
    let mut phrases: HashMap<String, Vec<Value>> = HashMap::new();
    for e in doc.of("quick_phrase") {
        if let Some(owner) = string(&e.data["assistant_id"]).filter(|_| e.data["is_global"] != true) {
            phrases.entry(owner.into()).or_default().push(e.id.as_str().into());
        }
    }
    for e in doc.entities.iter_mut().filter(|e| e.kind == "assistant") {
        for (&field, map) in &links {
            if let Some(ids) = map.get(&e.id) {
                e.data[field] = if ids.is_string() { json!([ids]) } else { ids.clone() };
            }
        }
        if let Some(ids) = phrases.remove(&e.id) { e.data["quick_phrase_ids"] = ids.into(); }
    }
    let mut missing_phrases: HashSet<String> = phrases.values().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    if drift {
        for e in doc.of("quick_phrase") {
            if e.data["is_global"] == false && string(&e.data["assistant_id"]).is_none() {
                missing_phrases.insert(e.id.clone());
            }
        }
    }
    if !missing_phrases.is_empty() {
        doc.entities.retain(|e| !(e.kind == "quick_phrase" && missing_phrases.contains(&e.id)));
    }
    unresolved(&mut doc.diagnostics, "quick phrase owner", missing_phrases.len());
    Ok(())
}

// These protocols use the same request schema. For other service kinds an
// identically named field is not sufficient evidence that a key is portable.
fn service_row(e: &Entity) -> Option<Value> {
    let data = &e.data;
    let raw = &data["native"];
    if data["enable"] == false { return None; }
    let protocol = string(&raw["kind"]).or_else(|| string(&raw["type"]))?;
    let protocol = match (e.kind.as_str(), text(data, "type"), protocol) {
        ("search_service", _, p @ ("tavily" | "exa" | "brave" | "zhipu" | "bocha" | "metaso" | "searxng")) => p,
        ("speech_service", "tts", p @ ("system" | "openai" | "gemini" | "minimax" | "groq" | "elevenlabs")) => p,
        ("speech_service", "asr", "openAiRealtime" | "openai_realtime") => "openai_realtime",
        ("speech_service", "asr", "dashScope" | "dashscope") => "dashscope",
        ("speech_service", "asr", p @ ("volcengine" | "mimo" | "step" | "deepseek")) => p,
        _ => return None,
    };
    let mut row = json!({"type":protocol});
    if e.kind == "speech_service" {
        if let Some(name) = data["name"].as_str() { row["name"] = name.into(); }
        if let Some(url) = string(&data["base_url"]) { row["baseUrl"] = url.into(); }
        for key in ["model", "voice", "voiceName", "voiceId", "speed", "speechRate", "pitch", "websocketUrl",
                    "language", "prompt", "sampleRate", "vadThreshold", "prefixPaddingMs", "silenceDurationMs"] {
            if raw[key].is_string() || raw[key].is_number() { row[key] = raw[key].clone(); }
        }
    } else if protocol == "searxng" {
        row["url"] = string(&raw["url"]).or_else(|| string(&data["base_url"]))?.into();
        for key in ["engines", "language", "username", "password"] {
            if raw[key].is_string() { row[key] = raw[key].clone(); }
        }
    }
    if !matches!(protocol, "system" | "searxng") {
        if let Some(key) = data["api_key"].as_str() { row["apiKey"] = key.into(); }
    }
    Some(row)
}

fn convert_settings(doc: &mut Document) -> Result<(), Error> {
    let drift = matches!(doc.format.as_str(), "kelivo" | "cuplivo");
    preferences(doc, drift)?;
    let avatar_entries: HashMap<String, String> = doc.entities.iter()
        .filter(|e| e.kind == "asset" && doc.assets.contains_key(&e.id))
        .filter_map(|e| Some((e.id.clone(), e.data["entry"].as_str().filter(|s| !s.is_empty())?.to_owned())))
        .collect();
    let mut avatar_lost = 0;
    let mut rejected = HashMap::new();
    let report = &mut doc.diagnostics;
    doc.entities.retain_mut(|e| {
        let kind = e.kind.as_str();
        let data = &e.data;
        let row = match kind {
            "provider" if drift || doc.format == "cherry-studio" => provider_row(data, drift, report),
            "provider" => None,
            "model" if string(&data["model_id"]).is_some() => Some(model_row(data, drift, report)),
            "model" => None,
            "assistant" => Some(assistant_row(e, drift, report)),
            "mcp_server" => mcp_row(data, report),
            "instruction" => Some(json!({"name":text(data,"title"), "content":prompt(text(data,"prompt")),
                "enabled":data["enable"] != false, "position":"after_system_prompt", "role":"user"})),
            "quick_phrase" => Some(json!({"title":text(data,"title"),"content":text(data,"content")})),
            "assistant_tag" => Some(json!({"name":text(data,"name")})),
            "search_service" | "speech_service" if drift => service_row(e),
            "search_service" | "speech_service" | "world_book" => None,
            _ => return true,
        };
        let Some(row) = row else {
            *rejected.entry(e.kind.clone()).or_insert(0) += 1;
            return false;
        };
        let mut mapped = unpack(kind, row);
        if matches!(kind, "model" | "assistant") {
            for field in ["provider_id", "model_id", "api_model_id"] {
                if let Some(v) = data.get(field) { mapped[field] = v.clone(); }
            }
        }
        if kind == "assistant" {
            // Explicit null prevents inheriting another account's binding.
            if data["model_id"].is_null() { mapped["model_id"] = Value::Null; }
            if string(&data["avatar"]).is_none() {
                if let Some(asset) = string(&data["avatar_asset_id"]) {
                    if let Some(entry) = avatar_entries.get(asset) {
                        // project_assets() rewrites this managed entry to the
                        // Room file URI consumed by the serializer.
                        mapped["avatar"] = entry.clone().into();
                    } else {
                        avatar_lost += 1;
                    }
                }
            }
        }
        if kind == "speech_service" { mapped["type"] = data["type"].clone(); }
        e.data = mapped;
        true
    });
    for (kind, count) in rejected {
        if kind == "provider" {
            loss(report, "provider auth", count, "The source provider protocol or active authentication mode has no compatible native type.");
        } else {
            loss(report, &kind, count, "The source settings record has no compatible RikkaHub representation.");
        }
    }
    loss(report, "assistant avatar", avatar_lost, "The assistant avatar asset is missing or external and cannot be represented as a Room avatar URL.");
    Ok(())
}

fn legacy_quota(provider: &mut Value, report: &mut Vec<Diagnostic>) {
    let Some(row) = provider.as_object_mut() else { return };
    if let Some(query) = row.remove("quotaQuery") {
        let headers = items(&query["headers"]);
        let url = text(&query, "url");
        if row.get("type").is_some_and(|v| v == "openai") && headers.len() == 1
            && headers[0]["name"] == "Authorization" && headers[0]["value"] == AUTHORIZATION
            && matches!(text(&query,"method"), "" | "GET" | "get") && text(&query,"body").is_empty()
            && (url.starts_with("http") || url.starts_with("{{baseUrl}}"))
            && !url.trim_start_matches("{{baseUrl}}").contains("{{")
        {
            let path = url.strip_prefix("{{baseUrl}}").unwrap_or(url);
            row.insert("balanceOption".into(), json!({"enabled":query["enabled"] == true, "apiPath":path,
                "resultPath":query["resultPath"].as_str().unwrap_or("data.total_usage")}));
            migrated(report, "provider quota", 1);
        } else if !query.is_null() {
            loss(report, "provider quota", 1, "The custom quota request has no equivalent legacy balance query.");
        }
    }
    if let Some(models) = row.get_mut("models").and_then(Value::as_array_mut) {
        for model in models {
            if let Some(nested) = model.get_mut("providerOverwrite") { legacy_quota(nested, report); }
        }
    }
}

fn compatible_provider(provider: &Value) -> bool {
    !matches!(text(provider, "type"), "chatgpt" | "grok") && items(&provider["models"]).iter()
        .all(|m| m["providerOverwrite"].is_null() || compatible_provider(&m["providerOverwrite"]))
}

fn filter_accounts(doc: &mut Document, legacy: bool) {
    let mut removed = 0;
    let mut lost_models = 0;
    let mut providers = HashSet::new();
    let report = &mut doc.diagnostics;
    doc.entities.retain_mut(|e| {
        if e.kind != "provider" { return true; }
        if legacy {
            if matches!(text(&e.data, "type"), "chatgpt" | "grok") { removed += 1; return false; }
            if let Some(raw) = e.data.get_mut("native") { legacy_quota(raw, report); }
        }
        providers.insert(e.id.clone());
        true
    });
    doc.entities.retain_mut(|e| {
        if e.kind != "model" { return true; }
        if !providers.contains(text(&e.data, "provider_id")) { lost_models += 1; return false; }
        if legacy {
            if let Some(nested) = e.data.pointer_mut("/native/providerOverwrite") {
                if !compatible_provider(nested) { lost_models += 1; return false; }
                legacy_quota(nested, report);
            }
        }
        true
    });
    loss(report, "provider", removed, "Legacy RikkaHub cannot deserialize OAuth account providers.");
    loss(report, "model", lost_models, "The model depends on an unavailable provider or override.");
}

// `resolve_models` works in the source's namespace. By the time we assign
// target UUIDs, all active model pairs are logical (never request aliases).
// Retain the request name for the wire while assigning distinct UUIDs to
// independently configured models with an identical API request name.
#[derive(Default)]
struct ModelNames {
    ids: HashMap<String, String>,
    pairs: HashMap<String, HashMap<String, String>>,
    aliases: HashMap<String, HashMap<String, Option<String>>>,
}

impl ModelNames {
    fn new(doc: &Document) -> Result<Self, Error> {
        let mut names = Self::default();
        let mut used = HashSet::new();
        for e in doc.of("model") {
            let provider = string(&e.data["provider_id"]).ok_or_else(invalid)?;
            let Some(logical) = string(&e.data["model_id"]) else { return Err(invalid()) };
            let id = model_uuid(e);
            if !used.insert(id.clone()) || names.pairs.entry(provider.into()).or_default()
                .insert(logical.into(), id.clone()).is_some() {
                return Err(Error::new("input.conflict", "Conflicting model identities in RikkaHub settings"));
            }
            names.ids.insert(e.id.clone(), id.clone());
            if let Some(alias) = string(&e.data["api_model_id"]) {
                names.aliases.entry(provider.into()).or_default().entry(alias.into())
                    .and_modify(|entry| *entry = None).or_insert(Some(id));
            }
        }
        Ok(names)
    }

    fn pair(&self, provider: &str, name: &str) -> Option<&str> {
        self.pairs.get(provider)?.get(name).map(String::as_str).or_else(||
            self.aliases.get(provider)?.get(name)?.as_deref())
    }

    fn resolve(&self, value: &Value) -> Option<&str> {
        if value.is_object() { return self.pair(text(value,"provider_id"), text(value,"model_id")); }
        let raw = string(value)?;
        if let Some(id) = self.ids.get(raw) { return Some(id); }
        let (provider, name) = raw.split_once("::")?;
        self.pair(provider, name)
    }
}

fn map_scalar(value: &mut Value, kind: &str) {
    if let Some(id) = string(value).filter(|s| *s != "__global__") {
        let mapped = room_id(kind, id);
        if id != mapped { *value = mapped.into(); }
    }
}

fn remap_refs(data: &mut Value, keep: &HashMap<String, HashSet<String>>, foreign: bool) -> usize {
    let mut lost = 0;
    for (field, kind) in [("assistant_id", "assistant"), ("speaker_id", "assistant"),
        ("provider_id", "provider"), ("chat_model_provider", "provider"), ("workspace_id", "workspace"),
        ("workspace.id", "workspace"), ("default_assistant_id", "assistant")]
    {
        if let Some(value) = data.get_mut(field) { map_scalar(value, kind); }
    }
    for (field, kind) in [("mcp_ids", "mcp_server"), ("instruction_ids", "instruction"),
        ("world_book_ids", "world_book"), ("quick_phrase_ids", "quick_phrase"),
        ("assistant_tag_ids", "assistant_tag"), ("prompt.instructionIds", "instruction"),
        ("prompt.worldBookIds", "world_book")]
    {
        let Some(list) = data.get_mut(field).and_then(Value::as_array_mut) else { continue };
        let before = list.len();
        list.retain_mut(|v| {
            map_scalar(v, kind);
            !foreign || string(v).is_some_and(|id| keep.get(kind).is_some_and(|set| set.contains(id)))
        });
        lost += before - list.len();
    }
    lost
}

fn remap(doc: &mut Document, foreign: bool) -> Result<(), Error> {
    let names = ModelNames::new(doc)?;
    let mut keep: HashMap<String, HashSet<String>> = HashMap::new();
    for e in &mut doc.entities {
        if e.kind == "model" {
            e.id = names.ids[&e.id].clone();
        } else if LISTS.iter().any(|&(_,kind)| kind == e.kind) {
            e.id = room_id(&e.kind, &e.id);
            if !keep.entry(e.kind.clone()).or_default().insert(e.id.clone()) {
                return Err(Error::new("input.conflict", "Conflicting settings identities after UUID normalization"));
            }
        }
    }
    let mut missing = 0;
    for e in &mut doc.entities {
        let data = &mut e.data;
        if e.kind == "preference" {
            let value = &mut data["value"];
            match e.id.as_str() {
                key if MODEL_KEYS.contains(&key) => {
                    let id = names.resolve(value);
                    if id.is_none() && !value.is_null() && value.as_str() != Some("") { missing += 1; }
                    *value = id.into();
                }
                "favoriteModels" => {
                    if let Some(values) = value.as_array_mut() {
                        let before = values.len();
                        values.retain_mut(|v| {
                            let Some(id) = names.resolve(v) else { return false };
                            *v = id.into();
                            true
                        });
                        missing += before - values.len();
                    }
                }
                "assistantId" | "selectedTTSProviderId" | "selectedASRProviderId" => {
                    let kind = if e.id == "assistantId" { "assistant" } else { "speech_service" };
                    map_scalar(value, kind);
                    if let Some(id) = string(value) {
                        if (foreign || keep.contains_key(kind)) && !keep.get(kind).is_some_and(|s| s.contains(id)) {
                            *value = Value::Null;
                            missing += 1;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if e.kind == "message" && data["provider_id"].is_null() {
            if let Some(id) = names.ids.get(text(data,"model_id")) { data["model_id"] = id.as_str().into(); }
        }
        missing += remap_refs(data, &keep, foreign);
        if e.kind == "conversation" {
            if let Some(extras) = data.get_mut("extras") { missing += remap_refs(extras, &keep, foreign); }
        }
    }
    unresolved(&mut doc.diagnostics, "settings", missing);
    Ok(())
}

type ModelRef = (String, String, String);

fn remember<K: std::hash::Hash + Eq>(map: &mut HashMap<K, Option<ModelRef>>, key: K, value: ModelRef) {
    match map.entry(key) {
        Entry::Vacant(slot) => { slot.insert(Some(value)); }
        Entry::Occupied(mut slot) => {
            if slot.get().as_ref().is_some_and(|previous| previous != &value) { *slot.get_mut() = None; }
        }
    }
}

// Room only stores one request name per model row. A subsequent read exposes
// that name (or the row UUID when the request name is shared) as the model's
// logical identity. Apply the same identity to translated imports before they
// are compared with a Room base, so reimporting does not allocate a duplicate.
fn normalize_models(doc: &mut Document) -> Result<(), Error> {
    struct ModelInfo {
        index: usize,
        provider: String,
        old_id: String,
        old_api: Option<String>,
        request: String,
    }
    let mut counts = HashMap::new();
    let mut models = Vec::new();
    for (index, entity) in doc.entities.iter().enumerate().filter(|(_, entity)| entity.kind == "model") {
        let provider = string(&entity.data["provider_id"]).ok_or_else(invalid)?.to_owned();
        let old_id = text(&entity.data, "model_id").to_owned();
        let old_api = entity.data.get("api_model_id").and_then(Value::as_str).map(str::to_owned);
        let request = entity.data["api_model_id"].as_str()
            .or_else(|| entity.data["model_id"].as_str()).unwrap_or_default().to_owned();
        *counts.entry((provider.clone(), request.clone())).or_insert(0usize) += 1;
        models.push(ModelInfo { index, provider, old_id, old_api, request });
    }
    let mut by_pair: HashMap<(String, String), Option<ModelRef>> = HashMap::new();
    let mut by_name: HashMap<String, Option<ModelRef>> = HashMap::new();
    for info in models {
        let duplicate = info.request.is_empty()
            || counts[&(info.provider.clone(), info.request.clone())] > 1;
        let entity_id = doc.entities[info.index].id.clone();
        let canonical = if duplicate { entity_id.clone() } else { info.request.clone() };
        let entity = &mut doc.entities[info.index];
        entity.data["model_id"] = canonical.clone().into();
        if duplicate {
            entity.data["api_model_id"] = info.request.clone().into();
        } else if let Some(fields) = entity.data.as_object_mut() {
            fields.remove("api_model_id");
        }
        let value: ModelRef = (info.provider.clone(), canonical.clone(), entity_id.clone());
        let mut remember_name = |name: String| {
            if name.is_empty() { return; }
            remember(&mut by_pair, (info.provider.clone(), name.clone()), value.clone());
            remember(&mut by_name, name, value.clone());
        };
        remember_name(info.old_id);
        if let Some(api) = info.old_api { remember_name(api); }
        remember_name(entity_id);
        remember_name(canonical);
    }
    let resolve = |provider: Option<&str>, name: &str| -> Option<ModelRef> {
        if let Some(provider) = provider.filter(|provider| !provider.is_empty()) {
            by_pair.get(&(provider.to_owned(), name.to_owned())).and_then(Clone::clone)
        } else {
            by_name.get(name).and_then(Clone::clone)
        }
    };
    for entity in &mut doc.entities {
        match entity.kind.as_str() {
            "assistant" => {
                let Some(name) = entity.data["model_id"].as_str().map(str::to_owned) else { continue };
                let provider = entity.data["provider_id"].as_str().map(str::to_owned);
                if let Some((resolved_provider, canonical, _)) = resolve(provider.as_deref(), &name) {
                    if provider.is_none() || provider.as_deref() == Some("") {
                        entity.data["provider_id"] = resolved_provider.into();
                    }
                    entity.data["model_id"] = canonical.into();
                }
            }
            "conversation" => {
                let Some(name) = entity.data["chat_model_id"].as_str().map(str::to_owned) else { continue };
                let provider = entity.data["chat_model_provider"].as_str().map(str::to_owned);
                if let Some((resolved_provider, canonical, _)) = resolve(provider.as_deref(), &name) {
                    if provider.is_none() || provider.as_deref() == Some("") {
                        entity.data["chat_model_provider"] = resolved_provider.into();
                    }
                    entity.data["chat_model_id"] = canonical.into();
                }
            }
            "message" | "usage_record" => {
                let Some(name) = entity.data["model_id"].as_str().map(str::to_owned) else { continue };
                let provider = entity.data["provider_id"].as_str().map(str::to_owned);
                if let Some((_, _, entity_id)) = resolve(provider.as_deref(), &name) {
                    entity.data["model_id"] = entity_id.into();
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn write_fields(row: &mut Map<String, Value>, data: &Value, mapping: &[(&str, &str)]) {
    for &(field, key) in mapping {
        match data.get(field) {
            Some(v) if !v.is_null() || matches!(key, "workspaceId" | "background" | "temperature" | "topP" | "maxTokens") => {
                if row.get(key) != Some(v) { row.insert(key.into(), v.clone()); }
            }
            _ => { row.remove(key); }
        }
    }
}

fn avatar(data: &Value, row: &mut Map<String, Value>) {
    if let Some(url) = string(&data["avatar"]) {
        if let Some(image) = row.get_mut("avatar").filter(|v| v["type"] == AVATAR_IMAGE) {
            image["url"] = url.into();
        } else {
            row.insert("avatar".into(), json!({"type":AVATAR_IMAGE,"url":url}));
        }
    } else if row.get("avatar").is_some_and(|a| a.get("url").is_some()) || data.get("avatar").is_some() {
        row.remove("avatar");
    }
}

fn local_tools(data: &Value, row: &mut Map<String, Value>) -> Result<(), Error> {
    let Some(tools) = data.get("tools") else {
        // Omitting this field would enable the client's default tool on a
        // newly created assistant or after explicitly removing its grants.
        if row.contains_key("localTools") || !data["native"].is_object() {
            row.insert("localTools".into(), json!([]));
        }
        return Ok(());
    };
    if !tools.is_array() && !tools.is_null() { return Err(invalid()); }
    let mut original = match row.remove("localTools") {
        Some(Value::Array(old)) => old,
        _ => Vec::new(),
    };
    let mut output = Vec::new();
    for tool in items(tools) {
        let kind = string(tool).ok_or_else(invalid)?;
        // The native sealed class is an object. Accept the older string list
        // as input but keep nested fields on an existing object of this kind.
        let value = original.iter_mut().find(|v| v["type"] == kind)
            .map(Value::take).unwrap_or_else(|| json!({"type":kind}));
        output.push(value);
    }
    row.insert("localTools".into(), output.into());
    Ok(())
}

fn pack(e: &Entity, names: &ModelNames) -> Result<Value, Error> {
    let data = &e.data;
    let mut row = data["native"].as_object().cloned().unwrap_or_default();
    write_fields(&mut row, data, fields(&e.kind));
    row.insert("id".into(), e.id.as_str().into());
    match e.kind.as_str() {
        "provider" => {
            row.remove("models");
            if !row.contains_key("type") { row.insert("type".into(), "openai".into()); }
            if matches!(text(data, "type"), "chatgpt" | "grok") {
                // Account providers have no API-key or configurable endpoint.
                row.remove("apiKey");
                row.remove("baseUrl");
            } else if matches!(text(&data["native"], "type"), "chatgpt" | "grok") {
                row.remove("credential");
            }
        }
        "model" => {
            let name = data["api_model_id"].as_str().or_else(||data["model_id"].as_str()).ok_or_else(invalid)?;
            row.insert("modelId".into(), name.into());
        }
        "assistant" => {
            if data.get("model_id").is_some() {
                let model = if let Some(provider) = string(&data["provider_id"]) {
                    names.pair(provider, text(data,"model_id"))
                } else { names.resolve(&data["model_id"]) };
                row.insert("chatModelId".into(), model.into());
            } else { row.remove("chatModelId"); }
            avatar(data, &mut row);
            local_tools(data, &mut row)?;
            row.remove("quickMessages");
            row.remove("allowConversationPromptInjection");
        }
        "mcp_server" => {
            let mut options = match row.remove("commonOptions") {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            };
            for key in ["name", "enabled", "enable", "tools", "headers"] { row.remove(key); }
            write_fields(&mut options, data, MCP_FIELDS);
            if !options.contains_key("enable") && (!data["native"].is_object()
                || data["native"]["commonOptions"].get("enable").is_some() || data["native"].get("enabled").is_some()) {
                options.insert("enable".into(), false.into());
            }
            row.insert("commonOptions".into(), Value::Object(options));
        }
        _ => {}
    }
    Ok(Value::Object(row))
}

// The shared resolver accepts unqualified names. A native UUID, however, is
// an identity even if another provider has used that string as a request name.
// Unknown native preferences aren't bindings just because their key happens
// to end in "ModelId".
fn resolve_active(doc: &mut Document) {
    let mut protected = Vec::new();
    for (i,e) in doc.entities.iter_mut().enumerate() {
        if e.kind != "preference" { continue; }
        let Some(v) = e.data.get_mut("value") else { continue };
        if !MODEL_KEYS.contains(&e.id.as_str()) || v.as_str().is_some_and(|s|
            s.len() == 36 && Uuid::parse_str(s).is_ok()) {
            protected.push((i, v.take()));
        }
    }
    resolve_models(doc);
    for (i, value) in protected { doc.entities[i].data["value"] = value; }
}

fn list_present(doc: &Document, key: &str, kind: &str) -> bool {
    doc.native["settings"].get(key).is_some() || doc.native["room_lists"][key] == true
        || doc.dirty.iter().any(|(k,_)| k == kind)
}

pub(crate) fn project(doc: &mut Document, legacy: bool) -> Result<(), Error> {
    let foreign = doc.format != FORMAT;
    let mut present = Map::new();
    for &(key, kind) in LISTS {
        if (foreign && doc.of(kind).any(|e| belongs(e, key))) || (!foreign && list_present(doc, key, kind)) {
            present.insert(key.into(), true.into());
        }
    }
    if foreign {
        for (key, source) in [("providers", "provider_configs_v1"), ("assistants", "assistants_v1"),
            ("mcpServers", "mcp_servers_v1"), ("modeInjections", "instruction_injections_v1"),
            ("quickMessages", "quick_phrases_v1"), ("assistantTags", "assistant_tags_v1"),
            ("lorebooks", "world_books_v1"), ("searchServices", "search_services_v1"),
            ("ttsProviders", "tts_services_v1"), ("asrProviders", "asr_services_v1")]
        {
            if doc.native["settings"].get(source).is_some() { present.insert(key.into(), true.into()); }
        }
        convert_settings(doc)?;
    }
    // The base merge must see just the live settings entities, never stale
    // values from settings.json (including deleted or unsupported accounts).
    doc.native["settings"] = json!({});
    doc.native["room_lists"] = Value::Object(present);
    filter_accounts(doc, legacy);
    resolve_active(doc);
    remap(doc, foreign)?;
    if foreign {
        normalize_models(doc)?;
        // Native copies participate in collision comparison. Materialize the
        // same rows a subsequent RikkaHub read will expose, before the merge.
        let names = ModelNames::new(doc)?;
        for e in &mut doc.entities {
            if e.kind == "model" || LISTS.iter().any(|&(_,kind)| e.kind == kind) {
                e.data["native"] = pack(e, &names)?;
            }
        }
    }
    Ok(())
}

/// A merged base may not have been through the target's legacy projection.
/// Do this before freezing the plan so its losses participate in strict mode.
pub(crate) fn prepare(doc: &mut Document, legacy: bool) -> Result<(), Error> {
    if legacy {
        filter_accounts(doc, true);
        resolve_active(doc);
        remap(doc, false)?;
        // RikkaHub 2.5.0 only knows the time_info local tool; newer tool
        // kinds would make the legacy serializer fail to deserialize its row.
        let mut dropped = 0;
        for e in doc.entities.iter_mut().filter(|e| e.kind == "assistant") {
            if let Some(tools) = e.data.get_mut("tools").and_then(Value::as_array_mut) {
                let before = tools.len();
                tools.retain(|tool| tool.as_str() == Some("time_info"));
                dropped += before - tools.len();
            }
        }
        loss(&mut doc.diagnostics, "assistant tools", dropped,
            "The RikkaHub 2.5.0 serializer cannot represent these local tools.");
    }
    for e in doc.entities.iter_mut().filter(|e| e.kind == "preference" && e.id == "launchCount") {
        let count = crate::number(&e.data["value"]).and_then(|n| i32::try_from(n).ok());
        if count.is_none() {
            loss(&mut doc.diagnostics, "launch count", 1, "The invalid launch count was reset to the native default.");
        }
        e.data["value"] = count.unwrap_or_default().into();
    }
    Ok(())
}

fn belongs(e: &Entity, key: &str) -> bool {
    e.kind != "speech_service" || (key == "asrProviders") == (e.data["type"] == "asr")
}

pub(crate) fn encode(doc: &Document, legacy: bool) -> Result<Value, Error> {
    let names = ModelNames::new(doc)?;
    let mut result = Map::new();
    for e in doc.of("preference") {
        if LISTS.iter().any(|&(key,_)| key == e.id) || (e.id == "init" && e.data["value"] == true) {
            return Err(invalid());
        }
        let Some(value) = e.data.get("value") else { continue };
        if value.is_null() && (MODEL_KEYS.contains(&e.id.as_str()) || matches!(e.id.as_str(), "assistantId" | "selectedTTSProviderId")) {
            continue;
        }
        result.insert(e.id.clone(), value.clone());
    }
    if !result.contains_key("launchCount") && !doc.dirty.contains(&("preference".into(),"launchCount".into())) {
        result.insert("launchCount".into(), 0.into());
    }
    let mut models: HashMap<&str, Vec<Value>> = HashMap::new();
    for e in doc.of("model") {
        models.entry(text(&e.data,"provider_id")).or_default().push(pack(e, &names)?);
    }
    for &(key, kind) in LISTS {
        let mut values = Vec::new();
        for e in doc.of(kind).filter(|e| belongs(e, key)) {
            let mut row = pack(e, &names)?;
            if kind == "provider" {
                row["models"] = models.remove(e.id.as_str()).unwrap_or_default().into();
                if legacy && !compatible_provider(&row) { return Err(invalid()); }
            }
            values.push(row);
        }
        if !values.is_empty() || list_present(doc, key, kind) { result.insert(key.into(), values.into()); }
    }
    if !models.is_empty() { return Err(Error::new("input.conflict", "A RikkaHub model has no owning provider")); }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcb_core::{exclude_credentials, Archive, Blob, Edit, Registry, Severity, WriteOptions};

    fn output(doc: &mut Document, legacy: bool) -> Value {
        project(doc, legacy).unwrap();
        prepare(doc, legacy).unwrap();
        encode(doc, legacy).unwrap()
    }

    fn drift_model(doc: &mut Document, provider: &str, logical: &str, alias: &str) {
        doc.push(Entity::new("model", format!("{provider}:{logical}"), json!({
            "provider_id":provider, "model_id":logical, "api_model_id":alias,
            "name":logical, "type":"chat", "input":["text","image"], "abilities":["tool"]
        }))).unwrap();
    }

    #[test]
    fn native_migrations_keep_nested_fields_and_edits_win() {
        let mut doc = Document::new(FORMAT);
        let raw = json!({
            "providers":[{"id":"p","type":"openai","apiKey":"discard-this","extension":{"opaque":true},
                "balanceOption":{"enabled":true,"apiPath":"/billing"},
                "models":[{"id":"m","modelId":"request","vendor":42,"providerOverwrite":{
                    "type":"openai","balanceOption":{"apiPath":"https://example.invalid/balance"}}}]}],
            "assistants":[{"id":"a","name":"before","chatModelId":"m","useGlobalMemory":true,
                "allowConversationPromptInjection":true,"modeInjectionIds":["old"],"lorebookIds":["old"],
                "quickMessages":[{"title":"hello","content":"world"}],
                "presetMessages":[{"parts":[{"type":"UIMessagePart.Tool","output":[{
                    "type":"me.rerere.ai.ui.UIMessagePart.Text","text":"unchanged","future":[1]}]}]}]}],
            "mcpServers":[{"type":"me.rerere.rikkahub.data.mcp.McpServerConfig.SseTransportServer",
                "id":"s","commonOptions":{"name":"MCP","enable":false,"extension":5}}],
            "launchCount":47,"removed":true,"futureModelId":"opaque","other":{"list":[null,9]}
        });
        decode(&mut doc, &raw).unwrap();
        let mut provider = doc.get("provider", "p").unwrap();
        provider.data.as_object_mut().unwrap().remove("api_key");
        let mut assistant = doc.get("assistant", "a").unwrap();
        assistant.data["name"] = "after".into();
        assistant.data["use_global"] = false.into();
        doc.apply(vec![Edit::Put(assistant), Edit::Put(provider),
            Edit::Remove {kind:"preference".into(),id:"removed".into()}]).unwrap();
        let mut old = doc.clone();
        let out = output(&mut doc, false);
        let p = &out["providers"][0];
        let a = &out["assistants"][0];
        assert_eq!(p["quotaQuery"]["url"], "{{baseUrl}}/billing");
        assert_eq!(p["models"][0]["providerOverwrite"]["quotaQuery"]["url"], "https://example.invalid/balance");
        assert_eq!(p["extension"]["opaque"], true);
        assert_eq!(p["models"][0]["vendor"], 42);
        assert!(p.get("apiKey").is_none());
        assert_eq!(a["name"], "after");
        assert_eq!(a["useGlobalMemory"], false);
        assert_eq!(a["chatModelId"], p["models"][0]["id"]);
        assert_eq!(a["quickMessageIds"][0], out["quickMessages"][0]["id"]);
        assert_eq!(a["modeInjectionIds"], json!([]));
        assert_eq!(a["lorebookIds"], json!([]));
        assert!(a.get("allowConversationPromptInjection").is_none());
        assert!(a.get("quickMessages").is_none());
        let part = &a["presetMessages"][0]["parts"][0];
        assert_eq!(part["type"], "tool");
        assert_eq!(part["output"][0]["type"], "text");
        assert_eq!(part["output"][0]["future"], json!([1]));
        assert_eq!(out["mcpServers"][0]["type"], "sse");
        assert_eq!(out["mcpServers"][0]["commonOptions"]["extension"], 5);
        assert!(out.get("removed").is_none());
        assert_eq!(out["futureModelId"], "opaque");
        assert_eq!(out["other"], raw["other"]);
        assert_eq!(out["launchCount"], 47);
        let legacy = output(&mut old, true);
        let p = &legacy["providers"][0];
        assert_eq!(p["balanceOption"]["apiPath"], "/billing");
        assert_eq!(p["models"][0]["providerOverwrite"]["balanceOption"]["apiPath"], "https://example.invalid/balance");
        assert!(!legacy.to_string().contains("quotaQuery"));
    }

    #[test]
    fn logical_bindings_beat_aliases_and_follow_provider_order() {
        let mut doc = Document::new("kelivo");
        for id in ["p1", "p2"] {
            doc.push(Entity::new("provider", id, json!({"type":"openai","name":id,"api_key":"example"}))).unwrap();
            drift_model(&mut doc, id, "shared", "request");
        }
        drift_model(&mut doc, "p1", "other", "request");
        for (id, provider, name) in [("ambiguous", None, "shared"), ("bad", Some("p1"), "request"),
            ("unique", Some("p2"), "request"), ("exact", Some("p1"), "shared")]
        {
            doc.push(Entity::new("assistant", id, json!({"name":id,"provider_id":provider,"model_id":name,
                "system_prompt":"{assistant_name}: {nickname} {{user}} {custom}","native":{"presetMessages":[
                    {"role":"assistant","content":"preset"}]}}))).unwrap();
        }
        for (key, value) in [("providers_order_v1",json!(["p2","p1"])), ("title_model_v1",json!("p2::request")),
            ("selected_model_v1",json!("p1::other")), ("user_name",json!("Test")),
            ("title_generation_enabled_v1",json!(false)), ("current_assistant_id_v1",json!("unique"))]
        {
            doc.push(Entity::new("preference", key, json!({"value":value}))).unwrap();
        }
        let result = output(&mut doc, false);
        let assistants = &result["assistants"];
        let p2 = &result["providers"][0];
        let p1 = &result["providers"][1];
        assert_eq!(p2["id"], room_id("provider","p2"));
        assert_eq!(p1["models"][0]["modelId"], "request");
        assert!(assistants[0]["chatModelId"].is_null());
        assert!(assistants[1]["chatModelId"].is_null());
        assert_eq!(assistants[2]["chatModelId"], p2["models"][0]["id"]);
        assert_eq!(assistants[3]["chatModelId"], p1["models"][0]["id"]);
        assert_eq!(result["chatModelId"], p1["models"][1]["id"]);
        assert_eq!(result["titleModelId"], p2["models"][0]["id"]);
        assert_eq!(result["assistantId"], assistants[2]["id"]);
        assert_eq!(result["displaySetting"]["userNickname"], "Test");
        assert_eq!(result["enableAutoTitle"], false);
        assert_eq!(assistants[2]["systemPrompt"], "{{char}}: {{user}} {{user}} {custom}");
        assert_eq!(assistants[2]["presetMessages"][0]["parts"][0]["text"], "preset");
        assert!(doc.diagnostics.iter().any(|d| d.code == "identity_reference_unresolved"));
        let mut reread = Document::new(FORMAT);
        decode(&mut reread, &result).unwrap();
        assert_eq!(output(&mut reread, false), result);
    }

    #[test]
    fn oauth_is_native_or_signed_out_never_fallback_auth() {
        let mut doc = Document::new("cuplivo");
        for (id, oauth, login) in [("p","chatgpt",false), ("signed-out","grok",true), ("unsupported","kimi",false)] {
            doc.push(Entity::new("provider", id, json!({"type":"openai","api_key":"wrong-mode", "native":{
                "oauthProvider":oauth, "oauthCredentials":{"accessToken":"test-access","refreshToken":"test-refresh",
                "expiresAt":"2030-01-01T00:00:00Z","accountId":"fixture","requiresLogin":login,"sessionId":"local"}}}))).unwrap();
            drift_model(&mut doc, id, "logical", "request");
        }
        doc.push(Entity::new("assistant", "a", json!({"provider_id":"p","model_id":"logical"}))).unwrap();
        let mut legacy = doc.clone();
        let result = output(&mut doc, false);
        assert_eq!(items(&result["providers"]).len(), 2);
        let first = &result["providers"][0];
        assert_eq!(first["type"], "chatgpt");
        assert_eq!(first["credential"]["expiresAt"], 1893456000000i64);
        assert_eq!(first["credential"]["accountId"], "fixture");
        assert!(first["credential"].get("sessionId").is_none());
        assert!(first.get("apiKey").is_none());
        assert!(result["providers"][1]["credential"].is_null());
        assert!(!serde_json::to_string(&doc.diagnostics).unwrap().contains("test-access"));
        exclude_credentials(&mut doc);
        let scrubbed = encode(&doc, false).unwrap();
        assert!(scrubbed["providers"][0]["credential"].is_null());
        assert!(!scrubbed.to_string().contains("test-refresh"));
        let old = output(&mut legacy, true);
        assert_eq!(old["providers"], json!([]));
        assert!(old["assistants"][0]["chatModelId"].is_null());
    }

    #[test]
    fn foreign_permission_and_auth_modes_are_not_widened() {
        let mut doc = Document::new("kelivo");
        for (id, active) in [("p",false),("multi",true)] {
            doc.push(Entity::new("provider", id, json!({"type":"openai", "api_key":"primary", "native":{
                "multiKeyEnabled":active, "apiKeys":[{"key":"secondary"}]}}))).unwrap();
            drift_model(&mut doc, id, "chat", "chat");
        }
        doc.push(Entity::new("mcp_server", "remote", json!({"transport":"streamable_http","name":"Test",
            "url":"https://example.invalid/mcp","enable":true,"headers":{"X-Test":"ok"},"tools":[{"name":"tool"}]}))).unwrap();
        doc.push(Entity::new("mcp_server", "local", json!({"transport":"stdio","command":"example"}))).unwrap();
        doc.push(Entity::new("assistant", "a", json!({"mcp_ids":["local","remote"], "skill_ids":[],
            "tools":["clipboard","time_info"], "enable":true, "use_global":true,
            "provider_id":"multi", "model_id":"chat", "allow_conversation_system_prompt":false}))).unwrap();
        let out = output(&mut doc, false);
        assert_eq!(items(&out["providers"]).len(), 1);
        assert_eq!(out["providers"][0]["apiKey"], "primary");
        assert!(!out.to_string().contains("secondary"));
        let mcp = &out["mcpServers"][0];
        assert_eq!(mcp["commonOptions"]["enable"], false);
        assert_eq!(mcp["commonOptions"]["tools"], json!([]));
        assert_eq!(mcp["commonOptions"]["headers"], json!([{"first":"X-Test","second":"ok"}]));
        let a = &out["assistants"][0];
        assert_eq!(a["mcpServers"], json!([mcp["id"]]));
        assert_eq!(a["enabledSkills"], json!([]));
        assert_eq!(a["localTools"], json!([{"type":"time_info"}]));
        assert_eq!(a["useGlobalMemory"], false);
        assert_eq!(a["allowConversationSystemPrompt"], false);
        assert!(a["chatModelId"].is_null());
    }

    #[test]
    fn legacy_room_drops_unknown_local_tools_with_loss() {
        let raw = json!({"assistants": [{
            "id": "a", "name": "A",
            "localTools": ["time_info", "chart_display", "phone_use"]
        }]});
        let mut current = Document::new(FORMAT);
        decode(&mut current, &raw).unwrap();
        let out = output(&mut current, false);
        assert_eq!(out["assistants"][0]["localTools"], json!([
            {"type":"time_info"}, {"type":"chart_display"}, {"type":"phone_use"}
        ]));
        let mut legacy = Document::new(FORMAT);
        decode(&mut legacy, &raw).unwrap();
        let out = output(&mut legacy, true);
        assert_eq!(out["assistants"][0]["localTools"], json!([{"type":"time_info"}]));
        assert!(legacy.diagnostics.iter().any(|d| d.severity == Severity::Loss
            && d.code == "unsupported_data" && d.category == "assistant tools" && d.count == 2));
    }

    #[test]
    fn drift_model_identity_survives_room_write_and_reimport() {
        let mut source = Document::new("kelivo");
        source.push(Entity::new("provider", "p", json!({
            "type":"openai", "name":"P", "api_key":"example", "enable":true
        }))).unwrap();
        drift_model(&mut source, "p", "logical", "request");
        source.push(Entity::new("assistant", "a", json!({
            "name":"A", "provider_id":"p", "model_id":"logical", "enable":true
        }))).unwrap();
        let mut registry = Registry::new();
        crate::register(&mut registry).unwrap();
        let mut options = WriteOptions::new(FORMAT);
        options.strict = false;
        let plan = registry.prepare(&source, None, &options).unwrap();
        let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
        let settings = files[crate::SETTINGS].json().unwrap();
        assert_eq!(settings["providers"][0]["models"].as_array().unwrap().len(), 1);
        let mut base = Document::new(FORMAT);
        decode(&mut base, &settings).unwrap();
        let merged = registry.prepare(&source, Some(&base), &options).unwrap();
        let files = Archive::new().unpack(&registry.render(&merged).unwrap()).unwrap();
        let settings = files[crate::SETTINGS].json().unwrap();
        assert_eq!(settings["providers"][0]["models"].as_array().unwrap().len(), 1);
        assert_eq!(settings["assistants"].as_array().unwrap().len(), 1);
        assert_eq!(settings["assistants"][0]["chatModelId"],
            settings["providers"][0]["models"][0]["id"]);
        assert!(!merged.diagnostics.iter().any(|d| d.code == "merge.setting_overridden"));
    }

    #[test]
    fn cherry_avatar_asset_resolves_to_room_reference_or_reports_loss() {
        let mut registry = Registry::new();
        crate::register(&mut registry).unwrap();
        let mut options = WriteOptions::new(FORMAT);
        options.strict = false;
        let mut doc = Document::new("cherry-studio");
        doc.add_asset("avatar-id", "Data/Files/avatar.png", Blob::from(b"png".to_vec())).unwrap();
        doc.push(Entity::new("assistant", "a", json!({
            "name":"A", "avatar_asset_id":"avatar-id"
        }))).unwrap();
        let plan = registry.prepare(&doc, None, &options).unwrap();
        let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
        let settings = files[crate::SETTINGS].json().unwrap();
        let avatar = &settings["assistants"][0]["avatar"];
        let url = avatar["url"].as_str().unwrap();
        assert_eq!(avatar["type"], AVATAR_IMAGE);
        assert!(url.starts_with("file:///data/user/0/me.rerere.rikkahub/files/upload/"));
        assert!(url.ends_with("_avatar.png"));
        let entry = url.strip_prefix("file:///data/user/0/me.rerere.rikkahub/files/").unwrap();
        assert!(files.contains_key(entry));

        let mut missing = Document::new("cherry-studio");
        missing.push(Entity::new("asset", "avatar-id", json!({
            "entry":"Data/Files/avatar.png", "unavailable":true
        }))).unwrap();
        missing.push(Entity::new("assistant", "a", json!({
            "name":"A", "avatar_asset_id":"avatar-id"
        }))).unwrap();
        let plan = registry.prepare(&missing, None, &options).unwrap();
        assert!(plan.diagnostics.iter().any(|d| d.severity == Severity::Loss
            && d.code == "unsupported_data" && d.category == "assistant avatar" && d.count == 1));
    }

    #[test]
    fn private_quick_phrase_without_owner_is_not_written_globally() {
        let mut doc = Document::new("kelivo");
        doc.push(Entity::new("assistant", "a", json!({"name":"A"}))).unwrap();
        for (id, title, global, owner) in [
            ("global", "G", Some(true), None),
            ("owned", "O", Some(false), Some("a")),
            ("orphan", "X", Some(false), Some("missing")),
            ("ownerless", "Y", Some(false), None),
        ] {
            doc.push(Entity::new("quick_phrase", id, json!({
                "title":title, "content":title.to_lowercase(),
                "is_global":global, "assistant_id":owner
            }))).unwrap();
        }
        let out = output(&mut doc, false);
        let titles: HashSet<_> = out["quickMessages"].as_array().unwrap().iter()
            .filter_map(|v| v["title"].as_str()).collect();
        assert!(titles.contains("G") && titles.contains("O"));
        assert!(!titles.contains("X") && !titles.contains("Y"));
        assert!(doc.diagnostics.iter().any(|d| d.code == "identity_reference_unresolved"
            && d.category == "quick phrase owner" && d.count == 2));
    }

    #[test]
    fn drift_disabled_feature_gates_suppress_model_ids() {
        let mut doc = Document::new("kelivo");
        doc.push(Entity::new("provider", "p", json!({
            "type":"openai", "name":"P", "api_key":"example", "enable":true
        }))).unwrap();
        drift_model(&mut doc, "p", "logical", "request");
        doc.push(Entity::new("assistant", "a", json!({
            "name":"A", "provider_id":"p", "model_id":"logical", "enable":true
        }))).unwrap();
        doc.push(Entity::new("conversation", "c", json!({
            "title":"C", "assistant_id":"a",
            "chat_model_provider":"p", "chat_model_id":"logical",
            "extras":{"config":{"chatModelId":"p::logical","chatModelProvider":"p"}}
        }))).unwrap();
        for (key, value) in [
            ("selected_model_v1", json!("p::logical")),
            ("ocr_model_v1", json!("p::logical")),
            ("ocr_enabled_v1", json!(false)),
            ("per_chat_model_enabled_v1", json!(false)),
        ] {
            doc.push(Entity::new("preference", key, json!({"value":value}))).unwrap();
        }
        let out = output(&mut doc, false);
        assert!(out.get("ocrModelId").is_none());
        assert_eq!(out["chatModelId"], out["providers"][0]["models"][0]["id"]);
        let conversation = doc.of("conversation").next().unwrap();
        assert!(conversation.data.get("chat_model_id").is_none());
        assert!(conversation.data.get("chat_model_provider").is_none());
        assert!(conversation.data["extras"]["config"].get("chatModelId").is_none());
        assert!(doc.diagnostics.iter().any(|d| d.severity == Severity::Loss
            && d.category == "preference"));

        let mut enabled = Document::new("kelivo");
        enabled.push(Entity::new("provider", "p", json!({
            "type":"openai", "name":"P", "api_key":"example", "enable":true
        }))).unwrap();
        drift_model(&mut enabled, "p", "logical", "request");
        enabled.push(Entity::new("preference", "ocr_model_v1", json!({"value":"p::logical"}))).unwrap();
        enabled.push(Entity::new("preference", "ocr_enabled_v1", json!({"value":true}))).unwrap();
        let out = output(&mut enabled, false);
        assert_eq!(out["ocrModelId"], out["providers"][0]["models"][0]["id"]);
    }
}
