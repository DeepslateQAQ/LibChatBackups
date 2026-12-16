//! Plan a single destination for each managed file before touching references.
//! Blob handles stay in the document; projecting paths never reads file contents.

use crate::{reference_kind, Diagnostic, Document, Entity, Error};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssetLayout {
    Room,
    Drift,
    Cherry,
}

const ROOM: &str = "file:///data/user/0/me.rerere.rikkahub/files/";
const DRIFT: &str = "kelivo-file:///";
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-').remove(b'_').remove(b'.').remove(b'~').remove(b'/');

fn helper(root: &str) -> bool {
    matches!(root, "upload" | "images" | "avatars" | "fonts" | "sessions")
}

fn basename(entry: &str) -> String {
    let raw = entry.rsplit('/').next().unwrap_or_default();
    let mut name = String::with_capacity(raw.len());
    let mut replacing = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            name.push(ch);
            replacing = false;
        } else if !replacing {
            name.push('_');
            replacing = true;
        }
    }
    let clean = name.trim_matches(['.', '_']);
    if clean.is_empty() {
        return "file".into();
    }
    if clean.len() != name.len() {
        return clean.to_owned();
    }
    name
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Omission {
    Scope,
    Workspace,
    Skill,
    Media,
    Root,
    Collision,
    Missing,
    Unsupported,
}

impl Omission {
    fn diagnostic(self) -> Diagnostic {
        match self {
            Self::Scope => Diagnostic::loss("unsupported_data", "file", "Files outside the source backup scope were omitted."),
            Self::Workspace => Diagnostic::loss("workspace_metadata_only", "workspace", "The target cannot restore workspace files."),
            Self::Skill => Diagnostic::loss("unsupported_data", "skill", "Skill files without a SKILL.md manifest were omitted."),
            Self::Media => Diagnostic::loss("unsupported_data", "media creation", "The target cannot restore these media library files."),
            Self::Root => Diagnostic::loss("unsupported_data", "file", "The target does not support this file location."),
            Self::Collision => Diagnostic::loss("unsupported_data", "file", "A conflicting attachment name could not be allocated."),
            Self::Missing => Diagnostic::info("source_file_missing", "attachment", "The source omitted attachment bytes. The reference was retained."),
            Self::Unsupported => Diagnostic::loss("unsupported_data", "attachment", "The target cannot resolve these attachment paths. The references were retained."),
        }
    }
}

#[derive(Default)]
struct Names {
    entries: HashSet<String>,
    cherry_ids: HashSet<String>,
}

impl Names {
    fn flat(&mut self, entry: &str, layout: AssetLayout) -> Result<String, Omission> {
        let folder = if entry.starts_with("fonts/") { "fonts" } else { "upload" };
        let name = basename(entry);
        if layout == AssetLayout::Drift {
            let candidate = format!("{folder}/{name}");
            if self.entries.insert(candidate.to_ascii_lowercase()) {
                return Ok(candidate);
            }
        }
        let digest = format!("{:x}", Sha256::digest(entry.as_bytes()));
        for len in [16, 64] {
            let candidate = format!("{folder}/{}_{name}", &digest[..len]);
            if self.entries.insert(candidate.to_ascii_lowercase()) {
                return Ok(candidate);
            }
        }
        Err(Omission::Collision)
    }

    fn cherry(&mut self, asset: &Entity, entry: &str) -> (String, String) {
        let extension = |name: &str| {
            name.rsplit('/').next()?.rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
                .map(|(_, ext)| format!(".{ext}"))
        };
        let ext = extension(entry)
            .or_else(|| asset.data["name"].as_str().and_then(extension))
            .unwrap_or_default();
        let mut id = asset.id.clone();
        let mut n = 0;
        loop {
            if id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && !id.is_empty() && self.cherry_ids.insert(id.to_ascii_lowercase())
            {
                let path = format!("Data/Files/{id}{ext}");
                if self.entries.insert(path.to_ascii_lowercase()) {
                    return (id, path);
                }
            }
            let key = format!("urn:libchatbackups:asset/{}/{n}", asset.id);
            id = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string();
            n += 1;
        }
    }
}

