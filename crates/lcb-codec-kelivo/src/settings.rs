//! Kelivo's settings mirror. A business row has a stable database identity even
//! when its payload has no ID. Keep that identity outside the payload; both the
//! SQLite writer and the manifest consume `row_ids` in the same order as `encode`.
use chrono::{DateTime, SecondsFormat, Utc};
use lcb_core::{parse_ms, scoped_id, Diagnostic, Document, Entity, Error};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

const PROVIDERS: &str = "provider_configs_v1";
const ORDER: &str = "providers_order_v1";
const SUBAGENT_MODELS: &str = "subagent_models_v1";
const OLD_MEMORY: &str = "assistant_memories_v1";
const ASR: &str = "asr_services_v1";
const ENV: &str = "environment_variables_v1";
const INSTRUCTIONS: &str = "instruction_injections_active_ids_by_assistant_v1";
const BOOKS: &str = "world_books_active_ids_by_assistant_v1";

pub(crate) const KINDS: &[&str] = &[
    "assistant", "provider", "model", "preference", "provider_group", "mcp_server",
    "world_book", "memory_entry", "quick_phrase", "search_service", "speech_service",
    "instruction", "assistant_tag", "workspace", "skill", "group_chat", "user_profile_field",
    "compression_template", "compression_recipe", "environment_variable",
];

// ASR and environment variables are list-valued preferences, not SQL business lists.
const LISTS: &[(&str, &str)] = &[
    ("assistants_v1", "assistant"), ("provider_groups_v1", "provider_group"),
    ("mcp_servers_v1", "mcp_server"), ("world_books_v1", "world_book"),
    (OLD_MEMORY, "memory_entry"), ("memory_entries_v1", "memory_entry"),
    ("quick_phrases_v1", "quick_phrase"), ("search_services_v1", "search_service"),
    ("tts_services_v1", "speech_service"), (ASR, "speech_service"),
    ("instruction_injections_v1", "instruction"), ("assistant_tags_v1", "assistant_tag"),
    ("workspaces_v1", "workspace"), ("skills_v1", "skill"), ("group_chats_v1", "group_chat"),
    ("user_profile_fields_v1", "user_profile_field"), (ENV, "environment_variable"),
    ("compression_templates_v1", "compression_template"),
    ("compression_recipes_v1", "compression_recipe"),
];

fn list_kind(key: &str) -> Option<&'static str> {
    LISTS.iter().find_map(|&(k, kind)| (k == key).then_some(kind))
}

/// Matches BackupContentFilter, including cases that are not named after their category.
pub(crate) fn scope(key: &str) -> &'static str {
    match key {
        ENV => "environmentVariables",
        "assistants_v1" | "current_assistant_id_v1" | "orphaned_conversations_assistant_id_v1" => "assistants",
        "selected_model_v1" | "pinned_models_v1" | SUBAGENT_MODELS | "reasoning_choice_by_model_v1"
        | "model_selector_collapsed_groups_v1" => "providers",
        OLD_MEMORY | "user_profile_fields_v1" => "memories",
        "compression_templates_v1" | "compression_recipes_v1" => "instructions",
        _ => [
            ("assistant_tag", "assistants"), ("provider", "providers"), ("mcp_", "mcp"),
            ("world_books_", "worldBooks"), ("memory_", "memories"), ("group_chats_", "chats"),
            ("skills_", "skills"), ("workspaces_", "workspaces"), ("quick_phrases_", "quickPhrases"),
            ("instruction_injection", "instructions"), ("search_", "searchServices"),
            ("tts_", "speechServices"), ("asr_", "speechServices"),
        ].into_iter().find_map(|(prefix, name)| key.starts_with(prefix).then_some(name)).unwrap_or("settings"),
    }
}

fn selected(doc: &Document, key: &str) -> bool {
    !doc.native["manifest"]["scope"].is_object() || doc.scope.contains(scope(key))
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Kelivo settings value or business row binding")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Conflicting Kelivo business identities")
}

