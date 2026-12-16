//! Source-ordered records and atomic edits. Native metadata is opaque here:
//! only portable fields participate in identity and reference checks.

use crate::projection::ModelIndex;
use crate::{Blob, Diagnostic, Error};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entity {
    pub kind: String,
    pub id: String,
    pub data: Value,
}

impl Entity {
    pub fn new(kind: impl Into<String>, id: impl Into<String>, data: Value) -> Self {
        Self { kind: kind.into(), id: id.into(), data }
    }

    fn key(&self) -> Key<'_> {
        (&self.kind, &self.id)
    }

    fn check_shape(&self) -> Result<(), Error> {
        if self.kind.trim().is_empty() || self.id.trim().is_empty() || !self.data.is_object() {
            return Err(conflict("An entity requires a kind, ID and object payload"));
        }
        Ok(())
    }
}

impl fmt::Debug for Entity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entity").finish_non_exhaustive()
    }
}

/// A put replaces the entire payload, including the absence of a field.
/// New assets require a put and a replacement in the same batch, in either order.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    Put(#[serde(with = "put_payload")] Entity),
    Remove { kind: String, id: String },
    ReplaceAsset { id: String, bytes: Vec<u8> },
}

// The wire form is {"op":"put","entity":{...}}, not a flattened entity.
mod put_payload {
    use super::Entity;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(entity: &Entity, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Put<'a> { entity: &'a Entity }
        Put { entity }.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Entity, D::Error> {
        #[derive(Deserialize)]
        struct Put { entity: Entity }
        Ok(Put::deserialize(deserializer)?.entity)
    }
}

impl fmt::Debug for Edit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Put(_) => "Put(..)",
            Self::Remove { .. } => "Remove { .. }",
            Self::ReplaceAsset { .. } => "ReplaceAsset { .. }",
        })
    }
}

/// The byte-length prefix makes this injective even when IDs contain colons,
/// slashes, or non-ASCII text. Native writers use `message.data.original_id`.
pub fn scoped_id(conversation_id: &str, original_id: &str) -> String {
    format!("{}:{conversation_id}:{original_id}", conversation_id.len())
}

fn conflict(message: &'static str) -> Error {
    Error::new("input.conflict", message)
}

fn invalid() -> Error {
    Error::new("edit.invalid", "Conflicting edits or invalid entity references")
}

fn not_found() -> Error {
    Error::new("entity.not_found", "The requested record or asset content is absent")
}

type Key<'a> = (&'a str, &'a str);

// Keep construction and repeated lookups independent of the transcript size.
// Codecs can also transform `entities` directly; validation and edit staging
// always index the actual records rather than trusting a cached position.
#[derive(Clone, Default)]
struct Positions {
    by_kind: HashMap<String, HashMap<String, usize>>,
    len: usize,
}

impl Positions {
    fn get(&self, kind: &str, id: &str) -> Option<usize> {
        self.by_kind.get(kind)?.get(id).copied()
    }

    fn append(&mut self, entity: &Entity) -> Result<(), Error> {
        let ids = match self.by_kind.get_mut(&entity.kind) {
            Some(ids) => ids,
            None => self.by_kind.entry(entity.kind.clone()).or_default(),
        };
        if ids.contains_key(&entity.id) {
            return Err(conflict("Duplicate entity identity"));
        }
        ids.insert(entity.id.clone(), self.len);
        self.len += 1;
        Ok(())
    }

    fn build(entities: &[Entity]) -> Result<Self, Error> {
        let mut result = Self::default();
        for entity in entities {
            result.append(entity)?;
        }
        Ok(result)
    }
}

#[derive(Clone)]
pub struct Document {
    pub format: String,
    pub diagnostics: Vec<Diagnostic>,
    pub entities: Vec<Entity>,
    pub assets: BTreeMap<String, Blob>,
    pub native: Value,
    pub scope: BTreeSet<String>,
    pub encrypted: bool,
    pub sources: Vec<PathBuf>,
    /// Includes removed identities. Writers must not restore deleted fields
    /// from native payloads when their portable record has been edited.
    pub dirty: BTreeSet<(String, String)>,
    positions: Positions,
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("entities", &self.entities.len())
            .field("assets", &self.assets.len())
            .field("encrypted", &self.encrypted)
            .finish_non_exhaustive()
    }
}

