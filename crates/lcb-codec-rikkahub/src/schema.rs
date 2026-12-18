//! Room entities come exclusively from the pinned exports. RikkaHub creates its
//! search tables separately on open; neither their contents nor their tokenizer
//! are prerequisites for reading a backup.

use crate::{LATEST, LEGACY};
use lcb_core::{Database, Error};
use lcb_storage::{quote_ident, StorageError};
use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Deserialize)]
struct Export {
    database: Room,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Room {
    version: u32,
    identity_hash: String,
    entities: Vec<Table>,
    setup_queries: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    table_name: String,
    create_sql: String,
    fields: Vec<Field>,
    primary_key: PrimaryKey,
    #[serde(default)]
    indices: Vec<Index>,
    #[serde(default)]
    foreign_keys: Vec<ForeignKey>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    column_name: String,
    affinity: String,
    #[serde(default)]
    not_null: bool,
    default_value: Option<String>,
}

impl Field {
    fn matches_default(&self, actual: Option<&str>) -> bool {
        // Android migrations can spell out DEFAULT NULL where a fresh Room
        // database omits the clause. The quoted string 'NULL' is different.
        // SQLite can retain redundant parentheses around a literal. Compare
        // only with the pinned constants; never evaluate a source expression.
        let actual = actual.map(|mut sql| {
            while let Some(inner) = sql.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                sql = inner.trim_ascii();
            }
            sql
        });
        actual == self.default_value.as_deref()
            || (!self.not_null && self.default_value.is_none()
                && actual.is_some_and(|sql| sql.eq_ignore_ascii_case("NULL")))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrimaryKey {
    auto_generate: bool,
    column_names: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    name: String,
    unique: bool,
    column_names: Vec<String>,
    orders: Vec<String>,
    create_sql: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForeignKey {
    table: String,
    columns: Vec<String>,
    referenced_columns: Vec<String>,
    on_delete: String,
    on_update: String,
}

fn unsupported() -> Error {
    Error::new("format.unsupported_version", "Unsupported RikkaHub Room version")
}

fn mismatch(detail: impl Into<String>) -> Error {
    Error::new("input.invalid", detail)
}

fn snapshot(version: u32) -> Result<Room, Error> {
    if !(LEGACY..=LATEST).contains(&version) {
        return Err(unsupported());
    }
    let path = format!("rikkahub/room_{version}.json");
    let bytes = lcb_schemas::get(&path).ok_or_else(unsupported)?;
    let Export { database } = serde_json::from_slice(bytes)?;
    if database.version != version {
        return Err(unsupported());
    }
    Ok(database)
}

fn user_version(db: &Database) -> Result<u32, Error> {
    db.query("PRAGMA main.user_version", &[])?
        .first()
        .and_then(|row| row["user_version"].as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(unsupported)
}

// All callers supply names from the embedded exports or fixed bookkeeping DDL.
fn pragma(db: &Database, operation: &str, name: &str) -> Result<Vec<Value>, Error> {
    Ok(db.query(&format!("PRAGMA main.{operation}({})", quote_ident(name)), &[])?)
}

fn check_integrity(db: &Database, name: &str) -> Result<(), Error> {
    // A database-wide integrity_check would also try to initialize libsimple.
    let rows = pragma(db, "integrity_check", name)?;
    if rows.len() != 1 || rows[0]["integrity_check"] != "ok" {
        return Err(Error::new("database.integrity", "Room table integrity check failed"));
    }
    db.each(&format!("PRAGMA main.foreign_key_check({})", quote_ident(name)), &[], |_| {
        Err(StorageError::new("database.foreign_key", "Room foreign key check failed"))
    })?;
    Ok(())
}

fn check_index(
    db: &Database,
    name: &str,
    columns: &[impl AsRef<str>],
    orders: &[String],
) -> Result<(), Error> {
    let info = pragma(db, "index_xinfo", name)?;
    // SQLite also reports the auxiliary rowid, which is not an index key.
    let mut keys = info.iter().filter(|row| row["key"] == 1);
    let matches = columns.iter().enumerate().all(|(pos, column)| {
        let desc = orders.get(pos).is_some_and(|order| order == "DESC");
        keys.next().is_some_and(|key| {
            key["name"] == column.as_ref()
                && key["seqno"] == pos
                && key["desc"] == u8::from(desc)
                && key["coll"] == "BINARY"
        })
    });
    if !matches || keys.next().is_some() {
        return Err(mismatch("Room index key, collation or order mismatch"));
    }
    Ok(())
}

fn check_indices(db: &Database, table: &Table) -> Result<(), Error> {
    let actual = pragma(db, "index_list", &table.table_name)?;
    // The only INTEGER primary keys in these exports are auto-generated rowids.
    // Other primary keys have a separate SQLite index, including memory_file's
    // compound key. Reject extra UNIQUE constraints as well as extra indices.
    let has_pk_index = !table.primary_key.auto_generate;
    if actual.len() != table.indices.len() + usize::from(has_pk_index) {
        return Err(mismatch("Unexpected or missing Room index"));
    }
    if has_pk_index {
        let name = format!("sqlite_autoindex_{}_1", table.table_name);
        if !actual.iter().any(|row| row["origin"] == "pk" && row["name"] == name) {
            return Err(mismatch("Missing Room primary key index"));
        }
        check_index(db, &name, &table.primary_key.column_names, &[])?;
    }
    for index in &table.indices {
        if !actual.iter().any(|row| {
            row["name"] == index.name && row["origin"] == "c" && row["partial"] == 0
                && row["unique"] == u8::from(index.unique)
        }) {
            return Err(mismatch("Room index definition mismatch"));
        }
        check_index(db, &index.name, &index.column_names, &index.orders)?;
    }
    Ok(())
}

fn check_foreign_keys(db: &Database, table: &Table) -> Result<(), Error> {
    let keys = pragma(db, "foreign_key_list", &table.table_name)?;
    // Foreign-key ids reflect declaration order, not ownership. All constraints
    // in the supported exports are single-column, even on media_creation_record.
    if keys.len() != table.foreign_keys.len() || !table.foreign_keys.iter().all(|fk| {
        fk.columns.len() == 1 && fk.referenced_columns.len() == 1 && keys.iter().any(|key| {
            key["seq"] == 0 && key["table"] == fk.table
                && key["from"] == fk.columns[0] && key["to"] == fk.referenced_columns[0]
                && key["on_delete"] == fk.on_delete && key["on_update"] == fk.on_update
                && key["match"] == "NONE"
        })
    }) {
        return Err(mismatch("Room foreign key definition mismatch"));
    }
    Ok(())
}

fn check_table(db: &Database, table: &Table, sql: &str) -> Result<(), Error> {
    // table_xinfo does not expose AUTOINCREMENT or these table modifiers.
    // The pinned DDL has no SQL comments or literals containing these keywords.
    if sql.contains("--") || sql.contains("/*") {
        return Err(mismatch("Unexpected Room DDL comment"));
    }
    let mut auto = false;
    for token in sql.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if token.eq_ignore_ascii_case("AUTOINCREMENT") {
            auto = true;
        }
        if ["CHECK", "COLLATE", "DEFERRABLE", "CONFLICT", "WITHOUT", "STRICT"]
            .iter().any(|word| token.eq_ignore_ascii_case(word))
        {
            return Err(mismatch("Unexpected Room table constraint"));
        }
    }
    let columns = pragma(db, "table_xinfo", &table.table_name)?;
    if auto != table.primary_key.auto_generate || columns.len() != table.fields.len() {
        return Err(mismatch("Room table definition mismatch"));
    }
    // Android migrations can append columns in a different physical order.
    // Only the position *within the primary key* has semantic significance.
    for field in &table.fields {
        let pk = table.primary_key.column_names.iter()
            .position(|name| name == &field.column_name).map_or(0, |i| i + 1);
        if !columns.iter().any(|col| {
            col["name"] == field.column_name && col["hidden"] == 0 && col["pk"] == pk
                && col["type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(&field.affinity))
                && col["notnull"] == u8::from(field.not_null)
                && field.matches_default(col["dflt_value"].as_str())
        }) {
            return Err(mismatch(format!("Room column, default or primary key mismatch: {}.{}",
                table.table_name, field.column_name)));
        }
    }
    check_indices(db, table)?;
    check_foreign_keys(db, table)?;
    check_integrity(db, &table.table_name)
}

const MAPPING_INDEX: &str = "index_message_fts_rowid_conversation_id";
const MAPPING_DDL: &str = "CREATE TABLE message_fts_rowid(fts_rowid INTEGER PRIMARY KEY, conversation_id TEXT NOT NULL);
    CREATE INDEX index_message_fts_rowid_conversation_id ON message_fts_rowid(conversation_id);";

fn check_bookkeeping(db: &Database, name: &str, mapping: bool) -> Result<(), Error> {
    let (key, value) = if mapping { ("fts_rowid", "conversation_id") } else { ("id", "identity_hash") };
    let cols = pragma(db, "table_xinfo", name)?;
    if cols.len() != 2 || cols[0]["name"] != key || cols[0]["pk"] != 1
        || cols[0]["type"] != "INTEGER" || cols[0]["notnull"] != 0
        || cols[1]["name"] != value || cols[1]["pk"] != 0 || cols[1]["type"] != "TEXT"
        || cols[1]["notnull"] != u8::from(mapping)
        || cols.iter().any(|col| col["hidden"] != 0 || !col["dflt_value"].is_null())
        || !pragma(db, "foreign_key_list", name)?.is_empty()
    {
        return Err(mismatch("Invalid Room bookkeeping table"));
    }
    let indices = pragma(db, "index_list", name)?;
    if indices.len() != usize::from(mapping) {
        return Err(mismatch("Unexpected or missing Room bookkeeping index"));
    }
    if mapping {
        if indices[0]["name"] != MAPPING_INDEX || indices[0]["unique"] != 0
            || indices[0]["partial"] != 0 || indices[0]["origin"] != "c"
        {
            return Err(mismatch("Invalid RikkaHub search mapping index"));
        }
        check_index(db, MAPPING_INDEX, &[value], &[])?;
    }
    check_integrity(db, name)
}

pub(crate) fn validate(db: &Database) -> Result<u32, Error> {
    let room = snapshot(user_version(db)?)?;
    let entries = db.query(
        "SELECT type, name, rootpage, sql FROM main.sqlite_schema
         WHERE type <> 'index' AND name NOT GLOB 'sqlite_*'", &[],
    )?;
    let mut found = 0;
    for entry in entries {
        let name = entry["name"].as_str().ok_or_else(crate::invalid)?;
        let sql = entry["sql"].as_str().ok_or_else(crate::invalid)?;
        if entry["type"] != "table" || (entry["rootpage"] == 0 && name != "message_fts") {
            return Err(mismatch("Unexpected Room schema object"));
        }
        match name {
            // Older snapshots can lack Room metadata. In that case every entity
            // is still checked; an existing master must contain the correct id.
            "room_master_table" => {
                check_bookkeeping(db, "room_master_table", false)?;
                let rows = db.query("SELECT identity_hash FROM room_master_table WHERE id=42", &[])?;
                if rows.len() != 1 || rows[0]["identity_hash"] != room.identity_hash {
                    return Err(mismatch("Room identity hash mismatch"));
                }
            }
            "message_fts_rowid" => check_bookkeeping(db, "message_fts_rowid", true)?,
            "message_fts" => {
                // Do not execute source FTS SQL or ask SQLite to open the virtual
                // table: the Android-only tokenizer may be absent on this host.
                if entry["rootpage"] != 0 || !sql.split_ascii_whitespace()
                    .any(|s| s.split('(').next().is_some_and(|word| word.eq_ignore_ascii_case("fts5")))
                {
                    return Err(mismatch("Invalid RikkaHub search table"));
                }
            }
            "android_metadata" | "message_fts_data" | "message_fts_idx" | "message_fts_content"
            | "message_fts_docsize" | "message_fts_config" => (),
            _ => {
                let table = room.entities.iter().find(|t| t.table_name == name)
                    .ok_or_else(|| mismatch("Unknown Room table"))?;
                check_table(db, table, sql)?;
                found += 1;
            }
        }
    }
    if found != room.entities.len() {
        return Err(mismatch("Missing Room table"));
    }
    Ok(room.version)
}

/// The plan and its writer must agree about the tokenizer. Probe only a private
/// empty connection, never load a native extension referenced by an input.
pub(crate) fn fts_fallback() -> Result<bool, Error> {
    static FALLBACK: LazyLock<Result<bool, StorageError>> = LazyLock::new(|| {
        let probe = Database::create()?;
        match probe.batch("CREATE VIRTUAL TABLE temp.probe USING fts5(x, tokenize='simple')") {
            Ok(()) => Ok(false),
            Err(e) if e.code == "database.sqlite" => {
                probe.batch("CREATE VIRTUAL TABLE temp.probe USING fts5(x, tokenize='unicode61')")?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    });
    FALLBACK.clone().map_err(Error::from)
}

pub(crate) fn create(version: u32) -> Result<Database, Error> {
    let room = snapshot(version)?;
    let tokenizer = if fts_fallback()? { "unicode61" } else { "simple" };
    let db = Database::create()?;
    db.transaction(|db| {
        for table in &room.entities {
            db.batch(&table.create_sql.replace("${TABLE_NAME}", &table.table_name))?;
            for index in &table.indices {
                db.batch(&index.create_sql.replace("${TABLE_NAME}", &table.table_name))?;
            }
        }
        for statement in &room.setup_queries {
            db.batch(statement)?;
        }
        db.batch(&format!(
            "CREATE VIRTUAL TABLE message_fts USING fts5(
                text, node_id UNINDEXED, message_id UNINDEXED, conversation_id UNINDEXED,
                title UNINDEXED, update_at UNINDEXED, tokenize = '{tokenizer}');
             {MAPPING_DDL}
             CREATE TABLE android_metadata(locale TEXT);
             INSERT INTO android_metadata(locale) VALUES ('en_US');
             PRAGMA main.user_version = {version};"
        ))
    })?;
    Ok(db)
}

#[derive(Deserialize)]
struct Message {
    id: String,
    #[serde(default)]
    parts: Vec<Part>,
}

// Skip metadata and nested payloads while decoding the native JSON. They can
// be much larger than the indexed text (notably embedded tool output).
#[derive(Deserialize)]
struct Part {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Value,
}

fn search_text(parts: &[Part]) -> Result<String, StorageError> {
    // MessageFtsManager.extractFtsText: top-level Text only (not reasoning,
    // tool results, etc.). Kotlin take(10_000) counts UTF-16 code units and
    // replaceLoneSurrogates repairs a pair split by that boundary.
    let mut text = String::new();
    let mut remaining = 10_000;
    for (i, part) in parts.iter().filter(|p| p.kind == "text").enumerate() {
        let value = part.text.as_str().ok_or_else(|| {
            StorageError::new("input.invalid", "Invalid RikkaHub text part")
        })?;
        let separator = (i != 0).then_some('\n');
        for ch in separator.into_iter().chain(value.chars()) {
            if remaining < ch.len_utf16() {
                text.push(char::REPLACEMENT_CHARACTER);
                return Ok(text);
            }
            text.push(ch);
            remaining -= ch.len_utf16();
            if remaining == 0 {
                return Ok(text);
            }
        }
    }
    Ok(text)
}

pub(crate) fn rebuild_fts(db: &Database) -> Result<(), Error> {
    // The historical search reader consumes title and epoch milliseconds from
    // the FTS row itself. 3.4 reads both from ConversationEntity at query time.
    let legacy = user_version(db)? <= 31;
    let select = if legacy {
        "SELECT n.id, n.conversation_id, n.messages, c.title, CAST(c.update_at AS TEXT) AS update_at
         FROM message_node n JOIN ConversationEntity c ON c.id=n.conversation_id ORDER BY n.rowid"
    } else {
        "SELECT id, conversation_id, messages FROM message_node ORDER BY rowid"
    };
    db.transaction(|db| {
        db.batch("DELETE FROM message_fts_rowid; DELETE FROM message_fts;")?;
        db.each(select, &[], |mut row| {
            let mut args = [Value::Null, row["id"].take(), Value::Null,
                row["conversation_id"].take(), row["title"].take(), row["update_at"].take()];
            let raw = row["messages"].as_str().ok_or_else(|| {
                StorageError::new("input.invalid", "Invalid RikkaHub message node")
            })?;
            // Index every revision, including unselected ones, using the ids
            // that actually survived edits, merging and native remapping.
            for message in serde_json::from_str::<Vec<Message>>(raw)? {
                let text = search_text(&message.parts)?;
                // Android Char.isWhitespace combines Java whitespace and space
                // characters, unlike Unicode White_Space for these controls.
                if text.chars().all(|c| match c {
                    '\u{1c}'..='\u{1f}' => true,
                    '\u{85}' => false,
                    _ => c.is_whitespace(),
                }) {
                    continue;
                }
                args[0] = text.into();
                args[2] = message.id.into();
                db.execute(
                    "INSERT INTO message_fts(text,node_id,message_id,conversation_id,title,update_at)
                     VALUES (?,?,?,?,?,?)",
                    &args,
                )?;
            }
            Ok(())
        })?;
        db.batch("INSERT INTO message_fts_rowid(fts_rowid, conversation_id)
                  SELECT rowid, conversation_id FROM message_fts;")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_snapshot_round_trips_through_read_only_storage() -> Result<(), Error> {
        for version in 24..=35 {
            let db = create(version)?;
            let hash = db.query("SELECT identity_hash FROM room_master_table WHERE id=42", &[])?;
            assert_eq!(hash[0]["identity_hash"], snapshot(version)?.identity_hash);
            if version == 35 {
                assert_eq!(hash[0]["identity_hash"], "37b2c7f9be2f1c2ee4bb9841212d328e");
            }
            let sealed = db.finish()?;
            assert_eq!(validate(&Database::open(&sealed, None)?)?, version);
        }
        for version in [0, 23, 36, u32::MAX] {
            assert!(matches!(create(version), Err(e) if e.code == "format.unsupported_version"));
        }
        let db = create(35)?;
        db.batch("PRAGMA user_version=36")?;
        assert_eq!(validate(&db).unwrap_err().code, "format.unsupported_version");
        Ok(())
    }

    #[test]
    fn migrated_nullable_column_accepts_sql_null_but_not_text_null() -> Result<(), Error> {
        let db = create(34)?;
        db.batch("ALTER TABLE workspaces DROP COLUMN ssh_config;
                  ALTER TABLE workspaces ADD COLUMN ssh_config TEXT DEFAULT NULL")?;
        assert_eq!(validate(&db)?, 34);
        db.batch("ALTER TABLE workspaces DROP COLUMN storage_mounts;
                  ALTER TABLE workspaces ADD COLUMN storage_mounts TEXT NOT NULL DEFAULT (('[]'))")?;
        assert_eq!(validate(&db)?, 34);

        db.batch("ALTER TABLE workspaces DROP COLUMN ssh_config;
                  ALTER TABLE workspaces ADD COLUMN ssh_config TEXT DEFAULT 'NULL'")?;
        let err = validate(&db).unwrap_err();
        assert_eq!(err.code, "input.invalid");
        assert!(err.message.contains("workspaces.ssh_config"));
        Ok(())
    }

    #[test]
    fn structure_is_checked_independently_of_identity() -> Result<(), Error> {
        let db = create(35)?;
        for sql in [
            "UPDATE room_master_table SET identity_hash='incorrect' WHERE id=42",
            "DELETE FROM room_master_table",
            "PRAGMA user_version=34",
            "CREATE TABLE unexpected(x)",
            "DROP TABLE translation_history",
            "ALTER TABLE workspaces ADD COLUMN extra TEXT GENERATED ALWAYS AS (name)",
            "ALTER TABLE ConversationEntity DROP COLUMN preview;
             ALTER TABLE ConversationEntity ADD COLUMN preview TEXT NOT NULL DEFAULT 'other'",
            "DROP TABLE memory_file;
             CREATE TABLE memory_file(assistant_id TEXT NOT NULL, path TEXT NOT NULL,
                 content TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(path,assistant_id))",
            "DROP TABLE memory_consolidation;
             CREATE TABLE memory_consolidation(conversation_id TEXT NOT NULL PRIMARY KEY,
                 consolidated_at INTEGER NOT NULL, FOREIGN KEY(conversation_id)
                 REFERENCES ConversationEntity(id) ON UPDATE CASCADE ON DELETE CASCADE)",
            "DROP INDEX index_message_node_conversation_id_node_index;
             CREATE INDEX index_message_node_conversation_id_node_index
                 ON message_node(node_index,conversation_id)",
            "DROP INDEX index_message_node_conversation_id_node_index;
             CREATE INDEX index_message_node_conversation_id_node_index
                 ON message_node(conversation_id,node_index DESC)",
            "DROP INDEX index_managed_files_relative_path;
             CREATE INDEX index_managed_files_relative_path ON managed_files(relative_path)",
            "DROP INDEX index_workspaces_root;
             CREATE UNIQUE INDEX index_workspaces_root ON workspaces(root) WHERE name<>''",
            "CREATE INDEX extra ON ConversationEntity(title)",
            "DROP INDEX index_message_fts_rowid_conversation_id",
        ] {
            db.batch("SAVEPOINT change")?;
            db.batch(sql)?;
            assert!(validate(&db).is_err(), "accepted mutation: {sql}");
            db.batch("ROLLBACK TO change; RELEASE change")?;
        }
        db.batch("DROP TABLE room_master_table; DROP TABLE message_fts; DROP TABLE message_fts_rowid")?;
        assert_eq!(validate(&db)?, 35);
        db.batch("DROP INDEX index_workspaces_root")?;
        assert!(validate(&db).is_err());
        Ok(())
    }

    #[test]
    fn unavailable_android_tokenizer_does_not_hide_broken_foreign_keys() -> Result<(), Error> {
        let db = create(35)?;
        // Simulate an upstream DB without loading the Android extension.
        db.batch("PRAGMA writable_schema=ON;
            UPDATE sqlite_schema SET sql=replace(sql,'unicode61','simple') WHERE name='message_fts';
            PRAGMA writable_schema=OFF;")?;
        let sealed = db.finish()?;
        assert_eq!(validate(&Database::open(&sealed, None)?)?, 35);
        let db = Database::from_template(&sealed)?;
        db.batch("PRAGMA foreign_keys=OFF;
            INSERT INTO message_node VALUES('n','missing',0,'[]',0)")?;
        let source = Database::open(&db.finish()?, None)?;
        assert_eq!(validate(&source).unwrap_err().code, "database.foreign_key");
        Ok(())
    }

    #[test]
    fn rebuild_indexes_native_revisions_and_replaces_stale_mappings() -> Result<(), Error> {
        let messages = json!([
            {"id":"first","parts":[
                {"type":"text","text":"alpha"},
                {"type":"reasoning","reasoning":"hidden"},
                {"type":"tool","output":[{"type":"text","text":"nested"}]},
                {"type":"text","text":"beta"}]},
            {"id":"selected","parts":[{"type":"text","text":"visible"}]},
            {"id":"blank","parts":[{"type":"text","text":" \n\t"}]},
            {"id":"other","parts":[{"type":"image","url":"file:///example"}]}
        ]);
        for version in [24, 35] {
            let db = create(version)?;
            db.batch("INSERT INTO ConversationEntity(id,title,nodes,create_at,update_at)
                      VALUES('c','Stored title','[]',1,1234);
                      INSERT INTO message_fts(text, conversation_id) VALUES('stale','old');
                      INSERT INTO message_fts_rowid VALUES(77,'wrong');")?;
            db.execute("INSERT INTO message_node VALUES('node','c',0,?,1)",
                &[messages.to_string().into()])?;
            rebuild_fts(&db)?;
            let rows = db.query(
                "SELECT f.text, f.node_id, f.message_id, f.title, f.update_at, r.conversation_id
                 FROM message_fts f JOIN message_fts_rowid r ON f.rowid=r.fts_rowid
                 AND f.conversation_id=r.conversation_id ORDER BY f.rowid", &[])?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["text"], "alpha\nbeta");
            assert_eq!(rows[0]["message_id"], "first");
            assert_eq!(rows[1]["message_id"], "selected");
            assert_eq!(rows[1]["text"], "visible");
            assert!(rows.iter().all(|r| r["node_id"] == "node" && r["conversation_id"] == "c"));
            if version == 24 {
                assert_eq!(rows[0]["title"], "Stored title");
                assert_eq!(rows[0]["update_at"], "1234");
            } else {
                assert!(rows[0]["title"].is_null() && rows[0]["update_at"].is_null());
            }
            let hits = db.query("SELECT message_id FROM message_fts WHERE message_fts MATCH 'alpha'", &[])?;
            assert_eq!(hits, [json!({"message_id":"first"})]);
            db.batch("UPDATE message_node SET messages='broken'")?;
            assert!(rebuild_fts(&db).is_err());
            assert_eq!(db.query("SELECT * FROM message_fts_rowid", &[])?.len(), 2);
            db.batch("DELETE FROM message_node")?;
            rebuild_fts(&db)?;
            assert!(db.query("SELECT * FROM message_fts", &[])?.is_empty());
            assert!(db.query("SELECT * FROM message_fts_rowid", &[])?.is_empty());
            db.verify()?;
        }
        Ok(())
    }

    #[test]
    fn truncation_repairs_a_split_utf16_pair() -> Result<(), Error> {
        let prefix = "a".repeat(9_999);
        let part = Part { kind: "text".into(), text: format!("{prefix}\u{1d11e}b").into() };
        assert_eq!(search_text(&[part])?, format!("{prefix}\u{fffd}"));
        Ok(())
    }
}
