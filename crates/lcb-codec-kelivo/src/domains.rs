//! Drift's business tables, revision attachments and independent collections.
//! Settings and their SQL mirrors are two encodings of the same records. Never
//! replay the input payload after the document has been edited or scrubbed.
use crate::{chats, schema, settings};
use chrono::{Datelike, Utc};
use lcb_core::{scoped_id, Database, Diagnostic, Document, Entity, Error};
use lcb_storage::{quote_ident, StorageError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

const PROVIDERS: &str = "provider_configs_v1";
const ORDER: &str = "providers_order_v1";
const ORDER_ONLY: &str = "__kelivo_provider_order_only__";
const EXTENSIONS: &str = "extension_entity_rows";
const META: &str = "chat_storage_meta_rows";
const RECEIPTS: &[&str] = &["hive_migration_complete_v1", "business_migration_complete_v1"];

// Cuplivo rebuilds the local edit ledger and owns all restored creation batches.
// Retaining peer marks would disable Retry on the receiving device.
fn device_local_meta(key: &str) -> bool {
    matches!(key, "business_user_written_keys_v1" | "business_user_written_keys_seeded_v1")
        || key.starts_with("creation_received_batch_v1:")
}

// BusinessEntityKind lists only. In particular, ASR services and environment
// variables are preferences, not additional extension kinds.
const LISTS: &[(&str, &str)] = &[
    ("assistants_v1", "assistant_rows"),
    ("provider_groups_v1", "provider_group_rows"),
    ("mcp_servers_v1", "mcp_server_rows"),
    ("world_books_v1", "world_book_rows"),
    ("assistant_memories_v1", "assistant_memory_rows"),
    ("quick_phrases_v1", "quick_phrase_rows"),
    ("search_services_v1", "search_service_rows"),
    ("tts_services_v1", "tts_service_rows"),
    ("instruction_injections_v1", "instruction_injection_rows"),
    ("assistant_tags_v1", "assistant_tag_rows"),
    ("memory_entries_v1", "memory_entry_rows"),
    ("user_profile_fields_v1", "user_profile_field_rows"),
];

const SHARED_EXTENSIONS: &[(&str, &str)] = &[
    ("workspaces_v1", "workspace"), ("skills_v1", "skill"),
];
const CUPLIVO_EXTENSIONS: &[(&str, &str)] = &[
    ("group_chats_v1", "groupChat"),
    ("compression_templates_v1", "compressionTemplate"),
    ("compression_recipes_v1", "compressionRecipe"),
];

fn extensions(target: &str) -> impl Iterator<Item = (&'static str, &'static str)> {
    let extra = if target == "cuplivo" { CUPLIVO_EXTENSIONS } else { &[] };
    SHARED_EXTENSIONS.iter().chain(extra).copied()
}

fn business_key(key: &str) -> bool {
    matches!(key, PROVIDERS | ORDER) || LISTS.iter().any(|pair| pair.0 == key)
        || extensions("cuplivo").any(|(name, _)| name == key)
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid Drift business record or association")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Inconsistent Drift row identity or ownership")
}

fn text<'a>(row: &'a Value, name: &str) -> Result<&'a str, Error> {
    row[name].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(invalid)
}

fn decode(v: &Value) -> Result<Value, Error> {
    match v.as_str() {
        Some(s) => Ok(serde_json::from_str(s)?),
        None => Ok(v.clone()),
    }
}

fn selected(doc: &Document, key: &str) -> bool {
    !doc.native["manifest"]["scope"].is_object() || doc.scope.contains(settings::scope(key))
}

// SQL update clocks are independent of the payload's own clocks (notably
// entry_updated_at). They never need a second copy of the payload or secrets.
fn remember(doc: &mut Document, key: &str, id: &str, row: &Value) -> Result<(), Error> {
    let clock = row["updated_at"].as_i64().ok_or_else(invalid)?;
    let slot = &mut doc.native["business_rows"][key][id];
    *slot = json!({"updated_at": clock});
    if row["owner_id"].is_string() { slot["owner_id"] = row["owner_id"].clone(); }
    Ok(())
}

fn read_business(doc: &mut Document, key: &str, row: &Value) -> Result<(), Error> {
    if !selected(doc, key) { return Ok(()); }
    let id = text(row, "id")?;
    if key == "memory_entries_v1" {
        if let Some(declared) = doc.native["manifest"]["businessEntityRowIds"][key].as_array() {
            // Classic Drift databases can carry a legacy assistant identity
            // placeholder that is absent from the archive's declared entity
            // list and settings mirror.
            if !declared.iter().any(|value| value.as_str() == Some(id)) {
                return Ok(());
            }
        }
    }
    let mut raw = decode(&row["payload"])?;
    if !raw.is_object() { return Err(invalid()); }
    match key {
        "memory_entries_v1" => {
            // A stale payload must not make an archived/private row visible.
            for (field, column) in [
                ("id", "id"), ("scope", "scope"), ("assistantId", "assistant_id"),
                ("type", "type"), ("status", "status"), ("content", "content"),
                ("createdAt", "entry_created_at"), ("updatedAt", "entry_updated_at"),
            ] {
                raw[field] = row[column].clone();
            }
        }
        "assistant_memories_v1" => {
            raw["assistantId"] = text(row, "assistant_id")?.into();
            raw["scope"] = "assistant".into();
        }
        _ => {}
    }
    settings::decode_row(doc, key, id, raw)?;
    remember(doc, key, id, row)
}

fn read_providers(doc: &mut Document, db: &Database) -> Result<(), Error> {
    if !selected(doc, PROVIDERS) { return Ok(()); }
    let mut order = Vec::new();
    for row in db.query("SELECT provider_key,payload,updated_at FROM provider_rows ORDER BY sort_order,provider_key", &[])? {
        let id = text(&row, "provider_key")?;
        let raw = decode(&row["payload"])?;
        if raw["enabled"] != ORDER_ONLY || raw.as_object().is_none_or(|o| o.len() != 1) {
            settings::decode_row(doc, PROVIDERS, id, raw)?;
        }
        remember(doc, PROVIDERS, id, &row)?;
        order.push(Value::from(id));
    }
    if !order.is_empty() {
        settings::decode_row(doc, ORDER, ORDER, Value::Array(order))?;
    }
    Ok(())
}

fn read_preferences(doc: &mut Document, db: &Database) -> Result<(), Error> {
    for row in db.query("SELECT key,value,updated_at FROM preference_rows", &[])? {
        let key = text(&row, "key")?;
        if !business_key(key) && selected(doc, key) {
            settings::decode_row(doc, key, key, decode(&row["value"])?)?;
            remember(doc, "preference_rows", key, &row)?;
        }
    }
    Ok(())
}

fn read_extension(doc: &mut Document, staged: &mut Document, row: Value) -> Result<(), Error> {
    let kind = text(&row, "kind")?;
    if let Some((key, _)) = extensions("cuplivo").find(|&(_, name)| name == kind) {
        return read_business(staged, key, &row);
    }
    if kind == "conversationContext" || !doc.scope.contains("chats") { return Ok(()); }
    let original = text(&row, "id")?;
    if kind == "messageFavorite" {
        let owner = text(&row, "owner_id")?;
        let message = scoped_id(owner, original);
        let created = row["sort_order"].as_i64().ok_or_else(invalid)?;
        let updated = row["updated_at"].as_i64().ok_or_else(invalid)?;
        let data = json!({"type":"message", "message_id":message, "conversation_id":owner,
            "created_us":created, "created_ms":created.div_euclid(1000),
            "updated_us":updated, "updated_ms":updated.div_euclid(1000), "payload":row["payload"]});
        return doc.push(Entity::new("favorite", message, data));
    }
    let id = scoped_id(&doc.format, &scoped_id(kind, original));
    let mut data = row;
    data["source"] = doc.format.as_str().into();
    doc.push(Entity::new("extension", id, data))
}