impl Document {
    pub fn new(format: impl Into<String>) -> Self {
        Self {
            format: format.into(),
            diagnostics: Vec::new(),
            entities: Vec::new(),
            assets: BTreeMap::new(),
            native: json!({}),
            scope: BTreeSet::new(),
            encrypted: false,
            sources: Vec::new(),
            dirty: BTreeSet::new(),
            positions: Positions::default(),
        }
    }

    /// Append a source row. Forward references are checked by `validate` once
    /// the codec has supplied all records. This does not change source scope.
    pub fn push(&mut self, entity: Entity) -> Result<(), Error> {
        entity.check_shape()?;
        if self.positions.len != self.entities.len()
            || self.positions.get(&entity.kind, &entity.id)
                .is_some_and(|i| self.entities[i].key() != entity.key())
        {
            self.positions = Positions::build(&self.entities)?;
        }
        self.positions.append(&entity)?;
        self.entities.push(entity);
        Ok(())
    }

    pub fn add_asset(&mut self, id: &str, entry: &str, blob: Blob) -> Result<(), Error> {
        if self.assets.contains_key(id) {
            return Err(conflict("Duplicate asset identity"));
        }
        let entry = asset_entry(entry)?;
        let data = json!({"entry":entry, "size":blob.len(), "sha256":blob.sha256()?});
        self.push(Entity::new("asset", id, data))?;
        self.assets.insert(id.into(), blob);
        Ok(())
    }

    pub fn of<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Entity> + 'a {
        self.entities.iter().filter(move |e| e.kind == kind)
    }

    pub fn find(&self, kind: &str, id: &str) -> Option<&Entity> {
        if let Some(entity) = self.positions.get(kind, id).and_then(|i| self.entities.get(i)) {
            if entity.key() == (kind, id) {
                return Some(entity);
            }
        }
        self.entities.iter().find(|e| e.key() == (kind, id))
    }

    /// Return independent value copies, never handles into the mutable vector.
    pub fn list(&self, kind: &str, offset: usize, limit: usize) -> Result<Vec<Entity>, Error> {
        if limit == 0 || offset >= self.entities.len() {
            return Ok(Vec::new());
        }
        Ok(self.of(kind).skip(offset).take(limit).cloned().collect())
    }

    pub fn get(&self, kind: &str, id: &str) -> Result<Entity, Error> {
        self.find(kind, id).cloned().ok_or_else(not_found)
    }

    pub fn read_asset(&self, id: &str, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        Ok(self.assets.get(id).ok_or_else(not_found)?.read_at(offset, length)?)
    }

    /// Validate structural identities and ownership without requiring a partial
    /// export to include every external account, historical model or attachment.
    pub fn validate(&self) -> Result<(), Error> {
        let view = View::new(self.entities.iter())?;
        view.validate(&self.assets, &BTreeMap::new())?;
        if self.assets.keys().any(|id| !view.rows.contains_key(&("asset", id))) {
            return Err(conflict("Asset content has no metadata record"));
        }
        Ok(())
    }

    /// Validate the final graph, not intermediate steps. Only edited values and
    /// lightweight indexes are staged; unaffected JSON and blobs are not copied.
    pub fn apply(&mut self, edits: Vec<Edit>) -> Result<(), Error> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut batch = Batch::default();
        for edit in edits {
            match edit {
                Edit::Put(entity) => batch.puts.push(entity),
                Edit::Remove { kind, id } => batch.removals.push((kind, id)),
                Edit::ReplaceAsset { id, bytes } => {
                    if batch.blobs.insert(id, Blob::from(bytes)).is_some() {
                        return Err(invalid());
                    }
                }
            }
        }
        let slots = batch.stage(self).map_err(|error| {
            if error.code.starts_with("storage.") { error } else { invalid() }
        })?;
        batch.commit(self, slots);
        Ok(())
    }
}

fn asset_entry(entry: &str) -> Result<String, Error> {
    if entry.ends_with('/') {
        return Err(conflict("An asset must be a file"));
    }
    Ok(lcb_storage::canonical_member_name(entry)?)
}

#[derive(Default)]
struct Batch {
    puts: Vec<Entity>,
    removals: Vec<(String, String)>,
    blobs: BTreeMap<String, Blob>,
}

