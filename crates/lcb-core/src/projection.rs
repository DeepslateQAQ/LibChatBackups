//! Projection of the portable entity fields. Run these helpers on the source view
//! before merging with an existing backup, so permissions and unqualified names
//! are resolved only against the source's assistants and providers.
use crate::{Diagnostic, Document, Entity, Error, Severity};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use uuid::Uuid;

/// Drop unsupported entity kinds after the codec has mapped equivalent kinds
/// and their references. A present, empty domain is still recorded in `scope`.
pub fn project_domains(doc: &mut Document, supported: &[&str]) {
    let mut dropped = BTreeMap::<String, usize>::new();
    doc.entities.retain_mut(|entity| {
        if supported.contains(&entity.kind.as_str()) {
            return true;
        }
        if let Some(count) = dropped.get_mut(&entity.kind) {
            *count += 1;
        } else {
            dropped.insert(entity.kind.clone(), 1);
        }
        doc.dirty.insert((std::mem::take(&mut entity.kind), std::mem::take(&mut entity.id)));
        false
    });
    if !supported.contains(&"asset") {
        doc.assets.clear();
    }
    for (kind, count) in dropped {
        doc.diagnostics.push(Diagnostic::loss(
            "unsupported_data", &kind, "The target cannot represent this entity kind.",
        ).counted(count));
    }
}

fn string<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.as_str().filter(|s| !s.is_empty())
}

/// Supply an unprivileged assistant only for targets requiring an owner for
/// ordinary, unbound conversations. Never infer an account from a model name.
pub fn ensure_assistant(doc: &mut Document) {
    let groups: HashSet<_> = doc.of("group_chat")
        .filter_map(|group| string(&group.data, "conversation_id"))
        .collect();
    let assistants: HashSet<_> = doc.of("assistant").map(|a| a.id.as_str()).collect();
    let mut unresolved = 0;
    let mut missing = Vec::new();
    for (index, entity) in doc.entities.iter().enumerate() {
        let data = &entity.data;
        if entity.kind == "conversation" && data.is_object()
            && !groups.contains(entity.id.as_str())
            && string(data, "group_chat_id").is_none()
            && !matches!(string(data, "conversation_kind"), Some("group" | "groupChat"))
            && string(&data["extras"], "groupChat.id").is_none()
        {
            if let Some(id) = string(data, "assistant_id") {
                if assistants.contains(id) {
                    continue;
                }
                unresolved += 1;
            }
            missing.push(index);
        }
    }
    if missing.is_empty() {
        return;
    }
    if unresolved > 0 {
        doc.diagnostics.push(Diagnostic::loss(
            "identity_reference_unresolved", "assistant",
            "A conversation's assistant was unavailable. An unprivileged assistant was substituted.",
        ).counted(unresolved));
    }
    let data = json!({
        "name": doc.format, "system_prompt": "", "enable": false, "use_global": false,
        "tools": [], "mcp_ids": [], "skill_ids": [], "provider_id": null, "model_id": null,
    });
    let mut attempt = 0usize;
    let id = loop {
        let name = format!("urn:libchatbackups:assistant/{}/{attempt}", doc.format);
        let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
        match doc.find("assistant", &id) {
            None => {
                doc.entities.push(Entity::new("assistant", &id, data));
                doc.dirty.insert(("assistant".into(), id.clone()));
                doc.diagnostics.push(Diagnostic::info(
                    "value_defaulted", "assistant", "A source-specific assistant was created without accounts or tools.",
                ));
                break id;
            }
            Some(existing) if existing.data == data => break id,
            Some(_) => attempt += 1,
        }
    };
    doc.scope.insert("assistants".into());
    for index in missing {
        let conversation = &mut doc.entities[index];
        conversation.data["assistant_id"] = Value::String(id.clone());
        doc.dirty.insert((conversation.kind.clone(), conversation.id.clone()));
    }
}

#[derive(Clone, Copy)]
struct Model<'a> {
    id: &'a str,
    provider: &'a str,
    logical: &'a str,
}

/// An exact logical ID takes precedence over an API request name. A `None`
/// value marks a collision; an empty provider indexes unqualified references.
type Names<'a> = HashMap<(&'a str, &'a str), Option<Model<'a>>>;

#[derive(Default)]
pub(crate) struct ModelIndex<'a> {
    logical: Names<'a>,
    aliases: Names<'a>,
}

#[derive(PartialEq, Eq)]
enum Resolution {
    Unchanged,
    Normalized,
    Cleared,
}

#[derive(Default)]
struct ModelChanges {
    changed: bool,
    cleared: usize,
}

impl ModelChanges {
    fn record(&mut self, result: Resolution) {
        self.changed |= result != Resolution::Unchanged;
        self.cleared += usize::from(result == Resolution::Cleared);
    }
}

impl<'a> ModelIndex<'a> {
    pub(crate) fn build(models: impl Iterator<Item = &'a Entity>) -> Self {
        let mut index = Self::default();
        for entity in models {
            let Some(provider) = string(&entity.data, "provider_id") else { continue };
            let Some(logical) = string(&entity.data, "model_id") else { continue };
            let model = Model { id: &entity.id, provider, logical };
            Self::insert(&mut index.logical, model, logical);
            if model.id != logical {
                Self::insert(&mut index.aliases, model, model.id);
            }
            if let Some(alias) = string(&entity.data, "api_model_id").filter(|&s| s != logical && s != model.id) {
                Self::insert(&mut index.aliases, model, alias);
            }
        }
        index
    }