fn decoded(value: &Value) -> Result<Value, Error> {
    match value.as_str() {
        Some(s) => serde_json::from_str(s).map_err(|_| invalid()),
        None => Ok(value.clone()),
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(data: &'a Value, key: &str) -> &'a str {
    data[key].as_str().unwrap_or("")
}

fn loss(diagnostics: &mut Vec<Diagnostic>, category: &str, count: usize, detail: &str) {
    if count != 0 {
        diagnostics.push(Diagnostic::loss("unsupported_data", category, detail).counted(count));
    }
}

fn generated_id(key: &str, index: usize, row: &Value) -> Result<String, Error> {
    let mut digest = Sha256::new();
    digest.update(format!("{key}\0{index}\0"));
    serde_json::to_writer(&mut digest, row)?;
    Ok(format!("generated_{}", &format!("{:x}", digest.finalize())[..32]))
}

// Portable fields are authoritative even when explicitly cleared. Keep only
// truly native fields outside this table, so edits cannot revive old bindings.
fn fields(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "provider" => &[("name", "name"), ("base_url", "baseUrl"), ("api_key", "apiKey"),
            ("type", "providerType"), ("enable", "enabled")],
        "model" => &[("name", "name"), ("api_model_id", "apiModelId"), ("type", "type"),
            ("input", "input"), ("output", "output"), ("abilities", "abilities")],
        "assistant" => &[("name", "name"), ("system_prompt", "systemPrompt"), ("enable", "enableMemory"),
            ("allow_conversation_system_prompt", "allowConversationSystemPrompt"), ("avatar", "avatar"),
            ("provider_id", "chatModelProvider"), ("model_id", "chatModelId"), ("mcp_ids", "mcpServerIds"),
            ("workspace_id", "defaultWorkspaceId"), ("skill_ids", "skillIds"), ("tools", "localToolIds"),
            ("subagent_ids", "subagentTargetIds"), ("subagent_provider_id", "subagentModelProvider"),
            ("subagent_model_id", "subagentModelId"), ("temperature", "temperature"), ("top_p", "topP"),
            ("max_tokens", "maxTokens"), ("message_template", "messageTemplate"),
            ("search_enabled", "searchEnabled"), ("stream_output", "streamOutput"), ("background", "background"),
            ("preset_messages", "presetMessages"), ("custom_headers", "customHeaders"),
            ("custom_body", "customBody"), ("enable_proactive_care", "enableProactiveCare"),
            ("proactive_care_prompt", "proactiveCarePrompt"),
            ("proactive_care_decision_prompt", "proactiveCareDecisionPrompt"),
            ("proactive_care_decision_history_limit", "proactiveCareDecisionHistoryMessageLimit")],
        "memory_entry" => &[("scope", "scope"), ("assistant_id", "assistantId"), ("type", "type"),
            ("status", "status"), ("content", "content"), ("source", "source"), ("created_us", "createdAt"),
            ("updated_us", "updatedAt"), ("related_ids", "relatedIds")],
        "mcp_server" => &[("name", "name"), ("enable", "enabled"), ("transport", "transport"),
            ("url", "url"), ("headers", "headers"), ("command", "command"), ("args", "args"),
            ("env", "env"), ("working_directory", "workingDirectory"), ("tools", "tools")],
        "workspace" => &[("name", "name"), ("kind", "kind"), ("host_path", "hostPath"),
            ("shell_needs_approval", "shellNeedsApproval"), ("default_cwd", "defaultCwd"),
            ("disabled_tools", "disabledTools")],
        "group_chat" => &[("name", "name"), ("member_ids", "memberIds"), ("avatar", "avatar"),
            ("max_speaker_turns", "maxSpeakerTurns")],
        "instruction" => &[("title", "title"), ("prompt", "prompt"), ("group", "group")],
        "world_book" => &[("name", "name"), ("description", "description"), ("enable", "enabled"), ("entries", "entries")],
        "quick_phrase" => &[("title", "title"), ("content", "content"), ("assistant_id", "assistantId"), ("is_global", "isGlobal")],
        "skill" => &[("name", "name"), ("enable", "enabled"), ("source", "source"), ("use_count", "useCount")],
        "environment_variable" => &[("name", "name"), ("value", "value"), ("note", "note")],
        "compression_template" => &[("name", "name"), ("prompt", "prompt"), ("scene", "scene"), ("output_language", "outputLanguage")],
        "compression_recipe" => &[("name", "name"), ("focus", "focus"), ("template", "template"), ("settings", "settings")],
        "user_profile_field" => &[("value", "value"), ("updated_us", "updatedAt")],
        "search_service" | "speech_service" => &[("name", "name"), ("enable", "enabled"), ("api_key", "apiKey"), ("base_url", "baseUrl")],
        _ => &[("name", "name")],
    }
}

fn unpack(kind: &str, mut raw: Value) -> Result<Value, Error> {
    if !raw.is_object() { return Err(invalid()); }
    let mut data = json!({});
    for &(field, key) in fields(kind) {
        if let Some(value) = raw.get(key) { data[field] = value.clone(); }
    }
    match kind {
        "assistant" => {
            data["use_global"] = false.into();
            if let Some(preset) = raw.get("presetMessages") {
                let value = if preset.is_string() { decoded(preset)? } else { preset.clone() };
                if !value.is_array() && !value.is_null() { return Err(invalid()); }
                raw["presetMessages"] = value.clone();
                data["preset_messages"] = value;
            }
        }
        "workspace" | "group_chat" | "skill" => {
            for (key, field) in [("createdAt", "created_ms"), ("updatedAt", "updated_ms"),
                ("lastUsedAt", "last_used_ms"), ("installedAt", "installed_ms")] {
                if let Some(ms) = parse_ms(&raw[key]) { data[field] = ms.into(); }
            }
        }
        _ => {}
    }
    data["native"] = raw;
    Ok(data)
}

fn provider(doc: &mut Document, id: &str, raw: Value) -> Result<(), Error> {
    if !raw.is_object() || id.trim().is_empty() { return Err(invalid()); }
    if raw.get("models").is_some_and(|v| !v.is_array() && !v.is_null())
        || raw.get("modelOverrides").is_some_and(|v| !v.is_object() && !v.is_null()) { return Err(invalid()); }
    for model in items(&raw["models"]) {
        let logical = model.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)?;
        let mut data = match raw["modelOverrides"].get(logical) {
            Some(value) => unpack("model", value.clone())?,
            None => json!({}),
        };
        data["provider_id"] = id.into();
        data["model_id"] = logical.into();
        doc.push(Entity::new("model", scoped_id(id, logical), data))?;
    }
    let mut data = unpack("provider", raw)?;
    data["preference_key"] = id.into();
    doc.push(Entity::new("provider", id, data))
}

fn list_row(doc: &mut Document, key: &str, id: &str, row: Value) -> Result<(), Error> {
    let kind = list_kind(key).ok_or_else(invalid)?;
    if id.trim().is_empty() { return Err(invalid()); }
    if key != OLD_MEMORY && row["id"].as_str().is_some_and(|s| !s.is_empty() && s != id) {
        return Err(conflict());
    }
    let mut data = unpack(kind, row)?;
    match kind {
        "speech_service" => data["type"] = if key == ASR { "asr" } else { "tts" }.into(),
        "memory_entry" => {
            let legacy = key == OLD_MEMORY;
            if !data["content"].is_string() { return Err(invalid()); }
            if legacy { data["legacy"] = true.into(); }
            for (field, default) in [("scope", "assistant"), ("status", "active"), ("source", "manual"), ("type", "instruction")] {
                if data[field].is_null() { data[field] = default.into(); }
            }
            if data["scope"] == "global" {
                if !data["assistant_id"].is_null() { return Err(invalid()); }
            } else if data["scope"] != "assistant" || text(&data, "assistant_id").trim().is_empty() { return Err(invalid()); }
            if !matches!(text(&data, "status"), "active" | "archived") { return Err(invalid()); }
        }
        "workspace" | "skill" if matches!(id, "." | "..") || id.contains(['/', '\\', '\0']) => return Err(invalid()),
        "environment_variable" => {
            if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || id.as_bytes()[0].is_ascii_digit()
                || text(&data, "value").is_empty() || text(&data, "value").contains('\0') { return Err(invalid()); }
        }
        _ => {}
    }
    doc.push(Entity::new(kind, id, data))
}

fn list(doc: &mut Document, key: &str, raw: &Value) -> Result<(), Error> {
    let Value::Array(rows) = decoded(raw)? else { return Err(invalid()) };
    let ids = doc.native["manifest"]["businessEntityRowIds"].get(key).cloned();
    if let Some(ids) = &ids {
        if !ids.is_array() || items(ids).len() != rows.len() { return Err(invalid()); }
    }
    for (index, row) in rows.into_iter().enumerate() {
        let declared = ids.as_ref().map(|ids| ids[index].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(invalid)).transpose()?;
        let payload_id = match &row[if key == ENV { "name" } else { "id" }] {
            Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
            Value::Number(id) if key == OLD_MEMORY => Some(id.to_string()),
            Value::Null | Value::String(_) if key != ENV => None,
            _ => return Err(invalid()),
        };
        if let (Some(id), Some(row_id)) = (payload_id.as_deref(), declared) {
            if id != row_id { return Err(conflict()); }
        }
        let id = match payload_id {
            Some(id) => id,
            None => match declared { Some(id) => id.into(), None => generated_id(key, index, &row)? },
        };
        list_row(doc, key, &id, row)?;
    }
    Ok(())
}

fn preference(doc: &mut Document, key: &str, mut value: Value) -> Result<(), Error> {
    if matches!(key, ORDER | "pinned_models_v1") {
        if value.is_string() { value = decoded(&value)?; }
        if !value.is_array() { return Err(invalid()); }
    }
    if !(value.is_string() || value.is_boolean() || value.is_number()
        || value.as_array().is_some_and(|a| a.iter().all(Value::is_string))) { return Err(invalid()); }
    // Kelivo stores JSON pairs in a string. Either ID can contain `::`, so
    // expose both fields to the merge mapper without joining or splitting them.
    // Preserve unrecognized strings as opaque preferences, as older backups did.
    if key == SUBAGENT_MODELS {
        if let Some(routes) = value.as_str().and_then(|s| serde_json::from_str::<Vec<[String; 2]>>(s).ok()) {
            value = Value::Array(routes.into_iter().map(|[provider, model]| {
                let mut route = json!({});
                route["provider_id"] = provider.into();
                route["model_id"] = model.into();
                route
            }).collect());
        }
    }
    if matches!(key, INSTRUCTIONS | BOOKS | "assistant_tag_map_v1" | "provider_group_map_v1"
        | "provider_group_collapsed_v1" | "assistant_tag_collapsed_v1") {
        value = decoded(&value)?;
        let map = value.as_object().ok_or_else(invalid)?;
        if !map.values().all(|v| match key {
            INSTRUCTIONS | BOOKS => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
            "assistant_tag_map_v1" | "provider_group_map_v1" => v.is_string(),
            _ => v.is_boolean(),
        }) { return Err(invalid()); }
    } else if key == "compression_defaults_v1" {
        value = decoded(&value)?;
        if !value.is_object() || value["providerId"].is_null() != value["modelId"].is_null() { return Err(invalid()); }
    }
    let mut data = json!({});
    data["value"] = value;
    doc.push(Entity::new("preference", key, data))
}

pub(crate) fn decode(doc: &mut Document, settings: &Value) -> Result<(), Error> {
    let object = settings.as_object().ok_or_else(invalid)?;
    if let Some(ids) = doc.native["manifest"]["businessEntityRowIds"].as_object() {
        for (key, list) in ids {
            if selected(doc, key) && list_kind(key).is_some() && !items(list).is_empty() && !object.contains_key(key) {
                return Err(invalid());
            }
        }
    }
    if !doc.native["manifest"]["scope"].is_object() { doc.scope.insert("settings".into()); }
    for (key, value) in object {
        if !selected(doc, key) { continue; }
        doc.scope.insert(scope(key).into());
        if key == PROVIDERS {
            let Value::Object(rows) = decoded(value)? else { return Err(invalid()) };
            for (id, raw) in rows { provider(doc, &id, raw)?; }
        } else if list_kind(key).is_some() {
            list(doc, key, value)?;
        } else {
            preference(doc, key, value.clone())?;
        }
    }
    Ok(())
}

/// Decode a SQL row in the temporary business snapshot, before `overlay`.
pub(crate) fn decode_row(doc: &mut Document, key: &str, id: &str, raw: Value) -> Result<(), Error> {
    if !selected(doc, key) { return Ok(()); }
    doc.scope.insert(scope(key).into());
    match key {
        PROVIDERS => provider(doc, id, raw),
        ASR | ENV => list(doc, key, &raw),
        _ if list_kind(key).is_some() => list_row(doc, key, id, raw),
        _ => preference(doc, key, raw),
    }
}

/// Keep SQL sort order and authority without scanning the mirror once per row.
/// Settings-only fallbacks travel after the ordered database records. A provider
/// row replaces *all* its models; an order-only row has no provider at all.
pub(crate) fn overlay(doc: &mut Document, mut staged: Document) -> Result<(), Error> {
    let prefs = &staged.native["business_rows"]["preference_rows"];
    let ids: HashSet<_> = staged.entities.iter().map(|e| (e.kind.as_str(), e.id.as_str())).collect();
    let mut providers: HashSet<_> = staged.of("provider").map(|p| p.id.as_str()).collect();
    if let Some(order) = staged.find("preference", ORDER) {
        providers.extend(items(&order.data["value"]).iter().filter_map(Value::as_str));
    }
    let asr = prefs.get(ASR).is_some();
    let env = prefs.get(ENV).is_some();
    doc.entities.retain(|e| {
        !ids.contains(&(e.kind.as_str(), e.id.as_str())) && match e.kind.as_str() {
            "provider" => !providers.contains(e.id.as_str()),
            "model" => !providers.contains(text(&e.data, "provider_id")),
            "speech_service" => !asr || e.data["type"] != "asr",
            "environment_variable" => !env,
            _ => true,
        }
    });
    if let Some(rows) = staged.native.get_mut("business_rows") {
        doc.native["business_rows"] = rows.take();
    }
    doc.scope.append(&mut staged.scope);
    doc.diagnostics.append(&mut staged.diagnostics);
    // Both documents were checked on insertion. Rebuild positions by appending
    // the surviving rows to the existing indexed SQL view, then swap vectors.
    for e in doc.entities.drain(..) { staged.push(e)?; }
    doc.entities = staged.entities;
    Ok(())
}

fn belongs(e: &Entity, key: &str) -> bool {
    if list_kind(key) != Some(e.kind.as_str()) { return false; }
    match e.kind.as_str() {
        "memory_entry" => (e.data["legacy"] == true) == (key == OLD_MEMORY),
        "speech_service" => (e.data["type"] == "asr") == (key == ASR),
        "environment_variable" => !text(&e.data, "value").is_empty(),
        _ => true,
    }
}

pub(crate) fn row_ids<'a>(doc: &'a Document, key: &str) -> Vec<&'a str> {
    if matches!(key, ASR | ENV) { return Vec::new(); }
    doc.entities.iter().filter(|e| belongs(e, key)).map(|e| e.id.as_str()).collect()
}

