//! The manifest is the authority for the inventory, not a hint for locating
//! files. In particular, an empty chat database is not a settings-only export.
use super::{ambiguous, asset_category, chats, domains, invalid, read_settings, schema, unsupported, Client, APP_VERSION, DATABASE, FORMAT, MANIFEST, SETTINGS};
use lcb_core::{Blob, Codec, Database, Detection, Diagnostic, Document, Error, Members};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};

const CATEGORIES: &[&str] = &[
    "chats", "files", "creations", "assistants", "providers", "mcp", "environmentVariables",
    "skills", "worldBooks", "memories", "quickPhrases", "instructions", "workspaces",
    "searchServices", "speechServices", "settings",
];

fn version(value: &Value) -> Result<u32, Error> {
    value.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(invalid)
}

fn minimum(block: &Value, key: &str, current: u32) -> Result<u32, Error> {
    let Some(value) = block.get(key) else { return Ok(0) };
    let minimum = version(value)?;
    if !(1..=current).contains(&minimum) { return Err(invalid()); }
    Ok(minimum)
}

// Both apps exported exactly the same schema in multiple releases. Never
// ascribe a producer to a file solely because of its SQLite user_version.
fn producer(m: &Value, archive: u32) -> Result<Option<&'static str>, Error> {
    let app = m["appVersion"].as_str().ok_or_else(invalid)?;
    let product = app.split_once('+').map_or(app, |s| s.0);
    let vendor = match product {
        "1.3.1" | "1.3.9" | "1.3.10" => Some("kelivo"),
        "4.3.0" | "5.1.0" | "6.0.0" | "6.1.0" => Some("cuplivo"),
        APP_VERSION if archive == 3 => Some("kelivo"),
        _ => None,
    };
    let cuplivo = archive == 4 || (archive > 4 && m["minimumReadableFormatVersion"] == 4)
        || ["group_chats_v1", "compression_templates_v1", "compression_recipes_v1"]
        .iter().any(|key| m["businessEntityRowIds"].get(*key).is_some());
    if cuplivo && vendor == Some("kelivo") { return Err(ambiguous()); }
    Ok(if cuplivo { Some("cuplivo") } else { vendor })
}

pub(super) fn detect(client: Client, m: &Value) -> Result<Detection, Error> {
    let archive = version(&m["formatVersion"])?;
    let minimum = minimum(m, "minimumReadableFormatVersion", archive)?;
    let source = producer(m, archive)?;
    if archive < 2 || (archive > 4 && (minimum == 0 || minimum > 4)) {
        return Err(unsupported());
    }
    if archive > 3 && source == Some("kelivo") && (minimum == 0 || minimum > 3) {
        return Err(unsupported());
    }
    let mut hit = client.hit(source, "zip", "kelivo-backup manifest");
    if hit.matched {
        hit.format_version = Some(archive);
        if let Some(value) = m["database"].get("schemaVersion") {
            let schema = version(value)?;
            let minimum = minimum_schema(&m["database"], schema)?;
            if matches!(schema, 0 | 4) || (schema > client.schema() && !(1..=client.schema()).contains(&minimum)) {
                // A shared archive may still be readable under the other profile.
                if source.is_none() && client == Client::Cuplivo &&
                    (schema == Client::Kelivo.schema() || minimum == Client::Kelivo.schema()) {
                    return Ok(Detection::miss(client.id()));
                }
                return Err(unsupported());
            }
            hit.schema_version = Some(schema);
        }
        if source.is_some() { hit.evidence.push("Client-specific archive dialect".into()); }
    }
    Ok(hit)
}

fn minimum_schema(metadata: &Value, schema: u32) -> Result<u32, Error> {
    minimum(metadata, "minimumReadableSchemaVersion", schema)
}

fn scope(m: &Value, archive: u32) -> Result<BTreeSet<String>, Error> {
    let mut enabled = BTreeSet::new();
    if archive == 2 && m.get("scope").is_none() {
        for &key in CATEGORIES {
            if !matches!(key, "creations" | "environmentVariables") &&
                !(key == "chats" && m["includeChats"] == false) &&
                !(key == "files" && m["includeFiles"] == false) {
                enabled.insert(key.to_owned());
            }
        }
        return Ok(enabled);
    }
    let declared = m["scope"].as_object().ok_or_else(invalid)?;
    if declared.values().any(|v| !v.is_boolean()) { return Err(invalid()); }
    for &key in CATEGORIES {
        match declared.get(key) {
            Some(Value::Bool(true)) => { enabled.insert(key.to_owned()); }
            Some(Value::Bool(false)) => (),
            None if key == "creations" => (), // predates Drift 6
            _ => return Err(invalid()),
        }
    }
    Ok(enabled)
}

