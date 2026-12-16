//! Combine two portable graphs before the target projects its native layout.
//! IDs are allocated on the source side only, except for live base records
//! shadowed by a deletion marker. Nothing is written to the graph as provenance.

use crate::{reference_kind, scoped_id, Diagnostic, Document, Entity, Error};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use uuid::Uuid;

type Key<'a> = (&'a str, &'a str);
type Index<'a> = HashMap<Key<'a>, usize>;

fn key(e: &Entity) -> Key<'_> {
    (&e.kind, &e.id)
}

fn field<'a>(e: &'a Entity, name: &str) -> &'a str {
    e.data[name].as_str().unwrap_or_default()
}

fn original(e: &Entity) -> &str {
    e.data["original_id"].as_str().unwrap_or(&e.id)
}

fn conflict() -> Error {
    Error::new("input.conflict", "Inconsistent identities or references in the merged graph")
}

// serde_json preserves source object order. Identity, unlike presentation,
// must not depend on this order. Arrays (in particular parts) stay ordered.
fn digest(data: &Value) -> String {
    let mut sorted = data.clone();
    sorted.sort_all_objects();
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &sorted).expect("JSON values serialize to a digest");
    format!("{:x}", hash.finalize())
}

/// Deterministic collision IDs, in probe order. Use the source identity and
/// payload before rewriting any references, including for scoped messages.
pub fn candidates(format: &str, entity: &Entity) -> impl Iterator<Item = String> {
    const ESCAPE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
    let name = format!("urn:libchatbackups:{}/{}/{}/{}",
        utf8_percent_encode(format, ESCAPE), utf8_percent_encode(&entity.kind, ESCAPE),
        utf8_percent_encode(&entity.id, ESCAPE), digest(&entity.data));
    (0_u64..).map(move |n| {
        if n == 0 {
            Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
        } else {
            Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{name}/{n}").as_bytes()).to_string()
        }
    })
}

fn tombstone(e: &Entity) -> Option<Key<'_>> {
    if e.kind != "tombstone" { return None; }
    let kind = ["entity_kind", "target_kind", "entity_type", "scope", "kind"].into_iter()
        .find_map(|name| e.data[name].as_str())?;
    let id = e.data["entity_id"].as_str().or_else(|| e.data["target_id"].as_str()).unwrap_or(&e.id);
    let kind = match kind {
        "worldBook" => "world_book",
        "quickPhrase" => "quick_phrase",
        "mcpServer" => "mcp_server",
        "groupChat" => "group_chat",
        "workspaceFile" => "workspace_file",
        _ => kind,
    };
    Some((kind, id))
}

fn shadowed(e: &Entity, deleted: &HashSet<Key<'_>>) -> bool {
    e.kind != "tombstone" && (deleted.contains(&key(e)) || match e.kind.as_str() {
        "message" => deleted.contains(&("message", original(e))),
        "memory_doc" | "memory_entry" => deleted.contains(&("memory", &e.id)),
        _ => false,
    })
}

// Keep references typed. Text, tool arguments, payloads and snapshots can
// contain arbitrary keys and strings that happen to resemble portable IDs.
fn target<'a>(owner: &str, name: &'a str) -> Option<&'a str> {
    if let Some(kind) = reference_kind(owner, name) { return Some(kind); }
    Some(match name {
        "sender_id" | "subagent_ids" | "assistantId" => "assistant",
        "member_ids" if owner == "group_chat" => "assistant",
        "tag_ids" if owner == "assistant" => "assistant_tag",
        "providers_order" => "provider",
        "favoriteModels" | "translateModeId" | "pinned_models" => "model",
        _ if name.ends_with("ModelId") || name.ends_with("_model") => "model",
        "owner_session_id" | "delivery_sender_session_id" => "conversation",
        "reply_id" | "reply_to_id" | "parent_message_id" | "revision_id" | "source_message_id"
        | "target_message_id" | "reply_to_message_id" | "messageId" | "messageIds" => "message",
        "parent_id" if owner == "task" => "task",
        "mcp_id" | "mcp_server_id" | "mcp_server_ids" => "mcp_server",
        "assetId" => "asset",
        "generationItemId" => "generation_item",
        "selectedTTSProviderId" | "selectedASRProviderId" => "speech_service",
        _ if name.ends_with("_assistant_id") => "assistant",
        _ if name.ends_with("_provider_id") => "provider",
        _ if name.ends_with("_model_id") && owner != "model" => "model",
        // Typed extensions can add `foo_id` or `foo_ids` without teaching
        // the core about the codec that owns `foo`. Never rewrite local IDs.
        "original_id" | "call_id" | "api_model_id" | "group_id" | "subgroup_id" => return None,
        _ => name.strip_suffix("_id").or_else(|| name.strip_suffix("_ids"))?,
    })
}

#[derive(Default)]
struct Links<'a> {
    ids: HashMap<Key<'a>, String>,
    raw: HashMap<&'a str, String>,
    // Equivalent bytes can already exist under multiple names in the base.
    hashes: HashMap<String, String>,
    entries: HashMap<&'a str, String>,
    groups: HashMap<Key<'a>, String>,
    // A provider's logical name is not necessarily the model entity ID.
    models: HashMap<Key<'a>, String>,
}

