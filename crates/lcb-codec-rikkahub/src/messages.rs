//! UIMessage and its recursively ordered polymorphic parts. Known properties
//! are moved, not copied, out of the wire object. Only residual fields are kept
//! under `native`; deleting a known property can never restore its old value.
use crate::{files, invalid, number, text};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use lcb_core::{parse_ms, Document, Error};
use serde_json::{json, Map, Value};

const MESSAGE: &[(&str, &str)] = &[
    ("role", "role"), ("annotations", "annotations"), ("modelId", "model_id"),
    ("modelSnapshot", "model_snapshot"), ("translation", "translation"),
    ("generationTimeMs", "generation_time_ms"), ("stepCount", "step_count"),
    ("isContextCheckpoint", "is_context_checkpoint"),
];
const TOKENS: &[(&str, &str)] = &[
    ("promptTokens", "prompt"), ("completionTokens", "completion"),
    ("cachedTokens", "cached"), ("totalTokens", "total"),
];
const TOOL: &[(&str, &str)] = &[("toolCallId", "call_id"), ("toolName", "name")];

fn fields(value: &mut Value) -> Result<&mut Map<String, Value>, Error> {
    value.as_object_mut().ok_or_else(invalid)
}

fn take(raw: &mut Value, data: &mut Value, names: &[(&str,&str)]) -> Result<(),Error> {
    let map = fields(raw)?;
    for &(wire, key) in names {
        if let Some(value) = map.remove(wire) { data[key] = value; }
    }
    Ok(())
}

fn retain(data: &mut Value, raw: Value) {
    if raw.as_object().is_some_and(|obj| !obj.is_empty()) { data["native"] = raw; }
}

fn base(data: &Value) -> Value {
    if data["native"].is_object() { data["native"].clone() } else { json!({}) }
}

fn copy(data: &Value, raw: &mut Value, names: &[(&str, &str)]) {
    for &(wire,key) in names {
        if let Some(v) = data.get(key) { raw[wire] = v.clone(); }
    }
}

fn read_time(raw: &mut Value, data: &mut Value, wire: &str, key: &str) -> Result<(),Error> {
    let Some(value) = fields(raw)?.remove(wire) else { return Ok(()) };
    let ms = if value.is_null() { Value::Null } else {
        if !value.is_string() { return Err(invalid()); }
        Value::from(parse_ms(&value).ok_or_else(invalid)?)
    };
    data[format!("{key}_ms")] = ms;
    data[format!("{key}_raw")] = value;
    Ok(())
}

fn write_time(data: &Value, raw: &mut Value, wire: &str, key: &str, instant: bool) -> Result<(),Error> {
    let ms = data.get(format!("{key}_ms"));
    let us = data.get(format!("{key}_us")).and_then(number);
    let value = match ms {
        Some(Value::Null) => { raw[wire] = Value::Null; return Ok(()); }
        Some(v) => number(v).ok_or_else(invalid)?,
        None => match us { Some(u) => u.div_euclid(1000), None => return Ok(()) },
    };
    let original = &data[format!("{key}_raw")];
    if original.is_string() && parse_ms(original) == Some(value) {
        raw[wire] = original.clone();
        return Ok(());
    }
    let moment = match us.filter(|u| u.div_euclid(1000) == value) {
        Some(u) => DateTime::<Utc>::from_timestamp_micros(u),
        None => DateTime::<Utc>::from_timestamp_millis(value),
    }.ok_or_else(invalid)?;
    raw[wire] = if instant {
        moment.to_rfc3339_opts(SecondsFormat::AutoSi, true).into()
    } else {
        moment.with_timezone(&Local).format("%Y-%m-%dT%H:%M:%S%.f").to_string().into()
    };
    Ok(())
}

// Keep the same timestamp spelling a native re-read will expose. The merge
// engine compares precision, not just a truncated millisecond clock.
pub(super) fn canonical_times(data: &mut Value, part: bool) -> Result<(), Error> {
    let mut raw = json!({});
    for key in ["created", "started", "finished"] {
        write_time(data,&mut raw,key,key,part)?;
        if let Some(fields) = data.as_object_mut() { fields.remove(&format!("{key}_us")); }
        read_time(&mut raw,data,key,key)?;
    }
    Ok(())
}