fn memory_columns(row: &mut Value, payload: &Value) -> Result<(), Error> {
    let content = payload["content"].as_str().ok_or_else(invalid)?;
    let created = payload["createdAt"].as_i64().ok_or_else(invalid)?;
    let updated = payload["updatedAt"].as_i64().ok_or_else(invalid)?;
    let scope = text(payload, "scope")?;
    match scope {
        "global" if payload["assistantId"].is_null() => {}
        "assistant" => { text(payload, "assistantId")?; }
        _ => return Err(invalid()),
    }
    if updated < created { return Err(invalid()); }
    row["scope"] = scope.into();
    row["assistant_id"] = payload["assistantId"].clone();
    row["type"] = text(payload, "type")?.into();
    row["status"] = payload["status"].as_str().unwrap_or("active").into();
    row["content"] = content.into();
    row["content_normalized"] = content.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().into();
    row["entry_created_at"] = created.into();
    row["entry_updated_at"] = updated.into();
    Ok(())
}

fn metadata<'a>(doc: &'a Document, target: &str, key: &str, id: &str) -> &'a Value {
    if doc.format == target { &doc.native["business_rows"][key][id] } else { &Value::Null }
}

fn write_providers(doc: &Document, db: &Database, target: &str, values: &Value) -> Result<(), Error> {
    let configs = match values.get(PROVIDERS) {
        Some(v) => decode(v)?, None => json!({}),
    };
    let configs = configs.as_object().ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    let marker = json!({"enabled":ORDER_ONLY});
    let order = values[ORDER].as_array().map(Vec::as_slice).unwrap_or_default();
    for key in order.iter().filter_map(Value::as_str).chain(configs.keys().map(String::as_str)) {
        if !seen.insert(key) { continue; }
        let payload = configs.get(key).unwrap_or(&marker);
        if key.trim().is_empty() || !payload.is_object() { return Err(invalid()); }
        db.insert("provider_rows", &json!({"provider_key":key, "sort_order":seen.len()-1,
            "payload":serde_json::to_string(payload)?,
            "updated_at":metadata(doc,target,PROVIDERS,key)["updated_at"].as_i64().unwrap_or(0)}))?;
    }
    Ok(())
}

// Generate row IDs and SQL in the very same traversal. The ID of a service
// without a payload ID lives only in SQLite and businessEntityRowIds.
fn mirrors(doc: &Document, db: Option<&Database>, target: &str, values: &Value) -> Result<Value, Error> {
    let mut ids = Map::new();
    let lists = LISTS.iter().map(|&(key, table)| (key, table, None))
        .chain(extensions(target).map(|(key, kind)| (key, EXTENSIONS, Some(kind))));
    for (key, table, extension) in lists {
        let Some(value) = values.get(key) else { continue };
        let Value::Array(payloads) = decode(value)? else { return Err(invalid()) };
        let order = settings::row_ids(doc, key);
        if payloads.len() != order.len() { return Err(conflict()); }
        for (index, (payload, &id)) in payloads.into_iter().zip(&order).enumerate() {
            if !payload.is_object() || id.trim().is_empty() || payload["id"].as_str()
                .is_some_and(|s| !s.trim().is_empty() && s != id) { return Err(conflict()); }
            let Some(db) = db else { continue };
            // Cuplivo merges the library twice if it is present in both carriers.
            if matches!(extension, Some("compressionTemplate" | "compressionRecipe")) { continue; }
            let meta = metadata(doc, target, key, id);
            let updated = meta["updated_at"].as_i64().or_else(|| payload["updatedAt"].as_i64()).unwrap_or(0);
            let mut row = json!({"id":id,"sort_order":index,"updated_at":updated,
                "payload":serde_json::to_string(&payload)?});
            if let Some(kind) = extension {
                row["kind"] = kind.into();
                row["owner_id"] = payload.get("ownerId").unwrap_or(&meta["owner_id"]).clone();
            } else if key == "assistant_memories_v1" {
                row["assistant_id"] = text(&payload, "assistantId")?.into();
            } else if key == "memory_entries_v1" {
                memory_columns(&mut row, &payload)?;
            }
            db.insert(table, &row)?;
        }
        ids.insert(key.into(), serde_json::to_value(order)?);
    }
    if let Some(db) = db {
        write_providers(doc, db, target, values)?;
        for (key, value) in values.as_object().ok_or_else(invalid)? {
            if business_key(key) { continue; }
            let updated = metadata(doc, target, "preference_rows", key)["updated_at"].as_i64().unwrap_or(0);
            db.insert("preference_rows", &json!({"key":key,"value":serde_json::to_string(value)?,"updated_at":updated}))?;
        }
    }
    Ok(Value::Object(ids))
}

pub(crate) fn row_ids(doc: &Document, target: &str, settings: &Value) -> Result<Value, Error> {
    mirrors(doc, None, target, settings)
}

pub(crate) const KINDS: &[&str] = &[
    "extension", "favorite", "tombstone", "chat_storage_meta", "drift_asset", "message_asset",
    "asset_gc", "gc_audit", "asset_reference_dirty", "generation_run", "message_prompt",
    "gen_ui_surface_state", "generation_topic", "generation_batch", "generation_item",
    "usage_event", "usage_day",
];

// Order matters for a fresh database: asset references and generation items
// have immediate foreign keys. The transcript itself is written by chats first.
const ROWS: &[(&str, &str)] = &[
    ("drift_asset", "asset_rows"),
    ("message_asset", "message_asset_rows"),
    ("asset_gc", "asset_gc_rows"),
    ("gc_audit", "gc_audit_rows"),
    ("asset_reference_dirty", "asset_reference_dirty_rows"),
    ("generation_run", "generation_run_rows"),
    ("message_prompt", "message_prompt_rows"),
    ("gen_ui_surface_state", "gen_ui_surface_state_rows"),
    ("tombstone", "tombstone_rows"),
    ("chat_storage_meta", META),
    ("generation_topic", "generation_topic_rows"),
    ("generation_batch", "generation_batch_rows"),
    ("generation_item", "generation_item_rows"),
    ("usage_event", "usage_event_rows"),
    ("usage_day", "usage_day_rows"),
];

fn scope_for(kind: &str) -> &'static str {
    match kind {
        "generation_topic" | "generation_batch" | "generation_item" => "creations",
        _ => "chats",
    }
}

fn portable_name(name: &str) -> &str {
    match name {
        "topic_id" => "generation_topic_id",
        "batch_id" => "generation_batch_id",
        "parent_item_id" => "generation_item_id",
        "asset_id" => "drift_asset_id",
        "revision_id" | "target_revision_id" => "message_id",
        _ => name,
    }
}

const DAY_KEY: &[&str] = &["local_day", "provider_id", "model_id", "purpose", "assistant_id", "currency"];

fn day_id(data: &Value) -> Result<String, Error> {
    // Neither provider nor model IDs have a reserved separator.
    Ok(serde_json::to_string(&DAY_KEY.iter().map(|&key| &data[key]).collect::<Vec<_>>())?)
}

