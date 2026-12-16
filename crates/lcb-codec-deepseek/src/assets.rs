//! Bind file identities to the original, relative export paths. A filename,
//! matching basename or remote URL is never evidence of a local payload.
use crate::{conflict, invalid, nonempty, source::Source, timestamp};
use lcb_core::{Blob, Diagnostic, Document, Entity, Error};
use lcb_storage::canonical_member_name;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) struct Assets<'a> {
    source: &'a Source,
    ids: HashMap<String, usize>,
    paths: HashMap<String, usize>,
    rows: Vec<Entity>,
    payloads: HashMap<usize, Blob>,
}

fn image_type(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") { Some("image/png") }
    else if header.starts_with(&[0xff, 0xd8, 0xff]) { Some("image/jpeg") }
    else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") { Some("image/gif") }
    else if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") { Some("image/webp") }
    else if header.starts_with(b"BM") { Some("image/bmp") }
    else if header.starts_with(b"II*\0") || header.starts_with(b"MM\0*") { Some("image/tiff") }
    else if matches!(header.get(4..12), Some(b"ftypavif" | b"ftypavis")) { Some("image/avif") }
    else { None }
}

fn file_kind(mime: &str) -> &'static str {
    match mime.split('/').next() {
        Some("image") => "image",
        Some("video") => "video",
        Some("audio") => "audio",
        _ => "file",
    }
}

fn path<'a>(file: &'a Value, cid: &str, v3: bool) -> Result<Option<&'a str>, Error> {
    let Some(value) = file.get("export_path") else { return Ok(None); };
    if value.is_null() || value == "" { return Ok(None); }
    let path = nonempty(value)?;
    if canonical_member_name(path)? != path { return Err(invalid()); }
    let in_session = path.strip_prefix("chat_sessions/")
        .and_then(|s| s.strip_prefix(cid)).and_then(|s| s.strip_prefix("_files/"))
        .is_some_and(|s| !s.is_empty() && !s.contains('/'));
    if !in_session && (v3 || !path.starts_with("files/")) { return Err(conflict()); }
    Ok(Some(path))
}

impl<'a> Assets<'a> {
    pub fn new(source: &'a Source) -> Self {
        Self {source, ids: HashMap::new(), paths: HashMap::new(), rows: Vec::new(), payloads: HashMap::new()}
    }

    pub fn claimed(&self, path: &str) -> bool {
        self.paths.contains_key(path)
    }

    fn attach(&mut self, index: usize, path: &str, blob: &Blob) -> Result<(), Error> {
        let data = &mut self.rows[index].data;
        if data["size"].as_u64().is_some_and(|n| n != blob.len()) { return Err(conflict()); }
        let hash = blob.sha256()?;
        if let Some(existing) = data["sha256"].as_str() {
            if existing != hash { return Err(conflict()); }
            return Ok(());
        }
        if let Some(mime) = image_type(&blob.read_at(0, 12)?) {
            if data["is_image"] != false {
                data["mime"] = mime.into();
                data["kind"] = "image".into();
            }
        }
        data["size"] = blob.len().into();
        data["sha256"] = hash.into();
        data["entry"] = path.into();
        data["source_member"] = self.source.member(path).into();
        self.payloads.insert(index, blob.clone());
        Ok(())
    }

