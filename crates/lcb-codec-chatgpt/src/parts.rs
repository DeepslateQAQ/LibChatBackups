//! Decode rendered content in source order, without treating the active branch,
//! visibility flag or role as a reason to discard a message.
use crate::{assets::Catalog, invalid, nonempty};
use lcb_core::Error;
use serde_json::{json, Value};
use std::collections::HashSet;

fn text(raw: &Value) -> Result<&str, Error> {
    raw["text"].as_str().ok_or_else(invalid)
}

fn opaque(raw: &Value, kind: &str) -> Value {
    json!({"kind":"raw", "raw_kind":kind, "raw_payload":raw.to_string()})
}

fn tool(raw: &Value, message: &Value, output: bool) -> Result<Value, Error> {
    let name = nonempty(&raw["name"]).or_else(|| {
        if output { nonempty(&message["author"]["name"]) }
        else { nonempty(&message["recipient"]).filter(|name| *name != "all") }
    });
    let call = nonempty(&raw["call_id"]).or_else(|| nonempty(&raw["tool_call_id"]))
        .or_else(|| nonempty(&message["metadata"]["tool_call_id"]));
    let mut part = json!({"kind":"tool", "name":name, "call_id":call, "raw_kind":raw["content_type"]});
    if output {
        let value = raw.get("text").or_else(|| raw.get("output")).or_else(|| raw.get("content")).ok_or_else(invalid)?;
        let visible = match value {
            Value::String(text) => json!({"kind":"text", "text":text}),
            _ => opaque(value, "tool_result"),
        };
        part["output"] = Value::Array(vec![visible]);
    } else {
        let args = raw.get("arguments").or_else(|| raw.get("input")).or_else(|| raw.get("text")).ok_or_else(invalid)?;
        part["input_json"] = match args {
            Value::String(s) if serde_json::from_str::<Value>(s).is_ok() => s.clone().into(),
            _ => args.to_string().into(),
        };
    }
    Ok(part)
}

fn item(files: &mut Catalog, raw: &Value, message: &Value, parts: &mut Vec<Value>) -> Result<(), Error> {
    if let Some(s) = raw.as_str() {
        parts.push(json!({"kind":"text", "text":s}));
        return Ok(());
    }
    if !raw.is_object() && !raw.is_null() { return Err(invalid()) }
    let kind = nonempty(&raw["content_type"]).or_else(|| nonempty(&raw["type"])).unwrap_or("unknown");
    let part = match kind {
        "image_asset_pointer" | "image" => files.reference(raw, "image")?,
        "audio_asset_pointer" | "audio" => files.reference(raw, "audio")?,
        "video_asset_pointer" | "video" => files.reference(raw, "video")?,
        "file_asset_pointer" | "file" | "attachment" => files.reference(raw, "file")?,
        "audio_transcription" | "real_time_user_audio_video_asset_pointer" => {
            if let Some(audio) = raw.get("audio_asset_pointer").filter(|v| !v.is_null()) {
                parts.push(files.reference(audio, "audio")?);
            }
            if let Some(video) = raw.get("video_asset_pointer").filter(|v| !v.is_null()) {
                parts.push(files.reference(video, "video")?);
            }
            if let Some(s) = raw["text"].as_str() { parts.push(json!({"kind":"text", "text":s, "raw_kind":kind})); }
            else if raw["audio_asset_pointer"].is_null() && raw["video_asset_pointer"].is_null() {
                parts.push(opaque(raw, kind));
            }
            return Ok(());
        }
        "code" => {
            let code = text(raw)?;
            let mut part = if nonempty(&message["recipient"]).is_some_and(|recipient| recipient != "all") {
                tool(raw, message, false)?
            } else {
                json!({"kind":"text", "raw_kind":"code"})
            };
            part["text"] = code.into();
            if let Some(language) = raw.get("language") { part["language"] = language.clone(); }
            part
        }
        "execution_output" | "tool_result" => tool(raw, message, true)?,
        "tool_call" | "tool_use" => tool(raw, message, false)?,
        "reasoning_recap" | "reasoning" | "thinking" => {
            let reasoning = raw["content"].as_str().or_else(|| raw["text"].as_str()).ok_or_else(invalid)?;
            json!({"kind":"reasoning", "reasoning_type":kind, "text":reasoning})
        }
        "thoughts" => {
            for thought in raw["thoughts"].as_array().ok_or_else(invalid)? {
                let content = thought["content"].as_str().or_else(|| thought["summary"].as_str());
                parts.push(if let Some(content) = content {
                    json!({"kind":"reasoning", "reasoning_type":"thought", "text":content, "summary":thought["summary"]})
                } else { opaque(thought, "thought") });
            }
            return Ok(());
        }
        "tether_browsing_display" | "tether_quote" | "system_error" => {
            if let Some(s) = ["result", "text", "summary", "message"].iter().find_map(|field| raw[*field].as_str()) {
                json!({"kind":"text", "text":s, "raw_kind":kind})
            } else { opaque(raw, kind) }
        }
        _ if raw["asset_pointer"].is_string() => files.reference(raw, "file")?,
        _ if raw["text"].is_string() => json!({"kind":"text", "text":raw["text"], "raw_kind":kind}),
        _ => opaque(raw, kind),
    };
    parts.push(part);
    Ok(())
}

pub(super) fn read(files: &mut Catalog, message: &Value) -> Result<Vec<Value>, Error> {
    let content = &message["content"];
    let kind = nonempty(&content["content_type"]).ok_or_else(invalid)?;
    let mut parts = Vec::new();
    if let Some(items) = content.get("parts").filter(|value| !value.is_null()) {
        let items = items.as_array().ok_or_else(invalid)?;
        if items.is_empty() && content["text"].is_string() {
            item(files, content, message, &mut parts)?;
        } else {
            parts.reserve(items.len());
            for raw in items { item(files, raw, message, &mut parts)?; }
        }
    } else if matches!(kind, "text" | "multimodal_text") && !content["text"].is_string() {
        return Err(invalid());
    } else {
        item(files, content, message, &mut parts)?;
    }
    let attachments = &message["metadata"]["attachments"];
    if !attachments.is_null() {
        let mut seen: HashSet<String> = parts.iter().filter_map(|p| nonempty(&p["asset_id"]).map(str::to_owned)).collect();
        for attachment in attachments.as_array().ok_or_else(invalid)? {
            let part = files.reference(attachment, "file")?;
            if nonempty(&part["asset_id"]).is_none_or(|id| seen.insert(id.into())) { parts.push(part); }
        }
    }
    Ok(parts)
}
