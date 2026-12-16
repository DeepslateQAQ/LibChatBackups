//! Independent Room collections. Read and write exactly the columns in the
//! checked-in Room export, never column names supplied by an edited record.
use crate::{chats::Identities, each, files, invalid, number, room_id, text, FORMAT, LATEST, LEGACY};
use lcb_core::{scoped_id, Database, Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::{HashMap,HashSet};

// Foreign-key order for both schemas. The conversation and node tables are
// handled by chats, and FTS tables are always derived from the new rows.
const TABLES: &[(&str,&str,u32)] = &[
    ("memory", "MemoryEntity",24), ("memory_doc", "memory_file",28),
    ("memory_consolidation", "memory_consolidation",29), ("gen_media", "GenMediaEntity",24),
    ("managed_file", "managed_files",24), ("favorite", "favorites",24), ("workspace", "workspaces",24),
    ("folder", "conversation_folder",24), ("media_creation_session", "media_creation_session",26),
    ("media_creation_node", "media_creation_node",26), ("media_creation_record", "media_creation_record",26),
    ("translation_history", "translation_history",30), ("usage_record", "usage_record",31),
];

fn available(kind: &str, since: u32, version: u32) -> bool {
    version >= since && (kind != "memory" || version < 28)
}

fn key(column: &str) -> &str {
    match column {
        "create_at" | "created_at" => "created_ms",
        "update_at" | "updated_at" => "updated_ms",
        "last_access_at" => "last_used_ms",
        "consolidated_at" => "consolidated_ms",
        other => other,
    }
}

fn parsed(v: &Value) -> Result<Value, Error> {
    if let Some(s) = v.as_str() { Ok(serde_json::from_str(s)?) } else { Ok(v.clone()) }
}

fn favorite(data: &mut Value) {
    let Ok(v) = parsed(&data["ref_json"]) else { return };
    if let Some(cid) = v["conversationId"].as_str() {
        data["conversation_id"] = cid.into();
        if let Some(mid) = v["messageId"].as_str() { data["message_id"] = scoped_id(cid,mid).into(); }
        if let Some(node) = v["nodeId"].as_str() { data["revision_group_id"] = node.into(); }
    }
}

fn decode(kind: &str, mut row: Value, doc: &Document) -> Result<Entity, Error> {
    let id = match kind {
        "memory_doc" => scoped_id(text(&row["assistant_id"] )?,text(&row["path"])?),
        "memory_consolidation" => text(&row["conversation_id"])?.to_owned(),
        _ => match row.as_object_mut().ok_or_else(invalid)?.remove("id").ok_or_else(invalid)? {
            Value::String(id) => id,
            Value::Number(n) if n.is_i64() => n.to_string(),
            _ => return Err(invalid()),
        },
    };
    let Value::Object(fields) = row else { return Err(invalid()) };
    let mut data = json!({});
    for (field,v) in fields {
        if v.is_array() || v.is_object() { return Err(invalid()); }
        if field.ends_with("_at") && !(v.is_i64() || (field == "last_access_at" && v.is_null())) { return Err(invalid()); }
        data[key(&field)] = v;
    }
    match kind {
        "memory_doc" => {
            text(&data["content"])?;
            data["pinned"] = matches!(data["path"].as_str(),Some("/profile.md" | "/preferences.md")).into();
        }
        "memory" => { text(&data["assistant_id"])?; text(&data["content"])?; }
        "workspace" => {
            data["kind"] = data["type"].as_str().unwrap_or("LOCAL").to_ascii_lowercase().into();
            for field in ["ssh_config", "storage_mounts"] {
                if data[field].is_string() { data[field] = parsed(&data[field])?; }
            }
        }
        "favorite" => favorite(&mut data),
        "managed_file" | "gen_media" => {
            let field = if kind == "gen_media" { "path" } else { "relative_path" };
            if doc.assets.contains_key(text(&data[field])?) { data["asset_id"] = data[field].clone(); }
        }
        _ => {}
    }
    Ok(Entity::new(kind,id,data))
}

pub(super) fn read(doc: &mut Document, db: &Database, version: u32) -> Result<(),Error> {
    doc.scope.insert("memories".into());
    doc.scope.insert("workspaces".into());
    if version >= 26 { doc.scope.insert("creations".into()); }
    if version >= 31 { doc.scope.insert("usage".into()); }
    for &(kind,table,since) in TABLES {
        if !available(kind,since,version) { continue; }
        each(db,&format!("SELECT * FROM {table} ORDER BY rowid"),|row| {
            let e = decode(kind,row,doc)?;
            doc.push(e)
        })?;
    }
    let devices = doc.of("workspace").filter(|e| !e.data["ssh_config"].is_null()
        || e.data["storage_mounts"].as_array().is_some_and(|v| !v.is_empty())).count();
    if devices > 0 {
        doc.diagnostics.push(Diagnostic::info("device_dependent", "workspace",
            "Keystore-protected SSH credentials and mounted directories depend on the original device.").counted(devices));
    }
    Ok(())
}

// A Markdown memory is keyed by the owning assistant and the complete path,
// never by its body. Bring converted memories into that namespace before merge.
pub(super) fn canonical_ids(doc: &mut Document) -> Result<(),Error> {
    let mut paths = HashSet::new();
    for e in &mut doc.entities {
        if e.kind != "memory_doc" { continue; }
        let owner = text(&e.data["assistant_id"])?;
        let path = text(&e.data["path"])?;
        if owner.is_empty() || path.is_empty() || !paths.insert((owner,path)) {
            return Err(Error::new("input.conflict", "A memory document has an invalid or duplicate owner and path"));
        }
        let id = scoped_id(owner,path);
        if e.id != id {
            if doc.dirty.remove(&(e.kind.clone(),e.id.clone())) { doc.dirty.insert((e.kind.clone(),id.clone())); }
            e.id = id;
        }
    }
    Ok(())
}

pub(super) fn backfill_usage(doc: &mut Document) -> Result<(), Error> {
    // Apply only to the final merged document. A source without a ledger
    // must not populate a ledger that the base supplied, even if it is empty.
    if doc.scope.contains("usage") || doc.of("usage_record").next().is_some()
        || doc.dirty.iter().any(|(kind, _)| kind == "usage_record")
    {
        return Ok(());
    }
    let owners: HashMap<_,_> = doc.of("conversation").map(|e|(e.id.as_str(),&e.data)).collect();
    let mut new = Vec::new();
    let mut fallbacks = 0;
    for msg in doc.of("message") {
        let d = &msg.data;
        if d["role"] != "assistant" { continue; }
        let u = &d["usage"];
        let prompt = number(&u["prompt"]).unwrap_or_default();
        let completion = number(&u["completion"]).unwrap_or_default();
        if prompt <= 0 && completion <= 0 { continue; }
        let cid = text(&d["conversation_id"])?;
        let conv = owners.get(cid).ok_or_else(invalid)?;
        let time = number(&d["created_ms"]).or_else(||number(&d["created_us"]).map(|v|v/1000)).unwrap_or_else(|| {
            fallbacks += 1;
            number(&conv["created_ms"]).unwrap_or_default()
        });
        new.push(Entity::new("usage_record",(new.len()+1).to_string(),json!({
            "source":"CHAT", "created_ms":time, "conversation_id":cid, "assistant_id":conv["assistant_id"],
            "model_id":d["model_id"], "provider_id":d["provider_id"], "model_name":d["model_snapshot"]["modelId"],
            "prompt_tokens":prompt,"completion_tokens":completion,"cached_tokens":number(&u["cached"]).unwrap_or_default(),
        })));
    }
    if fallbacks > 0 { doc.diagnostics.push(Diagnostic::info("value_defaulted", "timestamp",
        "A reconstructed usage timestamp came from the conversation.").counted(fallbacks)); }
    if !new.is_empty() {
        doc.diagnostics.push(Diagnostic::info("usage_history_reconstructed", "usage",
            "CHAT usage was reconstructed from assistant whole-turn token counts.").counted(new.len()));
        doc.entities.extend(new);
    }
    doc.scope.insert("usage".into());
    Ok(())
}

fn project_usage(doc: &mut Document) {
    let mut partial = 0;
    for event in doc.entities.iter_mut().filter(|e| e.kind == "usage_event") {
        let d = &event.data;
        let created = number(&d["created_ms"]).or_else(|| number(&d["timestamp"]).map(|v| {
            if doc.format == "cherry-studio" { v } else { v.div_euclid(1000) }
        })).unwrap_or_default();
        let source = match d["purpose"].as_str().unwrap_or_default().to_ascii_lowercase().as_str() {
            "chat" => "CHAT", "translation" | "translate" => "TRANSLATE", "title" => "TITLE",
            "suggestion" => "SUGGESTION", "ocr" => "OCR", "compress" => "COMPRESS", _ => "API",
        };
        partial += 1;
        event.kind = "usage_record".into();
        event.data = json!({"created_ms":created, "source":source,
            "provider_id":d["provider_id"], "model_id":d["model_id"], "model_name":d["model_id"],
            "assistant_id":d["assistant_id"], "conversation_id":d["conversation_id"],
            "prompt_tokens":number(&d["input_tokens"]).unwrap_or_default(),
            "completion_tokens":number(&d["output_tokens"]).unwrap_or_default(),
            "cached_tokens":number(&d["cache_read_tokens"]).unwrap_or_default()});
    }
    if partial > 0 {
        doc.scope.insert("usage".into());
        doc.diagnostics.push(Diagnostic::loss("unsupported_data","usage",
            "Room keeps event tokens but not all source, cost, timing and revision attributes.").counted(partial));
    }
}

pub(super) fn project(doc: &mut Document, legacy: bool) -> Result<(), Error> {
    if doc.format != FORMAT {
        let mut workspaces = 0;
        let mut folders = 0;
        let mut favorites = 0;
        let mut precision = 0;
        for e in &mut doc.entities {
            let d = &mut e.data;
            match e.kind.as_str() {
                "workspace" => {
                    workspaces += 1;
                    *d = json!({"name":d["name"].as_str().unwrap_or_default(),"root":room_id("workspace",&e.id),
                        "type":"LOCAL", "kind":"local", "shell_status":"BROKEN", "tool_approvals":"{}",
                        "created_ms":number(&d["created_ms"]).unwrap_or_default(),
                        "updated_ms":number(&d["updated_ms"]).unwrap_or_default(),"last_used_ms":d["last_used_ms"],
                        "storage_mounts":[],"shell_compatibility_mode":0});
                }
                "folder" => {
                    if d["parent_id"].is_string() { folders += 1; }
                    if !d["name"].is_string() { d["name"] = d["title"].as_str().unwrap_or_default().into(); }
                    if d["assistant_id"].is_null() { d["assistant_id"] = "0950e2dc-9bd5-4801-afa3-aa887aa36b4e".into(); }
                }
                "favorite" => {
                    if d["message_id"].is_string() && d["conversation_id"].is_string() {
                        d["type"] = "node".into();
                        d["snapshot_json"] = "".into();
                        favorites += 1;
                    }
                }
                "conversation" | "translation_history" => {
                    if e.kind == "translation_history" && d["model_id"].is_null() { d["model_id"] = "".into(); }
                    for key in ["created_us", "updated_us"] {
                        if number(&d[key]).is_some_and(|v|v%1000 != 0) { precision += 1; }
                    }
                }
                _ => {}
            }
        }
        for (count,code,domain,detail) in [
            (workspaces,"workspace_metadata_only","workspace","Only workspace metadata was copied; shell grants, host paths and local files cannot be restored."),
            (folders,"unsupported_data","folder","Nested folders were flattened."),
            (favorites,"unsupported_data","favorite","Room favorites point to a node, not a particular revision."),
            (precision,"timestamp_precision_lost","timestamp","Room stores these timestamps in whole milliseconds."),
        ] { if count>0 { doc.diagnostics.push(Diagnostic::loss(code,domain,detail).counted(count)); } }
        if !legacy { project_usage(doc); }
    }
    migrate(doc, legacy)
}

pub(super) fn migrate(doc: &mut Document, legacy: bool) -> Result<(),Error> {
    if !crate::has_database(doc) { return Ok(()); }
    if legacy {
        let mut removed = HashMap::<String,usize>::new();
        doc.entities.retain(|e| {
            if TABLES.iter().any(|&(kind,_,since)|kind == e.kind && since>LEGACY) {
                *removed.entry(e.kind.clone()).or_default() += 1;
                false
            } else { true }
        });
        for (kind,count) in removed {
            doc.diagnostics.push(Diagnostic::loss("unsupported_data",&kind,"Room 24 has no corresponding table.").counted(count));
        }
        return Ok(());
    }
    if doc.format == FORMAT && doc.native["schema_version"].as_u64().is_some_and(|n|n<29) {
        let existing: HashSet<_> = doc.of("memory_consolidation").filter_map(|e|e.data["conversation_id"].as_str()).collect();
        let migrated = doc.of("conversation").filter(|e|!existing.contains(e.id.as_str())
            && !doc.dirty.contains(&("memory_consolidation".into(),e.id.clone())))
            .map(|e|Entity::new("memory_consolidation",&e.id,json!({"conversation_id":e.id,
                "consolidated_ms":number(&e.data["updated_ms"]).unwrap_or_default()}))).collect::<Vec<_>>();
        doc.entities.extend(migrated);
    }
    Ok(())
}

fn prepare_favorites(doc: &mut Document) -> Result<(), Error> {
    if doc.of("favorite").next().is_none() { return Ok(()); }
    let ids = Identities::new(doc);
    let mut refs = HashSet::new();
    let mut updates = Vec::new();
    let mut missing = 0;
    let mut duplicates = 0;
    for (i,e) in doc.entities.iter().enumerate().filter(|(_,e)|e.kind == "favorite") {
        let data = &e.data;
        let mut changes = None;
        if let Some(cid) = data["conversation_id"].as_str() {
            let cid = room_id("conversation",cid);
            let mid = data["message_id"].as_str();
            if data["type"] == "node" {
                let node = mid.and_then(|m|ids.nodes.get(m)).map(String::as_str).or_else(||data["revision_group_id"].as_str());
                if let Some(node) = node {
                    let key = format!("node:{cid}:{node}");
                    let mut payload = parsed(&data["ref_json"]).ok().filter(Value::is_object).unwrap_or_else(||json!({}));
                    if payload["conversationId"] != cid || payload["nodeId"] != node || data["ref_key"] != key {
                        payload["conversationId"] = cid.into();
                        payload["nodeId"] = node.into();
                        changes = Some((key,payload));
                    }
                }
            } else if let Some(mid) = mid.and_then(|m|ids.messages.get(m)) {
                let mut payload = parsed(&data["ref_json"]).ok().filter(Value::is_object).unwrap_or_else(||json!({}));
                if payload["conversationId"] != cid || payload["messageId"] != *mid {
                    let key = format!("message:{cid}:{mid}");
                    payload["conversationId"] = cid.into();
                    payload["messageId"] = mid.clone().into();
                    changes = Some((key,payload));
                }
            }
        }
        let key = changes.as_ref().map(|(k,_)|k.as_str()).or_else(||data["ref_key"].as_str());
        let Some(key) = key else { missing += 1; updates.push((i,None)); continue; };
        if !refs.insert(key.to_owned()) { duplicates += 1; updates.push((i,None)); continue; }
        if changes.is_some() { updates.push((i,changes)); }
    }
    for (i,item) in updates.into_iter().rev() {
        if let Some((key,payload)) = item {
            let data = &mut doc.entities[i].data;
            data["ref_key"] = key.into();
            data["ref_json"] = payload.to_string().into();
        } else { doc.entities.remove(i); }
    }
    if duplicates+missing > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data","favorite",
            "Favorites with a missing or already bookmarked target could not be represented.").counted(duplicates+missing));
    }
    Ok(())
}