    pub(crate) fn resolves(&self, provider: &str, name: &str) -> bool {
        self.lookup(provider, name).is_some()
    }

    fn insert(names: &mut Names<'a>, model: Model<'a>, name: &'a str) {
        for provider in [model.provider, ""] {
            names.entry((provider, name)).and_modify(|slot| {
                if slot.is_some_and(|old| old.id != model.id) {
                    *slot = None;
                }
            }).or_insert(Some(model));
        }
    }

    fn lookup(&self, provider: &str, name: &str) -> Option<Model<'a>> {
        let key = (provider, name);
        self.logical.get(&key).or_else(|| self.aliases.get(&key)).copied().flatten()
    }

    fn resolve_pair(&self, data: &mut Value, provider: &str, name: &str) -> Resolution {
        let raw = &data[name];
        if raw.is_null() || raw == "" {
            return Resolution::Unchanged;
        }
        let provider_id = match &data[provider] {
            Value::Null => Some(""),
            value => value.as_str(),
        };
        let resolved = provider_id.zip(raw.as_str()).and_then(|(id, model)| self.lookup(id, model));
        if let Some(model) = resolved {
            if raw == model.logical && provider_id == Some(model.provider) {
                return Resolution::Unchanged;
            }
            if raw != model.logical {
                data[name] = Value::String(model.logical.into());
            }
            if string(data, provider) != Some(model.provider) {
                data[provider] = Value::String(model.provider.into());
            }
            Resolution::Normalized
        } else {
            data[name] = Value::Null;
            if data.get(provider).is_some() {
                data[provider] = Value::Null;
            }
            Resolution::Cleared
        }
    }

    fn resolve_preference(&self, entity: &mut Entity, changes: &mut ModelChanges) {
        let key = entity.id.as_str();
        let Some(value) = entity.data.get_mut("value") else { return };
        if key == "pinned_models_v1" {
            if let Some(items) = value.as_array_mut() {
                items.retain_mut(|item| {
                    let result = self.resolve_selection(item, true);
                    let keep = result != Resolution::Cleared;
                    changes.record(result);
                    keep
                });
            }
            return;
        }
        // Per-model maps contain settings, not a single active selection.
        if key.ends_with("_by_model_v1") || value.is_null() || value.as_str() == Some("") {
            return;
        }
        if key == "model_id" || key.ends_with("_model") || key.ends_with("_model_id")
            || key.ends_with("_model_v1") || key.ends_with("ModelId") || key == "translateModeId"
        {
            if value.is_object() {
                changes.record(self.resolve_pair(value, "provider_id", "model_id"));
            } else {
                changes.record(self.resolve_selection(value, false));
            }
        }
    }

    fn resolve_selection(&self, value: &mut Value, pinned: bool) -> Resolution {
        let Some(raw) = value.as_str() else {
            *value = Value::Null;
            return Resolution::Cleared;
        };
        let qualified = raw.split_once("::");
        let (provider, name) = qualified.unwrap_or(("", raw));
        let Some(model) = self.lookup(provider, name) else {
            *value = Value::Null;
            return Resolution::Cleared;
        };
        if pinned || qualified.is_some() {
            if name == model.logical && provider == model.provider {
                return Resolution::Unchanged;
            }
            *value = Value::String(format!("{}::{}", model.provider, model.logical));
        } else if raw != model.id {
            *value = Value::String(model.id.into());
        } else {
            return Resolution::Unchanged;
        }
        Resolution::Normalized
    }
}

/// Normalize active `(provider_id, model_id)`, `(chat_model_provider, chat_model_id)`
/// and assistant `(subagent_provider_id, subagent_model_id)` pairs. Pinned model
/// lists retain source order and use `provider::logical` for each surviving entry.
/// Entity IDs and `model.data.api_model_id` are aliases only when unique.
/// Message model snapshots are historical observations and remain untouched.
pub fn resolve_models(doc: &mut Document) {
    let mut providers = HashSet::new();
    let mut models = Vec::new();
    let mut bindings = Vec::new();
    for entity in &mut doc.entities {
        match entity.kind.as_str() {
            "provider" => { providers.insert(entity.id.as_str()); }
            "model" => models.push(&*entity),
            "assistant" | "conversation" | "group_chat" | "project" | "task" | "preference" => {
                bindings.push(entity);
            }
            _ => {}
        }
    }
    let index = ModelIndex::build(models.into_iter().filter(|e| {
        string(&e.data, "provider_id").is_some_and(|id| providers.contains(id))
    }));
    let mut unresolved = BTreeMap::new();
    for entity in bindings {
        let mut changes = ModelChanges::default();
        let category = if entity.kind == "preference" {
            index.resolve_preference(entity, &mut changes);
            "settings model"
        } else {
            let category = match entity.kind.as_str() {
                "assistant" => "assistant model",
                "conversation" => "conversation model",
                _ => "model",
            };
            let fields = &mut entity.data;
            changes.record(index.resolve_pair(fields, "provider_id", "model_id"));
            changes.record(index.resolve_pair(fields, "chat_model_provider", "chat_model_id"));
            if entity.kind == "assistant" {
                changes.record(index.resolve_pair(fields, "subagent_provider_id", "subagent_model_id"));
            }
            category
        };
        if changes.changed {
            doc.dirty.insert((entity.kind.clone(), entity.id.clone()));
        }
        if changes.cleared != 0 {
            *unresolved.entry(category).or_insert(0) += changes.cleared;
        }
    }
    for (category, count) in unresolved {
        doc.diagnostics.push(Diagnostic::loss(
            "identity_reference_unresolved", category,
            "An active model reference was absent or ambiguous and has been cleared.",
        ).counted(count));
    }
}

