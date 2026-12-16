//! All lossy operations run before a plan is frozen. Domain projection runs
//! on the import alone so that a matching ID in a base backup cannot grant
//! an imported assistant access to the base's private data.
use super::{asset_category, chats, domains, invalid, legacy, settings, Client};
use lcb_core::{ensure_assistant, linearize, project_assets, project_domains, project_memories, remove_device_grants, resolve_models, AssetLayout, Codec, Diagnostic, Document, Error, MemoryLayout};
use serde_json::Value;
use std::collections::HashSet;

const CHAT_KINDS: &[&str] = &["conversation", "message", "revision_group", "conversation_context", "favorite"];

pub(super) fn kinds(client: Client) -> Vec<&'static str> {
    let mut result = vec!["asset"];
    result.extend_from_slice(CHAT_KINDS);
    result.extend_from_slice(settings::KINDS);
    result.extend_from_slice(domains::KINDS);
    result.retain(|kind| match *kind {
        "group_chat" | "group_member" | "compression_template" | "compression_recipe" => client == Client::Cuplivo,
        "favorite" => client == Client::Kelivo,
        _ => true,
    });
    result.sort_unstable();
    result.dedup();
    result
}

pub(super) fn is_creation(kind: &str) -> bool {
    matches!(kind, "generation_topic" | "generation_batch" | "generation_item")
}

fn family(doc: &Document) -> bool {
    matches!(doc.format.as_str(), "kelivo" | "cuplivo")
}

// A supplied but empty category remains enabled. Newly mapped entities can
// additionally require a category not used by the source's native layout.
fn extend_scope(doc: &mut Document) {
    for entity in &doc.entities {
        let category = match entity.kind.as_str() {
            "asset" => entity.data["entry"].as_str().and_then(asset_category),
            "conversation" | "message" | "revision_group" | "group_chat" | "group_member" | "conversation_context" | "favorite" => Some("chats"),
            "assistant" | "assistant_tag" => Some("assistants"),
            "provider" | "model" | "provider_group" => Some("providers"),
            "preference" => Some(settings::scope(&entity.id)),
            "memory_entry" | "user_profile_field" => Some("memories"),
            "quick_phrase" => Some("quickPhrases"),
            "search_service" => Some("searchServices"),
            "speech_service" => Some("speechServices"),
            "mcp_server" => Some("mcp"),
            "skill" => Some("skills"),
            "workspace" => Some("workspaces"),
            "world_book" => Some("worldBooks"),
            "instruction" | "compression_template" | "compression_recipe" => Some("instructions"),
            "environment_variable" => Some("environmentVariables"),
            kind if is_creation(kind) => Some("creations"),
            kind if domains::KINDS.contains(&kind) => Some("chats"),
            _ => None,
        };
        if let Some(name) = category {
            if !doc.scope.contains(name) { doc.scope.insert(name.to_owned()); }
        }
    }
}

pub(super) fn import(client: Client, doc: &mut Document, old: bool) -> Result<(), Error> {
    let target = client.id();
    let native = family(doc);
    project_memories(doc, MemoryLayout::Typed)?;
    // Resolve senders before dropping a roster that the target cannot store.
    chats::project(doc, target, old)?;
    domains::project(doc, target, old)?;
    if !native { ensure_assistant(doc); }
    settings::project(doc, target, old)?;
    project_domains(doc, &kinds(client));
    resolve_models(doc);
    if !native {
        // Flatten foreign paths before merge gives the document the base's
        // format. Do not copy another client's raw settings into the base.
        project_assets(doc, AssetLayout::Drift)?;
        if let Some(native) = doc.native.as_object_mut() { native.remove("settings"); }
    }
    extend_scope(doc);
    Ok(())
}

// The portable graph uses scoped IDs, while Drift has a single message PK.
// Keep internal links scoped. Writers dereference them to the allocated
// original_id, including references held by favorites and generation records.
fn unique_message_ids(doc: &mut Document) {
    for entity in &mut doc.entities {
        if entity.kind != "message" { continue; }
        let raw = &mut entity.data["original_id"];
        if !raw.is_string() || raw.as_str().is_some_and(|s| s.trim().is_empty()) {
            *raw = match raw {
                Value::Number(n) => Value::String(n.to_string()),
                _ => Value::String(entity.id.clone()),
            };
        }
    }
    let mut used = HashSet::new();
    let mut collisions = Vec::new();
    for (index, entity) in doc.entities.iter().enumerate() {
        if entity.kind == "message" && !used.insert(entity.data["original_id"].as_str().expect("normalized message identity")) {
            collisions.push(index);
        }
    }
    if collisions.is_empty() { return; }
    let mut used: HashSet<String> = used.into_iter().map(str::to_owned).collect();
    doc.diagnostics.push(Diagnostic::info("identity_remapped", "message", "Conversation-local message IDs were made unique for the target database.").counted(collisions.len()));
    for index in collisions {
        let entity = &mut doc.entities[index];
        let new_id = lcb_core::identity_candidates(&doc.format, entity)
            .find(|candidate| used.insert(candidate.clone()))
            .expect("unbounded identity sequence");
        entity.data["original_id"] = new_id.into();
        doc.dirty.insert((entity.kind.clone(), entity.id.clone()));
    }
}

fn legacy_assets(doc: &mut Document) {
    // Neither JSON importer knows the generations/ root.
    let mut count = 0;
    doc.entities.retain(|e| {
        if e.kind == "asset" && e.data["entry"].as_str().is_some_and(|p| p.starts_with("generations/")) {
            doc.assets.remove(&e.id);
            count += 1;
            return false;
        }
        true
    });
    if count > 0 {
        doc.diagnostics.push(Diagnostic::loss("unsupported_data", "media creation", "Legacy JSON cannot carry creation library files.").counted(count));
    }
}

pub(super) fn prepare(client: Client, doc: &mut Document, old: bool) -> Result<Value, Error> {
    linearize(doc)?;
    unique_message_ids(doc);
    domains::prepare(doc, client.id(), old)?;
    remove_device_grants(doc);
    if old {
        legacy_assets(doc);
        legacy::prepare(doc, client.id())?;
    }
    // A merged document has the target format. A foreign, standalone import
    // already has its final paths and must not acquire a second hash prefix.
    if family(doc) { project_assets(doc, AssetLayout::Drift)?; }
    extend_scope(doc);
    doc.validate()?;
    let settings = settings::encode(doc, client.id(), old)?;
    if !settings.is_object() { return Err(invalid()); }
    Ok(settings)
}
