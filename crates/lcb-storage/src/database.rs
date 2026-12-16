//! Native SQLite connections never see paths or sidecars supplied by a backup.
//! Only newly created databases and snapshots from trusted schemas are writable.

use crate::{wal::stage_database, Blob, StorageError};
use rusqlite::{
    config::DbConfig,
    hooks::{AuthAction, AuthContext, Authorization},
    types::{Null, ToSqlOutput, ValueRef},
    Connection, ErrorCode, OpenFlags, Statement,
};
use serde_json::{Map, Number, Value};
use tempfile::{NamedTempFile, TempDir, TempPath};

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        // SQLite errors can contain SQL, paths, schema names, and row values.
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Self::new("database.invalid", "Invalid SQLite database")
            }
            Some(ErrorCode::ConstraintViolation) => {
                Self::new("database.constraint", "SQLite constraint violation")
            }
            Some(ErrorCode::ReadOnly | ErrorCode::AuthorizationForStatementDenied) => read_only(),
            Some(ErrorCode::CannotOpen | ErrorCode::DiskFull | ErrorCode::SystemIoFailure) => {
                Self::new("storage.unavailable", "SQLite storage unavailable")
            }
            _ => Self::new("database.sqlite", "SQLite operation failed"),
        }
    }
}

fn read_only() -> StorageError {
    StorageError::new("database.read_only", "Operation denied on a source database")
}

fn invalid_value() -> StorageError {
    StorageError::new("database.value", "Invalid SQLite value")
}

/// Quote a single SQLite identifier, not a dotted path or a string literal.
pub fn quote_ident(name: &str) -> String {
    let mut result = String::with_capacity(name.len() + 2);
    push_ident(&mut result, name);
    result
}

fn push_ident(sql: &mut String, name: &str) {
    sql.push('"');
    for ch in name.chars() {
        if ch == '"' {
            sql.push('"');
        }
        sql.push(ch);
    }
    sql.push('"');
}

fn parameter(value: &Value) -> Result<ToSqlOutput<'_>, StorageError> {
    Ok(match value {
        Value::Null => Null.into(),
        Value::Bool(b) => (*b).into(),
        Value::Number(n) if n.is_f64() => n.as_f64().ok_or_else(invalid_value)?.into(),
        // Reject out-of-range unsigned integers instead of rounding through f64.
        Value::Number(n) => n.as_i64().ok_or_else(invalid_value)?.into(),
        Value::String(s) => s.as_str().into(),
        Value::Object(obj) if obj.len() == 1 => {
            let bytes = obj.get("$blob").and_then(Value::as_array).ok_or_else(invalid_value)?;
            let mut data = Vec::with_capacity(bytes.len());
            for byte in bytes {
                data.push(byte.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or_else(invalid_value)?);
            }
            data.into()
        }
        _ => return Err(invalid_value()),
    })
}

fn bind<'a>(
    stmt: &mut Statement<'_>,
    args: impl ExactSizeIterator<Item = &'a Value>,
) -> Result<(), StorageError> {
    if stmt.parameter_count() != args.len() {
        return Err(StorageError::new("database.parameters", "Wrong SQL parameter count"));
    }
    for (i, value) in args.enumerate() {
        stmt.raw_bind_parameter(i + 1, parameter(value)?)?;
    }
    Ok(())
}

fn json_value(value: ValueRef<'_>) -> Result<Value, StorageError> {
    Ok(match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => i.into(),
        ValueRef::Real(f) => Value::Number(Number::from_f64(f).ok_or_else(invalid_value)?),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).map_err(|_| invalid_value())?.into(),
        ValueRef::Blob(bytes) => serde_json::json!({"$blob": bytes}),
    })
}

