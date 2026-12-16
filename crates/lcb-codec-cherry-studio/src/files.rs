//! file_entry is the stable owner of a managed attachment. Other files (e.g.
//! note bodies, knowledge indexes and browser storage) are resources, not extra
//! file_entry rows. An absent blob is never resolved against the host.
use crate::{invalid, invalid_reference, stable_id, text, ID};
use lcb_core::{project_assets, reference_kind, AssetLayout, Blob, Database, Diagnostic, Document, Entity, Error, Members};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn valid_component(name: &str) -> bool {
    !name.trim().is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0'])
}

fn path(id: &str, ext: Option<&str>) -> Result<String, Error> {
    if !valid_component(id) { return Err(invalid()); }
    let Some(ext) = ext else { return Ok(format!("Data/Files/{id}")) };
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    if !valid_component(ext) || ext.contains('.') || ext.chars().any(char::is_whitespace) { return Err(invalid()); }
    Ok(format!("Data/Files/{id}.{ext}"))
}

pub(super) fn read(doc: &mut Document, db: &Database, mut files: Members) -> Result<(), Error> {
    let mut missing = 0;
    for row in db.query("SELECT * FROM file_entry ORDER BY rowid", &[])? {
        let id = text(&row, "id").ok_or_else(invalid)?.to_owned();
        let entry = path(&id, text(&row, "ext"))?;
        let mut data = json!({
            "entry":entry, "name":row["name"], "ext":row["ext"], "origin":row["origin"],
            "cleanup_policy":row["cleanup_policy"], "created_ms":row["created_at"], "updated_ms":row["updated_at"],
            "deleted_ms":row["deleted_at"], "size":row["size"]
        });
        match text(&row, "origin") {
            Some("internal") => {
                if let Some(blob) = files.remove(&entry) {
                    let hash = blob.sha256()?;
                    if text(&row, "content_hash").and_then(|s| s.strip_prefix("sha256:")).is_some_and(|sum| sum != hash) {
                        return Err(Error::new("input.invalid", "Managed attachment digest does not match file_entry"));
                    }
                    if row["size"].as_u64() != Some(blob.len()) && row["content_hash"].is_string() { return Err(invalid()); }
                    data["sha256"] = hash.into();
                    data["size"] = blob.len().into();
                    doc.assets.insert(id.clone(), blob);
                } else {
                    missing += 1;
                    data["unavailable"] = true.into();
                }
            }
            Some("external") => {
                let external = text(&row, "external_path").ok_or_else(invalid)?;
                if !external.starts_with('/') && !external.starts_with("\\\\") && !matches!(external.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'/' | b'\\', ..]) { return Err(invalid()); }
                data["external_path"] = external.into();
                data["unavailable"] = true.into();
            }
            _ => return Err(invalid()),
        }
        data["native"]["file_entry"] = row;
        doc.push(Entity::new("asset", id, data))?;
    }
    if missing != 0 {
        doc.diagnostics.push(Diagnostic::info("source_file_missing", "attachment", "The backup contains managed file metadata without the original bytes.").counted(missing));
    }
    for (entry, blob) in files {
        let id = stable_id("resource", &entry);
        doc.add_asset(&id, &entry, blob)?;
        if let Some(asset) = doc.entities.last_mut() { asset.data["native"]["resource"] = true.into(); }
    }
    Ok(())
}

fn remap(value: &mut Value, ids: &HashMap<String, String>) {
    if let Some(fields) = value.as_object_mut() {
        for (key, child) in fields {
            if matches!(key.as_str(), "native" | "raw" | "metadata" | "model_snapshot" | "input_json") { continue; }
            if reference_kind("", key) == Some("asset") {
                let replace = |v: &mut Value| {
                    if let Some(new) = v.as_str().and_then(|old| ids.get(old)) { *v = new.clone().into(); }
                };
                if let Some(values) = child.as_array_mut() { values.iter_mut().for_each(replace); } else { replace(child); }
            } else { remap(child, ids); }
        }
    } else if let Some(items) = value.as_array_mut() {
        for child in items { remap(child, ids); }
    }
}