fn iso(ms: i64) -> Result<String, Error> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true)).ok_or_else(invalid)
}

fn pack(e: &Entity) -> Value {
    let mut row = e.data["native"].as_object().cloned().unwrap_or_default();
    for &(field, key) in fields(&e.kind) {
        match e.data.get(field) {
            Some(value) => { row.insert(key.into(), value.clone()); }
            None => { row.remove(key); }
        }
    }
    Value::Object(row)
}

fn wire_row(e: &Entity, key: &str, legacy: bool) -> Result<Value, Error> {
    let mut row = pack(e);
    // Legacy assistant memories have numeric payload IDs and independent SQL IDs.
    if key == OLD_MEMORY {
        let object = row.as_object_mut().ok_or_else(invalid)?;
        for &(_, name) in fields("memory_entry") {
            if !matches!(name, "assistantId" | "content") && e.data["native"].get(name).is_none() {
                object.remove(name);
            }
        }
        if let Ok(number) = e.id.parse::<i64>() { object.insert("id".into(), number.into()); }
        else { object.remove("id"); }
    } else if key != ENV && (legacy || row.get("id").is_some() || !e.data["native"].is_object()
        || matches!(e.kind.as_str(), "memory_entry" | "skill" | "workspace" | "group_chat"
            | "user_profile_field" | "compression_template" | "compression_recipe")) {
        row["id"] = e.id.as_str().into();
    }
    match e.kind.as_str() {
        "compression_template" | "compression_recipe" => {
            if row["formatVersion"].is_null() { row["formatVersion"] = 1.into(); }
            if row["formatVersion"] != 1 { return Err(invalid()); }
            if row["name"].is_null() { row["name"] = e.id.as_str().into(); }
            let template = if e.kind == "compression_recipe" { &row["template"] } else { &row };
            if text(&row, "name").trim().is_empty() || text(template, "name").trim().is_empty()
                || text(template, "prompt").trim().is_empty() || text(template, "prompt").encode_utf16().count() > 200_000
                || template["formatVersion"] != 1 || !template["id"].is_string()
                || (e.kind == "compression_recipe" && !row["settings"].is_object()) { return Err(invalid()); }
        }
        "workspace" | "group_chat" | "skill" => {
            if matches!(e.kind.as_str(), "workspace" | "skill") && (matches!(e.id.as_str(), "." | "..")
                || e.id.contains(['/', '\\', '\0'])) { return Err(invalid()); }
            for (name, field) in [("createdAt", "created_ms"), ("updatedAt", "updated_ms"),
                ("lastUsedAt", "last_used_ms"), ("installedAt", "installed_ms")] {
                if let Some(ms) = e.data[field].as_i64() {
                    if parse_ms(&row[name]) != Some(ms) { row[name] = iso(ms)?.into(); }
                } else if parse_ms(&row[name]).is_some() {
                    row.as_object_mut().ok_or_else(invalid)?.remove(name);
                }
            }
            if e.kind == "group_chat" {
                for key in ["createdAt", "updatedAt"] {
                    if row[key].is_null() { row[key] = iso(0)?.into(); }
                }
            }
        }
        "memory_entry" if key != OLD_MEMORY => {
            if text(&row, "content").trim().is_empty() || !matches!(text(&row, "status"), "active" | "archived" | "")
                || !matches!(text(&row, "type"), "identity" | "workflow" | "voice" | "instruction")
                || !matches!(text(&row, "source"), "manual" | "tool" | "extracted" | "distilled" | "")
                || match text(&row, "scope") {
                    "global" => !row["assistantId"].is_null(),
                    "assistant" => text(&row, "assistantId").trim().is_empty(),
                    _ => true,
                } { return Err(invalid()); }
            for (key, ms) in [("createdAt", "created_ms"), ("updatedAt", "updated_ms")] {
                if row[key].is_null() {
                    row[key] = e.data[ms].as_i64().unwrap_or(0).checked_mul(1000).ok_or_else(invalid)?.into();
                }
            }
        }
        _ => {}
    }
    Ok(row)
}

fn encode_providers(doc: &Document, output: &mut Value) -> Result<(), Error> {
    let mut by_provider = HashMap::<&str, Vec<&Entity>>::new();
    for model in doc.of("model") {
        by_provider.entry(text(&model.data, "provider_id")).or_default().push(model);
    }
    let mut configs = Map::new();
    for p in doc.of("provider") {
        let mut row = pack(p);
        if p.data["new_oauth_session"] == true && row["oauthCredentials"].is_object() {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| Error::new("storage.unavailable", "Account identity generation failed"))?;
            bytes[6] = bytes[6] & 0x0f | 0x40;
            bytes[8] = bytes[8] & 0x3f | 0x80;
            row["oauthCredentials"]["sessionId"] = Uuid::from_bytes(bytes).to_string().into();
        }
        // Some built-ins store an internal name different from their preference
        // key. Do not use it to look up models or to rewrite foreign references.
        if !p.data["native"].is_object() || p.data["preference_key"].as_str().is_some_and(|id| id != p.id) {
            row["id"] = p.id.as_str().into();
        }
        let mut overrides = match row["modelOverrides"].take() { Value::Object(map) => map, _ => Map::new() };
        for name in items(&row["models"]).iter().filter_map(Value::as_str) { overrides.remove(name); }
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for m in by_provider.remove(p.id.as_str()).unwrap_or_default() {
            let name = text(&m.data, "model_id");
            if name.is_empty() || !seen.insert(name) { return Err(conflict()); }
            names.push(Value::from(name));
            let value = pack(m);
            if m.data["native"].is_object() || value.as_object().is_some_and(|o| !o.is_empty()) {
                overrides.insert(name.into(), value);
            }
        }
        row["models"] = Value::Array(names);
        if !overrides.is_empty() || p.data["native"].get("modelOverrides").is_some() {
            row["modelOverrides"] = Value::Object(overrides);
        } else {
            row.as_object_mut().ok_or_else(invalid)?.remove("modelOverrides");
        }
        configs.insert(p.id.clone(), row);
    }
    if !by_provider.is_empty() { return Err(conflict()); }
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    if let Some(pref) = doc.find("preference", ORDER) {
        for id in items(&pref.data["value"]).iter().filter_map(Value::as_str) {
            if !id.is_empty() && (configs.contains_key(id) || !doc.dirty.contains(&("provider".into(), id.into())))
                && seen.insert(id) { order.push(Value::from(id)); }
        }
    }
    for id in configs.keys() {
        if seen.insert(id) { order.push(Value::from(id.as_str())); }
    }
    if !configs.is_empty() || doc.native["settings"].get(PROVIDERS).is_some() || doc.dirty.iter().any(|(k, _)| k == "provider") {
        output[PROVIDERS] = serde_json::to_string(&configs)?.into();
    }
    if !order.is_empty() || doc.find("preference", ORDER).is_some() { output[ORDER] = order.into(); }
    Ok(())
}

fn cuplivo_only(key: &str) -> bool {
    matches!(key, "group_chats_v1" | "compression_templates_v1" | "compression_recipes_v1"
        | "sidebar_sync_entry_v1" | "harness_auto_open_assistant_id_v1"
        | "chat_owner_order_v1") || key.starts_with("manual_compress_") || key.starts_with("proactive_care_")
        || key.starts_with("group_chat_") || key.starts_with("group_director_")
}

fn model_preference(doc: &Document, value: &Value) -> Value {
    if let Some(pair) = value.as_str() {
        if pair.is_empty() || pair.contains("::") { return value.clone(); }
    }
    let binding = if let Some(id) = value.as_str() {
        let Some(model) = doc.find("model", id) else { return Value::Null };
        &model.data
    } else { value };
    let (provider, model) = (text(binding, "provider_id"), text(binding, "model_id"));
    if provider.is_empty() || model.is_empty() { return Value::Null; }
    format!("{provider}::{model}").into()
}