struct Target {
    id: String,
    entry: String,
    uri: String,
}

struct Planner<'a> {
    doc: &'a Document,
    layout: AssetLayout,
    manifests: HashSet<&'a str>,
    names: Names,
}

fn cherry_resource(entry: &str) -> bool {
    !entry.starts_with("Data/Files/")
        && ["Data/", "IndexedDB/", "Local Storage/", ".claude/"]
            .iter().any(|&root| entry.starts_with(root))
}

impl Planner<'_> {
    fn allocate(&mut self, asset: &Entity, entry: &str) -> Result<Target, Omission> {
        let (root, tail) = entry.split_once('/').unwrap_or((entry, ""));
        let room = self.doc.format == "rikkahub";
        let drift = matches!(self.doc.format.as_str(), "kelivo" | "cuplivo");
        let cherry = self.doc.format == "cherry-studio";
        let scope = match root {
            "skills" => "skills",
            "workspaces" => "workspaces",
            "generations" => "creations",
            _ => "files",
        };
        if (room || drift) && (!self.doc.scope.is_empty() || root == "generations") && !self.doc.scope.contains(scope) {
            return Err(Omission::Scope);
        }
        let native = (self.layout == AssetLayout::Room && room)
            || (self.layout == AssetLayout::Drift && drift);
        let mut id = asset.id.clone();
        let path = match (self.layout, root) {
            (_, "media_creation") if entry.ends_with(".part") => return Err(Omission::Media),
            (AssetLayout::Cherry, _) if cherry && cherry_resource(entry) => entry.to_owned(),
            (AssetLayout::Cherry, _) => {
                let (new_id, path) = self.names.cherry(asset, entry);
                id = new_id;
                path
            }
            (AssetLayout::Room, "workspaces") => return Err(Omission::Workspace),
            (AssetLayout::Room, "sessions") => return Err(Omission::Root),
            (AssetLayout::Drift, "media_creation") | (AssetLayout::Room, "generations") => return Err(Omission::Media),
            (AssetLayout::Room, "media_creation") | (AssetLayout::Drift, "generations" | "workspaces") => entry.to_owned(),
            (_, "skills") => {
                if !native && !tail.split_once('/').is_some_and(|(dir, _)| self.manifests.contains(dir)) {
                    return Err(Omission::Skill);
                }
                entry.to_owned()
            }
            (AssetLayout::Room, "fonts" | "upload") if room && !tail.contains('/') && !tail.is_empty() => entry.to_owned(),
            (AssetLayout::Drift, _) if drift && helper(root) => entry.to_owned(),
            _ if helper(root) || (!room && !drift) => self.names.flat(entry, self.layout)?,
            _ => return Err(Omission::Root),
        };
        let uri = match self.layout {
            AssetLayout::Room => format!("{ROOM}{path}"),
            AssetLayout::Drift => format!("{DRIFT}{}", utf8_percent_encode(&path, PATH)),
            AssetLayout::Cherry => path.clone(),
        };
        Ok(Target { id, entry: path, uri })
    }
}

