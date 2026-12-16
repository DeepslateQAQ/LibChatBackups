//! Join exported file identities, never user-visible names. The library,
//! message attachments and content pointers are independent, partial indexes.
use crate::{conflict, invalid, layout::Member, nonempty};
use lcb_core::{scoped_id, Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Catalog {
    rows: Vec<Entity>,
    ids: HashMap<String, usize>,
    library_ids: HashMap<String, String>,
    generations: HashMap<String, String>,
    members: Vec<Member>,
}

fn bind(index: &mut HashMap<String, String>, key: &str, id: &str) -> Result<(), Error> {
    if let Some(existing) = index.get(key) {
        if existing != id { return Err(conflict()) }
    } else {
        index.insert(key.into(), id.into());
    }
    Ok(())
}

fn filename(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

pub(super) fn attachment_member(member: &Member) -> bool {
    member.name.split_once('/').is_some_and(|(directory, _)| {
        matches!(directory, "attachments" | "assets" | "files" | "images" | "audio" | "video")
    }) || member.source.split_once("!/").is_some_and(|(volume, _)| {
        filename(volume).starts_with("Files__")
    })
}

fn file_token(name: &str) -> bool {
    name.starts_with("file-") || name.starts_with("file_")
}

fn generation(raw: &Value) -> Option<&str> {
    nonempty(&raw["metadata"]["dalle"]["gen_id"])
        .or_else(|| nonempty(&raw["metadata"]["generation"]["gen_id"]))
        .or_else(|| nonempty(&raw["image_gen_generation_id"]))
        .or_else(|| nonempty(&raw["generation_id"]))
}

fn set(data: &mut Value, field: &str, value: &Value) -> Result<(), Error> {
    if value.is_null() { return Ok(()) }
    if data[field].is_null() { data[field] = value.clone(); }
    else if data[field] != *value { return Err(conflict()) }
    Ok(())
}

fn media_kind(data: &Value) -> &'static str {
    let mime = data["mime"].as_str().unwrap_or_default();
    if mime.starts_with("image/") || data["kind"] == "image" { "image" }
    else if mime.starts_with("audio/") || data["kind"] == "audio" { "audio" }
    else if mime.starts_with("video/") || data["kind"] == "video" { "video" }
    else { "file" }
}

fn mime_for(name: &str, header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") { return Some("image/png") }
    if header.starts_with(b"\xff\xd8\xff") { return Some("image/jpeg") }
    if header.starts_with(b"GIF8") { return Some("image/gif") }
    if header.starts_with(b"%PDF-") { return Some("application/pdf") }
    if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP") { return Some("image/webp") }
    if header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WAVE") { return Some("audio/wav") }
    Some(match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "png" => "image/png", "jpeg" | "jpg" => "image/jpeg", "webp" => "image/webp",
        "gif" => "image/gif", "svg" => "image/svg+xml", "pdf" => "application/pdf",
        "wav" => "audio/wav", "ogg" => "audio/ogg", "mp3" => "audio/mpeg", "m4a" => "audio/mp4",
        "mp4" => "video/mp4", "webm" => "video/webm", "txt" => "text/plain", "md" => "text/markdown",
        "csv" => "text/csv", "json" => "application/json", "zip" => "application/zip",
        _ => return None,
    })
}

impl Catalog {
    fn row(&mut self, id: &str) -> &mut Value {
        let index = if let Some(&index) = self.ids.get(id) { index } else {
            let index = self.rows.len();
            self.rows.push(Entity::new("asset", id, json!({"original_id":id, "native":{}})));
            self.ids.insert(id.into(), index);
            index
        };
        &mut self.rows[index].data
    }

    pub fn payload(&mut self, file: Member) { self.members.push(file); }

    pub fn name(&mut self, key: &str, name: &str, source: &str) -> Result<(), Error> {
        let id = filename(key).strip_suffix(".dat").unwrap_or_else(|| filename(key));
        if id.is_empty() { return Err(invalid()) }
        let data = self.row(id);
        set(&mut data["native"], "mapped_name", &Value::from(name))?;
        data["native"]["name_source"] = source.into();
        data["native"]["name_key"] = key.into();
        if data["name"].is_null() { data["name"] = filename(name).into(); }
        Ok(())
    }

