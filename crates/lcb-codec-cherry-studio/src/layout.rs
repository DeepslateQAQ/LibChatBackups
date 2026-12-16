//! Layouts accepted by Cherry Studio 2.2.8's direct restore gate. Never
//! restore SQLite sidecars, a restore journal, or undeclared browser state.
use crate::{cache_preference, invalid, schema, text, ID};
use lcb_core::{Blob, Database, Detection, Diagnostic, Document, Entity, Error, Input, Members};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const ROOT_DB: &str = "cherrystudio.sqlite";
const DATA_DB: &str = "Data/cherrystudio.sqlite";
const CLAUDE: &str = "Data/Agents/.claude";
const BROWSER: [&str; 2] = ["IndexedDB", "Local Storage"];

fn under(path: &str, dir: &str) -> bool {
    path == dir || path.strip_prefix(dir).is_some_and(|tail| tail.starts_with('/'))
}

fn version(meta: &Value) -> Result<(), Error> {
    if meta["appName"] != "Cherry Studio" { return Err(invalid()); }
    if meta["version"] != 7 {
        return Err(Error::new("format.unsupported_version", "Only Cherry Studio direct backup version 7 is supported"));
    }
    Ok(())
}

pub(super) fn detect(input: &Input) -> Result<Detection, Error> {
    let files = input.members()?;
    let Some(metadata) = files.get("metadata.json") else { return Ok(Detection::miss(ID)) };
    let meta = match metadata.json() {
        Ok(meta) if meta["appName"] == "Cherry Studio" => meta,
        Err(_) if files.contains_key(DATA_DB) || files.contains_key(ROOT_DB) => return Err(invalid()),
        _ => return Ok(Detection::miss(ID)),
    };
    version(&meta)?;
    let mut hit = Detection::hit(ID, "zip", "Cherry Studio direct backup metadata and SQLite migration chain");
    hit.format_version = Some(7);
    let db = if meta["resources"]["database"] == true { ROOT_DB } else { DATA_DB };
    let main = files.get(db).ok_or_else(invalid)?;
    hit.schema_version = Some(schema::depth(main, files.get(&format!("{db}-wal")))?);
    Ok(hit)
}

struct Layout { legacy: bool, data: bool, browser: bool }

impl Layout {
    fn parse(resources: &Value, files: &Members, dirs: &[String]) -> Result<Self, Error> {
        let flag = |name: &str| resources[name].as_bool().ok_or_else(invalid);
        let legacy = flag("database")?;
        let data = flag("data")?;
        let browser = flag("indexedDB")?;
        if !flag("cache")? || flag("localStorage")? != browser || flag("appClaude")? != legacy
            || (legacy && !browser) || (!legacy && !data) { return Err(invalid()); }
        for (root, required) in [("Data", data), (".claude", legacy), (BROWSER[0], browser), (BROWSER[1], browser)] {
            let present = dirs.iter().any(|dir| under(dir, root)) || files.keys().any(|file| under(file, root));
            if required != present || files.contains_key(root) { return Err(invalid()); }
        }
        Ok(Self { legacy, data, browser })
    }

    fn resource(&self, path: &str) -> Result<Option<String>, Error> {
        if self.legacy && under(path, ".claude") {
            return Ok(Some(format!("{CLAUDE}{}", &path[".claude".len()..])));
        }
        if self.data && under(path, "Data") {
            if reserved(path) || (self.legacy && under(path, CLAUDE)) { return Err(invalid()); }
            return Ok(Some(path.to_owned()));
        }
        if self.browser && BROWSER.iter().any(|root| under(path, root)) { return Ok(Some(path.to_owned())); }
        if path.to_ascii_lowercase().starts_with(ROOT_DB) { return Err(invalid()); }
        Ok(None)
    }
}

fn reserved(path: &str) -> bool {
    let root = path.split('/').nth(1).unwrap_or_default();
    [ROOT_DB, "cherrystudio.sqlite-wal", "cherrystudio.sqlite-shm", "cherrystudio.sqlite-journal",
     "restore-journal.json", "restore-journal.json.tmp"].iter().any(|name| root.eq_ignore_ascii_case(name))
}

