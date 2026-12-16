//! Drift generation topics and batches are historical records, not runnable
//! tasks. A batch becomes one Room node; its items are ordered outputs.
use crate::{files, invalid, number, room_id, text};
use lcb_core::{Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

fn clock(data: &Value, key: &str) -> i64 {
    number(&data[key]).unwrap_or_default() / 1000
}

fn entry(path: &str) -> Option<String> {
    let name = path.strip_prefix("kelivo-file:///").unwrap_or(path);
    let decoded = percent_encoding::percent_decode_str(name).decode_utf8().ok()?;
    let path = decoded.strip_prefix("generations/").unwrap_or(&decoded);
    if path.is_empty() || path.ends_with(".part") { return None; }
    lcb_storage::canonical_member_name(&format!("media_creation/{path}")).ok()
}

fn decoded(value:&Value) -> Result<Value,Error> {
    match value.as_str() { Some(s) => Ok(serde_json::from_str(s)?), None => Ok(value.clone()) }
}

fn inputs(d:&Value) -> Result<Vec<Value>,Error> {
    let mut result = Vec::new();
    let v = decoded(&d["references_json"])?;
    for item in v.as_array().into_iter().flatten() {
        let p = item.as_str().or_else(||item["path"].as_str()).or_else(||item["relativePath"].as_str());
        let Some(p) = p.and_then(entry) else { continue };
        let t = if item["mime"].as_str().is_some_and(|v|v.starts_with("video/")) { "VIDEO" } else { "IMAGE" };
        result.push(json!({"path":p,"type":t}));
    }
    Ok(result)
}

fn output(d:&Value) -> Option<Value> {
    let path = entry(d["path"].as_str()?)?;
    Some(json!({"path":path, "mimeType":d["mime"].as_str().unwrap_or_else(||crate::files::mime(&path)),
        "width":d["width"], "height":d["height"], "durationSeconds":number(&d["duration_ms"]).map(|v|v as f64/1000.0),
        "posterPath":d["thumbnail_path"].as_str().and_then(entry)}))
}

pub(super) fn convert(doc:&mut Document, legacy:bool) -> Result<(),Error> {
    if legacy || !matches!(doc.format.as_str(), "kelivo" | "cuplivo") { return Ok(()); }
    let mut topics = HashSet::new();
    let mut batches = Vec::new();
    let mut items = HashMap::<String,Vec<Entity>>::new();
    let mut converted = Vec::new();
    let mut lost = 0;
    let mut ignored = 0;
    for mut e in std::mem::take(&mut doc.entities) {
        let d = &e.data;
        match e.kind.as_str() {
            "generation_topic" => {
                let id = room_id("media_creation_session",&e.id);
                if !topics.insert(id.clone()) { return Err(invalid()); }
                converted.push(Entity::new("media_creation_session",id,json!({"title":d["title"].as_str().unwrap_or_default(),
                    "draft":"{}", "created_ms":clock(d,"created_at"),"updated_ms":clock(d,"updated_at")})));
                if !d["title_source"].is_null() { lost += 1; }
            }
            "generation_batch" => batches.push(e),
            "generation_item" => items.entry(text(&d["generation_batch_id"])?.to_owned()).or_default().push(e),
            "asset" if d["entry"].as_str().is_some_and(|p| p.starts_with("generations/")) => {
                if let Some(name) = entry(text(&d["entry"])?) {
                    e.data["entry"] = name.into();
                    doc.scope.insert("files".into());
                }
                doc.entities.push(e);
            }
            _ => doc.entities.push(e),
        }
    }
    for batch in batches {
        let d = &batch.data;
        let stamp = clock(d,"created_at");
        let session_id = match d["generation_topic_id"].as_str().filter(|s|!s.is_empty()) {
            Some(topic) => room_id("media_creation_session",topic),
            None => room_id("media_creation_session",&format!("batch:{}",batch.id)),
        };
        if topics.insert(session_id.clone()) {
            converted.push(Entity::new("media_creation_session",&session_id,json!({"title":"", "draft":"{}",
                "created_ms":stamp, "updated_ms":clock(d,"finished_at").max(stamp)})));
        }
        let node = room_id("media_creation_node",&batch.id);
        let record = room_id("media_creation_record",&batch.id);
        let mut outputs = Vec::new();
        let mut pictures = items.remove(&batch.id).unwrap_or_default();
        pictures.sort_by_key(|e| number(&e.data["ordinal"]).unwrap_or_default());
        for picture in pictures {
            if let Some(item) = output(&picture.data) { outputs.push(item); }
            else { ignored += 1; }
        }
        let mode = d["mode"].as_str().unwrap_or_default().to_ascii_lowercase();
        let kind = if mode.contains("video") { "VIDEO" } else { "IMAGE" };
        let status = match d["status"].as_str().unwrap_or_default().to_ascii_lowercase().as_str() {
            "completed" | "succeeded" | "success" | "done" => "SUCCEEDED",
            "failed" | "error" => "FAILED",
            _ => "CANCELLED",
        };
        let mut params = decoded(&d["params_json"])?;
        if let Some(obj) = params.as_object_mut() {
            obj.retain(|k,v| match k.as_str() {
                "count" | "durationSeconds" | "seed" => v.is_i64(),
                "resolution" | "aspectRatio" => v.is_string(),
                "generateAudio" | "watermark" | "promptEnhancement" => v.is_boolean(),
                _ => false,
            });
        } else { params = json!({}); }
        converted.push(Entity::new("media_creation_node",&node,json!({"session_id":session_id,
            "selected_record_id":record,"created_ms":stamp})));
        converted.push(Entity::new("media_creation_record",&record,json!({
            "node_id":node, "session_id":session_id, "created_ms":stamp,"updated_ms":clock(d,"finished_at").max(stamp),
            "provider_id":room_id("provider",text(&d["provider_id"])?),"provider_name":d["provider_id"],
            "model_id":d["model_id"], "kind":kind, "prompt":d["prompt"], "params":params.to_string(),
            "inputs":serde_json::to_string(&inputs(d)?)?, "outputs":serde_json::to_string(&outputs)?,
            "status":status, "error":d["error_json"], "task_id":null,
        })));
        lost += 1;
    }
    if !items.is_empty() { return Err(Error::new("input.conflict", "A generation output has no batch")); }
    if lost > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "media creation",
            "Room cannot preserve all topic, task, parameter and item metadata; unfinished requests will not resume.").counted(lost));
    }
    if ignored > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "media output",
            "An incomplete or nonportable output path was omitted.").counted(ignored));
    }
    doc.entities.extend(converted);
    Ok(())
}