impl<'a> Links<'a> {
    fn id<'s>(&'s self, kind: &'s str, id: &'s str) -> &'s str {
        self.ids.get(&(kind, id)).map(String::as_str).unwrap_or(id)
    }

    fn map(&mut self, e: &'a Entity, to: String) {
        if e.id != to { self.ids.insert(key(e), to); }
    }

    fn value(&self, value: &mut Value, kind: &str, provider: &str) {
        if let Some(items) = value.as_array_mut() {
            for item in items { self.value(item, kind, provider); }
            return;
        }
        let Some(old) = value.as_str() else { return };
        if old.is_empty() || old == "__global__" { return; }
        if kind == "model" {
            if let Some((p, name)) = old.split_once("::") {
                let mapped = self.models.get(&(p, name)).map(String::as_str).unwrap_or(name);
                if mapped != name || self.id("provider", p) != p {
                    *value = format!("{}::{mapped}", self.id("provider", p)).into();
                }
                return;
            }
            if let Some(mapped) = self.models.get(&(provider, old)) {
                if old != mapped { *value = mapped.clone().into(); }
                return;
            }
        }
        let mut mapped = self.id(kind, old);
        if kind == "mcp_server" && mapped == old { mapped = self.id("mcp", old); }
        if old != mapped { *value = mapped.into(); }
    }

    fn rewrite(&self, owner: &str, data: &mut Value) {
        match data {
            Value::Array(items) => for item in items { self.rewrite(owner, item); },
            Value::Object(obj) => {
                // Some portable join records carry an explicit discriminator
                // instead of a statically named foreign key.
                for (discriminator, field) in [("target_type", "target_id"), ("source_type", "source_id"), ("entity_kind", "entity_id")] {
                    if obj.contains_key(field) {
                        let mut value = std::mem::take(&mut obj[field]);
                        if let Some(kind) = obj.get(discriminator).and_then(Value::as_str) {
                            self.value(&mut value, kind, "");
                        }
                        obj[field] = value;
                    }
                }
                for (provider, model) in [("provider_id", "model_id"), ("chat_model_provider", "chat_model_id"),
                    ("subagent_provider_id", "subagent_model_id")] {
                    if owner != "model" && obj.contains_key(model) {
                        let mut value = std::mem::take(&mut obj[model]);
                        let p = obj.get(provider).and_then(Value::as_str).unwrap_or_default();
                        self.value(&mut value, "model", p);
                        obj[model] = value;
                    }
                }
                for (name, value) in obj {
                    match name.as_str() {
                        "native" | "raw" | "metadata" | "input_json" | "arguments" | "raw_payload"
                        | "model_snapshot" | "payload" | "content" | "text" | "model_id" | "chat_model_id"
                        | "subagent_model_id" | "api_model_id" | "source_id" | "target_id" | "entity_id" => (),
                        "uri" | "entry" | "avatar" | "entries" => self.path(value),
                        "path" if matches!(owner, "asset" | "document" | "skill" | "message") => self.path(value),
                        _ => if let Some(kind) = target(owner, name.trim_end_matches("_v1")) {
                            self.value(value, kind, "");
                        } else { self.rewrite(owner, value); },
                    }
                }
            }
            _ => (),
        }
    }

    fn path(&self, value: &mut Value) {
        if let Some(items) = value.as_array_mut() {
            for item in items { self.path(item); }
        } else if let Some(path) = value.as_str() {
            if let Some(new) = self.entries.get(path) {
                *value = new.clone().into();
            } else if let Some((scheme, entry)) = path.split_once(":///") {
                if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                    if let Some(new) = self.entries.get(entry) { *value = format!("{scheme}:///{new}").into(); }
                }
            }
        }
    }

    fn preference(&self, name: &str, value: &mut Value) {
        let name = name.trim_end_matches("_v1");
        let (owner, kind) = match name {
            "assistant_tag_map" => ("assistant", "assistant_tag"),
            "instruction_injections_active_ids_by_assistant" => ("assistant", "instruction"),
            "world_books_active_ids_by_assistant" => ("assistant", "world_book"),
            "provider_group_map" => ("provider", "provider_group"),
            _ => {
                if let Some(kind) = target("preference", name) { self.value(value, kind, ""); }
                return;
            }
        };
        if let Some(map) = value.as_object_mut() {
            for (id, mut refs) in std::mem::take(map) {
                self.value(&mut refs, kind, "");
                let dest = self.ids.get(&(owner, id.as_str())).cloned().unwrap_or(id);
                map.insert(dest, refs);
            }
        }
    }

    fn same_message(&self, source: &Entity, old: &Entity, parent: Option<&str>) -> bool {
        if old.data["parent_id"].as_str() != parent { return false; }
        // A codec's original spelling of a part is not its portable content.
        // Compare the ordered tool tree recursively; only managed local URI
        // spellings can be replaced by a proven byte identity.
        for name in ["parts", "attachments", "asset_ids", "asset_id"] {
            let mut value = source.data[name].clone();
            if name.starts_with("asset_") { self.value(&mut value, "asset", ""); }
            else { self.rewrite("message", &mut value); }
            if !self.same_content(&value, &old.data[name]) { return false; }
        }
        ["role", "created_ms", "created_us", "created_raw", "updated_ms", "updated_us", "updated_raw",
            "finished_ms", "finished_us", "finished_raw", "duration_ms", "content", "text"]
            .iter().all(|&k| source.data.get(k) == old.data.get(k))
    }

    fn same_content(&self, left: &Value, right: &Value) -> bool {
        match (left, right) {
            (Value::Array(a), Value::Array(b)) => a.len() == b.len()
                && a.iter().zip(b).all(|(x, y)| self.same_content(x, y)),
            (Value::Object(a), Value::Object(b)) => {
                let hash = |v: &Value| v["asset_id"].as_str().and_then(|id| self.hashes.get(id));
                let managed = hash(left).is_some_and(|digest| hash(right) == Some(digest));
                let local = |v: &Value| v["uri"].as_str().is_none_or(|s| {
                    !["http:", "https:", "data:"].iter().any(|prefix| {
                        s.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                    })
                });
                let skip = |key: &str| key == "native" || (managed &&
                    (key == "asset_id" || (key == "uri" && local(left) && local(right))));
                a.iter().all(|(key, value)| skip(key) || b.get(key).is_some_and(|other| {
                    if key == "output" || key == "parts" { self.same_content(value, other) } else { value == other }
                })) && b.keys().all(|key| skip(key) || a.contains_key(key))
            }
            _ => left == right,
        }
    }

    fn apply(&self, row: &mut Entity) {
        if row.kind != "tombstone" {
            self.rewrite(&row.kind, &mut row.data);
            if row.kind == "preference" {
                if let Some(value) = row.data.get_mut("value") { self.preference(&row.id, value); }
            }
            if let Some(raw) = self.raw.get(row.id.as_str()) {
                if row.kind == "message" { row.data["original_id"] = raw.clone().into(); }
            }
            if matches!(row.kind.as_str(), "message" | "revision_group") {
                if let Some(group) = self.groups.get(&key(row)) {
                    row.data["group_id"] = group.clone().into();
                }
            }
        }
        if let Some(id) = self.ids.get(&key(row)) { row.id = id.clone(); }
    }
}

