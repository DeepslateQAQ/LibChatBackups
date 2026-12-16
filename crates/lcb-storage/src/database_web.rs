//! Synchronous SQLite and staging bridges for the browser worker.
//!
//! The JavaScript side owns the actual SQLite database files (an OPFS
//! shared-access-handle pool) and private staging files. This module keeps the
//! same public `Database` API and error codes as the native implementation
//! while never letting untrusted SQL text or row data escape through errors.

use crate::{wal::stage_database, Blob, BlobWriter, StorageError};
use serde_json::Value;
use std::cell::Cell;
use std::io::{Read, Write};
use wasm_bindgen::{JsCast, JsValue};

use js_sys::{Array, Function, Object, Reflect, Uint8Array};

const LARGE_IMPORT: u64 = 8 << 20;
const EXPORT_CHUNK: usize = 1 << 20;
const STAGE_CHUNK: usize = 1 << 20;

thread_local! {
    static NEXT_ID: Cell<u32> = const { Cell::new(1) };
}

fn next_id() -> u32 {
    NEXT_ID.with(|cell| {
        let id = cell.get();
        cell.set(id.wrapping_add(1).max(1));
        id
    })
}

fn fixed_error(code: &str) -> StorageError {
    let (code, message) = match code {
        "database.invalid" => ("database.invalid", "Invalid SQLite database"),
        "database.constraint" => ("database.constraint", "SQLite constraint violation"),
        "database.read_only" => ("database.read_only", "Operation denied on a source database"),
        "database.value" => ("database.value", "Invalid SQLite value"),
        "database.columns" => ("database.columns", "Duplicate SQL result column"),
        "database.parameters" => ("database.parameters", "Wrong SQL parameter count"),
        "database.trigger" => ("database.trigger", "Unrecognized SQLite trigger"),
        "database.integrity" => ("database.integrity", "SQLite integrity check failed"),
        "database.foreign_key" => ("database.foreign_key", "SQLite foreign key check failed"),
        "database.transaction" => ("database.transaction", "Unfinished SQLite transaction"),
        "database.seal" => ("database.seal", "Could not seal SQLite database"),
        "database.limit" => ("database.limit", "SQLite input exceeds the file limit"),
        "input.invalid" => ("input.invalid", "Invalid or truncated data"),
        "storage.unavailable" => ("storage.unavailable", "SQLite storage unavailable"),
        _ => ("database.sqlite", "SQLite operation failed"),
    };
    StorageError::new(code, message)
}

fn error_from_js(value: JsValue) -> StorageError {
    let code = Reflect::get(&value, &JsValue::from_str("code"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    fixed_error(&code)
}

fn global_bridge(name: &str) -> Result<JsValue, StorageError> {
    let value = Reflect::get(&js_sys::global(), &JsValue::from_str(name)).map_err(|_| fixed_error("storage.unavailable"))?;
    if value.is_undefined() || value.is_null() {
        return Err(fixed_error("storage.unavailable"));
    }
    Ok(value)
}

fn call_method(bridge: &JsValue, method: &str, args: &Array) -> Result<JsValue, StorageError> {
    let function = Reflect::get(bridge, &JsValue::from_str(method))
        .map_err(|e| error_from_js(e))?;
    let function = function
        .dyn_into::<Function>()
        .map_err(|_| fixed_error("storage.unavailable"))?;
    Reflect::apply(&function, bridge, args).map_err(error_from_js)
}

fn sqlite_call(method: &str, args: &[JsValue]) -> Result<JsValue, StorageError> {
    let bridge = global_bridge("lcbSqlite")?;
    let list = Array::new();
    for arg in args {
        list.push(arg);
    }
    call_method(&bridge, method, &list)
}

fn storage_call(method: &str, args: &[JsValue]) -> Result<JsValue, StorageError> {
    let bridge = global_bridge("lcbStorage")?;
    let list = Array::new();
    for arg in args {
        list.push(arg);
    }
    call_method(&bridge, method, &list).map_err(|_| fixed_error("storage.unavailable"))
}

fn storage_write(handle: u32, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
    let bridge = global_bridge("lcbStorage")?;
    let function = Reflect::get(&bridge, &JsValue::from_str("write"))
        .map_err(|_| fixed_error("storage.unavailable"))?
        .dyn_into::<Function>()
        .map_err(|_| fixed_error("storage.unavailable"))?;
    let args = Array::new();
    args.push(&JsValue::from_f64(handle as f64));
    args.push(&JsValue::from_f64(offset as f64));
    // The view is consumed synchronously by the JavaScript bridge without
    // growing wasm memory or retaining the reference.
    let view = unsafe { Uint8Array::view(bytes) };
    args.push(&view);
    Reflect::apply(&function, &bridge, &args).map_err(|_| fixed_error("storage.unavailable"))?;
    Ok(())
}

/// Close a JavaScript staging handle even when opening fails mid-way.
struct StorageHandle(Option<u32>);

impl Drop for StorageHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = storage_call("close", &[JsValue::from_f64(handle as f64)]);
        }
    }
}