pub(super) fn read(input: &Input) -> Result<(Document, Database, Members), Error> {
    let mut files = input.members()?;
    let meta = files.remove("metadata.json").ok_or_else(invalid)?.json()?;
    version(&meta)?;
    let layout = Layout::parse(&meta["resources"], &files, input.directories())?;
    let db_path = if layout.legacy { ROOT_DB } else { DATA_DB };
    let main = files.remove(db_path).ok_or_else(invalid)?;
    let wal = files.remove(&format!("{db_path}-wal"));
    files.remove(&format!("{db_path}-shm"));
    let cache = files.remove("cache.json").ok_or_else(invalid)?.json()?;
    let Value::Object(cache) = cache else { return Err(invalid()) };
    let mut resources = Members::new();
    let mut unknown = 0;
    for (name, blob) in files {
        if let Some(path) = layout.resource(&name)? {
            if resources.insert(path, blob).is_some() { return Err(invalid()); }
        } else { unknown += 1; }
    }
    let mut dirs = BTreeSet::new();
    for name in input.directories() {
        if let Some(path) = layout.resource(name)? { dirs.insert(path); } else { unknown += 1; }
    }
    let db = schema::open(&main, wal.as_ref())?;
    let mut doc = Document::new(ID);
    doc.native = json!({"metadata":meta, "format_version":7, "directories":dirs, "settings":{},
        "schema_version":db.query("SELECT count(*) AS depth FROM __drizzle_migrations", &[])?[0]["depth"]});
    doc.scope.extend(["chats", "settings", "assistants", "providers", "mcp", "knowledge", "workspaces", "skills", "usage", "translations"].map(str::to_owned));
    if layout.browser { doc.scope.insert("browser_storage".into()); }
    if !resources.is_empty() { doc.scope.insert("files".into()); }
    if unknown != 0 {
        doc.diagnostics.push(Diagnostic::loss("unknown_member", "archive", "Unrecognized entries outside Cherry Studio's declared resources were omitted.").counted(unknown));
    }
    // Individual cache properties participate in merge and credential scrubbing
    // just like preference rows. Empty caches have no synthetic property. The
    // reserved `cache:` identity, not a native cell, marks the cache layout:
    // column-shaped metadata would otherwise be scrubbed as a credential copy.
    for (key, value) in cache {
        let id = format!("cache:{key}");
        doc.native["settings"][&id] = value.clone();
        doc.push(Entity::new("preference", id, json!({"key":key, "value":value})))?;
    }
    Ok((doc, db, resources))
}

fn platform() -> &'static str {
    if cfg!(target_arch = "wasm32") { return "web"; }
    match std::env::consts::OS { "macos" => "darwin", "windows" => "win32", os => os }
}
fn arch() -> &'static str {
    match std::env::consts::ARCH { "x86_64" => "x64", "x86" => "ia32", "aarch64" => "arm64", arch => arch }
}

pub(super) fn write(doc: &Document, database: Blob) -> Result<Blob, Error> {
    let native = doc.format == ID;
    let mut dirs = BTreeSet::from(["Data".to_owned()]);
    if native {
        for dir in doc.native["directories"].as_array().into_iter().flatten() {
            let name = dir.as_str().ok_or_else(invalid)?;
            if reserved(name) || !(under(name, "Data") || BROWSER.iter().any(|root| under(name, root))) { return Err(invalid()); }
            dirs.insert(name.to_owned());
        }
    }
    let mut files = Members::new();
    for asset in doc.of("asset") {
        let Some(blob) = doc.assets.get(&asset.id) else { continue };
        let path = text(&asset.data, "entry").ok_or_else(invalid)?;
        if reserved(path) || !(under(path, "Data") || BROWSER.iter().any(|root| under(path, root)))
            || files.insert(path.to_owned(), blob.clone()).is_some() { return Err(invalid()); }
    }
    // Excluded browser stores are neither written nor declared; attachments
    // under Data/Files do not imply that a copy of the browser state exists.
    let full = doc.native["browser_storage_excluded"] != true
        && (!files.is_empty() || dirs.len() > 1 || doc.scope.contains("browser_storage"));
    if full { dirs.extend(BROWSER.map(str::to_owned)); }
    let mut cache = json!({});
    for entry in doc.of("preference").filter(|e| cache_preference(*e)) {
        let key = entry.data["key"].as_str().ok_or_else(invalid)?;
        cache[key] = entry.data["value"].clone();
    }
    let mut meta = if native && doc.native["metadata"].is_object() { doc.native["metadata"].clone() } else { json!({}) };
    meta["appName"] = "Cherry Studio".into();
    meta["appVersion"] = "2.2.8".into();
    meta["version"] = 7.into();
    meta["timestamp"] = chrono::Utc::now().timestamp_millis().into();
    if text(&meta, "platform").is_none() { meta["platform"] = platform().into(); }
    if text(&meta, "arch").is_none() { meta["arch"] = arch().into(); }
    meta["resources"] = json!({"cache":true,"database":false,"appClaude":false,"data":true,"indexedDB":full,"localStorage":full});
    files.insert(DATA_DB.into(), database);
    files.insert("metadata.json".into(), Blob::from(serde_json::to_vec(&meta)?));
    files.insert("cache.json".into(), Blob::from(serde_json::to_vec(&cache)?));
    Ok(lcb_storage::pack(&files, &dirs.into_iter().collect::<Vec<_>>())?)
}