pub(crate) fn encode(doc: &Document, target: &str, legacy: bool) -> Result<Value, Error> {
    let mut output = json!({});
    for e in doc.of("preference") {
        let key = e.id.as_str();
        if key == ORDER || device_preference(key) || !doc.scope.contains(scope(key)) || (target == "kelivo" && cuplivo_only(key)) { continue; }
        if key == PROVIDERS || list_kind(key).is_some() { return Err(conflict()); }
        let value = &e.data["value"];
        if value.is_null() { continue; }
        if key == SUBAGENT_MODELS && value.is_array() {
            let routes = items(value).iter().map(|route| Ok([
                route["provider_id"].as_str().ok_or_else(invalid)?,
                route["model_id"].as_str().ok_or_else(invalid)?,
            ])).collect::<Result<Vec<_>, Error>>()?;
            output[key] = serde_json::to_string(&routes)?.into();
        } else if key.ends_with("_model_v1") && !key.ends_with("_by_model_v1") {
            let model = model_preference(doc, value);
            if !model.is_null() { output[key] = model; }
        } else if value.is_object() || value.as_array().is_some_and(|a| !a.iter().all(Value::is_string)) {
            output[key] = serde_json::to_string(value)?.into();
        } else {
            output[key] = value.clone();
        }
    }
    if doc.scope.contains("providers") { encode_providers(doc, &mut output)?; }
    for &(key, kind) in LISTS {
        if !doc.scope.contains(scope(key)) || (target == "kelivo" && cuplivo_only(key)) { continue; }
        let mut rows = Vec::new();
        for e in doc.of(kind).filter(|e| belongs(e, key)) {
            rows.push(wire_row(e, key, legacy)?);
        }
        if !rows.is_empty() || doc.native["settings"].get(key).is_some()
            || (doc.dirty.iter().any(|(k, _)| k == kind) && doc.of(kind).next().is_none()) {
            output[key] = serde_json::to_string(&rows)?.into();
        }
    }
    Ok(output)
}

// Cross-family conversion is deliberately allow-listed. Foreign native records
// are consumed here, never by the writer (which may later see a merged graph).
fn prompt(input: &str) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{?([a-zA-Z_]+)\}\}?").unwrap());
    VAR.replace_all(input, |capture: &regex::Captures<'_>| {
        let name = match &capture[1] {
            "char" => "assistant_name",
            "user" => "nickname",
            key @ ("cur_date" | "cur_time" | "cur_datetime" | "model_id" | "model_name"
                | "locale" | "timezone" | "system_version" | "device_info" | "battery_level"
                | "nickname" | "assistant_name") => key,
            _ => return capture[0].to_owned(),
        };
        format!("{{{name}}}")
    }).into_owned()
}

fn pairs(value: &Value, field: &str) -> Value {
    let mut rows = Vec::new();
    for entry in items(value) {
        let Some(key) = entry["name"].as_str().or_else(|| entry["key"].as_str()).filter(|s| !s.is_empty()) else { continue };
        if let Some(value) = entry["value"].as_str() {
            rows.push(json!({(field):key, "value": value}));
        }
    }
    Value::Array(rows)
}

fn oauth(value: &Value) -> Option<Value> {
    if value.get("requiresLogin").is_some_and(|v| v != false) || text(value, "accessToken").trim().is_empty()
        || text(value, "refreshToken").trim().is_empty() { return None; }
    let expiry = value["expiresAt"].as_i64().filter(|ms| *ms > 0)?;
    let mut account = json!({"accessToken":value["accessToken"], "refreshToken":value["refreshToken"],
        "expiresAt":iso(expiry).ok()?, "requiresLogin":false});
    for key in ["accountId", "email", "plan"] {
        if value[key].is_string() { account[key] = value[key].clone(); }
    }
    Some(account)
}

fn project_provider(e: &mut Entity, room: bool, diagnostics: &mut Vec<Diagnostic>) -> bool {
    let data = &mut e.data;
    let raw = data["native"].take();
    let kind = data["type"].as_str().or_else(|| raw["type"].as_str()).unwrap_or("openai").to_ascii_lowercase();
    let mut row = json!({"id":e.id, "customHeaders":pairs(&raw["customHeaders"], "name"),
        "customBody":pairs(&raw["customBodies"], "key")});
    let auth = match kind.as_str() {
        "openai" | "openai-compatible" | "openai-response" | "openai-responses" | "openai_compatible" | "" => "openai",
        "google" | "gemini" | "google-generative-ai" | "google-generativeai" => "google",
        "claude" | "anthropic" => "claude",
        "chatgpt" | "grok" if room => kind.as_str(),
        _ => return false,
    };
    let keys = items(&data["api_keys"]);
    let active_keys = keys.iter().filter(|entry| entry["isEnabled"] != false && !text(entry, "key").is_empty()).count();
    if raw["multiKeyEnabled"] == true || active_keys > 1
        || ["authType", "authKind"].iter().any(|&key| raw[key].as_str().is_some_and(|kind| {
            !matches!(kind, "apiKey" | "api_key" | "apikey" | "none")
                && !(kind == "oauth" && matches!(auth, "chatgpt" | "grok"))
                && !(kind == "serviceAccount" && raw["useServiceAccount"] == true)
        }))
        || (raw["useServiceAccount"] == true && auth != "google")
        || (!raw["credential"].is_null() && !matches!(auth, "chatgpt" | "grok")) { return false; }
    loss(diagnostics, "provider auth", keys.len() - active_keys, "Inactive alternative API keys were omitted.");
    if !raw["apiKeys"].is_null() && room {
        loss(diagnostics, "provider auth", items(&raw["apiKeys"]).len(), "Inactive alternative API keys were omitted.");
    }
    match auth {
        "chatgpt" | "grok" => {
            data["api_key"] = "".into();
            data["base_url"] = if auth == "chatgpt" { "https://chatgpt.com/backend-api/codex" } else { "https://api.x.ai/v1" }.into();
            row["oauthProvider"] = auth.into();
            row["useResponseApi"] = true.into();
            if let Some(account) = oauth(&raw["credential"]) {
                row["oauthCredentials"] = account;
                // Generate the target-local cache identity only after credential
                // exclusion and merging; it must not change merge equivalence.
                data["new_oauth_session"] = true.into();
            } else if !raw["credential"].is_null() {
                loss(diagnostics, "oauth credential", 1, "An incomplete or signed-out account remains signed out.");
            }
        }
        "google" => {
            row["vertexAI"] = (raw["vertexAI"] == true || raw["useServiceAccount"] == true).into();
            if raw["useServiceAccount"] == true {
                if !room || ["privateKey", "serviceAccountEmail", "projectId"].iter().any(|k| text(&raw, k).trim().is_empty()) {
                    return false;
                }
                row["serviceAccountJson"] = json!({"type":"service_account", "private_key":raw["privateKey"],
                    "client_email":raw["serviceAccountEmail"], "project_id":raw["projectId"],
                    "private_key_id":text(&raw,"privateKeyId"), "location":text(&raw,"location")}).to_string().into();
            }
            for key in ["location", "projectId"] {
                if raw[key].is_string() { row[key] = raw[key].clone(); }
            }
        }
        "claude" => {
            row["claudePromptCachingEnabled"] = (raw["promptCaching"] == true).into();
            row["claudePromptCachingTtl"] = if matches!(text(&raw, "promptCacheTtl"), "1h" | "ONE_HOUR") { "1h" } else { "5m" }.into();
        }
        _ => {
            row["chatPath"] = raw["chatCompletionsPath"].as_str().filter(|s| !s.is_empty()).unwrap_or("/chat/completions").into();
            row["useResponseApi"] = (raw["useResponseApi"] == true || matches!(kind.as_str(), "openai-response" | "openai-responses")).into();
        }
    }
    let quota = &raw["quotaQuery"];
    if quota.is_object() {
        let url = text(quota, "url");
        row["balanceEnabled"] = (quota["enabled"] == true).into();
        row["balanceApiPath"] = url.strip_prefix("{{baseUrl}}").unwrap_or(url).into();
        row["balanceResultPath"] = quota["resultPath"].as_str().unwrap_or("data.total_usage").into();
        row["balanceHeaders"] = pairs(&quota["headers"], "name");
        if quota["body"].is_string() { row["balanceBody"] = quota["body"].clone(); }
        match text(quota, "method") {
            method @ ("GET" | "POST") => row["balanceMethod"] = method.into(),
            "" => (),
            _ => {
                row["balanceEnabled"] = false.into();
                loss(diagnostics, "quota query", 1, "An unsupported quota request method was disabled.");
            }
        }
    }
    data["type"] = if matches!(auth, "chatgpt" | "grok") { "openai" } else { auth }.into();
    data["preference_key"] = e.id.as_str().into();
    data["native"] = row;
    true
}

fn project_model(e: &mut Entity, diagnostics: &mut Vec<Diagnostic>) -> bool {
    let data = &mut e.data;
    let raw = data["native"].take();
    if !raw["providerOverwrite"].is_null() || text(data, "model_id").is_empty() { return false; }
    if text(data, "api_model_id").is_empty() { data["api_model_id"] = data["model_id"].clone(); }
    if text(data, "name").is_empty() { data["name"] = data["model_id"].clone(); }
    let ty = data["type"].as_str().or_else(|| raw["type"].as_str()).unwrap_or("chat").to_ascii_lowercase();
    let ty = match ty.as_str() {
        "chat" | "image" | "embedding" => ty.as_str(),
        "embeddings" => "embedding",
        _ => return false,
    };
    data["type"] = ty.into();
    for (wire, key) in [("inputModalities", "input"), ("outputModalities", "output"), ("abilities", "abilities")] {
        let values = if data[key].is_array() { &data[key] } else { &raw[wire] };
        let mut lower: Vec<Value> = items(values).iter().filter_map(Value::as_str).map(|s| Value::from(s.to_ascii_lowercase())).collect();
        if ty == "embedding" && key != "input" {
            if key == "abilities" { loss(diagnostics, "model abilities", lower.len(), "Embedding models cannot advertise chat tools."); }
            data.as_object_mut().unwrap().remove(key);
            continue;
        }
        if key != "abilities" && lower.is_empty() { lower.push("text".into()); }
        data[key] = Value::Array(lower);
    }
    true
}