fn validate_main_header(blob: &Blob) -> Result<(), StorageError> {
    if blob.len() < 20 {
        return Err(StorageError::new("input.invalid", "Invalid or truncated data"));
    }
    let header = blob.read_at(0, 20)?;
    if header.len() != 20 {
        return Err(StorageError::new("input.invalid", "Invalid or truncated data"));
    }
    if !header.starts_with(b"SQLite format 3\0") || !matches!(header[18], 1 | 2) || !matches!(header[19], 1 | 2) {
        return Err(fixed_error("database.invalid"));
    }
    let page = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536u64,
        size if size >= 512 && size.is_power_of_two() => u64::from(size),
        _ => return Err(fixed_error("database.invalid")),
    };
    if !blob.len().is_multiple_of(page) {
        return Err(fixed_error("database.invalid"));
    }
    Ok(())
}

fn open_bridge(id: u32, main: Option<&Blob>) -> Result<(), StorageError> {
    let id_value = JsValue::from_f64(id as f64);
    let mut handle_guard: Option<StorageHandle> = None;
    let payload = match main {
        None => JsValue::NULL,
        Some(blob) if blob.len() <= LARGE_IMPORT => {
            let bytes = blob.bytes()?;
            JsValue::from(Uint8Array::from(bytes.as_slice()))
        }
        Some(blob) => {
            // Larger database images must not become one JavaScript buffer.
            let created = storage_call("create", &[JsValue::TRUE])?;
            let handle = created
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0 && *v <= f64::from(u32::MAX))
                .ok_or_else(|| fixed_error("storage.unavailable"))? as u32;
            handle_guard = Some(StorageHandle(Some(handle)));
            let mut reader = blob.reader();
            let mut buffer = vec![0u8; STAGE_CHUNK];
            let mut offset = 0u64;
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                storage_write(handle, offset, &buffer[..read])?;
                offset += read as u64;
            }
            if offset != blob.len() {
                return Err(fixed_error("storage.unavailable"));
            }
            let descriptor = Object::new();
            Reflect::set(&descriptor, &JsValue::from_str("handle"), &JsValue::from_f64(handle as f64))
                .map_err(|e| error_from_js(e))?;
            Reflect::set(&descriptor, &JsValue::from_str("length"), &JsValue::from_f64(blob.len() as f64))
                .map_err(|e| error_from_js(e))?;
            JsValue::from(descriptor)
        }
    };
    sqlite_call("open", &[id_value, payload, JsValue::NULL])?;
    // The large import has been synchronized into SQLite before open returns.
    drop(handle_guard);
    Ok(())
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

fn blob_bytes(value: &Value) -> Result<Vec<u8>, StorageError> {
    let object = value.as_object().ok_or_else(invalid_value)?;
    if object.len() != 1 {
        return Err(invalid_value());
    }
    let bytes = object.get("$blob").and_then(Value::as_array).ok_or_else(invalid_value)?;
    let mut data = Vec::with_capacity(bytes.len());
    for byte in bytes {
        data.push(byte.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or_else(invalid_value)?);
    }
    Ok(data)
}