fn declared_scope(enabled: &BTreeSet<String>) -> Value {
    let mut scope = Map::with_capacity(CATEGORIES.len());
    for &key in CATEGORIES { scope.insert(key.to_owned(), enabled.contains(key).into()); }
    Value::Object(scope)
}

fn validate_business_ids(m: &Value) -> Result<(), Error> {
    if let Some(ids) = m.get("businessEntityRowIds") {
        for list in ids.as_object().ok_or_else(invalid)?.values() {
            let mut seen = HashSet::new();
            for item in list.as_array().ok_or_else(invalid)? {
                let id = item.as_str().filter(|id| !id.trim().is_empty()).ok_or_else(invalid)?;
                if !seen.insert(id) { return Err(invalid()); }
            }
        }
    }
    Ok(())
}

fn inventory(doc: &mut Document, files: &Members, m: &Value, forward: bool) -> Result<(), Error> {
    let entries = m["entries"].as_object().ok_or_else(invalid)?;
    if !entries.contains_key(SETTINGS) || entries.len() + 1 != files.len() || entries.contains_key(MANIFEST) {
        return Err(invalid());
    }
    for (name, meta) in entries {
        // Archive staging has already rejected non-canonical and duplicate paths.
        let blob = files.get(name).ok_or_else(invalid)?;
        if meta["bytes"].as_u64() != Some(blob.len()) || meta["sha256"] != blob.sha256()? {
            return Err(Error::new("input.invalid", "A backup entry differs from its declared size or SHA-256"));
        }
        if matches!(name.as_str(), DATABASE | SETTINGS) { continue; }
        if let Some(category) = asset_category(name) {
            if m["includeFiles"] != true { return Err(invalid()); }
            if doc.scope.contains(category) {
                doc.add_asset(name, name, blob.clone())?;
            } else {
                doc.diagnostics.push(Diagnostic::info("scope_excluded", "asset", "Files outside the declared export scope were not imported."));
            }
        } else if forward {
            doc.diagnostics.push(Diagnostic::loss("forward_extensions_dropped", "archive", "The newer archive contains an unsupported member.").at("archive", name, "entry"));
        } else {
            return Err(invalid());
        }
    }
    if let Some(value) = m.get("skippedEntries") {
        let skipped = value.as_array().ok_or_else(invalid)?;
        if skipped.iter().any(|v| !v.is_string()) { return Err(invalid()); }
        if !skipped.is_empty() {
            doc.diagnostics.push(Diagnostic::info("source_file_missing", "asset", "The exporting application skipped some files.").counted(skipped.len()));
        }
    }
    Ok(())
}

fn counts(db: &Database) -> Result<(u64, u64), Error> {
    let rows = db.query("SELECT (SELECT count(*) FROM conversation_rows) AS c, (SELECT count(*) FROM message_rows) AS m", &[])?;
    let row = rows.first().ok_or_else(invalid)?;
    Ok((row["c"].as_u64().ok_or_else(invalid)?, row["m"].as_u64().ok_or_else(invalid)?))
}

fn read_db(client: Client, doc: &mut Document, blob: &Blob) -> Result<(), Error> {
    let meta = &doc.native["manifest"]["database"];
    if meta["entry"] != DATABASE { return Err(invalid()); }
    let declared = version(&meta["schemaVersion"])?;
    let minimum = minimum_schema(meta, declared)?;
    let expected = (meta["conversationCount"].as_u64().ok_or_else(invalid)?, meta["messageCount"].as_u64().ok_or_else(invalid)?);
    if !doc.scope.contains("chats") && (!doc.scope.contains("creations") || declared < 6 || minimum < 6 || expected != (0,0)) {
        return Err(invalid());
    }
    let db = schema::open(blob, None)?;
    let actual = schema::validate(&db, client.id(), minimum, doc)?;
    if actual != declared { return Err(invalid()); }
    db.verify()?;
    if counts(&db)? != expected {
        return Err(Error::new("input.invalid", "The database row counts do not match the manifest"));
    }
    doc.native["schema_version"] = actual.into();
    domains::read(doc, &db)?;
    if doc.scope.contains("chats") { chats::read(doc, &db)?; }
    Ok(())
}