fn project_accounts(doc: &mut Document, room: bool) {
    if doc.of("provider").next().is_some() { doc.scope.insert("providers".into()); }
    let mut providers = HashSet::new();
    let mut rejected = 0;
    doc.entities.retain_mut(|e| {
        if e.kind != "provider" { return true; }
        if project_provider(e, room, &mut doc.diagnostics) {
            providers.insert(e.id.clone());
            true
        } else {
            doc.dirty.insert((e.kind.clone(), e.id.clone()));
            rejected += 1;
            false
        }
    });
    loss(&mut doc.diagnostics, "provider auth", rejected, "A provider had no compatible protocol or authentication scheme.");
    let mut names = HashSet::new();
    let mut models = HashMap::new();
    let mut dropped = 0;
    doc.entities.retain_mut(|e| {
        if e.kind != "model" { return true; }
        if providers.contains(text(&e.data, "provider_id")) && project_model(e, &mut doc.diagnostics) {
            let pair = (text(&e.data, "provider_id").to_owned(), text(&e.data, "model_id").to_owned());
            if names.insert(pair.clone()) {
                models.insert(e.id.clone(), pair);
                return true;
            }
        }
        dropped += 1;
        false
    });
    loss(&mut doc.diagnostics, "model", dropped, "An unsupported, duplicate or providerOverwrite model was omitted.");
    let active: HashSet<_> = names.iter().map(|(provider, _)| provider.as_str()).collect();
    doc.entities.retain(|e| {
        if e.kind != "provider" || active.contains(e.id.as_str()) { return true; }
        doc.dirty.insert((e.kind.clone(), e.id.clone()));
        false
    });
    loss(&mut doc.diagnostics, "provider", providers.len() - active.len(), "A provider had no transferable models.");
    // Room UUIDs are identities, not unqualified request names. Resolve these
    // before core alias lookup, including when a sibling's name equals a UUID.
    for e in &mut doc.entities {
        let (p, m) = match e.kind.as_str() {
            "conversation" => ("chat_model_provider", "chat_model_id"),
            "message" | "assistant" => ("provider_id", "model_id"),
            "preference" if e.id.ends_with("_model_v1") => {
                if let Some((provider, logical)) = models.get(text(&e.data, "value")) {
                    e.data["value"] = format!("{provider}::{logical}").into();
                }
                continue;
            }
            _ => continue,
        };
        if let Some((provider, logical)) = models.get(text(&e.data, m)) {
            if text(&e.data, p).is_empty() || e.data[p] == provider.as_str() {
                e.data[p] = provider.as_str().into();
                e.data[m] = logical.as_str().into();
            }
        }
    }
}

fn presets(id: &str, raw: &Value, diagnostics: &mut Vec<Diagnostic>) -> Value {
    let mut output = Vec::new();
    let mut parts_lost = 0;
    let mut roles_lost = 0;
    for (index, preset) in items(raw).iter().enumerate() {
        let mut texts = Vec::new();
        for part in items(&preset["parts"]) {
            if part["type"] == "text" && part["text"].is_string() { texts.push(text(part, "text")); }
            else { parts_lost += 1; }
        }
        let role = match text(preset, "role") {
            r @ ("assistant" | "user") => r,
            _ => { roles_lost += 1; "user" }
        };
        let mut item = json!({"role":role,"content":texts.join("\n\n")});
        item["id"] = match preset["id"].as_str().filter(|s| !s.is_empty()) {
            Some(value) => value.into(),
            None => Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("urn:libchatbackups:preset/{id}/{index}").as_bytes()).to_string().into(),
        };
        output.push(item);
    }
    loss(diagnostics, "preset part", parts_lost, "Only text can be represented in preset messages.");
    loss(diagnostics, "preset role", roles_lost, "A preset role was converted to user.");
    Value::Array(output)
}

fn assistant(e: &mut Entity, room: bool, diagnostics: &mut Vec<Diagnostic>) {
    let data = &mut e.data;
    let raw = data["native"].take();
    let mut row = json!({"id": e.id, "useAssistantName":true, "allowConversationPromptInjection":false,
        "allowConversationMcp":false, "useUserProfile":false});
    if room {
        let limit = raw["contextMessageLimit"].as_i64().unwrap_or_default();
        row["limitContextMessages"] = (limit > 0).into();
        row["contextMessageSize"] = if limit <= 0 { 64 } else { limit.min(4096) }.into();
        if limit > 4096 { loss(diagnostics, "assistant context", 1, "The target limits assistant context to 4096 messages."); }
        for (src, dst) in [("useAssistantAvatar", "useAssistantAvatar"), ("useGradientBackground", "useGradientBackground"),
            ("enableTimeReminder", "appendCurrentTimeToUserMessage"), ("enableRecentChatsReference", "allowPastConversationRecall"),
            ("autoConsolidateMemory", "autoOrganizeMemory")] {
            row[dst] = (raw[src] == true).into();
        }
        for (src, dst) in [("temperature","temperature"), ("topP","top_p"), ("maxTokens","max_tokens"),
            ("messageTemplate","message_template"), ("background","background"), ("enableWebSearch","search_enabled"),
            ("streamOutput","stream_output")] {
            if data.get(dst).is_none() && (raw[src].is_string() || raw[src].is_boolean() || raw[src].is_number()) {
                data[dst] = raw[src].clone();
            }
        }
        if let Some(value) = data["system_prompt"].as_str() { data["system_prompt"] = prompt(value).into(); }
        data["custom_headers"] = pairs(&raw["customHeaders"], "name");
        data["custom_body"] = pairs(&raw["customBodies"], "key");
        data["preset_messages"] = presets(&e.id, &raw["presetMessages"], diagnostics);
        row["memoryWriteScope"] = "alwaysAssistant".into();
        loss(diagnostics, "assistant regex", items(&raw["regexes"]).len(), "Assistant regex rules have no compatible target representation.");
    }
    // A missing skill list on Drift grants access to *all* installed skills.
    // Neither an empty source list nor an unbound cloud assistant may do so.
    for field in ["skill_ids", "mcp_ids", "tools"] {
        if !data[field].is_array() { data[field] = json!([]); }
    }
    if let Some(tools) = data["tools"].as_array_mut() {
        let old = tools.len();
        tools.retain(|tool| room && tool.as_str() == Some("time_info"));
        loss(diagnostics, "assistant tools", old - tools.len(), "Tools without identical permissions were not enabled.");
    }
    data["enable"] = (data["enable"] == true).into();
    data["use_global"] = false.into();
    data["allow_conversation_system_prompt"] = (data["allow_conversation_system_prompt"] == true).into();
    data["native"] = row;
}

fn mcp(e: &mut Entity, diagnostics: &mut Vec<Diagnostic>) -> bool {
    let data = &mut e.data;
    let raw = data["native"].take();
    let transport = data["transport"].as_str().or_else(|| raw["type"].as_str()).unwrap_or("");
    let transport = match transport {
        "streamable_http" | "streamable-http" | "streamableHttp" | "http" => "streamable_http",
        "sse" => "sse",
        "stdio" => "stdio",
        _ => return false,
    };
    data["transport"] = transport.into();
    for (field, key) in fields("mcp_server") {
        if data.get(*field).is_none() && !raw[*key].is_null() { data[*field] = raw[*key].clone(); }
    }
    if transport != "stdio" && data["headers"].is_array() {
        let mut headers = Map::new();
        for pair in items(&data["headers"]) {
            if let Some(key) = pair["key"].as_str().or_else(|| pair["name"].as_str()).or_else(|| pair["first"].as_str()) {
                if let Some(value) = pair["value"].as_str().or_else(|| pair["second"].as_str()) {
                    headers.insert(key.into(), value.into());
                }
            }
        }
        data["headers"] = Value::Object(headers);
    }
    // Another client's command/tool allow-list is not an authorization here.
    if data["enable"] != false || !items(&data["tools"]).is_empty() || raw["oauth"].is_object() || raw["commonOptions"]["oauth"].is_object() {
        loss(diagnostics, "MCP permissions", 1, "An MCP definition was retained disabled without foreign tool permissions.");
    }
    data["enable"] = false.into();
    data["tools"] = json!([]);
    true
}