impl Batch {
    fn stage(&mut self, doc: &Document) -> Result<Vec<Option<usize>>, Error> {
        let before = View::new(doc.entities.iter())?;
        // Replacement-only operations take their other fields from the old
        // metadata. A combined put is a full replacement, not a merge.
        let mut replaced = HashSet::new();
        for entity in self.puts.iter_mut().filter(|e| e.kind == "asset") {
            entity.check_shape()?;
            let blob = if let Some(blob) = self.blobs.get(&entity.id) {
                replaced.insert(entity.id.clone());
                blob
            } else {
                if !before.rows.contains_key(&entity.key()) {
                    return Err(invalid());
                }
                doc.assets.get(&entity.id).ok_or_else(invalid)?
            };
            set_content(entity, blob)?;
        }
        for (id, blob) in &self.blobs {
            if !replaced.contains(id) {
                let mut asset = (*before.rows.get(&("asset", id)).ok_or_else(invalid)?).clone();
                asset.check_shape()?;
                set_content(&mut asset, blob)?;
                self.puts.push(asset);
            }
        }

        let mut changed = HashSet::with_capacity(self.puts.len() + self.removals.len());
        for (kind, id) in &self.removals {
            let key = (kind.as_str(), id.as_str());
            if !before.rows.contains_key(&key) || !changed.insert(key) {
                return Err(invalid());
            }
        }
        for entity in &self.puts {
            if !changed.insert(entity.key()) {
                return Err(invalid());
            }
            check_edit(entity, before.rows.get(&entity.key()).copied())?;
        }
        let retained = doc.entities.iter().filter(|e| !changed.contains(&e.key()));
        let after = View::new(retained.chain(&self.puts))?;
        let missing = after.validate(&doc.assets, &self.blobs)?;
        if !missing.is_empty() {
            // External references absent in the original backup can survive
            // unrelated edits. New holes (including a removed target) cannot.
            let old_missing = before.references()?;
            if missing.iter().any(|(key, n)| old_missing.get(key).is_none_or(|old| old < n)) {
                return Err(invalid());
            }
        }
        let mut slots = vec![None; self.puts.len()];
        let puts: HashMap<_, _> = self.puts.iter().enumerate().map(|(i, e)| (e.key(), i)).collect();
        for (i, entity) in doc.entities.iter().enumerate() {
            if let Some(&put) = puts.get(&entity.key()) {
                slots[put] = Some(i);
            }
        }
        Ok(slots)
    }

    fn commit(self, doc: &mut Document, slots: Vec<Option<usize>>) {
        for (entity, slot) in self.puts.into_iter().zip(slots) {
            if let Some(scope) = scope_for(&entity.kind) {
                if !doc.scope.contains(scope) {
                    doc.scope.insert(scope.into());
                }
            }
            doc.dirty.insert((entity.kind.clone(), entity.id.clone()));
            if let Some(i) = slot {
                doc.entities[i] = entity;
            } else {
                doc.entities.push(entity);
            }
        }
        if !self.removals.is_empty() {
            let removed: HashSet<Key<'_>> = self.removals.iter().map(|(k, i)| (k.as_str(), i.as_str())).collect();
            doc.entities.retain(|entity| !removed.contains(&entity.key()));
            for (kind, id) in self.removals {
                if kind == "asset" {
                    doc.assets.remove(&id);
                }
                doc.dirty.insert((kind, id));
            }
        }
        doc.assets.extend(self.blobs);
        doc.positions = Positions::build(&doc.entities).expect("validated unique identities");
    }
}

fn set_content(asset: &mut Entity, blob: &Blob) -> Result<(), Error> {
    asset.data["size"] = blob.len().into();
    asset.data["sha256"] = blob.sha256()?.into();
    if asset.data.get("unavailable").is_some() {
        asset.data["unavailable"] = false.into();
    }
    Ok(())
}

fn scope_for(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "conversation" | "message" | "revision_group" | "group_chat" | "group_member" => "chats",
        "asset" => "files",
        "assistant" => "assistants",
        "provider" | "model" => "providers",
        "mcp" | "mcp_server" => "mcp",
        "environment_variable" => "environmentVariables",
        "skill" => "skills",
        "world_book" => "worldBooks",
        "memory" | "memory_entry" | "memory_doc" => "memories",
        "quick_phrase" => "quickPhrases",
        "instruction" => "instructions",
        "workspace" => "workspaces",
        "search_service" => "searchServices",
        "speech_service" => "speechServices",
        "preference" => "settings",
        "generation_topic" | "generation_batch" | "generation_item" => "creations",
        _ => return None,
    })
}