pub(super) fn prepare(doc: &mut Document, _legacy: bool) -> Result<(),Error> {
    prepare_favorites(doc)?;
    let mut assets:HashMap<_,_> = doc.entities.iter().filter(|e| e.kind == "asset")
        .map(|a| (a.id.clone(), (a.data["entry"].clone(), a.data["size"].clone()))).collect();
    let mut paths = HashSet::new();
    for e in doc.entities.iter_mut().filter(|e| e.kind == "managed_file") {
        if let Some((entry,size)) = e.data["asset_id"].as_str().and_then(|id|assets.remove(id)) {
            e.data["relative_path"] = entry;
            e.data["size_bytes"] = size;
        }
        if !paths.insert(text(&e.data["relative_path"])?.to_owned()) {
            return Err(Error::new("input.conflict","Conflicting managed file registrations"));
        }
    }
    let mut added = Vec::new();
    for asset in doc.of("asset") {
        if !assets.contains_key(&asset.id) { continue; }
        let path = text(&asset.data["entry"])?;
        if paths.contains(path) || path.starts_with("skills/") { continue; }
        if doc.format == FORMAT && !doc.dirty.contains(&(asset.kind.clone(),asset.id.clone())) { continue; }
        let (folder,_) = path.split_once('/').ok_or_else(invalid)?;
        added.push(Entity::new("managed_file",room_id("managed_file",path),json!({
            "folder":folder,"relative_path":path,"display_name":asset.data["name"].as_str().unwrap_or_else(||path.rsplit('/').next().unwrap_or(path)),
            "mime_type":asset.data["mime"].as_str().unwrap_or_else(||files::mime(path)),"size_bytes":asset.data["size"],
            "created_ms":number(&asset.data["created_ms"]).unwrap_or_default(),"updated_ms":number(&asset.data["updated_ms"]).unwrap_or_default(),
            "asset_id":asset.id,
        })));
    }
    doc.entities.extend(added);
    Ok(())
}