fn authorize_source(context: AuthContext<'_>) -> Authorization {
    use AuthAction::*;
    use Authorization::{Allow, Deny};
    match context.action {
        Select | Read { .. } | Recursive => Allow,
        Function { function_name } => {
            if ["load_extension", "fts3_tokenizer", "readfile", "writefile"]
                .iter()
                .any(|name| function_name.eq_ignore_ascii_case(name))
            {
                Deny
            } else {
                Allow
            }
        }
        Pragma { pragma_name, pragma_value } => {
            // Only inspection pragmas take arguments. In particular, a caller
            // cannot unset query_only or re-enable trusted_schema via query().
            match pragma_name.to_ascii_lowercase().as_str() {
                "table_info" | "table_xinfo" | "table_list" | "index_list" | "index_info"
                | "index_xinfo" | "foreign_key_list" | "foreign_key_check" | "integrity_check"
                | "quick_check" => Allow,
                "user_version" | "application_id" | "schema_version" | "data_version"
                | "page_size" | "page_count" | "journal_mode" | "encoding" | "foreign_keys"
                | "query_only" | "trusted_schema" | "compile_options" if pragma_value.is_none() => Allow,
                _ => Deny,
            }
        }
        // SQLite declares the columns of eponymous PRAGMA tables and FTS
        // virtual tables via sqlite_master. The schema itself is read-only.
        Update { table_name: "sqlite_master", .. } => Allow,
        _ => Deny,
    }
}

/// An isolated source or a writable database under construction. Drop the
/// connection before its file and its directory (including any sidecars).
pub struct Database {
    conn: Connection,
    path: TempPath,
    directory: TempDir,
    source: bool,
}

impl Database {
    /// Open an untrusted snapshot. No triggers are accepted by default.
    pub fn open(main: &Blob, wal: Option<&Blob>) -> Result<Self, StorageError> {
        Self::open_with_triggers(main, wal, &[])
    }

    /// `allowed` must be the `name,tbl_name,sql` rows of triggers from a
    /// trusted schema, never a list derived from the input. Even exact matches
    /// stay disabled; they are only executed in a trusted output template.
    pub fn open_with_triggers(
        main: &Blob,
        wal: Option<&Blob>,
        allowed: &[Value],
    ) -> Result<Self, StorageError> {
        let db = Self::staged(Some(main), wal, true)?;
        db.validate_schema(allowed)?;
        db.conn.authorizer(Some(authorize_source));
        Ok(db)
    }

    pub fn create() -> Result<Self, StorageError> {
        Self::staged(None, None, false)
    }

    /// Copy a known, trusted schema snapshot. Never pass a backup here: the
    /// template's views and triggers are active on the private writable copy.
    pub fn from_template(template: &Blob) -> Result<Self, StorageError> {
        Self::staged(Some(template), None, false)
    }

    fn staged(main: Option<&Blob>, wal: Option<&Blob>, source: bool) -> Result<Self, StorageError> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("lcb-db-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        let mut file = NamedTempFile::new_in(directory.path())?;
        if let Some(main) = main {
            stage_database(main, wal, file.as_file_mut())?;
        }
        let path = file.into_temp_path();
        let mode = if source {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let conn = Connection::open_with_flags(
            &path,
            mode | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, !source)?;
        if source {
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, false)?;
            conn.execute_batch("PRAGMA query_only=ON; PRAGMA cell_size_check=ON; PRAGMA mmap_size=0;")?;
        }
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        Ok(Self { conn, path, directory, source })
    }