// Decode URI components exactly once. A quoted separator is not an extra
// level of the archive, nor may it be used to hide traversal components.
fn local_entry(uri: &str) -> Option<String> {
    if let Some(encoded) = uri.strip_prefix(DRIFT) {
        let mut entry = String::new();
        for part in encoded.split('/').filter(|part| !part.is_empty()) {
            let part = percent_decode_str(part).decode_utf8().ok()?;
            if part.contains(['/', '\\']) || matches!(&*part, "." | "..") {
                return None;
            }
            if !entry.is_empty() {
                entry.push('/');
            }
            entry.push_str(&part);
        }
        return lcb_storage::canonical_member_name(&entry).ok();
    }
    if let Some(entry) = uri.strip_prefix(ROOM) {
        return lcb_storage::canonical_member_name(entry).ok();
    }
    let path = uri.strip_prefix("file://").unwrap_or(uri).replace('\\', "/");
    let mut parts = path.split('/').filter(|part| !part.is_empty()).peekable();
    while let Some(root) = parts.next() {
        if helper(root) || matches!(root, "workspaces" | "skills" | "media_creation" | "generations")
            || (root == "Data" && parts.peek() == Some(&"Files"))
        {
            let mut entry = root.to_owned();
            for part in parts {
                entry.push('/');
                entry.push_str(part);
            }
            return lcb_storage::canonical_member_name(&entry).ok();
        }
    }
    None
}

#[derive(Default)]
struct Mapping {
    ids: HashMap<String, Result<Target, Omission>>,
    entries: HashMap<String, String>,
    counts: BTreeMap<Omission, usize>,
}

fn remote_uri(uri: &str) -> bool {
    ["https://", "http://", "data:"].iter().any(|prefix| {
        uri.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    })
}

impl Mapping {
    fn plan(doc: &Document, layout: AssetLayout) -> Result<Self, Error> {
        let mut mapping = Self::default();
        let mut planner = Planner { doc, layout, manifests: HashSet::new(), names: Names::default() };
        // Reserve native names before flattening other assets. A newly added
        // file must not displace an existing file that happens to sort later.
        for asset in doc.of("asset") {
            let entry = asset.data["entry"].as_str().unwrap_or_default();
            if layout == AssetLayout::Cherry && doc.format == "cherry-studio"
                && (!doc.assets.contains_key(&asset.id) || cherry_resource(entry))
            {
                planner.names.cherry_ids.insert(asset.id.to_lowercase());
            }
            if layout == AssetLayout::Room && doc.format == "rikkahub"
                && entry.split_once('/').is_some_and(|(root, name)| {
                    matches!(root, "upload" | "fonts") && !name.contains('/')
                })
            {
                planner.names.entries.insert(entry.to_lowercase());
            }
            if let Some(dir) = entry.strip_prefix("skills/")
                .and_then(|tail| tail.strip_suffix("/SKILL.md"))
            {
                if !dir.contains('/') && doc.assets.contains_key(&asset.id) {
                    planner.manifests.insert(dir);
                }
            }
        }
        for asset in doc.of("asset") {
            let entry = asset.data["entry"].as_str().unwrap_or_default();
            let has_bytes = doc.assets.contains_key(&asset.id);
            // External file_entry rows are references, not archive members.
            // In particular, an absolute source path is never opened or packed.
            if !entry.is_empty() {
                match lcb_storage::canonical_member_name(entry) {
                    Ok(canonical) => {
                        if canonical != entry || mapping.entries.insert(canonical, asset.id.clone()).is_some() {
                            return Err(Error::new("input.conflict", "Invalid or duplicate asset entry"));
                        }
                    }
                    Err(error) if has_bytes => return Err(error.into()),
                    Err(_) => {} // External-only paths are not managed members.
                }
            }
            let result = if !has_bytes {
                Err(Omission::Missing)
            } else if entry.is_empty() {
                return Err(Error::new("input.conflict", "Managed asset has no entry"));
            } else {
                planner.allocate(asset, entry)
            };
            if let Err(reason) = &result {
                *mapping.counts.entry(*reason).or_default() += 1;
            }
            if mapping.ids.insert(asset.id.clone(), result).is_some() {
                return Err(Error::new("input.conflict", "Duplicate asset identity"));
            }
        }
        if doc.assets.keys().any(|id| !mapping.ids.contains_key(id)) {
            return Err(Error::new("input.conflict", "Asset content has no metadata record"));
        }
        Ok(mapping)
    }