    pub fn reference(&mut self, cid: &str, mid: &str, file: &Value, v3: bool) -> Result<Value, Error> {
        let id = nonempty(&file["id"])?;
        let name = file["file_name"].as_str().ok_or_else(invalid)?;
        let size = file["file_size"].as_u64().ok_or_else(invalid)?;
        let path = path(file, cid, v3)?;
        let mime = file.get("mime_type").or_else(|| file.get("mime")).and_then(Value::as_str);
        let kind = match file.get("is_image") {
            Some(Value::Bool(true)) => "image",
            Some(Value::Bool(false)) => "file",
            None if !v3 => file_kind(mime.unwrap_or_default()),
            _ => return Err(invalid()),
        };
        for key in ["token_usage", "width", "height"] {
            if !file[key].is_null() && !file[key].is_u64() { return Err(invalid()); }
        }
        let index = if let Some(&i) = self.ids.get(id) {
            let data = &mut self.rows[i].data;
            // The same original may be exported to multiple session folders.
            // Only the physical path is allowed to differ for a repeated ID.
            let known = data["native"].as_object().ok_or_else(invalid)?;
            let next = file.as_object().ok_or_else(invalid)?;
            if known.iter().any(|(k,v)| k != "export_path" && next.get(k) != Some(v))
                || next.keys().any(|k| k != "export_path" && !known.contains_key(k)) { return Err(conflict()); }
            let links = data["message_ids"].as_array_mut().ok_or_else(invalid)?;
            if links.last().is_none_or(|link| link != mid) { links.push(mid.into()); }
            i
        } else {
            let mut data = json!({
                "kind":kind, "original_id":file["id"], "name":name, "size":size,
                "conversation_id":cid, "message_id":mid, "message_ids":[mid], "native":file
            });
            for key in ["token_usage", "width", "height", "is_image", "export_path"] {
                if let Some(value) = file.get(key) { data[key] = value.clone(); }
            }
            if let Some(mime) = mime { data["mime"] = mime.into(); }
            if let Some(when) = file.get("inserted_at") { timestamp(&mut data, "created", when, v3)?; }
            let i = self.rows.len();
            self.ids.insert(id.to_owned(), i);
            self.rows.push(Entity::new("asset", id, data));
            i
        };
        if let Some(path) = path {
            if let Some(previous) = self.paths.insert(path.to_owned(), index) {
                if previous != index { return Err(conflict()); }
            } else if let Some(blob) = self.source.files.get(path) {
                self.attach(index, path, blob)?;
            }
        }
        Ok(json!({"kind":kind, "asset_id":id, "name":name, "size":size, "export_path":path}))
    }

    // An original without a matching FILE record is still an inspectable
    // resource. Keep its own identity; do not synthesize a message or attach
    // the bytes to an unrelated metadata-only item with a similar name.
    pub fn unlinked(&mut self, path: &str, blob: &Blob) -> Result<(), Error> {
        let index = self.rows.len();
        let id = format!("member:{path}");
        let name = path.rsplit('/').next().ok_or_else(invalid)?;
        self.rows.push(Entity::new("asset", id, json!({"kind":"file", "name":name, "unlinked":true})));
        self.attach(index, path, blob)
    }

    pub fn finish(mut self, doc: &mut Document) -> Result<(), Error> {
        if self.rows.is_empty() { return Ok(()); }
        doc.scope.insert("files".into());
        for (i, asset) in self.rows.iter_mut().enumerate() {
            if let Some(blob) = self.payloads.remove(&i) {
                doc.assets.insert(asset.id.clone(), blob);
            } else {
                asset.data["unavailable"] = true.into();
                doc.diagnostics.push(Diagnostic::info("source_file_missing", "attachment",
                    "DeepSeek supplied an attachment reference without a payload."));
            }
        }
        // Resolve after seeing all sessions: another reference to this same
        // underlying file may have supplied the original.
        for message in doc.entities.iter_mut().filter(|e| e.kind == "message") {
            for part in message.data["parts"].as_array_mut().ok_or_else(invalid)? {
                let Some(&i) = part["asset_id"].as_str().and_then(|id| self.ids.get(id)) else { continue; };
                let asset = &self.rows[i].data;
                for key in ["kind", "mime", "unavailable", "width", "height"] {
                    if let Some(value) = asset.get(key) { part[key] = value.clone(); }
                }
                if let Some(entry) = asset.get("entry") { part["uri"] = entry.clone(); }
                else if part["export_path"].is_string() { part["uri"] = part["export_path"].clone(); }
            }
        }
        for asset in self.rows { doc.push(asset)?; }
        Ok(())
    }
}
