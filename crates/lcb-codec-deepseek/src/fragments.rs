//! Project only actual requests and answers as text. Status notices, server
//! templates, reasoning and tool results have different context semantics.
use crate::{assets::Assets, conflict, invalid, nonempty, timestamp};
use lcb_core::Error;
use serde_json::{json, Value};

fn visible_result(result: &Value) -> Result<Value, Error> {
    if !result.is_object() { return Err(invalid()); }
    let mut metadata = json!({});
    let mut lines = Vec::new();
    for key in ["title", "url", "source_page_url", "snippet", "site_name", "published_at", "site_icon"] {
        if let Some(value) = result.get(key) {
            if !value.is_null() && !value.is_string() { return Err(invalid()); }
            metadata[key] = value.clone();
            if matches!(key, "title" | "url" | "source_page_url" | "snippet") {
                if let Some(text) = value.as_str().filter(|s| !s.is_empty()) { lines.push(text); }
            }
        }
    }
    // READ_LINK.signature remains only on the raw fragment. It is neither
    // visible text nor a local credential, and we never attempt to resolve it.
    Ok(json!({"kind":"text", "text":lines.join("\n"), "metadata":metadata}))
}

fn tool(fragment: &Value, typ: &str) -> Result<Value, Error> {
    let mut input = json!({});
    let mut output = Vec::new();
    match typ {
        "TOOL_SEARCH" => {
            let queries = fragment["queries"].as_array().ok_or_else(invalid)?;
            if !queries.iter().all(Value::is_string) { return Err(invalid()); }
            input["queries"] = fragment["queries"].clone();
        }
        "TOOL_OPEN" => {
            input["url"] = fragment["url"].clone();
            output.push(visible_result(fragment)?);
        }
        "TOOL_FIND" => {
            if let Some(pattern) = fragment.get("pattern") {
                if !pattern.is_string() { return Err(invalid()); }
                input["pattern"] = pattern.clone();
            }
        }
        "TOOL_IMAGE_SEARCH" => {
            if let Some(indexes) = fragment.get("image_indexes") {
                if !indexes.as_array().is_some_and(|a| a.iter().all(Value::is_u64)) { return Err(invalid()); }
                input["image_indexes"] = indexes.clone();
            }
        }
        "READ_LINK" => {}
        _ => return Err(invalid()),
    }
    if matches!(typ, "TOOL_SEARCH" | "TOOL_IMAGE_SEARCH" | "READ_LINK") {
        for result in fragment["results"].as_array().ok_or_else(invalid)? {
            if typ == "READ_LINK" && !result["signature"].is_string() { return Err(invalid()); }
            output.push(visible_result(result)?);
        }
    }
    let mut part = json!({"kind":"tool", "name":typ, "input_json":input.to_string()});
    part["output"] = Value::Array(output);
    for key in ["status", "call_id", "stage_id", "group_id"] {
        if let Some(value) = fragment.get(key) {
            if matches!(key, "stage_id" | "group_id") && !value.is_u64() { return Err(invalid()); }
            if matches!(key, "status" | "call_id") && !value.is_string() { return Err(invalid()); }
            part[key] = value.clone();
        }
    }
    Ok(part)
}

fn part(fragment: &Value, typ: &str, role: &Value) -> Result<Value, Error> {
    let content = || fragment["content"].as_str().ok_or_else(invalid);
    Ok(match typ {
        "REQUEST" | "RESPONSE" => {
            if (typ == "REQUEST" && role != "user") || (typ == "RESPONSE" && role != "assistant") {
                return Err(conflict());
            }
            json!({"kind":"text", "text":content()?})
        }
        "THINK" => {
            if !fragment["elapsed_secs"].is_null() && !fragment["elapsed_secs"].is_number() { return Err(invalid()); }
            let mut part = json!({"kind":"reasoning", "reasoning_type":"THINK", "text":content()?});
            if let Some(elapsed) = fragment.get("elapsed_secs") { part["elapsed_secs"] = elapsed.clone(); }
            part
        }
        "TIP" | "CONTENT_RISK" | "TEMPLATE_RESPONSE" => {
            let mut part = json!({"kind":"notice", "text":content()?, "notice_type":typ});
            if let Some(style) = fragment.get("style") { part["style"] = nonempty(style)?.into(); }
            part
        }
        "PARTIAL_FILE_READ" => {
            if !fragment["ratio"].as_f64().is_some_and(|r| (0.0..=100.0).contains(&r)) { return Err(invalid()); }
            json!({"kind":"notice", "notice_type":typ, "ratio":fragment["ratio"]})
        }
        "TOOL_SEARCH" | "TOOL_OPEN" | "TOOL_FIND" | "READ_LINK" | "TOOL_IMAGE_SEARCH" => tool(fragment, typ)?,
        // Never silently flatten newer fragment variants into assistant text.
        _ => json!({"kind":"raw", "raw_payload":fragment.to_string()}),
    })
}

pub(super) fn project(assets: &mut Assets<'_>, cid: &str, mid: &str, message: &Value,
                      data: &mut Value, v3: bool) -> Result<(), Error> {
    if v3 || !message["inserted_at"].is_null() {
        timestamp(data, "created", &message["inserted_at"], v3)?;
    }
    if !message["updated_at"].is_null() { timestamp(data, "updated", &message["updated_at"], v3)?; }
    if let Some(model) = message.get("model").filter(|v| !v.is_null()) {
        let name = nonempty(model)?;
        data["model_id"] = name.into();
        data["model_snapshot"] = json!({"id":name, "name":name});
    }
    // This is cumulative *branch* usage, not a Usage record for the turn.
    for key in ["status", "thinking_enabled", "search_enabled", "accumulated_token_usage"] {
        if let Some(value) = message.get(key) { data[key] = value.clone(); }
    }
    let fragments = message["fragments"].as_array().ok_or_else(invalid)?;
    let mut parts = Vec::with_capacity(fragments.len());
    let mut types = Vec::with_capacity(fragments.len());
    if let Some(files) = message.get("files").filter(|v| !v.is_null()) {
        for file in files.as_array().ok_or_else(invalid)? {
            parts.push(assets.reference(cid, mid, file, false)?);
        }
    }
    for (index, fragment) in fragments.iter().enumerate() {
        let typ = nonempty(&fragment["type"])?;
        types.push(Value::from(typ));
        if typ == "FILE" {
            for file in fragment["files"].as_array().ok_or_else(invalid)? {
                let mut file_part = assets.reference(cid, mid, file, v3)?;
                file_part["raw_kind"] = typ.into();
                file_part["fragment_index"] = index.into();
                parts.push(file_part);
            }
        } else {
            let mut projected = part(fragment, typ, &data["role"])?;
            projected["raw_kind"] = typ.into();
            projected["fragment_index"] = index.into();
            parts.push(projected);
        }
    }
    data["fragment_types"] = Value::Array(types);
    data["parts"] = Value::Array(parts);
    Ok(())
}