// Deletion markers keep their original subjects on both sides. Move a live
// base identity first, including the scoped keys of messages under a moved chat.
fn move_base<'a>(base: &'a Document, deleted: &HashSet<Key<'_>>) -> Links<'a> {
    let mut links = Links::default();
    if deleted.is_empty() { return links; }
    let occupied: HashSet<_> = base.entities.iter().map(key).collect();
    let mut used = HashSet::new();
    for e in base.entities.iter().filter(|e| e.kind != "message" && shadowed(e, deleted)) {
        let id = candidates(&base.format, e).find(|id| {
            let k = (e.kind.as_str(), id.as_str());
            !occupied.contains(&k) && !deleted.contains(&k) && used.insert(id.clone())
        }).expect("unbounded collision sequence");
        links.map(e, id);
    }
    for e in base.of("message") {
        let cid = field(e, "conversation_id");
        let dest = links.id("conversation", cid);
        if shadowed(e, deleted) {
            let raw = candidates(&base.format, e).find(|id| {
                let scoped = scoped_id(dest, id);
                !occupied.contains(&("message", scoped.as_str())) && !deleted.contains(&("message", scoped.as_str()))
                    && !deleted.contains(&("message", id.as_str())) && used.insert(id.clone())
            }).expect("unbounded collision sequence");
            let id = scoped_id(dest, &raw);
            links.raw.insert(&e.id, raw);
            links.map(e, id);
        } else if dest != cid {
            links.map(e, scoped_id(dest, original(e)));
        }
    }
    links
}

struct Planner<'a, 'b> {
    doc: &'a Document,
    base: &'b Document,
    index: Index<'b>,
    reserved: HashSet<Key<'a>>,
    deleted: HashSet<Key<'a>>,
    links: Links<'a>,
    // If two sources share a destination, only its first row is copied.
    skip: HashSet<Key<'a>>,
}