/// Native memory representations used by the portable projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryLayout {
    /// `memory_doc` has `assistant_id`, `path`, `content`, `updated_ms` and `pinned`.
    Markdown,
    /// `memory` has `assistant_id`, `content` and a decimal integer entity ID.
    Legacy,
    /// `memory_entry` has `scope`, `assistant_id`, `type`, `status`, `content`,
    /// `source`, `created_us`, `updated_us` and `related_ids`.
    Typed,
}

impl MemoryLayout {
    fn kind(self) -> &'static str {
        match self {
            Self::Markdown => "memory_doc",
            Self::Legacy => "memory",
            Self::Typed => "memory_entry",
        }
    }

    fn converts(self, entity: &Entity) -> bool {
        entity.kind != self.kind() && matches!(entity.kind.as_str(), "memory_doc" | "memory" | "memory_entry")
    }
}

const GLOBAL: &str = "__global__";
const PROFILE: &str = "/profile.md";
const PREFERENCES: &str = "/preferences.md";

/// Convert memory entities in the source's own assistant namespace. Already
/// native records, including dormant/archived records, keep all original fields.
/// Markdown and legacy owners use `__global__` for the shared library. Typed
/// global entries instead apply alongside each assistant's private entries.
pub fn project_memories(doc: &mut Document, layout: MemoryLayout) -> Result<(), Error> {
    if !doc.entities.iter().any(|e| layout.converts(e)) {
        return Ok(());
    }
    let mut result = Memories::default();
    let mut private_libraries = false;
    match layout {
        MemoryLayout::Typed => result.make_typed(doc)?,
        MemoryLayout::Markdown | MemoryLayout::Legacy => {
            let mut ids = LegacyIds::default();
            if layout == MemoryLayout::Markdown {
                result.upgrade_legacy(doc)?;
            } else {
                ids.existing.extend(doc.of("memory").filter_map(|e| e.id.parse::<i64>().ok()));
                for file in doc.of("memory_doc") {
                    ids.add(&mut result.entities, owner(file)?, content(file)?);
                    result.loss("unsupported_data", "Legacy memory cannot keep document paths or update times.");
                }
            }
            if doc.of("memory_entry").next().is_some() {
                result.expand_typed(doc, layout, &mut ids)?;
                private_libraries = true;
            }
        }
    }

    // Validate before making any change to the source, including assistant flags.
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    for entry in doc.of(layout.kind()).chain(&result.entities) {
        if !ids.insert(&entry.id) || (layout == MemoryLayout::Markdown
            && !paths.insert((owner(entry)?, field(entry, "path")?)))
        {
            return Err(Error::new("input.conflict", "Two memories have the same target identity."));
        }
    }
    doc.entities.retain_mut(|entity| {
        if !layout.converts(entity) {
            return true;
        }
        doc.dirty.insert((std::mem::take(&mut entity.kind), std::mem::take(&mut entity.id)));
        false
    });
    if private_libraries {
        for assistant in doc.entities.iter_mut().filter(|e| e.kind == "assistant") {
            if assistant.data.is_object() && assistant.data["use_global"] != false {
                doc.dirty.insert((assistant.kind.clone(), assistant.id.clone()));
                assistant.data["use_global"] = Value::Bool(false);
            }
        }
    }
    doc.dirty.extend(result.entities.iter().map(|e| (e.kind.clone(), e.id.clone())));
    doc.entities.extend(result.entities);
    doc.diagnostics.extend(result.diagnostics);
    Ok(())
}

fn invalid_memory() -> Error {
    Error::new("input.invalid", "Memory data has an invalid owner, content, path, identity or timestamp.")
}

fn field<'a>(entity: &'a Entity, key: &str) -> Result<&'a str, Error> {
    string(&entity.data, key).ok_or_else(invalid_memory)
}

fn owner(entity: &Entity) -> Result<&str, Error> {
    field(entity, "assistant_id")
}

fn content(entity: &Entity) -> Result<&str, Error> {
    entity.data["content"].as_str().ok_or_else(invalid_memory)
}

fn clock(entity: &Entity, key: &str) -> Result<Option<i64>, Error> {
    match &entity.data[key] {
        Value::Null => Ok(None),
        value => value.as_i64().or_else(|| value.as_str()?.parse().ok())
            .map(Some).ok_or_else(invalid_memory),
    }
}

fn micros(entry: &Entity, us: &str, ms: &str) -> Result<Option<i64>, Error> {
    if let Some(value) = clock(entry, us)? {
        return Ok(Some(value));
    }
    clock(entry, ms)?.map(|value| value.checked_mul(1000).ok_or_else(invalid_memory)).transpose()
}