// Cherry validates FileEntryId as a UUID. Normalize before merging so two
// imports of a non-UUID source ID get the same relationship graph.
pub(super) fn identify(doc: &mut Document) -> Result<(), Error> {
    let mut ids = HashMap::new();
    let mut used: HashSet<_> = doc.of("asset").map(|e| e.id.to_lowercase()).collect();
    for asset in doc.entities.iter_mut().filter(|e| e.kind == "asset") {
        if asset.data["native"]["resource"] == true || asset.data["native"]["file_entry"].is_object() { continue; }
        if asset.data["name"].is_null() {
            if let Some(name) = text(&asset.data, "entry").and_then(|e| e.rsplit('/').next()) { asset.data["name"] = name.to_owned().into(); }
        }
        if asset.id.len() == 36 && Uuid::parse_str(&asset.id).is_ok() { continue; }
        let mut id = stable_id("asset", &asset.id);
        let mut n = 0;
        while !used.insert(id.clone()) {
            n += 1;
            id = stable_id("asset", &format!("{}:{}/{n}", asset.id.len(), asset.id));
        }
        if let Some(blob) = doc.assets.remove(&asset.id) { doc.assets.insert(id.clone(), blob); }
        ids.insert(std::mem::replace(&mut asset.id, id.clone()), id);
    }
    if !ids.is_empty() {
        for entity in &mut doc.entities { remap(&mut entity.data, &ids); }
    }
    Ok(())
}

fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit('/').next()?.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(ext)
}

fn declared_extension(asset: &Entity) -> Option<&str> {
    let ext = text(&asset.data, "ext")
        .or_else(|| extension(text(&asset.data, "name").unwrap_or_default()))
        .or_else(|| extension(text(&asset.data, "entry").unwrap_or_default()))?;
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    (!ext.is_empty() && !ext.contains('.') && !ext.chars().any(char::is_whitespace)
        && valid_component(ext)).then_some(ext)
}

fn non_negative(value: &Value) -> i64 {
    value.as_i64().filter(|size| *size >= 0)
        .or_else(|| value.as_u64().map(|size| size.min(i64::MAX as u64) as i64))
        .unwrap_or_default()
}

fn safe_name(asset: &Entity, ext: Option<&str>) -> String {
    let mut name = text(&asset.data, "name").unwrap_or(&asset.id).to_owned();
    if let Some((stem, suffix)) = name.rsplit_once('.') {
        if !stem.is_empty() && ext == Some(suffix) { name = stem.to_owned(); }
    }
    name = name.chars().map(|ch| if ch.is_control() || matches!(ch, '/' | '\\') { '_' } else { ch }).collect();
    let name = name.trim_matches(|ch: char| ch == '.' || ch == ' ').to_owned();
    let name = if name.is_empty() || name == "." || name == ".." { asset.id.clone() } else { name };
    name.chars().take(255).collect()
}

fn fill_parts(parts: &mut [Value], entries: &HashMap<String, String>) {
    for part in parts {
        if let Some(entry) = part["asset_id"].as_str().and_then(|id| entries.get(id)) {
            if part["uri"].as_str().is_none_or(str::is_empty) { part["uri"] = entry.as_str().into(); }
        }
        if let Some(output) = part["output"].as_array_mut() { fill_parts(output, entries); }
    }
}

// A metadata-only row has no member of its own. Any part that names it still
// receives the managed entry so the reference is usable without bytes.
fn fill_uris(doc: &mut Document, entries: &HashMap<String, String>) {
    for entity in &mut doc.entities {
        if entity.kind != "message" { continue; }
        if let Some(parts) = entity.data["parts"].as_array_mut() { fill_parts(parts, entries); }
    }
}