fn row_id(kind: &str, data: &Value) -> Result<String, Error> {
    Ok(match kind {
        "usage_day" => day_id(data)?,
        "gc_audit" | "usage_event" => data["id"].as_i64().ok_or_else(invalid)?.to_string(),
        "tombstone" => scoped_id(text(data, "scope")?, text(data, "entity_id")?),
        "message_asset" => scoped_id(text(data, "message_id")?,
            &scoped_id(text(data, "drift_asset_id")?, text(data, "kind")?)),
        "asset_gc" => text(data, "drift_asset_id")?.into(),
        "chat_storage_meta" => text(data, "key")?.into(),
        "gen_ui_surface_state" => scoped_id(text(data, "message_id")?, text(data, "surface_key")?),
        "message_prompt" | "asset_reference_dirty" => text(data, "message_id")?.into(),
        _ => text(data, "id")?.into(),
    })
}

fn read_row(doc: &mut Document, kind: &str, mut data: Value) -> Result<(), Error> {
    let fields = data.as_object_mut().ok_or_else(invalid)?;
    for column in ["topic_id", "batch_id", "parent_item_id", "asset_id", "revision_id", "target_revision_id"] {
        if let Some(value) = fields.remove(column) { fields.insert(portable_name(column).into(), value); }
    }
    if let (Some(owner), Some(raw)) = (data["conversation_id"].as_str(), data["message_id"].as_str()) {
        data["message_id"] = scoped_id(owner, raw).into();
    }
    let id = row_id(kind, &data)?;
    if matches!(kind, "generation_item" | "drift_asset") {
        for field in ["path", "thumbnail_path"] {
            if let Some(entry) = data[field].as_str().and_then(managed_entry).filter(|p| doc.assets.contains_key(p)) {
                if field == "path" { data["asset_id"] = entry.into(); }
                else { data["related_asset_ids"] = json!([entry]); }
            }
        }
    } else if kind == "generation_batch" {
        let refs = decode(&data["references_json"])?;
        let entries: Vec<_> = refs.as_array().ok_or_else(invalid)?.iter().map(|item| {
            item["path"].as_str().and_then(managed_entry).filter(|p| doc.assets.contains_key(p))
        }).collect();
        if !entries.is_empty() { data["asset_ids"] = serde_json::to_value(entries)?; }
    }
    if kind == "chat_storage_meta" {
        // These receipts describe the newly sealed store, not user records.
        if RECEIPTS.contains(&id.as_str()) || device_local_meta(&id) { return Ok(()); }
    } else {
        data.as_object_mut().ok_or_else(invalid)?.remove("id");
    }
    doc.push(Entity::new(kind, id, data))
}

fn visit(db: &Database, sql: &str, mut accept: impl FnMut(Value) -> Result<(), Error>) -> Result<(), Error> {
    // Stream potentially large request ledgers and prompt snapshots. Keep the
    // original codec error rather than reducing it to a storage error.
    let mut failure = None;
    let result = db.each(sql, &[], |row| accept(row).map_err(|e| {
        failure = Some(e);
        StorageError::new("input.invalid", "Invalid Drift record")
    }));
    if let Some(e) = failure { return Err(e); }
    Ok(result?)
}

pub(crate) fn read(doc: &mut Document, db: &Database) -> Result<(), Error> {
    let tables: HashSet<_> = schema::tables(db)?.into_iter().collect();
    // Decode the mirror into its own indexed document. Matching on (kind, id)
    // once avoids a document-wide search for every incoming SQL record.
    let mut staged = Document::new(&doc.format);
    staged.scope.clone_from(&doc.scope);
    staged.native["manifest"]["scope"] = doc.native["manifest"]["scope"].clone();
    if let Some(ids) = doc.native["manifest"]["businessEntityRowIds"].as_object() {
        staged.native["manifest"]["businessEntityRowIds"] = Value::Object(ids.clone());
    }
    if tables.contains("preference_rows") { read_preferences(&mut staged, db)?; }
    if tables.contains("provider_rows") { read_providers(&mut staged, db)?; }
    for &(key, table) in LISTS {
        if !tables.contains(table) || !selected(doc, key) { continue; }
        let sql = format!("SELECT * FROM {} ORDER BY sort_order,id", quote_ident(table));
        visit(db, &sql, |row| read_business(&mut staged, key, &row))?;
    }
    if tables.contains(EXTENSIONS) {
        visit(db, "SELECT kind,id,sort_order,owner_id,payload,updated_at FROM extension_entity_rows ORDER BY kind,sort_order,id",
            |row| read_extension(doc, &mut staged, row))?;
    }
    settings::overlay(doc, staged)?;
    for &(kind, table) in ROWS {
        if !tables.contains(table) || !doc.scope.contains(scope_for(kind)) || chats::TABLES.contains(&table) { continue; }
        if kind == "usage_event" { doc.scope.insert("usage".into()); }
        let columns = schema::columns(db, table, &doc.format)?;
        let selected = columns.iter().map(|c| format!("r.{}", quote_ident(c))).collect::<Vec<_>>().join(",");
        // GenUI and the dirty queue carry only the native revision ID. Resolve
        // its conversation now, before normalizing the transcript.
        let sql = if matches!(kind, "gen_ui_surface_state" | "asset_reference_dirty") {
            format!("SELECT {selected},m.conversation_id FROM {} r JOIN message_rows m ON m.id=r.revision_id", quote_ident(table))
        } else {
            format!("SELECT {selected} FROM {} r", quote_ident(table))
        };
        visit(db, &sql, |row| read_row(doc, kind, row))?;
    }
    Ok(())
}

fn original<'a>(messages: &HashMap<&str, &'a Entity>, data: &'a Value) -> Result<&'a str, Error> {
    let id = text(data, "message_id")?;
    if let Some(message) = messages.get(id) {
        if data["conversation_id"].is_string() && data["conversation_id"] != message.data["conversation_id"] {
            return Err(conflict());
        }
        return Ok(message.data["original_id"].as_str().unwrap_or(&message.id));
    }
    // Historical usage and media rows deliberately outlive their chat.
    if let Some(owner) = data["conversation_id"].as_str() {
        if let Some(raw) = id.strip_prefix(&scoped_id(owner, "")) { return Ok(raw); }
    }
    Ok(id)
}

fn clock(data: &Value, ms: &str, us: &str) -> Result<i64, Error> {
    let micros = data[us].as_i64();
    match data[ms].as_i64() {
        Some(value) if micros.is_none_or(|n| n.div_euclid(1000) != value) => value.checked_mul(1000).ok_or_else(invalid),
        _ => Ok(micros.unwrap_or(0)),
    }
}

fn write_extensions(doc: &Document, db: &Database, target: &str, messages: &HashMap<&str, &Entity>) -> Result<(), Error> {
    for e in doc.of("extension") {
        let data = &e.data;
        let kind = text(data, "kind")?;
        if data["source"] != target || extensions("cuplivo").any(|(_, name)| name == kind)
            || matches!(kind, "messageFavorite" | "conversationContext") { return Err(conflict()); }
        let id = text(data, "id")?;
        let native_id = scoped_id(target, &scoped_id(kind, id));
        let id = if native_id == e.id { id } else { &e.id };
        db.insert(EXTENSIONS, &json!({"kind":kind,"id":id,"owner_id":data["owner_id"],
            "sort_order":data["sort_order"],"payload":data["payload"],"updated_at":data["updated_at"]}))?;
    }
    for e in doc.of("favorite") {
        let d = &e.data;
        let created = clock(d, "created_ms", "created_us")?;
        let updated = clock(d, "updated_ms", "updated_us")?;
        db.insert(EXTENSIONS, &json!({"kind":"messageFavorite", "id":original(messages,d)?,
            "owner_id":text(d,"conversation_id")?,"sort_order":created,"updated_at":updated,
            "payload":d["payload"].as_str().unwrap_or("{}")}))?;
    }
    Ok(())
}

