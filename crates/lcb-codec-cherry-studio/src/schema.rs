//! Cherry Studio v2.2.8: Drizzle's journal is the schema version. An input is
//! always read-only. For upgrades, recreate its exact prefix from the bundled
//! migrations and move only ordinary business rows into that private database.

use lcb_core::{Blob, Database, Error};
use lcb_storage::{quote_ident, StorageError};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

type Result<T, E = StorageError> = std::result::Result<T, E>;

const TRIGGERS: &str = "SELECT name,tbl_name,sql FROM main.sqlite_schema WHERE type='trigger' ORDER BY name";
const OBJECTS: &str = "SELECT type,name,tbl_name,sql,rootpage>0 AS stored FROM main.sqlite_schema
    WHERE type!='trigger' AND name NOT IN ('__drizzle_migrations','sqlite_autoindex___drizzle_migrations_1',
        'sqlite_stat1','sqlite_stat2','sqlite_stat3','sqlite_stat4','sqlite_sequence') ORDER BY name,type";
const JOURNAL: &str = "CREATE TABLE \"__drizzle_migrations\" (\n\t\t\t\tid SERIAL PRIMARY KEY,\n\t\t\t\thash text NOT NULL,\n\t\t\t\tcreated_at numeric\n\t\t\t)";

fn resource_error() -> StorageError {
    StorageError::new("schema.invalid", "Invalid bundled Cherry Studio schema")
}

fn unsupported() -> StorageError {
    StorageError::new("format.unsupported_version", "Unsupported Cherry Studio migration chain or layout")
}

fn invalid() -> StorageError {
    StorageError::new("input.invalid", "Invalid Cherry Studio database")
}

fn template() -> Result<Database> {
    let data = lcb_schemas::get("cherry-studio/empty.sqlite").ok_or_else(resource_error)?;
    Database::from_template(&Blob::from(data.to_vec()))
}

#[derive(Deserialize)]
struct Migration {
    tag: String,
    created_at: i64,
    hash: String,
    #[serde(default)]
    earlier_hashes: Vec<String>,
    #[serde(skip)]
    sql: &'static str,
}

struct Catalog {
    chain: Vec<Migration>,
    custom: &'static str,
    triggers: Vec<Value>,
    allowed_triggers: Vec<Value>,
    objects: Vec<Value>,
    fts: Vec<Value>,
}

