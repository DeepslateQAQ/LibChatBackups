//! Normalize Claude message content from personal exports and project
//! snapshots. Export messages carry typed `content` blocks; project snapshots
//! carry a single content object with a flat string and optional
//! `contentBlocks`. Both forms project into the same ordered part list.
//!
//! Binary files are staged by the caller in `Document::assets` (keyed by the
//! export-relative member name). This module never reads file bytes: it joins
//! references by file UUID, member path or file name, retains metadata for
//! files the export omitted, and records every tool call and tool result in
//! source order. Artifact tool calls become portable artifact records; later
//! update/rewrite calls stay on their parts so a cross-branch history is not
//! collapsed into one arbitrary final state.

use chrono::DateTime;
use lcb_core::{scoped_id, Diagnostic, Document, Entity, Error};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const MAX_DEPTH: usize = 64;

fn invalid() -> Error {
    Error::new("input.invalid", "Claude content has an unexpected shape")
}

fn conflict() -> Error {
    Error::new("input.conflict", "Claude attachment identities disagree")
}

fn nonempty(value: &str) -> bool {
    !value.trim().is_empty()
}

fn string_field<'a>(raw: &'a Value, key: &str) -> Result<Option<&'a str>, Error> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid()),
    }
}

fn opt_string(raw: &Value, key: &str) -> Result<Option<String>, Error> {
    Ok(string_field(raw, key)?
        .filter(|value| nonempty(value))
        .map(str::to_owned))
}

fn opt_u64(raw: &Value, key: &str) -> Result<Option<u64>, Error> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(invalid),
    }
}

