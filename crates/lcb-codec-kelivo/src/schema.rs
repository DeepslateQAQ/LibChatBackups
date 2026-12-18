//! Drift's frozen `fixed_sql` is the authority for both writing and reading.
//! Only the bundled statements run. Input DDL is inspected as text, never
//! replayed, even when the archive promises forward compatibility.

use super::{unsupported, Client};
use lcb_core::{Blob, Database, Diagnostic, Document, Error};
use lcb_storage::quote_ident;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{LazyLock, OnceLock};

fn latest(target: &str) -> Result<u32, Error> {
    match target {
        "kelivo" => Ok(Client::Kelivo.schema()),
        "cuplivo" => Ok(Client::Cuplivo.schema()),
        _ => Err(unsupported()),
    }
}

fn mismatch() -> Error {
    Error::new("input.invalid", "The database does not match the Drift schema")
}

fn missing_export() -> Error {
    Error::new("schema.invalid", "Missing or invalid bundled Drift export")
}

#[derive(Deserialize)]
struct Export {
    fixed_sql: Vec<FixedSql>,
}

#[derive(Deserialize)]
struct FixedSql {
    sql: Vec<Statement>,
}

#[derive(Deserialize)]
struct Statement {
    dialect: String,
    sql: String,
}

pub(crate) fn create(target: &str, version: u32) -> Result<Database, Error> {
    if !(1..=latest(target)?).contains(&version) || version == 4 {
        return Err(unsupported());
    }
    // 1–3 are byte-identical and vendored only once. Neither app shipped 4.
    let family = if version <= 3 { "kelivo" } else { target };
    let bytes = lcb_schemas::get(&format!("{family}/drift_{version}.json"))
        .ok_or_else(missing_export)?;
    let export: Export = serde_json::from_slice(bytes).map_err(|_| missing_export())?;
    let mut ddl = Vec::with_capacity(export.fixed_sql.len());
    for entry in export.fixed_sql {
        let mut sqlite = entry.sql.into_iter().filter(|s| s.dialect == "sqlite");
        let statement = sqlite.next().ok_or_else(missing_export)?;
        if statement.sql.trim().is_empty() || sqlite.next().is_some() {
            return Err(missing_export());
        }
        ddl.push(statement.sql);
    }
    if ddl.is_empty() {
        return Err(missing_export());
    }
    let db = Database::create()?;
    db.transaction(|tx| {
        for statement in &ddl {
            // The trigger bodies contain internal semicolons.
            tx.batch(statement)?;
        }
        tx.batch(&format!("PRAGMA user_version = {version}"))
    })?;
    Ok(db)
}

fn user_version(db: &Database) -> Result<u32, Error> {
    db.query("PRAGMA main.user_version", &[])?
        .first()
        .and_then(|row| row["user_version"].as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(unsupported)
}

fn definitions(db: &Database) -> Result<BTreeMap<String, Value>, Error> {
    // Implicit PK/UNIQUE indexes are covered by their CREATE TABLE statement.
    // GLOB, unlike LIKE, treats the underscore in sqlite_ literally.
    let rows = db.query(
        "SELECT type, name, tbl_name, sql FROM main.sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
        &[],
    )?;
    let mut objects = BTreeMap::new();
    for row in rows {
        let name = row["name"].as_str().ok_or_else(mismatch)?.to_owned();
        if objects.insert(name, row).is_some() {
            return Err(mismatch());
        }
    }
    Ok(objects)
}

fn column_info(db: &Database, table: &str) -> Result<Vec<Value>, Error> {
    // Use the pragma directly; an input can itself contain a table named
    // pragma_table_xinfo. Include hidden/generated columns in the comparison.
    let mut columns = db.query(&format!("PRAGMA main.table_xinfo({})", quote_ident(table)), &[])?;
    for col in &mut columns {
        if col["notnull"] == 0 && col["dflt_value"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("NULL")) {
            col["dflt_value"] = Value::Null;
        }
    }
    Ok(columns)
}

struct Catalog {
    objects: BTreeMap<String, Value>,
    tables: BTreeMap<String, Vec<Value>>,
    triggers: Vec<Value>,
}

// Let SQLite expand the bundled export itself, including FTS5's shadow tables.
// Cache only trusted metadata, never input names, open connections or files.
fn catalog(target: &str, version: u32) -> Result<&'static Catalog, Error> {
    static KELIVO: [OnceLock<Catalog>; 10] = [const { OnceLock::new() }; 10];
    static CUPLIVO: [OnceLock<Catalog>; 9] = [const { OnceLock::new() }; 9];
    let cell = match target {
        "kelivo" => KELIVO.get(version as usize),
        "cuplivo" if version <= 3 => KELIVO.get(version as usize),
        "cuplivo" => CUPLIVO.get(version as usize),
        _ => None,
    }
    .ok_or_else(unsupported)?;
    if let Some(result) = cell.get() {
        return Ok(result);
    }
    let db = create(target, version)?;
    let objects = definitions(&db)?;
    let triggers = objects.values().filter(|row| row["type"] == "trigger").cloned().collect();
    let mut tables = BTreeMap::new();
    for row in db.query("PRAGMA main.table_list", &[])? {
        let name = row["name"].as_str().ok_or_else(missing_export)?;
        if row["type"] == "table" && objects.contains_key(name) {
            tables.insert(name.to_owned(), column_info(&db, name)?);
        }
    }
    Ok(cell.get_or_init(|| Catalog { objects, tables, triggers }))
}