fn readable(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

fn part(mut raw: Value, doc: &Document) -> Result<Value,Error> {
    let kind = fields(&mut raw)?.remove("type").ok_or_else(invalid)?;
    let kind = text(&kind)?;
    let mut data = json!({"kind":kind});
    take(&mut raw, &mut data, &[("metadata", "metadata")])?;
    match kind {
        "text" | "notice" => {
            take(&mut raw, &mut data, &[("text","text"), ("title","title")])?;
            text(&data["text"])?;
            if kind == "notice" { text(&data["title"])?; }
        }
        "reasoning" => {
            take(&mut raw, &mut data, &[("reasoning", "text"), ("reasoningType", "reasoning_type")])?;
            text(&data["text"])?;
            read_time(&mut raw,&mut data,"createdAt","created")?;
            read_time(&mut raw,&mut data,"finishedAt","finished")?;
        }
        "image" | "video" | "audio" | "document" => {
            take(&mut raw, &mut data, &[("url","uri"), ("fileName","name"), ("mime","mime")])?;
            text(&data["uri"])?;
            if kind == "document" { data["kind"] = "file".into(); }
            files::bind(&mut data,doc);
        }
        "tool" | "tool_call" | "tool_result" => {
            data["kind"] = "tool".into();
            take(&mut raw,&mut data,TOOL)?;
            take(&mut raw,&mut data,&[("approvalState","approval")])?;
            let input = fields(&mut raw)?.remove(if kind == "tool" { "input" } else { "arguments" });
            if let Some(input) = input {
                data["input_json"] = readable(&input).into();
                if kind != "tool" && !input.is_string() { data["arguments_json"] = input; }
            }
            if kind == "tool_result" {
                let content = fields(&mut raw)?.remove("content").ok_or_else(invalid)?;
                data["output"] = json!([{"kind":"text","text":readable(&content)}]);
                data["result_json"] = content;
            } else if let Some(output) = fields(&mut raw)?.remove("output") {
                data["output"] = parts(output, doc)?;
            }
            if kind != "tool" { data["raw_kind"] = kind.into(); }
            read_time(&mut raw,&mut data,"startedAt","started")?;
            read_time(&mut raw,&mut data,"finishedAt","finished")?;
        }
        "server_tool" => {
            take(&mut raw,&mut data,TOOL)?;
            take(&mut raw,&mut data,&[("status","status"), ("output", "output_json")])?;
            if let Some(input) = fields(&mut raw)?.remove("input") { data["input_json"] = input.to_string().into(); }
            if !data["output_json"].is_null() { data["text"] = readable(&data["output_json"]).into(); }
        }
        "search" => {}
        _ => {
            data["kind"] = "unknown".into();
            data["raw_kind"] = kind.into();
        }
    }
    retain(&mut data, raw);
    Ok(data)
}

fn parts(value: Value, doc: &Document) -> Result<Value,Error> {
    let Value::Array(array) = value else { return Err(invalid()) };
    array.into_iter().map(|v| part(v,doc)).collect::<Result<Vec<_>,_>>().map(Value::Array)
}

pub(super) fn decode(mut raw: Value, doc: &Document) -> Result<Value,Error> {
    let mut data = json!({});
    take(&mut raw,&mut data,MESSAGE)?;
    take(&mut raw,&mut data,&[("id","original_id")])?;
    // Room's Kotlin enum serializes roles upper-case in some archives and the
    // historical fixtures use lower-case; both name the same four roles.
    if let Some(role) = data["role"].as_str() {
        let normalized = role.to_ascii_lowercase();
        if matches!(normalized.as_str(), "system" | "user" | "assistant" | "tool") {
            data["role"] = normalized.into();
        }
    }
    if !matches!(data["role"].as_str(),Some("system" | "user" | "assistant" | "tool"))
        || !(data["model_id"].is_null() || data["model_id"].is_string())
        || !(data["annotations"].is_null() || data["annotations"].is_array())
        || !(data["is_context_checkpoint"].is_null() || data["is_context_checkpoint"].is_boolean()) {
        return Err(invalid());
    }
    data["parts"] = parts(fields(&mut raw)?.remove("parts").ok_or_else(invalid)?,doc)?;
    for (wire,key) in [("usage","usage"), ("lastUsage","last_usage")] {
        if let Some(mut usage) = fields(&mut raw)?.remove(wire) {
            if usage.is_null() { data[key] = Value::Null; continue; }
            let mut normalized = json!({});
            take(&mut usage,&mut normalized,TOKENS)?;
            for &(_,token) in TOKENS {
                if !normalized[token].is_null() && !normalized[token].is_i64() { return Err(invalid()); }
            }
            retain(&mut normalized,usage);
            data[key] = normalized;
        }
    }
    read_time(&mut raw,&mut data,"createdAt","created")?;
    read_time(&mut raw,&mut data,"finishedAt","finished")?;
    retain(&mut data,raw);
    Ok(data)
}

fn native_part(data: &Value) -> Result<Value,Error> {
    let kind = text(&data["kind"])?;
    let mut raw = base(data);
    raw["type"] = kind.into();
    copy(data,&mut raw,&[("metadata","metadata")]);
    match kind {
        "text" | "notice" => {
            raw["type"] = "text".into();
            raw["text"] = data["text"].as_str().unwrap_or_default().into();
            copy(data,&mut raw,&[("title","title")]);
            // Room only knows a notice with a title; a title-less notice from
            // another source stays readable text rather than an invalid part.
            if kind == "notice" && raw["title"].is_string() {
                raw["type"] = "notice".into();
            }
        }
        "reasoning" => {
            raw["reasoning"] = data["text"].as_str().unwrap_or_default().into();
            copy(data,&mut raw,&[("reasoningType","reasoning_type")]);
            write_time(data,&mut raw,"createdAt","created",true)?;
            write_time(data,&mut raw,"finishedAt","finished",true)?;
        }
        "image" | "video" | "audio" | "file" => {
            raw["url"] = data["uri"].as_str().unwrap_or_default().into();
            copy(data,&mut raw,&[("fileName","name"), ("mime","mime")]);
            if kind == "file" {
                raw["type"] = "document".into();
                if !raw["fileName"].is_string() {
                    raw["fileName"] = raw["url"].as_str().and_then(|path| path.rsplit('/').next()).unwrap_or("file").into();
                }
            }
        }
        "tool" | "server_tool" => {
            copy(data,&mut raw,TOOL);
            if !raw["toolCallId"].is_string() { raw["toolCallId"] = "".into(); }
            if !raw["toolName"].is_string() { raw["toolName"] = "".into(); }
            if kind == "server_tool" {
                if let Some(input) = data["input_json"].as_str() {
                    raw["input"] = serde_json::from_str(input).unwrap_or_else(|_| input.into());
                }
                if let Some(output) = data.get("output_json") { raw["output"] = output.clone(); }
                if let Some(text) = data["text"].as_str() {
                    if text != readable(&data["output_json"]) { raw["output"] = text.into(); }
                }
                raw["status"] = data["status"].as_str().unwrap_or("completed").into();
            } else {
                let input = data["input_json"].as_str().unwrap_or("{}");
                let output = data["output"].as_array();
                let arguments = || data.get("input_json").map(|input| {
                    if let Some(original) = data.get("arguments_json") {
                        if input.as_str().is_some_and(|s| s == readable(original)) { return original.clone(); }
                    }
                    input.clone()
                });
                match data["raw_kind"].as_str() {
                    Some("tool_call") if output.is_none_or(Vec::is_empty) => {
                        raw["type"] = "tool_call".into();
                        if let Some(value) = arguments() { raw["arguments"] = value; }
                    }
                    Some("tool_result") if output.is_some_and(|o| o.len() == 1 && o[0]["kind"] == "text") => {
                        raw["type"] = "tool_result".into();
                        if let Some(value) = arguments() { raw["arguments"] = value; }
                        let result = &data["output"][0]["text"];
                        raw["content"] = if *result == readable(&data["result_json"]) { data["result_json"].clone() } else { result.clone() };
                    }
                    _ => {
                        raw["input"] = input.into();
                        if let Some(output) = output { raw["output"] = encode_parts(output)?; }
                    }
                }
                copy(data,&mut raw,&[("approvalState","approval")]);
                write_time(data,&mut raw,"startedAt","started",true)?;
                write_time(data,&mut raw,"finishedAt","finished",true)?;
            }
        }
        "unknown" => { raw["type"] = text(&data["raw_kind"])?.into(); }
        "search" => {}
        _ => return Err(invalid()),
    }
    Ok(raw)
}

fn encode_parts(array: &[Value]) -> Result<Value,Error> {
    array.iter().map(native_part).collect::<Result<Vec<_>,_>>().map(Value::Array)
}

pub(super) fn encode(data: &Value, id: &str, model: Option<&str>) -> Result<Value,Error> {
    let mut raw = base(data);
    raw["id"] = id.into();
    copy(data,&mut raw,MESSAGE);
    raw["parts"] = encode_parts(data["parts"].as_array().ok_or_else(invalid)?)?;
    if data.get("model_id").is_some() { raw["modelId"] = json!(model); }
    for (wire,key) in [("usage","usage"), ("lastUsage","last_usage")] {
        if let Some(usage) = data.get(key) {
            if usage.is_null() { raw[wire] = Value::Null; continue; }
            if !usage.is_object() { return Err(invalid()); }
            let mut block = base(usage);
            for &(field, token) in TOKENS {
                if let Some(v) = usage.get(token) {
                    block[field] = if v.is_null() { Value::Null } else { number(v).ok_or_else(invalid)?.into() };
                }
            }
            raw[wire] = block;
        }
    }
    write_time(data,&mut raw,"createdAt","created",false)?;
    write_time(data,&mut raw,"finishedAt","finished",false)?;
    Ok(raw)
}