fn visit_paths(
    entity: &mut Entity,
    mut visit: impl FnMut(&mut Value) -> bool,
) -> Result<(), Error> {
    let fields: &[&str] = match entity.kind.as_str() {
        "gen_media" => &["path", "source_paths"],
        "media_creation_session" => &["draft"],
        "media_creation_record" => &["inputs", "outputs"],
        _ => return Ok(()),
    };
    for &field in fields {
        let Some(value) = entity.data.get_mut(field) else { continue };
        if field == "path" {
            visit(value);
            continue;
        }
        if value.is_null() || *value == "" { continue; }
        let encoded = value.is_string();
        let mut parsed = if encoded { decoded(value)? } else { value.take() };
        let array = if field == "draft" { parsed.get_mut("assets") } else { Some(&mut parsed) };
        let mut changed = false;
        if let Some(items) = array.and_then(Value::as_array_mut) {
            for item in items {
                if item.is_string() {
                    changed |= visit(item);
                } else {
                    for name in ["path", "posterPath", "lastFramePath"] {
                        if let Some(path) = item.get_mut(name) { changed |= visit(path); }
                    }
                }
            }
        }
        if encoded && changed { *value = parsed.to_string().into(); }
        else if !encoded { *value = parsed; }
    }
    Ok(())
}

fn contains_files(doc: &Document) -> bool {
    doc.entities.iter().any(|e| matches!(e.kind.as_str(),
        "gen_media" | "media_creation_session" | "media_creation_record"))
}

/// Record each path's asset identity while the member still has its source
/// name. These associations live in the document and never in Room's JSON.
pub(super) fn bind_files(doc: &mut Document) -> Result<(), Error> {
    if !contains_files(doc) { return Ok(()); }
    let names: HashMap<_, _> = doc.of("asset").filter_map(|asset| {
        Some((asset.data["entry"].as_str()?.to_owned(), asset.id.clone()))
    }).collect();
    let mut missing = 0;
    for entity in &mut doc.entities {
        let mut links = serde_json::Map::new();
        visit_paths(entity, |value| {
            if let Some((original, entry)) = value.as_str().and_then(|uri| Some((uri, files::local_entry(uri)?))) {
                let id = names.get(entry).or_else(|| {
                    let unescaped = percent_encoding::percent_decode_str(entry).decode_utf8().ok()?;
                    names.get(unescaped.as_ref())
                });
                if let Some(id) = id { links.insert(original.into(), json!({"asset_id":id})); }
                else { missing += 1; }
            }
            false
        })?;
        if !links.is_empty() { entity.data["file_refs"] = Value::Object(links); }
    }
    if missing != 0 {
        doc.diagnostics.push(Diagnostic::info("source_file_missing", "media creation",
            "Media references were retained for files absent from the source.").counted(missing));
    }
    Ok(())
}

pub(super) fn relocate_files(doc: &mut Document) -> Result<(), Error> {
    if !contains_files(doc) { return Ok(()); }
    let names: HashMap<_, _> = doc.of("asset").filter_map(|asset| {
        Some((asset.id.clone(), asset.data["entry"].as_str()?.to_owned()))
    }).collect();
    for entity in &mut doc.entities {
        let Some(links) = entity.data.as_object_mut().and_then(|obj| obj.remove("file_refs")) else { continue };
        visit_paths(entity, |value| {
            let next = value.as_str().and_then(|uri| {
                let id = links[uri]["asset_id"].as_str()?;
                files::relocated_path(uri, names.get(id)?)
            });
            if let Some(next) = next { *value = next.into(); return true; }
            false
        })?;
    }
    Ok(())
}