impl<'a, 'b> Planner<'a, 'b> {
    fn old(&self, kind: &str, id: &str) -> Option<&'b Entity> {
        self.index.get(&(kind, id)).map(|&i| &self.base.entities[i])
    }

    fn allocate(&self, e: &Entity, same: impl Fn(&Entity) -> bool) -> String {
        candidates(&self.doc.format, e).find(|id| {
            let k = (e.kind.as_str(), id.as_str());
            !self.reserved.contains(&k) && !self.deleted.contains(&k) && self.old(&e.kind, id).is_none_or(&same)
        }).expect("unbounded collision sequence")
    }

    fn assets(&mut self) -> Result<(), Error> {
        let mut hashes = HashMap::new();
        let mut paths = BTreeSet::new();
        for e in self.base.of("asset") {
            let path = field(e, "entry");
            if !path.is_empty() { paths.insert(path.to_lowercase()); }
            if let Some(blob) = self.base.assets.get(&e.id) {
                let hash = blob.sha256()?;
                self.links.hashes.insert(e.id.clone(), hash.clone());
                hashes.entry(hash).or_insert_with(|| (e.id.clone(), path.to_owned()));
            }
        }
        for e in self.doc.of("asset") {
            let path = field(e, "entry");
            let hash = self.doc.assets.get(&e.id).map(|b| b.sha256()).transpose()?;
            if let Some((id, entry)) = hash.as_ref().and_then(|hash| hashes.get(hash)) {
                self.links.map(e, id.clone());
                if path != entry && !path.is_empty() && !entry.is_empty() {
                    self.links.entries.insert(path, entry.clone());
                }
                self.skip.insert(key(e));
                continue;
            }
            let same = |other: &Entity| hash.is_none() && !self.base.assets.contains_key(&other.id)
                && e.data.as_object().zip(other.data.as_object()).is_some_and(|(a, b)| {
                    a.len() == b.len() && a.iter().all(|(k, v)| k == "entry" || b.get(k) == Some(v))
                        && (path == field(other, "entry") || field(other, "entry").rsplit('/').next().is_some_and(|file|
                            file.starts_with(&digest(&e.data)[..16]) && file.ends_with(path.rsplit('/').next().unwrap_or_default())))
                });
            let id = if shadowed(e, &self.deleted) || self.old("asset", &e.id).is_some_and(|old| !same(old)) {
                self.allocate(e, same)
            } else { e.id.clone() };
            if let Some(old) = self.old("asset", &id) {
                if !path.is_empty() && path != field(old, "entry") { self.links.entries.insert(path, field(old, "entry").into()); }
                self.skip.insert(key(e));
            } else if !path.is_empty() {
                let mut entry = path.to_owned();
                if !available(&paths, path) {
                    let (dir, file) = path.rsplit_once('/').map_or(("", path), |(_, file)| (&path[..path.len()-file.len()], file));
                    let prefix = if file_parent(&paths, path) { "" } else { dir };
                    let sum = hash.clone().unwrap_or_else(|| digest(&e.data));
                    entry = (0_u64..).map(|n| if n == 0 { format!("{prefix}{}-{file}", &sum[..16]) }
                        else { format!("{prefix}{}-{n}-{file}", &sum[..16]) })
                        .find(|name| available(&paths, name)).expect("unbounded collision sequence");
                    self.links.entries.insert(path, entry.clone());
                }
                paths.insert(entry.to_lowercase());
            }
            if let Some(hash) = hash {
                self.links.hashes.insert(id.clone(), hash.clone());
                let entry = self.links.entries.get(path).map(String::as_str).unwrap_or(path);
                hashes.insert(hash, (id.clone(), entry.to_owned()));
            }
            self.links.map(e, id);
        }
        Ok(())
    }

    fn conversations(&mut self) {
        let mut roots: HashMap<&str, Vec<&Entity>> = HashMap::new();
        for e in self.doc.of("message").filter(|e| e.data["parent_id"].is_null()) {
            roots.entry(field(e, "conversation_id")).or_default().push(e);
        }
        let mut existing = HashMap::new();
        let mut owners = HashSet::new();
        for e in self.base.of("message").filter(|e| e.data["parent_id"].is_null()) {
            let cid = field(e, "conversation_id");
            owners.insert(cid);
            existing.insert((cid, original(e)), e);
        }
        for e in self.doc.of("conversation") {
            let same = |other: &Entity| {
                let Some(roots) = roots.get(e.id.as_str()) else {
                    // Empty conversations have no ancestry to infer. Only an
                    // exact identity, including any rewritten links, can match.
                    return !owners.contains(other.id.as_str()) && equivalent(e, other, &self.links);
                };
                roots.iter().any(|root| {
                    existing.get(&(other.id.as_str(), original(root))).is_some_and(|old| self.links.same_message(root, old, None))
                        || candidates(&self.doc.format, root).map_while(|id| existing.get(&(other.id.as_str(), id.as_str())).copied())
                            .any(|old| self.links.same_message(root, old, None))
                })
            };
            if shadowed(e, &self.deleted) || self.old("conversation", &e.id).is_some_and(|old| !same(old)) {
                let id = self.allocate(e, same);
                self.links.map(e, id);
            }
        }
    }

    fn messages(&mut self) -> Result<(), Error> {
        let mut seen = HashSet::new();
        let mut trail = Vec::new();
        let by_id: HashMap<_, _> = self.doc.of("message").map(|e| (e.id.as_str(), e)).collect();
        let by_original: HashMap<_, _> = self.base.of("message").map(|e| ((field(e, "conversation_id"), original(e)), e)).collect();
        for message in self.doc.of("message") {
            let mut cursor = message;
            while seen.insert(cursor.id.as_str()) {
                trail.push(cursor);
                let Some(parent) = cursor.data["parent_id"].as_str() else { break };
                cursor = by_id.get(parent).ok_or_else(conflict)?;
            }
            while let Some(e) = trail.pop() {
                let cid = field(e, "conversation_id");
                let dest = self.links.id("conversation", cid);
                let parent = e.data["parent_id"].as_str().map(|p| self.links.id("message", p));
                let same = |old: &Entity| field(old, "conversation_id") == dest && self.links.same_message(e, old, parent);
                let mut id = if dest == cid { e.id.clone() } else { scoped_id(dest, original(e)) };
                let existing = by_original.get(&(dest, original(e))).copied().or_else(|| self.old("message", &id));
                if shadowed(e, &self.deleted) || self.deleted.contains(&("message", id.as_str())) || existing.is_some_and(|old| !same(old)) {
                    let raw = candidates(&self.doc.format, e).find(|raw| {
                        let id = scoped_id(dest, raw);
                        let k = ("message", id.as_str());
                        !self.deleted.contains(&k) && !self.deleted.contains(&("message", raw.as_str()))
                            && !self.reserved.contains(&k) && self.old("message", &id).is_none_or(&same)
                    }).expect("unbounded collision sequence");
                    id = scoped_id(dest, &raw);
                    self.links.raw.insert(&e.id, raw);
                } else if let Some(old) = existing { id.clone_from(&old.id); }
                self.links.map(e, id);
            }
        }
        Ok(())
    }

    fn revisions(&mut self) -> Result<(), Error> {
        let mut membership = HashMap::new();
        for e in self.base.of("revision_group") {
            for id in members(e)? { membership.insert(id.as_str().ok_or_else(conflict)?, e); }
        }
        for e in self.doc.of("revision_group") {
            let mut overlap = None;
            for id in members(e)? {
                let mapped = self.links.id("message", id.as_str().ok_or_else(conflict)?);
                if let Some(&old) = membership.get(mapped) {
                    if overlap.is_some_and(|prev: &Entity| prev.id != old.id) { return Err(conflict()); }
                    overlap = Some(old);
                }
            }
            let cid = self.links.id("conversation", field(e, "conversation_id"));
            let same = |other: &Entity| field(other, "conversation_id") == cid
                && e.data["subgroup_id"] == other.data["subgroup_id"] && e.data["speaker_id"] == other.data["speaker_id"];
            let id = if let Some(old) = overlap { old.id.clone() }
                else if shadowed(e, &self.deleted) || self.old("revision_group", &e.id).is_some_and(|old| !same(old)) {
                    self.allocate(e, same)
                } else { continue };
            let group = self.old("revision_group", &id).and_then(|g| g.data["group_id"].as_str()).unwrap_or(&id);
            if group != field(e, "group_id") && e.data["group_id"].is_string() {
                self.links.groups.insert(key(e), group.into());
                for member in members(e)? { self.links.groups.insert(("message", member.as_str().ok_or_else(conflict)?), group.into()); }
            }
            self.links.map(e, id);
        }
        Ok(())
    }

    fn records(&mut self) -> Result<(), Error> {
        // Compare *after* binding foreign keys. A new row may have kept its
        // original ID on first import but now reference a remapped account.
        // Its original ID must become eligible again as soon as that account
        // is resolved. Track dependants to avoid rescanning entire histories.
        let rows: Vec<_> = self.doc.entities.iter().filter(|e| {
            !matches!(e.kind.as_str(), "asset" | "conversation" | "message" | "revision_group" | "preference")
                && (self.index.contains_key(&key(e)) || shadowed(e, &self.deleted))
        }).collect();
        let mut dependants = HashMap::<&str, Vec<usize>>::new();
        let mut pending = std::collections::VecDeque::new();
        for (i, e) in rows.iter().enumerate() {
            let mut stack = vec![&e.data];
            while let Some(value) = stack.pop() {
                match value {
                    Value::Array(items) => stack.extend(items),
                    Value::Object(map) => for (name, v) in map {
                        if !matches!(name.as_str(), "native" | "raw" | "metadata" | "payload" | "model_snapshot" | "input_json") {
                            stack.push(v);
                        }
                    },
                    Value::String(id) => {
                        if let Some((provider, _)) = id.split_once("::") {
                            dependants.entry(provider).or_default().push(i);
                        }
                        dependants.entry(id).or_default().push(i);
                    }
                    _ => (),
                }
            }
            pending.push_back(i);
        }
        let mut queued = vec![true; rows.len()];
        let mut changes = vec![0usize; rows.len()];
        while let Some(i) = pending.pop_front() {
            queued[i] = false;
            let e = rows[i];
            let same = |other: &Entity| equivalent(e, other, &self.links);
            let id = if shadowed(e, &self.deleted) || self.old(&e.kind, &e.id).is_some_and(|old| !same(old)) {
                self.allocate(e, same)
            } else { e.id.clone() };
            if self.links.id(&e.kind, &e.id) == id { continue; }
            changes[i] += 1;
            if changes[i] > rows.len() + 1 { return Err(conflict()); }
            if e.id == id { self.links.ids.remove(&key(e)); } else { self.links.map(e, id); }
            if let Some(users) = dependants.get(e.id.as_str()) {
                for &user in users {
                    if !queued[user] { queued[user] = true; pending.push_back(user); }
                }
            }
        }
        Ok(())
    }
}

