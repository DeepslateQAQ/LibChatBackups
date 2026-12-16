//! Transform only the incoming graph here: owner permissions, revision and
//! stable target identities have to be resolved before a base is merged.
use crate::{invalid, number, room_id, text, FORMAT};
use lcb_core::{reference_kind, scoped_id, Diagnostic, Document, Error};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
struct Losses(BTreeMap<(&'static str,&'static str),usize>);
impl Losses {
    fn add(&mut self, category:&'static str, detail:&'static str) {
        *self.0.entry((category,detail)).or_default() += 1;
    }
    fn finish(self, doc:&mut Document) {
        for ((category,detail),n) in self.0 {
            doc.diagnostics.push(Diagnostic::loss("unsupported_data",category,detail).counted(n));
        }
    }
}

fn remove(value: &mut Value, field: &str) -> Option<Value> {
    value.as_object_mut()?.remove(field)
}

fn meaningful(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Object(obj) => !obj.is_empty(),
        Value::Array(list) => !list.is_empty(),
        _ => true,
    }
}

pub(super) fn conversations(doc: &mut Document) -> Result<(),Error> {
    let mut losses = Losses::default();
    let mut names = HashMap::new();
    let mut permitted = HashSet::new();
    for e in doc.of("assistant") {
        names.insert(e.id.clone(),e.data["name"].as_str().unwrap_or_default().to_owned());
        if e.data["allow_conversation_system_prompt"] == true { permitted.insert(e.id.clone()); }
    }
    let groups: HashSet<_> = doc.of("group_chat").filter_map(|e|e.data["conversation_id"].as_str().map(str::to_owned)).collect();
    let mut quoted = 0;
    for entity in &mut doc.entities {
        let data = &mut entity.data;
        match entity.kind.as_str() {
            "conversation" => {
                if data["conversation_kind"] == "group" || data["group_chat_id"].is_string() || groups.contains(&entity.id)
                    || data["extras"]["groupChat.id"].is_string() {
                    remove(data,"group_chat_id");
                    remove(&mut data["extras"],"groupChat.id");
                    data["conversation_kind"] = "normal".into();
                    data["assistant_id"] = Value::Null;
                }
                if !data["extras"].is_object() { data["extras"] = json!({}); }
                if !data["assistant_id"].as_str().is_some_and(|id|permitted.contains(id))
                    && remove(&mut data["extras"],"prompt.system").as_ref().is_some_and(meaningful) {
                    losses.add("conversation prompt", "The source assistant did not permit a per-conversation system prompt.");
                }
                for key in ["summary","last_summarized_count","injected_memory_hash","last_memory_extracted_order","project_id"] {
                    if meaningful(&data[key]) && data[key] != 0 { losses.add("conversation metadata","Conversation summary, project or extraction state has no Room equivalent."); }
                }
                if meaningful(&data["mcp_ids"]) {
                    losses.add("conversation MCP", "MCP server associations do not carry tool approvals or guarantee identical execution permissions.");
                }
                if let Some(extras) = data["extras"].as_object_mut() {
                    extras.retain(|k,v| {
                        let keep = matches!(k.as_str(),"workspace.id" | "workspace.cwd" | "skills.ids" | "prompt.system" | "prompt.instructionIds" | "prompt.worldBookIds");
                        if !keep && meaningful(v) { losses.add("conversation extras","A conversation setting is not present in Room."); }
                        keep
                    });
                }
                remove(data,"native");
            }
            "message" => {
                if let Some(speaker) = remove(data,"speaker_id").filter(Value::is_string) {
                    let speaker = text(&speaker)?;
                    if data["role"] == "assistant" && !speaker.is_empty() {
                        let speaker = names.get(speaker).map(String::as_str).filter(|s|!s.is_empty()).unwrap_or(speaker);
                        let parts = data["parts"].as_array_mut().ok_or_else(invalid)?;
                        let index = parts.iter().position(|p|p["kind"] == "text").unwrap_or_else(|| {
                            parts.insert(0,json!({"kind":"text","text":""})); 0
                        });
                        let body = parts[index]["text"].as_str().unwrap_or_default().replace('\n',"\n> ");
                        parts[index]["text"] = format!("> **{speaker}**:\n> {body}").into();
                        quoted += 1;
                    }
                }
                remove(data,"subgroup_id");
            }
            "revision_group" => {
                if meaningful(&data["subgroup_id"]) || data["lineage_split"] == true {
                    losses.add("revision group","Parallel speaker lineages became separate ordered nodes.");
                }
                remove(data,"subgroup_id");
                remove(data,"speaker_id");
            }
            _ => {}
        }
    }
    // Remove rosters now so ensure_assistant can give former group chats a
    // deliberately unprivileged owner instead of borrowing a group member.
    doc.entities.retain(|e| {
        if matches!(e.kind.as_str(),"group_chat" | "group_member") {
            losses.add("group chat","Group membership and directing controls are unavailable in Room.");
            false
        } else { true }
    });
    if quoted>0 { doc.diagnostics.push(Diagnostic::loss("unsupported_data","group chat",
        "Sender names were quoted in assistant messages.").counted(quoted)); }
    losses.finish(doc);
    Ok(())
}