fn room_preference(e: &mut Entity) -> bool {
    let model = match e.id.as_str() {
        "chatModelId" => "selected_model_v1",
        "memoryModelId" => "memory_model_v1",
        "titleModelId" => "title_model_v1",
        "suggestionModelId" => "suggestion_model_v1",
        "translateModeId" | "translateModelId" => "translate_model_v1",
        "ocrModelId" => "ocr_model_v1",
        "compressModelId" => "compress_model_v1",
        "summaryModelId" => "summary_model_v1",
        "imageModelId" | "imageGenerationModelId" => "image_model_v1",
        "titlePrompt" => "title_prompt_v1",
        "suggestionPrompt" => "suggestion_prompt_v1",
        "translatePrompt" => "translate_prompt_v1",
        "ocrPrompt" => "ocr_prompt_v1",
        "compressPrompt" => "compress_prompt_v1",
        "summaryPrompt" => "summary_prompt_v1",
        "enableAutoTitle" => "title_generation_enabled_v1",
        "enableSuggestion" => "suggestion_generation_enabled_v1",
        "translateTargetLanguage" => "translate_target_lang_v1",
        "assistantId" | "currentAssistantId" => "current_assistant_id_v1",
        "favoriteModels" => "pinned_models_v1",
        "displaySetting" if e.data["value"]["userNickname"].is_string() => {
            e.data["value"] = e.data["value"]["userNickname"].take();
            "user_name"
        }
        _ => return false,
    };
    if model.ends_with("_prompt_v1") {
        if let Some(s) = e.data["value"].as_str() { e.data["value"] = prompt(s).into(); }
    }
    e.id = model.into();
    true
}

fn cross_family(doc: &mut Document) -> Result<(), Error> {
    let room = doc.format == "rikkahub";
    let mut missing = BTreeMap::new();
    doc.entities.retain_mut(|e| {
        let kind = e.kind.as_str();
        let keep = match kind {
            "preference" => {
                let keep = room && room_preference(e);
                if !keep && (e.data["value"].is_null() || matches!(e.id.as_str(), "version" | "settingsVersion" | "launchCount")) { return false; }
                keep
            }
            "mcp_server" => mcp(e, &mut doc.diagnostics),
            "instruction" => room && matches!(text(&e.data["native"], "type"), "" | "mode"),
            "assistant_tag" | "quick_phrase" | "skill" | "workspace" | "assistant" | "memory_entry" => true,
            "model" | "provider" => return true,
            _ if KINDS.contains(&kind) => false,
            _ => return true,
        };
        if !keep { *missing.entry(e.kind.clone()).or_insert(0) += 1; }
        keep
    });
    for (category, count) in missing {
        loss(&mut doc.diagnostics, &category, count, "These source settings have no compatible target representation.");
    }
    project_accounts(doc, room);
    let mut workspaces = 0;
    for e in &mut doc.entities {
        if !KINDS.contains(&e.kind.as_str()) || matches!(e.kind.as_str(), "provider" | "model") { continue; }
        if e.kind == "assistant" { assistant(e, room, &mut doc.diagnostics); continue; }
        let data = &mut e.data;
        let raw = data.as_object_mut().ok_or_else(invalid)?.remove("native").unwrap_or(Value::Null);
        match e.kind.as_str() {
            "instruction" => {
                if !data["title"].is_string() { data["title"] = data["name"].as_str().unwrap_or_else(|| text(&raw, "name")).into(); }
                let content = data["prompt"].as_str().or_else(|| data["content"].as_str()).unwrap_or_else(|| text(&raw, "content"));
                data["prompt"] = prompt(content).into();
                data["group"] = "".into();
            }
            "quick_phrase" => {
                for key in ["title", "content"] { if !data[key].is_string() { data[key] = text(&raw, key).into(); } }
                data["is_global"] = data["assistant_id"].is_null().into();
            }
            "assistant_tag" if !data["name"].is_string() => data["name"] = text(&raw, "name").into(),
            "workspace" => {
                workspaces += 1;
                if !data["name"].is_string() { data["name"] = e.id.as_str().into(); }
                data["kind"] = "managed".into();
                data["shell_needs_approval"] = true.into();
                data["default_cwd"] = "".into();
                for key in ["host_path", "root", "ssh_config", "storage_mounts", "tool_approvals", "last_used_ms"] {
                    data.as_object_mut().ok_or_else(invalid)?.remove(key);
                }
            }
            "skill" => {
                data["source"] = "file".into();
                data["use_count"] = 0.into();
                data["enable"] = false.into();
                if !data["updated_ms"].is_i64() { data["updated_ms"] = 0.into(); }
                data["installed_ms"] = data["updated_ms"].clone();
            }
            _ => {}
        }
    }
    if workspaces > 0 {
        doc.diagnostics.push(Diagnostic::loss("workspace_metadata_only", "workspace", "Only workspace metadata is transferable; host directories, SSH settings and grants were not restored.").counted(workspaces));
    }
    Ok(())
}

fn nonempty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn remove_fork_fields(e: &mut Entity) -> usize {
    let Some(data) = e.data.as_object_mut() else { return 0 };
    let mut lost = 0;
    for &(field, key) in fields("assistant") {
        if key.starts_with("subagent") || key.starts_with("proactiveCare") || key == "enableProactiveCare" {
            lost += usize::from(data.remove(field).as_ref().is_some_and(nonempty));
            if let Some(raw) = data.get_mut("native").and_then(Value::as_object_mut) {
                raw.remove(key);
            }
        }
    }
    if let Some(raw) = data.get_mut("native").and_then(Value::as_object_mut) {
        raw.retain(|name, value| {
            let remove = name.starts_with("subagent") || name.starts_with("proactiveCare")
                || name.starts_with("harness") || name == "suggestionsEnabled"
                || (name == "kind" && value.as_str() == Some("deepSeekHarness"));
            if remove && nonempty(value) { lost += 1; }
            !remove
        });
    }
    lost
}

fn device_preference(key: &str) -> bool {
    key.starts_with("sync_") || key.starts_with("restore_") || key.starts_with("cuplivo_update_")
        || key.starts_with("window_") || matches!(key, "provider_configs_backup_v1" | "pinned_chat_ids" | "chat_titles_map"
        | "linux_hide_title_bar_v1" | "macos_dock_icon_follows_appearance_v1" | "desktop_autostart_hidden_v1"
        | "desktop_hotkeys_commands_v1" | "desktop_hotkeys_enabled_v1" | "ios_native_selection_menu_enabled_v1"
        | "flutter_log_enabled_v1" | "model_catalog_auto_update_v1" | "ollama_model_metadata_v1"
        | "codex_client_version_v1" | "model_list_metadata_v1")
}

fn cloud_asr(e: &Entity) -> bool {
    matches!(text(&e.data["native"], "kind"), "openai_realtime" | "openAiRealtime" | "deepseek" | "groq"
        | "mistral" | "elevenlabs" | "dashscope" | "dashScope" | "qwen_audio" | "volcengine" | "mimo" | "step")
}

fn prune_family(doc: &mut Document, target: &str) {
    let mut device = 0;
    let mut fork = 0;
    let mut recognizers = 0;
    let mut blank = 0;
    doc.entities.retain_mut(|e| {
        match e.kind.as_str() {
            "assistant" if target == "kelivo" => fork += remove_fork_fields(e),
            "speech_service" if e.data["type"] == "asr" && !cloud_asr(e) => {
                recognizers += 1;
                return false;
            }
            "preference" if target == "kelivo" && cuplivo_only(&e.id) => {
                fork += usize::from(nonempty(&e.data["value"]));
                return false;
            }
            "preference" if device_preference(&e.id) => { device += 1; return false; }
            "memory_entry" if text(&e.data, "content").trim().is_empty() => { blank += 1; return false; }
            _ => {}
        }
        true
    });
    if device > 0 {
        doc.diagnostics.push(Diagnostic::info("device_state_excluded", "preference", "Device-local preferences and caches were not exported.").counted(device));
    }
    if blank > 0 {
        doc.diagnostics.push(Diagnostic::loss("memory_blank_content_unsupported", "memory", "Blank memory entries cannot be restored.").counted(blank));
    }
    loss(&mut doc.diagnostics, "cuplivo semantics", fork, "Cuplivo-specific settings have no equivalent in Kelivo.");
    loss(&mut doc.diagnostics, "speech service", recognizers, "Device-bound speech recognizers are not portable.");
}

fn unresolved(doc: &mut Document, count: usize) {
    if count > 0 {
        doc.diagnostics.push(Diagnostic::loss("identity_reference_unresolved", "settings", "A missing or ambiguous active setting was cleared.").counted(count));
    }
}