fn foreign_id(kind:&str, v:&Value) -> Value {
    match v.as_str() {
        Some("__global__") => v.clone(),
        Some(id) if !id.is_empty() => room_id(kind,id).into(),
        _ => v.clone(),
    }
}

pub(super) fn write(doc: &Document, db: &Database, ids: &Identities<'_>, legacy: bool) -> Result<(),Error> {
    let version = if legacy { LEGACY } else { LATEST };
    for &(kind,table,since) in TABLES {
        if !available(kind,since,version) { continue; }
        let columns = db.query(&format!("PRAGMA table_info({table})"),&[])?;
        let numeric = matches!(kind,"memory" | "gen_media" | "managed_file" | "usage_record");
        // Merges may turn one of two colliding integer PKs into an opaque ID.
        // Insert preserved IDs first, then let SQLite allocate the others.
        let entities = doc.of(kind);
        let mut deferred = Vec::new();
        for e in entities {
            let data = &e.data;
            let mut row = json!({});
            for col in &columns {
                let column = text(&col["name"])?;
                let k = key(column);
                let value = &data[k];
                row[column] = match column {
                    "id" if numeric => json!(e.id.parse::<i64>().ok()),
                    "id" if kind == "workspace" => room_id("workspace",&e.id).into(),
                    "id" => e.id.clone().into(),
                    "assistant_id" => foreign_id("assistant",value),
                    "conversation_id" => foreign_id("conversation",value),
                    "model_id" if kind == "usage_record" => ids.model(&data["provider_id"],value).map(Value::from).unwrap_or_else(||value.clone()),
                    "created_at" | "create_at" => number(value).unwrap_or_default().into(),
                    "updated_at" | "update_at" => number(value).or_else(||number(&data["created_ms"])).unwrap_or_default().into(),
                    "type" if kind == "workspace" => data["kind"].as_str().or_else(||value.as_str()).unwrap_or("local").to_ascii_uppercase().into(),
                    "tool_approvals" | "storage_mounts" | "ssh_config" | "draft" | "params" | "inputs" | "outputs"
                        if value.is_object() || value.is_array() => value.to_string().into(),
                    _ if value.is_null() && !col["dflt_value"].is_null() => continue,
                    _ => value.clone(),
                };
            }
            if numeric && row["id"].is_null() { deferred.push(row); }
            else { db.insert(table,&row)?; }
        }
        for row in deferred { db.insert(table,&row)?; }
    }
    Ok(())
}
