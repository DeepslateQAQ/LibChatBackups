//! Typed views of the portable fields in [`Entity::data`]. The enclosing
//! entity carries the kind and ID. Conversations, messages and revision groups
//! are separate records, while parts and their tool outputs stay in order.
//! Optional timestamps distinguish a missing time from the Unix epoch. The
//! original JSON document remains authoritative for explicit nulls.

use crate::{Entity, Error};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{Map, Value};

/// A payload stored as one independently editable entity.
pub trait Projection: Serialize + DeserializeOwned {
    const KIND: &'static str;

    fn from_entity(entity: &Entity) -> Result<Self, Error> {
        if entity.kind != Self::KIND {
            return Err(Error::new("entity.invalid", "Unexpected entity kind"));
        }
        Self::deserialize(&entity.data)
            .map_err(|_| Error::new("entity.invalid", "Invalid entity fields"))
    }

    fn into_entity(self, id: impl Into<String>) -> Result<Entity, Error> {
        let data = serde_json::to_value(self)
            .map_err(|_| Error::new("entity.invalid", "Invalid entity fields"))?;
        Ok(Entity::new(Self::KIND, id, data))
    }
}

// Use one presence convention for all optional fields. Round trips through a
// typed view also carry fields introduced by a newer codec in `extra`.
macro_rules! record {
    ($(#[$attr:meta])* $name:ident $(($kind:literal))? {
        $($field:ident: $ty:ty,)*
        @optional { $($opt:ident: $opt_ty:ty,)* }
    }) => {
        $(#[$attr])*
        #[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name {
            $(pub $field: $ty,)*
            $(#[serde(skip_serializing_if = "Option::is_none")]
            pub $opt: Option<$opt_ty>,)*
            #[serde(flatten)]
            pub extra: Map<String, Value>,
        }
        $(impl Projection for $name {
            const KIND: &'static str = $kind;
        })?
    };
}

record! {
    /// A file's metadata. Binary content is accessed through `Document::read_asset`.
    Asset("asset") {
        entry: String,
        @optional {
            size: u64, sha256: String, mtime: i64, mime: String,
            unavailable: bool, native: Value,
        }
    }
}

record! {
    /// Token usage attached to a single message or step.
    Usage {
        prompt: i64, completion: i64, cached: i64, total: i64,
        @optional {}
    }
}

record! {
    /// One part, including recursively ordered tool results and file references.
    Part {
        kind: String,
        @optional {
            text: String, created_ms: i64, created_us: i64, created_raw: Value,
            finished_ms: i64, finished_us: i64, finished_raw: Value,
            reasoning_type: String, call_id: String, name: String, input_json: String,
            output: Vec<Part>, approval: Value, metadata: Value, status: String,
            uri: String, mime: String, asset_id: String, unavailable: bool,
            raw_kind: String, raw_payload: String, native: Value,
        }
    }
}

record! {
    Artifact("artifact") {
        kind: String,
        @optional {
            payload: Value, created_ms: i64, updated_ms: i64, created_us: i64,
            updated_us: i64, created_raw: Value, updated_raw: Value,
            conversation_id: String, message_id: String, asset_id: String, native: Value,
        }
    }
}

record! {
    /// `original_id` is local to its conversation. `parent_id` points to an
    /// internal, conversation-scoped message entity.
    Msg("message") {
        conversation_id: String, parts: Vec<Part>,
        @optional {
            original_id: Value, parent_id: String, position: i64, role: String,
            created_ms: i64, created_us: i64, created_raw: Value, updated_ms: i64,
            updated_us: i64, updated_raw: Value, finished_ms: i64, finished_us: i64,
            finished_raw: Value, model_id: String, provider_id: String,
            model_snapshot: Value, usage: Usage, last_usage: Usage,
            generation_time_ms: i64, step_count: i64, translation: String,
            is_context_checkpoint: bool, group_id: String, subgroup_id: String,
            version: i64, speaker_id: String, is_preset: bool, duration_ms: i64,
            reasoning_segments_json: String, annotations: Vec<Value>,
            artifacts: Vec<Artifact>, extras: Value, native: Value,
        }
    }
}

record! {
    Conv("conversation") {
        @optional {
            title: String, active_node_id: String, created_ms: i64, created_us: i64,
            created_raw: Value, updated_ms: i64, updated_us: i64, updated_raw: Value,
            assistant_id: String, is_pinned: bool, mcp_ids: Vec<String>, summary: String,
            last_summarized_count: i64, suggestions: Vec<String>, truncate_slot: i64,
            chat_model_provider: String, chat_model_id: String, injected_memory_hash: String,
            last_memory_extracted_order: i64, conversation_kind: String,
            group_chat_id: String, workspace_id: String, project_id: String,
            folder_id: String, extras: Value, native: Value,
        }
    }
}

