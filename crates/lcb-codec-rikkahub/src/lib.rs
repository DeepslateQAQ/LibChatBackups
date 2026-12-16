//! RikkaHub's native, unmanifested Room backup.
mod business;
mod chats;
mod files;
mod media;
mod messages;
mod projection;
mod schema;
mod settings;

use lcb_core::{
    ensure_assistant, linearize, project_assets, project_domains, project_memories, AssetLayout,
    Blob, Capabilities, Codec, Database, Detection, Diagnostic, Document, Error, Input, Members,
    MemoryLayout, ParseOptions, Plan, Registry, WriteOptions,
};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const FORMAT: &str = "rikkahub";
const DB: &str = "rikka_hub.db";
const SETTINGS: &str = "settings.json";
const LATEST: u32 = 35;
const LEGACY: u32 = 24;
const KINDS: &[&str] = &[
    "conversation", "message", "revision_group", "asset", "skill", "workspace", "assistant",
    "provider", "model", "preference", "mcp_server", "instruction", "world_book", "quick_phrase",
    "assistant_tag", "search_service", "speech_service", "folder", "favorite", "memory", "memory_doc",
    "memory_consolidation", "gen_media", "managed_file", "translation_history", "usage_record",
    "media_creation_session", "media_creation_node", "media_creation_record",
];

pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(Room))
}

struct Room;

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid RikkaHub record or archive structure")
}

fn text(value: &Value) -> Result<&str, Error> {
    value.as_str().ok_or_else(invalid)
}

fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

// Keep the first codec error (in particular duplicate identities) while
// stopping SQLite's streaming visitor without materializing the result set.
fn each(db: &Database, sql: &str, mut visit: impl FnMut(Value) -> Result<(), Error>) -> Result<(), Error> {
    let mut issue = None;
    let result = db.each(sql, &[], |row| visit(row).map_err(|err| {
        issue = Some(err);
        lcb_storage::StorageError::new("input.invalid", "Invalid Room row")
    }));
    if let Some(err) = issue { return Err(err); }
    Ok(result?)
}

fn room_id(kind: &str, id: &str) -> String {
    if id.len() == 36 && Uuid::parse_str(id).is_ok() {
        return id.to_ascii_lowercase();
    }
    let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"rikkelivo-entity");
    Uuid::new_v5(&namespace, format!("{kind}:{id}").as_bytes()).to_string()
}

fn wal(files: &Members) -> Result<Option<&Blob>, Error> {
    let a = files.get("rikka_hub-wal");
    let b = files.get("rikka_hub.db-wal");
    if (a.is_some() && b.is_some()) || (!files.contains_key(DB) && a.or(b).is_some()) {
        return Err(Error::new("input.conflict", "Conflicting or orphaned RikkaHub write-ahead log"));
    }
    Ok(a.or(b))
}

fn settings_marker(value: &Value) -> bool {
    let Some(fields) = value.as_object() else { return false };
    let drift = fields.keys().any(|k| k.ends_with("_v1"));
    ["displaySetting", "launchCount", "providers", "assistants", "quickMessages", "modeInjections",
        "ttsProviders", "asrProviders", "assistantTags", "mcpServers", "lorebooks", "chatModelId",
        "searchServices"].iter().any(|&k| fields.get(k).is_some_and(|v| {
        !drift || k == "displaySetting" || (!v.is_null() && v != ""
            && !v.as_array().is_some_and(Vec::is_empty) && !v.as_object().is_some_and(serde_json::Map::is_empty))
    }))
}