fn first_string(raw: &Value, keys: &[&str]) -> Result<Option<String>, Error> {
    for &key in keys {
        if let Some(value) = opt_string(raw, key)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn copy_if_present(part: &mut Value, raw: &Value, key: &str) {
    if let Some(value) = raw.get(key).filter(|value| !value.is_null()) {
        set_meta(part, key, value.clone());
    }
}

fn set_meta(part: &mut Value, key: &str, value: Value) {
    let Some(object) = part.as_object_mut() else { return };
    let meta = object
        .entry("metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(key.to_owned(), value);
    }
}

fn merge_native(part: &mut Value, value: &Value) {
    if let Some(source) = value.as_object() {
        let Some(object) = part.as_object_mut() else {
            return;
        };
        let native = object
            .entry("native")
            .or_insert_with(|| Value::Object(Map::new()));
        if !native.is_object() {
            *native = Value::Object(Map::new());
        }
        if let Some(native) = native.as_object_mut() {
            for (key, value) in source {
                if native.get(key).is_none() {
                    native.insert(key.clone(), value.clone());
                }
            }
        }
    } else if part["native"].is_null() {
        if let Some(object) = part.as_object_mut() {
            object.insert("native".into(), value.clone());
        }
    }
}

fn set_field(part: &mut Value, key: String, value: Value) {
    if let Some(object) = part.as_object_mut() {
        object.insert(key, value);
    }
}

fn meta_is_absent(part: &Value, key: &str) -> bool {
    part.get("metadata")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(key))
        .is_none_or(Value::is_null)
}

fn leftovers(raw: &Value, known: &[&str]) -> Option<Value> {
    let object = raw.as_object()?;
    let mut map = Map::new();
    for (key, value) in object {
        if !known.contains(&key.as_str()) {
            map.insert(key.clone(), value.clone());
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// Parse one source clock without rewriting the original value. Microseconds
/// keep the source's six fractional digits; an unparsable string still keeps
/// `*_raw` and is never used to invent a portable time.
fn clock(value: &Value) -> Option<(i64, Option<i64>)> {
    if let Some(ms) = value.as_i64() {
        return Some((ms, ms.checked_mul(1000)));
    }
    if let Some(ms) = value.as_u64() {
        let ms = i64::try_from(ms).ok()?;
        return Some((ms, ms.checked_mul(1000)));
    }
    let text = value.as_str()?.trim();
    if let Ok(date) = DateTime::parse_from_rfc3339(text) {
        let us = date.timestamp_micros();
        return Some((us / 1000, Some(us)));
    }
    let ms = text.parse::<i64>().ok()?;
    Some((ms, ms.checked_mul(1000)))
}

fn timestamps(part: &mut Value, raw: &Value) {
    for (source, prefix) in [
        ("start_timestamp", "created"),
        ("stop_timestamp", "finished"),
    ] {
        let Some(value) = raw.get(source).filter(|value| !value.is_null()) else {
            continue;
        };
        set_field(part, format!("{prefix}_raw"), value.clone());
        if let Some((ms, us)) = clock(value) {
            set_field(part, format!("{prefix}_ms"), ms.into());
            if let Some(us) = us {
                set_field(part, format!("{prefix}_us"), us.into());
            }
        }
    }
}

fn block_meta(part: &mut Value, raw: &Value) {
    if let Some(flags) = raw.get("flags").filter(|value| !value.is_null()) {
        set_meta(part, "flags", flags.clone());
    }
    timestamps(part, raw);
}

/// Apply the members every typed block shares. Remaining members are kept on
/// the part instead of being folded into the normalized fields.
fn common(part: &mut Value, raw: &Value, known: &[&str]) {
    if let Some(kind) = raw.get("type").and_then(Value::as_str) {
        part["raw_kind"] = kind.into();
    }
    block_meta(part, raw);
    if let Some(rest) = leftovers(raw, known) {
        merge_native(part, &rest);
    }
}

fn raw_part(raw: &Value, raw_kind: &str) -> Value {
    json!({
        "kind": "raw",
        "raw_kind": raw_kind,
        "raw_payload": raw.to_string(),
    })
}

fn citation(raw: &Value) -> Value {
    let Some(object) = raw.as_object() else {
        if let Some(url) = raw.as_str().filter(|value| nonempty(value)) {
            return json!({"url": url});
        }
        return raw.clone();
    };
    let mut out = Map::new();
    let mut rest = Map::new();
    let mut url = None;
    let mut title = None;
    let mut kind = None;
    for (key, value) in object {
        match key.as_str() {
            "uuid" if !value.is_null() => {
                out.insert("uuid".into(), value.clone());
            }
            "start_index" if !value.is_null() => {
                out.insert("start".into(), value.clone());
            }
            "end_index" if !value.is_null() => {
                out.insert("end".into(), value.clone());
            }
            "url" if !value.is_null() => url = Some(value.clone()),
            "title" if !value.is_null() => title = Some(value.clone()),
            "details" => {
                let Some(details) = value.as_object() else {
                    rest.insert("details".into(), value.clone());
                    continue;
                };
                let mut unhandled = Map::new();
                for (detail_key, detail_value) in details {
                    match detail_key.as_str() {
                        "url" if !detail_value.is_null() => url = Some(detail_value.clone()),
                        "title" if !detail_value.is_null() => title = Some(detail_value.clone()),
                        "type" if !detail_value.is_null() => kind = Some(detail_value.clone()),
                        _ => {
                            unhandled.insert(detail_key.clone(), detail_value.clone());
                        }
                    }
                }
                if !unhandled.is_empty() {
                    rest.insert("details".into(), Value::Object(unhandled));
                }
            }
            _ => {
                rest.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(url) = url {
        out.insert("url".into(), url);
    }
    if let Some(title) = title {
        out.insert("title".into(), title);
    }
    if let Some(kind) = kind {
        out.insert("type".into(), kind);
    }
    if !rest.is_empty() {
        out.insert("native".into(), Value::Object(rest));
    }
    Value::Object(out)
}

fn citations(part: &mut Value, raw: &Value) -> Result<(), Error> {
    let Some(list) = raw.get("citations").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let list = list.as_array().ok_or_else(invalid)?;
    if list.is_empty() {
        return Ok(());
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        out.push(citation(item));
    }
    set_meta(part, "citations", Value::Array(out));
    copy_if_present(part, raw, "citations_grouping_mode");
    Ok(())
}

fn extension(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (_, ext) = base.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 10 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn mime_for(name: &str) -> Option<String> {
    let mime = match extension(name)?.as_str() {
        "txt" | "text" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime.into())
}

fn normalized_mime(declared: Option<&str>, name: Option<&str>) -> Option<String> {
    if let Some(declared) = declared.map(str::trim).filter(|value| !value.is_empty()) {
        if declared.contains('/') {
            return Some(declared.to_owned());
        }
        if let Some(mime) = mime_for(&format!("probe.{declared}")) {
            return Some(mime);
        }
    }
    name.and_then(mime_for)
}

fn kind_name(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "image" | "photo" | "picture" => Some("image"),
        "audio" | "voice" | "voice_note" | "voice note" => Some("audio"),
        "video" => Some("video"),
        "file" | "document" | "attachment" | "text" | "pdf" => Some("file"),
        _ => None,
    }
}

fn media_kind(mime: Option<&str>, name: Option<&str>, declared: Option<&str>) -> &'static str {
    if let Some(declared) = declared {
        if let Some(kind) = kind_name(declared) {
            return kind;
        }
        if let Some((head, _)) = declared.split_once('/') {
            if let Some(kind) = kind_name(head) {
                return kind;
            }
        }
    }
    if let Some(mime) = mime {
        if let Some((head, _)) = mime.split_once('/') {
            if let Some(kind) = kind_name(head) {
                return kind;
            }
        }
    }
    if let Some(mime) = name.and_then(mime_for) {
        if let Some((head, _)) = mime.split_once('/') {
            if let Some(kind) = kind_name(head) {
                return kind;
            }
        }
    }
    "file"
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn normalized_path(path: &str) -> String {
    let mut value = path.trim().replace('\\', "/");
    while let Some(rest) = value.strip_prefix("./") {
        value = rest.to_owned();
    }
    value.trim_start_matches('/').to_owned()
}

fn is_audio_name(name: &str) -> bool {
    matches!(
        extension(name).as_deref(),
        Some("wav" | "mp3" | "m4a" | "ogg" | "opus" | "flac" | "aac" | "caf" | "aiff")
    )
}

// ---------------------------------------------------------------------------
// Staged assets
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AssetRow {
    id: String,
    entry: Option<String>,
    name: Option<String>,
    mime: Option<String>,
    kind: Option<String>,
    size: Option<u64>,
    file_uuid: Option<String>,
    original_id: Option<String>,
    conversation_id: Option<String>,
    has_blob: bool,
    unavailable: bool,
}

struct Catalog {
    rows: Vec<AssetRow>,
    by_id: HashMap<String, usize>,
    by_original: HashMap<String, usize>,
    by_entry: HashMap<String, Option<usize>>,
    by_name: HashMap<String, Vec<usize>>,
}

fn unique(map: &mut HashMap<String, Option<usize>>, key: String, index: usize) {
    if key.is_empty() {
        return;
    }
    match map.get_mut(&key) {
        Some(slot) => {
            if *slot != Some(index) {
                *slot = None;
            }
        }
        None => {
            map.insert(key, Some(index));
        }
    }
}

fn unique_exact(map: &mut HashMap<String, usize>, key: Option<String>, index: usize) {
    let Some(key) = key.filter(|value| nonempty(value)) else {
        return;
    };
    map.entry(key).or_insert(index);
}

fn push_name(map: &mut HashMap<String, Vec<usize>>, key: String, index: usize) {
    if key.is_empty() {
        return;
    }
    let candidates = map.entry(key).or_default();
    if !candidates.contains(&index) {
        candidates.push(index);
    }
}

impl Catalog {
    fn new(doc: &Document) -> Self {
        let mut catalog = Self {
            rows: Vec::new(),
            by_id: HashMap::new(),
            by_original: HashMap::new(),
            by_entry: HashMap::new(),
            by_name: HashMap::new(),
        };
        for entity in doc.entities.iter().filter(|entity| entity.kind == "asset") {
            let data = &entity.data;
            let entry = data["entry"].as_str().filter(|value| nonempty(value)).map(str::to_owned);
            let name = data["name"]
                .as_str()
                .or_else(|| data["file_name"].as_str())
                .filter(|value| nonempty(value))
                .map(str::to_owned)
                .or_else(|| entry.as_deref().map(|value| basename(value).to_owned()));
            let row = AssetRow {
                id: entity.id.clone(),
                entry,
                name,
                mime: data["mime"].as_str().map(str::to_owned),
                kind: data["kind"].as_str().map(str::to_owned),
                size: data["size"].as_u64(),
                file_uuid: data["file_uuid"].as_str().map(str::to_owned),
                original_id: data["original_id"].as_str().map(str::to_owned),
                conversation_id: data["conversation_id"].as_str().map(str::to_owned),
                has_blob: doc.assets.contains_key(&entity.id),
                unavailable: data["unavailable"].as_bool().unwrap_or(false),
            };
            catalog.add(row);
        }
        for (entry, blob) in &doc.assets {
            if catalog.by_id.contains_key(entry) {
                continue;
            }
            let row = AssetRow {
                id: entry.clone(),
                entry: Some(entry.clone()),
                name: Some(basename(entry).to_owned()),
                mime: mime_for(entry),
                kind: None,
                size: Some(blob.len()),
                file_uuid: None,
                original_id: None,
                conversation_id: None,
                has_blob: true,
                unavailable: false,
            };
            catalog.add(row);
        }
        for index in 0..catalog.rows.len() {
            let entry = catalog.rows[index].entry.clone();
            let name = catalog.rows[index].name.clone();
            let id = catalog.rows[index].id.clone();
            let file_uuid = catalog.rows[index].file_uuid.clone();
            let original_id = catalog.rows[index].original_id.clone();
            for field in [
                entry.as_deref(),
                name.as_deref(),
                file_uuid.as_deref(),
                original_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                unique(&mut catalog.by_entry, normalized_path(field), index);
            }
            for field in [name.as_deref(), entry.as_deref()].into_iter().flatten() {
                push_name(&mut catalog.by_name, normalized_path(field), index);
                push_name(&mut catalog.by_name, basename(field).to_owned(), index);
            }
            push_name(&mut catalog.by_name, basename(&id).to_owned(), index);
        }
        catalog
    }

    fn add(&mut self, row: AssetRow) {
        let index = self.rows.len();
        self.by_id.insert(row.id.clone(), index);
        for key in [row.file_uuid.clone(), row.original_id.clone()].into_iter().flatten() {
            unique_exact(&mut self.by_original, Some(key), index);
        }
        for key in [row.entry.clone(), row.name.clone()].into_iter().flatten() {
            unique(&mut self.by_entry, normalized_path(&key), index);
        }
        self.rows.push(row);
    }

    fn named(&self, key: &str) -> Option<&AssetRow> {
        let candidates = self.by_name.get(key)?;
        if candidates.len() == 1 {
            return self.rows.get(candidates[0]);
        }
        // Several rows can describe one file (UUID metadata plus a member
        // path). Only a unique row with bytes disambiguates them.
        let mut with_blob = candidates
            .iter()
            .copied()
            .filter(|&index| self.rows[index].has_blob);
        let first = with_blob.next();
        let second = with_blob.next();
        match (first, second) {
            (Some(index), None) => self.rows.get(index),
            _ => None,
        }
    }

    fn by_path_or_name(&self, value: &str) -> Option<&AssetRow> {
        let key = normalized_path(value);
        self.by_id.get(&key)
            .or_else(|| self.by_entry.get(&key)?.as_ref())
            .map(|&index| &self.rows[index])
            .or_else(|| self.named(&key))
            .or_else(|| self.named(basename(&key)))
    }

    fn lookup(
        &self,
        uuid: Option<&str>,
        path: Option<&str>,
        name: Option<&str>,
        cid: Option<&str>,
    ) -> Option<&AssetRow> {
        if let Some(uuid) = uuid.filter(|value| nonempty(value)) {
            if let Some(index) = self.by_id.get(uuid).or_else(|| self.by_original.get(uuid)) {
                let row = &self.rows[*index];
                if !row.has_blob {
                    // Metadata may be keyed by UUID while the blob is keyed by
                    // its export-relative member name. Prefer the row that can
                    // actually read the bytes.
                    if let Some(entry) = row.entry.as_deref() {
                        let key = normalized_path(entry);
                        if let Some(blob) = self.by_id.get(&key) {
                            if self.rows[*blob].has_blob {
                                return self.rows.get(*blob);
                            }
                        }
                    }
                    if let Some(name) = row.name.as_deref() {
                        if let Some(blob) = self.named(&normalized_path(name)).filter(|row| row.has_blob) {
                            return Some(blob);
                        }
                    }
                }
                return self.rows.get(*index);
            }
            if let Some(row) = self.named(uuid).filter(|row| row.has_blob) {
                return Some(row);
            }
        }
        // A missing file's display name alone cannot identify a different
        // UUID or a name-only attachment from another conversation.
        path.into_iter().chain(name)
            .filter(|value| nonempty(value))
            .filter_map(|value| self.by_path_or_name(value))
            .find(|row| row.has_blob || (uuid.is_none()
                && row.conversation_id.as_deref().is_none_or(|owner| Some(owner) == cid)))
    }

    /// Voice recordings are named by the message UUID. Only the documented
    /// `voice_recordings/` layout is considered; unrelated audio is never
    /// attached by a coincidental suffix.
    fn voice_for(&self, message_id: &str) -> Vec<AssetRow> {
        let mut found: Vec<AssetRow> = Vec::new();
        for row in &self.rows {
            let path = row
                .entry
                .as_deref()
                .or(row.name.as_deref())
                .unwrap_or(&row.id);
            let normalized = normalized_path(path);
            let Some((directory, file)) = normalized.rsplit_once('/') else {
                continue;
            };
            if directory != "voice_recordings" && !directory.starts_with("voice_recordings/") {
                continue;
            }
            let stem = file.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file);
            if stem != message_id {
                continue;
            }
            if !is_audio_name(file) && !row.mime.as_deref().is_some_and(|mime| mime.starts_with("audio/")) {
                continue;
            }
            found.push(row.clone());
        }
        // A metadata row keyed by UUID and a bare blob keyed by member path
        // can describe the same recording. Prefer the row with bytes, then
        // deduplicate by the member path actually being referenced.
        found.sort_by(|left, right| {
            right
                .has_blob
                .cmp(&left.has_blob)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut seen = HashSet::new();
        found.retain(|row| {
            let path = row
                .entry
                .as_deref()
                .or(row.name.as_deref())
                .unwrap_or(&row.id);
            seen.insert(normalized_path(path))
        });
        found
    }
}

fn fill_missing_asset(data: &mut Value, reference: &Reference, cid: &str, mid: &str) {
    let name = reference
        .display_name()
        .or_else(|| reference.path.as_deref().map(basename));
    if data["name"].is_null() {
        if let Some(name) = name {
            data["name"] = name.into();
        }
    }
    if data["size"].is_null() {
        if let Some(size) = reference.size {
            data["size"] = size.into();
        }
    }
    if data["mime"].is_null() {
        if let Some(mime) = reference.mime.clone().or_else(|| name.and_then(mime_for)) {
            data["mime"] = mime.into();
        }
    }
    if data["kind"].is_null() {
        if let Some(kind) = reference.kind {
            data["kind"] = kind.into();
        }
    }
    if data["file_uuid"].is_null() {
        if let Some(uuid) = &reference.uuid {
            data["file_uuid"] = uuid.clone().into();
        }
    }
    if data["path"].is_null() {
        if let Some(path) = &reference.path {
            data["path"] = path.clone().into();
        }
    }
    if data["conversation_id"].is_null() {
        data["conversation_id"] = cid.into();
    }
    if data["message_id"].is_null() {
        data["message_id"] = scoped_id(cid, mid).into();
    }
    if data.get("native").is_none_or(Value::is_null) {
        if let Some(native) = &reference.native {
            data["native"] = native.clone();
        }
    }
}

fn merge_artifact_payload(data: &mut Value, input: &Value) {
    if data.get("payload").is_none_or(Value::is_null) {
        data["payload"] = input.clone();
        return;
    }
    let Some(target) = data["payload"].as_object_mut() else {
        return;
    };
    let Some(source) = input.as_object() else {
        return;
    };
    for (key, value) in source {
        if target.get(key).is_none_or(Value::is_null) {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn asset_part(row: &AssetRow, raw_kind: &str) -> Value {
    let name = row
        .name
        .as_deref()
        .or_else(|| row.entry.as_deref().map(basename))
        .or_else(|| {
            (row.has_blob && extension(&row.id).is_some()).then(|| basename(&row.id))
        });
    let mime = row.mime.clone().or_else(|| name.and_then(mime_for));
    let kind = row
        .kind
        .as_deref()
        .and_then(kind_name)
        .unwrap_or_else(|| media_kind(mime.as_deref(), name, None));
    let mut part = json!({"kind": kind, "raw_kind": raw_kind, "asset_id": row.id});
    if let Some(name) = name {
        part["name"] = name.into();
    }
    if let Some(mime) = mime {
        part["mime"] = mime.into();
    }
    if let Some(entry) = &row.entry {
        part["uri"] = entry.clone().into();
    }
    if row.unavailable || !row.has_blob {
        part["unavailable"] = true.into();
    }
    if let Some(size) = row.size {
        set_meta(&mut part, "size", size.into());
    }
    if let Some(uuid) = &row.file_uuid {
        set_meta(&mut part, "file_uuid", uuid.clone().into());
    }
    if let Some(original) = &row.original_id {
        if Some(original) != row.file_uuid.as_ref() {
            set_meta(&mut part, "original_id", original.clone().into());
        }
    }
    part
}

// ---------------------------------------------------------------------------
// References
// ---------------------------------------------------------------------------

struct Reference {
    uuid: Option<String>,
    name: Option<String>,
    path: Option<String>,
    mime: Option<String>,
    kind: Option<&'static str>,
    size: Option<u64>,
    raw_kind: &'static str,
    metadata: Map<String, Value>,
    native: Option<Value>,
}

impl Reference {
    fn display_name(&self) -> Option<&str> {
        self.name.as_deref().map(basename)
    }

    fn merged(file: Option<&Value>, attachment: Option<&Value>) -> Result<Self, Error> {
        let file_object = match file {
            Some(value) => Some(value.as_object().ok_or_else(invalid)?),
            None => None,
        };
        let attachment_object = match attachment {
            Some(value) => Some(value.as_object().ok_or_else(invalid)?),
            None => None,
        };
        if file_object.is_none() && attachment_object.is_none() {
            return Err(invalid());
        }
        let file_uuid = file.map(|value| opt_string(value, "file_uuid")).transpose()?.flatten();
        let attachment_uuid = attachment
            .map(|value| opt_string(value, "file_uuid"))
            .transpose()?
            .flatten();
        if let (Some(left), Some(right)) = (&file_uuid, &attachment_uuid) {
            if left != right {
                return Err(conflict());
            }
        }
        let uuid = file_uuid.or(attachment_uuid);
        let file_name = file.map(|value| opt_string(value, "file_name")).transpose()?.flatten();
        let attachment_name = attachment
            .map(|value| opt_string(value, "file_name"))
            .transpose()?
            .flatten();
        let name = file_name.clone().or_else(|| attachment_name.clone());
        let mut path = match file {
            Some(value) => first_string(value, &["path", "file_path"])?,
            None => None,
        }
        .or(match attachment {
            Some(value) => first_string(value, &["path", "file_path"])?,
            None => None,
        });
        if path.is_none() {
            if let Some(name) = &name {
                if name.contains(['/', '\\']) {
                    path = Some(name.clone());
                }
            }
        }
        let attachment_type = match attachment {
            Some(value) => first_string(value, &["file_type"])?,
            None => None,
        };
        let file_type = match file {
            Some(value) => first_string(value, &["mime_type", "file_type"])?,
            None => None,
        };
        // `files[]` describes the original binary; an attachment's `file_type`
        // is often the type of its extracted text. Prefer the original file's
        // declared type and name so a PDF is not relabelled text/plain.
        let file_mime = normalized_mime(file_type.as_deref(), file_name.as_deref());
        let attachment_mime =
            normalized_mime(attachment_type.as_deref(), attachment_name.as_deref());
        let mime = file_mime
            .or(attachment_mime)
            .or_else(|| name.as_deref().and_then(mime_for));
        let file_kind = file
            .map(|value| opt_string(value, "file_kind"))
            .transpose()?
            .flatten();
        let attachment_kind = attachment
            .map(|value| opt_string(value, "file_kind"))
            .transpose()?
            .flatten();
        let kind = file_kind
            .as_deref()
            .or(attachment_kind.as_deref())
            .and_then(kind_name);
        let size = attachment
            .map(|value| opt_u64(value, "file_size"))
            .transpose()?
            .flatten()
            .or(file
                .map(|value| opt_u64(value, "file_size"))
                .transpose()?
                .flatten())
            .or(file
                .map(|value| opt_u64(value, "size"))
                .transpose()?
                .flatten());
        let mut metadata = Map::new();
        if let Some(extracted) = attachment
            .map(|value| string_field(value, "extracted_content"))
            .transpose()?
            .flatten()
        {
            metadata.insert("extracted_content".into(), extracted.into());
        }
        if let Some(value) = attachment_type {
            metadata.insert("file_type".into(), value.into());
        }
        if let Some(value) = attachment_name.clone() {
            if file_name.as_deref() != Some(value.as_str()) {
                metadata.insert("attachment_name".into(), value.into());
            }
        }
        if let Some(value) = attachment
            .map(|value| opt_string(value, "id"))
            .transpose()?
            .flatten()
        {
            metadata.insert("attachment_id".into(), value.into());
        }
        for key in [
            "created_at",
            "thumbnail_url",
            "preview_url",
            "thumbnail_asset",
            "preview_asset",
            "url",
        ] {
            if let Some(value) = attachment
                .and_then(|value| value.get(key))
                .or_else(|| file.and_then(|value| value.get(key)))
                .filter(|value| !value.is_null())
            {
                metadata.insert(key.into(), value.clone());
            }
        }
        if let (Some(primary), Some(secondary)) = (&file_kind, &attachment_kind) {
            if primary != secondary {
                metadata.insert("attachment_kind".into(), secondary.clone().into());
            }
        }
        if let Some(value) = file_kind.or(attachment_kind) {
            metadata.insert("file_kind".into(), value.into());
        }
        if let Some(value) = &name {
            if value.contains(['/', '\\']) {
                metadata.insert("path".into(), value.clone().into());
            }
        }
        if let Some(value) = size {
            metadata.insert("size".into(), value.into());
        }
        let mut native = Map::new();
        const FILE_KEYS: &[&str] = &[
            "file_uuid",
            "file_name",
            "file_kind",
            "created_at",
            "thumbnail_url",
            "preview_url",
            "thumbnail_asset",
            "preview_asset",
            "file_size",
            "size",
            "mime_type",
            "file_type",
            "path",
            "file_path",
            "url",
        ];
        const ATTACHMENT_KEYS: &[&str] = &[
            "id",
            "file_uuid",
            "file_name",
            "file_size",
            "file_type",
            "extracted_content",
            "created_at",
            "file_kind",
            "thumbnail_url",
            "preview_url",
            "thumbnail_asset",
            "preview_asset",
            "path",
            "url",
        ];
        if let Some(rest) = file.and_then(|value| leftovers(value, FILE_KEYS)) {
            native.insert("file".into(), rest);
        }
        if let Some(rest) = attachment.and_then(|value| leftovers(value, ATTACHMENT_KEYS)) {
            native.insert("attachment".into(), rest);
        }
        Ok(Self {
            uuid,
            name,
            path,
            mime,
            kind,
            size,
            raw_kind: if file.is_some() { "file" } else { "attachment" },
            metadata,
            native: (!native.is_empty()).then(|| Value::Object(native)),
        })
    }

    fn document(raw: &Value) -> Result<Self, Error> {
        if !raw.is_object() {
            return Err(invalid());
        }
        let uuid = opt_string(raw, "file_uuid")?;
        let title = opt_string(raw, "title")?;
        let name = opt_string(raw, "file_name")?
            .or(opt_string(raw, "name")?)
            .or_else(|| title.clone());
        let path = opt_string(raw, "path")?
            .or(opt_string(raw, "file_path")?)
            .or_else(|| {
                name.as_ref()
                    .filter(|value| value.contains(['/', '\\']))
                    .cloned()
            });
        let mime = normalized_mime(opt_string(raw, "mime_type")?.as_deref(), name.as_deref());
        let kind = mime
            .as_deref()
            .map(|mime| media_kind(Some(mime), name.as_deref(), None));
        let mut metadata = Map::new();
        if let Some(title) = title {
            metadata.insert("title".into(), title.into());
        }
        Ok(Self {
            uuid,
            name,
            path,
            mime,
            kind,
            size: None,
            raw_kind: "document",
            metadata,
            native: leftovers(
                raw,
                &[
                    "type",
                    "file_uuid",
                    "title",
                    "name",
                    "file_name",
                    "path",
                    "file_path",
                    "mime_type",
                    "flags",
                    "start_timestamp",
                    "stop_timestamp",
                ],
            ),
        })
    }

    fn image(raw: &Value) -> Result<Self, Error> {
        if !raw.is_object() {
            return Err(invalid());
        }
        let uuid = opt_string(raw, "file_uuid")?;
        let name = opt_string(raw, "name")?
            .or(opt_string(raw, "title")?)
            .or(opt_string(raw, "file_name")?);
        let url = opt_string(raw, "url")?;
        let path = opt_string(raw, "path")?
            .or(opt_string(raw, "file_path")?)
            .or_else(|| url.clone());
        let mime = normalized_mime(opt_string(raw, "mime_type")?.as_deref(), name.as_deref());
        let mut metadata = Map::new();
        if let Some(uuid) = &uuid {
            metadata.insert("file_uuid".into(), uuid.clone().into());
        }
        if let Some(url) = url {
            metadata.insert("url".into(), url.into());
        }
        Ok(Self {
            uuid,
            name,
            path,
            mime,
            kind: Some("image"),
            size: None,
            raw_kind: "image",
            metadata,
            native: leftovers(
                raw,
                &[
                    "type",
                    "file_uuid",
                    "name",
                    "title",
                    "file_name",
                    "path",
                    "file_path",
                    "url",
                    "mime_type",
                    "flags",
                    "start_timestamp",
                    "stop_timestamp",
                ],
            ),
        })
    }

    fn local_resource(raw: &Value) -> Result<Self, Error> {
        if !raw.is_object() {
            return Err(invalid());
        }
        let uuid = opt_string(raw, "uuid")?.or(opt_string(raw, "file_uuid")?);
        let url = opt_string(raw, "url")?;
        let path = opt_string(raw, "file_path")?
            .or(opt_string(raw, "path")?)
            .or_else(|| url.clone());
        let name = opt_string(raw, "name")?
            .or(opt_string(raw, "title")?)
            .or_else(|| path.as_deref().map(|path| basename(path).to_owned()));
        let mime = normalized_mime(opt_string(raw, "mime_type")?.as_deref(), name.as_deref());
        let mut metadata = Map::new();
        if let Some(uuid) = &uuid {
            metadata.insert("uuid".into(), uuid.clone().into());
        }
        if let Some(url) = url {
            metadata.insert("url".into(), url.into());
        }
        Ok(Self {
            uuid,
            name,
            path,
            mime,
            kind: Some("file"),
            size: None,
            raw_kind: "local_resource",
            metadata,
            native: leftovers(
                raw,
                &[
                    "type",
                    "uuid",
                    "file_uuid",
                    "file_path",
                    "path",
                    "url",
                    "name",
                    "title",
                    "mime_type",
                    "flags",
                    "start_timestamp",
                    "stop_timestamp",
                ],
            ),
        })
    }

    fn voice(raw: &Value) -> Result<Self, Error> {
        if !raw.is_object() {
            return Err(invalid());
        }
        let uuid = opt_string(raw, "file_uuid")?;
        let name = opt_string(raw, "file_name")?
            .or(opt_string(raw, "name")?)
            .or(opt_string(raw, "title")?);
        let mime = normalized_mime(opt_string(raw, "mime_type")?.as_deref(), name.as_deref());
        Ok(Self {
            uuid,
            name,
            path: None,
            mime,
            kind: Some("audio"),
            size: None,
            raw_kind: "voice_note",
            metadata: Map::new(),
            native: leftovers(
                raw,
                &[
                    "type",
                    "file_uuid",
                    "file_name",
                    "name",
                    "title",
                    "mime_type",
                    "text",
                    "flags",
                    "start_timestamp",
                    "stop_timestamp",
                ],
            ),
        })
    }
}

fn merge_reference_metadata(part: &mut Value, reference: &Reference) {
    let previous_is_path = part["name"]
        .as_str()
        .is_some_and(|value| value.contains(['/', '\\']));
    if let Some(name) = reference.display_name() {
        match part["name"].as_str() {
            None => part["name"] = name.into(),
            Some(existing) if existing != name => {
                // A document block's name is a display title. When it joins a
                // real file, keep the filename as `name` and the title on the
                // part. The reverse case moves a document-only title aside.
                if !reference.metadata.contains_key("title") {
                    if previous_is_path {
                        if meta_is_absent(part, "path") {
                            let path = part["name"].clone();
                            set_meta(part, "path", path);
                        }
                    } else if meta_is_absent(part, "title") {
                        let title = part["name"].clone();
                        set_meta(part, "title", title);
                    }
                    part["name"] = name.into();
                }
            }
            Some(_) => {}
        }
    }
    if part["mime"].is_null() {
        if let Some(mime) = &reference.mime {
            part["mime"] = mime.clone().into();
        }
    }
    if part["kind"] == "file" {
        let kind = reference.kind.unwrap_or_else(|| {
            media_kind(part["mime"].as_str(), part["name"].as_str(), None)
        });
        if kind != "file" {
            part["kind"] = kind.into();
        }
    }
    if part["uri"].is_null() {
        if let Some(path) = &reference.path {
            part["uri"] = path.clone().into();
        }
    }
    if meta_is_absent(part, "file_uuid") {
        if let Some(uuid) = &reference.uuid {
            set_meta(part, "file_uuid", uuid.clone().into());
        }
    }
    for (key, value) in &reference.metadata {
        if meta_is_absent(part, key) {
            set_meta(part, key, value.clone());
        }
    }
    if let Some(native) = &reference.native {
        merge_native(part, native);
    }
}

fn missing_part(reference: &Reference) -> Value {
    let name = reference
        .display_name()
        .or_else(|| reference.path.as_deref().map(basename));
    let mime = reference
        .mime
        .clone()
        .or_else(|| name.and_then(mime_for));
    let kind = reference
        .kind
        .unwrap_or_else(|| media_kind(mime.as_deref(), name, None));
    let mut part = json!({
        "kind": kind,
        "raw_kind": reference.raw_kind,
        "unavailable": true,
    });
    if let Some(name) = name {
        part["name"] = name.into();
    }
    if let Some(mime) = mime {
        part["mime"] = mime.into();
    }
    merge_reference_metadata(&mut part, reference);
    part
}

// ---------------------------------------------------------------------------
// Message content
// ---------------------------------------------------------------------------

struct Context<'a> {
    catalog: Catalog,
    doc: &'a mut Document,
    conversation_id: &'a str,
    message_id: &'a str,
    missing: usize,
    missing_ids: HashSet<String>,
}

impl Context<'_> {
    fn note_missing(&mut self, id: &str) {
        if self.missing_ids.insert(id.to_owned()) {
            self.missing += 1;
        }
    }

    fn resolve_reference(&mut self, reference: &Reference) -> Result<Value, Error> {
        if let Some(row) = self
            .catalog
            .lookup(
                reference.uuid.as_deref(),
                reference.path.as_deref(),
                reference.name.as_deref(),
                Some(self.conversation_id),
            )
            .cloned()
        {
            let mut part = asset_part(&row, reference.raw_kind);
            if row.unavailable || !row.has_blob {
                self.mark_missing(&row.id, Some(reference));
            }
            merge_reference_metadata(&mut part, reference);
            return Ok(part);
        }
        let mut part = missing_part(reference);
        if let Some(id) = self.ensure_missing(reference)? {
            part["asset_id"] = id.into();
        }
        Ok(part)
    }

    fn mark_missing(&mut self, id: &str, reference: Option<&Reference>) {
        let position = self
            .doc
            .entities
            .iter()
            .position(|entity| entity.kind == "asset" && entity.id == id);
        if let Some(index) = position {
            let cid = self.conversation_id.to_owned();
            let mid = self.message_id.to_owned();
            let mut newly_missing = false;
            {
                let data = &mut self.doc.entities[index].data;
                if let Some(reference) = reference {
                    fill_missing_asset(data, reference, &cid, &mid);
                }
                if !data["unavailable"].as_bool().unwrap_or(false) {
                    data["unavailable"] = true.into();
                    newly_missing = true;
                }
            }
            if newly_missing {
                self.note_missing(id);
            }
        } else {
            self.note_missing(id);
        }
    }

    fn ensure_missing(&mut self, reference: &Reference) -> Result<Option<String>, Error> {
        let id = match reference
            .uuid
            .as_deref()
            .or(reference.path.as_deref())
            .filter(|value| nonempty(value))
        {
            Some(id) => Some(id.to_owned()),
            None => reference
                .name
                .as_deref()
                .filter(|value| nonempty(value))
                // A bare name is not a document-unique identity; scope it so
                // unrelated same-named attachments never share metadata.
                .map(|name| scoped_id(self.conversation_id, name)),
        };
        let Some(id) = id else {
            self.missing += 1;
            return Ok(None);
        };
        if self
            .doc
            .entities
            .iter()
            .any(|entity| entity.kind == "asset" && entity.id == id)
        {
            self.mark_missing(&id, Some(reference));
            return Ok(Some(id));
        }
        let name = reference
            .display_name()
            .map(str::to_owned)
            .or_else(|| reference.path.as_deref().map(|path| basename(path).to_owned()));
        let mime = reference
            .mime
            .clone()
            .or_else(|| name.as_deref().and_then(mime_for));
        let kind = reference.kind.unwrap_or_else(|| {
            media_kind(mime.as_deref(), name.as_deref(), None)
        });
        let mut data = json!({
            "unavailable": true,
            "kind": kind,
            "conversation_id": self.conversation_id,
            "message_id": scoped_id(self.conversation_id, self.message_id),
        });
        if let Some(name) = name {
            data["name"] = name.into();
        }
        if let Some(size) = reference.size {
            data["size"] = size.into();
        }
        if let Some(mime) = mime {
            data["mime"] = mime.into();
        }
        if let Some(uuid) = &reference.uuid {
            data["file_uuid"] = uuid.clone().into();
        }
        if let Some(path) = &reference.path {
            data["path"] = path.clone().into();
        }
        if let Some(native) = &reference.native {
            data["native"] = native.clone();
        }
        self.doc.push(Entity::new("asset", id.as_str(), data))?;
        self.note_missing(&id);
        Ok(Some(id))
    }

    fn linked(&self, parts: &[Value], reference: &Reference) -> Option<usize> {
        let asset = self
            .catalog
            .lookup(
                reference.uuid.as_deref(),
                reference.path.as_deref(),
                reference.name.as_deref(),
                Some(self.conversation_id),
            )
            .map(|row| row.id.as_str());
        for (index, part) in parts.iter().enumerate() {
            if !matches!(
                part["kind"].as_str(),
                Some("image" | "file" | "audio" | "video")
            ) {
                continue;
            }
            if let (Some(id), Some(actual)) = (asset, part["asset_id"].as_str()) {
                if id == actual {
                    return Some(index);
                }
            }
            if let Some(uuid) = &reference.uuid {
                if part["metadata"]["file_uuid"].as_str() == Some(uuid.as_str()) {
                    return Some(index);
                }
                if part["asset_id"].is_null()
                    && part["metadata"]["file_uuid"].is_null()
                    && reference.display_name().is_some()
                    && part["name"].as_str() == reference.display_name()
                {
                    return Some(index);
                }
            } else if let Some(path) = reference.path.as_deref() {
                if part["uri"].as_str().is_some_and(|uri| {
                    normalized_path(uri) == normalized_path(path)
                }) {
                    return Some(index);
                }
            } else if reference.display_name().is_some()
                && part["asset_id"].is_null()
                && part["metadata"]["file_uuid"].is_null()
                && part["name"].as_str() == reference.display_name()
            {
                return Some(index);
            }
        }
        None
    }

    fn attach_reference(&mut self, parts: &mut Vec<Value>, reference: &Reference) -> Result<(), Error> {
        if let Some(index) = self.linked(parts, reference) {
            let part = &mut parts[index];
            if part["asset_id"].is_null() {
                let resolved = self.resolve_reference(reference)?;
                for key in ["asset_id", "uri", "mime", "unavailable"] {
                    if part[key].is_null() && !resolved[key].is_null() {
                        part[key] = resolved[key].clone();
                    }
                }
            }
            merge_reference_metadata(part, reference);
            return Ok(());
        }
        let part = self.resolve_reference(reference)?;
        parts.push(part);
        Ok(())
    }

    fn message_files(
        &mut self,
        parts: &mut Vec<Value>,
        attachments: &[&Value],
        files: &[&Value],
    ) -> Result<(), Error> {
        for value in files {
            if !value.is_object() {
                return Err(invalid());
            }
        }
        for value in attachments {
            if !value.is_object() {
                return Err(invalid());
            }
        }
        let mut used = vec![false; files.len()];
        for (index, attachment) in attachments.iter().enumerate() {
            let found = match_file(attachment, files, &used, index, attachments.len());
            if let Some(file) = found {
                used[file] = true;
            }
            let reference = Reference::merged(found.map(|file| files[file]), Some(*attachment))?;
            self.attach_reference(parts, &reference)?;
        }
        for (index, file) in files.iter().enumerate() {
            if used[index] {
                continue;
            }
            let reference = Reference::merged(Some(*file), None)?;
            self.attach_reference(parts, &reference)?;
        }
        Ok(())
    }

    fn voice_recordings(&mut self, parts: &mut Vec<Value>) {
        for row in self.catalog.voice_for(self.message_id) {
            let row_path = row
                .entry
                .as_deref()
                .or(row.name.as_deref())
                .unwrap_or(&row.id);
            let normalized = normalized_path(row_path);
            if parts.iter().any(|part| {
                part["asset_id"].as_str() == Some(row.id.as_str())
                    || part["uri"]
                        .as_str()
                        .is_some_and(|uri| normalized_path(uri) == normalized)
            }) {
                continue;
            }
            let mut part = asset_part(&row, "voice");
            part["kind"] = "audio".into();
            if part["mime"].is_null() {
                if let Some(mime) = row.name.as_deref().and_then(mime_for) {
                    part["mime"] = mime.into();
                }
            }
            if !row.has_blob {
                self.mark_missing(&row.id, None);
            }
            parts.push(part);
        }
    }

    fn blocks_into(
        &mut self,
        parts: &mut Vec<Value>,
        raw_blocks: &[&Value],
        depth: usize,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(invalid());
        }
        let mut pending: Vec<usize> = Vec::new();
        for raw in raw_blocks {
            if let Some(text) = raw.as_str() {
                parts.push(json!({"kind": "text", "text": text, "raw_kind": "text"}));
                continue;
            }
            let object = raw.as_object().ok_or_else(invalid)?;
            let kind = match object.get("type").and_then(Value::as_str) {
                Some(kind) => kind,
                None if object.get("toolCall").is_some() => "tool_call",
                None => return Err(invalid()),
            };
            match kind {
                "text" => parts.push(text_part(raw)?),
                "thinking" => parts.push(thinking_part(raw)?),
                "tool_use" => {
                    let part = self.tool_use(raw)?;
                    pending.push(parts.len());
                    parts.push(part);
                }
                "tool_call" => {
                    let part = self.snapshot_tool(raw)?;
                    pending.push(parts.len());
                    parts.push(part);
                }
                "tool_result" => {
                    let part = self.tool_result(raw, parts.as_slice(), &mut pending, depth)?;
                    parts.push(part);
                }
                "voice_note" => {
                    let mut block = Vec::new();
                    self.voice_note(raw, &mut block)?;
                    parts.extend(block);
                }
                "injected_prompt_block" => parts.push(injected_prompt(raw)?),
                "document" => parts.push(self.document_part(raw)?),
                "image" => parts.push(self.image_block(raw)?),
                "knowledge" => parts.push(knowledge_part(raw)?),
                "local_resource" => parts.push(self.local_resource(raw)?),
                _ if object.get("text").is_some_and(Value::is_string) => {
                    parts.push(text_part(raw)?);
                }
                other => parts.push(raw_part(raw, other)),
            }
        }
        Ok(())
    }

    fn tool_use(&mut self, raw: &Value) -> Result<Value, Error> {
        let mut part = json!({"kind": "tool"});
        if let Some(id) = string_field(raw, "id")?.filter(|value| nonempty(value)) {
            part["call_id"] = id.into();
        }
        if let Some(name) = string_field(raw, "name")?.filter(|value| nonempty(value)) {
            part["name"] = name.into();
        }
        if let Some(input) = raw.get("input").filter(|value| !value.is_null()) {
            if let Some(text) = input_json(input) {
                part["input_json"] = text.into();
            }
        }
        for key in [
            "message",
            "icon_name",
            "integration_name",
            "integration_icon_url",
            "context",
            "display_content",
            "approval_options",
            "approval_key",
            "approval_key_legacy",
            "is_mcp_app",
            "mcp_server_url",
            "hidden_in_chat",
            "tool_identifier",
            "tool_origin",
        ] {
            copy_if_present(&mut part, raw, key);
        }
        if raw["name"].as_str() == Some("artifacts") {
            if let Some(input) = raw.get("input").filter(|value| value.is_object()) {
                if let Some(summary) = artifact_summary(input) {
                    set_meta(&mut part, "artifact", summary);
                }
                if let Some(id) = input["id"].as_str().filter(|value| nonempty(value)) {
                    let start = raw
                        .get("start_timestamp")
                        .filter(|value| !value.is_null())
                        .and_then(clock);
                    let stop = raw
                        .get("stop_timestamp")
                        .filter(|value| !value.is_null())
                        .and_then(clock);
                    let entity_id = self.record_artifact(id, input, start, stop)?;
                    part["artifact_id"] = entity_id.into();
                }
            }
        }
        common(
            &mut part,
            raw,
            &[
                "type",
                "id",
                "name",
                "input",
                "message",
                "icon_name",
                "integration_name",
                "integration_icon_url",
                "context",
                "display_content",
                "approval_options",
                "approval_key",
                "approval_key_legacy",
                "is_mcp_app",
                "mcp_server_url",
                "hidden_in_chat",
                "tool_identifier",
                "tool_origin",
                "flags",
                "start_timestamp",
                "stop_timestamp",
            ],
        );
        Ok(part)
    }

    fn snapshot_tool(&mut self, raw: &Value) -> Result<Value, Error> {
        let call = raw.get("toolCall").ok_or_else(invalid)?;
        if !call.is_object() {
            return Err(invalid());
        }
        let mut part = json!({"kind": "tool", "raw_kind": "tool_call"});
        if let Some(id) = string_field(call, "id")?.filter(|value| nonempty(value)) {
            part["call_id"] = id.into();
        }
        if let Some(name) = string_field(call, "name")?.filter(|value| nonempty(value)) {
            part["name"] = name.into();
        }
        if let Some(input) = call.get("input").filter(|value| !value.is_null()) {
            if let Some(text) = input_json(input) {
                part["input_json"] = text.into();
            }
        }
        if let Some(output) = call.get("output").filter(|value| !value.is_null()) {
            let mut parts = Vec::new();
            self.tool_output(&mut parts, output, 1)?;
            part["output"] = Value::Array(parts);
            if output.is_object() {
                let raw = json!({"tool_output": output});
                merge_native(&mut part, &raw);
            }
        }
        if let Some(status) = call.get("status").and_then(Value::as_str).filter(|value| nonempty(value)) {
            part["status"] = status.into();
        }
        for key in ["error", "message", "display_content"] {
            copy_if_present(&mut part, call, key);
        }
        if let Some(tool_type) = call.get("type").filter(|value| !value.is_null()) {
            set_meta(&mut part, "tool_type", tool_type.clone());
        }
        if call["name"].as_str() == Some("artifacts") {
            if let Some(input) = call.get("input").filter(|value| value.is_object()) {
                if let Some(summary) = artifact_summary(input) {
                    set_meta(&mut part, "artifact", summary);
                }
                if let Some(id) = input["id"].as_str().filter(|value| nonempty(value)) {
                    let entity_id = self.record_artifact(id, input, None, None)?;
                    part["artifact_id"] = entity_id.into();
                }
            }
        }
        if let Some(rest) = leftovers(
            call,
            &[
                "id",
                "type",
                "name",
                "input",
                "output",
                "status",
                "error",
                "message",
                "display_content",
            ],
        ) {
            set_meta(&mut part, "tool_call", rest);
        }
        common(
            &mut part,
            raw,
            &[
                "type",
                "toolCall",
                "flags",
                "start_timestamp",
                "stop_timestamp",
            ],
        );
        Ok(part)
    }

    fn tool_result(
        &mut self,
        raw: &Value,
        parts: &[Value],
        pending: &mut Vec<usize>,
        depth: usize,
    ) -> Result<Value, Error> {
        let raw_id = string_field(raw, "tool_use_id")?.filter(|value| nonempty(value));
        let paired = if let Some(id) = raw_id {
            let position = pending
                .iter()
                .rposition(|&index| parts[index]["call_id"].as_str() == Some(id));
            position.map(|position| pending.remove(position))
        } else {
            pending.pop()
        };
        let mut part = json!({"kind": "tool", "raw_kind": "tool_result"});
        if let Some(id) = raw_id {
            part["call_id"] = id.into();
        } else if let Some(index) = paired {
            if let Some(id) = parts[index]["call_id"].as_str() {
                part["call_id"] = id.into();
            }
        }
        if let Some(name) = string_field(raw, "name")?.filter(|value| nonempty(value)) {
            part["name"] = name.into();
        } else if let Some(index) = paired {
            if let Some(name) = parts[index]["name"].as_str() {
                part["name"] = name.into();
            }
        }
        if let Some(index) = paired {
            if let Some(id) = parts[index]["artifact_id"].as_str() {
                part["artifact_id"] = id.into();
            }
        }
        match raw.get("is_error") {
            Some(Value::Bool(true)) => {
                part["status"] = "error".into();
                set_meta(&mut part, "is_error", true.into());
            }
            Some(Value::Bool(false)) => {
                part["status"] = "ok".into();
                set_meta(&mut part, "is_error", false.into());
            }
            None | Some(Value::Null) => {}
            Some(_) => return Err(invalid()),
        }
        let mut output = Vec::new();
        match raw.get("content") {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => {
                output.push(json!({"kind": "text", "text": text, "raw_kind": "text"}));
            }
            Some(Value::Array(items)) => {
                let refs: Vec<&Value> = items.iter().collect();
                self.inner_blocks(&mut output, &refs, depth + 1)?;
            }
            Some(value @ Value::Object(_)) => {
                let refs = [value];
                self.inner_blocks(&mut output, &refs, depth + 1)?;
            }
            Some(_) => return Err(invalid()),
        }
        part["output"] = Value::Array(output);
        for key in [
            "message",
            "display_content",
            "integration_name",
            "integration_icon_url",
            "icon_name",
            "mcp_server_url",
            "hidden_in_chat",
            "meta",
        ] {
            copy_if_present(&mut part, raw, key);
        }
        if let Some(structured) = raw.get("structured_content").filter(|value| !value.is_null()) {
            set_meta(&mut part, "structured_content", structured.clone());
            if let Some(object) = structured.as_object() {
                if let Some(id) = object
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .filter(|value| nonempty(value))
                {
                    let mut summary = Map::new();
                    summary.insert("id".into(), id.into());
                    if let Some(url) = object.get("url").filter(|value| !value.is_null()) {
                        summary.insert("url".into(), url.clone());
                    }
                    set_meta(&mut part, "artifact", Value::Object(summary));
                    let entity_id = self.record_link(id, structured.clone())?;
                    part["artifact_id"] = entity_id.into();
                }
            }
        }
        common(
            &mut part,
            raw,
            &[
                "type",
                "tool_use_id",
                "name",
                "is_error",
                "content",
                "structured_content",
                "meta",
                "message",
                "display_content",
                "integration_name",
                "integration_icon_url",
                "icon_name",
                "mcp_server_url",
                "hidden_in_chat",
                "flags",
                "start_timestamp",
                "stop_timestamp",
            ],
        );
        Ok(part)
    }

    fn inner_blocks(
        &mut self,
        out: &mut Vec<Value>,
        raw_blocks: &[&Value],
        depth: usize,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(invalid());
        }
        for raw in raw_blocks {
            if let Some(text) = raw.as_str() {
                out.push(json!({"kind": "text", "text": text, "raw_kind": "text"}));
                continue;
            }
            let object = raw.as_object().ok_or_else(invalid)?;
            match object.get("type") {
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => return Err(invalid()),
            }
            let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => out.push(text_part(raw)?),
                "document" => out.push(self.document_part(raw)?),
                "knowledge" => out.push(knowledge_part(raw)?),
                "local_resource" => out.push(self.local_resource(raw)?),
                "image" => out.push(self.image_block(raw)?),
                "tool_use" | "tool_call" | "tool_result" => {
                    let mut block = Vec::new();
                    self.blocks_into(&mut block, std::slice::from_ref(raw), depth + 1)?;
                    out.extend(block);
                }
                "" if object.get("file_path").is_some() => out.push(self.local_resource(raw)?),
                "" if object.get("text").is_some_and(Value::is_string) => out.push(text_part(raw)?),
                "" if object.get("title").is_some() || object.get("url").is_some() => {
                    out.push(knowledge_part(raw)?);
                }
                _ if object.get("text").is_some_and(Value::is_string) => {
                    out.push(text_part(raw)?);
                }
                other => out.push(raw_part(raw, if other.is_empty() { "unknown" } else { other })),
            }
        }
        Ok(())
    }

    fn tool_output(&mut self, out: &mut Vec<Value>, value: &Value, depth: usize) -> Result<(), Error> {
        match value {
            Value::String(text) => {
                out.push(json!({"kind": "text", "text": text, "raw_kind": "text"}));
            }
            Value::Array(items) => {
                let refs: Vec<&Value> = items.iter().collect();
                self.inner_blocks(out, &refs, depth)?;
            }
            Value::Object(object) => {
                if let Some(Value::Array(items)) = object.get("content") {
                    let refs: Vec<&Value> = items.iter().collect();
                    self.inner_blocks(out, &refs, depth)?;
                } else if let Some(text) = object.get("text").and_then(Value::as_str) {
                    out.push(json!({"kind": "text", "text": text, "raw_kind": "text"}));
                } else {
                    out.push(raw_part(value, "tool_output"));
                }
            }
            Value::Null => {}
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn voice_note(&mut self, raw: &Value, out: &mut Vec<Value>) -> Result<(), Error> {
        let mut part = json!({"kind": "text", "raw_kind": "voice_note"});
        if let Some(text) = string_field(raw, "text")? {
            part["text"] = text.into();
        }
        set_meta(&mut part, "voice_note", true.into());
        if let Some(title) = raw.get("title").filter(|value| !value.is_null()) {
            set_meta(&mut part, "title", title.clone());
        }
        common(
            &mut part,
            raw,
            &[
                "type",
                "text",
                "title",
                "flags",
                "start_timestamp",
                "stop_timestamp",
            ],
        );
        out.push(part);
        if raw["file_uuid"].as_str().is_some_and(nonempty) {
            let reference = Reference::voice(raw)?;
            self.attach_reference(out, &reference)?;
        }
        Ok(())
    }

    fn document_part(&mut self, raw: &Value) -> Result<Value, Error> {
        let reference = Reference::document(raw)?;
        if reference.uuid.is_none() && reference.path.is_none() && reference.display_name().is_none() {
            return Ok(raw_part(raw, "document"));
        }
        let mut part = self.resolve_reference(&reference)?;
        block_meta(&mut part, raw);
        Ok(part)
    }

    fn image_block(&mut self, raw: &Value) -> Result<Value, Error> {
        let reference = Reference::image(raw)?;
        if reference.uuid.is_none()
            && reference.path.is_none()
            && reference.display_name().is_none()
        {
            return Ok(raw_part(raw, "image"));
        }
        let mut part = self.resolve_reference(&reference)?;
        block_meta(&mut part, raw);
        Ok(part)
    }

    fn local_resource(&mut self, raw: &Value) -> Result<Value, Error> {
        let reference = Reference::local_resource(raw)?;
        if reference.uuid.is_none()
            && reference.path.is_none()
            && reference.display_name().is_none()
        {
            return Ok(raw_part(raw, "local_resource"));
        }
        let mut part = self.resolve_reference(&reference)?;
        block_meta(&mut part, raw);
        Ok(part)
    }

    /// Artifact slugs are model-chosen and can repeat across conversations.
    /// Keep the native id for the first owner, then fall back to a scoped id
    /// so two conversations never share one arbitrary artifact payload.
    fn artifact_entity_id(&self, id: &str) -> String {
        let scoped = scoped_id(self.conversation_id, id);
        if self.doc.find("artifact", &scoped).is_some() {
            return scoped;
        }
        if let Some(entity) = self.doc.find("artifact", id) {
            // An artifact already owned by another conversation is a distinct
            // business record. An ownerless record (for example artifacts.json)
            // is the same artifact and must not be duplicated.
            return match entity.data["conversation_id"].as_str() {
                Some(owner) if owner != self.conversation_id => scoped,
                _ => id.to_owned(),
            };
        }
        id.to_owned()
    }

    fn record_artifact(
        &mut self,
        id: &str,
        input: &Value,
        start: Option<(i64, Option<i64>)>,
        stop: Option<(i64, Option<i64>)>,
    ) -> Result<String, Error> {
        let entity_id = self.artifact_entity_id(id);
        if let Some(index) = self
            .doc
            .entities
            .iter()
            .position(|entity| entity.kind == "artifact" && entity.id == entity_id)
        {
            let cid = self.conversation_id.to_owned();
            let mid = self.message_id.to_owned();
            let data = &mut self.doc.entities[index].data;
            if data.get("kind").is_none_or(Value::is_null) {
                data["kind"] = "artifact".into();
            }
            merge_artifact_payload(data, input);
            if data["conversation_id"].is_null() {
                data["conversation_id"] = cid.clone().into();
            }
            if data["message_id"].is_null() {
                data["message_id"] = scoped_id(&cid, &mid).into();
            }
            return Ok(entity_id);
        }
        let mut data = json!({
            "kind": "artifact",
            "payload": input.clone(),
            "conversation_id": self.conversation_id,
            "message_id": scoped_id(self.conversation_id, self.message_id),
        });
        if entity_id != id {
            data["original_id"] = id.into();
        }
        if let Some((ms, us)) = start {
            data["created_ms"] = ms.into();
            if let Some(us) = us {
                data["created_us"] = us.into();
            }
        }
        if let Some((ms, us)) = stop {
            data["updated_ms"] = ms.into();
            if let Some(us) = us {
                data["updated_us"] = us.into();
            }
        }
        self.doc.push(Entity::new("artifact", entity_id.as_str(), data))?;
        Ok(entity_id)
    }

    fn record_link(&mut self, id: &str, payload: Value) -> Result<String, Error> {
        let entity_id = self.artifact_entity_id(id);
        if let Some(index) = self
            .doc
            .entities
            .iter()
            .position(|entity| entity.kind == "artifact" && entity.id == entity_id)
        {
            let cid = self.conversation_id.to_owned();
            let mid = self.message_id.to_owned();
            let data = &mut self.doc.entities[index].data;
            if data.get("kind").is_none_or(Value::is_null) {
                data["kind"] = "artifact".into();
            }
            merge_artifact_payload(data, &payload);
            if data["conversation_id"].is_null() {
                data["conversation_id"] = cid.clone().into();
            }
            if data["message_id"].is_null() {
                data["message_id"] = scoped_id(&cid, &mid).into();
            }
            return Ok(entity_id);
        }
        let mut data = json!({
            "kind": "artifact",
            "payload": payload,
            "conversation_id": self.conversation_id,
            "message_id": scoped_id(self.conversation_id, self.message_id),
        });
        if entity_id != id {
            data["original_id"] = id.into();
        }
        self.doc.push(Entity::new("artifact", entity_id.as_str(), data))?;
        Ok(entity_id)
    }

    fn finish(&mut self) {
        if self.missing == 0 {
            return;
        }
        let id = scoped_id(self.conversation_id, self.message_id);
        let diagnostic = Diagnostic::info(
            "source_file_missing",
            "attachment",
            "Claude referenced files whose bytes are not in the export.",
        )
        .at("message", &id, "content")
        .counted(self.missing);
        let position = self.doc.diagnostics.iter().position(|item| {
            item.code == diagnostic.code
                && item.category == diagnostic.category
                && item.detail == diagnostic.detail
                && item.path == diagnostic.path
        });
        if let Some(position) = position {
            let existing = &mut self.doc.diagnostics[position];
            existing.count = existing.count.max(diagnostic.count);
        } else {
            self.doc.diagnostics.push(diagnostic);
        }
    }
}

fn match_file(
    attachment: &Value,
    files: &[&Value],
    used: &[bool],
    index: usize,
    total: usize,
) -> Option<usize> {
    let uuid = attachment["file_uuid"].as_str().filter(|value| nonempty(value));
    if let Some(uuid) = uuid {
        if let Some(found) = files.iter().enumerate().position(|(position, file)| {
            !used[position] && file["file_uuid"].as_str() == Some(uuid)
        }) {
            return Some(found);
        }
    }
    let name = attachment["file_name"].as_str().filter(|value| nonempty(value));
    if let Some(name) = name {
        if let Some(found) = files.iter().enumerate().position(|(position, file)| {
            !used[position] && file["file_name"].as_str() == Some(name)
                && (uuid.is_none() || !file["file_uuid"].as_str().is_some_and(nonempty))
        }) {
            return Some(found);
        }
    }
    // Real exports often leave the attachment name empty while `files` carries
    // the actual name. Only then may position supply the missing identity; a
    // named attachment that matched nothing is an independent attachment.
    (uuid.is_none()
        && name.is_none()
        && total == files.len()
        && index < files.len()
        && !used[index])
        .then_some(index)
}

fn input_json(input: &Value) -> Option<String> {
    if input.is_null() {
        return None;
    }
    if let Some(text) = input.as_str() {
        if serde_json::from_str::<Value>(text).is_ok() {
            return Some(text.to_owned());
        }
        return serde_json::to_string(&Value::String(text.to_owned())).ok();
    }
    serde_json::to_string(input).ok()
}

fn artifact_summary(input: &Value) -> Option<Value> {
    let object = input.as_object()?;
    let mut summary = Map::new();
    for key in [
        "id",
        "command",
        "type",
        "language",
        "title",
        "source",
        "version_uuid",
    ] {
        if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
            summary.insert(key.into(), value.clone());
        }
    }
    if let Some(list) = object.get("md_citations").and_then(Value::as_array) {
        if !list.is_empty() {
            summary.insert("md_citation_count".into(), list.len().into());
        }
    }
    (!summary.is_empty()).then(|| Value::Object(summary))
}

fn text_part(raw: &Value) -> Result<Value, Error> {
    let text = match raw.get("text") {
        Some(Value::String(text)) => text.as_str(),
        None | Some(Value::Null) => return Err(invalid()),
        Some(_) => return Err(invalid()),
    };
    let mut part = json!({"kind": "text", "text": text});
    citations(&mut part, raw)?;
    for key in ["uuid", "file_path"] {
        copy_if_present(&mut part, raw, key);
    }
    common(
        &mut part,
        raw,
        &[
            "type",
            "text",
            "citations",
            "citations_grouping_mode",
            "uuid",
            "file_path",
            "flags",
            "start_timestamp",
            "stop_timestamp",
        ],
    );
    Ok(part)
}

fn thinking_part(raw: &Value) -> Result<Value, Error> {
    for key in ["thinking", "text"] {
        if let Some(value) = raw.get(key).filter(|value| !value.is_null()) {
            if !value.is_string() {
                return Err(invalid());
            }
        }
    }
    let text = raw
        .get("thinking")
        .and_then(Value::as_str)
        .or_else(|| raw.get("text").and_then(Value::as_str))
        .unwrap_or_default();
    let mut part = json!({"kind": "reasoning", "reasoning_type": "thinking", "text": text});
    for key in [
        "summaries",
        "signature",
        "truncated",
        "cut_off",
        "hidden",
        "thinking_hidden",
        "alternative_display_type",
    ] {
        copy_if_present(&mut part, raw, key);
    }
    common(
        &mut part,
        raw,
        &[
            "type",
            "thinking",
            "text",
            "summaries",
            "signature",
            "truncated",
            "cut_off",
            "hidden",
            "thinking_hidden",
            "alternative_display_type",
            "flags",
            "start_timestamp",
            "stop_timestamp",
        ],
    );
    Ok(part)
}

fn injected_prompt(raw: &Value) -> Result<Value, Error> {
    let text = string_field(raw, "prompt")?.unwrap_or_default();
    let mut part = json!({"kind": "text", "text": text});
    set_meta(&mut part, "injected", true.into());
    for key in ["initial_turn_only", "skip_on_truncated_continuation"] {
        copy_if_present(&mut part, raw, key);
    }
    common(
        &mut part,
        raw,
        &[
            "type",
            "prompt",
            "initial_turn_only",
            "skip_on_truncated_continuation",
            "flags",
            "start_timestamp",
            "stop_timestamp",
        ],
    );
    Ok(part)
}

fn knowledge_part(raw: &Value) -> Result<Value, Error> {
    if !raw.is_object() {
        return Err(invalid());
    }
    let mut part = json!({"kind": "knowledge", "raw_kind": "knowledge"});
    if let Some(text) = string_field(raw, "text")? {
        part["text"] = text.into();
    }
    if let Some(url) = string_field(raw, "url")?.filter(|value| nonempty(value)) {
        part["uri"] = url.into();
    }
    for key in [
        "title",
        "uuid",
        "is_citable",
        "is_missing",
        "links",
        "metadata",
        "prompt_context_metadata",
    ] {
        copy_if_present(&mut part, raw, key);
    }
    common(
        &mut part,
        raw,
        &[
            "type",
            "text",
            "url",
            "title",
            "uuid",
            "is_citable",
            "is_missing",
            "links",
            "metadata",
            "prompt_context_metadata",
            "flags",
            "start_timestamp",
            "stop_timestamp",
        ],
    );
    Ok(part)
}

fn collect_arrays<'a>(
    message: &'a Map<String, Value>,
    content: Option<&'a Map<String, Value>>,
    key: &str,
) -> Result<Vec<&'a Value>, Error> {
    let mut result = Vec::new();
    for object in [Some(message), content].into_iter().flatten() {
        match object.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => result.extend(items.iter()),
            Some(_) => return Err(invalid()),
        }
    }
    Ok(result)
}

/// Normalize one Claude message into portable parts. `doc` supplies staged
/// assets and receives missing-file metadata, artifact records and diagnostics.
/// `conversation_id` and `message_id` are the source identifiers; message
/// references are scoped internally. The returned order is the source block
/// order, followed by attachments, files and the message's voice recording. An
/// empty content list falls back to the message's flat `text` only when no text
/// block supplied the body.
pub fn parts(
    message: &Value,
    doc: &mut Document,
    conversation_id: &str,
    message_id: &str,
) -> Result<Vec<Value>, Error> {
    let object = message.as_object().ok_or_else(invalid)?;
    let content = object.get("content");
    let mut blocks: Vec<&Value> = Vec::new();
    let mut flat: Option<&str> = None;

    match content {
        Some(Value::Array(items)) => blocks.extend(items.iter()),
        Some(Value::String(text)) => flat = Some(text.as_str()),
        Some(value @ Value::Object(inner)) => {
            if inner.contains_key("contentBlocks") {
                match &inner["contentBlocks"] {
                    Value::Null => {}
                    Value::Array(items) => blocks.extend(items.iter()),
                    _ => return Err(invalid()),
                }
                match inner.get("content") {
                    Some(Value::Array(items)) if blocks.is_empty() => {
                        blocks.extend(items.iter());
                    }
                    Some(Value::Array(_)) => {}
                    _ => flat = string_field(value, "content")?,
                }
            } else if inner.get("type").is_some_and(Value::is_string)
                && !inner.contains_key("role")
                && !inner.contains_key("turnInputTokens")
                && !inner.contains_key("authorName")
                && !inner.contains_key("authorAccountUuid")
            {
                // A single typed block, not a snapshot envelope. Its own
                // content is normalized by the block reader.
                blocks.push(value);
            } else if inner.get("content").is_some_and(Value::is_string)
                || inner.contains_key("role")
                || inner.contains_key("turnInputTokens")
                || inner.contains_key("timestamp")
                || inner.contains_key("authorName")
                || inner.contains_key("authorAccountUuid")
                || inner.contains_key("id")
            {
                match inner.get("content") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(text)) => flat = Some(text.as_str()),
                    Some(Value::Array(items)) => blocks.extend(items.iter()),
                    Some(_) => return Err(invalid()),
                }
            } else if let Some(Value::Array(items)) = inner.get("content") {
                blocks.extend(items.iter());
            } else if !inner.is_empty() {
                return Err(invalid());
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(invalid()),
    }

    let content_object = content.and_then(Value::as_object);
    let attachments = collect_arrays(object, content_object, "attachments")?;
    let mut files = collect_arrays(object, content_object, "files")?;
    files.extend(collect_arrays(object, content_object, "files_v2")?);
    let mut seen_files = HashSet::new();
    files.retain(|file| {
        let key = file
            .get("file_uuid")
            .and_then(Value::as_str)
            .filter(|value| nonempty(value))
            .or_else(|| file.get("path").or_else(|| file.get("file_path"))
                .and_then(Value::as_str).filter(|value| nonempty(value)))
            .or_else(|| {
                file.get("file_name")
                    .and_then(Value::as_str)
                    .filter(|value| nonempty(value))
            })
            .map(str::to_owned)
            .unwrap_or_else(|| file.to_string());
        seen_files.insert(key)
    });
    for value in attachments.iter().chain(files.iter()) {
        if !value.is_object() {
            return Err(invalid());
        }
    }

    let catalog = Catalog::new(doc);
    let mut context = Context {
        catalog,
        doc,
        conversation_id,
        message_id,
        missing: 0,
        missing_ids: HashSet::new(),
    };
    let mut result = Vec::new();
    context.blocks_into(&mut result, &blocks, 0)?;
    // Content blocks can create metadata for documents and tool resources.
    // Rebuild the small join index so message attachments and voice files see
    // those rows instead of creating a second one.
    let catalog = Catalog::new(context.doc);
    context.catalog = catalog;
    let has_text = result.iter().any(|part| {
        part["kind"] == "text" && part["text"].is_string() && part["metadata"]["injected"] != true
    });
    if !has_text {
        let text = match flat {
            Some(text) if !text.is_empty() => Some(text),
            _ => string_field(message, "text")?.filter(|text| !text.is_empty()),
        };
        if let Some(text) = text {
            result.push(json!({"kind": "text", "text": text, "raw_kind": "message_text"}));
        }
    }
    context.message_files(&mut result, &attachments, &files)?;
    context.voice_recordings(&mut result);
    context.finish();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use lcb_core::{scoped_id, Blob, Document, Entity};
    use serde_json::{json, Value};

    fn document() -> Document {
        Document::new("claude")
    }

    fn blob(value: &[u8]) -> Blob {
        Blob::from(value.to_vec())
    }

    fn micros(value: &str) -> i64 {
        DateTime::parse_from_rfc3339(value).unwrap().timestamp_micros()
    }

    #[test]
    fn export_blocks_keep_order_known_members_and_artifact_links() {
        let mut doc = document();
        let message = json!({
            "uuid": "m1",
            "sender": "assistant",
            "text": "Lights off. Lock the door.",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "The lock comes last.",
                    "summaries": [{"summary": "Check the order."}],
                    "signature": "opaque-signature",
                    "hidden": false,
                    "start_timestamp": "2026-01-01T00:00:06.000123Z",
                    "stop_timestamp": "2026-01-01T00:00:07.000123Z"
                },
                {
                    "type": "text",
                    "text": "Lights off. ",
                    "citations": [{"details": {"url": "https://example.invalid/a", "title": "A"}}]
                },
                {
                    "type": "tool_use",
                    "id": "tool-lamp",
                    "name": "artifacts",
                    "input": {
                        "id": "lamp-note",
                        "command": "create",
                        "type": "text/markdown",
                        "title": "Closing card",
                        "content": "# Close\n\nLamp off, then lock.\n",
                        "source": "c",
                        "version_uuid": "v1",
                        "md_citations": [{"url": "https://example.invalid/source"}]
                    }
                },
                {
                    "type": "tool_result",
                    "tool_use_id": "tool-lamp",
                    "name": "artifacts",
                    "is_error": false,
                    "content": [{"type": "text", "text": "Card created."}]
                },
                {
                    "type": "text",
                    "text": "Lock the door.",
                    "citations": [{
                        "uuid": "c1",
                        "start_index": 0,
                        "end_index": 4,
                        "details": {"type": "web_search_citation", "url": "https://example.invalid/lock"}
                    }]
                }
            ]
        });
        let result = parts(&message, &mut doc, "c1", "m1").unwrap();
        assert_eq!(result.len(), 5);
        assert_eq!(result[0]["kind"], "reasoning");
        assert_eq!(result[0]["reasoning_type"], "thinking");
        assert_eq!(result[0]["text"], "The lock comes last.");
        assert_eq!(result[0]["created_raw"], "2026-01-01T00:00:06.000123Z");
        assert_eq!(
            result[0]["created_us"],
            json!(micros("2026-01-01T00:00:06.000123Z"))
        );
        assert_eq!(
            result[0]["finished_us"],
            json!(micros("2026-01-01T00:00:07.000123Z"))
        );
        assert_eq!(
            result[0]["metadata"]["summaries"],
            json!([{"summary": "Check the order."}])
        );
        assert_eq!(result[0]["metadata"]["signature"], "opaque-signature");
        assert_eq!(result[0]["metadata"]["hidden"], false);

        assert_eq!(result[1]["kind"], "text");
        assert_eq!(result[1]["text"], "Lights off. ");
        assert_eq!(
            result[1]["metadata"]["citations"][0]["url"],
            "https://example.invalid/a"
        );
        assert_eq!(
            result[1]["metadata"]["citations"][0]["title"],
            "A"
        );

        assert_eq!(result[2]["kind"], "tool");
        assert_eq!(result[2]["name"], "artifacts");
        assert_eq!(result[2]["call_id"], "tool-lamp");
        assert_eq!(result[2]["artifact_id"], "lamp-note");
        assert_eq!(result[2]["metadata"]["artifact"]["command"], "create");
        assert_eq!(result[2]["metadata"]["artifact"]["title"], "Closing card");
        assert_eq!(result[2]["metadata"]["artifact"]["md_citation_count"], 1);
        let input: Value = serde_json::from_str(result[2]["input_json"].as_str().unwrap()).unwrap();
        assert_eq!(input["content"], "# Close\n\nLamp off, then lock.\n");

        assert_eq!(result[3]["kind"], "tool");
        assert_eq!(result[3]["call_id"], "tool-lamp");
        assert_eq!(result[3]["status"], "ok");
        assert_eq!(result[3]["output"][0]["text"], "Card created.");

        assert_eq!(result[4]["text"], "Lock the door.");
        assert_eq!(
            result[4]["metadata"]["citations"][0]["type"],
            "web_search_citation"
        );
        assert_eq!(result[4]["metadata"]["citations"][0]["start"], 0);
        assert_eq!(result[4]["metadata"]["citations"][0]["end"], 4);

        let artifact = doc.find("artifact", "lamp-note").unwrap();
        assert_eq!(artifact.data["kind"], "artifact");
        assert_eq!(artifact.data["payload"]["title"], "Closing card");
        assert_eq!(artifact.data["conversation_id"], "c1");
        assert_eq!(
            artifact.data["message_id"],
            scoped_id("c1", "m1")
        );

        // Re-reading the same message is idempotent for entities and bytes.
        let again = parts(&message, &mut doc, "c1", "m1").unwrap();
        assert_eq!(again, result);
        assert_eq!(doc.of("artifact").count(), 1);
    }

    #[test]
    fn snapshot_blocks_and_flat_fallbacks_never_duplicate_text() {
        let mut doc = document();
        let assistant = json!({
            "uuid": "m2",
            "role": "assistant",
            "content": {
                "id": "shift-a",
                "role": "assistant",
                "content": "At 07:30.",
                "contentBlocks": [
                    {
                        "type": "tool_call",
                        "toolCall": {
                            "id": "shift-tool",
                            "type": "read",
                            "name": "shift_lookup",
                            "input": {"path": "shift.txt"},
                            "output": "Morning shift",
                            "future_member": true
                        }
                    },
                    {"type": "thinking", "text": ""},
                    {"type": "text", "text": "At 07:30."}
                ],
                "timestamp": "2026-01-01T00:00:32.000123Z",
                "turnInputTokens": 22
            }
        });
        let result = parts(&assistant, &mut doc, "c3", "m2").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0]["kind"], "tool");
        assert_eq!(result[0]["call_id"], "shift-tool");
        assert_eq!(result[0]["name"], "shift_lookup");
        assert_eq!(result[0]["output"][0]["text"], "Morning shift");
        assert_eq!(result[0]["metadata"]["tool_type"], "read");
        assert_eq!(result[0]["metadata"]["tool_call"]["future_member"], true);
        assert_eq!(result[1]["kind"], "reasoning");
        assert_eq!(result[1]["text"], "");
        assert_eq!(result[2]["kind"], "text");
        assert_eq!(result[2]["text"], "At 07:30.");

        let user = json!({
            "uuid": "m3",
            "role": "user",
            "content": {"content": "When does the morning shift start?", "contentBlocks": []}
        });
        let result = parts(&user, &mut doc, "c3", "m3").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["kind"], "text");
        assert_eq!(result[0]["text"], "When does the morning shift start?");

        let differing = json!({
            "uuid": "m4",
            "role": "assistant",
            "content": {
                "content": "Lights off. Lock the door.",
                "contentBlocks": [{"type": "text", "text": "Lights off. "}]
            }
        });
        let result = parts(&differing, &mut doc, "c3", "m4").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["text"], "Lights off. ");
    }

    #[test]
    fn attachments_pair_with_files_and_missing_bytes_keep_metadata() {
        let mut doc = document();
        let message = json!({
            "uuid": "m5",
            "sender": "human",
            "text": "Read this.",
            "content": [{"type": "text", "text": "Read this."}],
            "attachments": [{
                "file_name": "requirements.txt",
                "file_size": 120,
                "file_type": "txt",
                "extracted_content": "Switch off the lamp before locking up.",
                "id": "attachment-1",
                "created_at": "2026-01-01T00:00:02.000123Z"
            }],
            "files": [{"file_uuid": "cf-1", "file_name": "requirements.txt"}]
        });
        let result = parts(&message, &mut doc, "c1", "m5").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["text"], "Read this.");
        let file = &result[1];
        assert_eq!(file["kind"], "file");
        assert_eq!(file["raw_kind"], "file");
        assert_eq!(file["name"], "requirements.txt");
        assert_eq!(file["mime"], "text/plain");
        assert_eq!(file["asset_id"], "cf-1");
        assert_eq!(file["unavailable"], true);
        assert!(file.get("text").is_none());
        assert_eq!(
            file["metadata"]["extracted_content"],
            "Switch off the lamp before locking up."
        );
        assert_eq!(file["metadata"]["file_uuid"], "cf-1");
        assert_eq!(file["metadata"]["size"], 120);
        assert_eq!(file["metadata"]["attachment_id"], "attachment-1");

        let asset = doc.find("asset", "cf-1").unwrap();
        assert_eq!(asset.data["name"], "requirements.txt");
        assert_eq!(asset.data["size"], 120);
        assert_eq!(asset.data["unavailable"], true);
        assert_eq!(asset.data["message_id"], scoped_id("c1", "m5"));
        assert!(doc.diagnostics.iter().any(|item| {
            item.code == "source_file_missing"
                && item.severity == lcb_core::Severity::Info
        }));

        let diagnostics = doc.diagnostics.len();
        let again = parts(&message, &mut doc, "c1", "m5").unwrap();
        assert_eq!(again, result);
        assert_eq!(doc.diagnostics.len(), diagnostics);
        assert_eq!(doc.of("asset").count(), 1);
    }

    #[test]
    fn assets_match_by_uuid_name_and_documented_voice_path() {
        let mut doc = document();
        doc.add_asset("cf-2", "uploads/notes.txt", blob(b"notes"))
            .unwrap();
        doc.add_asset(
            "voice_recordings/m6.wav",
            "voice_recordings/m6.wav",
            blob(b"RIFF"),
        )
        .unwrap();
        doc.add_asset("uploads/diagram.png", "uploads/diagram.png", blob(b"png"))
            .unwrap();

        let message = json!({
            "uuid": "m6",
            "sender": "human",
            "text": "",
            "content": [
                {"type": "document", "file_uuid": "cf-2", "title": "Brief"},
                {"type": "text", "text": "See the brief."}
            ],
            "attachments": [{
                "file_name": "diagram.png",
                "file_type": "image/png",
                "extracted_content": "A labelled diagram."
            }],
            "files": [{"file_uuid": "cf-2", "file_name": "notes.txt", "file_kind": "document"}]
        });
        let result = parts(&message, &mut doc, "c1", "m6").unwrap();
        assert_eq!(result.len(), 4);
        assert_eq!(result[0]["kind"], "file");
        assert_eq!(result[0]["asset_id"], "cf-2");
        assert_eq!(result[0]["uri"], "uploads/notes.txt");
        assert_eq!(result[0]["name"], "notes.txt");
        assert_eq!(result[0]["metadata"]["title"], "Brief");
        assert_eq!(result[0]["metadata"]["file_kind"], "document");
        assert!(result[0].get("unavailable").is_none());

        assert_eq!(result[1]["kind"], "text");
        assert_eq!(result[1]["text"], "See the brief.");

        assert_eq!(result[2]["kind"], "image");
        assert_eq!(result[2]["asset_id"], "uploads/diagram.png");
        assert_eq!(result[2]["mime"], "image/png");
        assert_eq!(
            result[2]["metadata"]["extracted_content"],
            "A labelled diagram."
        );

        assert_eq!(result[3]["kind"], "audio");
        assert_eq!(result[3]["raw_kind"], "voice");
        assert_eq!(result[3]["asset_id"], "voice_recordings/m6.wav");
        assert_eq!(result[3]["mime"], "audio/wav");
        assert!(!doc
            .diagnostics
            .iter()
            .any(|item| item.code == "source_file_missing"));
    }

    #[test]
    fn uuid_metadata_joins_a_blob_keyed_by_member_name() {
        let mut doc = document();
        doc.push(Entity::new(
            "asset",
            "cf-split",
            json!({
                "entry": "uploads/photo.png",
                "name": "photo.png",
                "size": 4,
                "unavailable": true
            }),
        ))
        .unwrap();
        doc.assets
            .insert("uploads/photo.png".into(), blob(b"PNG!"));
        let message = json!({
            "uuid": "m14",
            "sender": "human",
            "text": "",
            "content": [],
            "files": [{"file_uuid": "cf-split", "file_name": "photo.png"}]
        });
        let result = parts(&message, &mut doc, "c1", "m14").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["kind"], "image");
        assert_eq!(result[0]["asset_id"], "uploads/photo.png");
        assert_eq!(result[0]["mime"], "image/png");
        assert_eq!(result[0]["name"], "photo.png");
        assert_eq!(result[0]["metadata"]["file_uuid"], "cf-split");
        assert!(result[0].get("unavailable").is_none());
        assert!(!doc
            .diagnostics
            .iter()
            .any(|item| item.code == "source_file_missing"));
    }

    #[test]
    fn tool_outputs_preserve_knowledge_and_local_resources() {
        let mut doc = document();
        let message = json!({
            "uuid": "m7",
            "sender": "assistant",
            "text": "",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "tool-9",
                "name": "search",
                "is_error": false,
                "content": [
                    {
                        "type": "knowledge",
                        "text": "Snippet from the page.",
                        "title": "Page",
                        "url": "https://example.invalid/page",
                        "is_citable": true,
                        "is_missing": false,
                        "links": [{"url": "https://example.invalid/link"}]
                    },
                    {
                        "type": "local_resource",
                        "file_path": "/tmp/out.md",
                        "mime_type": "text/markdown",
                        "name": "out.md",
                        "uuid": "lr-1"
                    }
                ]
            }]
        });
        let result = parts(&message, &mut doc, "c1", "m7").unwrap();
        assert_eq!(result.len(), 1);
        let output = result[0]["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["kind"], "knowledge");
        assert_eq!(output[0]["text"], "Snippet from the page.");
        assert_eq!(output[0]["uri"], "https://example.invalid/page");
        assert_eq!(output[0]["metadata"]["title"], "Page");
        assert_eq!(output[0]["metadata"]["is_citable"], true);
        assert_eq!(output[1]["kind"], "file");
        assert_eq!(output[1]["uri"], "/tmp/out.md");
        assert_eq!(output[1]["mime"], "text/markdown");
        assert_eq!(output[1]["name"], "out.md");
        assert_eq!(output[1]["unavailable"], true);
        assert_eq!(output[1]["asset_id"], "lr-1");
        let asset = doc.find("asset", "lr-1").unwrap();
        assert_eq!(asset.data["name"], "out.md");
        assert_eq!(asset.data["unavailable"], true);
        assert!(doc.diagnostics.iter().any(|item| {
            item.code == "source_file_missing" && item.count == 1
        }));
    }

    #[test]
    fn null_tool_ids_pair_positionally_without_inventing_identifiers() {
        let mut doc = document();
        let message = json!({
            "uuid": "m8",
            "sender": "assistant",
            "text": "",
            "content": [
                {
                    "type": "tool_use",
                    "id": null,
                    "name": "artifacts",
                    "input": {
                        "id": "art-null",
                        "command": "create",
                        "title": "Untitled",
                        "content": "Body"
                    }
                },
                {
                    "type": "tool_result",
                    "tool_use_id": null,
                    "name": "artifacts",
                    "is_error": true,
                    "content": [{"type": "text", "text": "denied"}]
                }
            ]
        });
        let result = parts(&message, &mut doc, "c1", "m8").unwrap();
        assert_eq!(result.len(), 2);
        assert!(result[0].get("call_id").is_none());
        assert!(result[1].get("call_id").is_none());
        assert_eq!(result[1]["name"], "artifacts");
        assert_eq!(result[1]["status"], "error");
        assert_eq!(result[1]["output"][0]["text"], "denied");
        assert_eq!(result[1]["artifact_id"], "art-null");
        assert_eq!(doc.find("artifact", "art-null").unwrap().data["payload"]["content"], "Body");
    }

    #[test]
    fn later_artifact_commands_do_not_replace_the_first_snapshot() {
        let mut doc = document();
        let first = json!({
            "uuid": "m9",
            "sender": "assistant",
            "text": "",
            "content": [{
                "type": "tool_use",
                "id": "tool-a",
                "name": "artifacts",
                "input": {
                    "id": "art-edit",
                    "command": "create",
                    "title": "First",
                    "content": "one",
                    "version_uuid": "v1"
                }
            }]
        });
        parts(&first, &mut doc, "c1", "m9").unwrap();
        let second = json!({
            "uuid": "m10",
            "sender": "assistant",
            "text": "",
            "content": [{
                "type": "tool_use",
                "id": "tool-b",
                "name": "artifacts",
                "input": {
                    "id": "art-edit",
                    "command": "rewrite",
                    "title": "Second",
                    "content": "two",
                    "version_uuid": "v2"
                }
            }]
        });
        let result = parts(&second, &mut doc, "c1", "m10").unwrap();
        assert_eq!(result[0]["metadata"]["artifact"]["command"], "rewrite");
        assert_eq!(doc.of("artifact").count(), 1);
        let artifact = doc.find("artifact", "art-edit").unwrap();
        assert_eq!(artifact.data["payload"]["content"], "one");
        assert_eq!(artifact.data["payload"]["version_uuid"], "v1");
    }

    #[test]
    fn repeated_artifact_slugs_in_distinct_conversations_stay_separate() {
        let mut doc = document();
        let message = |mid: &str, content: &str| {
            json!({
                "uuid": mid,
                "sender": "assistant",
                "text": "",
                "content": [{
                    "type": "tool_use",
                    "id": "tool",
                    "name": "artifacts",
                    "input": {
                        "id": "card",
                        "command": "create",
                        "title": mid,
                        "content": content
                    }
                }]
            })
        };
        let first = parts(&message("m1", "one"), &mut doc, "c1", "m1").unwrap();
        let second = parts(&message("m2", "two"), &mut doc, "c2", "m2").unwrap();
        assert_eq!(first[0]["artifact_id"], "card");
        assert_eq!(doc.of("artifact").count(), 2);
        assert_eq!(
            doc.find("artifact", "card").unwrap().data["payload"]["content"],
            "one"
        );
        let scoped = scoped_id("c2", "card");
        assert_eq!(second[0]["artifact_id"], scoped);
        let entity = doc.find("artifact", &scoped).unwrap();
        assert_eq!(entity.data["payload"]["content"], "two");
        assert_eq!(entity.data["original_id"], "card");
        assert_eq!(entity.data["conversation_id"], "c2");
    }

    #[test]
    fn unknown_blocks_and_unmodelled_members_are_retained() {
        let mut doc = document();
        let message = json!({
            "uuid": "m11",
            "sender": "assistant",
            "text": "",
            "content": [
                {
                    "type": "tool_use",
                    "id": "t1",
                    "name": "web_search",
                    "input": "{\"query\":\"lamp\"}",
                    "message": "Searching",
                    "display_content": {"type": "text", "text": "Searching"},
                    "tool_origin": "first_party",
                    "future_member": {"keep": true}
                },
                {"type": "future_block", "payload": {"a": 1}, "flags": null}
            ]
        });
        let result = parts(&message, &mut doc, "c1", "m11").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["kind"], "tool");
        assert_eq!(result[0]["input_json"], "{\"query\":\"lamp\"}");
        assert_eq!(result[0]["metadata"]["message"], "Searching");
        assert_eq!(
            result[0]["metadata"]["display_content"],
            json!({"type": "text", "text": "Searching"})
        );
        assert_eq!(result[0]["metadata"]["tool_origin"], "first_party");
        assert_eq!(
            result[0]["native"]["future_member"],
            json!({"keep": true})
        );
        assert_eq!(result[1]["kind"], "raw");
        assert_eq!(result[1]["raw_kind"], "future_block");
        assert!(result[1]["raw_payload"]
            .as_str()
            .unwrap()
            .contains("\"payload\":{\"a\":1}"));
    }

    #[test]
    fn malformed_known_members_fail_without_partial_parts() {
        for message in [
            json!({"sender": "assistant", "content": 42}),
            json!({"sender": "assistant", "content": [{"type": "text"}]}),
            json!({"sender": "assistant", "content": [{"type": "text", "text": "x"}], "attachments": {}}),
            json!({"sender": "assistant", "content": {"contentBlocks": {}}}),
            json!({
                "sender": "assistant",
                "content": [{"type": "tool_result", "content": [{"type": 1}]}]
            }),
            json!({"sender": "assistant", "content": [{"type": "tool_use", "input": {}, "name": 3}]}),
            json!({"sender": "assistant", "content": [{"type": "thinking", "thinking": 3}]}),
            json!({"sender": "human", "content": [{"type": "voice_note", "text": 3}]}),
            json!({
                "sender": "assistant",
                "content": [{"type": "injected_prompt_block", "prompt": 3}]
            })
        ] {
            let mut doc = document();
            let error = parts(&message, &mut doc, "c1", "m12").unwrap_err();
            assert_eq!(error.code, "input.invalid");
            assert!(doc.entities.is_empty());
        }
    }

    #[test]
    fn identityless_attachment_reports_missing_bytes_once() {
        let mut doc = document();
        let message = json!({
            "uuid": "m15",
            "sender": "human",
            "text": "",
            "content": [],
            "attachments": [{
                "file_type": "txt",
                "extracted_content": "Inline extraction."
            }]
        });
        let first = parts(&message, &mut doc, "c1", "m15").unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["kind"], "file");
        assert_eq!(first[0]["mime"], "text/plain");
        assert_eq!(first[0]["raw_kind"], "attachment");
        assert_eq!(first[0]["unavailable"], true);
        assert!(first[0].get("asset_id").is_none());
        assert_eq!(
            first[0]["metadata"]["extracted_content"],
            "Inline extraction."
        );
        assert_eq!(doc.diagnostics.len(), 1);
        let second = parts(&message, &mut doc, "c1", "m15").unwrap();
        assert_eq!(second, first);
        assert_eq!(doc.diagnostics.len(), 1);
        assert!(doc.entities.is_empty());
    }

    #[test]
    fn voice_note_block_keeps_transcript_and_title() {
        let mut doc = document();
        let message = json!({
            "uuid": "m13",
            "sender": "human",
            "text": "",
            "content": [{
                "type": "voice_note",
                "title": "Note",
                "text": "Lamp off before locking.",
                "start_timestamp": "2026-01-01T00:00:01.000123Z"
            }]
        });
        let result = parts(&message, &mut doc, "c1", "m13").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["kind"], "text");
        assert_eq!(result[0]["raw_kind"], "voice_note");
        assert_eq!(result[0]["text"], "Lamp off before locking.");
        assert_eq!(result[0]["metadata"]["title"], "Note");
        assert_eq!(result[0]["metadata"]["voice_note"], true);
    }
}