fn file_parent(paths: &BTreeSet<String>, path: &str) -> bool {
    path.match_indices('/').any(|(i, _)| paths.contains(&path[..i].to_lowercase()))
}

fn available(paths: &BTreeSet<String>, path: &str) -> bool {
    let folded = path.to_lowercase();
    let prefix = format!("{folded}/");
    !paths.contains(&folded) && !file_parent(paths, path)
        && !paths.range(prefix.clone()..).next().is_some_and(|p| p.starts_with(&prefix))
}

fn equivalent(source: &Entity, other: &Entity, links: &Links<'_>) -> bool {
    let mut mapped = source.clone();
    links.apply(&mut mapped);
    if mapped.data == other.data { return true; }
    if !matches!(source.kind.as_str(), "provider" | "assistant" | "model" | "mcp_server" | "skill") { return false; }
    let state = |name: &str| matches!(name, "enabled" | "enable" | "is_enabled" | "is_default");
    let (Some(left), Some(right)) = (mapped.data.as_object(), other.data.as_object()) else { return false };
    left.iter().all(|(k, v)| state(k) || right.get(k) == Some(v)) && right.keys().all(|k| state(k) || left.contains_key(k))
}

fn members(e: &Entity) -> Result<&Vec<Value>, Error> {
    e.data["message_ids"].as_array().ok_or_else(conflict)
}

fn combine_group(old: &mut Entity, row: &mut Entity) -> Result<(), Error> {
    let mut ids = std::mem::take(old.data["message_ids"].as_array_mut().ok_or_else(conflict)?);
    let mut versions = std::mem::take(old.data["version_numbers"].as_array_mut().ok_or_else(conflict)?);
    let positions: HashMap<_, _> = ids.iter().enumerate().map(|(i, id)| (id.as_str().unwrap_or_default().to_owned(), i)).collect();
    for (id, version) in members(row)?.iter().zip(row.data["version_numbers"].as_array().ok_or_else(conflict)?) {
        if let Some(&i) = positions.get(id.as_str().ok_or_else(conflict)?) { versions[i] = version.clone(); }
        else { ids.push(id.clone()); versions.push(version.clone()); }
    }
    row.data["message_ids"] = Value::Array(ids);
    row.data["version_numbers"] = Value::Array(versions);
    if row.data["selection_explicit"] == false && !old.data["selected_message_id"].is_null() {
        if let Some(fields) = row.data.as_object_mut() { fields.remove("selected_message_id"); fields.remove("selection_explicit"); }
    }
    Ok(())
}

// A new active path can choose a previously unselected revision, even if
// the import didn't carry the target's explicit revision groups.
fn align_selections(out: &mut Document, active: &HashSet<String>) {
    let parents: HashMap<_, _> = out.of("message").map(|m| (m.id.as_str(), m.data["parent_id"].as_str())).collect();
    let mut chosen = HashSet::new();
    for c in out.of("conversation").filter(|e| active.contains(&e.id)) {
        let mut next = c.data["active_node_id"].as_str();
        while let Some(id) = next {
            if !chosen.insert(id.to_owned()) { break; }
            next = parents.get(id).copied().flatten();
        }
    }
    for group in out.entities.iter_mut().filter(|e| e.kind == "revision_group") {
        if let Some(id) = group.data["message_ids"].as_array().and_then(|ids| ids.iter().find(|id| id.as_str().is_some_and(|s| chosen.contains(s)))) {
            if group.data["selected_message_id"] != *id {
                group.data["selected_message_id"] = id.clone();
                out.dirty.insert((group.kind.clone(), group.id.clone()));
            }
        }
    }
}