fn check_edit(e:&Entity,previous:Option<&Entity>)->Result<(),Error>{
    e.check_shape()?;
    if !e.kind.bytes().all(|c|c.is_ascii_lowercase()||c.is_ascii_digit()||c==b'_'){return Err(invalid())}
    let data=&e.data;
    if e.kind=="message" {
        if !data["role"].as_str().is_some_and(|r|!r.is_empty()) || !data["parts"].is_array(){return Err(invalid())}
        if let Some(old)=previous {
            if old.data["conversation_id"]!=data["conversation_id"]{return Err(invalid())}
        }
    }
    if e.kind=="asset" {asset_entry(data["entry"].as_str().ok_or_else(invalid)?)?;}
    Ok(())
}

type Missing<'a> = HashMap<(&'a str,&'a str,&'a str,&'a str),usize>;
struct View<'a>{ rows:HashMap<Key<'a>,&'a Entity> }
impl<'a> View<'a>{
    fn new(entities:impl Iterator<Item=&'a Entity>)->Result<Self,Error>{
        let mut rows=HashMap::new();
        for e in entities { e.check_shape()?; if rows.insert(e.key(),e).is_some(){return Err(conflict("Duplicate identity"))} }
        Ok(Self{rows})
    }
    fn validate(&self,assets:&BTreeMap<String,Blob>,replaced:&BTreeMap<String,Blob>)->Result<Missing<'a>,Error>{
        let mut parents=HashMap::new();
        let mut selected=HashMap::new();
        let mut active=Vec::new();
        let mut entries=HashSet::new();
        for &e in self.rows.values(){
            let d=&e.data;
            let id=e.id.as_str();
            match e.kind.as_str(){
                "conversation"=>if !d["active_node_id"].is_null(){
                    let node=d["active_node_id"].as_str().ok_or_else(invalid)?;
                    self.owned(node,id)?; active.push(node);
                },
                "message"=>{
                    let cid=d["conversation_id"].as_str().ok_or_else(invalid)?;
                    if !self.rows.contains_key(&("conversation",cid)){return Err(conflict("Missing conversation"))}
                    let parent=if d["parent_id"].is_null(){None}else{let p=d["parent_id"].as_str().ok_or_else(invalid)?;self.owned(p,cid)?;Some(p)};
                    parents.insert(id,parent);
                    if let Some(parts)=d.get("parts"){check_parts(parts)?;}
                },
                "revision_group"=>{
                    let cid=d["conversation_id"].as_str().ok_or_else(invalid)?;
                    let ids=d["message_ids"].as_array().ok_or_else(invalid)?;
                    let versions=d["version_numbers"].as_array().ok_or_else(invalid)?;
                    let choice=d["selected_message_id"].as_str();
                    if ids.is_empty()||ids.len()!=versions.len()||versions.iter().any(|v|v.as_i64().is_none())||(!d["selected_message_id"].is_null()&&(choice.is_none()||!ids.contains(&d["selected_message_id"]))){return Err(conflict("Invalid revision group"))}
                    for v in ids {let node=v.as_str().ok_or_else(invalid)?;self.owned(node,cid)?;if selected.insert(node,choice).is_some(){return Err(conflict("Overlapping revision groups"))}}
                },
                "asset"=>{
                    if let Some(entry)=d["entry"].as_str(){if !entries.insert(asset_entry(entry)?.to_lowercase()){return Err(conflict("Conflicting asset entries"))}}
                    if let Some(blob)=replaced.get(id).or_else(||assets.get(id)){
                        if d["size"].as_u64().is_some_and(|s|s!=blob.len()){return Err(conflict("Incorrect asset size"))}
                    }
                },
                _=>(),
            }
        }
        // Each node has at most one parent; coloring avoids recursive walks on long histories.
        let mut visited=HashMap::with_capacity(parents.len());
        let mut trail=Vec::new();
        for &id in parents.keys(){
            let mut next=Some(id);
            while let Some(node)=next {
                match visited.get(node) {
                    Some(true)=>break,
                    Some(false)=>return Err(conflict("Cycle in message graph")),
                    None=>{visited.insert(node,false);trail.push(node);}
                }
                next=parents[node];
            }
            for node in trail.drain(..) {visited.insert(node,true);}
        }
        for id in active {
            let mut next=Some(id);
            while let Some(node)=next {
                if let Some(Some(choice))=selected.get(node){if *choice!=node{return Err(conflict("Active path disagrees with selected revision"))}}
                next=parents[node];
            }
        }
        self.references()
    }
    fn owned(&self,id:&str,cid:&str)->Result<(),Error>{
        if !self.rows.get(&("message",id)).is_some_and(|e| e.data["conversation_id"]==cid){return Err(conflict("Invalid message ownership or reference"))}
        Ok(())
    }
    fn references(&self)->Result<Missing<'a>,Error>{
        let mut missing=HashMap::new();
        let models=ModelIndex::build(self.rows.values().copied().filter(|e|e.kind=="model"));
        for &e in self.rows.values(){
            let mut stack=vec![&e.data];
            while let Some(v)=stack.pop(){
                if let Some(list)=v.as_array(){stack.extend(list);continue}
                let Some(obj)=v.as_object() else {continue};
                for (key,value) in obj {
                    if matches!(key.as_str(),"native"|"raw"|"metadata"|"model_snapshot"|"input_json"){continue}
                    let Some(kind)=reference_kind(&e.kind,key) else {
                        if value.is_object()||value.is_array(){stack.push(value)}
                        continue
                    };
                    let ids=value.as_array().map(Vec::as_slice).unwrap_or_else(||std::slice::from_ref(value));
                    for id in ids {
                        if id.is_null(){continue}
                        let Some(id)=id.as_str() else {continue};
                        if id.is_empty()||id=="__global__"{continue}
                        let found=if kind=="model" {
                            let provider=v[if key=="model_id"{"provider_id"}else{"chat_model_provider"}].as_str().unwrap_or("");
                            models.resolves(provider,id)
                        }else{self.rows.contains_key(&(kind,id))};
                        if !found {*missing.entry((e.kind.as_str(),e.id.as_str(),kind,id)).or_insert(0)+=1;}
                    }
                }
            }
        }
        Ok(missing)
    }
}
fn check_parts(parts:&Value)->Result<(),Error>{
    let mut stack=vec![parts];
    while let Some(value)=stack.pop(){for part in value.as_array().ok_or_else(invalid)? {
        if !part["kind"].is_string(){return Err(invalid())}
        if part["output"].is_array(){stack.push(&part["output"])}
    }}
    Ok(())
}