record! {
    /// `version_numbers` is parallel to `message_ids`. Selection is by ID.
    RevisionGroup("revision_group") {
        conversation_id: String, message_ids: Vec<String>, version_numbers: Vec<i64>,
        @optional {
            group_id: String, subgroup_id: String, selected_message_id: String,
            speaker_id: String, selection_explicit: bool, lineage_split: bool, native: Value,
        }
    }
}

record! {
    GroupChat("group_chat") {
        members: Vec<Value>,
        @optional { conversation_id: String, name: String, native: Value, }
    }
}

record! {
    MemoryDoc("memory_doc") {
        assistant_id: String, path: String, content: String,
        @optional {
            updated_ms: i64, updated_us: i64, updated_raw: Value, pinned: bool, native: Value,
        }
    }
}

record! {
    MemoryEntry("memory_entry") {
        content: String,
        @optional {
            scope: String, assistant_id: String, r#type: String, status: String, source: String,
            created_us: i64, updated_us: i64, created_ms: i64, updated_ms: i64,
            created_raw: Value, updated_raw: Value, related_ids: Vec<String>, native: Value,
        }
    }
}

record! {
    AssistantMemoryFlags {
        @optional { use_global: bool, enable: bool, }
    }
}

record! {
    Assistant("assistant") {
        @optional {
            name: String, system_prompt: String, use_global: bool, enable: bool,
            provider_id: String, model_id: String, mcp_ids: Vec<String>,
            skill_ids: Vec<String>, knowledge_base_ids: Vec<String>, native: Value,
        }
    }
}

record! {
    Provider("provider") {
        @optional { name: String, base_url: String, api_key: String, native: Value, }
    }
}

record! {
    Model("model") {
        @optional {
            provider_id: String, model_id: String, api_model_id: String,
            name: String, native: Value,
        }
    }
}

record! {
    Workspace("workspace") {
        @optional {
            name: String, created_ms: i64, updated_ms: i64, last_used_ms: i64,
            created_us: i64, updated_us: i64, created_raw: Value, updated_raw: Value,
            kind: String, host_path: String, shell_needs_approval: bool,
            default_cwd: String, disabled_tools: Vec<String>, root: String,
            shell_status: String, tool_approvals: String, shell_compatibility_mode: i64,
            ssh_config: Value, storage_mounts: Value, native: Value,
        }
    }
}

record! {
    Skill("skill") {
        @optional { name: String, entries: Vec<String>, native: Value, }
    }
}

record! {
    Project("project") {
        @optional {
            name: String, description: String, summary: String, instructions: String,
            document_ids: Vec<String>, created_ms: i64, updated_ms: i64, native: Value,
        }
    }
}

record! {
    KnowledgeBase("knowledge_base") {
        @optional { name: String, document_ids: Vec<String>, native: Value, }
    }
}

record! {
    KnowledgeDocument("document") {
        @optional {
            name: String, content: String, project_id: String, knowledge_base_id: String,
            asset_id: String, uri: String, native: Value,
        }
    }
}

record! {
    Task("task") {
        @optional {
            name: String, status: String, conversation_id: String, project_id: String,
            parent_id: String, created_ms: i64, updated_ms: i64, native: Value,
        }
    }
}

record! {
    Preference("preference") {
        value: Value,
        @optional { native: Value, }
    }
}

record! {
    Extension("extension") {
        @optional { source: String, key: String, payload: Value, native: Value, }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_message_preserves_order_precision_and_unknown_fields() {
        let data = json!({
            "conversation_id": "c", "created_ms": 0, "created_us": 123,
            "created_raw": "1970-01-01T01:00:00.000123+01:00",
            "parts": [{"kind":"tool", "output":[
                {"kind":"text", "text":"first"}, {"kind":"file", "asset_id":"a"}
            ], "future":7}], "other":false
        });
        let entity = Entity::new("message", "m", data);
        let message = Msg::from_entity(&entity).unwrap();
        assert_eq!(message.created_ms, Some(0));
        assert_eq!(message.finished_ms, None);
        assert_eq!(message.parts[0].output.as_ref().unwrap()[1].asset_id.as_deref(), Some("a"));
        assert_eq!(message.into_entity("m").unwrap(), entity);
        assert!(Conv::from_entity(&entity).is_err());
    }

    #[test]
    fn memory_type_uses_the_native_field_spelling() {
        let memory = MemoryEntry { r#type: Some("identity".into()), ..Default::default() };
        assert_eq!(memory.into_entity("m").unwrap().data["type"], "identity");
    }
}