fn merge_settings(out: &mut Document, doc: &Document, links: &Links<'_>) -> Result<usize, Error> {
    let Some(incoming) = doc.native.get("settings").and_then(Value::as_object) else { return Ok(0) };
    let native = out.native.as_object_mut().ok_or_else(conflict)?;
    let settings = native.entry("settings").or_insert_with(|| Value::Object(Map::new()));
    if settings.is_null() { *settings = Value::Object(Map::new()); }
    let target = settings.as_object_mut().ok_or_else(conflict)?;
    let preferences: HashSet<_> = doc.of("preference").map(|e| e.id.as_str()).collect();
    let mut conflicts = 0;
    for (name, value) in incoming {
        // A normalized preference is authoritative over its native mirror.
        // A removed preference is absent, not an instruction to replay the
        // stale mirror or to delete that key from the other document.
        if preferences.contains(name.as_str()) || doc.dirty.contains(&("preference".into(), name.clone())) { continue; }
        let mut value = value.clone();
        links.rewrite("preference", &mut value);
        links.preference(name, &mut value);
        if target.get(name).is_some_and(|old| *old != value) { conflicts += 1; }
        target.insert(name.clone(), value);
    }
    for pref in out.entities.iter_mut().filter(|e| e.kind == "preference") {
        if !incoming.contains_key(&pref.id) || preferences.contains(pref.id.as_str())
            || doc.dirty.contains(&(pref.kind.clone(), pref.id.clone())) { continue; }
        if let Some(value) = target.get(&pref.id) {
            if pref.data.get("value") != Some(value) {
                pref.data["value"] = value.clone();
                out.dirty.insert((pref.kind.clone(), pref.id.clone()));
            }
        }
    }
    Ok(conflicts)
}