    pub fn library(&mut self, row: Value, source: &str, index: usize) -> Result<(), Error> {
        let library = nonempty(&row["id"]["id"]).or_else(|| nonempty(&row["id"]));
        let id = nonempty(&row["file_id"]).or(library).ok_or_else(invalid)?;
        if let Some(library) = library { bind(&mut self.library_ids, library, id)?; }
        if let Some(generation) = generation(&row) { bind(&mut self.generations, generation, id)?; }
        let data = self.row(id);
        if let Some(previous) = data["native"].get("library") {
            if previous != &row { return Err(conflict()) }
            data["native"]["library_sources"].as_array_mut().ok_or_else(invalid)?
                .push(json!({"member":source,"index":index}));
            return Ok(());
        }
        for (source, key) in [("file_name", "name"), ("mime_type", "mime"), ("file_size_bytes", "declared_size"),
            ("origination_message_id", "origination_message_id"), ("origination_thread_id", "conversation_id"),
            ("library_artifact_type", "artifact_type"), ("library_file_category", "category")] {
            if let Some(value) = row.get(source) { data[key] = value.clone(); }
        }
        if let Some(generation) = generation(&row) { data["generation_id"] = generation.into(); }
        if let Some(library) = library { data["library_file_id"] = library.into(); }
        if let Some(value) = ["created_at", "record_creation_time", "version_created_at", "file_processed_time"]
            .iter().find_map(|key| row.get(*key).filter(|v| !v.is_null())) {
            data["created_raw"] = value.clone();
            if let Some(ms) = lcb_core::parse_ms(value) { data["created_ms"] = ms.into(); }
            if let Some(date) = value.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) {
                data["created_us"] = date.timestamp_micros().into();
            }
        }
        data["native"]["library_sources"] = json!([{"member":source,"index":index}]);
        data["native"]["library"] = row;
        Ok(())
    }

    /// Return a portable reference. Inline pointers keep their position while
    /// metadata-only attachments will be appended once by the message reader.
    pub fn reference(&mut self, raw: &Value, hint: &str) -> Result<Value, Error> {
        let pointer = nonempty(&raw["asset_pointer"]);
        let token = pointer.and_then(|s| s.strip_prefix("sediment://").or_else(|| s.strip_prefix("file-service://"))
            .or_else(|| (!s.contains("://")).then_some(s))).filter(|s| !s.is_empty());
        let generation = generation(raw);
        let library = nonempty(&raw["library_file_id"]);
        let id = nonempty(&raw["file_id"]).or(token).or_else(|| nonempty(&raw["id"]))
            .or_else(|| library.and_then(|key| self.library_ids.get(key).map(String::as_str)))
            .or_else(|| generation.and_then(|key| self.generations.get(key).map(String::as_str)))
            .or(library).or(generation);
        let Some(id) = id else {
            if let Some(uri) = pointer.or_else(|| nonempty(&raw["url"])) {
                return Ok(json!({"kind":hint, "uri":uri, "unavailable":true}));
            }
            return Err(invalid());
        };
        let id = self.library_ids.get(id).map(String::as_str).unwrap_or(id).to_owned();
        if let Some(library) = library { bind(&mut self.library_ids, library, &id)?; }
        if let Some(generation) = generation { bind(&mut self.generations, generation, &id)?; }
        let data = self.row(&id);
        for (field, key) in [("name", "name"), ("file_name", "name"), ("mime_type", "mime"),
            ("size_bytes", "declared_size"), ("size", "declared_size"), ("library_file_id", "library_file_id")] {
            if data[key].is_null() && !raw[field].is_null() { data[key] = raw[field].clone(); }
        }
        if hint != "file" { data["kind"] = hint.into(); }
        if let Some(generation) = generation { set(data, "generation_id", &Value::from(generation))?; }
        let mut part = json!({"kind":media_kind(data), "asset_id":id});
        if let Some(pointer) = pointer { part["uri"] = pointer.into(); }
        for field in ["width", "height", "duration", "metadata"] {
            if let Some(v) = raw.get(field) { part[field] = v.clone(); }
        }
        Ok(part)
    }

    // Only parse known generated image paths or the delimited file token. A
    // coincidental suffix, extension or original name is never an identity.
    fn resolve(&self, name: &str) -> Option<(String, Option<String>)> {
        let base = filename(name);
        let stem = base.rsplit_once('.').map_or(base, |(s, _)| s);
        if name.starts_with("dalle-generations/") {
            let key = self.generations.get(stem).map(String::as_str).unwrap_or(stem);
            return Some((key.into(), None));
        }
        if self.ids.contains_key(stem) { return Some((stem.into(), None)); }
        if let Some(id) = self.library_ids.get(stem) { return Some((id.clone(), None)); }
        if let Some(suffix) = stem.strip_prefix("file-").or_else(|| stem.strip_prefix("file_")) {
            let alias = format!("file{}{suffix}", if stem.starts_with("file-") { '_' } else { '-' });
            if self.ids.contains_key(&alias) { return Some((alias, None)); }
        }
        if file_token(base) {
            if base.ends_with(".dat") { return Some((stem.into(), None)); }
            // Classic exports use file-ID-original.ext, including names with
            // dashes. Prefer the longest exact known ID over lexical splitting.
            let mut boundary = None;
            for (i, _) in base.match_indices('-').filter(|(i, _)| *i > 5) {
                let known = self.ids.contains_key(&base[..i]);
                if known || boundary.is_none() { boundary = Some(i); }
            }
            if let Some(i) = boundary { return Some((base[..i].into(), Some(base[i + 1..].into()))) }
            return Some((stem.into(), None));
        }
        if name.contains("/audio/") || name.starts_with("audio/") { return Some((stem.into(), None)) }
        None
    }

    fn join_bytes(&mut self, doc: &mut Document) -> Result<(), Error> {
        let mut used = HashSet::new();
        for member in std::mem::take(&mut self.members) {
            let Some((id, original)) = self.resolve(&member.name) else {
                // A packaged attachment bundle keeps every payload it carries,
                // even when the name is not one of ChatGPT's file identities.
                // An unrelated selected file is still never published.
                if !attachment_member(&member) {
                    doc.diagnostics.push(Diagnostic::info("unknown_member", "file",
                        "A member outside the recognized ChatGPT file layouts was not attached.")
                        .at("member", &member.source, "content"));
                    continue;
                }
                // The name is not interpretable as one of ChatGPT's file
                // identities, but its bytes are still export content: stage
                // them under a member-scoped id and keep the provenance.
                let id = scoped_id("member", &member.source);
                let digest = member.blob.sha256()?;
                let size = member.blob.len();
                let name = filename(&member.name).to_owned();
                let mime = mime_for(&name, &member.blob.read_at(0, 16)?);
                let data = self.row(&id);
                data["entry"] = member.name.clone().into();
                data["source_member"] = member.source.clone().into();
                data["name"] = name.into();
                data["sha256"] = digest.into();
                data["size"] = size.into();
                if let Some(mime) = mime { data["mime"] = mime.into(); }
                data["native"]["members"] = json!([member.source]);
                data["native"]["unknown_member"] = true.into();
                doc.assets.insert(id, member.blob);
                doc.diagnostics.push(Diagnostic::info("unknown_member", "file",
                    "A member outside the recognized ChatGPT file layouts was kept by entry.")
                    .at("member", &member.source, "content"));
                continue;
            };
            let data = self.row(&id);
            let digest = member.blob.sha256()?;
            if !data["sha256"].is_null() {
                if data["sha256"] != digest { return Err(conflict()) }
                data["native"]["members"].as_array_mut().ok_or_else(invalid)?.push(member.source.into());
                continue;
            }
            if !used.insert(member.name.to_lowercase()) { return Err(conflict()) }
            if data["name"].is_null() {
                data["name"] = original.unwrap_or_else(|| filename(&member.name).into()).into();
            }
            if member.name.starts_with("dalle-generations/") && data["generation_id"].is_null() {
                if let Some((stem, _)) = filename(&member.name).rsplit_once('.') { data["generation_id"] = stem.into(); }
                data["kind"] = "image".into();
            }
            if data["mime"].is_null() {
                if let Some(mime) = mime_for(data["name"].as_str().unwrap_or_default(), &member.blob.read_at(0, 16)?) {
                    data["mime"] = mime.into();
                }
            }
            data["entry"] = member.name.into();
            data["source_member"] = member.source.clone().into();
            data["native"]["members"] = json!([member.source]);
            data["sha256"] = digest.into();
            data["size"] = member.blob.len().into();
            doc.assets.insert(id, member.blob);
        }
        Ok(())
    }

    fn link(&mut self, doc: &mut Document) -> Result<(), Error> {
        let mut origins: HashMap<String, Vec<usize>> = HashMap::new();
        // Some library records supply the producing message but no thread.
        // Message IDs are scoped, so only a unique owner can fill that gap.
        let mut owners = HashMap::new();
        if self.rows.iter().any(|asset| asset.data["conversation_id"].is_null()
            && nonempty(&asset.data["origination_message_id"]).is_some()) {
            for message in doc.entities.iter().filter(|entity| entity.kind == "message") {
                if let Some(mid) = nonempty(&message.data["original_id"]) {
                    owners.entry(mid).and_modify(|owner| *owner = None)
                        .or_insert_with(|| nonempty(&message.data["conversation_id"]));
                }
            }
        }
        for (index, asset) in self.rows.iter_mut().enumerate() {
            let data = &mut asset.data;
            if data["mime"].is_null() {
                if let Some(mime) = data["name"].as_str().and_then(|name| mime_for(name, &[])) { data["mime"] = mime.into(); }
            }
            data["kind"] = media_kind(data).into();
            if !doc.assets.contains_key(&asset.id) {
                data["unavailable"] = true.into();
                if data["declared_size"].is_u64() { data["size"] = data["declared_size"].take(); }
                doc.diagnostics.push(Diagnostic::info("source_file_missing", "attachment",
                    "ChatGPT supplied an attachment reference without a payload."));
            }
            if data["conversation_id"].is_null() {
                if let Some(cid) = nonempty(&data["origination_message_id"]).and_then(|mid| owners.get(mid).copied().flatten()) {
                    data["conversation_id"] = cid.into();
                }
            }
            if let (Some(cid), Some(mid)) = (nonempty(&data["conversation_id"]), nonempty(&data["origination_message_id"])) {
                origins.entry(scoped_id(cid, mid)).or_default().push(index);
            }
        }
        for message in doc.entities.iter_mut().filter(|e| e.kind == "message") {
            let cid = message.data["conversation_id"].as_str().ok_or_else(invalid)?.to_owned();
            let parts = message.data["parts"].as_array_mut().ok_or_else(invalid)?;
            if let Some(origins) = origins.get(&message.id) {
                for &index in origins {
                    let asset = &mut self.rows[index];
                    asset.data["message_id"] = message.id.clone().into();
                    if !parts.iter().any(|part| part["asset_id"] == asset.id) {
                        parts.push(json!({"kind":asset.data["kind"], "asset_id":asset.id}));
                    }
                }
            }
            for part in parts {
                let Some(index) = nonempty(&part["asset_id"]).and_then(|id| self.ids.get(id)) else { continue };
                let data = &mut self.rows[*index].data;
                if data["conversation_id"].is_null() { data["conversation_id"] = cid.clone().into(); }
                if data["message_id"].is_null() && data["conversation_id"] == cid {
                    data["message_id"] = message.id.clone().into();
                }
                if data.get("message_ids").is_none() { data["message_ids"] = json!([]); }
                let links = data["message_ids"].as_array_mut().ok_or_else(invalid)?;
                if links.last().is_none_or(|id| *id != message.id) { links.push(message.id.clone().into()); }
                for field in ["name", "mime", "unavailable", "kind"] {
                    if let Some(value) = data.get(field) { part[field] = value.clone(); }
                }
                if let Some(entry) = data.get("entry") { part["uri"] = entry.clone(); }
            }
        }
        Ok(())
    }

    pub fn finish(mut self, doc: &mut Document) -> Result<(), Error> {
        self.join_bytes(doc)?;
        if self.rows.is_empty() { return Ok(()) }
        doc.scope.insert("files".into());
        self.link(doc)?;
        for asset in self.rows {
            let data = &asset.data;
            if !data["generation_id"].is_null() || data["artifact_type"] == "report" {
                let mut artifact = json!({"kind":if data["artifact_type"] == "report" { "document" } else { "image" }, "asset_id":asset.id});
                for field in ["conversation_id", "message_id", "origination_message_id", "generation_id", "name", "created_raw", "created_ms", "created_us"] {
                    if let Some(value) = data.get(field) { artifact[field] = value.clone(); }
                }
                let id = nonempty(&data["generation_id"]).unwrap_or(&asset.id);
                doc.push(Entity::new("artifact", id, artifact))?;
            }
            doc.push(asset)?;
        }
        Ok(())
    }
}