pub(super) fn read(client: Client, doc: &mut Document, files: &Members, m: Value) -> Result<(), Error> {
    let archive = version(&m["formatVersion"])?;
    let source = producer(&m, archive)?;
    if m["format"] != FORMAT || m["secretsIncluded"] != true || !m["includeFiles"].is_boolean() ||
        !m["createdAtUtc"].as_str().is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok()) {
        return Err(invalid());
    }
    doc.scope = scope(&m, archive)?;
    let database = files.get(DATABASE);
    match (m["payloadKind"].as_str(), database) {
        (Some("sqlite"), Some(_)) if m["includeChats"] == true && m["database"].is_object() => (),
        (Some("settings-only"), None) if m["includeChats"] == false && m["database"].is_null() && !doc.scope.contains("chats") => (),
        _ => return Err(invalid()),
    }
    validate_business_ids(&m)?;
    inventory(doc, files, &m, archive > client.version())?;
    doc.native["producer"] = source.map_or(Value::Null, Value::from);
    doc.native["format_version"] = archive.into();
    doc.native["manifest"] = m;
    // Archive 2 has no explicit scope, but its default does not grant access
    // to environment variables. Apply that policy equally to both mirrors.
    let implicit_scope = doc.native["manifest"].get("scope").is_none();
    if implicit_scope { doc.native["manifest"]["scope"] = declared_scope(&doc.scope); }
    read_settings(doc, files)?;
    if let Some(blob) = database { read_db(client, doc, blob)?; }
    if implicit_scope {
        doc.native["manifest"].as_object_mut().ok_or_else(invalid)?.remove("scope");
    }
    Ok(())
}

fn write_db(client: Client, doc: &Document, settings: &Value, files: &mut Members) -> Result<(Value, Value), Error> {
    let schema = client.schema();
    let db = schema::create(client.id(), schema)?;
    // The connection is private to this export. An error drops it together
    // with the staging file and rolls back the entire transaction.
    db.batch("BEGIN; PRAGMA defer_foreign_keys=ON;")?;
    if doc.scope.contains("chats") { chats::write(doc, &db, client.id())?; }
    let ids = domains::write(doc, &db, client.id(), settings)?;
    db.batch("COMMIT")?;
    db.verify()?;
    let (conversations, messages) = counts(&db)?;
    files.insert(DATABASE.into(), db.finish()?);
    Ok((ids, json!({
        "entry": DATABASE, "schemaVersion": schema,
        "minimumReadableSchemaVersion": if doc.scope.contains("chats") { 2 } else { 6 },
        "conversationCount": conversations, "messageCount": messages,
    })))
}

pub(super) fn write(client: Client, doc: &Document, settings: &Value, files: &mut Members, timestamp: &str) -> Result<(), Error> {
    let with_db = doc.scope.contains("chats") || (doc.scope.contains("creations") &&
        (doc.entities.iter().any(|e| super::project::is_creation(&e.kind)) ||
            doc.native["manifest"]["payloadKind"] == "sqlite"));
    let mut manifest = json!({
        "format": FORMAT, "formatVersion": client.version(), "minimumReadableFormatVersion": client.version(),
        "payloadKind": if with_db { "sqlite" } else { "settings-only" },
        "createdAtUtc": timestamp, "appVersion": APP_VERSION,
        "includeChats": with_db, "includeFiles": files.len() > 1 || doc.scope.contains("files"),
        "secretsIncluded": true,
    });
    let ids = if with_db {
        let (ids, metadata) = write_db(client, doc, settings, files)?;
        manifest["database"] = metadata;
        ids
    } else {
        domains::row_ids(doc, client.id(), settings)?
    };
    manifest["businessEntityRowIds"] = ids;
    manifest["scope"] = declared_scope(&doc.scope);
    let mut entries = Map::with_capacity(files.len());
    for (name, file) in files.iter() {
        entries.insert(name.clone(), json!({"bytes": file.len(), "sha256": file.sha256()?}));
    }
    manifest["entries"] = Value::Object(entries);
    files.insert(MANIFEST.into(), Blob::from(serde_json::to_vec(&manifest)?));
    Ok(())
}