    fn validate_schema(&self, allowed: &[Value]) -> Result<(), StorageError> {
        // Check schema text before asking rusqlite for column names (which
        // require UTF-8). Avoid loading virtual tables here: some RikkaHub
        // sources use an application-specific FTS tokenizer.
        let mut stmt = self.conn.prepare("SELECT type,name,tbl_name,sql FROM main.sqlite_schema")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let text = |i: usize| -> Result<&str, StorageError> {
                let value = row.get_ref(i)?.as_str().map_err(|_| invalid_value())?;
                if value.contains('\0') {
                    return Err(invalid_value());
                }
                Ok(value)
            };
            let kind = text(0)?;
            let name = text(1)?;
            let table = text(2)?;
            if kind == "index" && row.get_ref(3)? == ValueRef::Null {
                continue; // An implicit UNIQUE or PRIMARY KEY index.
            }
            let sql = text(3)?;
            if kind.eq_ignore_ascii_case("trigger") && !allowed.iter().any(|known| {
                known["name"] == name && known["tbl_name"] == table && known["sql"] == sql
            }) {
                return Err(StorageError::new("database.trigger", "Unrecognized SQLite trigger"));
            }
        }
        Ok(())
    }

    pub fn query(&self, sql: &str, args: &[Value]) -> Result<Vec<Value>, StorageError> {
        let mut result = Vec::new();
        self.each(sql, args, |row| {
            result.push(row);
            Ok(())
        })?;
        Ok(result)
    }

    /// Visit rows in SQLite order, stopping immediately on visitor error.
    pub fn each(
        &self,
        sql: &str,
        args: &[Value],
        mut visit: impl FnMut(Value) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let mut stmt = self.conn.prepare(sql)?;
        bind(&mut stmt, args.iter())?;
        let mut rows = stmt.raw_query();
        while let Some(row) = rows.next()? {
            let columns = row.as_ref();
            let mut object = Map::with_capacity(columns.column_count());
            for i in 0..columns.column_count() {
                let name = columns.column_name(i)?;
                if object.insert(name.to_owned(), json_value(row.get_ref(i)?)?).is_some() {
                    return Err(StorageError::new("database.columns", "Duplicate SQL result column"));
                }
            }
            visit(Value::Object(object))?;
        }
        Ok(())
    }

    fn writable(&self) -> Result<(), StorageError> {
        if self.source {
            Err(read_only())
        } else {
            Ok(())
        }
    }

    pub fn execute(&self, sql: &str, args: &[Value]) -> Result<usize, StorageError> {
        self.execute_bound(sql, args.iter())
    }

    fn execute_bound<'a>(
        &self,
        sql: &str,
        args: impl ExactSizeIterator<Item = &'a Value>,
    ) -> Result<usize, StorageError> {
        self.writable()?;
        let mut stmt = self.conn.prepare_cached(sql)?;
        bind(&mut stmt, args)?;
        Ok(stmt.raw_execute()?)
    }

    pub fn batch(&self, sql: &str) -> Result<(), StorageError> {
        self.writable()?;
        Ok(self.conn.execute_batch(sql)?)
    }

    pub fn transaction<T>(
        &self,
        f: impl FnOnce(&Self) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.writable()?;
        let tx = self.conn.unchecked_transaction()?;
        let result = f(self)?; // The guard rolls back on error or unwind.
        tx.commit()?;
        Ok(result)
    }

    /// Bind every supplied field. Missing fields retain their SQLite defaults.
    pub fn insert(&self, table: &str, row: &Value) -> Result<(), StorageError> {
        let fields = row.as_object().ok_or_else(invalid_value)?;
        if table.contains('\0') || fields.keys().any(|name| name.contains('\0')) {
            return Err(invalid_value());
        }
        let mut sql = String::from("INSERT INTO ");
        push_ident(&mut sql, table);
        if fields.is_empty() {
            sql.push_str(" DEFAULT VALUES");
        } else {
            sql.push('(');
            for (i, field) in fields.keys().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                push_ident(&mut sql, field);
            }
            sql.push_str(") VALUES(?");
            for _ in 1..fields.len() {
                sql.push_str(",?");
            }
            sql.push(')');
        }
        self.execute_bound(&sql, fields.values())?;
        Ok(())
    }

    /// Check both physical integrity and referential integrity, including
    /// foreign keys populated with enforcement temporarily disabled.
    pub fn verify(&self) -> Result<(), StorageError> {
        let ok = self.conn.query_one("PRAGMA main.integrity_check(1)", [], |row| {
            Ok(row.get_ref(0)? == ValueRef::Text(b"ok"))
        })?;
        if !ok {
            return Err(StorageError::new("database.integrity", "SQLite integrity check failed"));
        }
        if self.conn.prepare("PRAGMA main.foreign_key_check")?.exists([])? {
            return Err(StorageError::new("database.foreign_key", "SQLite foreign key check failed"));
        }
        Ok(())
    }

    /// Close the connection and transfer the sealed main file to a Blob.
    /// Switching out of WAL mode checkpoints all committed data before close.
    pub fn finish(self) -> Result<Blob, StorageError> {
        self.writable()?;
        if !self.conn.is_autocommit() {
            return Err(StorageError::new("database.transaction", "Unfinished SQLite transaction"));
        }
        self.conn.flush_prepared_statement_cache();
        let sealed = self.conn.query_one("PRAGMA main.journal_mode=DELETE", [], |row| {
            Ok(row.get_ref(0)? == ValueRef::Text(b"delete"))
        })?;
        if !sealed {
            return Err(StorageError::new("database.seal", "Could not seal SQLite database"));
        }
        if self.path.metadata()?.len() == 0 {
            // A freshly created database has no header until its first write.
            self.conn.execute_batch("PRAGMA user_version=0")?;
        }
        self.conn.close().map_err(|(_, error)| error)?;
        Blob::from_staged_file(self.path, self.directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    const TRIGGERS: &str = "SELECT name,tbl_name,sql FROM main.sqlite_schema WHERE type='trigger'";

    #[test]
    fn parameters_preserve_storage_classes_and_quote_identifiers() -> Result<(), StorageError> {
        let db = Database::create()?;
        let table = "t\"; DROP TABLE x; --";
        let name = quote_ident(table);
        db.batch(&format!("CREATE TABLE {name}(\"a\"\"b\", flag, i, r, s, b, empty)"))?;
        let mut row = json!({
            "a\"b":null, "flag":true, "i":i64::MAX, "r":-1.5, "s":"a'\0b",
            "b":{"$blob":[0,128,255]}, "empty":{"$blob":[]}
        });
        db.insert(table, &row)?;
        row["flag"] = json!(1);
        assert_eq!(db.query(&format!("SELECT * FROM {name} WHERE b=?"), &[json!({"$blob":[0,128,255]})])?, [row]);
        assert_eq!(db.execute(&format!("UPDATE {name} SET i=?"), &[json!(i64::MIN)])?, 1);
        assert_eq!(db.query(&format!("SELECT i FROM {name}"), &[])?, [json!({"i":i64::MIN})]);
        Ok(())
    }

    #[test]
    fn invalid_values_and_sql_fail_without_echoing_input() -> Result<(), StorageError> {
        let db = Database::create()?;
        for value in [
            json!(u64::MAX), json!([1]), json!({"x":1}), json!({"$blob":null}),
            json!({"$blob":[-1]}), json!({"$blob":[256]}), json!({"$blob":[1.5]}),
            json!({"$blob":[],"extra":0}),
        ] {
            assert!(db.query("SELECT ? AS x", &[value]).is_err());
        }
        assert!(db.query("SELECT ?", &[]).is_err());
        assert!(db.query("SELECT 1", &[Value::Null]).is_err());
        assert!(db.query("SELECT CAST(x'ff' AS TEXT)", &[]).is_err());
        assert!(db.query("SELECT 1e999", &[]).is_err());
        assert!(db.query("SELECT 1 AS x, 2 AS x", &[]).is_err());
        let err = db.query("SELECT * FROM private_input_marker", &[]).unwrap_err();
        assert!(!err.to_string().contains("private_input_marker"));
        Ok(())
    }

    #[test]
    fn transactions_roll_back_and_visitors_stop_on_error() -> Result<(), StorageError> {
        let db = Database::create()?;
        db.batch("CREATE TABLE t(n INTEGER UNIQUE)")?;
        let error = db.transaction(|tx| {
            tx.insert("t", &json!({"n":1}))?;
            tx.insert("t", &json!({"n":1}))
        }).unwrap_err();
        assert_eq!(error.code, "database.constraint");
        assert!(db.query("SELECT * FROM t", &[])?.is_empty());
        let count = db.transaction(|tx| tx.execute("INSERT INTO t VALUES (1),(2)", &[]))?;
        assert_eq!(count, 2);
        let mut seen = 0;
        let error = db.each("SELECT n FROM t ORDER BY n", &[], |row| {
            seen += 1;
            assert_eq!(row["n"], 1);
            Err(StorageError::new("stop", "Stop"))
        }).unwrap_err();
        assert_eq!((seen, error.code), (1, "stop"));
        Ok(())
    }

    #[test]
    fn verification_detects_orphans_and_failing_constraints() -> Result<(), StorageError> {
        let db = Database::create()?;
        db.batch("PRAGMA foreign_keys=OFF; CREATE TABLE parent(id INTEGER PRIMARY KEY);
                  CREATE TABLE child(id REFERENCES parent(id)); INSERT INTO child VALUES(1);
                  PRAGMA foreign_keys=ON;")?;
        assert_eq!(db.verify().unwrap_err().code, "database.foreign_key");
        db.batch("INSERT INTO parent VALUES(1)")?;
        db.verify()?;
        db.batch("CREATE TABLE test(x CHECK(x>0)); PRAGMA ignore_check_constraints=ON;
                  INSERT INTO test VALUES(-1); PRAGMA ignore_check_constraints=OFF;")?;
        assert_eq!(db.verify().unwrap_err().code, "database.integrity");
        Ok(())
    }

    #[test]
    fn sealed_wal_is_self_contained_and_source_is_read_only() -> Result<(), StorageError> {
        let db = Database::create()?;
        db.batch("PRAGMA journal_mode=WAL; CREATE TABLE t(v); CREATE VIEW via_view AS SELECT v FROM t;
                  INSERT INTO t VALUES(42); PRAGMA user_version=35;")?;
        let image = db.finish()?;
        assert_eq!(image.read_at(18, 2)?, [1, 1]);
        let db = Database::open(&image, None)?;
        assert!(db.conn.is_readonly("main")?);
        assert_eq!(db.query("PRAGMA query_only", &[])?[0]["query_only"], 1);
        assert_eq!(db.query("PRAGMA trusted_schema", &[])?[0]["trusted_schema"], 0);
        assert_eq!(db.query("PRAGMA user_version", &[])?[0]["user_version"], 35);
        assert_eq!(db.query("SELECT name FROM pragma_table_info(?)", &[json!("t")])?[0]["name"], "v");
        for sql in [
            "DELETE FROM t RETURNING v", "PRAGMA query_only=OFF", "PRAGMA trusted_schema=ON",
            "ATTACH ':memory:' AS extra", "SELECT load_extension('absent')", "SELECT * FROM via_view",
        ] {
            assert!(db.query(sql, &[]).is_err(), "{sql}");
        }
        assert!(db.batch("DELETE FROM t").is_err());
        assert!(db.execute("DELETE FROM t", &[]).is_err());
        assert!(db.insert("t", &json!({"v":5})).is_err());
        assert!(db.transaction(|_| Ok(())).is_err());
        assert_eq!(db.query("SELECT v FROM t", &[])?, [json!({"v":42})]);
        assert!(db.finish().is_err());
        Ok(())
    }

    #[test]
    fn finish_requires_commit_and_initializes_empty_images() -> Result<(), StorageError> {
        let empty = Database::create()?.finish()?;
        Database::open(&empty, None)?.verify()?;
        let db = Database::create()?;
        db.batch("BEGIN; CREATE TABLE t(id)")?;
        assert_eq!(db.finish().unwrap_err().code, "database.transaction");
        Ok(())
    }

    #[test]
    fn only_exact_trusted_fts_definitions_are_accepted() -> Result<(), StorageError> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/cherry-studio/empty.sqlite");
        let image = Blob::from_path(&path)?;
        let db = Database::from_template(&image)?;
        let allowed = db.query(TRIGGERS, &[])?;
        assert_eq!(allowed.len(), 6);
        db.insert("topic", &json!({
            "id":"test-topic", "order_key":"a0", "last_activity_at":1, "created_at":1, "updated_at":1
        }))?;
        db.insert("message", &json!({
            "id":"test-root", "topic_id":"test-topic", "role":"root", "status":"success",
            "data":r#"{"parts":[]}"#, "created_at":1, "updated_at":1
        }))?;
        db.insert("message", &json!({
            "id":"test-message", "topic_id":"test-topic", "parent_id":"test-root",
            "role":"user", "status":"success",
            "data":r#"{"parts":[{"type":"text","text":"Searchable message"}]}"#,
            "created_at":1, "updated_at":1
        }))?;
        db.verify()?;
        let sealed = db.finish()?;
        assert!(matches!(Database::open(&sealed, None), Err(e) if e.code == "database.trigger"));
        let source = Database::open_with_triggers(&sealed, None, &allowed)?;
        assert!(!source.conn.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)?);
        assert_eq!(source.query("SELECT searchable_text FROM message WHERE id='test-message'", &[])?,
                   [json!({"searchable_text":"Searchable message"})]);
        let modified = Database::from_template(&image)?;
        modified.batch("DROP TRIGGER message_ai;
                        CREATE TRIGGER message_ai AFTER INSERT ON message BEGIN SELECT 1; END;")?;
        assert!(matches!(Database::open_with_triggers(&modified.finish()?, None, &allowed),
                         Err(e) if e.code == "database.trigger"));
        Ok(())
    }
}