fn browser_store(entry: &str) -> bool {
    ["IndexedDB", "Local Storage"].iter().any(|root| {
        entry == *root || entry.strip_prefix(root).is_some_and(|tail| tail.starts_with('/'))
    })
}

/// Credential exclusion applies to copied resources as well as SQL rows. An
/// opaque browser store is dropped; a structured configuration file is
/// scrubbed in place. Managed attachments are content, never configuration.
pub(super) fn scrub_resources(doc: &mut Document, exclude: bool) -> Result<(), Error> {
    if !exclude { return Ok(()); }
    let mut removed = 0usize;
    let mut changed = 0usize;
    let entities = std::mem::take(&mut doc.entities);
    doc.entities.reserve(entities.len());
    for mut entity in entities {
        if entity.kind == "asset" && entity.data["native"]["resource"] == true {
            let entry = text(&entity.data, "entry").unwrap_or_default().to_owned();
            if browser_store(&entry) {
                doc.assets.remove(&entity.id);
                removed += 1;
                continue;
            }
            if !entry.starts_with("Data/Files/") {
                if let Some(blob) = doc.assets.get(&entity.id) {
                    if let Ok(mut value) = blob.json() {
                        if lcb_core::strip_credentials(&mut value) != 0 {
                            let blob = Blob::from(serde_json::to_vec(&value)?);
                            entity.data["size"] = blob.len().into();
                            entity.data["sha256"] = blob.sha256()?.into();
                            doc.assets.insert(entity.id.clone(), blob);
                            doc.dirty.insert((entity.kind.clone(), entity.id.clone()));
                            changed += 1;
                        }
                    }
                }
            }
        }
        doc.entities.push(entity);
    }
    if removed != 0 {
        if let Some(directories) = doc.native["directories"].as_array_mut() {
            directories.retain(|dir| dir.as_str().is_some_and(|entry| !browser_store(entry)));
        }
        doc.scope.remove("browser_storage");
        doc.native["browser_storage_excluded"] = true.into();
    }
    let count = removed + changed;
    if count != 0 {
        doc.diagnostics.push(Diagnostic::info("credentials_excluded", "credentials",
            "Excluded authentication settings and their stored copies.").counted(count));
    }
    Ok(())
}

pub(super) fn project(doc: &mut Document) -> Result<(), Error> {
    // Preserve unregistered native resources (including orphans under Files/)
    // verbatim. They must not acquire new managed attachments or lose paths.
    let native = doc.format == ID;
    let entities = std::mem::take(&mut doc.entities);
    doc.entities.reserve(entities.len());
    let mut resources = Vec::new();
    let mut metadata = Vec::new();
    for entity in entities {
        if entity.kind == "asset" {
            if entity.data["native"]["resource"] == true && native {
                let blob = doc.assets.remove(&entity.id).ok_or_else(invalid)?;
                resources.push((entity, blob));
                continue;
            }
            // A declared attachment whose source had no bytes remains a
            // metadata-only row; project_assets would otherwise drop it and
            // with it the only file identity in the transcript. A native
            // document's newly added asset still requires real bytes.
            if !doc.assets.contains_key(&entity.id) && entity.data["native"]["file_entry"].is_null()
                && (!native || entity.data["native"]["metadata_only"] == true) {
                metadata.push(entity);
                continue;
            }
        }
        doc.entities.push(entity);
    }
    project_assets(doc, AssetLayout::Cherry)?;
    for (entity, blob) in resources {
        if doc.assets.insert(entity.id.clone(), blob).is_some() { return Err(invalid()); }
        doc.entities.push(entity);
    }
    let missing = metadata.len();
    let mut entries = HashMap::with_capacity(missing);
    for mut entity in metadata {
        let ext = declared_extension(&entity).map(str::to_owned);
        let entry = path(&entity.id, ext.as_deref())?;
        entity.data["entry"] = entry.clone().into();
        if let Some(ext) = ext { entity.data["ext"] = ext.into(); }
        if !entity.data["native"].is_object() { entity.data["native"] = json!({}); }
        entity.data["native"]["metadata_only"] = true.into();
        entries.insert(entity.id.clone(), entry);
        doc.entities.push(entity);
    }
    fill_uris(doc, &entries);
    if missing != 0 {
        doc.diagnostics.push(Diagnostic::info("source_file_missing", "attachment",
            "The source did not include the file bytes.").counted(missing));
    }
    for asset in doc.of("asset") {
        if asset.data["native"]["resource"] == true { continue; }
        if !doc.assets.contains_key(&asset.id) && asset.data["native"]["file_entry"].is_null()
            && asset.data["native"]["metadata_only"] != true { return Err(invalid_reference()); }
        if asset.data["origin"] == "external" && doc.assets.contains_key(&asset.id) { return Err(invalid_reference()); }
    }
    Ok(())
}