fn memory_id(kind: &str, owner: &str, local: &str) -> String {
    let name = format!("urn:libchatbackups:{kind}/{}:{owner}{local}", owner.len());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

#[derive(Default)]
struct LegacyIds {
    existing: HashSet<i64>,
    next: i64,
}

impl LegacyIds {
    fn add(&mut self, output: &mut Vec<Entity>, owner: &str, text: &str) {
        self.next += 1;
        while self.existing.contains(&self.next) {
            self.next += 1;
        }
        output.push(Entity::new("memory", self.next.to_string(), json!({
            "assistant_id": owner, "content": text,
        })));
    }
}

#[derive(Default)]
struct Memories {
    entities: Vec<Entity>,
    diagnostics: Vec<Diagnostic>,
}

impl Memories {
    fn note(&mut self, severity: Severity, code: &str, detail: &str) {
        if let Some(note) = self.diagnostics.iter_mut()
            .find(|d| d.severity == severity && d.code == code && d.detail == detail)
        {
            note.count += 1;
        } else {
            self.diagnostics.push(match severity {
                Severity::Info => Diagnostic::info(code, "memory", detail),
                _ => Diagnostic::loss(code, "memory", detail),
            });
        }
    }

    fn loss(&mut self, code: &str, detail: &str) {
        self.note(Severity::Loss, code, detail);
    }

    fn defaulted(&mut self, detail: &str) {
        self.note(Severity::Info, "value_defaulted", detail);
    }

    fn blank(&mut self) {
        self.loss("memory_blank_content_unsupported", "A memory with blank content was omitted.");
    }

    fn markdown(&mut self, owner: &str, path: &str, text: String, updated: i64) {
        if text.len() > 48 * 1024 {
            self.defaulted("Memory exceeds 48KiB. All content was retained but native editing may be limited.");
        }
        let mut data = json!({"assistant_id": owner, "path": path, "updated_ms": updated, "pinned": true});
        data["content"] = Value::String(text);
        self.entities.push(Entity::new("memory_doc", memory_id("memory_doc", owner, path), data));
    }

    fn upgrade_legacy(&mut self, doc: &Document) -> Result<(), Error> {
        let mut by_owner = BTreeMap::<_, Vec<_>>::new();
        for entry in doc.of("memory") {
            let id = entry.id.parse::<i64>().map_err(|_| invalid_memory())?;
            by_owner.entry(owner(entry)?).or_default().push((id, content(entry)?));
        }
        if by_owner.is_empty() {
            return Ok(());
        }
        let now = Utc::now().timestamp_millis();
        for (owner, mut entries) in by_owner {
            entries.sort_unstable_by_key(|&(id, _)| id);
            let mut profile = String::new();
            for (_, text) in entries {
                if text.trim().is_empty() {
                    self.blank();
                    continue;
                }
                if profile.is_empty() {
                    profile.push_str("---\nname: profile\ndescription: Who the user is\n---\n\n");
                }
                profile.push_str("- [stated] ");
                // Handle both CRLF and lone CR, like Python's splitlines().
                let lines = text.trim().lines().flat_map(|line| line.split('\r'));
                for (index, line) in lines.enumerate() {
                    if index > 0 {
                        profile.push(' ');
                    }
                    profile.push_str(line.trim());
                }
                profile.push('\n');
            }
            if !profile.is_empty() {
                self.markdown(owner, PROFILE, profile, now);
                self.defaulted("The legacy profile uses the migration time as its update time.");
            }
        }
        Ok(())
    }

    fn make_typed(&mut self, doc: &Document) -> Result<(), Error> {
        let mut assistants = HashMap::new();
        let mut shared = Vec::new();
        for assistant in doc.of("assistant") {
            let uses_global = assistant.data["use_global"] == true;
            assistants.insert(assistant.id.as_str(), uses_global);
            if uses_global {
                shared.push(assistant.id.as_str());
            }
        }
        for file in doc.entities.iter().filter(|e| e.kind == "memory_doc" || e.kind == "memory") {
            let text = content(file)?;
            if text.trim().is_empty() {
                self.blank();
                continue;
            }
            let source = owner(file)?;
            let targets = if source == GLOBAL {
                if shared.is_empty() {
                    self.loss("unsupported_data", "No assistant opted in to this shared memory.");
                    continue;
                }
                self.loss("memory_visibility_changed", "A shared memory became separate private copies for opted-in assistants.");
                shared.as_slice()
            } else if assistants.contains_key(source) {
                std::slice::from_ref(&source)
            } else {
                self.loss("memory_visibility_changed", "A private memory had no matching target assistant and was omitted.");
                continue;
            };
            let ty = if file.kind == "memory_doc" {
                let path = field(file, "path")?;
                if !matches!(path, PROFILE | PREFERENCES) {
                    self.loss("unsupported_data", "A memory document's custom path could not be retained.");
                }
                if path == PROFILE { "identity" } else { "instruction" }
            } else {
                "instruction"
            };
            let micros = match micros(file, "updated_us", "updated_ms")? {
                Some(value) => {
                    self.defaulted("A memory creation time was derived from its update time.");
                    value
                }
                None => {
                    self.defaulted("A memory without a source clock was assigned epoch zero.");
                    0
                }
            };
            for &target in targets {
                let dormant = source != GLOBAL && assistants[target];
                let id = memory_id(&file.kind, target, &file.id);
                self.entities.push(Entity::new("memory_entry", id, json!({
                    "assistant_id": target, "scope": "assistant", "type": ty,
                    "status": if dormant { "archived" } else { "active" },
                    "content": text, "source": "manual", "created_us": micros,
                    "updated_us": micros, "related_ids": [],
                })));
            }
        }
        Ok(())
    }

    fn expand_typed(&mut self, doc: &Document, layout: MemoryLayout, ids: &mut LegacyIds) -> Result<(), Error> {
        let mut global = Vec::new();
        let mut private = BTreeMap::<_, Vec<_>>::new();
        let orphan_id = memory_id("memory", "", "orphan");
        let orphan_conflict = doc.find("assistant", &orphan_id).is_some();
        for entry in doc.of("memory_entry") {
            let text = content(entry)?;
            if text.trim().is_empty() {
                self.blank();
                continue;
            }
            if !entry.data["status"].is_null() && entry.data["status"] != "active" {
                self.loss("unsupported_data", "Archived or inactive memories cannot be activated in the target.");
                continue;
            }
            let library = match &entry.data["scope"] {
                scope if scope == "global" => &mut global,
                scope if scope.is_null() || scope == "assistant" => {
                    let owner = string(&entry.data, "assistant_id").unwrap_or(&orphan_id);
                    if owner == GLOBAL || (orphan_conflict && owner == orphan_id) {
                        return Err(invalid_memory());
                    }
                    private.entry(owner).or_default()
                }
                _ => {
                    self.loss("unsupported_data", "The target does not support this memory scope.");
                    continue;
                }
            };
            let kind = string(&entry.data, "type").unwrap_or("instruction");
            let created = micros(entry, "created_us", "created_ms")?;
            let updated = micros(entry, "updated_us", "updated_ms")?;
            let section = match kind {
                "identity" => 0,
                "workflow" => 1,
                "voice" => 2,
                "instruction" => 3,
                _ => 4,
            };
            library.push(Typed { id: &entry.id, text, section, created: created.unwrap_or_default(), updated });
            if layout == MemoryLayout::Legacy {
                self.loss("unsupported_data", "Legacy memory stores only the owner and content of an entry.");
            } else {
                if section == 4 || created.is_some() || entry.data["related_ids"].as_array().is_some_and(|ids| !ids.is_empty())
                    || string(&entry.data, "source").is_some_and(|v| v != "manual")
                {
                    self.loss("unsupported_data", "A Markdown file cannot retain all typed memory metadata.");
                }
                if updated.is_some_and(|value| value % 1000 != 0) {
                    self.loss("unsupported_data", "Memory update times have millisecond precision in Markdown.");
                }
            }
        }

        let mut has_assistant = false;
        for assistant in doc.of("assistant") {
            if assistant.id == GLOBAL || assistant.id.is_empty() {
                return Err(invalid_memory());
            }
            has_assistant = true;
            let owned = private.remove(assistant.id.as_str()).unwrap_or_default();
            self.library(&assistant.id, &global, owned, layout, ids);
        }
        if !global.is_empty() {
            let note = if has_assistant {
                Diagnostic::loss("memory_visibility_changed", "memory", "Global memories became independent copies in each assistant library.")
            } else {
                Diagnostic::loss("unsupported_data", "memory", "Global memories have no destination without an assistant.")
            };
            self.diagnostics.push(note.counted(global.len()));
        }
        // Keep orphan libraries separate. In particular, never make private
        // records global or copy global records into these inactive libraries.
        for (owner, entries) in private {
            self.library(owner, &[], entries, layout, ids);
            self.loss("memory_visibility_changed", "A private library was preserved without a matching assistant.");
        }
        Ok(())
    }

    fn library<'a>(&mut self, owner: &str, global: &[Typed<'a>], mut entries: Vec<Typed<'a>>,
        layout: MemoryLayout, ids: &mut LegacyIds) {
        if layout == MemoryLayout::Legacy {
            for item in global.iter().chain(&entries) {
                ids.add(&mut self.entities, owner, item.text);
            }
            return;
        }
        entries.extend_from_slice(global);
        if entries.is_empty() {
            return;
        }
        let updated = entries.iter().filter_map(|item| item.updated).max();
        if updated.is_none() {
            self.defaulted("A memory library without an update time was assigned epoch zero.");
        }
        if entries.len() > 1 {
            self.loss("unsupported_data", "Separate typed memories were combined into Markdown sections.");
        }
        let updated_ms = updated.unwrap_or_default().div_euclid(1000);
        entries.sort_unstable_by_key(|item| (item.section, item.created, item.id));
        let split = entries.partition_point(|item| item.section == 0);
        for (path, items) in [(PROFILE, &entries[..split]), (PREFERENCES, &entries[split..])] {
            if items.is_empty() {
                continue;
            }
            let mut body = String::new();
            let mut last = None;
            let mut number = 0;
            for item in items {
                let section = item.section.min(3);
                if last != Some(section) {
                    if last.is_some() {
                        body.push_str("\n\n");
                    }
                    body.push_str(["## Identity", "## Workflow", "## Voice", "## Instruction"][section]);
                    last = Some(section);
                    number = 0;
                }
                number += 1;
                write!(body, "\n\n### Memory {number}\n{}", item.text).expect("writing to String");
            }
            self.markdown(owner, path, body, updated_ms);
        }
    }
}

