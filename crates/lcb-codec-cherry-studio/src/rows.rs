//! Business rows are independently editable. Column names come from the
//! trusted target schema, never from a user-supplied table or SQL fragment.
use crate::{cache_preference, invalid, invalid_reference, links, settings, text, ID};
use lcb_core::{scoped_id, Database, Document, Entity, Error};
use lcb_storage::quote_ident;
use serde_json::{json, Value};
use std::collections::HashMap;

// Tables with relationships represented on the owner are handled in links;
// tables with an independent identity or lifecycle have their own records.
const TABLES: &[(&str, &str)] = &[
    ("user_provider", "provider"), ("user_model", "model"), ("assistant", "assistant"),
    ("preference", "preference"), ("app_state", "app_state"), ("mcp_server", "mcp_server"),
    ("agent", "agent"), ("agent_channel", "agent_channel"),
    ("agent_channel_session", "agent_channel_session"), ("agent_channel_task", "agent_channel_task"),
    ("agent_durable_store", "agent_durable_store"), ("agent_global_skill", "skill"),
    ("agent_provider", "agent_provider"), ("agent_provider_binding", "agent_provider_binding"),
    ("agent_workspace", "workspace"), ("ai_usage_record", "usage_event"),
    ("api_gateway_paired_device", "api_gateway_paired_device"), ("artifact", "artifact"),
    ("browser_visit", "browser_visit"), ("diagnostic_report", "diagnostic_report"),
    ("entity_tag", "entity_tag"), ("group", "group"), ("job", "job"),
    ("job_file_ref", "job_file_ref"), ("job_schedule", "task"),
    ("knowledge_base", "knowledge_base"), ("knowledge_item", "document"),
    ("mini_app", "mini_app"), ("mini_app_file_ref", "mini_app_file_ref"),
    ("mini_app_grant", "mini_app_grant"), ("mini_app_installation", "mini_app_installation"),
    ("mini_app_logo_file_ref", "mini_app_logo_file_ref"), ("note", "note"),
    ("notification_record", "notification_record"), ("painting", "painting"),
    ("painting_file_ref", "painting_file_ref"), ("prompt", "prompt"),
    ("prompt_binding", "prompt_binding"), ("remote_command", "remote_command"),
    ("tag", "tag"), ("translate_history", "translation_history"),
    ("translate_history_file_ref", "translate_history_file_ref"), ("translate_language", "translate_language"),
];

pub(super) fn kinds() -> Vec<&'static str> {
    let mut kinds = vec!["asset", "conversation", "message", "revision_group", "pin"];
    kinds.extend(TABLES.iter().map(|&(_, kind)| kind));
    kinds
}

fn pk(table: &str) -> &'static [&'static str] {
    match table {
        "agent_channel_session" => &["session_id"],
        "agent_channel_task" => &["channel_id", "task_id"],
        "agent_provider_binding" => &["agent_id"],
        "app_state" => &["key"],
        "diagnostic_report" => &["report_id"],
        "entity_tag" => &["entity_type", "entity_id", "tag_id"],
        "mini_app" | "mini_app_installation" => &["app_id"],
        "preference" => &["scope", "key"],
        "prompt_binding" => &["prompt_id", "target_type", "target_id"],
        "remote_command" => &["device_id", "grant_id", "command_id"],
        "translate_language" => &["lang_code"],
        "user_provider" => &["provider_id"],
        _ => &["id"],
    }
}

fn identity(table: &str, row: &Value) -> Result<String, Error> {
    let keys = pk(table);
    if table == "preference" {
        let key = text(row, "key").ok_or_else(invalid)?;
        let scope = text(row, "scope").ok_or_else(invalid)?;
        return Ok(if scope == "default" && !key.starts_with("cache:") && !key.starts_with("scope:") {
            key.to_owned()
        } else { format!("scope:{}", scoped_id(scope, key)) });
    }
    let mut id = text(row, keys[0]).ok_or_else(invalid)?.to_owned();
    for key in &keys[1..] { id = scoped_id(&id, text(row, key).ok_or_else(invalid)?); }
    Ok(id)
}