fn file_name(asset: &Entity, ext: Option<&str>) -> Result<String, Error> {
    let mut name = text(&asset.data, "name").unwrap_or(&asset.id);
    if !asset.data["native"]["file_entry"].is_object() {
        if let Some((stem, suffix)) = name.rsplit_once('.') {
            if !stem.is_empty() && ext == Some(suffix) { name = stem; }
        }
    }
    if !valid_component(name) { return Err(invalid_reference()); }
    Ok(name.chars().take(255).collect())
}

pub(super) fn write(doc: &Document, db: &Database) -> Result<(), Error> {
    for asset in doc.of("asset") {
        let d = &asset.data;
        if d["native"]["resource"] == true { continue; }
        let old = &d["native"]["file_entry"];
        let metadata_only = d["native"]["metadata_only"] == true;
        let external = d["origin"] == "external" && !metadata_only;
        let ext = if external || !doc.assets.contains_key(&asset.id) { text(d, "ext") } else {
            let entry = text(d, "entry").ok_or_else(invalid_reference)?;
            let base = entry.strip_prefix("Data/Files/").ok_or_else(invalid_reference)?;
            base.strip_prefix(&asset.id).and_then(|tail| tail.strip_prefix('.'))
        };
        if doc.assets.contains_key(&asset.id) && d["entry"] != path(&asset.id, ext)? { return Err(invalid_reference()); }
        let name = if metadata_only { safe_name(asset, ext) } else { file_name(asset, ext)? };
        let size = if metadata_only { Value::from(non_negative(&d["size"])) } else { d["size"].clone() };
        let mut row = json!({"id":asset.id, "name":name, "ext":ext,
            "origin":if external { "external" } else { "internal" },
            "external_path":d["external_path"], "size":size, "content_hash":old["content_hash"],
            "cleanup_policy":text(d,"cleanup_policy").unwrap_or("manual"),
            "created_at":d["created_ms"].as_i64().unwrap_or(0),
            "updated_at":d["updated_ms"].as_i64().or_else(|| d["created_ms"].as_i64()).unwrap_or(0),
            "deleted_at":d["deleted_ms"]});
        if metadata_only {
            // An internal row without bytes has no external path and no
            // digest unless the source itself declared one.
            row["external_path"] = Value::Null;
            if row["content_hash"].is_null() {
                if let Some(hash) = text(d, "sha256") {
                    row["content_hash"] = (if hash.starts_with("sha256:") { hash.to_owned() }
                        else { format!("sha256:{hash}") }).into();
                }
            }
        }
        if let Some(blob) = doc.assets.get(&asset.id) {
            row["size"] = blob.len().into();
            if !old.is_object() || doc.dirty.contains(&(asset.kind.clone(), asset.id.clone())) {
                row["content_hash"] = format!("sha256:{}", blob.sha256()?).into();
            }
        }
        db.insert("file_entry", &row)?;
    }
    Ok(())
}