    // An unavailable metadata row is already counted once in the asset plan;
    // missing paths without metadata are counted once per visible reference.
    fn resolve(&self, id: Option<&str>, uri: Option<&str>) -> Result<Option<&Target>, Omission> {
        let mut source = id.and_then(|id| self.ids.get(id));
        if source.is_none() {
            if let Some(uri) = uri {
                let entry_id = if let Some(id) = self.entries.get(uri) {
                    Some(id.as_str())
                } else if let Some(id) = uri.strip_prefix("sediment://").or_else(|| uri.strip_prefix("file-service://")) {
                    Some(id)
                } else if let Some(entry) = local_entry(uri) {
                    self.entries.get(&entry).map(String::as_str)
                } else if id.is_some() {
                    return Err(Omission::Missing);
                } else {
                    return Err(Omission::Unsupported);
                };
                source = entry_id.and_then(|id| self.ids.get(id));
            }
        }
        match source {
            Some(Ok(target)) => Ok(Some(target)),
            Some(Err(Omission::Missing)) => Ok(None),
            Some(Err(_)) => Err(Omission::Unsupported),
            None => Err(Omission::Missing),
        }
    }

    fn rewrite_url(&mut self, field: &mut Value) {
        let field = if field.is_object() {
            let Some(url) = field.get_mut("url") else { return };
            url
        } else {
            field
        };
        let Some(uri) = field.as_str().filter(|uri| !uri.is_empty() && !remote_uri(uri)) else { return };
        match self.resolve(None, Some(uri)) {
            Ok(Some(target)) if target.uri != uri => *field = Value::String(target.uri.clone()),
            // Avatar settings can also be literal initials or non-file styles.
            Err(Omission::Unsupported) if !uri.contains(['/', '\\']) => {}
            Err(reason) => *self.counts.entry(reason).or_default() += 1,
            _ => {}
        }
    }

    fn rewrite_settings(&mut self, entity: &mut Entity) {
        match entity.kind.as_str() {
            "assistant" => {
                for key in ["avatar", "background"] {
                    if let Some(field) = entity.data.get_mut(key) {
                        self.rewrite_url(field);
                    }
                }
            }
            "preference" if entity.id == "displaySetting" => {
                if let Some(url) = entity.data.pointer_mut("/value/userAvatar/url") {
                    self.rewrite_url(url);
                }
            }
            _ => {}
        }
    }

    fn remap_id(&self, value: &mut Value) {
        if let Some(Ok(target)) = value.as_str().and_then(|id| self.ids.get(id)) {
            if *value != target.id {
                *value = Value::String(target.id.clone());
            }
        }
    }