// Every exposed scalar has one authoritative slot. Even a removed field must
// not fall back to a stale copy of a credential, model, or association.
fn field<'a>(table: &str, column: &'a str) -> &'a str {
    match (table, column) {
        ("ai_usage_record", "created_at") => "timestamp",
        (_, "created_at") => "created_ms", (_, "updated_at") => "updated_ms", (_, "deleted_at") => "deleted_ms",
        ("assistant", "prompt") => "system_prompt",
        ("user_model" | "user_provider" | "agent_global_skill", "is_enabled") | ("mcp_server", "is_active") => "enable",
        ("user_model", "capabilities") => "abilities", ("user_model", "input_modalities") => "input",
        ("user_model", "output_modalities") => "output", ("user_model", "context_window") => "context_length",
        ("agent_workspace", "path") => "host_path", ("agent_workspace", "type") => "kind",
        ("knowledge_item", "base_id") => "knowledge_base_id", ("knowledge_item", "data") => "payload",
        ("translate_history", "target_text") => "translated_text",
        ("artifact", "file_entry_id") => "asset_id", ("artifact", "reported_at") => "created_ms",
        ("ai_usage_record", "time_first_token_ms") => "ttft_ms", ("ai_usage_record", "time_completion_ms") => "duration_ms",
        ("mcp_server", "base_url") => "url", ("mcp_server", "type") => "transport",
        _ => column,
    }
}

fn json_column(table: &str, key: &str) -> bool {
    match table {
        "preference" | "app_state" => key == "value",
        "user_provider" => matches!(key, "endpoint_configs" | "api_keys" | "auth_config" | "provider_settings"),
        "user_model" => matches!(key, "capabilities" | "input_modalities" | "output_modalities" | "endpoint_types" | "reasoning" | "parameters" | "pricing" | "custom_parameters"),
        "assistant" => key == "settings",
        "agent" => matches!(key, "configuration" | "disabled_tools"),
        "agent_channel" => matches!(key, "config" | "active_chat_ids"),
        "agent_provider" => matches!(key, "args" | "env" | "account"),
        "mcp_server" => matches!(key, "args" | "env" | "headers" | "tags" | "disabled_tools" | "disabled_auto_approve_tools" | "skill_permissions"),
        "knowledge_item" => key == "data",
        "job" => matches!(key, "input" | "output" | "metadata" | "recovery"),
        "job_schedule" => matches!(key, "trigger" | "job_input_template" | "metadata"),
        "ai_usage_record" => matches!(key, "cost_breakdown" | "pricing_snapshot"),
        "mini_app" => matches!(key, "configuration" | "supported_regions"),
        "remote_command" => matches!(key, "result" | "error"),
        "notification_record" => key == "target",
        _ => false,
    }
}

fn decode(table: &str, column: &str, raw: &Value) -> Result<Value, Error> {
    if json_column(table, column) {
        if let Some(s) = raw.as_str() {
            return match serde_json::from_str(s) {
                Ok(value) => Ok(value),
                Err(_) if matches!(table, "preference" | "user_provider" | "assistant" | "knowledge_item") => Err(invalid()),
                Err(_) => Ok(raw.clone()), // Some legacy fields contain plain text.
            };
        }
    }
    if field(table, column) == "enable" && raw.is_i64() { return Ok((raw == 1).into()); }
    Ok(raw.clone())
}

fn unpack(table: &str, kind: &str, row: Value) -> Result<Entity, Error> {
    let id = identity(table, &row)?;
    let mut data = json!({});
    for (column, value) in row.as_object().ok_or_else(invalid)? {
        if pk(table) == [column.as_str()] { continue; }
        data[field(table, column)] = decode(table, column, value)?;
    }
    settings::unpack(kind, &mut data)?;
    data["native"]["table"] = table.into();
    data["native"]["row"] = row;
    Ok(Entity::new(kind, id, data))
}

pub(super) fn read(doc: &mut Document, db: &Database) -> Result<(), Error> {
    debug_assert!(!TABLES.iter().any(|(table, _)| crate::chat::TABLES.contains(table) || links::TABLES.contains(table)));
    for &(table, kind) in TABLES {
        let sql = format!("SELECT * FROM {} ORDER BY rowid", quote_ident(table));
        for row in db.query(&sql, &[])? {
            let entity = unpack(table, kind, row)?;
            if kind == "preference" { doc.native["settings"][&entity.id] = entity.data["value"].clone(); }
            doc.push(entity)?;
        }
    }
    settings::resolve(doc)?;
    Ok(())
}

// Drizzle's fractional-indexing keys consist of a length prefix and base-62
// digits; using a fixed-width integer keeps imported rows in their source order.
pub(super) fn order(index: usize) -> String {
    let mut n = index;
    let mut digits = [b'0'; 11];
    for digit in digits.iter_mut().rev() {
        *digit = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"[n % 62];
        n /= 62;
    }
    let mut key = String::from("k");
    key.extend(digits.map(char::from));
    key
}