impl Codec for Room {
    fn id(&self) -> &'static str { FORMAT }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true, write: true, legacy: true,
            versions: (LEGACY..=LATEST).map(|v| v.to_string()).collect(),
            containers: vec!["room".into(), "settings".into()],
            entities: KINDS.iter().map(|&k| k.into()).collect(),
            ..Capabilities::default()
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        let members = input.members()?;
        let log = wal(&members)?;
        if let Some(main) = members.get(DB) {
            let mut hit = Detection::hit(FORMAT, "room", DB);
            // An old backup can have a different user_version on committed WAL page 1.
            hit.schema_version = if log.is_some() {
                let db = Database::open(main, log)?;
                db.query("PRAGMA user_version", &[])?.first().and_then(|row| {
                    u32::try_from(row["user_version"].as_u64()?).ok()
                })
            } else {
                let bytes = main.read_at(0, 64)?;
                if !bytes.starts_with(b"SQLite format 3\0") || bytes.len() != 64 { return Err(invalid()); }
                Some(u32::from_be_bytes(bytes[60..64].try_into().map_err(|_| invalid())?))
            };
            return Ok(hit);
        }
        if let Some(blob) = members.get(SETTINGS) {
            if !["chats.json", "chats_meta.json", "database/kelivo.db", "manifest.json", "metadata.json"]
                .iter().any(|k| members.contains_key(*k)) && settings_marker(&blob.json()?) {
                return Ok(Detection::hit(FORMAT, "settings", "RikkaHub settings keys"));
            }
        }
        Ok(Detection::miss(FORMAT))
    }

    fn parse(&self, input: &Input, _: &ParseOptions) -> Result<Document, Error> {
        let members = input.members()?;
        let log = wal(&members)?;
        let mut doc = Document::new(FORMAT);
        doc.native = json!({"producer":FORMAT, "settings_present":members.contains_key(SETTINGS),
                            "database_present":members.contains_key(DB)});
        if let Some(blob) = members.get(SETTINGS) {
            let value = blob.json()?;
            if !value.is_object() { return Err(invalid()); }
            doc.scope.insert("settings".into());
            for (key, domain) in [("providers", "providers"), ("assistants", "assistants"),
                ("mcpServers", "mcp"), ("modeInjections", "instructions"), ("quickMessages", "quickPhrases"),
                ("lorebooks", "worldBooks"), ("searchServices", "searchServices"),
                ("ttsProviders", "speechServices"), ("asrProviders", "speechServices")] {
                if value.get(key).is_some() { doc.scope.insert(domain.into()); }
            }
            doc.native["settings"] = value.clone();
            settings::decode(&mut doc, &value)?;
        }
        files::read(&mut doc, &members, input.directories())?;
        if let Some(main) = members.get(DB) {
            let db = Database::open(main, log)?;
            let version = schema::validate(&db)?;
            if db.query("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='room_master_table'", &[])?.is_empty() {
                doc.diagnostics.push(Diagnostic::info("value_defaulted", "room identity",
                    "The Room identity was absent; the schema was checked structurally."));
            }
            doc.native["schema_version"] = version.into();
            doc.scope.insert("chats".into());
            business::read(&mut doc, &db, version)?;
            chats::read(&mut doc, &db)?;
            media::bind_files(&mut doc)?;
        } else if !members.contains_key(SETTINGS) {
            return Err(invalid());
        }
        Ok(doc)
    }

    fn project(&self, doc: &mut Document, options: &WriteOptions) -> Result<(), Error> {
        let legacy = options.legacy;
        let native = doc.format == FORMAT;
        // A generated fallback assistant must not acquire anyone's shared memory.
        project_memories(doc, if legacy { MemoryLayout::Legacy } else { MemoryLayout::Markdown })?;
        if !native {
            projection::conversations(doc)?;
            ensure_assistant(doc);
            doc.scope.insert("settings".into());
        }
        projection::messages(doc, legacy)?;
        if !native { media::convert(doc, legacy)?; }
        business::project(doc, legacy)?;
        projection::identities(doc)?;
        if has_settings(doc) { settings::project(doc, legacy)?; }
        project_domains(doc, KINDS);
        if !native {
            // A merge changes `format` to the base's ID. Resolve foreign
            // archive paths and clock spellings before that distinction goes away.
            project_assets(doc, AssetLayout::Room)?;
            if doc.entities.iter().any(|e|e.kind == "asset" && !e.data["entry"].as_str().is_some_and(|s|s.starts_with("skills/"))) {
                doc.scope.insert("files".into());
            }
            projection::canonical_messages(doc)?;
            media::bind_files(doc)?;
        }
        business::canonical_ids(doc)?;
        Ok(())
    }

    fn prepare(&self, doc: &Document, options: &WriteOptions) -> Result<Plan, Error> {
        let mut doc = doc.clone();
        let legacy = options.legacy;
        // A merge can bring in a base with a different schema generation.
        project_memories(&mut doc, if legacy { MemoryLayout::Legacy } else { MemoryLayout::Markdown })?;
        if has_settings(&doc) { settings::prepare(&mut doc, legacy)?; }
        business::migrate(&mut doc, legacy)?;
        if legacy { projection::downgrade(&mut doc)?; }
        // Backfill before linearization so shared branch prefixes are counted once.
        if !legacy && has_database(&doc) {
            business::backfill_usage(&mut doc)?;
        }
        linearize(&mut doc)?;
        files::project(&mut doc, legacy)?;
        // Without a merge the foreign import already has its final layout.
        if doc.format == FORMAT { project_assets(&mut doc, AssetLayout::Room)?; }
        media::relocate_files(&mut doc)?;
        if has_database(&doc) {
            chats::prepare(&mut doc, legacy)?;
            business::prepare(&mut doc, legacy)?;
            if schema::fts_fallback()? {
                doc.diagnostics.push(Diagnostic::info("search_tokenizer_changed", "search",
                    "The native simple tokenizer is unavailable; search was rebuilt with unicode61."));
            }
        }
        let projected = Arc::new(doc);
        let snapshot = Arc::clone(&projected);
        Ok(Plan::new(&projected, options, move || encode(&snapshot, legacy)))
    }
}