fn normalize_parts(parts:&mut Value, native:bool, legacy:bool, losses:&mut Losses) -> Result<(),Error> {
    for part in parts.as_array_mut().ok_or_else(invalid)? {
        if !native {
            remove(part,"native");
            for key in ["created_raw","started_raw","finished_raw"] { remove(part,key); }
            if part["metadata"].is_object() {
                if let Some(obj) = part["metadata"].as_object_mut() {
                    obj.retain(|k,_| {
                        let keep = matches!(k.as_str(),"thoughtSignature"|"thought_signature");
                        if !keep { losses.add("part metadata","Provider-specific part metadata was not transferred."); }
                        keep
                    });
                }
            } else { remove(part,"metadata"); }
            if meaningful(&part["generation_item_id"]) { losses.add("media creation","An image cannot retain its generation-item link in Room."); }
        }
        let kind = text(&part["kind"])?;
        match kind {
            "text" | "image" | "audio" | "video" | "file" => {}
            "reasoning" => {
                if !native && !matches!(part["reasoning_type"].as_str(),Some("reasoning_text" | "summary_text")) {
                    if meaningful(&part["reasoning_type"]) { losses.add("reasoning","An unsupported reasoning subtype was normalized."); }
                    remove(part,"reasoning_type");
                }
                if !native && part["created_ms"].is_null() && part["created_us"].is_null() { remove(part,"created_ms"); }
            }
            "tool" | "tool_call" if !native || kind == "tool" => {
                part["kind"] = "tool".into();
                if let Some(value) = part.get_mut("output") {
                    if !value.is_array() {
                        let content = value.as_str().map(str::to_owned).unwrap_or_else(||value.to_string());
                        *value = json!([{"kind":"text","text":content}]);
                        losses.add("tool output","An untyped tool result was preserved as readable text.");
                    }
                    normalize_parts(value,native,legacy,losses)?;
                }
                if !native {
                    if remove(part,"approval").as_ref().is_some_and(meaningful) {
                        losses.add("tool approval","Tool execution approvals are not portable.");
                    }
                    // An incomplete call must not be resumed automatically.
                    if !part["output"].as_array().is_some_and(|o| !o.is_empty()) {
                        part["approval"] = json!({"type":"pending"});
                    }
                }
                if legacy {
                    for key in ["started_ms","finished_ms","started_us","finished_us"] {
                        if remove(part,key).as_ref().is_some_and(meaningful) { losses.add("tool time","Room 24 does not store tool execution times."); }
                    }
                }
            }
            "notice" | "server_tool" if !legacy => {}
            "search" | "unknown" if native && (!legacy || kind == "search") => {}
            _ => {
                let content = ["text","content","uri","name"].iter().find_map(|k|part[*k].as_str()).unwrap_or_default();
                let content = if kind == "notice" { format!("{}\n{content}",part["title"].as_str().unwrap_or_default()) } else { content.to_owned() };
                *part = json!({"kind":"text","text":content});
                losses.add("message part","Unsupported part semantics were removed; available readable text was retained.");
            }
        }
    }
    Ok(())
}

fn artifacts(data:&mut Value, losses:&mut Losses) {
    let Some(Value::Array(items)) = remove(data,"artifacts") else { return };
    for item in items {
        if item["kind"] == "gemini_thought_signature" && item["payload"].is_string() {
            if let Some(part) = data["parts"].as_array_mut().and_then(|parts|parts.iter_mut().find(|v|
                matches!(v["kind"].as_str(),Some("text" | "tool" | "reasoning")) && v["metadata"]["thoughtSignature"].is_null())) {
                part["metadata"]["thoughtSignature"] = item["payload"].clone();
                continue;
            }
        }
        losses.add("provider artifact","The target has no corresponding provider artifact field.");
    }
}

