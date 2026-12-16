//! Keep the literal message (including render tags) separate from traces,
//! ordered tool output, decoded cards and local or remote attachments.

use crate::{invalid, records::{array, identifier, timestamps}, source::Import};
use lcb_core::{Diagnostic, Error};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn read(
    import: &mut Import<'_>, mid: &str, raw: &Value, data: &mut Value,
) -> Result<(), Error> {
    let mut parts = Vec::new();
    for trace in array(&raw["agent_thinking_traces"])? {
        let text = trace.as_str().or_else(|| trace["thinking_trace"].as_str());
        let mut part = if let Some(text) = text {
            json!({"kind":"reasoning", "reasoning_type":"thinking_trace", "text":text})
        } else {
            opaque("thinking_trace", trace)
        };
        if let Some(agent) = trace.get("agent_id") {
            part["metadata"] = json!({"agent_id":agent});
        }
        timestamps(&mut part, trace)?;
        parts.push(part);
    }
    let steps = array(&raw["steps"])?;
    if raw["steps"].is_array() {
        data["step_count"] = steps.len().into();
    }
    for step in steps {
        parts.push(tool(step)?);
    }
    match &raw["message"] {
        Value::String(text) => parts.push(json!({"kind":"text", "text":text})),
        Value::Null => {}
        _ => return Err(invalid()),
    }
    for file in array(&raw["file_attachments"])? {
        parts.push(import.assets.attachment(&mut import.doc, file, mid)?);
    }
    let mut cards = Vec::new();
    for encoded in array(&raw["card_attachments_json"])? {
        // Older cards are JSON strings. A malformed optional card does not
        // invalidate the conversation: its original string stays in native.
        let card = match encoded {
            Value::String(s) => serde_json::from_str::<Value>(s).ok(),
            Value::Object(_) => Some(encoded.clone()),
            _ => None,
        };
        if let Some(card) = card.filter(Value::is_object) {
            let media = match card["cardType"].as_str() {
                Some(kind @ ("image" | "audio" | "video")) => kind,
                _ if card["image"].is_object() => "image",
                _ => "link",
            };
            let link = identifier(&card[media]["link"]).or_else(|| identifier(&card["url"]));
            if let Some(uri) = link {
                let mut part = json!({"kind":media, "uri":uri, "raw_kind":"card", "card_id":card["id"]});
                if let Some(name) = card[media]["title"].as_str() {
                    part["name"] = name.into();
                }
                parts.push(part);
            } else {
                parts.push(opaque("card", &card));
            }
            cards.push(card);
        } else {
            import.doc.diagnostics.push(Diagnostic::info(
                "source_card_unparsed", "card", "An unrecognized Grok card was retained verbatim.",
            ));
            parts.push(opaque("card", encoded));
            cards.push(encoded.clone());
        }
    }
    if !cards.is_empty() {
        data["cards"] = Value::Array(cards);
    }
    for (field, kind) in [("generated_image_urls", "image"), ("generated_video_urls", "video")] {
        for link in array(&raw[field])? {
            let uri = identifier(link).ok_or_else(invalid)?;
            parts.push(json!({"kind":kind, "uri":uri, "raw_kind":field}));
        }
    }
    if parts.is_empty() && raw["error"].is_null() && raw["status"].is_null() {
        return Err(invalid());
    }
    data["parts"] = Value::Array(parts);
    Ok(())
}

fn opaque(kind: &str, value: &Value) -> Value {
    let payload = match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    };
    json!({"kind":"unknown", "raw_kind":kind, "raw_payload":payload})
}

fn output(tag: &str, value: &Value) -> Value {
    if let Some(text) = value.as_str() {
        json!({"kind":"text", "text":text, "raw_kind":tag})
    } else {
        opaque(tag, value)
    }
}

fn tool(step: &Value) -> Result<Value, Error> {
    if !step.is_object() {
        return Ok(opaque("step", step));
    }
    let name = identifier(&step["tool_name"]).or_else(|| identifier(&step["name"]));
    let call = identifier(&step["tool_call_id"]).or_else(|| identifier(&step["call_id"]));
    let mut part = json!({"kind":"tool", "name":name, "call_id":call, "raw_kind":"step"});
    timestamps(&mut part, step)?;
    if let Some(input) = step.get("arguments").or_else(|| step.get("input")) {
        part["input_json"] = match input {
            Value::String(s) if serde_json::from_str::<Value>(s).is_ok() => s.as_str().into(),
            _ => input.to_string().into(),
        };
    }
    let mut results = Vec::new();
    if let Some(tags) = step["tagged_text"].as_object() {
        // Explicit tag_order, not JSON object key order, is authoritative.
        // Keep unlisted tags after those that were explicitly ordered.
        let mut seen = HashSet::new();
        for key in array(&step["tag_order"])? {
            let tag = identifier(key).ok_or_else(invalid)?;
            if let Some(value) = tags.get(tag) {
                results.push(output(tag, value));
                seen.insert(tag);
            }
        }
        for (tag, value) in tags {
            if !seen.contains(tag.as_str()) {
                results.push(output(tag, value));
            }
        }
    }
    for key in ["output", "result", "text"] {
        if let Some(value) = step.get(key) {
            results.push(output(key, value));
        }
    }
    if results.is_empty() && name.is_none() && call.is_none() && part["input_json"].is_null() {
        return Ok(opaque("step", step));
    }
    part["output"] = Value::Array(results);
    Ok(part)
}