/// Import into a copy of the target. The caller performs target-specific
/// projection on the import before combining it with the existing backup.
pub fn merge_documents(doc: &Document, base: &Document) -> Result<Document, Error> {
    doc.validate()?;
    base.validate()?;
    let deleted: HashSet<_> = base.entities.iter().chain(&doc.entities).filter_map(tombstone).collect();
    let collisions = base.entities.iter().chain(&doc.entities).filter(|e| shadowed(e, &deleted)).count();
    let moved = move_base(base, &deleted);
    let mut out = base.clone();
    out.scope.extend(doc.scope.iter().cloned());
    out.encrypted |= doc.encrypted;
    for source in &doc.sources { if !out.sources.contains(source) { out.sources.push(source.clone()); } }
    for d in &doc.diagnostics { if !out.diagnostics.contains(d) { out.diagnostics.push(d.clone()); } }
    if !moved.ids.is_empty() {
        for (row, old) in out.entities.iter_mut().zip(&base.entities) {
            moved.apply(row);
            if row != old {
                out.dirty.insert((old.kind.clone(), old.id.clone()));
                out.dirty.insert((row.kind.clone(), row.id.clone()));
                if row.kind == "asset" {
                    if let Some(blob) = out.assets.remove(&old.id) { out.assets.insert(row.id.clone(), blob); }
                }
            }
        }
        if let Some(settings) = out.native.get_mut("settings") { moved.rewrite("preference", settings); }
    }
    let mut plan = Planner {
        doc, base: &out, deleted, links: Links::default(), skip: HashSet::new(),
        reserved: doc.entities.iter().map(key).collect(),
        index: out.entities.iter().enumerate().map(|(i, e)| (key(e), i)).collect(),
    };
    plan.assets()?;
    for e in doc.of("model") {
        let logical = field(e, "model_id");
        plan.links.models.insert((field(e, "provider_id"), logical), logical.into());
    }
    // Resolve configuration owners before matching conversations that may
    // have no messages at all. Remaining links can then follow scoped IDs.
    plan.records()?;
    plan.conversations();
    plan.messages()?;
    plan.revisions()?;
    if plan.links.ids.keys().any(|(kind, _)| matches!(*kind, "conversation" | "message" | "revision_group")) {
        plan.records()?;
    }
    // Keep only indices into the base snapshot across the mutation boundary;
    // clone each added row once and avoid staging a second copy of the graph.
    let destinations: Vec<_> = doc.entities.iter().map(|e| {
        let id = plan.links.id(&e.kind, &e.id);
        plan.index.get(&(e.kind.as_str(), id)).copied()
    }).collect();
    let skip = plan.skip;
    let links = plan.links;
    let mut conflicts = merge_settings(&mut out, doc, &links)?;
    let mut active = HashSet::new();
    for (source, index) in doc.entities.iter().zip(destinations) {
        if skip.contains(&key(source)) { continue; }
        let mut row = source.clone();
        links.apply(&mut row);
        if row.kind == "preference" {
            if let Some(value) = row.data.get("value") {
                let previous = index.and_then(|i| out.entities[i].data.get("value")).or_else(|| out.native["settings"].get(&row.id));
                if previous.is_some_and(|v| v != value) { conflicts += 1; }
                if let Some(settings) = out.native.get_mut("settings").and_then(Value::as_object_mut) {
                    settings.insert(row.id.clone(), value.clone());
                }
            }
        }
        if row.kind == "conversation" && row.data.get("active_node_id").is_some() {
            active.insert(row.id.clone());
        }
        if let Some(i) = index {
            let old = &mut out.entities[i];
            if row == *old { continue; }
            if row.kind == "revision_group" { combine_group(old, &mut row)?; }
            let data = row.data.as_object_mut().ok_or_else(conflict)?;
            let existing = old.data.as_object_mut().ok_or_else(conflict)?;
            for (name, v) in std::mem::take(data) {
                if matches!(name.as_str(), "enabled" | "enable" | "is_enabled" | "is_default") && existing.get(&name).is_some_and(|prev| prev != &v) { conflicts += 1; }
                existing.insert(name, v);
            }
            out.dirty.insert((row.kind, row.id));
        } else {
            if row.kind == "asset" {
                if let Some(blob) = doc.assets.get(&source.id) { out.assets.insert(row.id.clone(), blob.clone()); }
            }
            out.dirty.insert((row.kind.clone(), row.id.clone()));
            out.push(row)?;
        }
    }
    align_selections(&mut out, &active);
    if conflicts != 0 {
        out.diagnostics.push(Diagnostic::loss("merge.setting_overridden", "settings",
            "Explicit imported settings replaced existing values.").counted(conflicts));
    }
    if collisions != 0 {
        let report = Diagnostic::info("merge.tombstone_conflict", "tombstone",
            "Live records were reassigned to retain deletion markers.").counted(collisions);
        if !out.diagnostics.contains(&report) { out.diagnostics.push(report); }
    }
    out.validate()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Blob, Severity};
    use serde_json::json;

    fn add(doc: &mut Document, kind: &str, id: &str, data: Value) {
        doc.push(Entity::new(kind, id, data)).unwrap();
    }

    fn mid(raw: &str) -> String {
        scoped_id("c", raw)
    }

    fn chat(answer: &str) -> Document {
        let mut doc = Document::new("client");
        doc.scope.insert("chats".into());
        add(&mut doc, "conversation", "c", json!({"title":"title", "active_node_id":mid("tail")}));
        // Deliberately child first. The last message is identical in both
        // sources except for the identity of its parent after reconciliation.
        for (id, parent, text) in [
            ("tail", Some("answer"), "same followup"),
            ("answer", Some("root"), answer),
            ("root", None, "question"),
        ] {
            add(&mut doc, "message", &mid(id), json!({
                "original_id":id, "conversation_id":"c", "parent_id":parent.map(mid),
                "role":if id == "answer" { "assistant" } else { "user" },
                "created_ms":0, "parts":[{"kind":"text", "text":text}]
            }));
        }
        doc
    }

    fn repeat(doc: &Document, once: &Document) {
        let twice = merge_documents(doc, once).unwrap();
        assert_eq!(twice.entities, once.entities);
        assert_eq!(twice.native, once.native);
        assert_eq!(twice.scope, once.scope);
        assert_eq!(twice.diagnostics, once.diagnostics);
        assert_eq!(twice.dirty, once.dirty);
        assert!(twice.assets.keys().eq(once.assets.keys()));
        for (id, blob) in &twice.assets {
            assert_eq!(blob.sha256().unwrap(), once.assets[id].sha256().unwrap());
        }
    }

    #[test]
    fn common_prefix_keeps_both_subtrees_and_moves_only_imported_links() {
        let base = chat("base");
        let mut doc = chat("import");
        add(&mut doc, "artifact", "x", json!({
            "conversation_id":"c", "message_id":mid("tail"),
            "payload":{"message_id":mid("tail")}, "native":{"message_id":mid("tail")}
        }));
        let merged = merge_documents(&doc, &base).unwrap();
        assert_eq!(merged.of("conversation").count(), 1);
        assert_eq!(merged.of("message").count(), 5);
        let selected = field(merged.find("conversation", "c").unwrap(), "active_node_id");
        assert_ne!(selected, mid("tail"));
        let child = merged.find("message", selected).unwrap();
        let answer = merged.find("message", field(child, "parent_id")).unwrap();
        assert_eq!(answer.data["parts"][0]["text"], "import");
        assert_eq!(answer.data["parent_id"], mid("root"));
        assert_eq!(answer.id, mid(original(answer)));
        assert_ne!(answer.id, mid("answer"));
        assert_eq!(merged.find("message", &mid("tail")).unwrap().data["parent_id"], mid("answer"));
        let artifact = merged.find("artifact", "x").unwrap();
        assert_eq!(artifact.data["message_id"], selected);
        assert_eq!(artifact.data["payload"]["message_id"], mid("tail"));
        assert_eq!(artifact.data["native"]["message_id"], mid("tail"));
        assert_eq!(base.entities[0].data["active_node_id"], mid("tail"));
        assert_eq!(doc.entities[0].data["active_node_id"], mid("tail"));
        assert!(merged.diagnostics.is_empty());
        repeat(&doc, &merged);
    }

    #[test]
    fn no_shared_root_keeps_conversations_separate_and_rescopes_children() {
        let base = chat("same");
        for change in [json!({"created_ms":null}), json!({"role":"system"}),
            json!({"parts":[{"kind":"text","text":"different"}]})] {
            let mut doc = base.clone();
            doc.entities[3].data.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            let merged = merge_documents(&doc, &base).unwrap();
            let other = merged.of("conversation").nth(1).unwrap();
            assert_ne!(other.id, "c");
            assert_eq!(other.data["active_node_id"], scoped_id(&other.id, "tail"));
            assert_eq!(merged.of("message").count(), 6);
            let child = merged.find("message", &scoped_id(&other.id, "answer")).unwrap();
            assert_eq!(child.data["parent_id"], scoped_id(&other.id, "root"));
            repeat(&doc, &merged);
        }
    }

    #[test]
    fn imported_revision_selection_keeps_base_only_revisions_and_real_numbers() {
        let mut base = chat("first");
        let mut doc = chat("second");
        for (d, version) in [(&mut base, 7), (&mut doc, 43)] {
            add(d, "revision_group", "g", json!({
                "conversation_id":"c", "message_ids":[mid("answer")], "version_numbers":[version],
                "selected_message_id":mid("answer"), "selection_explicit":true
            }));
        }
        let merged = merge_documents(&doc, &base).unwrap();
        let g = &merged.find("revision_group", "g").unwrap().data;
        assert_eq!(g["version_numbers"], json!([7,43]));
        assert_eq!(g["message_ids"][0], mid("answer"));
        assert_eq!(g["selected_message_id"], g["message_ids"][1]);
        repeat(&doc, &merged);
    }

    #[test]
    fn identity_collisions_propagate_through_forward_references_and_defaults() {
        let mut base = Document::new("client");
        let mut doc = Document::new("client");
        for (d, secret) in [(&mut base, "existing-key"), (&mut doc, "imported-key")] {
            add(d, "assistant", "a", json!({"name":"same", "provider_id":"p", "model_id":"m"}));
            add(d, "model", "model-row", json!({"provider_id":"p", "model_id":"m"}));
            add(d, "provider", "p", json!({"name":"same", "api_key":secret}));
            add(d, "preference", "default_assistant_id", json!({"value":"a"}));
            add(d, "preference", "selected_model", json!({"value":"p::m"}));
        }
        add(&mut doc, "project", "new", json!({"assistant_id":"a", "instructions":"p"}));
        let merged = merge_documents(&doc, &base).unwrap();
        for kind in ["assistant", "model", "provider"] { assert_eq!(merged.of(kind).count(), 2); }
        let imported = merged.of("provider").nth(1).unwrap();
        let assistant = merged.of("assistant").nth(1).unwrap();
        assert_eq!(merged.find("provider", "p").unwrap().data["api_key"], "existing-key");
        assert_eq!(imported.data["api_key"], "imported-key");
        assert_eq!(assistant.data["provider_id"], imported.id);
        assert_eq!(assistant.data["model_id"], "m");
        assert_eq!(merged.of("model").nth(1).unwrap().data["provider_id"], imported.id);
        assert_eq!(merged.find("project", "new").unwrap().data["assistant_id"], assistant.id);
        assert_eq!(merged.find("preference", "default_assistant_id").unwrap().data["value"], assistant.id);
        assert_eq!(merged.find("preference", "selected_model").unwrap().data["value"], format!("{}::m", imported.id));
        assert!(!format!("{:?}", merged.diagnostics).contains("-key"));
        repeat(&doc, &merged);
    }

    #[test]
    fn explicit_global_settings_win_without_filling_in_absent_fields() {
        let mut base = Document::new("target");
        base.scope.insert("chats".into());
        base.native = json!({"schema_version":9,"settings":{"keep":1,"enabled":true,"list":[1],"clear":"value"}});
        let mut doc = Document::new("source");
        doc.encrypted = true;
        doc.scope.insert("settings".into());
        doc.native = json!({"schema_version":3,"settings":{"enabled":false,"list":[],"clear":null}});
        add(&mut doc, "preference", "enabled", json!({"value":false}));
        let merged = merge_documents(&doc, &base).unwrap();
        assert_eq!(merged.native, json!({"schema_version":9,"settings":{"keep":1,"enabled":false,"list":[],"clear":null}}));
        assert!(merged.encrypted && merged.scope.contains("chats") && merged.scope.contains("settings"));
        assert_eq!(merged.format, "target");
        assert_eq!(merged.diagnostics.iter().filter(|d| d.severity == Severity::Loss).map(|d| d.count).sum::<usize>(), 3);
        repeat(&doc, &merged);
    }

    #[test]
    fn digest_reuse_and_path_renaming_rewrite_nested_references_not_text() {
        let mut base = Document::new("client");
        base.add_asset("old", "files/a", Blob::from(vec![0])).unwrap();
        let mut doc = chat("x");
        doc.add_asset("same", "files/b", Blob::from(vec![0])).unwrap();
        doc.add_asset("old", "FILES/A", Blob::from(vec![1])).unwrap();
        doc.entities[2].data["parts"] = json!([{"kind":"tool","output":[
            {"kind":"image", "asset_id":"same", "uri":"files/b"},
            {"kind":"file", "asset_id":"old", "uri":"FILES/A"},
            {"kind":"text", "text":"FILES/A"}
        ]}]);
        let merged = merge_documents(&doc, &base).unwrap();
        assert_eq!(merged.assets.len(), 2);
        let parts = &merged.find("message", &mid("answer")).unwrap().data["parts"][0]["output"];
        assert_eq!(parts[0]["asset_id"], "old");
        assert_eq!(parts[0]["uri"], "files/a");
        let id = parts[1]["asset_id"].as_str().unwrap();
        assert_eq!(merged.read_asset(id, 0, 1).unwrap(), [1]);
        assert_eq!(merged.read_asset("old", 0, 1).unwrap(), [0]);
        assert_ne!(parts[1]["uri"], "FILES/A");
        assert_eq!(parts[1]["uri"], merged.find("asset", id).unwrap().data["entry"]);
        assert_eq!(parts[2]["text"], "FILES/A");
        repeat(&doc, &merged);
    }

    #[test]
    fn tombstones_preserve_live_graph_from_either_side() {
        let live = chat("here");
        let mut deleted = Document::new("client");
        add(&mut deleted, "tombstone", "t1", json!({"entity_kind":"conversation", "entity_id":"c"}));
        add(&mut deleted, "tombstone", "t2", json!({"scope":"message", "entity_id":"answer"}));
        for (doc, base) in [(&live, &deleted), (&deleted, &live)] {
            let merged = merge_documents(doc, base).unwrap();
            assert_eq!(merged.of("tombstone").count(), 2);
            assert_eq!(merged.find("tombstone", "t1").unwrap().data["entity_id"], "c");
            assert!(merged.find("conversation", "c").is_none());
            assert_eq!(merged.of("message").count(), 3);
            assert!(merged.of("message").all(|e| original(e) != "answer"));
            assert!(merged.diagnostics.iter().any(|d| d.code == "merge.tombstone_conflict" && d.count == 2));
            repeat(doc, &merged);
        }
    }

    #[test]
    fn canonical_uuid_escapes_segments_sorts_keys_and_skips_occupied_ids() {
        let mut base = Document::new("target");
        let mut doc = Document::new("source/a");
        let data = json!({"b":2,"a":{"z":0,"c":"x"}});
        let sum = format!("{:x}", Sha256::digest(br#"{"a":{"c":"x","z":0},"b":2}"#));
        let name = format!("urn:libchatbackups:source%2Fa/task/a%2Fb%20%25/{sum}");
        let first = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
        let next = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{name}/1").as_bytes()).to_string();
        add(&mut base, "task", "a/b %", json!({"b":1}));
        add(&mut base, "task", &first, json!({"b":3}));
        add(&mut doc, "task", "a/b %", data.clone());
        let merged = merge_documents(&doc, &base).unwrap();
        assert_eq!(merged.find("task", &next).unwrap().data, data);
        repeat(&doc, &merged);
    }
}