pub(super) fn messages(doc:&mut Document, _legacy:bool) -> Result<(),Error> {
    let native = doc.format == FORMAT;
    let mut losses = Losses::default();
    for entity in &mut doc.entities {
        if entity.kind == "revision_group" && !native {
            if entity.data["version_numbers"].as_array().is_some_and(|values|values.iter().enumerate().any(|(i,v)|v.as_u64()!=Some(i as u64))) {
                losses.add("revision numbers","Revision identities and selection were kept but Room uses positional version numbers.");
            }
            continue;
        }
        if entity.kind != "message" { continue; }
        let data = &mut entity.data;
        if !matches!(data["role"].as_str(),Some("user"|"assistant"|"tool"|"system")) {
            let role = match data["role"].as_str() { Some("developer") => "system", Some("function") => "tool", _=>"user" };
            data["role"] = role.into();
            losses.add("message role","The originating role has no exact Room equivalent.");
        }
        if data["parts"].is_null() { data["parts"] = json!([]); }
        normalize_parts(&mut data["parts"],native,false,&mut losses)?;
        if native { continue; }
        for k in ["native","created_raw","finished_raw"] { remove(data,k); }
        artifacts(data,&mut losses);
        if let Some(Value::Array(annotations)) = remove(data,"annotations") {
            for _ in annotations { losses.add("message annotations","Foreign message annotations cannot be encoded as native UI annotations."); }
        }
        for field in ["usage","last_usage"] {
            if let Some(usage) = data.get_mut(field).filter(|v|v.is_object()) {
                for k in ["native","reasoning","cache_write"] {
                    if remove(usage,k).is_some_and(|v|meaningful(&v)&&v!=0) { losses.add("usage detail","Additional token breakdowns cannot be represented."); }
                }
            }
        }
        for key in ["extras","reasoning_segments_json","updated_ms","is_preset","is_streaming"] {
            if meaningful(&data[key]) && data[key] != false && data[key] != "[]" {
                losses.add("message metadata","Streaming, message edit or client-specific state cannot be represented.");
            }
        }
        if data["generation_time_ms"].is_null() && !data["duration_ms"].is_null() { data["generation_time_ms"] = data["duration_ms"].clone(); }
        if let Some(name) = data["model_id"].as_str().filter(|s|!s.is_empty()) {
            if !data["model_snapshot"].is_object() {
                data["model_snapshot"] = json!({"modelId":name,"displayName":name});
            }
        }
    }
    losses.finish(doc);
    Ok(())
}

fn canonical_parts(array:&mut Value) -> Result<(),Error> {
    for part in array.as_array_mut().ok_or_else(invalid)? {
        if matches!(part["kind"].as_str(),Some("tool" | "reasoning")) {
            crate::messages::canonical_times(part,true)?;
        }
        if part["kind"] == "tool" {
            if let Some(output) = part.get_mut("output") { canonical_parts(output)?; }
        }
        if part["unavailable"] == false { remove(part,"unavailable"); }
    }
    Ok(())
}

pub(super) fn canonical_messages(doc:&mut Document) -> Result<(),Error> {
    let mut fallbacks = 0;
    let created:HashMap<_,_> = doc.of("conversation").map(|e|(e.id.clone(),number(&e.data["created_ms"]).unwrap_or_default())).collect();
    for msg in doc.entities.iter_mut().filter(|e|e.kind == "message") {
        let data = &mut msg.data;
        if data["created_ms"].is_null() && data["created_us"].is_null() {
            let owner = text(&data["conversation_id"])?;
            data["created_ms"] = created.get(owner).copied().ok_or_else(invalid)?.into();
            fallbacks += 1;
        }
        crate::messages::canonical_times(data,false)?;
        canonical_parts(&mut data["parts"])?;
        for key in ["updated_ms","updated_us","updated_raw","duration_ms","text","content","attachments","asset_ids","asset_id"] {
            remove(data,key);
        }
    }
    if fallbacks>0 { doc.diagnostics.push(Diagnostic::info("value_defaulted", "timestamp",
        "Messages without a time use the conversation creation time.").counted(fallbacks)); }
    Ok(())
}