fn encoded(table: &str, column: &str, value: &Value, old: &Value) -> Result<Value, Error> {
    if json_column(table, column) {
        if !old.is_null() && decode(table, column, old)? == *value { return Ok(old.clone()); }
        if !value.is_null() { return Ok(serde_json::to_string(value)?.into()); }
    }
    Ok(value.clone())
}

fn pack(table: &str, columns: &[String], e: &Entity, index: usize, links: &links::Index<'_>) -> Result<Value, Error> {
    let d = &e.data;
    let native = d["native"]["table"] == table;
    let old = &d["native"]["row"];
    let mut row = json!({});
    for column in columns {
        let key = column.as_str();
        if pk(table) == [key] {
            row[key] = e.id.clone().into();
            continue;
        }
        let field = field(table, key);
        if let Some(value) = d.get(field) {
            row[key] = encoded(table, key, value, if native { &old[key] } else { &Value::Null })?;
        } else if matches!(key, "created_at" | "updated_at") {
            row[key] = d["created_ms"].as_i64().unwrap_or(0).into();
        } else if key == "order_key" {
            row[key] = order(index).into();
        }
    }
    settings::pack(e, &mut row, links)?;
    links.rewrite(e, &mut row)?;
    Ok(row)
}

fn insert(db: &Database, table: &str, row: &Value, overlay: bool) -> Result<(), Error> {
    if !overlay { return Ok(db.insert(table, row)?); }
    // Cross-client conversion augments the initialized database. Do not use
    // INSERT OR REPLACE: on conflict it cascades into the template's children.
    let fields = row.as_object().ok_or_else(invalid_reference)?;
    let columns: Vec<_> = fields.keys().map(|key| quote_ident(key)).collect();
    let update: Vec<_> = columns.iter().map(|key| format!("{key}=excluded.{key}")).collect();
    let sql = format!("INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ({}) DO UPDATE SET {}",
        quote_ident(table), columns.join(","), vec!["?"; columns.len()].join(","),
        pk(table).iter().map(|key| quote_ident(key)).collect::<Vec<_>>().join(","), update.join(","));
    db.execute(&sql, &fields.values().cloned().collect::<Vec<_>>())?;
    Ok(())
}

pub(super) fn write(doc: &Document, db: &Database) -> Result<(), Error> {
    // When exporting a native snapshot its rows (including absences) own the
    // seeded domains. A fresh foreign import instead inherits app defaults.
    let native = doc.format == ID && doc.native["format_version"] == 7;
    if native {
        db.batch("DELETE FROM agent; DELETE FROM assistant; DELETE FROM user_model; DELETE FROM user_provider;
            DELETE FROM preference; DELETE FROM app_state; DELETE FROM mini_app; DELETE FROM translate_language;")?;
    }
    let links = links::Index::new(doc);
    let mut grouped: HashMap<&str, Vec<&Entity>> = HashMap::new();
    for entity in &doc.entities {
        if cache_preference(entity) { continue; }
        grouped.entry(&entity.kind).or_default().push(entity);
    }
    for &(table, kind) in TABLES {
        let Some(entities) = grouped.get(kind) else { continue };
        let columns = db.query(&format!("PRAGMA table_info({})", quote_ident(table)), &[])?
            .into_iter().map(|c| text(&c, "name").map(str::to_owned).ok_or_else(invalid))
            .collect::<Result<Vec<_>, _>>()?;
        for (index, entity) in entities.iter().enumerate() {
            let row = pack(table, &columns, entity, index, &links)?;
            insert(db, table, &row, !native && matches!(table, "user_provider" | "user_model" | "assistant" | "preference" | "translate_language"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn every_business_table_has_one_owner() -> Result<(), Error> {
    let db = crate::schema::create()?;
    for row in db.query("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE '%_fts%' AND name NOT LIKE 'sqlite_%' AND name!='__drizzle_migrations'", &[])? {
        let name = row["name"].as_str().unwrap();
        let owners = [crate::chat::TABLES.contains(&name), name == "file_entry", links::TABLES.contains(&name), TABLES.iter().any(|&(t, _)| t == name)];
        assert_eq!(owners.into_iter().filter(|&owns| owns).count(), 1, "{name}");
    }
    Ok(())
}