    fn rewrite(&mut self, item: &mut Value, layout: AssetLayout, part: bool) {
        if let Some(items) = item.as_array_mut() {
            for nested in items {
                self.rewrite(nested, layout, part);
            }
            return;
        }
        let Some(fields) = item.as_object_mut() else { return };
        for (key, value) in fields.iter_mut() {
            match key.as_str() {
                "parts" | "output" => self.rewrite(value, layout, true),
                "native" | "raw" | "metadata" | "model_snapshot" | "input_json" | "raw_payload"
                | "payload" | "arguments" | "text" | "content" | "asset_id" | "assetId"
                | "fileEntryId" | "file_entry_id" | "providerMetadata" => {}
                _ if layout != AssetLayout::Cherry && key != "artifacts" => {}
                _ if reference_kind("", key) == Some("asset") => {
                    if let Some(ids) = value.as_array_mut() {
                        for id in ids {
                            self.remap_id(id);
                        }
                    } else {
                        self.remap_id(value);
                    }
                }
                _ if value.is_array() || value.is_object() => self.rewrite(value, layout, false),
                _ => {}
            }
        }
        let uri = fields.get("uri").and_then(Value::as_str).filter(|s| !s.is_empty());
        let remote = uri.is_some_and(remote_uri);
        let id = ["asset_id", "assetId", "file_entry_id", "fileEntryId"].iter()
            .find_map(|&key| fields.get(key).and_then(Value::as_str).filter(|id| !id.is_empty()))
            .or_else(|| fields.get("providerMetadata")?["cherry"]["fileEntryId"].as_str());
        if id.is_none() && (uri.is_none() || remote || !part) {
            return;
        }
        let resolved = self.resolve(id, uri.filter(|_| !remote));
        if let Ok(Some(target)) = resolved {
            if (part || fields.contains_key("asset_id")) && fields.get("asset_id").and_then(Value::as_str) != Some(target.id.as_str()) {
                fields.insert("asset_id".into(), Value::String(target.id.clone()));
            }
            if !remote && (part || fields.contains_key("uri")) {
                if fields.get("uri").and_then(Value::as_str) != Some(target.uri.as_str()) {
                    fields.insert("uri".into(), Value::String(target.uri.clone()));
                }
                if layout == AssetLayout::Drift || fields.contains_key("unavailable") {
                    fields.insert("unavailable".into(), Value::Bool(false));
                }
            }
            for key in ["assetId", "file_entry_id", "fileEntryId"] {
                if let Some(value) = fields.get_mut(key).filter(|value| value.as_str() != Some(target.id.as_str())) {
                    *value = Value::String(target.id.clone());
                }
            }
            if let Some(value) = fields.get_mut("providerMetadata").and_then(|v| v.pointer_mut("/cherry/fileEntryId")) {
                *value = Value::String(target.id.clone());
            }
        } else if !remote {
            if layout == AssetLayout::Drift && matches!(resolved, Ok(None) | Err(Omission::Missing)) {
                fields.insert("unavailable".into(), Value::Bool(true));
            }
            if let Err(reason) = resolved {
                *self.counts.entry(reason).or_default() += 1;
            }
        }
    }
}