fn wire_record(e: &Entity, columns: &[String], messages: &HashMap<&str, &Entity>) -> Result<Value, Error> {
    let mut row = Map::with_capacity(columns.len());
    for column in columns {
        let name = column.as_str();
        let field = portable_name(name);
        let value = match name {
            // Imported IDs may be UUIDs after a merge; NULL requests a fresh
            // local integer, never a lossy cast of a UUID to zero.
            "id" if matches!(e.kind.as_str(), "usage_event" | "gc_audit") => e.id.parse::<i64>().ok().into(),
            "id" | "key" => Value::from(e.id.as_str()),
            _ if field == "message_id" && e.data[field].is_string() => original(messages, &e.data)?.into(),
            _ => match e.data.get(field) {
                Some(value) => value.clone(),
                None => continue,
            },
        };
        row.insert(column.clone(), value);
    }
    Ok(Value::Object(row))
}

pub(crate) fn write(doc: &Document, db: &Database, target: &str, settings: &Value) -> Result<Value, Error> {
    let ids = mirrors(doc, Some(db), target, settings)?;
    let messages: HashMap<_, _> = doc.of("message").map(|m| (m.id.as_str(), m)).collect();
    if doc.scope.contains("chats") {
        for key in RECEIPTS { db.insert(META, &json!({"key":key,"value":"true"}))?; }
        write_extensions(doc, db, target, &messages)?;
    }
    for &(kind, table) in ROWS {
        if !doc.scope.contains(scope_for(kind)) { continue; }
        let mut entities = doc.of(kind).peekable();
        if entities.peek().is_none() { continue; }
        let columns = schema::columns(db, table, target)?;
        let numeric = matches!(kind, "usage_event" | "gc_audit");
        let mut allocate = Vec::new();
        for e in entities {
            if numeric && e.id.parse::<i64>().is_err() {
                allocate.push(e);
                continue;
            }
            let row = wire_record(e, &columns, &messages)?;
            db.insert(table, &row)?;
        }
        // Let SQLite allocate only after reserving every existing integer ID.
        for e in allocate {
            let row = wire_record(e, &columns, &messages)?;
            db.insert(table, &row)?;
        }
    }
    Ok(ids)
}

fn loss(doc: &mut Document, category: &str, detail: &str, count: usize) {
    if count > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", category, detail).counted(count));
    }
}

fn project_usage(doc: &mut Document) -> Result<(), Error> {
    let mut mapped = 0;
    let mut defaulted = 0;
    for e in &mut doc.entities {
        let room = e.kind == "usage_record";
        if !room && !(doc.format == "cherry-studio" && e.kind == "usage_event") { continue; }
        let d = &e.data;
        let timestamp = d["created_ms"].as_i64().or_else(|| d["timestamp"].as_i64())
            .unwrap_or_else(|| { defaulted += 1; 0 });
        let date = chrono::DateTime::<Utc>::from_timestamp_millis(timestamp).ok_or_else(invalid)?;
        let day = i64::from(date.year()) * 10000 + i64::from(date.month()) * 100 + i64::from(date.day());
        let purpose = d["purpose"].as_str().or_else(|| d["source"].as_str()).unwrap_or("other").to_ascii_lowercase();
        let input = if room { "prompt_tokens" } else { "input_tokens" };
        let output = if room { "completion_tokens" } else { "output_tokens" };
        let cache = if room { "cached_tokens" } else { "cache_read_tokens" };
        let model = d["model_id"].as_str().or_else(|| d["model_name"].as_str()).unwrap_or_default();
        let mut event = json!({
            "timestamp":date.timestamp_micros(), "local_day":day, "purpose":purpose,
            "provider_id":d["provider_id"].as_str().unwrap_or_default(), "model_id":model,
            "assistant_id":d["assistant_id"].as_str().unwrap_or_default(),
            "conversation_id":d["conversation_id"], "message_id":d["message_id"],
            "input_tokens":d[input].as_i64().unwrap_or_default(),
            "output_tokens":d[output].as_i64().unwrap_or_default(),
            "cache_read_tokens":d[cache].as_i64().unwrap_or_default(), "source":"backfill",
        });
        for field in ["cache_write_tokens", "reasoning_tokens", "estimated", "status", "duration_ms", "ttft_ms", "cost_micros", "currency"] {
            if !d[field].is_null() { event[field] = d[field].clone(); }
        }
        e.kind = "usage_event".into();
        e.data = event;
        doc.dirty.insert((e.kind.clone(), e.id.clone()));
        mapped += 1;
    }
    if mapped > 0 {
        doc.scope.extend(["chats".into(), "usage".into()]);
        loss(doc, "usage", "Request counts and tokens were retained without all source request metadata or the original local calendar.", mapped);
    }
    if defaulted != 0 {
        doc.diagnostics.push(Diagnostic::info("value_defaulted", "usage", "Requests with no timestamp were assigned epoch zero.").counted(defaulted));
    }
    Ok(())
}

fn increment(day: &mut Value, name: &str, amount: i64) -> Result<(), Error> {
    day[name] = day[name].as_i64().unwrap_or_default().checked_add(amount).ok_or_else(invalid)?.into();
    Ok(())
}

// Recalculate the derived summary only for edited/imported ledgers. An
// untouched native one (including an empty ledger) is already authoritative.
fn refresh_days(doc: &mut Document) -> Result<(), Error> {
    if !doc.dirty.iter().any(|(kind, _)| kind == "usage_event") { return Ok(()); }
    let mut days = BTreeMap::<String, Value>::new();
    for e in doc.of("usage_event") {
        let d = &e.data;
        let key = json!({"local_day":d["local_day"], "provider_id":d["provider_id"],
            "model_id":d["model_id"], "purpose":d["purpose"],
            "assistant_id":d["assistant_id"].as_str().unwrap_or_default(),
            "currency":d["currency"].as_str().unwrap_or_default()});
        let day = days.entry(day_id(&key)?).or_insert(key);
        increment(day, "requests", 1)?;
        if d["estimated"] == true || d["estimated"] == 1 { increment(day, "estimated_requests", 1)?; }
        for field in ["input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "reasoning_tokens", "cost_micros"] {
            increment(day, field, d[field].as_i64().unwrap_or_default())?;
        }
        if let Some(ms) = d["duration_ms"].as_i64().and_then(|ms| ms.checked_sub(d["ttft_ms"].as_i64().unwrap_or(0))) {
            let output = d["output_tokens"].as_i64().unwrap_or_default();
            if ms > 0 && output > 0 {
                increment(day, "speed_tokens", output)?;
                increment(day, "speed_ms", ms)?;
            }
        }
        if !d["media_usage_json"].is_null() {
            let media = decode(&d["media_usage_json"])?;
            for (field, attr) in [("image_count", "imageCount"), ("video_count", "videoCount")] {
                increment(day, field, media[attr].as_i64().unwrap_or_default())?;
            }
            let seconds = day["video_seconds"].as_f64().unwrap_or_default() + media["videoSeconds"].as_f64().unwrap_or_default();
            if !seconds.is_finite() { return Err(invalid()); }
            day["video_seconds"] = seconds.into();
        }
    }
    doc.entities.retain(|e| e.kind != "usage_day");
    doc.entities.extend(days.into_iter().map(|(id, data)| Entity::new("usage_day", id, data)));
    Ok(())
}

