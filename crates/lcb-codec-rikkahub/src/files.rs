//! The ZIP member name doubles as a stable, opaque asset key. Only the
//! archive supplies bytes; a file URI is never resolved on the host.
use crate::{invalid, text, DB, SETTINGS};
use lcb_core::{Diagnostic, Document, Entity, Error, Members};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

const PREFIX: &str = "file:///data/user/0/me.rerere.rikkahub/files/";

fn legal(entry: &str) -> bool {
    match entry.split_once('/') {
        Some(("upload" | "fonts", name)) => !name.is_empty() && !name.contains('/'),
        Some(("media_creation", path)) => !path.ends_with(".part"),
        Some(("skills", _)) => true,
        _ => false,
    }
}

pub(super) fn read(doc: &mut Document, members: &Members, directories: &[String]) -> Result<(), Error> {
    let mut skills = BTreeMap::<&str, Vec<&str>>::new();
    let mut unknown = 0;
    let mut partial = 0;
    for name in directories {
        match name.split('/').next() {
            Some("skills") => { doc.scope.insert("skills".into()); }
            Some("fonts" | "upload" | "media_creation") => { doc.scope.insert("files".into()); }
            _ => {}
        }
    }
    for (entry, blob) in members {
        match entry.as_str() {
            DB | SETTINGS | "rikka_hub-wal" | "rikka_hub.db-wal" | "rikka_hub-shm" | "rikka_hub.db-shm" => continue,
            "manifest.json" | "chats.json" | "chats_meta.json" | "database/kelivo.db" => {
                return Err(Error::new("format.ambiguous", "Conflicting client backup roots"));
            }
            name if name.starts_with("media_creation/") && name.ends_with(".part") => {
                partial += 1;
                continue;
            }
            name if !legal(name) => {
                unknown += 1;
                continue;
            }
            _ => {}
        }
        if let Some(path) = entry.strip_prefix("skills/") {
            doc.scope.insert("skills".into());
            if let Some((dir, _)) = path.split_once('/') { skills.entry(dir).or_default().push(entry); }
        } else {
            doc.scope.insert("files".into());
        }
        doc.add_asset(entry, entry, blob.clone())?;
    }
    if partial > 0 {
        doc.diagnostics.push(Diagnostic::info("incomplete_download", "media creation",
            "Partial downloads are not restorable media files.").counted(partial));
    }
    if unknown > 0 {
        doc.diagnostics.push(Diagnostic::loss("unknown_member", "file",
            "Members outside RikkaHub's restorable directories were omitted.").counted(unknown));
    }
    for (dir, entries) in skills {
        if members.contains_key(&format!("skills/{dir}/SKILL.md")) {
            doc.push(Entity::new("skill", dir, json!({"name":dir,"entries":entries,"asset_ids":entries})))?;
        }
    }
    Ok(())
}

pub(super) fn local_entry(uri: &str) -> Option<&str> {
    if uri.starts_with("https://") || uri.starts_with("http://") || uri.starts_with("data:") {
        return None;
    }
    let entry = uri.strip_prefix(PREFIX)
        .or_else(|| uri.split_once("/files/").map(|(_, entry)| entry))
        .unwrap_or(uri);
    legal(entry).then_some(entry)
}

pub(super) fn relocated_path(uri: &str, target: &str) -> Option<String> {
    let source = local_entry(uri)?;
    if source == target || percent_decode_str(source).decode_utf8().is_ok_and(|name| name == target) {
        return None;
    }
    let prefix = &uri[..uri.len() - source.len()];
    Some(format!("{prefix}{target}"))
}

pub(super) fn bind(part: &mut Value, doc: &Document) {
    let Some(path) = part["uri"].as_str().and_then(local_entry) else { return };
    let decoded = percent_decode_str(path).decode_utf8().ok();
    let id = doc.assets.get_key_value(path)
        .or_else(|| doc.assets.get_key_value(decoded.as_deref()?)).map(|(key, _)| key.clone());
    if let Some(id) = id { part["asset_id"] = id.into(); }
    else { part["unavailable"] = true.into(); }
}

pub(super) fn project(doc: &mut Document, legacy: bool) -> Result<(), Error> {
    let deleted: HashSet<_> = doc.dirty.iter().filter(|(kind,id)| kind == "skill" && doc.find(kind,id).is_none())
        .map(|(_, id)| id.as_str()).collect();
    let mut media = 0;
    doc.entities.retain(|entity| {
        if entity.kind != "asset" { return true; }
        let name = entity.data["entry"].as_str().unwrap_or_default();
        let remove = if legacy && name.starts_with("media_creation/") {
            media += 1;
            true
        } else {
            name.strip_prefix("skills/").and_then(|path| path.split_once('/')).is_some_and(|(dir, _)| deleted.contains(dir))
        };
        if remove { doc.assets.remove(&entity.id); }
        !remove
    });
    if media > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "media creation",
            "Room 24 cannot restore media library files.").counted(media));
    }
    let manifests: HashSet<_> = doc.of("asset").filter_map(|a| {
        a.data["entry"].as_str()?.strip_prefix("skills/")?.strip_suffix("/SKILL.md").map(str::to_owned)
    }).collect();
    let mut absent = 0;
    let mut metadata = 0;
    doc.entities.retain(|e| {
        if e.kind != "skill" { return true; }
        if !manifests.contains(&e.id) { absent += 1; return false; }
        if e.data["enabled"] == false || e.data["use_count"].as_i64().unwrap_or_default() != 0 ||
            e.data["name"].as_str().is_some_and(|name| name != e.id) { metadata += 1; }
        true
    });
    for (count, detail) in [(absent, "Skills without a corresponding SKILL.md cannot be installed."),
        (metadata, "Only the skill directory and files can be restored, not the installation metadata.")] {
        if count > 0 { doc.diagnostics.push(Diagnostic::loss("unsupported_data", "skill", detail).counted(count)); }
    }
    Ok(())
}

pub(super) fn members(doc: &Document) -> Result<Members, Error> {
    let mut files = Members::new();
    for asset in doc.of("asset") {
        let entry = text(&asset.data["entry"])?;
        let blob = doc.assets.get(&asset.id).ok_or_else(invalid)?;
        if !legal(entry) || files.insert(entry.into(), blob.clone()).is_some() {
            return Err(Error::new("input.conflict", "Invalid projected RikkaHub asset name"));
        }
    }
    Ok(files)
}

pub(super) fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default().to_ascii_lowercase().as_str() {
        "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp",
        "avif" => "image/avif", "svg" => "image/svg+xml", "pdf" => "application/pdf", "mp3" => "audio/mpeg",
        "wav" => "audio/wav", "mp4" => "video/mp4", "webm" => "video/webm", "md" => "text/markdown",
        "txt" => "text/plain", "json" => "application/json", "ttf" => "font/ttf", "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}