pub(super) fn downgrade(doc:&mut Document) -> Result<(),Error> {
    let mut losses = Losses::default();
    for e in &mut doc.entities {
        let data = &mut e.data;
        match e.kind.as_str() {
            "message" => {
                normalize_parts(&mut data["parts"],true,true,&mut losses)?;
                for key in ["last_usage","step_count","generation_time_ms","is_context_checkpoint"] {
                    if remove(data,key).as_ref().is_some_and(|v| meaningful(v) && v != false) {
                        losses.add("message fields","Room 24 does not support a checkpoint, last usage, generation time or step count.");
                    }
                }
            }
            "conversation" => {
                if meaningful(&data["chat_model_id"]) || meaningful(&data["mcp_ids"]) || meaningful(&data["workspace_id"])
                    || meaningful(&data["extras"]["workspace.id"]) || data["extras"]["skills.ids"].is_array() || meaningful(&data["extras"]["config"]) {
                    losses.add("conversation config","Room 24 does not support pinned conversation settings.");
                }
                if number(&data["truncate_slot"]).is_some_and(|n|n>=0) {
                    losses.add("context boundary","Room 24 cannot express a context checkpoint.");
                }
            }
            "workspace" => {
                if data["kind"] == "ssh" || meaningful(&data["ssh_config"]) {
                    losses.add("workspace SSH","Room 24 cannot restore SSH workspaces; the metadata was kept disabled.");
                    data["shell_status"] = "BROKEN".into();
                    data["root"] = room_id("workspace",&e.id).into();
                    data["tool_approvals"] = "{}".into();
                }
                if meaningful(&data["storage_mounts"]) { losses.add("workspace mounts","Room 24 has no storage mounts."); }
                if number(&data["shell_compatibility_mode"]).is_some_and(|n|n!=0) { losses.add("workspace shell","Room 24 has no compatibility mode."); }
            }
            _ => {}
        }
    }
    losses.finish(doc);
    Ok(())
}

// Normalize portable references while the source namespace is still
// available. In particular two conversations may share a native message ID.
type Links = HashMap<&'static str,HashMap<String,String>>;
fn rewrite(value:&mut Value, owner:&str, links:&Links) {
    if let Some(array) = value.as_array_mut() {
        for item in array { rewrite(item,owner,links); }
    } else if let Some(obj) = value.as_object_mut() {
        for (key,v) in obj {
            if matches!(key.as_str(),"native"|"metadata"|"model_snapshot"|"output_json"|"input_json"|"approval"|"value") { continue; }
            let kind = match key.as_str() { "revision_group_id" => Some("revision_group"), _ => reference_kind(owner,key) };
            if let Some(map) = kind.and_then(|k|links.get(k)) {
                let replace = |item:&mut Value| {
                    if let Some(target) = item.as_str().and_then(|id|map.get(id)) { *item = target.clone().into(); }
                };
                if let Some(items) = v.as_array_mut() { items.iter_mut().for_each(replace); }
                else { replace(v); }
            } else if v.is_object() || v.is_array() { rewrite(v,owner,links); }
        }
    }
}

pub(super) fn identities(doc:&mut Document) -> Result<(),Error> {
    if doc.format == FORMAT { return Ok(()); }
    let mut links = Links::new();
    let mut seen = HashSet::new();
    let mut membership = HashMap::new();
    for e in &mut doc.entities {
        let (kind,namespace) = match e.kind.as_str() {
            "conversation" => ("conversation","conversation"),
            "workspace" => ("workspace","workspace"),
            "folder" => ("folder","folder"),
            "revision_group" => ("revision_group","node"),
            _ => continue,
        };
        let new = room_id(namespace,&e.id);
        if kind == "revision_group" {
            for id in e.data["message_ids"].as_array().ok_or_else(invalid)? { membership.insert(text(id)?.to_owned(),new.clone()); }
            e.data["group_id"] = new.clone().into();
        }
        if new != e.id { links.entry(kind).or_default().insert(std::mem::replace(&mut e.id,new.clone()),new); }
    }
    for e in doc.entities.iter_mut().filter(|e|e.kind == "message") {
        let cid = text(&e.data["conversation_id"])?;
        let cid = links.get("conversation").and_then(|map|map.get(cid)).map(String::as_str).unwrap_or(cid);
        let local = e.data["original_id"].as_str().filter(|s|!s.is_empty()).unwrap_or(&e.id);
        let mut target = room_id("message",local);
        let mut n = 0;
        while !seen.insert(target.clone()) { target = room_id("message",&format!("{}:{n}",e.id)); n+=1; }
        let new = scoped_id(cid,&target);
        e.data["original_id"] = target.into();
        if let Some(group) = membership.remove(&e.id) { e.data["group_id"] = group.into(); }
        if new != e.id { links.entry("message").or_default().insert(std::mem::replace(&mut e.id,new.clone()),new); }
    }
    if !links.is_empty() {
        for e in &mut doc.entities {
            if matches!(e.kind.as_str(),"conversation"|"revision_group"|"message"|"folder"|"assistant"|"usage_record"|"favorite"|"memory_consolidation") {
                rewrite(&mut e.data,&e.kind,&links);
            }
        }
        doc.dirty = std::mem::take(&mut doc.dirty).into_iter().map(|(kind,id)| {
            let id = links.get(kind.as_str()).and_then(|map|map.get(&id)).cloned().unwrap_or(id);
            (kind,id)
        }).collect();
    }
    Ok(())
}