fn project_favorites(doc: &mut Document) {
    let groups: HashMap<_, _> = doc.of("revision_group").filter_map(|e| {
        Some((e.id.clone(), e.data["selected_message_id"].as_str()?.to_owned()))
    }).collect();
    let mut converted = 0;
    for e in doc.entities.iter_mut().filter(|e| e.kind == "favorite") {
        let d = &e.data;
        let message = d["message_id"].as_str().or_else(|| groups.get(d["revision_group_id"].as_str()?).map(String::as_str));
        let Some(mid) = message else { continue };
        e.data = json!({"type":"message", "message_id":mid, "conversation_id":d["conversation_id"],
            "created_ms":d["created_ms"], "updated_ms":d["updated_ms"]});
        converted += 1;
    }
    loss(doc, "favorite", "The bookmark targets one revision; source snapshots and annotations are not stored.", converted);
}

/// Map equivalent domains before the registry removes unsupported kinds.
/// MemoryLayout::Typed has already been applied in the source's namespace.
pub(crate) fn project(doc: &mut Document, target: &str, legacy: bool) -> Result<(), Error> {
    let family = matches!(doc.format.as_str(), "kelivo" | "cuplivo");
    if !legacy && !family {
        if doc.format == "rikkahub" { project_creations(doc)?; }
        project_usage(doc)?;
        if target == "kelivo" { project_favorites(doc); }
    }
    // Do this before merge: a foreign opaque row must not become native by
    // acquiring the base document's format. Known extensions are typed above.
    let mut dropped = 0;
    doc.entities.retain(|e| {
        if e.kind == "extension" && (doc.format != target || e.data["source"] != target) {
            dropped += 1;
            return false;
        }
        true
    });
    loss(doc, "extension", "The target does not implement these source-specific extensions.", dropped);
    if !legacy && target == "cuplivo" {
        let mut missing = BTreeMap::<&str, usize>::new();
        for e in &mut doc.entities {
            let fields: &[&str] = match e.kind.as_str() {
                "usage_event" => &["media_request_id", "media_usage_json"],
                "usage_day" => &["image_count", "video_count", "video_seconds"],
                _ => continue,
            };
            let data = e.data.as_object_mut().ok_or_else(invalid)?;
            for &field in fields {
                if let Some(old) = data.remove(field) {
                    if !old.is_null() && old.as_f64() != Some(0.0) { *missing.entry(field).or_default() += 1; }
                }
            }
        }
        for (name, count) in missing {
            loss(doc, "media usage", &format!("Drift 8 cannot store the {name} field."), count);
        }
    }
    Ok(())
}

