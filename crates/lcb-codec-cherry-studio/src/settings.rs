//! Bidirectional projection for settings and typed JSON columns. The portable
//! view owns editable aliases. Native JSON members not represented by an alias
//! stay on the record and are never copied from a foreign client.
use crate::{invalid, invalid_reference, links, stable_id, text};
use lcb_core::{Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::HashMap;

const PARAMS: &[(&str, &str, &str)] = &[
    ("temperature", "temperature", "enableTemperature"),
    ("top_p", "topP", "enableTopP"),
    ("max_tokens", "maxTokens", "enableMaxTokens"),
];
const SWITCHES: &[(&str, &str)] = &[("stream_output", "streamOutput"), ("search_enabled", "enableWebSearch")];

fn endpoint(data: &Value) -> Option<&str> {
    text(data, "default_chat_endpoint").or_else(|| data["endpoint_configs"].as_object()?.keys().next().map(String::as_str))
}

fn primary(keys: &[Value]) -> Option<usize> {
    keys.iter().position(|k| k["isEnabled"] != false && text(k, "key").is_some())
}

pub(super) fn unpack(kind: &str, data: &mut Value) -> Result<(), Error> {
    match kind {
        "provider" => {
            if let Some(kind) = endpoint(data).map(str::to_owned) {
                data["base_url"] = data["endpoint_configs"][&kind]["baseUrl"].clone();
                data["type"] = kind.into();
            }
            if let Some(keys) = data["api_keys"].as_array() {
                if let Some(i) = primary(keys) { data["api_key"] = keys[i]["key"].clone(); }
            } else if !data["api_keys"].is_null() { return Err(invalid()); }
        }
        "assistant" => {
            if !data["settings"].is_object() { return Err(invalid()); }
            for &(field, key, enabled) in PARAMS {
                if data["settings"][enabled] == true { data[field] = data["settings"][key].clone(); }
            }
            for &(field, key) in SWITCHES {
                if !data["settings"][key].is_null() { data[field] = data["settings"][key].clone(); }
            }
            data["enable"] = false.into();
            data["use_global"] = false.into();
        }
        "model" => data["api_model_id"] = data["model_id"].clone(),
        "mcp_server" => {
            data["base_url"] = data["url"].clone();
            data["type"] = data["transport"].clone();
        }
        "translation_history" => data["model_id"] = "".into(),
        "artifact" => data["kind"] = if data["session_id"].is_string() { "path" } else { "file" }.into(),
        "document" => {
            if !data["payload"].is_object() { return Err(invalid()); }
            for (field, key) in [("name", "source"), ("content", "content"), ("uri", "url")] {
                if !data["payload"][key].is_null() { data[field] = data["payload"][key].clone(); }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn resolve(doc: &mut Document) -> Result<(), Error> {
    let models: HashMap<_, _> = doc.of("model").map(|e| (e.id.clone(), (e.data["provider_id"].clone(), e.data["model_id"].clone()))).collect();
    let mut documents = HashMap::<String, Vec<Value>>::new();
    for e in doc.of("document") {
        let owner = text(&e.data, "knowledge_base_id").ok_or_else(invalid)?;
        documents.entry(owner.into()).or_default().push(e.id.clone().into());
    }
    for e in &mut doc.entities {
        match e.kind.as_str() {
            "assistant" => {
                if let Some(id) = text(&e.data, "model_id") {
                    let (provider, model) = models.get(id).ok_or_else(invalid)?;
                    e.data["provider_id"] = provider.clone();
                    e.data["model_id"] = model.clone();
                }
            }
            "knowledge_base" => e.data["document_ids"] = documents.remove(&e.id).unwrap_or_default().into(),
            _ => {}
        }
    }
    Ok(())
}

// Preserve the exact spelling of an unchanged JSON column (including an
// explicit JSON null distinct from SQL NULL). Invalid legacy text is opaque.
fn set_json(row: &mut Value, key: &str, value: &Value) -> Result<(), Error> {
    if row[key].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).as_ref() != Some(value) {
        row[key] = if value.is_null() { Value::Null } else { serde_json::to_string(value)?.into() };
    }
    Ok(())
}

fn provider(e: &Entity, row: &mut Value) -> Result<(), Error> {
    let d = &e.data;
    let native = d["native"]["table"] == "user_provider";
    let mut keys = d["api_keys"].as_array().cloned().unwrap_or_default();
    let key = text(d, "api_key").map(str::trim).filter(|key| !key.is_empty());
    if let Some(key) = key {
        if let Some(i) = primary(&keys) {
            keys[i]["key"] = key.into();
        } else {
            keys.push(json!({"id":stable_id("key", &e.id), "isEnabled":true, "key":key}));
        }
    } else if primary(&keys).is_some() {
        // Clearing the active key cannot silently activate a different key.
        keys.retain(|k| k["isEnabled"] == false);
    }
    if !native || !d["api_keys"].is_null() || !keys.is_empty() { set_json(row, "api_keys", &keys.into())?; }
    let kind = text(d, "type").or_else(|| endpoint(d));
    if let Some(kind) = kind {
        if !native || d["default_chat_endpoint"].is_string() || endpoint(d) != Some(kind) {
            row["default_chat_endpoint"] = kind.into();
        }
        let mut cfg = d["endpoint_configs"].clone();
        if let Some(url) = text(d, "base_url") {
            if !cfg.is_null() && !cfg.is_object() { return Err(invalid_reference()); }
            if !cfg[kind].is_null() && !cfg[kind].is_object() { return Err(invalid_reference()); }
            cfg[kind]["baseUrl"] = url.into();
        } else if let Some(entry) = cfg.get_mut(kind).and_then(Value::as_object_mut) { entry.remove("baseUrl"); }
        set_json(row, "endpoint_configs", &cfg)?;
    }
    Ok(())
}

fn assistant(e: &Entity, row: &mut Value, links: &links::Index<'_>) -> Result<(), Error> {
    let d = &e.data;
    let new = !d["settings"].is_object();
    let mut settings = if new {
        json!({"temperature":1,"enableTemperature":false,"topP":1,"enableTopP":false,
            "maxTokens":4096,"enableMaxTokens":false,"streamOutput":true,"reasoning_effort":"default",
            "mcpMode":"manual","maxToolCalls":100,"enableMaxToolCalls":true,"enableWebSearch":false,"enableGenerateImage":false})
    } else { d["settings"].clone() };
    for &(field, key, enabled) in PARAMS {
        if d[field].is_number() {
            settings[key] = d[field].clone();
            settings[enabled] = true.into();
        } else if settings[enabled] == true { settings[enabled] = false.into(); }
    }
    for &(field, key) in SWITCHES {
        if d[field].is_boolean() { settings[key] = d[field].clone(); }
        else if !new && settings.get(key).is_some() { settings[key] = (key == "streamOutput").into(); }
    }
    set_json(row, "settings", &settings)?;
    row["model_id"] = links.model(d)?.into();
    if row["emoji"].is_null() { row["emoji"] = "\u{1f600}".into(); }
    if row["prompt"].is_null() { row["prompt"] = "".into(); }
    if row["description"].is_null() { row["description"] = "".into(); }
    Ok(())
}

pub(super) fn pack(e: &Entity, row: &mut Value, links: &links::Index<'_>) -> Result<(), Error> {
    let d = &e.data;
    match e.kind.as_str() {
        "assistant" => assistant(e, row, links)?,
        "provider" => provider(e, row)?,
        "model" if row["preset_model_id"].is_null() => {
            if row["name"].is_null() { row["name"] = d["model_id"].clone(); }
            if row["capabilities"].is_null() { row["capabilities"] = "[]".into(); }
            if row["supports_streaming"].is_null() { row["supports_streaming"] = true.into(); }
        }
        "preference" => {
            if row["scope"].is_null() { row["scope"] = "default".into(); }
            if row["key"].is_null() { row["key"] = e.id.clone().into(); }
            if row["key"].as_str().is_some_and(|k| k.ends_with("model_id")) && d["value"].is_object() {
                let binding = links.model(&d["value"])?;
                set_json(row, "value", &binding.into())?;
            }
        }
        "document" => {
            let mut payload = d["payload"].clone();
            if payload.is_null() { payload = json!({}); }
            let fields = payload.as_object_mut().ok_or_else(invalid_reference)?;
            for (field, key) in [("name", "source"), ("content", "content"), ("uri", "url")] {
                if let Some(value) = d.get(field).filter(|v| !v.is_null()) { fields.insert(key.into(), value.clone()); }
                else { fields.remove(key); }
            }
            set_json(row, "data", &payload)?;
        }
        "usage_event" if row["api_key_attribution"] == "unknown" || row["api_key_attribution"] == "auth" => {
            for key in ["api_key_masked", "api_key_label", "api_key_id"] { row[key] = Value::Null; }
        }
        _ => {}
    }
    Ok(())
}