fn encode_arg(value: &Value) -> Result<String, StorageError> {
    match value {
        Value::Null => Ok("null".into()),
        Value::Bool(flag) => Ok(if *flag { "1".into() } else { "0".into() }),
        Value::Number(number) if number.is_f64() => {
            let real = number.as_f64().ok_or_else(invalid_value)?;
            if !real.is_finite() {
                return Err(invalid_value());
            }
            serde_json::to_string(&real).map_err(|_| invalid_value())
        }
        Value::Number(number) => {
            // Reject out-of-range unsigned integers instead of rounding.
            let integer = number.as_i64().ok_or_else(invalid_value)?;
            if integer > 9_007_199_254_740_991 || integer < -9_007_199_254_740_991 {
                // JSON.parse in JavaScript would round a bare 64-bit number.
                Ok(format!("{{\"$int64\":\"{integer}\"}}"))
            } else {
                Ok(integer.to_string())
            }
        }
        Value::String(text) => serde_json::to_string(text).map_err(|_| invalid_value()),
        Value::Object(object) if object.len() == 1 && object.contains_key("$blob") => {
            let bytes = blob_bytes(value)?;
            let mut out = String::from("{\"$blob\":[");
            for (index, byte) in bytes.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&byte.to_string());
            }
            out.push_str("]}");
            Ok(out)
        }
        _ => Err(invalid_value()),
    }
}

fn encode_args(args: &[Value]) -> Result<String, StorageError> {
    let mut out = String::from("[");
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&encode_arg(arg)?);
    }
    out.push(']');
    Ok(out)
}

fn decode_rows(text: &str) -> Result<Vec<Value>, StorageError> {
    let rows: Vec<Value> = serde_json::from_str(text).map_err(|_| invalid_value())?;
    if rows.iter().any(|row| !row.is_object()) {
        return Err(invalid_value());
    }
    Ok(rows)
}

fn parse_changes(value: JsValue) -> Result<usize, StorageError> {
    let changes = value.as_f64().filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(invalid_value)?;
    Ok(changes as usize)
}

struct CursorGuard(u32);

impl Drop for CursorGuard {
    fn drop(&mut self) {
        let _ = sqlite_call("closeCursor", &[JsValue::from_f64(self.0 as f64)]);
    }
}

/// An isolated source or a writable database under construction.
pub struct Database {
    id: Option<u32>,
    source: bool,
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = sqlite_call("close", &[JsValue::from_f64(id as f64)]);
        }
    }
}

impl Database {
    /// Open an untrusted snapshot. No triggers are accepted by default.
    pub fn open(main: &Blob, wal: Option<&Blob>) -> Result<Self, StorageError> {
        Self::open_with_triggers(main, wal, &[])
    }