// Before 0042 the agent body was inline. The two shipped trigger pairs
// (before and after 0016) are recognized by exact definition, never by name.
// They remain disabled on input and are never installed on the working DB.
fn legacy_triggers(predicate: &str) -> [Value; 2] {
    let expression = format!("COALESCE((
      SELECT group_concat(json_extract(value, '$.text'), char(10))
      FROM json_each(json_extract(NEW.data, '$.parts'))
      WHERE json_extract(value, '$.type') {predicate}
    ), '')");
    let insert = format!("CREATE TRIGGER agent_session_message_ai AFTER INSERT ON agent_session_message BEGIN
  UPDATE agent_session_message SET
    fts_rowid = (SELECT COALESCE(MAX(fts_rowid), 0) + 1 FROM agent_session_message),
    searchable_text = {expression}
  WHERE id = NEW.id;
  INSERT INTO agent_session_message_fts(rowid, searchable_text)
  SELECT fts_rowid, searchable_text FROM agent_session_message WHERE id = NEW.id;
END");
    let update = format!("CREATE TRIGGER agent_session_message_au AFTER UPDATE OF data ON agent_session_message BEGIN
    INSERT INTO agent_session_message_fts(agent_session_message_fts, rowid, searchable_text)
    VALUES ('delete', OLD.fts_rowid, OLD.searchable_text);
    UPDATE agent_session_message SET searchable_text = {expression} WHERE id = NEW.id;
    INSERT INTO agent_session_message_fts(rowid, searchable_text)
    SELECT fts_rowid, searchable_text FROM agent_session_message WHERE id = NEW.id;
  END");
    [
        json!({"name":"agent_session_message_ai","tbl_name":"agent_session_message","sql":insert}),
        json!({"name":"agent_session_message_au","tbl_name":"agent_session_message","sql":update}),
    ]
}

fn is_fts(row: &Value) -> bool {
    row["tbl_name"].as_str().is_some_and(|name| {
        name.starts_with("message_fts") || name.starts_with("agent_session_message_fts")
    })
}

impl Catalog {
    fn load() -> Result<Self> {
        let mut chain: Vec<Migration> = serde_json::from_slice(
            lcb_schemas::get("cherry-studio/migrations.json").ok_or_else(resource_error)?,
        ).map_err(|_| resource_error())?;
        let mut previous = 0;
        for (index, migration) in chain.iter_mut().enumerate() {
            let path = format!("cherry-studio/migrations/{}.sql", migration.tag);
            let sql = lcb_schemas::text(&path).ok_or_else(resource_error)?;
            if !migration.tag.starts_with(&format!("{index:04}_"))
                || migration.created_at <= previous
                || migration.hash != format!("{:x}", Sha256::digest(sql.as_bytes()))
                || (index != 42 && !migration.earlier_hashes.is_empty())
            {
                return Err(resource_error());
            }
            previous = migration.created_at;
            migration.sql = sql;
        }
        let custom = lcb_schemas::text("cherry-studio/custom.sql").ok_or_else(resource_error)?;
        let db = template()?;
        let triggers = db.query(TRIGGERS, &[])?;
        let mut allowed_triggers = triggers.clone();
        allowed_triggers.extend(legacy_triggers("= 'text'"));
        allowed_triggers.extend(legacy_triggers("IN ('text', 'reasoning')"));
        let (mut fts, objects): (Vec<_>, Vec<_>) = db.query(OBJECTS, &[])?.into_iter().partition(is_fts);
        // The first creator wins: 0016, 0039 and the boot custom SQL use
        // identical FTS settings but different whitespace/identifier quotes.
        for sql in [custom, chain.get(39).ok_or_else(resource_error)?.sql] {
            let start = sql.find("CREATE VIRTUAL TABLE IF NOT EXISTS agent_session_message_fts")
                .ok_or_else(resource_error)?;
            let (ddl, _) = sql[start..].split_once(';').ok_or_else(resource_error)?;
            fts.push(json!({"type":"table","name":"agent_session_message_fts",
                "tbl_name":"agent_session_message_fts","stored":0,
                "sql":ddl.replacen("IF NOT EXISTS ", "", 1)}));
        }
        let catalog = Self { chain, custom, triggers, allowed_triggers, objects, fts };
        if catalog.triggers.len() != 6 || catalog.applied(&db, false)? != catalog.chain.len() {
            return Err(resource_error());
        }
        Ok(catalog)
    }

    fn applied(&self, db: &Database, allow_earlier: bool) -> Result<usize> {
        // Do not select from a view, a virtual table or generated columns.
        if db.query("SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='__drizzle_migrations'
                     AND rootpage>0 AND sql GLOB 'CREATE TABLE *'", &[])?.len() != 1 {
            return Err(unsupported());
        }
        let columns = db.query("PRAGMA main.table_xinfo('__drizzle_migrations')", &[])?;
        if columns.iter().any(|c| c["hidden"] != 0)
            || !["hash", "created_at"].iter().all(|key| columns.iter().any(|c| c["name"] == *key)) {
            return Err(unsupported());
        }
        // Drizzle's SERIAL id is normally NULL. The restore gate orders by
        // created_at, comparing every entry, not just the newest timestamp.
        let rows = db.query("SELECT hash,created_at FROM main.__drizzle_migrations NOT INDEXED
                             ORDER BY created_at LIMIT ?", &[json!(self.chain.len()+1)])?;
        if rows.is_empty() || rows.len() > self.chain.len() {
            return Err(unsupported());
        }
        for (row, expected) in rows.iter().zip(&self.chain) {
            let time = row["created_at"].as_i64().or_else(|| row["created_at"].as_str()?.parse().ok());
            let hash = row["hash"].as_str().ok_or_else(unsupported)?;
            if time != Some(expected.created_at)
                || (hash != expected.hash && !(allow_earlier && expected.earlier_hashes.iter().any(|h| h == hash))) {
                return Err(unsupported());
            }
        }
        Ok(rows.len())
    }

    fn source(&self, main: &Blob, wal: Option<&Blob>) -> Result<(Database, usize)> {
        let db = Database::open_with_triggers(main, wal, &self.allowed_triggers)?;
        let count = self.applied(&db, true)?;
        if count > 42 && db.query(TRIGGERS, &[])?.iter().any(|t| !self.triggers.contains(t)) {
            return Err(unsupported());
        }
        Ok((db, count))
    }

    fn check_layout(&self, db: &Database, expected: &[Value]) -> Result<()> {
        // Custom FTS tables and their shadow rows are derived, not business
        // data. A raw Drizzle prefix need not yet have replayed custom.sql.
        let mut expected = expected.iter().filter(|row| !is_fts(row));
        db.each(OBJECTS, &[], |row| {
            let matches = if is_fts(&row) {
                self.fts.contains(&row)
            } else {
                expected.next() == Some(&row)
            };
            if !matches { return Err(unsupported()); }
            Ok(())
        })?;
        if expected.next().is_some() { return Err(unsupported()); }
        Ok(())
    }
}

fn catalog() -> Result<&'static Catalog> {
    static CATALOG: LazyLock<Result<Catalog>> = LazyLock::new(Catalog::load);
    CATALOG.as_ref().map_err(Clone::clone)
}

/// Number of applied migrations in the input (not the upgraded copy).
pub(crate) fn depth(main: &Blob, wal: Option<&Blob>) -> Result<u32, Error> {
    Ok(catalog()?.source(main, wal)?.1 as u32)
}

/// The frozen seed includes the upstream catalogs, defaults and bootstrap
/// markers, but no welcome topic, initial sessions or machine-local workspaces.
pub(crate) fn create() -> Result<Database, Error> {
    catalog()?;
    Ok(template()?)
}

// The bundled native SQLite (3.50) predates jsonb_each. In 0042 every
// object/array value goes through an explicit JSON function/operator before
// persistence, so json_each's text representation produces the same payloads.
// The applied hash is always that of the *original* upstream file.
fn replay(db: &Database, chain: &[Migration]) -> Result<()> {
    for migration in chain {
        if migration.tag.starts_with("0049_") {
            // 0049 walks descendants of every retired context with UNION ALL.
            // Reject cyclic ownership before it can recurse without a bound.
            check_context_forest(db)?;
        }
        if migration.tag.starts_with("0042_") {
            db.batch(&migration.sql.replace("jsonb_each(", "json_each("))?;
        } else {
            db.batch(migration.sql)?;
        }
        db.execute("INSERT INTO __drizzle_migrations(hash,created_at) VALUES(?,?)",
                   &[json!(migration.hash), migration.created_at.into()])?;
    }
    Ok(())
}

fn check_context_forest(db: &Database) -> Result<()> {
    let rows = db.query("WITH RECURSIVE rooted(id) AS (
            SELECT id FROM agent_session_context WHERE parent_context_id IS NULL
            UNION ALL
            SELECT c.id FROM rooted r JOIN agent_session_context c ON c.parent_context_id=r.id
        ) SELECT 1 WHERE (SELECT count(*) FROM rooted) != (SELECT count(*) FROM agent_session_context)", &[])?;
    if !rows.is_empty() { return Err(invalid()); }
    Ok(())
}

// Mirrors repairLegacyAgentSessionTrees.ts. Only partially linked trees are
// repaired here; untouched flat archives are handled separately by 0039.
fn repair_legacy_trees(db: &Database) -> Result<()> {
    let sessions = db.query("SELECT DISTINCT s.id,s.active_node_id
        FROM agent_session_message m JOIN agent_session s ON s.id=m.session_id
        LEFT JOIN agent_session_message p ON p.id=m.parent_id AND p.session_id=m.session_id
        WHERE (m.parent_id IS NOT NULL AND (m.role='root' OR p.id IS NULL OR m.id=p.id))
           OR (m.role!='root' AND m.parent_id IS NULL AND (s.active_node_id IS NOT NULL OR EXISTS (
                SELECT 1 FROM agent_session_message child
                WHERE child.session_id=s.id AND child.parent_id IS NOT NULL)))", &[])?;
    for session in sessions {
        let key = std::slice::from_ref(&session["id"]);
        let rows = db.query("SELECT id,role,parent_id,created_at FROM agent_session_message
            WHERE session_id=? ORDER BY created_at,id", key)?;
        let root = rows.iter().find(|m| m["role"] == "root");
        // As in the client, a missing structural root receives a UUIDv7.
        let generated;
        let root_id = if let Some(root) = root {
            root["id"].as_str().ok_or_else(invalid)?
        } else {
            generated = db.query(r#"WITH clock(ms) AS MATERIALIZED (
                    SELECT printf('%012x',CAST(unixepoch('subsec')*1000 AS INTEGER))
                ) INSERT INTO agent_session_message
                    (id,session_id,role,data,status,fts_rowid,created_at,updated_at)
                SELECT substr(ms,1,8)||'-'||substr(ms,9)||'-7'||substr(lower(hex(randomblob(2))),2)||'-'||
                       substr('89ab',1+(random() & 3),1)||substr(lower(hex(randomblob(2))),2)||'-'||lower(hex(randomblob(6))),
                       id,'root','{"parts":[]}','success',
                       (SELECT coalesce(max(fts_rowid),0)+1 FROM agent_session_message),created_at,updated_at
                FROM agent_session CROSS JOIN clock WHERE id=? RETURNING id"#, key)?;
            generated.first().and_then(|r| r["id"].as_str()).ok_or_else(invalid)?
        };
        let mut ids = HashSet::with_capacity(rows.len());
        let mut parents = HashSet::new();
        let mut flat = true;
        for row in &rows {
            let id = row["id"].as_str().ok_or_else(invalid)?;
            ids.insert(id);
            if row["role"] != "root" {
                if let Some(parent) = row["parent_id"].as_str() {
                    flat = false;
                    if parent != id { parents.insert(parent); }
                }
            }
        }
        // Unlinked turns predating the first root form a chronological
        // prefix. Do not move a node already anchoring a branch into it.
        let mut tip = root_id;
        let mut prefix = HashMap::new();
        for row in &rows {
            if row["role"] == "root" || !row["parent_id"].is_null() { continue; }
            let id = row["id"].as_str().ok_or_else(invalid)?;
            let earlier = root.is_some_and(|r| row["created_at"].as_i64() < r["created_at"].as_i64());
            if flat || (earlier && !parents.contains(id)) {
                prefix.insert(id, tip);
                tip = id;
            }
        }
        for row in &rows {
            let id = row["id"].as_str().ok_or_else(invalid)?;
            let old = row["parent_id"].as_str();
            let new = if row["role"] == "root" {
                None
            } else if old == Some(root_id) {
                Some(tip)
            } else if old.is_none_or(|p| p == id || !ids.contains(p)) {
                Some(prefix.get(id).copied().unwrap_or(root_id))
            } else {
                old
            };
            if old != new {
                db.execute("UPDATE agent_session_message SET parent_id=? WHERE id=?", &[json!(new), id.into()])?;
            }
        }
        if flat && session["active_node_id"] == root_id && tip != root_id {
            db.execute("UPDATE agent_session SET active_node_id=? WHERE id=?", &[tip.into(), session["id"].clone()])?;
        }
    }
    Ok(())
}

fn copy_rows(source: &Database, db: &Database, objects: &[Value]) -> Result<()> {
    for object in objects {
        if object["type"] != "table" || is_fts(object) { continue; }
        let table = object["name"].as_str().ok_or_else(resource_error)?;
        // Names come from our own replay. No source DDL, shadow indexes,
        // sqlite_stat tables, or migration rows cross this boundary.
        source.each(&format!("SELECT * FROM main.{} NOT INDEXED", quote_ident(table)), &[],
            |row| db.insert(table, &row))?;
    }
    // Raw Drizzle snapshots may predate the first custom trigger replay.
    // Keep all assigned keys stable and allocate only absent physical IDs.
    for table in ["message", "agent_session_message"] {
        db.batch(&format!("WITH missing AS MATERIALIZED (
            SELECT id, row_number() OVER (ORDER BY rowid) +
                (SELECT coalesce(max(fts_rowid),0) FROM {table}) AS n
            FROM {table} WHERE fts_rowid IS NULL
        ) UPDATE {table} SET fts_rowid=missing.n FROM missing WHERE {table}.id=missing.id"))?;
    }
    Ok(())
}

pub(crate) fn open(main: &Blob, wal: Option<&Blob>) -> Result<Database, Error> {
    let catalog = catalog()?;
    let (source, count) = catalog.source(main, wal)?;
    if count == catalog.chain.len() {
        catalog.check_layout(&source, &catalog.objects)?;
        source.verify()?;
        return Ok(source);
    }

    // Foreign keys must be disabled *outside* the transaction, otherwise
    // Drizzle's DROP/RENAME rebuilds cascade into unrelated child tables.
    // The working DB is discarded on any error, including a failed commit.
    let db = Database::create()?;
    db.batch("PRAGMA foreign_keys=OFF")?;
    db.transaction(|db| {
        db.batch(JOURNAL)?;
        let (prefix, pending) = catalog.chain.split_at(count);
        replay(db, prefix)?;
        let expected = db.query(OBJECTS, &[])?;
        catalog.check_layout(&source, &expected)?;
        source.verify()?;
        copy_rows(&source, db, &expected)?;
        if (33..=39).contains(&count) { repair_legacy_trees(db)?; }
        replay(db, pending)?;
        rebuild_search(db, catalog, true)
    })?;
    db.batch("PRAGMA foreign_keys=ON")?;
    verify_current(&db, catalog)?;
    Ok(db)
}

fn rebuild_search(db: &Database, catalog: &Catalog, upgraded: bool) -> Result<()> {
    // The agent trigger mirrors the materialized text, not the part rows.
    // Disarm it while replacing stale content on a freshly copied prefix.
    db.batch("DROP TRIGGER IF EXISTS agent_session_message_au;
        UPDATE agent_session_message AS m SET searchable_text=coalesce((
            SELECT group_concat(json_extract(p.payload,'$.text'),char(10) ORDER BY p.seq)
            FROM agent_session_message_part p WHERE p.message_id=m.id AND p.type='text'
              AND json_extract(p.payload,'$.type')='text' AND json_type(p.payload,'$.text')='text'
        ),'')")?;
    db.batch(catalog.custom)?;
    db.batch("INSERT INTO message_fts(message_fts) VALUES('rebuild');
              INSERT INTO agent_session_message_fts(agent_session_message_fts) VALUES('rebuild');")?;
    if upgraded {
        // Copied messages did not fire the trusted insert trigger. Populate
        // their text via the matching UPDATE OF data trigger, now that its
        // FTS delete has a corresponding pre-update index entry.
        db.batch("UPDATE message SET data=data")?;
    }
    db.batch("INSERT INTO message_fts(message_fts,rank) VALUES('integrity-check',1);
              INSERT INTO agent_session_message_fts(agent_session_message_fts,rank) VALUES('integrity-check',1);")
}

fn verify_current(db: &Database, catalog: &Catalog) -> Result<()> {
    if catalog.applied(db, false)? != catalog.chain.len() || db.query(TRIGGERS, &[])? != catalog.triggers {
        return Err(invalid());
    }
    catalog.check_layout(db, &catalog.objects)?;
    db.verify()
}

pub(crate) fn finish(db: Database) -> Result<Blob, Error> {
    let catalog = catalog()?;
    db.transaction(|db| rebuild_search(db, catalog, false))?;
    verify_current(&db, catalog)?;
    let image = db.finish()?;
    if image.read_at(18, 2)? != [1, 1] { return Err(invalid().into()); }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn historical(count: usize) -> Result<Database> {
        let catalog = catalog()?;
        let db = Database::create()?;
        db.batch("PRAGMA foreign_keys=OFF")?;
        db.transaction(|db| {
            db.batch(JOURNAL)?;
            replay(db, &catalog.chain[..count])
        })?;
        db.batch("PRAGMA foreign_keys=ON")?;
        Ok(db)
    }

    const WORKSPACE: &str = "INSERT INTO agent_workspace(id,name,path,order_key,created_at,updated_at)
        VALUES('ws','workspace','synthetic','a0',1,1)";

    #[test]
    fn pristine_seed_seals_without_sample_chats_or_sidecars() -> Result<(), Error> {
        let db = create()?;
        let seed = db.query("SELECT (SELECT count(*) FROM assistant) assistants,
            (SELECT count(*) FROM agent) agents, (SELECT count(*) FROM preference) preferences,
            (SELECT count(*) FROM user_provider) providers, (SELECT count(*) FROM user_model) models,
            (SELECT count(*) FROM app_state WHERE key='seedRunner:bootstrapCompleted') bootstrapped,
            (SELECT count(*) FROM topic) topics, (SELECT count(*) FROM agent_session) sessions,
            (SELECT count(*) FROM agent_workspace) workspaces", &[])?;
        assert_eq!(seed, [json!({"assistants":1,"agents":2,"preferences":356,"providers":72,
            "models":2,"bootstrapped":1,"topics":0,"sessions":0,"workspaces":0})]);
        db.batch("PRAGMA journal_mode=WAL")?;
        let image = finish(db)?;
        assert_eq!(image.read_at(18, 2)?, [1, 1]);
        assert_eq!(depth(&image, None)?, 52);
        let read = open(&image, None)?;
        assert_eq!(read.query(TRIGGERS, &[])?, catalog()?.triggers);
        assert!(read.batch("DELETE FROM preference").is_err());
        Ok(())
    }

    #[test]
    fn seal_indexes_ordered_text_only_and_refuses_unresolved_references() -> Result<(), Error> {
        let db = create()?;
        db.batch(WORKSPACE)?;
        db.batch(r#"INSERT INTO agent_session(id,name,workspace_id,order_key,active_node_id,last_activity_at,created_at,updated_at)
                VALUES('s','ordered','ws','a0','a',2,1,2);
            INSERT INTO agent_session_message(id,session_id,role,parent_id,data,status,searchable_text,created_at,updated_at) VALUES
                ('r','s','root',NULL,'{}','success','',1,1),
                ('a','s','assistant','r','{}','success','stale',2,2);
            INSERT INTO agent_session_message_part(id,message_id,session_id,seq,type,payload,created_at,updated_at) VALUES
                ('p3','a','s',3,'text','{"type":"text","text":"last"}',2,2),
                ('p1','a','s',1,'reasoning','{"type":"reasoning","text":"hidden"}',2,2),
                ('p0','a','s',0,'text','{"type":"text","text":"first"}',2,2),
                ('p2','a','s',2,'text','{"type":"text","text":""}',2,2)"#)?;
        let image = finish(db)?;
        let read = open(&image, None)?;
        assert_eq!(read.query("SELECT m.id,m.searchable_text FROM agent_session_message m
            JOIN agent_session_message_fts f ON f.rowid=m.fts_rowid WHERE agent_session_message_fts MATCH 'last'", &[])?,
            [json!({"id":"a","searchable_text":"first\n\nlast"})]);
        assert!(read.query("SELECT 1 FROM agent_session_message_fts WHERE agent_session_message_fts MATCH 'hidden OR stale'", &[])?.is_empty());

        let orphan = create()?;
        orphan.batch("PRAGMA foreign_keys=OFF;
            INSERT INTO topic(id,assistant_id,order_key,last_activity_at,created_at,updated_at)
            VALUES('t','absent','a0',1,1,1); PRAGMA foreign_keys=ON")?;
        assert_eq!(finish(orphan).unwrap_err().code, "database.foreign_key");
        Ok(())
    }

    #[test]
    fn earliest_prefix_keeps_children_and_recovers_flat_agent_history() -> Result<(), Error> {
        let db = historical(1)?;
        db.batch(WORKSPACE)?;
        db.batch(r#"INSERT INTO topic(id,active_node_id,order_key,created_at,updated_at)
                         VALUES('t','answer','a0',1,100);
            INSERT INTO message(id,parent_id,topic_id,role,data,status,created_at,updated_at) VALUES
                ('root',NULL,'t','root','{"parts":[]}','success',1,1),
                ('answer','root','t','assistant','{"parts":[{"type":"data-code","data":{"content":"original code"}}]}','success',2,42);
            INSERT INTO agent_session(id,name,workspace_id,order_key,created_at,updated_at)
                VALUES('s','flat','ws','a0',1,1);
            INSERT INTO agent_session_message(id,session_id,role,data,status,created_at,updated_at) VALUES
                ('u','s','user','{"parts":[{"type":"text","text":"Question"}]}','success',2,2),
                ('a','s','assistant','{"parts":[{"type":"text","text":"First"},{"type":"reasoning","text":"private"},{"type":"text","text":"Second"}]}','success',3,4)"#)?;
        let image = db.finish()?;
        let upgraded = open(&image, None)?;
        assert_eq!(depth(&image, None)?, 1);
        assert_eq!(upgraded.query("SELECT active_node_id,last_activity_at FROM topic", &[])?,
                   [json!({"active_node_id":"answer","last_activity_at":42})]);
        assert_eq!(upgraded.query("SELECT m.id FROM message m JOIN message_fts f ON f.rowid=m.fts_rowid
            WHERE message_fts MATCH 'original'", &[])?, [json!({"id":"answer"})]);
        assert_eq!(upgraded.query("SELECT active_node_id,last_activity_at,last_pos FROM agent_session", &[])?,
                   [json!({"active_node_id":"a","last_activity_at":4,"last_pos":4})]);
        assert_eq!(upgraded.query("SELECT m.parent_id,m.searchable_text,m.data FROM agent_session_message m
            JOIN agent_session_message_fts f ON f.rowid=m.fts_rowid WHERE agent_session_message_fts MATCH 'Second'", &[])?,
            [json!({"parent_id":"u","searchable_text":"First\nSecond","data":"{}"})]);
        assert!(upgraded.query("SELECT 1 FROM agent_session_message_fts WHERE agent_session_message_fts MATCH 'private'", &[])?.is_empty());
        assert_eq!(upgraded.query("SELECT count(*) AS parts FROM agent_session_message_part", &[])?,
                   [json!({"parts":4})]);
        assert_eq!(upgraded.query("SELECT root.role FROM agent_session_message root
            JOIN agent_session_message u ON u.parent_id=root.id WHERE u.id='u'", &[])?, [json!({"role":"root"})]);
        Ok(())
    }

    #[test]
    fn repairs_mixed_trees_before_0039_and_archives_large_outputs() -> Result<(), Error> {
        let db = historical(39)?;
        db.batch(catalog()?.custom)?;
        db.batch("DROP TRIGGER agent_session_message_ai; DROP TRIGGER agent_session_message_au")?;
        for trigger in legacy_triggers("= 'text'") {
            db.batch(trigger["sql"].as_str().unwrap())?;
        }
        db.batch(WORKSPACE)?;
        db.batch(r#"INSERT INTO agent_session(id,name,workspace_id,order_key,active_node_id,last_activity_at,created_at,updated_at)
                VALUES ('s','mixed','ws','a0','a',6,1,6), ('other','broken','ws','a1','missing',2,1,2);
            INSERT INTO agent_session_message(id,session_id,role,parent_id,data,status,created_at,updated_at) VALUES
                ('old','s','user',NULL,'{"parts":[]}','success',1,1),
                ('r','s','root',NULL,'{"parts":[]}','success',2,2),
                ('u','s','user','r','{"parts":[]}','success',3,3),
                ('broken','other','user','broken','{"parts":[]}','success',2,2)"#)?;
        let output = "z".repeat(33_000);
        let payload = json!({"parts":[{"type":"dynamic-tool","toolCallId":"call","state":"output-available","output":output}]});
        db.execute("INSERT INTO agent_session_message(id,session_id,role,parent_id,data,status,created_at,updated_at)
            VALUES('a','s','assistant','u',?,'success',6,6)", &[payload.to_string().into()])?;
        let upgraded = open(&db.finish()?, None)?;
        assert_eq!(upgraded.query("SELECT id,parent_id FROM agent_session_message WHERE session_id='s' ORDER BY created_at", &[])?,
            [json!({"id":"old","parent_id":"r"}),json!({"id":"r","parent_id":null}),
             json!({"id":"u","parent_id":"old"}),json!({"id":"a","parent_id":"u"})]);
        assert_eq!(upgraded.query("SELECT s.active_node_id,r.role FROM agent_session s
            JOIN agent_session_message m ON m.session_id=s.id AND m.id='broken'
            JOIN agent_session_message r ON r.id=m.parent_id", &[])?, [json!({"active_node_id":"broken","role":"root"})]);
        assert_eq!(upgraded.query("SELECT message_id,tool_call_id,part_id,json_extract(output,'$') AS body
            FROM agent_session_tool_output", &[])?,
            [json!({"message_id":"a","tool_call_id":"call","part_id":"","body":output})]);
        assert_eq!(upgraded.query("SELECT json_extract(payload,'$.output.$deferredToolResult.toolCallId') AS call
            FROM agent_session_message_part WHERE message_id='a'", &[])?, [json!({"call":"call"})]);
        Ok(())
    }

    #[test]
    fn known_0042_revisions_upgrade_without_reapplying_the_backfill() -> Result<(), Error> {
        let migration = &catalog()?.chain[42];
        assert_eq!(migration.earlier_hashes.len(), 2);
        for hash in &migration.earlier_hashes {
            let db = historical(50)?;
            db.execute("UPDATE __drizzle_migrations SET hash=? WHERE created_at=?",
                &[json!(hash), migration.created_at.into()])?;
            db.batch(r#"INSERT INTO user_provider(provider_id,name,order_key,created_at,updated_at)
                    VALUES('p','provider','a0',1,1);
                INSERT INTO user_model(id,provider_id,model_id,preset_model_id,order_key,created_at,updated_at)
                    VALUES('m','p','model','preset','a0',1,1);
                INSERT INTO assistant(id,name,emoji,model_id,settings,order_key,created_at,updated_at)
                    VALUES('as','assistant','','m','{"customParameters":[{"name":"opt","type":"boolean","value":false}],"other":7}','a0',1,1)"#)?;
            let image = db.finish()?;
            assert_eq!(depth(&image, None)?, 50);
            let upgraded = open(&image, None)?;
            assert_eq!(upgraded.query("SELECT settings FROM assistant", &[])?, [json!({"settings":r#"{"other":7}"#})]);
            assert_eq!(upgraded.query("SELECT json_type(custom_parameters,'$[0].value') AS kind FROM user_model", &[])?,
                [json!({"kind":"false"})]);
            assert_eq!(catalog()?.applied(&upgraded, false)?, 52);
        }
        Ok(())
    }

    #[test]
    fn refuses_empty_ahead_forked_or_false_prefix_and_untrusted_schema() -> Result<(), Error> {
        for sql in [
            "DELETE FROM __drizzle_migrations",
            "DROP TABLE __drizzle_migrations",
            "DELETE FROM __drizzle_migrations WHERE rowid=2",
            "DELETE FROM __drizzle_migrations WHERE rowid=52",
            "UPDATE __drizzle_migrations SET created_at=created_at+1 WHERE rowid=17",
            "UPDATE __drizzle_migrations SET hash='fork' WHERE rowid=43",
            "UPDATE __drizzle_migrations SET hash='fork' WHERE rowid=7",
            "INSERT INTO __drizzle_migrations(hash,created_at) VALUES('future',9999999999999)",
            "ALTER TABLE message DROP COLUMN compaction_summary",
            "DROP INDEX topic_updated_at_idx",
            "CREATE VIEW unexpected AS SELECT id FROM topic",
            "DROP TRIGGER message_ai; CREATE TRIGGER message_ai AFTER INSERT ON message BEGIN SELECT 1; END",
        ] {
            let db = create()?;
            db.batch(sql)?;
            assert!(open(&db.finish()?, None).is_err(), "accepted {sql}");
        }
        Ok(())
    }
}