fn has_settings(doc: &Document) -> bool {
    doc.scope.contains("settings") || doc.entities.iter().any(|e| matches!(e.kind.as_str(),
        "provider" | "model" | "assistant" | "preference" | "mcp_server" | "instruction" | "world_book"
        | "quick_phrase" | "assistant_tag" | "search_service" | "speech_service"))
}

fn has_database(doc: &Document) -> bool {
    doc.scope.contains("chats") || doc.entities.iter().any(|e| matches!(e.kind.as_str(),
        "conversation" | "workspace" | "favorite" | "folder" | "memory" | "memory_doc" | "memory_consolidation"
        | "gen_media" | "managed_file" | "translation_history" | "usage_record" | "media_creation_session"
        | "media_creation_node" | "media_creation_record"))
}

fn encode(doc: &Document, legacy: bool) -> Result<Blob, Error> {
    let mut members = files::members(doc)?;
    if has_settings(doc) {
        let mut value = settings::encode(doc, legacy)?;
        if !has_database(doc) && !settings_marker(&value) {
            // Do not resurrect a launch counter removed by an edit.
            value["assistants"] = json!([]);
        }
        members.insert(SETTINGS.into(), Blob::from(serde_json::to_vec(&value)?));
    }
    if has_database(doc) {
        let db = schema::create(if legacy { LEGACY } else { LATEST })?;
        // This is a private, throw-away output; dropping it before COMMIT rolls back all inserts.
        db.batch("BEGIN")?;
        let ids = chats::Identities::new(doc);
        chats::write(doc, &db, &ids, legacy)?;
        business::write(doc, &db, &ids, legacy)?;
        db.batch("COMMIT")?;
        schema::rebuild_fts(&db)?;
        db.verify()?;
        members.insert(DB.into(), db.finish()?);
    }
    Ok(lcb_storage::pack(&members, &[])?)
}

#[cfg(test)]
mod tests;