pub(crate) fn open(main: &Blob, wal: Option<&Blob>) -> Result<Database, Error> {
    // The same three GenUI triggers occur in every export since Drift 5.
    // Storage checks exact (name, owner, SQL) triples and leaves them disabled.
    let trusted = catalog("kelivo", Client::Kelivo.schema())?;
    Ok(Database::open_with_triggers(main, wal, &trusted.triggers)?)
}

/// Both profiles have the same application tables. Restrict iteration to
/// known ones actually present; never expose FTS or forward extension rows.
pub(crate) fn tables(db: &Database) -> Result<Vec<String>, Error> {
    let known = &catalog("kelivo", Client::Kelivo.schema())?.tables;
    let rows = db.query("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name", &[])?;
    let mut names = Vec::with_capacity(known.len());
    for mut row in rows {
        if let Value::String(name) = row["name"].take() {
            if known.contains_key(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

/// Called on a validated source or freshly created destination. The profile
/// matters even with identical table names: Drift 8 lacks media usage fields.
/// A forward database may be structurally older than its declared version;
/// pick the highest known schema whose columns are a prefix of the actual
/// table so appended migration columns remain projectable.
pub(crate) fn columns(db: &Database, table: &str, target: &str) -> Result<Vec<String>, Error> {
    let hinted = user_version(db)?.min(latest(target)?);
    let actual: Vec<String> = column_info(db, table)?.into_iter().map(|field| {
        field["name"].as_str().map(str::to_owned).ok_or_else(missing_export)
    }).collect::<Result<_, _>>()?;
    for version in (1..=hinted).rev() {
        if version == 4 { continue; }
        let Ok(known) = catalog(target, version) else { continue };
        let Some(fields) = known.tables.get(table) else { continue };
        let expected: Vec<String> = fields.iter().map(|field| {
            field["name"].as_str().map(str::to_owned).ok_or_else(missing_export)
        }).collect::<Result<_, _>>()?;
        if actual.starts_with(&expected) {
            return Ok(expected);
        }
    }
    let known = catalog(target, hinted)?;
    let Some(fields) = known.tables.get(table) else { return Ok(Vec::new()) };
    fields.iter().map(|field| {
        field["name"].as_str().map(str::to_owned).ok_or_else(missing_export)
    }).collect()
}

// Fresh and ALTER-migrated Drift tables can differ in whitespace and double
// quoting. Compare complete definitions, including CHECKs, deferrability,
// partial-index predicates, collations and sort direction. Never fold a literal
// or mistake commas/parentheses in a literal for column boundaries.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)'(?:''|[^'])*'|"(?:""|[^"])*"|`(?:``|[^`])*`|\[[^\]]*\]|--[^\n]*|/\*.*?\*/|[A-Za-z_0-9$]+|\S"#)
        .expect("valid Drift SQL token expression")
});

fn same_token(left: &str, right: &str) -> bool {
    fn unquote(token: &str) -> &str {
        token.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(token)
    }
    if left == right {
        return true;
    }
    if left.starts_with('\'') || right.starts_with('\'') {
        return false;
    }
    // The exports use lowercase identifiers and uppercase SQL keywords.
    // Never treat a quoted numeric constant or keyword as equivalent.
    if left.starts_with('"') != right.starts_with('"')
        && !unquote(left).as_bytes().first().is_some_and(u8::is_ascii_lowercase)
    {
        return false;
    }
    unquote(left).eq_ignore_ascii_case(unquote(right))
}

// SQLite puts ADD COLUMN definitions after the existing columns but before
// any table-level constraints. Remove just that span for a forward comparison.
fn appended_span(sql: &str, known: usize, added: usize) -> Option<Range<usize>> {
    let mut depth = 0usize;
    let mut ordinal = 1;
    let mut start = None;
    for token in TOKENS.find_iter(sql) {
        match token.as_str() {
            "(" => depth += 1,
            "," | ")" if depth == 1 => {
                if ordinal == known {
                    start = Some(token.start());
                }
                if ordinal == known + added {
                    let start = start?;
                    return Some(start..token.start());
                }
                if token.as_str() == ")" {
                    return None;
                }
                ordinal += 1;
            }
            ")" => depth = depth.checked_sub(1)?,
            _ => (),
        }
    }
    None
}

fn same_definition(expected: &str, actual: &str, omit: Range<usize>) -> bool {
    let mut input = TOKENS.find_iter(actual).filter(|m| !omit.contains(&m.start()))
        .map(|m| m.as_str()).peekable();
    let mut after_type = false;
    for token in TOKENS.find_iter(expected).map(|m| m.as_str()) {
        // Drift emits e.g. TEXT NULL. An ADD COLUMN migration can leave
        // NULL implicit or supply DEFAULT NULL. Only consume these tokens
        // after a nullable type in the export, never in a CHECK or index.
        if after_type && token == "NULL" {
            input.next_if(|s| s.eq_ignore_ascii_case("NULL"));
            if input.next_if(|s| s.eq_ignore_ascii_case("DEFAULT")).is_some()
                && input.next_if(|s| s.eq_ignore_ascii_case("NULL")).is_none()
            {
                return false;
            }
        } else if !input.next().is_some_and(|m| same_token(token, m)) {
            return false;
        }
        after_type = matches!(token, "TEXT" | "INTEGER" | "REAL" | "BLOB") && expected.starts_with("CREATE TABLE ");
    }
    input.next().is_none()
}

fn check_objects(db: &Database, known: &Catalog, forward: bool) -> Result<Vec<Diagnostic>, Error> {
    let mut actual = definitions(db)?;
    let mut diagnostics = Vec::new();
    for (name, expected) in &known.objects {
        let row = actual.remove(name).ok_or_else(mismatch)?;
        if row["type"] != expected["type"] || row["tbl_name"] != expected["tbl_name"] {
            return Err(mismatch());
        }
        if row["sql"] == expected["sql"] {
            continue;
        }
        // Triggers are an exact allowlist even on a connection under construction.
        if row["type"] == "trigger" {
            return Err(mismatch());
        }
        let sql = row["sql"].as_str().ok_or_else(mismatch)?;
        let mut omit = 0..0;
        if let Some(columns) = known.tables.get(name) {
            if !sql.starts_with("CREATE TABLE ") {
                return Err(mismatch());
            }
            let found = column_info(db, name)?;
            if !found.starts_with(columns) || (!forward && found.len() != columns.len()) {
                return Err(mismatch());
            }
            let extra = &found[columns.len()..];
            if !extra.is_empty() {
                omit = appended_span(sql, columns.len(), extra.len()).ok_or_else(mismatch)?;
                for field in extra {
                    let field = field["name"].as_str().ok_or_else(mismatch)?;
                    diagnostics.push(Diagnostic::loss(
                        "forward_extensions_dropped", "schema", "An unknown Drift column was not imported.",
                    ).at("table", &format!("{name}\0{field}"), "column"));
                }
            }
        }
        if !same_definition(expected["sql"].as_str().ok_or_else(missing_export)?, sql, omit) {
            return Err(mismatch());
        }
    }
    for (name, row) in actual {
        if !forward {
            return Err(mismatch());
        }
        if row["type"] == "index" {
            continue; // Derived indexes have no independent records.
        }
        // Never open an unknown virtual module or read from an input view.
        if row["type"] != "table" || !row["sql"].as_str().is_some_and(|sql| sql.starts_with("CREATE TABLE ")) {
            return Err(mismatch());
        }
        diagnostics.push(Diagnostic::loss(
            "forward_extensions_dropped", "schema", "An unknown Drift table was not imported.",
        ).at("table", &name, "table"));
        let count = db.query(&format!("SELECT count(*) AS n FROM main.{}", quote_ident(&name)), &[])?;
        let n = count.first().and_then(|row| row["n"].as_u64()).ok_or_else(mismatch)?;
        if n != 0 {
            diagnostics.push(Diagnostic::loss(
                "forward_rows_dropped", "schema", "Rows in an unknown Drift table were not imported.",
            ).at("table", &name, "rows").counted(usize::try_from(n).map_err(|_| mismatch())?));
        }
    }
    Ok(diagnostics)
}

/// Return the actual user_version for the separate manifest cross-check.
/// Zero minimum means undeclared, never consent to read a newer schema.
pub(crate) fn validate(
    db: &Database,
    target: &str,
    minimum: u32,
    doc: &mut Document,
) -> Result<u32, Error> {
    let version = user_version(db)?;
    let current = latest(target)?;
    let forward = version > current;
    if version == 0 || version == 4 || minimum > version || (forward && !(1..=current).contains(&minimum)) {
        return Err(unsupported());
    }
    let diagnostics = if forward {
        // A newer database may be based on any supported schema reachable via
        // the manifest's minimum readable version. Pick the highest known
        // schema that structurally matches; unknown tables and appended
        // columns are reported and projected out.
        let mut found = None;
        for candidate in (minimum..=current).rev() {
            if candidate == 4 { continue; }
            let Ok(known) = catalog(target, candidate) else { continue };
            match check_objects(db, known, true) {
                Ok(diagnostics) => { found = Some(diagnostics); break; }
                Err(error) if error.code == "input.invalid" => continue,
                Err(error) => return Err(error),
            }
        }
        let Some(diagnostics) = found else { return Err(unsupported()); };
        doc.diagnostics.push(Diagnostic::info(
            "forward_schema", "schema", "A newer Drift schema was read using its declared compatibility.",
        ));
        diagnostics
    } else {
        let known = catalog(target, version)?;
        check_objects(db, known, false)?
    };
    doc.diagnostics.extend(diagnostics);
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcb_core::{Input, Severity};
    use std::path::Path;

    #[test]
    fn every_published_schema_reopens_with_its_own_objects() -> Result<(), Error> {
        for target in ["kelivo", "cuplivo"] {
            for version in (1..=3).chain(5..=latest(target)?) {
                let image = create(target, version)?.finish()?;
                let db = open(&image, None)?;
                let mut doc = Document::new(target);
                assert_eq!(validate(&db, target, 0, &mut doc)?, version);
                assert!(doc.diagnostics.is_empty());
                db.verify()?;
                let names = tables(&db)?;
                let has = |name| names.iter().any(|n| n == name);
                assert!(has("message_rows"));
                assert_eq!(has("extension_entity_rows"), version >= 3);
                assert_eq!(has("gen_ui_surface_state_rows"), version >= 5);
                assert_eq!(has("generation_item_rows"), version >= 6);
                assert_eq!(has("usage_event_rows"), version >= 8);
                assert!(names.iter().all(|n| !n.starts_with("gen_ui_surface_search") && !n.starts_with("sqlite_")));
                let objects = definitions(&db)?;
                assert_eq!(objects.contains_key("idx_timeline_generation_target"), version >= 7);
                assert_eq!(objects.contains_key("idx_usage_media_request"), version >= 9);
                assert_eq!(objects.values().filter(|o| o["type"] == "trigger").count(), if version >= 5 { 3 } else { 0 });
            }
        }
        Ok(())
    }

    #[test]
    fn independently_built_historical_archives_match() -> Result<(), Error> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/historical");
        for (target, versions) in [
            ("kelivo", &[1, 2, 3, 5, 6, 7, 8][..]),
            ("cuplivo", &[3, 5, 6, 7][..]),
        ] {
            for &version in versions {
                let input = Input::Path(root.join(format!("{target}-drift{version}.zip")));
                let files = input.members()?;
                let db = open(&files[crate::DATABASE], None)?;
                assert_eq!(validate(&db, target, 0, &mut Document::new(target))?, version);
            }
        }
        Ok(())
    }

    #[test]
    fn generated_search_is_live_only_in_new_databases() -> Result<(), Error> {
        let db = create("kelivo", 5)?;
        db.batch("INSERT INTO conversation_rows(id,title,created_at,updated_at) VALUES ('c','title',1,1);
                  INSERT INTO message_rows(id,conversation_id,role,timestamp,message_order) VALUES ('m','c','user',1,0);
                  INSERT INTO gen_ui_surface_state_rows(revision_id,surface_key,source_hash,search_text,updated_at)
                      VALUES ('m','s','h','before',1);
                  UPDATE gen_ui_surface_state_rows SET search_text='after';")?;
        assert_eq!(db.query("SELECT search_text FROM gen_ui_surface_search", &[])?[0]["search_text"], "after");
        db.batch("DELETE FROM message_rows")?;
        assert!(db.query("SELECT search_text FROM gen_ui_surface_search", &[])?.is_empty());
        db.batch("DROP TRIGGER gen_ui_state_search_insert;
                  CREATE TRIGGER gen_ui_state_search_insert AFTER INSERT ON gen_ui_surface_state_rows
                  BEGIN SELECT 1; END;")?;
        let image = db.finish()?;
        let error = open(&image, None).err().expect("changed trigger must fail before use");
        assert_eq!(error.code, "database.trigger");
        Ok(())
    }

    #[test]
    fn a_real_add_column_migration_matches_the_frozen_export() -> Result<(), Error> {
        let db = create("kelivo", 1)?;
        db.batch("ALTER TABLE conversation_rows ADD COLUMN chat_model_provider TEXT NULL;
                  ALTER TABLE conversation_rows ADD COLUMN chat_model_id TEXT NULL;
                  PRAGMA user_version=2;")?;
        assert_eq!(validate(&db, "kelivo", 2, &mut Document::new("kelivo"))?, 2);
        Ok(())
    }

    #[test]
    fn nullable_migrations_preserve_constraints_and_literal_defaults() -> Result<(), Error> {
        for (declaration, accepted) in [
            ("TEXT", true), ("TEXT DEFAULT NULL", true), ("TEXT NULL DEFAULT null", true),
            ("TEXT DEFAULT 'NULL'", false), ("TEXT NOT NULL", false),
            ("TEXT DEFAULT NULL CHECK(length(chat_model_id) > 0)", false),
        ] {
            let db = create("kelivo", 1)?;
            db.batch(&format!("ALTER TABLE conversation_rows ADD COLUMN chat_model_provider TEXT NULL;
                               ALTER TABLE conversation_rows ADD COLUMN chat_model_id {declaration};
                               PRAGMA user_version=2;"))?;
            let result = validate(&db, "kelivo", 2, &mut Document::new("kelivo"));
            assert_eq!(result.is_ok(), accepted, "{declaration}");
        }
        Ok(())
    }

    #[test]
    fn known_versions_reject_schema_substitutions() -> Result<(), Error> {
        for mutation in [
            "DROP TABLE preference_rows",
            "ALTER TABLE message_rows ADD COLUMN other TEXT",
            "CREATE TABLE other(id TEXT)",
            "CREATE VIEW other AS SELECT 1",
            "DROP TRIGGER gen_ui_state_search_update",
            "DROP INDEX idx_usage_media_request; CREATE INDEX idx_usage_media_request ON usage_event_rows(media_request_id)",
            "DROP INDEX idx_message_rows_streaming; CREATE INDEX idx_message_rows_streaming ON message_rows(id) WHERE is_streaming = 0",
            "DROP TABLE preference_rows; CREATE TABLE preference_rows(key TEXT NOT NULL, value TEXT, updated_at INTEGER NOT NULL, PRIMARY KEY(key))",
            "DROP TABLE assistant_rows; CREATE TABLE assistant_rows(id TEXT NOT NULL, sort_order INTEGER NOT NULL CHECK(sort_order > 0), payload TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(id))",
            "DROP TABLE asset_reference_dirty_rows; CREATE TABLE asset_reference_dirty_rows(revision_id TEXT NOT NULL REFERENCES message_rows(id), PRIMARY KEY(revision_id))",
        ] {
            let db = create("kelivo", 9)?;
            db.batch(mutation)?;
            let mut doc = Document::new("kelivo");
            assert!(validate(&db, "kelivo", 2, &mut doc).is_err(), "{mutation}");
            assert!(doc.diagnostics.is_empty());
        }
        Ok(())
    }

    #[test]
    fn unpublished_or_incompatible_versions_fail_closed() -> Result<(), Error> {
        for (target, version) in [("kelivo", 0), ("kelivo", 4), ("cuplivo", 4), ("cuplivo", 9), ("kelivo", 10)] {
            assert!(create(target, version).is_err());
        }
        let db = create("kelivo", 9)?;
        let mut doc = Document::new("kelivo");
        for (version, minimum) in [(0, 0), (4, 2), (10, 0), (10, 10)] {
            db.batch(&format!("PRAGMA user_version={version}"))?;
            assert_eq!(validate(&db, "kelivo", minimum, &mut doc).unwrap_err().code, "format.unsupported_version");
        }
        db.batch("ALTER TABLE conversation_rows ADD COLUMN extra TEXT; DROP INDEX idx_messages_group")?;
        assert_eq!(validate(&db, "kelivo", 2, &mut doc).unwrap_err().code, "format.unsupported_version");
        assert!(doc.diagnostics.is_empty());
        Ok(())
    }

    #[test]
    fn declared_extensions_are_counted_redacted_and_projected_out() -> Result<(), Error> {
        let db = create("kelivo", 9)?;
        db.batch(r#"PRAGMA user_version=10;
                    CREATE TABLE "private""table"(id INTEGER);
                    INSERT INTO "private""table" VALUES (1),(2);
                    CREATE TABLE private_empty(id TEXT);
                    ALTER TABLE conversation_rows ADD COLUMN private_a TEXT DEFAULT '(),';
                    ALTER TABLE conversation_rows ADD COLUMN private_b INTEGER CHECK(private_b IN (0,1));
                    ALTER TABLE usage_event_rows ADD COLUMN private_c BLOB;
                    CREATE INDEX private_idx ON conversation_rows(private_b);"#)?;
        let db = open(&db.finish()?, None)?;
        let mut doc = Document::new("kelivo");
        assert_eq!(validate(&db, "kelivo", 9, &mut doc)?, 10);
        let losses = |code| doc.diagnostics.iter().filter(|d| d.code == code && d.severity == Severity::Loss).map(|d| d.count).sum::<usize>();
        assert_eq!(losses("forward_extensions_dropped"), 5);
        assert_eq!(losses("forward_rows_dropped"), 2);
        assert!(!serde_json::to_string(&doc.diagnostics)?.contains("private"));
        assert!(tables(&db)?.iter().all(|name| !name.starts_with("private")));
        assert!(columns(&db, "conversation_rows", "kelivo")?.iter().all(|name| !name.starts_with("private")));
        assert_eq!(user_version(&db)?, 10);
        Ok(())
    }

    #[test]
    fn forward_compatibility_uses_the_selected_client_profile() -> Result<(), Error> {
        let db = create("kelivo", 9)?;
        let mut doc = Document::new("cuplivo");
        assert!(validate(&db, "cuplivo", 9, &mut doc).is_err());
        assert_eq!(validate(&db, "cuplivo", 8, &mut doc)?, 9);
        assert_eq!(doc.diagnostics.iter().filter(|d| d.code == "forward_extensions_dropped").count(), 5);
        assert!(!columns(&db, "usage_event_rows", "cuplivo")?.iter().any(|c| c == "media_request_id"));
        assert!(columns(&db, "usage_event_rows", "kelivo")?.iter().any(|c| c == "media_request_id"));
        Ok(())
    }
}