    /// `allowed` must be the `name,tbl_name,sql` rows of triggers from a
    /// trusted schema, never a list derived from the input.
    pub fn open_with_triggers(
        main: &Blob,
        wal: Option<&Blob>,
        allowed: &[Value],
    ) -> Result<Self, StorageError> {
        let db = Self::staged(Some(main), wal, true)?;
        db.validate_schema(allowed)?;
        db.protect_source()?;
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
        if let Some(blob) = main {
            if blob.len() > crate::archive::MAX_ENTRY_BYTES
                || wal.is_some_and(|log| log.len() > crate::archive::MAX_ENTRY_BYTES)
            {
                return Err(fixed_error("database.limit"));
            }
        }
        let recovered = match (main, wal) {
            (Some(main), Some(wal)) if !wal.is_empty() => {
                let mut writer = BlobWriter::new()?;
                stage_database(main, Some(wal), &mut writer)?;
                Some(writer.finish()?)
            }
            (Some(main), _) => {
                validate_main_header(main)?;
                None
            }
            (None, _) => None,
        };
        let chosen = recovered.as_ref().or(main);
        let id = next_id();
        let result = (|| -> Result<(), StorageError> {
            open_bridge(id, chosen)?;
            if source {
                // Establish read-only semantics before any database statement.
                sqlite_call("exec", &[JsValue::from_f64(id as f64), JsValue::from_str("PRAGMA query_only=ON")])?;
                sqlite_call("exec", &[JsValue::from_f64(id as f64), JsValue::from_str("PRAGMA cell_size_check=ON")])?;
                sqlite_call("exec", &[JsValue::from_f64(id as f64), JsValue::from_str("PRAGMA mmap_size=0")])?;
                sqlite_call("exec", &[JsValue::from_f64(id as f64), JsValue::from_str("PRAGMA trusted_schema=OFF")])?;
            }
            sqlite_call("exec", &[JsValue::from_f64(id as f64), JsValue::from_str("PRAGMA foreign_keys=ON")])?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = sqlite_call("close", &[JsValue::from_f64(id as f64)]);
            return Err(error);
        }
        Ok(Self { id: Some(id), source })
    }

    fn protect_source(&self) -> Result<(), StorageError> {
        let id = self.id_value()?;
        // Older or alternate bridges can still rely on the pragmas above.
        let bridge = global_bridge("lcbSqlite")?;
        if let Ok(function) = Reflect::get(&bridge, &JsValue::from_str("protectSource")) {
            if let Ok(function) = function.dyn_into::<Function>() {
                let args = Array::new();
                args.push(&id);
                Reflect::apply(&function, &bridge, &args).map_err(error_from_js)?;
            }
        }
        Ok(())
    }

    fn id_value(&self) -> Result<JsValue, StorageError> {
        self.id
            .map(|id| JsValue::from_f64(id as f64))
            .ok_or_else(|| StorageError::new("database.invalid", "The database connection is closed"))
    }

    fn validate_schema(&self, allowed: &[Value]) -> Result<(), StorageError> {
        let rows = self.query("SELECT type,name,tbl_name,sql FROM main.sqlite_schema", &[])?;
        for row in rows {
            let object = row.as_object().ok_or_else(invalid_value)?;
            let text = |key: &str| -> Result<&str, StorageError> {
                let value = object.get(key).ok_or_else(invalid_value)?;
                let text = value.as_str().ok_or_else(invalid_value)?;
                if text.contains('\0') {
                    return Err(invalid_value());
                }
                Ok(text)
            };
            let kind = text("type")?;
            let name = text("name")?;
            let table = text("tbl_name")?;
            if kind == "index" && object.get("sql").is_some_and(Value::is_null) {
                continue;
            }
            let sql = text("sql")?;
            if kind.eq_ignore_ascii_case("trigger")
                && !allowed.iter().any(|known| {
                    known["name"] == name && known["tbl_name"] == table && known["sql"] == sql
                })
            {
                return Err(fixed_error("database.trigger"));
            }
        }
        Ok(())
    }

    pub fn query(&self, sql: &str, args: &[Value]) -> Result<Vec<Value>, StorageError> {
        let id = self.id_value()?;
        let args_json = encode_args(args)?;
        let response = sqlite_call(
            "query",
            &[id, JsValue::from_str(sql), JsValue::from_str(&args_json)],
        )?;
        let text = response.as_string().ok_or_else(invalid_value)?;
        decode_rows(&text)
    }

    /// Visit rows in SQLite order, stopping immediately on visitor error.
    pub fn each(
        &self,
        sql: &str,
        args: &[Value],
        mut visit: impl FnMut(Value) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let id = self.id_value()?;
        let args_json = encode_args(args)?;
        let cursor_value = sqlite_call(
            "cursor",
            &[
                id,
                JsValue::from_str(sql),
                JsValue::from_str(&args_json),
                JsValue::from_f64(256.0),
            ],
        )?;
        let cursor = cursor_value
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(invalid_value)? as u32;
        let _guard = CursorGuard(cursor);
        loop {
            let batch = sqlite_call("nextBatch", &[JsValue::from_f64(cursor as f64)])?;
            if batch.is_null() || batch.is_undefined() {
                break;
            }
            let text = batch.as_string().ok_or_else(invalid_value)?;
            let rows = decode_rows(&text)?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                visit(row)?;
            }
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
        self.execute_bound(sql, args)
    }

    fn execute_bound(&self, sql: &str, args: &[Value]) -> Result<usize, StorageError> {
        self.writable()?;
        let id = self.id_value()?;
        let args_json = encode_args(args)?;
        let response = sqlite_call(
            "run",
            &[id, JsValue::from_str(sql), JsValue::from_str(&args_json)],
        )?;
        parse_changes(response)
    }

    pub fn batch(&self, sql: &str) -> Result<(), StorageError> {
        self.writable()?;
        let id = self.id_value()?;
        sqlite_call("batch", &[id, JsValue::from_str(sql)])?;
        Ok(())
    }

    fn simple(&self, method: &str) -> Result<(), StorageError> {
        let id = self.id_value()?;
        sqlite_call(method, &[id])?;
        Ok(())
    }

    fn execute_raw(&self, sql: &str) -> Result<(), StorageError> {
        let id = self.id_value()?;
        sqlite_call("exec", &[id, JsValue::from_str(sql)])?;
        Ok(())
    }

    pub fn transaction<T>(
        &self,
        f: impl FnOnce(&Self) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.writable()?;
        self.simple("begin")?;
        struct Rollback<'a> {
            db: &'a Database,
            done: bool,
        }
        impl Drop for Rollback<'_> {
            fn drop(&mut self) {
                if !self.done {
                    let _ = self.db.simple("rollback");
                }
            }
        }
        let mut guard = Rollback { db: self, done: false };
        let value = f(self)?;
        self.simple("commit")?;
        guard.done = true;
        Ok(value)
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
        let args: Vec<&Value> = fields.values().collect();
        if args.is_empty() {
            self.execute_bound(&sql, &[])?;
        } else {
            let encoded = encode_args_refs(&args)?;
            self.writable()?;
            let id = self.id_value()?;
            let response = sqlite_call(
                "run",
                &[id, JsValue::from_str(&sql), JsValue::from_str(&encoded)],
            )?;
            parse_changes(response)?;
        }
        Ok(())
    }

    /// Check both physical integrity and referential integrity, including
    /// foreign keys populated with enforcement temporarily disabled.
    pub fn verify(&self) -> Result<(), StorageError> {
        let rows = self.query("PRAGMA main.integrity_check(1)", &[])?;
        let ok = rows.len() == 1
            && rows[0]
                .as_object()
                .and_then(|object| object.values().next())
                .and_then(Value::as_str)
                == Some("ok");
        if !ok {
            return Err(fixed_error("database.integrity"));
        }
        if !self.query("PRAGMA main.foreign_key_check", &[])?.is_empty() {
            return Err(fixed_error("database.foreign_key"));
        }
        Ok(())
    }

    /// Close the connection and transfer the sealed main file to a Blob.
    pub fn finish(mut self) -> Result<Blob, StorageError> {
        self.writable()?;
        let id = self.id_value()?;
        let autocommit = sqlite_call("autocommit", &[id.clone()])?;
        if autocommit.as_bool() == Some(false) {
            return Err(fixed_error("database.transaction"));
        }
        let rows = self.query("PRAGMA main.journal_mode=DELETE", &[])?;
        let sealed = rows
            .first()
            .and_then(Value::as_object)
            .and_then(|object| object.values().next())
            .and_then(Value::as_str)
            == Some("delete");
        if !sealed {
            return Err(fixed_error("database.seal"));
        }
        let pages = self.query("PRAGMA main.page_count", &[])?;
        let page_count = pages
            .first()
            .and_then(Value::as_object)
            .and_then(|object| object.values().next())
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if page_count == 0 {
            self.execute_raw("PRAGMA user_version=0")?;
        }
        let mut writer = BlobWriter::new()?;
        let mut offset = 0u64;
        loop {
            let chunk = sqlite_call(
                "exportChunk",
                &[
                    id.clone(),
                    JsValue::from_f64(offset as f64),
                    JsValue::from_f64(EXPORT_CHUNK as f64),
                ],
            )?;
            let chunk = chunk.dyn_into::<Uint8Array>().map_err(|_| invalid_value())?;
            let bytes = chunk.to_vec();
            if bytes.is_empty() {
                break;
            }
            writer.write_all(&bytes)?;
            offset += bytes.len() as u64;
            if bytes.len() < EXPORT_CHUNK {
                break;
            }
        }
        let blob = writer.finish()?;
        sqlite_call("close", &[id])?;
        self.id = None;
        Ok(blob)
    }
}

fn encode_args_refs(args: &[&Value]) -> Result<String, StorageError> {
    let mut out = String::from("[");
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&encode_arg(arg)?);
    }
    out.push(']');
    Ok(out)
}