fn companion_settings(doc: &mut Document) -> Result<(), Error> {
    let mut tags = Map::new();
    let mut active = Map::new();
    let mut lost = 0;
    let mut unresolved_count = 0;
    let available: HashSet<_> = doc.of("instruction").map(|e| e.id.as_str()).collect();
    let known_tags: HashSet<_> = doc.of("assistant_tag").map(|e| e.id.as_str()).collect();
    let mut private = HashMap::<&str, Vec<&str>>::new();
    for a in doc.of("assistant") {
        if let Some(ids) = a.data["instruction_ids"].as_array() {
            let mapped: Vec<_> = ids.iter().filter(|v| v.as_str().is_some_and(|s| available.contains(s))).cloned().collect();
            unresolved_count += ids.len() - mapped.len();
            active.insert(a.id.clone(), mapped.into());
        }
        for tag in items(&a.data["assistant_tag_ids"]).iter().filter_map(Value::as_str) {
            if !known_tags.contains(tag) { unresolved_count += 1; }
            else if tags.contains_key(&a.id) { lost += 1; }
            else { tags.insert(a.id.clone(), tag.into()); }
        }
        for phrase in items(&a.data["quick_phrase_ids"]).iter().filter_map(Value::as_str) {
            private.entry(phrase).or_default().push(a.id.as_str());
        }
    }
    // A phrase shared by only a subset of assistants must not become global.
    let mut owners = HashMap::new();
    for phrase in doc.of("quick_phrase") {
        if let Some(ids) = private.get(phrase.id.as_str()) {
            owners.insert(phrase.id.clone(), ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>());
        }
    }
    let mut extra = Vec::new();
    for phrase in doc.entities.iter_mut().filter(|e| e.kind == "quick_phrase") {
        if let Some(ids) = owners.remove(&phrase.id) {
            phrase.data["is_global"] = false.into();
            for (i, id) in ids.into_iter().enumerate() {
                if i == 0 { phrase.data["assistant_id"] = id.into(); }
                else {
                    let name = scoped_id(&phrase.id, &id);
                    let mut clone = phrase.clone();
                    clone.id = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
                    clone.data["assistant_id"] = id.into();
                    extra.push(clone);
                }
            }
        }
    }
    for e in extra { doc.push(e)?; }
    for (key, map) in [(INSTRUCTIONS, active), ("assistant_tag_map_v1", tags)] {
        if !map.is_empty() {
            doc.push(Entity::new("preference", key, json!({"value":map})))?;
        }
    }
    if doc.find("preference", "ocr_model_v1").is_some_and(|e| nonempty(&e.data["value"])) {
        doc.push(Entity::new("preference", "ocr_enabled_v1", json!({"value":true})))?;
    }
    loss(&mut doc.diagnostics, "assistant tags", lost, "Only one tag per assistant is supported.");
    unresolved(doc, unresolved_count);
    Ok(())
}

fn links(doc: &mut Document, native: bool) {
    let mut available = HashSet::new();
    for e in &doc.entities {
        let kind = match e.kind.as_str() {
            "assistant" => "assistant", "mcp_server" => "mcp_server", "workspace" => "workspace",
            "instruction" => "instruction", "world_book" => "world_book", "skill" => "skill",
            "speech_service" if e.data["type"] == "asr" => "asr",
            "speech_service" => "tts",
            _ => continue,
        };
        available.insert((kind, e.id.clone()));
    }
    let mut count = 0;
    for e in &mut doc.entities {
        if e.kind == "assistant" {
            for (field, kind) in [("mcp_ids", "mcp_server"), ("subagent_ids", "assistant"),
                ("world_book_ids", "world_book"), ("instruction_ids", "instruction"), ("skill_ids", "skill")] {
                if let Some(ids) = e.data.get_mut(field).and_then(Value::as_array_mut) {
                    let before = ids.len();
                    ids.retain(|id| id.as_str().is_some_and(|s| available.contains(&(kind, s.to_owned()))));
                    count += before - ids.len();
                }
            }
            if (!native || doc.scope.contains("workspaces")) && e.data["workspace_id"].as_str().is_some_and(|s| !s.is_empty() && !available.contains(&("workspace", s.to_owned()))) {
                e.data["workspace_id"] = Value::Null;
                count += 1;
            }
        }
        if e.kind != "preference" { continue; }
        let kind = match e.id.as_str() {
            "current_assistant_id_v1" | "orphaned_conversations_assistant_id_v1" | "harness_auto_open_assistant_id_v1" => "assistant",
            "tts_selected_service_id_v1" => "tts", "asr_selected_service_id_v1" => "asr",
            _ => continue,
        };
        let id = text(&e.data, "value");
        if !id.is_empty() && !available.contains(&(kind, id.to_owned())) { e.data["value"] = Value::Null; count += 1; }
    }
    unresolved(doc, count);
}

fn migrate_preferences(doc: &mut Document) -> Result<(), Error> {
    const SINGLE: &str = "instruction_injections_active_id_v1";
    const MANY: &str = "instruction_injections_active_ids_v1";
    if doc.find("preference", INSTRUCTIONS).is_none() {
        let old = if let Some(p) = doc.find("preference", MANY) {
            let value = decoded(&p.data["value"])?;
            if !value.is_array() || items(&value).iter().any(|id| !id.is_string()) { return Err(invalid()); }
            Some(value)
        } else {
            doc.find("preference", SINGLE).map(|p| text(&p.data, "value").trim())
                .filter(|s| !s.is_empty()).map(|s| json!([s]))
        };
        if let Some(ids) = old {
            doc.push(Entity::new("preference", INSTRUCTIONS, json!({"value":{"__global__":ids}})))?;
        }
    }
    doc.entities.retain(|e| e.kind != "preference" || !matches!(e.id.as_str(), SINGLE | MANY));
    if let Some(enabled) = doc.find("preference", "search_enabled_v1").and_then(|p| p.data["value"].as_bool()) {
        for e in doc.entities.iter_mut().filter(|e| e.kind == "assistant") {
            if e.data.get("search_enabled").is_none() && !doc.dirty.contains(&(e.kind.clone(), e.id.clone())) {
                e.data["search_enabled"] = enabled.into();
            }
        }
    }
    Ok(())
}