fn interrupt(e: &mut Entity, now: i64) -> Result<bool, Error> {
    let data = &mut e.data;
    let started = data["created_at"].as_i64().unwrap_or_default();
    match e.kind.as_str() {
        "generation_run" if matches!(data["state"].as_str(), Some("preparing" | "requesting" | "streaming" | "waiting_tool")) => {
            let stamp = now.max(started).max(data["updated_at"].as_i64().unwrap_or_default());
            data["state"] = "interrupted".into();
            increment(data, "state_revision", 1)?;
            data["updated_at"] = stamp.into();
            data["terminal_at"] = stamp.into();
            data["error_code"] = "app_restart".into();
        }
        "generation_batch" if matches!(data["status"].as_str(), Some("queued" | "running" | "downloading")) => {
            data["status"] = "interrupted".into();
            data["finished_at"] = now.max(started).max(data["started_at"].as_i64().unwrap_or_default()).into();
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Finalize restore semantics on the merged graph, before the plan is frozen.
pub(crate) fn prepare(doc: &mut Document, target: &str, legacy: bool) -> Result<(), Error> {
    let mut omitted = BTreeMap::<String, usize>::new();
    let mut bookmarks = HashSet::new();
    let mut removed = HashSet::new();
    for e in doc.entities.iter().filter(|e| e.kind == "favorite") {
        let data = &e.data;
        let valid = data["message_id"].as_str().and_then(|id| doc.find("message", id)).is_some_and(|m| {
            m.data["role"] == "assistant" && m.data["conversation_id"] == data["conversation_id"]
                && bookmarks.insert(m.id.as_str())
        });
        if !valid { removed.insert(e.id.clone()); }
    }
    let mut device = 0;
    doc.entities.retain(|e| {
        if !KINDS.contains(&e.kind.as_str()) { return true; }
        if e.kind == "chat_storage_meta" {
            match e.id.as_str() {
                "pending_chat_image_removal_v1" | "pending_chat_image_copies_v1" => { device += 1; return false; }
                "active_streaming_ids" => return false,
                key if RECEIPTS.contains(&key) || device_local_meta(key) => return false,
                _ => {}
            }
        }
        if (legacy && !(e.kind == "tombstone" && target == "cuplivo"))
            || (e.kind == "favorite" && (target != "kelivo" || removed.contains(&e.id))) {
            *omitted.entry(e.kind.clone()).or_default() += 1;
            return false;
        }
        true
    });
    for (category, count) in omitted {
        loss(doc, &category, "This target cannot restore the source records or their associations.", count);
    }
    if device > 0 {
        doc.diagnostics.push(Diagnostic::loss("device_grants_removed", "permissions", "Pending device-local file operations were omitted.").counted(device));
    }
    if legacy { return Ok(()); }
    let mut interrupted = 0;
    let now = Utc::now().timestamp_micros();
    for e in &mut doc.entities {
        if interrupt(e, now)? { interrupted += 1; }
    }
    if interrupted != 0 {
        doc.diagnostics.push(Diagnostic::info("historical_type_normalized", "generation run",
            "Unfinished requests were marked interrupted for restore.").counted(interrupted));
    }
    refresh_days(doc)?;
    prepare_assets(doc)?;
    Ok(())
}

const FILE_URI: &str = "kelivo-file:///";

fn managed_entry(path: &str) -> Option<String> {
    let encoded = path.strip_prefix(FILE_URI).unwrap_or(path);
    let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8().ok()?;
    lcb_storage::canonical_member_name(&decoded).ok()
}

fn generation_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn media_id(identity: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("urn:libchatbackups:generation/{identity}").as_bytes()).to_string()
}

fn extension(path: &str, video: bool) -> &str {
    path.rsplit_once('.').map(|(_, ext)| ext)
        .filter(|ext| !ext.is_empty() && ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or(if video { "mp4" } else { "png" })
}

// The two applications place media files under different roots. Work only
// from already-staged members, even if a source record contains a file URI.
fn room_file(doc: &Document, path: &str) -> Option<String> {
    let path = path.split_once("/media_creation/").map_or(path, |(_, suffix)| suffix);
    let suffix = path.strip_prefix("media_creation/").unwrap_or(path);
    let name = managed_entry(&format!("media_creation/{suffix}"))?;
    doc.assets.contains_key(&name).then_some(name)
}

struct CreationFiles {
    // Multiple batches can use the same source file; every snapshot must
    // nevertheless be under its owning batch's directory.
    copies: BTreeMap<String, Vec<String>>,
    missing: usize,
}

impl CreationFiles {
    fn bind(&mut self, doc: &Document, path: &str, destination: &str) -> u64 {
        let Some(source) = room_file(doc, path) else {
            self.missing += 1;
            return 0;
        };
        let size = doc.assets[&source].len();
        self.copies.entry(source).or_default().push(destination.to_owned());
        size
    }

    fn publish(self, doc: &mut Document) -> Result<(), Error> {
        let moves = self.copies;
        for file in doc.entities.iter_mut().filter(|e| e.kind == "asset") {
            if let Some(names) = moves.get(&file.id) { file.data["entry"] = names[0].as_str().into(); }
        }
        for (id, names) in moves {
            for entry in names.into_iter().skip(1) {
                let blob = doc.assets.get(&id).ok_or_else(conflict)?.clone();
                doc.add_asset(&entry, &entry, blob)?;
            }
        }
        if self.missing != 0 {
            doc.diagnostics.push(Diagnostic::info("source_file_missing", "media creation",
                "The source did not include some referenced media files.").counted(self.missing));
        }
        Ok(())
    }
}

fn project_creations(doc: &mut Document) -> Result<(), Error> {
    let mut mapped = Vec::new();
    let mut files = CreationFiles { copies: BTreeMap::new(), missing: 0 };
    let mut lost = 0;
    let mut unsupported = 0;
    for e in doc.of("media_creation_session") {
        let d = &e.data;
        let created = clock(d, "created_ms", "created_us")?;
        mapped.push(Entity::new("generation_topic", &e.id, json!({
            "title":d["title"].as_str().unwrap_or_default(), "title_source":"manual",
            "created_at":created, "updated_at":clock(d, "updated_ms", "updated_us")?.max(created),
        })));
        if !d["draft"].is_null() && d["draft"] != "{}" { lost += 1; }
    }
    for record in doc.of("media_creation_record") {
        let d = &record.data;
        let batch = if generation_id(&record.id) { record.id.clone() } else { media_id(&record.id) };
        let video = d["kind"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("video"));
        let mode = if video { "video" } else { "image" };
        let created = clock(d, "created_ms", "created_us")?;
        let updated = clock(d, "updated_ms", "updated_us")?.max(created);
        let status = match d["status"].as_str().unwrap_or_default().to_ascii_lowercase().as_str() {
            "completed" | "succeeded" | "success" => "succeeded",
            "failed" | "error" => "failed",
            "cancelled" | "canceled" => "cancelled",
            _ => "interrupted",
        };
        let mut refs = Vec::new();
        let inputs = decode(&d["inputs"])?;
        for (i, item) in inputs.as_array().into_iter().flatten().enumerate() {
            let Some(path) = item["path"].as_str().or_else(|| item.as_str()) else { unsupported += 1; continue };
            let video = item["type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("video"));
            let entry = format!("generations/{batch}/refs/{i}.{}", extension(path, video));
            let size = files.bind(doc, path, &entry);
            refs.push(json!({"path":format!("{FILE_URI}{entry}"), "unavailable":size == 0}));
        }
        let params = decode(&d["params"])?;
        let error = d["error"].as_str().map(|s| json!({"message":s}).to_string());
        mapped.push(Entity::new("generation_batch", &batch, json!({
            "generation_topic_id":d["session_id"], "provider_id":d["provider_id"], "model_id":d["model_id"],
            "mode":mode, "prompt":d["prompt"], "negative_prompt":params["negativePrompt"],
            "params_json":params.to_string(), "references_json":serde_json::to_string(&refs)?,
            "status":status, "error_json":error, "source":"workbench", "created_at":created, "finished_at":updated,
        })));
        let outputs = decode(&d["outputs"])?;
        for (index, output) in outputs.as_array().into_iter().flatten().enumerate() {
            let Some(path) = output["path"].as_str().or_else(|| output.as_str()) else { unsupported += 1; continue };
            let id = media_id(&format!("{batch}/{index}"));
            let ext = extension(path, video);
            let entry = format!("generations/{batch}/{id}.{ext}");
            let size = files.bind(doc, path, &entry);
            let thumbnail = output["posterPath"].as_str().map(|poster| {
                let entry = format!("generations/{batch}/{id}-thumbnail.{}", extension(poster, false));
                files.bind(doc, poster, &entry);
                format!("{FILE_URI}{entry}")
            });
            let mime = output["mimeType"].as_str().map(str::to_owned).unwrap_or_else(|| {
                format!("{mode}/{}", if ext.eq_ignore_ascii_case("jpg") { "jpeg" } else { ext })
            });
            let duration = output["durationSeconds"].as_f64().map(|s| (s * 1000.0).round() as i64);
            mapped.push(Entity::new("generation_item", id, json!({
                "generation_batch_id":batch, "ordinal":index, "mode":mode, "path":format!("{FILE_URI}{entry}"),
                "thumbnail_path":thumbnail, "width":output["width"], "height":output["height"],
                "duration_ms":duration, "mime":mime, "byte_size":size, "status":"ready", "created_at":updated,
            })));
        }
        lost += 1;
    }
    if !mapped.is_empty() { doc.scope.insert("creations".into()); }
    doc.entities.retain(|e| !matches!(e.kind.as_str(), "media_creation_session" | "media_creation_node" | "media_creation_record"));
    doc.entities.extend(mapped);
    files.publish(doc)?;
    loss(doc, "media creation", "Creation history was retained without Room's selected record, drafts or runnable task state.", lost);
    loss(doc, "media creation", "A media reference without a portable path was omitted.", unsupported);
    Ok(())
}

fn creation_entry(path: &str, batch: &str, shared: bool) -> Result<String, Error> {
    let name = managed_entry(path).ok_or_else(invalid)?;
    let mut parts = name.split('/');
    if parts.next() != Some("generations") || !generation_id(batch) { return Err(invalid()); }
    let owner = parts.next().filter(|s| generation_id(s)).ok_or_else(invalid)?;
    let file = parts.next().ok_or_else(invalid)?;
    if owner != batch && (!shared || parts.clone().next().is_some() || !file.rsplit_once('.').is_some_and(|(_, suffix)|
        matches!(suffix.to_ascii_lowercase().as_str(), "jpeg" | "jpg" | "png" | "webp" | "gif" | "svg"))) {
        return Err(invalid());
    }
    if !std::iter::once(file).chain(parts).all(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))) {
        return Err(invalid());
    }
    Ok(name)
}

fn prepare_assets(doc: &mut Document) -> Result<(), Error> {
    let files: HashMap<_, _> = doc.of("asset").filter_map(|e| Some((e.id.clone(), e.data["entry"].as_str()?.to_owned()))).collect();
    let entries: HashSet<_> = files.values().map(String::as_str).collect();
    let mut absent = 0;
    let mut hashes = HashMap::<String, String>::new();
    let mut replacements = HashMap::<String, String>::new();
    for e in &mut doc.entities {
        let d = &mut e.data;
        if e.kind == "generation_batch" {
            let mut refs = decode(&d["references_json"])?;
            let mut changed = false;
            for (i, item) in refs.as_array_mut().ok_or_else(invalid)?.iter_mut().enumerate() {
                let path = text(item, "path")?;
                let mut entry = creation_entry(path, &e.id, true)?;
                if let Some(new) = d["asset_ids"][i].as_str().and_then(|id| files.get(id)) {
                    if *new != entry {
                        entry = creation_entry(new, &e.id, true)?;
                        item["path"] = format!("{FILE_URI}{entry}").into();
                        changed = true;
                    }
                }
                if !entries.contains(entry.as_str()) && item["unavailable"] != true { absent += 1; }
            }
            if changed { d["references_json"] = serde_json::to_string(&refs)?.into(); }
        } else if matches!(e.kind.as_str(), "generation_item" | "drift_asset") {
            let creation = e.kind == "generation_item";
            if creation && !generation_id(&e.id) { return Err(invalid()); }
            for field in ["path", "thumbnail_path"] {
                let Some(path) = d[field].as_str() else { continue };
                let mut entry = managed_entry(path);
                let binding = if field == "path" { &d["asset_id"] } else { &d["related_asset_ids"][0] };
                let bound = binding.as_str().and_then(|id| files.get_key_value(id));
                if let Some((id, new)) = bound {
                    if entry.as_ref() != Some(new) && !doc.dirty.contains(&(e.kind.clone(), e.id.clone())) {
                        entry = Some(new.clone());
                        d[field] = format!("{FILE_URI}{new}").into();
                    }
                    if field == "path" && doc.dirty.contains(&("asset".into(), id.clone())) {
                        let blob = doc.assets.get(id).ok_or_else(conflict)?;
                        d["byte_size"] = blob.len().into();
                        if !creation { d["content_hash"] = blob.sha256()?.into(); }
                    }
                }
                if creation {
                    let name = creation_entry(text(d, field)?, text(d, "generation_batch_id")?, false)?;
                    if !entries.contains(name.as_str()) { absent += 1; }
                } else if entry.is_some_and(|p| !entries.contains(p.as_str())) { absent += 1; }
            }
            if !creation {
                let hash = text(d, "content_hash")?;
                if let Some(known) = hashes.get(hash) {
                    replacements.insert(e.id.clone(), known.clone());
                } else { hashes.insert(hash.to_owned(), e.id.clone()); }
            }
        }
    }
    if !replacements.is_empty() {
        let mut seen = HashSet::new();
        doc.entities.retain_mut(|e| match e.kind.as_str() {
            "drift_asset" => !replacements.contains_key(&e.id),
            "message_asset" | "asset_gc" => {
                if let Some(id) = e.data["drift_asset_id"].as_str().and_then(|id| replacements.get(id)) {
                    e.data["drift_asset_id"] = id.as_str().into();
                }
                seen.insert((e.kind.clone(), e.data["message_id"].clone(), e.data["drift_asset_id"].clone(), e.data["kind"].clone()))
            }
            _ => true,
        });
        loss(doc, "asset", "Identical files share a single Drift asset record; duplicate metadata was omitted.", replacements.len());
    }
    if absent > 0 {
        doc.diagnostics.push(Diagnostic::info("source_file_missing", "asset", "A managed file was missing; the database reference was retained.").counted(absent));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcb_core::{Blob, Edit};

    fn database() -> Database { schema::create("kelivo", 9).unwrap() }

    fn only(db: &Database, table: &str) -> Value {
        let mut rows = db.query(&format!("SELECT * FROM {}", quote_ident(table)), &[]).unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    }

    #[test]
    fn authoritative_memory_columns_and_edited_settings_agree() {
        let input = database();
        input.insert("memory_entry_rows", &json!({
            "id":"memo", "sort_order":0, "assistant_id":"owner", "scope":"assistant", "status":"archived",
            "type":"voice", "content":"SQL content", "content_normalized":"sql content",
            "entry_created_at":12, "entry_updated_at":18, "updated_at":44,
            "payload":json!({"id":"memo", "content":"stale", "status":"active", "scope":"global",
                            "source":"extracted", "migrationIds":["old"]}).to_string(),
        })).unwrap();
        input.insert("preference_rows", &json!({"key":"theme_v1", "value":"\"dark\"", "updated_at":33})).unwrap();
        let mut doc = Document::new("kelivo");
        doc.scope.insert("chats".into());
        settings::decode(&mut doc, &json!({"theme_v1":"light", "memory_entries_v1":[
            {"id":"memo", "scope":"global", "content":"not authoritative"}
        ]})).unwrap();
        read(&mut doc, &input).unwrap();
        assert_eq!(doc.of("memory_entry").count(), 1);
        let mut memo = doc.find("memory_entry", "memo").unwrap().clone();
        assert_eq!(memo.data["assistant_id"], "owner");
        assert_eq!(memo.data["content"], "SQL content");
        assert_eq!(memo.data["status"], "archived");
        assert_eq!(doc.find("preference", "theme_v1").unwrap().data["value"], "dark");
        memo.data["content"] = "  Mixed\n  CASE ".into();
        doc.apply(vec![Edit::Put(memo), Edit::Remove { kind:"preference".into(), id:"theme_v1".into() }]).unwrap();
        let settings = settings::encode(&doc, "kelivo", false).unwrap();
        let db = database();
        let ids = write(&doc, &db, "kelivo", &settings).unwrap();
        assert_eq!(ids["memory_entries_v1"], json!(["memo"]));
        let row = only(&db, "memory_entry_rows");
        assert_eq!(row["content_normalized"], "mixed case");
        assert_eq!(row["entry_updated_at"], 18);
        assert_eq!(row["updated_at"], 44);
        let raw = decode(&row["payload"]).unwrap();
        assert_eq!(raw, decode(&settings["memory_entries_v1"]).unwrap()[0]);
        assert_eq!(raw["migrationIds"], json!(["old"]));
        assert_eq!(raw["status"], "archived");
        assert!(db.query("SELECT 1 FROM preference_rows WHERE key='theme_v1'", &[]).unwrap().is_empty());
    }

    #[test]
    fn list_ids_are_independent_of_payload_and_provider_order_only_rows() {
        let mut doc = Document::new("cuplivo");
        doc.scope.insert("chats".into());
        doc.native["manifest"] = json!({"businessEntityRowIds":{"search_services_v1":["s9","s2"]}});
        settings::decode(&mut doc, &json!({
            "provider_configs_v1":{"p":{"name":"P", "models":[]}}, "providers_order_v1":["builtin","p"],
            "search_services_v1":[{"name":"first"},{"name":"second"}],
            "group_chats_v1":[{"id":"group", "name":"Room", "memberIds":["one","two"]}],
            "compression_templates_v1":[{"id":"t","prompt":"Summarize"}],
        })).unwrap();
        let values = settings::encode(&doc, "cuplivo", false).unwrap();
        let ids = row_ids(&doc, "cuplivo", &values).unwrap();
        assert_eq!(ids["search_services_v1"], json!(["s9","s2"]));
        assert_eq!(ids["group_chats_v1"], json!(["group"]));
        assert_eq!(ids["compression_templates_v1"], json!(["t"]));
        assert!(ids.get(PROVIDERS).is_none());
        let db = schema::create("cuplivo", 8).unwrap();
        assert_eq!(ids, write(&doc, &db, "cuplivo", &values).unwrap());
        let group = only(&db, EXTENSIONS);
        assert_eq!(group["kind"], "groupChat");
        assert_eq!(decode(&group["payload"]).unwrap(), decode(&values["group_chats_v1"]).unwrap()[0]);
        let mut copy = Document::new("cuplivo");
        copy.scope.insert("chats".into());
        read(&mut copy, &db).unwrap();
        assert_eq!(copy.of("provider").count(), 1);
        assert_eq!(copy.find("preference", ORDER).unwrap().data["value"], json!(["builtin","p"]));
        assert_eq!(settings::row_ids(&copy, "search_services_v1"), ["s9", "s2"]);
        assert_eq!(copy.find("group_chat", "group").unwrap().data["member_ids"], json!(["one","two"]));
    }

    fn revision(db: &Database, id: &str) {
        db.insert("conversation_rows", &json!({"id":"c","title":"Library","created_at":0,"updated_at":0})).unwrap();
        db.insert("message_rows", &json!({"id":id,"conversation_id":"c","role":"assistant","timestamp":1,"message_order":0})).unwrap();
    }

    #[test]
    fn revision_bound_rows_follow_the_final_message_identity() {
        let input = database();
        revision(&input, "m");
        input.batch(r#"
            INSERT INTO extension_entity_rows VALUES ('messageFavorite','m',1234567,'c','{}',1234999);
            INSERT INTO extension_entity_rows VALUES ('opaque','m',7,'c','{"custom":true}',111);
            INSERT INTO message_prompt_rows VALUES ('m','c','prompt',1,3);
            INSERT INTO generation_run_rows(id,conversation_id,target_revision_id,state,created_at,updated_at)
                VALUES ('run','c','m','streaming',1,2);
            INSERT INTO gen_ui_surface_state_rows(revision_id,surface_key,source_hash,updated_at) VALUES ('m','x','sha',7);
            INSERT INTO asset_rows(id,content_hash,path,byte_size,created_at,last_referenced_at)
                VALUES ('row','hash','kelivo-file:///upload/a',3,1,2);
            INSERT INTO message_asset_rows VALUES ('c','m','row','image');
            INSERT INTO asset_reference_dirty_rows VALUES ('m');
            INSERT INTO chat_storage_meta_rows VALUES ('active_streaming_ids','["m"]');
            INSERT INTO tombstone_rows(scope,entity_id,deleted_at) VALUES ('conversation','gone',456);
        "#).unwrap();
        let mut doc = Document::new("kelivo");
        doc.scope.insert("chats".into());
        read(&mut doc, &input).unwrap();
        assert_eq!(doc.of("extension").count(), 1);
        assert_eq!(doc.of("favorite").next().unwrap().data["message_id"], scoped_id("c", "m"));
        doc.push(Entity::new("message", scoped_id("c", "m"), json!({
            "original_id":"new", "conversation_id":"c", "role":"assistant"
        }))).unwrap();
        prepare(&mut doc, "kelivo", false).unwrap();
        let output = database();
        revision(&output, "new");
        write(&doc, &output, "kelivo", &json!({})).unwrap();
        output.verify().unwrap();
        let run = only(&output, "generation_run_rows");
        assert_eq!(run["state"], "interrupted");
        assert_eq!(run["target_revision_id"], "new");
        assert_eq!(run["state_revision"], 1);
        let favorite = &output.query("SELECT * FROM extension_entity_rows WHERE kind='messageFavorite'", &[]).unwrap()[0];
        assert_eq!(favorite["id"], "new");
        assert_eq!(favorite["sort_order"], 1234567);
        assert_eq!(favorite["updated_at"], 1234999);
        for table in ["message_prompt_rows", "message_asset_rows", "asset_reference_dirty_rows", "gen_ui_surface_state_rows"] {
            assert_eq!(only(&output, table)["revision_id"], "new");
        }
        assert_eq!(only(&output, "tombstone_rows")["entity_id"], "gone");
        assert!(output.query("SELECT 1 FROM chat_storage_meta_rows WHERE key='active_streaming_ids'", &[]).unwrap().is_empty());
        project(&mut doc, "cuplivo", false).unwrap();
        assert_eq!(doc.of("extension").count(), 0);
        assert!(doc.diagnostics.iter().any(|d| d.category == "extension"));
    }

    #[test]
    fn creation_only_projection_rehomes_files_and_reference_snapshots() {
        let mut doc = Document::new("rikkahub");
        doc.push(Entity::new("media_creation_session", "session", json!({"title":"Title", "created_ms":12}))).unwrap();
        doc.push(Entity::new("media_creation_record", "batch", json!({
            "session_id":"session", "provider_id":"p", "model_id":"m", "kind":"IMAGE", "prompt":"poster",
            "params":"{}", "inputs":[{"path":"media_creation/source.png"}], "status":"SUCCEEDED",
            "outputs":[{"path":"result.png", "width":20, "height":30}], "created_ms":17, "updated_ms":31,
        }))).unwrap();
        for name in ["media_creation/source.png", "media_creation/result.png"] {
            doc.add_asset(name, name, Blob::from(vec![1,2,3])).unwrap();
        }
        project(&mut doc, "kelivo", false).unwrap();
        prepare(&mut doc, "kelivo", false).unwrap();
        assert!(doc.scope.contains("creations"));
        assert!(!doc.scope.contains("chats"));
        let db = database();
        write(&doc, &db, "kelivo", &json!({})).unwrap();
        db.verify().unwrap();
        let batch = only(&db, "generation_batch_rows");
        assert_eq!(batch["topic_id"], "session");
        assert_eq!(batch["created_at"], 17000);
        assert_eq!(decode(&batch["references_json"]).unwrap()[0]["path"], "kelivo-file:///generations/batch/refs/0.png");
        let item = only(&db, "generation_item_rows");
        assert_eq!(item["batch_id"], "batch");
        assert_eq!(item["byte_size"], 3);
        assert_eq!(doc.of("asset").filter(|e| e.data["entry"].as_str().unwrap().starts_with("generations/batch/")).count(), 2);
        let mut copy = Document::new("kelivo");
        copy.scope.insert("creations".into());
        read(&mut copy, &db).unwrap();
        assert_eq!(copy.of("generation_item").count(), 1);
        assert_eq!(copy.of("generation_batch").count(), 1);
        assert!(!copy.scope.contains("usage"));
        let mut disabled = Document::new("kelivo");
        disabled.scope.insert("chats".into());
        read(&mut disabled, &db).unwrap();
        assert_eq!(disabled.of("generation_item").count(), 0);
        assert!(disabled.scope.contains("usage"));
    }

    #[test]
    fn ledger_is_authoritative_and_drift_eight_reports_media_losses() {
        let db = database();
        db.batch(r#"
            INSERT INTO usage_event_rows(id,timestamp,local_day,purpose,provider_id,model_id,message_id,conversation_id,media_request_id,media_usage_json)
                VALUES (12,9876543,20260102,'image','p','model','deleted','old','request','{"imageCount":3}');
            INSERT INTO usage_day_rows(local_day,provider_id,model_id,purpose,assistant_id,currency,requests,image_count)
                VALUES (20260102,'p','model','image','','',7,3);
        "#).unwrap();
        let mut doc = Document::new("kelivo");
        doc.scope.insert("chats".into());
        read(&mut doc, &db).unwrap();
        prepare(&mut doc, "kelivo", false).unwrap();
        assert_eq!(doc.of("usage_day").next().unwrap().data["requests"], 7);
        project(&mut doc, "cuplivo", false).unwrap();
        assert_eq!(doc.diagnostics.iter().filter(|d| d.category == "media usage").count(), 3);
        let output = schema::create("cuplivo", 8).unwrap();
        write(&doc, &output, "cuplivo", &json!({})).unwrap();
        let event = only(&output, "usage_event_rows");
        assert_eq!(event["id"], 12);
        assert_eq!(event["message_id"], "deleted");
        assert_eq!(event["timestamp"], 9876543);
        assert!(event.get("media_request_id").is_none());
        assert_eq!(only(&output, "usage_day_rows")["requests"], 7);
    }
}