/// Relationship fields used by editing and identity remapping. Native and
/// unstructured payloads must not be interpreted as portable references.
pub fn reference_kind(owner_kind:&str,field:&str)->Option<&'static str>{
    Some(match field {
        "asset_id"|"asset_ids"|"related_asset_ids"|"fileEntryId"|"file_entry_id"|"avatar_asset_id"=>"asset",
        "assistant_id"|"assistant_ids"|"default_assistant_id"|"speaker_id"=>"assistant",
        "document_id"|"document_ids"=>"document",
        "session_id" if owner_kind.starts_with("media_creation_")=>"media_creation_session",
        "node_id" if owner_kind.starts_with("media_creation_")=>"media_creation_node",
        "selected_record_id" if owner_kind.starts_with("media_creation_")=>"media_creation_record",
        "instruction_ids"|"prompt.instructionIds"=>"instruction",
        "world_book_ids"|"prompt.worldBookIds"=>"world_book",
        "quick_phrase_ids"=>"quick_phrase",
        "assistant_tag_ids"=>"assistant_tag",
        "project_id"=>"project", "workspace_id"|"workspace.id"=>"workspace",
        "knowledge_base_id"|"knowledge_base_ids"=>"knowledge_base",
        "conversation_id"|"conversation_ids"=>"conversation",
        "provider_id"|"chat_model_provider"=>"provider",
        "model_id"|"chat_model_id" if owner_kind!="model"=>"model",
        "folder_id"=>"folder",
        "message_id"|"message_ids"|"selected_message_id"|"active_node_id"=>"message",
        "parent_id" if owner_kind=="message"=>"message",
        "parent_id" if owner_kind=="folder"=>"folder",
        "group_chat_id"|"groupChat.id"=>"group_chat",
        "skill_ids"|"skills.ids"=>"skill",
        "mcp_ids"=>"mcp_server",
        "related_ids" if owner_kind=="memory_entry"=>"memory_entry",
        _=>return None
    })
}