pub(crate) fn project(doc: &mut Document, target: &str, _legacy: bool) -> Result<(), Error> {
    let native = matches!(doc.format.as_str(), "kelivo" | "cuplivo");
    if native {
        migrate_preferences(doc)?;
        prune_family(doc, target);
    } else {
        cross_family(doc)?;
        companion_settings(doc)?;
    }
    links(doc, native);
    if !native {
        // Native backups already specify their own feature gate, including an
        // explicit false. A translated fixed-model binding needs the gate.
        let bindings: HashSet<_> = doc.of("model")
            .map(|e| (text(&e.data, "provider_id"), text(&e.data, "model_id")))
            .collect();
        if doc.of("conversation").any(|c| {
            bindings.contains(&(text(&c.data, "chat_model_provider"), text(&c.data, "chat_model_id")))
        }) {
            doc.scope.insert("settings".into());
            doc.push(Entity::new("preference", "per_chat_model_enabled_v1", json!({"value":true})))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcb_core::{exclude_credentials, resolve_models, Edit};

    fn read(settings: Value) -> Document {
        let mut doc = Document::new("cuplivo");
        decode(&mut doc, &settings).unwrap();
        doc.native["settings"] = settings;
        doc
    }

    #[test]
    fn row_id_order_scope_and_sql_authority() {
        let mut doc = Document::new("kelivo");
        doc.scope.extend([String::from("providers"), String::from("searchServices")]);
        doc.native["manifest"] = json!({"scope":{"providers":true,"searchServices":true,"assistants":false},
            "businessEntityRowIds":{"search_services_v1":["s2","s1"],"assistants_v1":["ignored"]}});
        let settings = json!({
            "provider_configs_v1":json!({"p":{"models":["old"],"apiKey":"obsolete"}}).to_string(),
            "providers_order_v1":"[\"order-only\",\"p\"]",
            "search_services_v1":json!([{"type":"bing"},{"id":"s1","type":"other"}]).to_string(),
            "assistants_v1":"not in scope"
        });
        decode(&mut doc, &settings).unwrap();
        let mut sql = Document::new("kelivo");
        decode_row(&mut sql, PROVIDERS, "p", json!({"id":"internal","models":["new"],"apiKey":"current"})).unwrap();
        overlay(&mut doc, sql).unwrap();
        decode_row(&mut doc, "assistants_v1", "ignored", json!({})).unwrap();
        assert!(doc.find("model", &scoped_id("p", "old")).is_none());
        assert!(doc.find("model", &scoped_id("p", "new")).is_some());
        assert_eq!(row_ids(&doc, "search_services_v1"), ["s2", "s1"]);
        let out = encode(&doc, "kelivo", false).unwrap();
        assert_eq!(out[ORDER], json!(["order-only", "p"]));
        assert_eq!(decoded(&out[PROVIDERS]).unwrap()["p"]["id"], "internal");
        assert!(out.get("assistants_v1").is_none());
        assert!(decoded(&out["search_services_v1"]).unwrap()[0].get("id").is_none());
        assert!(!out.to_string().contains("obsolete"));
    }

    #[test]
    fn subagent_models_keep_provider_scope_and_distinct_route_components() {
        let mut doc = Document::new("kelivo");
        doc.scope.insert("providers".into());
        doc.native["manifest"]["scope"] = json!({"providers":true,"settings":false});
        let routes = json!([["p::a", "b"], ["p", "a::b"]]).to_string();
        let providers = json!({
            "p::a": {"models":["b"]},
            "p": {"models":["a::b"]},
            "renamed": {"models":["b"]},
        });
        decode(&mut doc, &json!({
            "provider_configs_v1": providers.to_string(),
            "subagent_models_v1": routes,
            "subagent_concurrency": 3,
        })).unwrap();
        project(&mut doc, "kelivo", false).unwrap();
        let out = encode(&doc, "kelivo", false).unwrap();
        assert_eq!(out[SUBAGENT_MODELS], routes);
        assert!(out.get("subagent_concurrency").is_none());

        let mut pref = doc.get("preference", SUBAGENT_MODELS).unwrap();
        pref.data["value"][0]["provider_id"] = "renamed".into();
        doc.apply(vec![Edit::Put(pref)]).unwrap();
        assert_eq!(encode(&doc, "kelivo", false).unwrap()[SUBAGENT_MODELS],
            json!([["renamed", "b"], ["p", "a::b"]]).to_string());

        let mut sql = Document::new("kelivo");
        decode_row(&mut sql, SUBAGENT_MODELS, SUBAGENT_MODELS, json!("[]")).unwrap();
        overlay(&mut doc, sql).unwrap();
        assert_eq!(encode(&doc, "kelivo", false).unwrap()[SUBAGENT_MODELS], "[]");

        let mut settings = Document::new("kelivo");
        settings.scope.insert("settings".into());
        settings.native["manifest"]["scope"] = json!({"providers":false,"settings":true});
        decode(&mut settings, &out).unwrap();
        decode_row(&mut settings, SUBAGENT_MODELS, SUBAGENT_MODELS, json!(routes)).unwrap();
        assert!(settings.find("preference", SUBAGENT_MODELS).is_none());
    }

    #[test]
    fn edits_do_not_resurrect_deleted_fields_or_model_overrides() {
        let mut doc = read(json!({
            "provider_configs_v1":json!({"p":{"models":["a","b"],"modelOverrides":{"a":{"apiModelId":"alias"},"b":{"name":"stale"}},"apiKey":"stale","unknown":{"v":1}}}).to_string(),
            "assistants_v1":json!([{"id":"agent","systemPrompt":"stale","subagentTargetIds":[],"opaque":[1]}]).to_string(),
            "reasoning_choice_by_model_v1":"{\"p::a\":2}","theme_v1":"stale"
        }));
        let mut assistant = doc.get("assistant", "agent").unwrap();
        assistant.data.as_object_mut().unwrap().remove("system_prompt");
        let mut provider = doc.get("provider", "p").unwrap();
        provider.data["api_key"] = Value::Null;
        doc.apply(vec![Edit::Put(assistant), Edit::Put(provider),
            Edit::Remove {kind:"model".into(),id:scoped_id("p","b")},
            Edit::Remove {kind:"preference".into(),id:"theme_v1".into()}]).unwrap();
        project(&mut doc, "cuplivo", false).unwrap();
        resolve_models(&mut doc);
        let out = encode(&doc, "cuplivo", false).unwrap();
        assert!(!out.to_string().contains("stale"));
        let p = decoded(&out[PROVIDERS]).unwrap();
        assert_eq!(p["p"]["models"], json!(["a"]));
        assert_eq!(p["p"]["unknown"]["v"], 1);
        assert_eq!(p["p"]["modelOverrides"], json!({"a":{"apiModelId":"alias"}}));
        assert_eq!(decoded(&out["assistants_v1"]).unwrap()[0]["opaque"], json!([1]));
        assert_eq!(out["reasoning_choice_by_model_v1"], "{\"p::a\":2}");
    }

    #[test]
    fn credential_exclusion_scrubs_all_serialized_carriers() {
        let mut doc = read(json!({
            "provider_configs_v1":json!({"p":{"models":["one"],"apiKey":"private-1","apiKeys":[{"key":"private-2"}],
                "oauthProvider":"chatgpt","oauthCredentials":{"accessToken":"private-3"},
                "customHeaders":[{"name":"Authorization","value":"private-4"}]}}).to_string(),
            "mcp_servers_v1":json!([{"id":"m","headers":{"X-Api-Key":"private-5"},"env":{"TOKEN":"private-6"}}]).to_string(),
            "environment_variables_v1":json!([{"name":"API_KEY","value":"private-7"},{"name":"COLOR","value":"blue"}]).to_string(),
            "assistants_v1":json!([{"id":"a","systemPrompt":"preserve this","harnessTailcatAddress":"private-8"}]).to_string()
        }));
        exclude_credentials(&mut doc);
        let out = encode(&doc, "cuplivo", false).unwrap();
        assert!(!out.to_string().contains("private-"));
        assert_eq!(decoded(&out[ENV]).unwrap(), json!([{"name":"COLOR","value":"blue"}]));
        assert_eq!(decoded(&out["assistants_v1"]).unwrap()[0]["systemPrompt"], "preserve this");
    }

    #[test]
    fn room_bindings_presets_and_signed_out_accounts() {
        let mut doc = Document::new("rikkahub");
        doc.scope.extend([String::from("assistants"), String::from("settings")]);
        for (p, model, kind) in [("p1","one","grok"), ("p2","two","chatgpt")] {
            doc.push(Entity::new("provider", p, json!({"type":kind,"api_key":"not-an-api-key",
                "native":{"credential":{"accessToken":"synthetic-access","refreshToken":"synthetic-refresh",
                    "requiresLogin": p == "p2", "expiresAt": 2_000_000_000_000_i64,"plan":"trial"}}}))).unwrap();
            doc.push(Entity::new("model", model, json!({"provider_id":p,"model_id":"same","input":["TEXT"]}))).unwrap();
        }
        doc.push(Entity::new("assistant","agent",json!({"model_id":"one","system_prompt":"{{char}}: {{user}}",
            "skill_ids":[],"native":{"presetMessages":[{"id":"a","role":"assistant","parts":[{"type":"text","text":"hi"}]}]}}))).unwrap();
        doc.push(Entity::new("preference","chatModelId",json!({"value":"two"}))).unwrap();
        doc.push(Entity::new("preference","titlePrompt",json!({"value":"{{user}}"}))).unwrap();
        project(&mut doc,"kelivo",false).unwrap();
        resolve_models(&mut doc);
        let out = encode(&doc, "kelivo", false).unwrap();
        assert_eq!(out["selected_model_v1"], "p2::same");
        assert_eq!(out["title_prompt_v1"], "{nickname}");
        let assistants = decoded(&out["assistants_v1"]).unwrap();
        assert_eq!(assistants[0]["chatModelProvider"], "p1");
        assert_eq!(assistants[0]["systemPrompt"], "{assistant_name}: {nickname}");
        assert_eq!(assistants[0]["presetMessages"][0]["content"], "hi");
        assert_eq!(assistants[0]["skillIds"], json!([]));
        let p = decoded(&out[PROVIDERS]).unwrap();
        assert!(p["p2"]["oauthCredentials"].is_null());
        assert_eq!(p["p1"]["oauthCredentials"]["plan"], "trial");
        assert!(Uuid::parse_str(text(&p["p1"]["oauthCredentials"], "sessionId")).is_ok());
        assert!(!out.to_string().contains("not-an-api-key"));
        exclude_credentials(&mut doc);
        let scrubbed = encode(&doc, "kelivo", false).unwrap();
        assert!(!scrubbed.to_string().contains("synthetic-"));
        assert!(doc.diagnostics.iter().all(|d| !d.detail.contains("synthetic-")));
    }

    #[test]
    fn fork_only_features_and_archived_memory() {
        let source = read(json!({
            "assistants_v1":json!([{"id":"a","enableProactiveCare":true,"proactiveCarePrompt":"care","subagentTargetIds":["b"]},{"id":"b"}]).to_string(),
            "memory_entries_v1":json!([{"id":"m","scope":"assistant","assistantId":"a","type":"voice","status":"archived","content":"private","createdAt":12,"updatedAt":37}]).to_string(),
            "group_chats_v1":json!([{"id":"g","name":"G","memberIds":["b","a"]}]).to_string(),
            "harness_auto_open_assistant_id_v1":"a", "sidebar_sync_entry_v1":true,
            "compression_templates_v1":json!([{"id":"t","name":"T","prompt":"shorten"}]).to_string(),
            "sync_pairing_v1":"device only"
        }));
        for target in ["cuplivo", "kelivo"] {
            let mut doc = source.clone();
            project(&mut doc, target, false).unwrap();
            let out = encode(&doc, target, false).unwrap();
            let fork = target == "cuplivo";
            let a = decoded(&out["assistants_v1"]).unwrap();
            assert_eq!(a[0].get("proactiveCarePrompt").is_some(), fork);
            assert_eq!(a[0].get("subagentTargetIds").is_some(), fork);
            assert_eq!(out.get("group_chats_v1").is_some(), fork);
            assert_eq!(out.get("compression_templates_v1").is_some(), fork);
            assert_eq!(out.get("sidebar_sync_entry_v1").is_some(), fork);
            assert!(out.get("sync_pairing_v1").is_none());
            let memories = decoded(&out["memory_entries_v1"]).unwrap();
            assert_eq!(memories[0]["status"], "archived");
            assert_eq!(memories[0]["updatedAt"], 37);
            assert_eq!(memories[0]["assistantId"], "a");
        }
    }

    #[test]
    fn mismatched_row_bindings_and_unsafe_workspace_paths_are_rejected() {
        let mut doc = Document::new("kelivo");
        doc.native["manifest"]["businessEntityRowIds"] = json!({"assistants_v1":["a"]});
        assert!(decode(&mut doc, &json!({"assistants_v1":"[]"})).is_err());
        assert!(decode(&mut doc, &json!({"assistants_v1":"[{\"id\":\"b\"}]"})).is_err());
        assert!(decode_row(&mut doc, "workspaces_v1", "..", json!({"id":".."})).is_err());
        assert!(decode_row(&mut doc, "workspaces_v1", "safe", json!({"id":"../other"})).is_err());
    }
}