#[derive(Clone, Copy)]
struct Typed<'a> {
    id: &'a str,
    text: &'a str,
    section: usize,
    created: i64,
    updated: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(doc: &mut Document, kind: &str, id: &str, data: Value) {
        doc.push(Entity::new(kind, id, data)).unwrap();
    }

    fn losses(doc: &Document, code: &str) -> usize {
        doc.diagnostics.iter().filter(|d| d.severity == Severity::Loss && d.code == code)
            .map(|d| d.count).sum()
    }

    #[test]
    fn native_layout_is_not_rebuilt_or_filtered() {
        for (layout, data) in [
            (MemoryLayout::Markdown, json!({"path":"/extra/note.md", "pinned":false, "content":"\n"})),
            (MemoryLayout::Legacy, json!({"assistant_id":GLOBAL, "content":"   "})),
            (MemoryLayout::Typed, json!({"scope":"global", "status":"archived", "native":{"extra":1}})),
        ] {
            let mut doc = Document::new("source");
            add(&mut doc, layout.kind(), "10", data.clone());
            project_memories(&mut doc, layout).unwrap();
            assert_eq!(doc.entities.len(), 1);
            assert_eq!(doc.find(layout.kind(), "10").unwrap().data, data);
            assert!(doc.diagnostics.is_empty());
        }
    }

    #[test]
    fn legacy_profile_uses_numeric_order_and_collapses_lines_by_owner() {
        let mut doc = Document::new("source");
        for (id, owner, text) in [("10", "a", "last"), ("3", GLOBAL, "shared"),
            ("2", "a", "\n  first  \r\n line \n"), ("1", "b", " \n")] {
            add(&mut doc, "memory", id, json!({"assistant_id":owner, "content":text}));
        }
        project_memories(&mut doc, MemoryLayout::Markdown).unwrap();
        assert_eq!(doc.of("memory").count(), 0);
        assert_eq!(doc.of("memory_doc").count(), 2);
        let profile = &doc.of("memory_doc").find(|e| e.data["assistant_id"] == "a").unwrap().data;
        assert_eq!(profile["path"], PROFILE);
        assert_eq!(profile["content"], "---\nname: profile\ndescription: Who the user is\n---\n\n- [stated] first line\n- [stated] last\n");
        assert!(profile["updated_ms"].as_i64().unwrap() > 0);
        assert!(doc.diagnostics.iter().any(|d| d.code == "value_defaulted" && d.count == 2));
        assert_eq!(losses(&doc, "memory_blank_content_unsupported"), 1);
    }

    #[test]
    fn legacy_and_markdown_shared_libraries_follow_the_same_opt_in_rules() {
        for kind in ["memory", "memory_doc"] {
            let mut doc = Document::new("source");
            for id in ["a", "b", "c"] {
                add(&mut doc, "assistant", id, json!({"use_global":id != "c", "enable":id != "b"}));
            }
            for (id, owner, text) in [("1", GLOBAL, "shared"), ("2", "a", "private a"),
                ("3", "c", " private c\n"), ("4", "c", "\t")] {
                add(&mut doc, kind, id, json!({"assistant_id":owner, "content":text,
                    "path":PROFILE, "updated_ms":15}));
            }
            project_memories(&mut doc, MemoryLayout::Typed).unwrap();
            let entries: Vec<_> = doc.of("memory_entry").collect();
            assert_eq!(entries.len(), 4);
            assert_ne!(entries[0].id, entries[1].id);
            for entry in &entries {
                assert_eq!(entry.data["scope"], "assistant");
                assert_eq!(entry.data["type"], if kind == "memory" { "instruction" } else { "identity" });
                assert_eq!(entry.data["created_us"], 15_000);
                assert_eq!(entry.data["updated_us"], 15_000);
            }
            assert_eq!(entries[0].data["assistant_id"], "a");
            assert_eq!(entries[1].data["assistant_id"], "b");
            assert_eq!(entries[0].data["status"], "active");
            assert_eq!(entries[1].data["content"], "shared");
            assert_eq!(entries[2].data["status"], "archived");
            assert_eq!(entries[3].data["content"], " private c\n");
            assert_eq!(entries[3].data["status"], "active");
            assert_eq!(doc.find("assistant", "b").unwrap().data["enable"], false);
            assert_eq!(losses(&doc, "memory_blank_content_unsupported"), 1);
            assert!(losses(&doc, "memory_visibility_changed") > 0);
        }
    }

    #[test]
    fn typed_libraries_preserve_text_and_order_sections_per_assistant() {
        let mut doc = Document::new("source");
        for id in ["a", "b"] {
            add(&mut doc, "assistant", id, json!({"use_global":true}));
        }
        add(&mut doc, "memory_entry", "global", json!({"scope":"global", "type":"identity",
            "content":"shared", "updated_us":5000}));
        for (id, ty, created, text) in [("q", "instruction", 1, "keep\n  indentation \n"),
            ("r", "voice", 5, "quiet"), ("z", "workflow", 3, "third"),
            ("y", "workflow", 2, "second"), ("x", "workflow", 2, "first")] {
            add(&mut doc, "memory_entry", id, json!({"assistant_id":"a", "type":ty,
                "content":text, "created_us":created, "updated_us":12999}));
        }
        add(&mut doc, "memory_entry", "gone", json!({"scope":"global", "status":"archived",
            "content":"hidden", "updated_us":90000}));
        project_memories(&mut doc, MemoryLayout::Markdown).unwrap();
        assert_eq!(doc.of("memory_doc").count(), 3);
        assert!(doc.of("assistant").all(|a| a.data["use_global"] == false));
        for file in doc.of("memory_doc") {
            let data = &file.data;
            assert_eq!(data["updated_ms"], if data["assistant_id"] == "a" { 12 } else { 5 });
            if data["path"] == PROFILE {
                assert_eq!(data["content"], "## Identity\n\n### Memory 1\nshared");
            } else {
                assert_eq!(data["assistant_id"], "a");
                assert_eq!(data["path"], PREFERENCES);
                assert_eq!(data["content"], concat!(
                    "## Workflow\n\n### Memory 1\nfirst\n\n### Memory 2\nsecond\n\n### Memory 3\nthird",
                    "\n\n## Voice\n\n### Memory 1\nquiet",
                    "\n\n## Instruction\n\n### Memory 1\nkeep\n  indentation \n"));
            }
        }
        assert!(losses(&doc, "unsupported_data") > 0);
    }

    #[test]
    fn no_assistant_drops_global_but_does_not_reassign_or_truncate_private_data() {
        let mut doc = Document::new("source");
        let long = "界".repeat(17_000);
        add(&mut doc, "memory_entry", "g", json!({"scope":"global", "content":"shared"}));
        add(&mut doc, "memory_entry", "p", json!({"assistant_id":"x", "content":long}));
        project_memories(&mut doc, MemoryLayout::Markdown).unwrap();
        assert_eq!(doc.entities.len(), 1);
        let file = &doc.entities[0].data;
        assert_eq!(file["assistant_id"], "x");
        assert!(file["content"].as_str().unwrap().ends_with(&long));
        assert!(!file["content"].as_str().unwrap().contains("shared"));
        assert!(doc.diagnostics.iter().any(|d| d.detail.contains("48KiB")));
        assert_eq!(losses(&doc, "unsupported_data"), 1);
    }

    #[test]
    fn legacy_downgrade_retains_one_body_per_file_and_active_entry() {
        let mut doc = Document::new("source");
        add(&mut doc, "assistant", "a", json!({}));
        add(&mut doc, "memory", "1", json!({"assistant_id":"a", "content":"old"}));
        add(&mut doc, "memory_doc", "f", json!({"assistant_id":"a", "path":"/other", "content":"raw"}));
        add(&mut doc, "memory_entry", "g", json!({"scope":"global", "content":"global"}));
        add(&mut doc, "memory_entry", "e", json!({"assistant_id":"a", "content":"mine"}));
        add(&mut doc, "memory_entry", "x", json!({"assistant_id":"a", "status":"archived", "content":"gone"}));
        project_memories(&mut doc, MemoryLayout::Legacy).unwrap();
        let rows: Vec<_> = doc.of("memory").map(|e| (e.id.as_str(), content(e).unwrap())).collect();
        assert_eq!(rows, [("1", "old"), ("2", "raw"), ("3", "global"), ("4", "mine")]);
    }

    #[test]
    fn invalid_clocks_and_path_collisions_leave_source_unchanged() {
        let mut doc = Document::new("source");
        add(&mut doc, "assistant", "a", json!({"use_global":true}));
        add(&mut doc, "memory_doc", "p", json!({"assistant_id":"a", "path":PROFILE,
            "content":"source", "updated_ms":i64::MAX}));
        add(&mut doc, "memory_entry", "q", json!({"assistant_id":"a", "type":"identity", "content":"new"}));
        let original = doc.entities.clone();
        assert!(project_memories(&mut doc, MemoryLayout::Typed).is_err());
        let err = project_memories(&mut doc, MemoryLayout::Markdown).unwrap_err();
        assert_eq!(err.code, "input.conflict");
        assert_eq!(doc.entities, original);
        assert!(doc.diagnostics.is_empty());
        assert!(doc.dirty.is_empty());
    }

    #[test]
    fn model_selection_requires_a_unique_retained_provider_and_model() {
        let mut doc = Document::new("source");
        for provider in ["p", "q"] {
            add(&mut doc, "provider", provider, json!({}));
        }
        for (id, provider, model, api) in [("mp", "p", "same", "alias"), ("mq", "q", "same", "request"),
            ("other", "q", "unique", "request"), ("lost", "removed", "unique", "alias")] {
            add(&mut doc, "model", id, json!({"provider_id":provider, "model_id":model, "api_model_id":api}));
        }
        add(&mut doc, "assistant", "unqualified", json!({"model_id":"same"}));
        add(&mut doc, "assistant", "ambiguous", json!({"provider_id":"q", "model_id":"request"}));
        add(&mut doc, "assistant", "qualified", json!({"provider_id":"p", "model_id":"alias"}));
        add(&mut doc, "assistant", "missing", json!({"provider_id":"missing", "model_id":"unique"}));
        add(&mut doc, "conversation", "c", json!({"chat_model_id":"unique"}));
        add(&mut doc, "preference", "selected_model_v1", json!({"value":"p::alias"}));
        add(&mut doc, "preference", "titleModelId", json!({"value":"lost"}));
        add(&mut doc, "message", "m", json!({"model_id":"historical"}));
        resolve_models(&mut doc);
        for id in ["unqualified", "ambiguous", "missing"] {
            let data = &doc.find("assistant", id).unwrap().data;
            assert!(data["model_id"].is_null() && data["provider_id"].is_null());
        }
        assert_eq!(doc.find("assistant", "qualified").unwrap().data["model_id"], "same");
        assert_eq!(doc.find("conversation", "c").unwrap().data["chat_model_provider"], "q");
        assert_eq!(doc.find("preference", "selected_model_v1").unwrap().data["value"], "p::same");
        assert!(doc.find("preference", "titleModelId").unwrap().data["value"].is_null());
        assert_eq!(doc.find("message", "m").unwrap().data["model_id"], "historical");
        assert!(doc.dirty.contains(&("conversation".into(), "c".into())));
        assert!(!doc.dirty.contains(&("message".into(), "m".into())));
        resolve_models(&mut doc);
        assert_eq!(losses(&doc, "identity_reference_unresolved"), 4);
    }

    #[test]
    fn subagent_bindings_and_pinned_models_resolve_independently() {
        let mut doc = Document::new("source");
        for provider in ["p", "q"] {
            add(&mut doc, "provider", provider, json!({}));
            add(&mut doc, "model", provider, json!({
                "provider_id":provider, "model_id":"logical", "api_model_id":"alias"
            }));
        }
        add(&mut doc, "assistant", "a", json!({
            "provider_id":"p", "model_id":"logical",
            "subagent_provider_id":"q", "subagent_model_id":"alias"
        }));
        add(&mut doc, "assistant", "b", json!({"subagent_model_id":"alias"}));
        add(&mut doc, "preference", "pinned_models_v1", json!({
            "value":["q::alias", "logical", "lost::logical", "p"]
        }));
        add(&mut doc, "preference", "reasoning_choice_by_model_v1", json!({"value":"{}"}));
        resolve_models(&mut doc);
        let assistant = &doc.find("assistant", "a").unwrap().data;
        assert_eq!(assistant["provider_id"], "p");
        assert_eq!(assistant["subagent_provider_id"], "q");
        assert_eq!(assistant["subagent_model_id"], "logical");
        assert!(doc.find("assistant", "b").unwrap().data["subagent_model_id"].is_null());
        let pins = &doc.find("preference", "pinned_models_v1").unwrap().data["value"];
        assert_eq!(pins, &json!(["q::logical", "p::logical"]));
        assert_eq!(doc.find("preference", "reasoning_choice_by_model_v1").unwrap().data["value"], "{}");
        assert_eq!(losses(&doc, "identity_reference_unresolved"), 3);
        doc.dirty.clear();
        resolve_models(&mut doc);
        assert!(doc.dirty.is_empty());
        assert_eq!(losses(&doc, "identity_reference_unresolved"), 3);
    }

    #[test]
    fn request_names_cannot_hide_a_logical_model_id() {
        let mut doc = Document::new("source");
        add(&mut doc, "provider", "p", json!({}));
        add(&mut doc, "model", "a", json!({"provider_id":"p", "model_id":"one", "api_model_id":"two"}));
        add(&mut doc, "model", "b", json!({"provider_id":"p", "model_id":"two"}));
        add(&mut doc, "assistant", "x", json!({"provider_id":"p", "model_id":"two"}));
        resolve_models(&mut doc);
        assert_eq!(doc.find("assistant", "x").unwrap().data["model_id"], "two");
        assert!(doc.diagnostics.is_empty());
        assert!(doc.dirty.is_empty());
    }

    #[test]
    fn assistant_creation_is_stable_and_does_not_bind_groups_or_models() {
        let mut doc = Document::new("source");
        add(&mut doc, "conversation", "group", json!({"extras":{"groupChat.id":"g"}}));
        ensure_assistant(&mut doc);
        assert_eq!(doc.of("assistant").count(), 0);
        add(&mut doc, "conversation", "c", json!({}));
        let mut other = doc.clone();
        ensure_assistant(&mut doc);
        ensure_assistant(&mut other);
        add(&mut doc, "conversation", "d", json!({"assistant_id":null}));
        ensure_assistant(&mut doc);
        assert_eq!(doc.of("assistant").count(), 1);
        let assistant = doc.of("assistant").next().unwrap();
        assert_eq!(assistant.id, other.of("assistant").next().unwrap().id);
        assert_eq!(assistant.data["name"], "source");
        assert!(assistant.data["provider_id"].is_null() && assistant.data["model_id"].is_null());
        assert_eq!(assistant.data["tools"], json!([]));
        for id in ["c", "d"] {
            assert_eq!(doc.find("conversation", id).unwrap().data["assistant_id"], assistant.id);
        }
        assert!(doc.find("conversation", "group").unwrap().data["assistant_id"].is_null());
    }

    #[test]
    fn missing_owners_never_inherit_an_unrelated_assistants_permissions() {
        let mut doc = Document::new("source");
        add(&mut doc, "assistant", "trusted", json!({"tools":["tool"], "enable":true}));
        add(&mut doc, "conversation", "bound", json!({"assistant_id":"trusted"}));
        add(&mut doc, "conversation", "other", json!({"assistant_id":"not-imported"}));
        ensure_assistant(&mut doc);
        assert_eq!(doc.find("conversation", "bound").unwrap().data["assistant_id"], "trusted");
        let owner = owner(doc.find("conversation", "other").unwrap()).unwrap();
        let fallback = doc.find("assistant", owner).unwrap();
        assert_eq!(fallback.data["tools"], json!([]));
        assert_eq!(fallback.data["enable"], false);
        assert_eq!(losses(&doc, "identity_reference_unresolved"), 1);
    }

    #[test]
    fn unsupported_domains_are_counted_without_echoing_data_or_leaving_blobs() {
        let mut doc = Document::new("source");
        doc.scope.insert("chats".into());
        for id in ["one", "two"] {
            add(&mut doc, "task", id, json!({"content":"private body"}));
        }
        add(&mut doc, "project", "kept", json!({}));
        doc.add_asset("a", "upload/a.png", crate::Blob::from(vec![1])).unwrap();
        project_domains(&mut doc, &["project", "conversation"]);
        assert_eq!(doc.entities.len(), 1);
        assert!(doc.find("project", "kept").is_some());
        assert!(doc.scope.contains("chats"));
        assert!(doc.assets.is_empty());
        assert_eq!(losses(&doc, "unsupported_data"), 3);
        assert!(doc.diagnostics.iter().any(|d| d.category == "task" && d.count == 2));
        assert!(doc.diagnostics.iter().all(|d| !d.detail.contains("private body")));
    }
}