/// Allocate names, bind references (including tool outputs), then move the
/// corresponding blob handles. No path from a message is opened on the host.
pub fn project_assets(doc: &mut Document, layout: AssetLayout) -> Result<(), Error> {
    let mut mapping = Mapping::plan(doc, layout)?;
    let keep_external = layout == AssetLayout::Cherry && doc.format == "cherry-studio";
    let mut renamed = Vec::new();
    doc.entities.retain_mut(|entity| {
        if entity.kind != "asset" {
            mapping.rewrite_settings(entity);
            mapping.rewrite(&mut entity.data, layout, entity.kind == "document");
            return true;
        }
        let Ok(target) = &mapping.ids[&entity.id] else {
            if keep_external && !doc.assets.contains_key(&entity.id) {
                return true;
            }
            doc.assets.remove(&entity.id);
            return false;
        };
        if target.id != entity.id {
            let blob = doc.assets.remove(&entity.id).expect("planned managed asset");
            entity.id.clone_from(&target.id);
            renamed.push((entity.id.clone(), blob));
        }
        if entity.data["entry"] != target.entry {
            entity.data["entry"] = Value::String(target.entry.clone());
        }
        true
    });
    doc.assets.extend(renamed);
    for (reason, count) in mapping.counts {
        doc.diagnostics.push(reason.diagnostic().counted(count));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scoped_id, Blob, Severity};
    use serde_json::json;

    fn with_parts(format: &str, parts: Value) -> Document {
        let mut doc = Document::new(format);
        doc.push(Entity::new("conversation", "c", json!({}))).unwrap();
        doc.push(Entity::new("message", scoped_id("c", "m"), json!({
            "conversation_id":"c", "role":"user", "parts":parts,
        }))).unwrap();
        doc
    }

    fn attach(doc: &mut Document, id: &str, path: &str) {
        doc.add_asset(id, path, Blob::from(id.as_bytes().to_vec())).unwrap();
    }

    fn parts(doc: &Document) -> &Value {
        &doc.of("message").next().unwrap().data["parts"]
    }

    #[test]
    fn room_uses_full_path_hash_and_rewrites_tool_outputs_in_order() {
        let source = "kelivo-file:///images/a/Chart%201.png";
        let mut doc = with_parts("kelivo", json!([
            {"kind":"tool","input_json":source,"output":[
                {"kind":"text","text":source},
                {"kind":"tool","output":[{"kind":"image","uri":source}]}
            ]},
            {"kind":"file","asset_id":"font"},
            {"kind":"image","uri":"https://example.test/images/a/Chart%201.png"},
            {"kind":"image","uri":"data:image/png;base64,QQ=="}
        ]));
        attach(&mut doc, "pic", "images/a/Chart 1.png");
        attach(&mut doc, "font", "fonts/local/A  B.otf");
        project_assets(&mut doc, AssetLayout::Room).unwrap();
        let image = "upload/1adb74878b341205_Chart_1.png";
        let font = "fonts/59b34f017fd7f467_A_B.otf";
        assert_eq!(doc.find("asset", "pic").unwrap().data["entry"], image);
        assert_eq!(doc.find("asset", "font").unwrap().data["entry"], font);
        let output = &parts(&doc)[0]["output"];
        assert_eq!(parts(&doc)[0]["input_json"], source);
        assert_eq!(output[0]["text"], source);
        assert_eq!(output[1]["output"][0]["uri"], format!("{ROOM}{image}"));
        assert_eq!(output[1]["output"][0]["asset_id"], "pic");
        assert_eq!(parts(&doc)[1]["uri"], format!("{ROOM}{font}"));
        assert_eq!(parts(&doc)[2]["uri"], "https://example.test/images/a/Chart%201.png");
        assert_eq!(parts(&doc)[3]["uri"], "data:image/png;base64,QQ==");
        assert_eq!(doc.read_asset("pic", 0, 3).unwrap(), b"pic");
        assert!(doc.diagnostics.is_empty());
    }

    #[test]
    fn drift_escapes_each_segment_and_keeps_missing_references() {
        let missing = "kelivo-file:///upload/missing.png";
        let mut doc = with_parts("cuplivo", json!([
            {"kind":"file","uri":"C:\\backup\\images\\sub\\été chart #1.png","unavailable":true},
            {"kind":"image","uri":missing}, {"kind":"file","uri":"/upload/another.txt"}
        ]));
        attach(&mut doc, "img", "images/sub/été chart #1.png");
        project_assets(&mut doc, AssetLayout::Drift).unwrap();
        assert_eq!(parts(&doc)[0]["uri"], "kelivo-file:///images/sub/%C3%A9t%C3%A9%20chart%20%231.png");
        assert_eq!(parts(&doc)[0]["unavailable"], false);
        assert_eq!(parts(&doc)[1]["uri"], missing);
        assert_eq!(parts(&doc)[1]["unavailable"], true);
        assert_eq!(doc.diagnostics.len(), 1);
        assert_eq!(doc.diagnostics[0].code, "source_file_missing");
        assert_eq!(doc.diagnostics[0].count, 2);
        assert_eq!(doc.diagnostics[0].severity, Severity::Info);
    }

    #[test]
    fn drift_disambiguates_flat_names_without_changing_contents() {
        let mut doc = with_parts("rikkahub", json!([
            {"kind":"image","uri":format!("{ROOM}upload/a/tile.png")},
            {"kind":"image","uri":format!("{ROOM}upload/b/Tile.png")}
        ]));
        attach(&mut doc, "first", "upload/a/tile.png");
        attach(&mut doc, "second", "upload/b/Tile.png");
        project_assets(&mut doc, AssetLayout::Drift).unwrap();
        assert_eq!(parts(&doc)[0]["uri"], "kelivo-file:///upload/tile.png");
        assert_eq!(parts(&doc)[1]["uri"], "kelivo-file:///upload/3b5bb4c1122c07b7_Tile.png");
        assert_eq!(doc.read_asset("second", 0, 6).unwrap(), b"second");
        assert!(doc.diagnostics.is_empty());
        doc.validate().unwrap();
    }

    #[test]
    fn scope_manifest_and_workspace_decisions_remove_bytes_and_report_counts() {
        let mut doc = Document::new("kelivo");
        doc.scope.extend(["workspaces".to_owned(), "skills".to_owned()]);
        attach(&mut doc, "source", "skills/valid/src/app.js");
        attach(&mut doc, "missing", "skills/other/tool");
        attach(&mut doc, "manifest", "skills/valid/SKILL.md");
        attach(&mut doc, "workspace", "workspaces/id/root/file");
        attach(&mut doc, "private", "upload/private.jpg");
        project_assets(&mut doc, AssetLayout::Room).unwrap();
        assert_eq!(doc.of("asset").count(), 2);
        assert_eq!(doc.assets.keys().map(String::as_str).collect::<Vec<_>>(), ["manifest", "source"]);
        assert_eq!(doc.diagnostics.len(), 3);
        assert!(doc.diagnostics.iter().any(|d| d.code == "workspace_metadata_only"));
        assert!(doc.diagnostics.iter().any(|d| d.category == "skill"));
        assert!(doc.diagnostics.iter().all(|d| d.severity == Severity::Loss && !d.detail.contains("private.jpg")));
        doc.validate().unwrap();
    }

    #[test]
    fn opaque_attachment_handles_resolve_by_identity_not_basename() {
        let mut doc = with_parts("chatgpt", json!([
            {"kind":"file", "uri":"sediment://first"},
            {"kind":"file", "uri":"file-service://second"},
            {"kind":"file", "uri":"file-service://absent"}
        ]));
        attach(&mut doc, "first", "one/content");
        attach(&mut doc, "second", "two/content");
        project_assets(&mut doc, AssetLayout::Drift).unwrap();
        assert_eq!(parts(&doc)[0]["asset_id"], "first");
        assert_eq!(parts(&doc)[1]["asset_id"], "second");
        assert_ne!(parts(&doc)[0]["uri"], parts(&doc)[1]["uri"]);
        assert_eq!(parts(&doc)[2]["uri"], "file-service://absent");
        assert_eq!(parts(&doc)[2]["unavailable"], true);
        assert_eq!(doc.diagnostics[0].code, "source_file_missing");
    }

    #[test]
    fn encoded_separators_cannot_redirect_a_reference_to_a_different_entry() {
        let uri = "kelivo-file:///upload/sub%2Fsecret.png";
        let mut doc = with_parts("kelivo", json!([{"kind":"image", "uri":uri}]));
        attach(&mut doc, "private", "upload/sub/secret.png");
        project_assets(&mut doc, AssetLayout::Room).unwrap();
        assert_eq!(parts(&doc)[0]["uri"], uri);
        assert!(parts(&doc)[0].get("asset_id").is_none());
        assert_eq!(doc.diagnostics[0].category, "attachment");
        assert_eq!(doc.diagnostics[0].severity, Severity::Loss);
    }

    #[test]
    fn assistant_and_user_display_settings_share_the_attachment_mapping() {
        let mut doc = Document::new("kelivo");
        let uri = "kelivo-file:///images/a/Chart%201.png";
        doc.push(Entity::new("assistant", "a", json!({
            "avatar":uri, "background":"/backup/images/a/Chart 1.png", "native":{"avatar":uri}
        }))).unwrap();
        doc.push(Entity::new("assistant", "b", json!({
            "avatar":{"url":uri,"type":"image"}, "background":"https://example.test/images/a/Chart%201.png"
        }))).unwrap();
        doc.push(Entity::new("preference", "displaySetting", json!({
            "value":{"userAvatar":{"url":uri}, "other":{"url":uri}}
        }))).unwrap();
        attach(&mut doc, "pic", "images/a/Chart 1.png");
        project_assets(&mut doc, AssetLayout::Room).unwrap();
        let dst = format!("{ROOM}upload/1adb74878b341205_Chart_1.png");
        let first = &doc.find("assistant", "a").unwrap().data;
        assert_eq!(first["avatar"], dst);
        assert_eq!(first["background"], dst);
        assert_eq!(first["native"]["avatar"], uri);
        let second = &doc.find("assistant", "b").unwrap().data;
        assert_eq!(second["avatar"]["url"], dst);
        assert_eq!(second["background"], "https://example.test/images/a/Chart%201.png");
        let settings = &doc.find("preference", "displaySetting").unwrap().data["value"];
        assert_eq!(settings["userAvatar"]["url"], dst);
        assert_eq!(settings["other"]["url"], uri);
        assert!(doc.diagnostics.is_empty());
    }

    #[test]
    fn cherry_retains_external_file_entries_without_packing_bytes() {
        let mut doc = with_parts("cherry-studio", json!([{
            "kind":"file", "asset_id":"external", "uri":"file:///outside/report.pdf"
        }]));
        let data = json!({"name":"report.pdf", "native":{"path":"/outside/report.pdf"}});
        doc.push(Entity::new("asset", "external", data.clone())).unwrap();
        project_assets(&mut doc, AssetLayout::Cherry).unwrap();
        assert_eq!(doc.find("asset", "external").unwrap().data, data);
        assert_eq!(parts(&doc)[0]["uri"], "file:///outside/report.pdf");
        assert_eq!(parts(&doc)[0]["asset_id"], "external");
        assert!(doc.assets.is_empty());
        assert_eq!(doc.diagnostics.len(), 1);
        assert_eq!(doc.diagnostics[0].code, "source_file_missing");
        assert_eq!(doc.diagnostics[0].severity, Severity::Info);
    }

    #[test]
    fn cherry_remaps_unsafe_ids_with_all_portable_links_and_preserves_extension() {
        let id = "assets/photo";
        let mut doc = with_parts("chatgpt", json!([{
            "kind":"image", "asset_id":id, "providerMetadata":{"cherry":{"fileEntryId":id}},
            "native":{"asset_id":id}
        }]));
        attach(&mut doc, id, "files/a/photo.jpg");
        doc.push(Entity::new("artifact", "file", json!({"file_entry_id":id}))).unwrap();
        doc.push(Entity::new("assistant", "a", json!({"related_asset_ids":[id],"avatar_asset_id":id}))).unwrap();
        project_assets(&mut doc, AssetLayout::Cherry).unwrap();
        let asset = doc.of("asset").next().unwrap();
        assert!(Uuid::parse_str(&asset.id).is_ok());
        assert_eq!(asset.data["entry"], format!("Data/Files/{}.jpg", asset.id));
        assert_eq!(parts(&doc)[0]["uri"], asset.data["entry"]);
        assert_eq!(parts(&doc)[0]["asset_id"], asset.id);
        assert_eq!(parts(&doc)[0]["providerMetadata"]["cherry"]["fileEntryId"], asset.id);
        assert_eq!(parts(&doc)[0]["native"]["asset_id"], id);
        assert_eq!(doc.find("artifact", "file").unwrap().data["file_entry_id"], asset.id);
        assert_eq!(doc.find("assistant", "a").unwrap().data["related_asset_ids"][0], asset.id);
        assert_eq!(doc.find("assistant", "a").unwrap().data["avatar_asset_id"], asset.id);
        assert_eq!(doc.read_asset(&asset.id, 0, id.len()).unwrap(), id.as_bytes());
        assert!(!doc.assets.contains_key(id));
        doc.validate().unwrap();
    }
}
