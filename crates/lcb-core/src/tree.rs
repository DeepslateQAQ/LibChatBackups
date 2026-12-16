//! Projection for clients whose conversation model is an ordered list of
//! revision groups. A revision is never inferred merely from a shared parent.

use crate::{scoped_id, Diagnostic, Document, Entity, Error};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Default)]
struct Rows {
    messages: Vec<usize>,
    groups: Vec<usize>,
}

// Indices into the input document keep large message bodies out of the graph.
struct Slot {
    members: Vec<usize>,
    selected: usize,
    // When the selected revision ends here, a different revision may still
    // have replies. Only the paths containing those replies use that revision.
    alternate_parent: Option<usize>,
    group: Option<usize>,
    detached_version: Option<i64>,
    parent: Option<usize>,
    remaining: usize,
    emitted: bool,
}

impl Slot {
    fn members(&self) -> &[usize] {
        if self.group.is_some() {
            &self.members
        } else {
            std::slice::from_ref(&self.selected)
        }
    }
}

struct Tree {
    conversation: usize,
    slots: Vec<Slot>,
    endpoints: Vec<usize>,
    inferred: bool,
}

fn invalid_tree() -> Error {
    Error::new("input.conflict", "Inconsistent message tree or revision selection")
}

fn parent(message: &Entity) -> Option<&str> {
    message.data["parent_id"].as_str()
}

fn order(message: &Entity, index: usize) -> (i64, usize) {
    (message.data["position"].as_i64().unwrap_or(0), index)
}

impl Tree {
    fn build(entities: &[Entity], conversation: usize, rows: Rows) -> Result<Self, Error> {
        let messages: HashMap<_, _> = rows.messages.iter().map(|&i| (entities[i].id.as_str(), i)).collect();
        let mut parents: HashSet<&str> = HashSet::new();
        if !rows.groups.is_empty() {
            parents.extend(rows.messages.iter().filter_map(|&i| parent(&entities[i])));
        }
        let active = entities[conversation].data["active_node_id"].as_str();
        let mut inferred = false;
        let mut slots = Vec::with_capacity(rows.messages.len());
        let mut slot_of = HashMap::with_capacity(messages.len());
        let mut detached = HashMap::new();

        for group in rows.groups {
            let data = &entities[group].data;
            let members = data["message_ids"].as_array().ok_or_else(invalid_tree)?.iter()
                .map(|id| messages.get(id.as_str().ok_or_else(invalid_tree)?).copied().ok_or_else(invalid_tree))
                .collect::<Result<Vec<_>, Error>>()?;
            let first = *members.first().ok_or_else(invalid_tree)?;
            let mut continuing = members.iter().copied().filter(|&i| parents.contains(entities[i].id.as_str()));
            let next = continuing.next();
            // A group may have one continuation (the usual native encoding),
            // but distinct continuations are genuine branches. Collapsing them
            // would let a reader combine unrelated revisions and replies.
            if continuing.next().is_some() || members.iter().any(|&i| parent(&entities[i]) != parent(&entities[first])) {
                for (n, &i) in members.iter().enumerate() {
                    detached.insert(i, data["version_numbers"][n].as_i64().ok_or_else(invalid_tree)?);
                }
                continue;
            }
            let selected = match data["selected_message_id"].as_str() {
                Some(id) => *messages.get(id).filter(|i| members.contains(i)).ok_or_else(invalid_tree)?,
                None => {
                    let on_active = members.iter().copied().find(|&i| Some(entities[i].id.as_str()) == active);
                    inferred |= members.len() > 1 && on_active.is_none() && next.is_none();
                    on_active.or(next).unwrap_or(first)
                }
            };
            for &i in &members {
                if slot_of.insert(i, slots.len()).is_some() {
                    return Err(invalid_tree());
                }
            }
            slots.push(Slot {
                members, selected, alternate_parent: next.filter(|&i| i != selected),
                group: Some(group), detached_version: None,
                parent: None, remaining: 0, emitted: false,
            });
        }
        for i in rows.messages {
            if slot_of.contains_key(&i) {
                continue;
            }
            slot_of.insert(i, slots.len());
            slots.push(Slot {
                members: Vec::new(), selected: i, alternate_parent: None,
                group: None, detached_version: detached.remove(&i),
                parent: None, remaining: 0, emitted: false,
            });
        }

        let mut roots = Vec::new();
        let mut children = vec![Vec::new(); slots.len()];
        for (i, slot) in slots.iter_mut().enumerate() {
            if let Some(id) = parent(&entities[slot.selected]) {
                let p = *messages.get(id).and_then(|m| slot_of.get(m)).ok_or_else(invalid_tree)?;
                slot.parent = Some(p);
                children[p].push(i);
            } else {
                roots.push(i);
            }
        }
        let key = |&i: &usize| {
            let first = slots[i].members()[0];
            order(&entities[first], first)
        };
        roots.sort_unstable_by_key(key);
        for siblings in &mut children {
            siblings.sort_unstable_by_key(key);
        }
        let active = active.map(|id| messages.get(id).and_then(|m| slot_of.get(m)).copied().ok_or_else(invalid_tree)).transpose()?;
        let mut endpoints: Vec<_> = active.into_iter().collect();
        // Visit iteratively: arbitrarily long transcripts must not consume the
        // call stack. The active node can be a strict prefix of a complete path.
        roots.reverse();
        let mut visited = Vec::with_capacity(slots.len());
        while let Some(i) = roots.pop() {
            visited.push(i);
            if Some(i) != active && (children[i].is_empty() || slots[i].alternate_parent.is_some()) {
                endpoints.push(i);
            }
            roots.extend(children[i].iter().rev().copied());
        }
        if visited.len() != slots.len() {
            return Err(invalid_tree());
        }
        // Native ordered revision lists may express their entire active path
        // through per-group choices, without a separate active_node_id.
        if active.is_none() && !endpoints.is_empty() {
            inferred |= endpoints.len() > 1 || slots[endpoints[0]].group.is_none();
        }
        for &i in &endpoints {
            slots[i].remaining = 1;
        }
        for i in visited.into_iter().rev() {
            if let Some(p) = slots[i].parent {
                let count = slots[i].remaining;
                slots[p].remaining += count;
            }
        }
        Ok(Self { conversation, slots, endpoints, inferred })
    }
}

fn build_trees(entities: &[Entity]) -> Result<Vec<Tree>, Error> {
    let mut rows: HashMap<&str, Rows> = HashMap::new();
    for (i, entity) in entities.iter().enumerate() {
        if matches!(entity.kind.as_str(), "message" | "revision_group") {
            let id = entity.data["conversation_id"].as_str().ok_or_else(invalid_tree)?;
            let records = rows.entry(id).or_default();
            if entity.kind == "message" {
                records.messages.push(i);
            } else {
                records.groups.push(i);
            }
        }
    }
    entities.iter().enumerate().filter(|(_, e)| e.kind == "conversation")
        .map(|(i, e)| Tree::build(entities, i, rows.remove(e.id.as_str()).unwrap_or_default()))
        .collect()
}

fn unique_id(used: &mut HashSet<String>, owner: &str, kind: &str, id: &str) -> String {
    let name = format!("urn:libchatbackups:branch/{}/{owner}/{kind}/{id}", owner.len());
    let mut candidate = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
    let mut n = 0;
    while !used.insert(candidate.clone()) {
        n += 1;
        candidate = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("{name}/{n}").as_bytes()).to_string();
    }
    candidate
}

// Only typed references are rewritten. In particular a piece of chat text,
// tool input or a native opaque field equal to an ID is still user data.
struct Destination {
    message: String,
    conversation: String,
}

type Links = HashMap<String, Destination>;

fn rewrite_links(value: &mut Value, links: &Links, external: bool) {
    match value {
        Value::Array(items) => {
            for item in items {
                rewrite_links(item, links, external);
            }
        }
        Value::Object(fields) => {
            let mut owner = None;
            for (key, item) in fields.iter_mut() {
                match key.as_str() {
                    "native" | "raw" | "metadata" | "model_snapshot" | "input_json" | "raw_payload"
                    | "arguments" | "payload" | "text" | "content" => {}
                    "message_id" | "messageId" | "source_message_id" | "target_message_id"
                    | "reply_id" | "reply_to_id" | "reply_to_message_id" | "parent_message_id" | "selected_message_id"
                    | "active_node_id" | "revision_id" | "revisionId" => {
                        if let Some(dest) = item.as_str().and_then(|id| links.get(id)) {
                            *item = Value::String(dest.message.clone());
                            if external && matches!(key.as_str(), "message_id" | "messageId" | "revision_id" | "revisionId") {
                                owner = Some(&dest.conversation);
                            }
                        }
                    }
                    "message_ids" | "messageIds" => {
                        if let Some(ids) = item.as_array_mut() {
                            for id in ids {
                                if let Some(dest) = id.as_str().and_then(|id| links.get(id)) {
                                    *id = Value::String(dest.message.clone());
                                }
                            }
                        }
                    }
                    _ if item.is_object() || item.is_array() => rewrite_links(item, links, external),
                    _ => {}
                }
            }
            if let Some(owner) = owner {
                for key in ["conversation_id", "conversationId"] {
                    if let Some(id) = fields.get_mut(key) {
                        *id = Value::String(owner.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

fn take_record(rows: &mut [Option<Entity>], i: usize, remaining: usize) -> Entity {
    if remaining == 1 {
        rows[i].take().expect("last use of a validated record")
    } else {
        rows[i].as_ref().expect("shared prefix record").clone()
    }
}

impl Tree {
    fn emit(mut self, rows: &mut [Option<Entity>], output: &mut Vec<Entity>, used: &mut HashSet<String>, moved: &mut Links) {
        if self.endpoints.is_empty() {
            output.push(take_record(rows, self.conversation, 1));
            return;
        }
        let mut path = Vec::new();
        for (n, &end) in self.endpoints.iter().enumerate() {
            path.clear();
            let mut cursor = Some(end);
            while let Some(i) = cursor {
                path.push(i);
                cursor = self.slots[i].parent;
            }
            let mut conversation = take_record(rows, self.conversation, self.endpoints.len() - n);
            if n != 0 {
                let leaf = rows[self.slots[end].selected].as_ref().expect("branch endpoint");
                conversation.id = unique_id(used, &conversation.id, "conversation", &leaf.id);
                let title = conversation.data["title"].as_str().unwrap_or_default();
                conversation.data["title"] = Value::String(format!("{title} [分支 {}]", n + 1));
            }
            let start = output.len();
            // The primary path keeps all its IDs. No ID map is needed there.
            let branch_id = (n != 0).then(|| conversation.id.clone());
            output.push(conversation);
            let mut links = Links::new();
            let mut parent_id = Value::Null;
            for (position, &i) in path.iter().rev().enumerate() {
                let slot = &mut self.slots[i];
                let mut group = slot.group.map(|i| take_record(rows, i, slot.remaining));
                if let (Some(conversation_id), Some(group)) = (&branch_id, &mut group) {
                    group.id = unique_id(used, conversation_id, "revision_group", &group.id);
                    group.data["group_id"] = Value::String(group.id.clone());
                    group.data["conversation_id"] = Value::String(conversation_id.clone());
                }
                let choice = if i == end { slot.selected } else { slot.alternate_parent.unwrap_or(slot.selected) };
                let mut selected = Value::Null;
                for &member in slot.members() {
                    let mut message = take_record(rows, member, slot.remaining);
                    if let Some(conversation_id) = &branch_id {
                        let raw = unique_id(used, conversation_id, "message", &message.id);
                        let new_id = scoped_id(conversation_id, &raw);
                        let old_id = std::mem::replace(&mut message.id, new_id);
                        if !slot.emitted {
                            moved.insert(old_id.clone(), Destination { message: message.id.clone(), conversation: conversation_id.clone() });
                        }
                        links.insert(old_id, Destination { message: message.id.clone(), conversation: conversation_id.clone() });
                        message.data["original_id"] = Value::String(raw.clone());
                        message.data["conversation_id"] = Value::String(conversation_id.clone());
                        if let Some(group) = &group {
                            message.data["group_id"] = Value::String(group.id.clone());
                        } else if message.data["group_id"].is_string() {
                            message.data["group_id"] = Value::String(raw);
                        }
                    }
                    if let Some(version) = slot.detached_version {
                        message.data["version"] = Value::from(version);
                        message.data["group_id"] = Value::String(
                            message.data["original_id"].as_str().unwrap_or(&message.id).to_owned()
                        );
                    }
                    message.data["position"] = Value::from(position);
                    message.data["parent_id"] = parent_id.clone();
                    if member == choice {
                        selected = Value::String(message.id.clone());
                    }
                    output.push(message);
                }
                if let Some(mut group) = group {
                    group.data["selected_message_id"] = selected.clone();
                    if group.data.get("position").is_some() {
                        group.data["position"] = Value::from(position);
                    }
                    output.push(group);
                }
                parent_id = selected;
                slot.remaining -= 1;
                slot.emitted = true;
            }
            output[start].data["active_node_id"] = parent_id;
            if !links.is_empty() {
                for entity in &mut output[start..] {
                    rewrite_links(&mut entity.data, &links, false);
                }
            }
        }
    }
}

/// Select the active path first, then emit remaining root-to-leaf paths in
/// source sibling order. Branches share immutable asset references, never bytes.
pub fn linearize(doc: &mut Document) -> Result<(), Error> {
    doc.validate()?;
    let trees = build_trees(&doc.entities)?;
    if trees.iter().all(|tree| tree.slots.is_empty()) {
        return Ok(());
    }
    let split = trees.iter().filter(|tree| tree.endpoints.len() > 1).count();
    let added: usize = trees.iter().map(|tree| tree.endpoints.len().saturating_sub(1)).sum();
    let inferred = trees.iter().filter(|tree| tree.inferred).count();
    let mut used = HashSet::new();
    if split > 0 {
        for e in &doc.entities {
            used.insert(e.id.clone());
            for key in ["original_id", "group_id"] {
                if let Some(id) = e.data[key].as_str() {
                    used.insert(id.to_owned());
                }
            }
        }
    }
    let mut rows: Vec<_> = std::mem::take(&mut doc.entities).into_iter().map(Some).collect();
    doc.entities.reserve(rows.len());
    let mut moved = Links::new();
    for tree in trees {
        tree.emit(&mut rows, &mut doc.entities, &mut used, &mut moved);
    }
    // References to a node outside the current path (e.g. a quoted answer
    // on a sibling branch) follow its first copy, not the local prefix map.
    if !moved.is_empty() {
        for e in &mut doc.entities {
            rewrite_links(&mut e.data, &moved, false);
        }
    }
    // A favorite or artifact can point exclusively into a non-primary path.
    // The first emitted occurrence owns its original associations.
    for mut e in rows.into_iter().flatten() {
        if e.kind != "revision_group" {
            if !moved.is_empty() {
                rewrite_links(&mut e.data, &moved, true);
            }
            doc.entities.push(e);
        }
    }
    if inferred > 0 {
        doc.diagnostics.push(Diagnostic::info("selection_unavailable", "conversation",
            "The source supplied no selection. A path was selected in source order.").counted(inferred));
    }
    if split > 0 {
        doc.diagnostics.push(Diagnostic::loss("branch_split", "conversation",
            "The target cannot represent these conversation trees. Each path became a conversation.").counted(split));
        doc.diagnostics.push(Diagnostic::info("branch_conversations_added", "conversation",
            "Additional conversations created for complete branch paths.").counted(added));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Severity;
    use serde_json::json;

    fn message(id: &str) -> String {
        scoped_id("c", id)
    }

    fn conversation(active: Option<&str>, rows: &[(&str, Option<&str>, i64)]) -> Document {
        let mut doc = Document::new("chatgpt");
        doc.scope.insert("chats".into());
        doc.push(Entity::new("conversation", "c", json!({
            "title":"Tree", "active_node_id":active.map(message)
        }))).unwrap();
        for &(id, parent, position) in rows {
            doc.push(Entity::new("message", message(id), json!({
                "conversation_id":"c", "original_id":id, "role":"assistant",
                "parent_id":parent.map(message), "position":position,
                "parts":[{"kind":"text", "text":id}]
            }))).unwrap();
        }
        doc
    }

    fn paths(doc: &Document) -> Vec<Vec<&str>> {
        doc.of("conversation").map(|c| {
            doc.of("message").filter(|m| m.data["conversation_id"] == c.id)
                .map(|m| m.data["parts"][0]["text"].as_str().unwrap()).collect()
        }).collect()
    }

    #[test]
    fn selected_revision_keeps_its_nonordinal_number_and_followup() {
        let mut doc = conversation(Some("end"), &[
            ("first", None, 0), ("second", None, 0), ("end", Some("first"), 1),
        ]);
        doc.push(Entity::new("revision_group", "g", json!({
            "conversation_id":"c", "message_ids":[message("first"), message("second")],
            "version_numbers":[4, 92], "selected_message_id":message("first")
        }))).unwrap();
        linearize(&mut doc).unwrap();
        assert_eq!(doc.of("conversation").count(), 1);
        let group = doc.find("revision_group", "g").unwrap();
        assert_eq!(group.data["version_numbers"], json!([4, 92]));
        assert_eq!(group.data["selected_message_id"], message("first"));
        assert_eq!(doc.find("message", &message("end")).unwrap().data["parent_id"], message("first"));
        assert!(doc.diagnostics.is_empty());
        doc.validate().unwrap();
    }

    #[test]
    fn native_selected_groups_alone_identify_the_path() {
        let mut doc = conversation(None, &[
            ("q1", None, 0), ("q2", None, 0),
            ("one", Some("q2"), 1), ("two", Some("q2"), 1),
        ]);
        for (group, first, second, selected) in [("g1", "q1", "q2", "q2"), ("g2", "one", "two", "one")] {
            doc.push(Entity::new("revision_group", group, json!({
                "conversation_id":"c", "message_ids":[message(first), message(second)],
                "version_numbers":[4, 92], "selected_message_id":message(selected)
            }))).unwrap();
        }
        linearize(&mut doc).unwrap();
        assert_eq!(doc.of("conversation").count(), 1);
        assert_eq!(doc.of("message").count(), 4);
        assert_eq!(doc.find("conversation", "c").unwrap().data["active_node_id"], message("one"));
        assert_eq!(doc.find("revision_group", "g1").unwrap().data["selected_message_id"], message("q2"));
        assert_eq!(doc.find("revision_group", "g2").unwrap().data["selected_message_id"], message("one"));
        assert!(doc.diagnostics.is_empty());
        doc.validate().unwrap();
    }

    #[test]
    fn active_prefix_precedes_depth_first_paths_and_references_follow_their_branch() {
        let mut doc = conversation(Some("r"), &[
            ("r", None, 0), ("b", Some("r"), 2), ("a", Some("r"), 1),
            ("y", Some("a"), 1), ("x", Some("a"), 0),
        ]);
        doc.push(Entity::new("artifact", "art", json!({
            "conversation_id":"c", "message_id":message("y"), "kind":"code",
            "payload":{"text":message("y"), "message_id":message("y")}
        }))).unwrap();
        let mut again = doc.clone();
        linearize(&mut doc).unwrap();
        linearize(&mut again).unwrap();
        assert_eq!(paths(&doc), vec![vec!["r"], vec!["r", "a", "x"], vec!["r", "a", "y"], vec!["r", "b"]]);
        assert_eq!(doc.of("conversation").map(|c| &c.id).collect::<Vec<_>>(),
            again.of("conversation").map(|c| &c.id).collect::<Vec<_>>());
        let branch = doc.of("conversation").nth(2).unwrap();
        assert_eq!(branch.data["title"], "Tree [分支 3]");
        let art = doc.find("artifact", "art").unwrap();
        assert_eq!(art.data["conversation_id"], branch.id);
        assert_eq!(art.data["message_id"], branch.data["active_node_id"]);
        assert_eq!(art.data["payload"]["text"], message("y"));
        assert_eq!(art.data["payload"]["message_id"], message("y"));
        assert_eq!(doc.diagnostics.iter().find(|d| d.severity == Severity::Loss).unwrap().count, 1);
        assert_eq!(doc.diagnostics.iter().find(|d| d.code == "branch_conversations_added").unwrap().count, 3);
        doc.validate().unwrap();
    }

    #[test]
    fn branching_after_a_native_group_rebinds_each_copy_without_cross_products() {
        let mut doc = conversation(Some("right"), &[
            ("a", None, 0), ("b", None, 1),
            ("left", Some("b"), 0), ("right", Some("b"), 1),
        ]);
        doc.push(Entity::new("revision_group", "g", json!({
            "conversation_id":"c", "message_ids":[message("a"), message("b")],
            "version_numbers":[6, 37], "selected_message_id":message("b")
        }))).unwrap();
        let right = doc.entities.iter_mut().find(|e| e.id == message("right")).unwrap();
        right.data["reply_to_message_id"] = message("left").into();
        linearize(&mut doc).unwrap();
        assert_eq!(paths(&doc), vec![vec!["a", "b", "right"], vec!["a", "b", "left"]]);
        assert_eq!(doc.of("revision_group").count(), 2);
        let group = doc.of("revision_group").nth(1).unwrap();
        assert_eq!(group.data["version_numbers"], json!([6, 37]));
        assert_eq!(group.data["selected_message_id"], group.data["message_ids"][1]);
        let leaf = doc.of("message").last().unwrap();
        assert_eq!(leaf.data["parent_id"], group.data["selected_message_id"]);
        assert_eq!(doc.find("message", &message("right")).unwrap().data["reply_to_message_id"], leaf.id);
        doc.validate().unwrap();
    }

    #[test]
    fn selected_leaf_does_not_adopt_a_different_revisions_reply() {
        let mut doc = conversation(Some("a"), &[
            ("a", None, 0), ("b", None, 1), ("reply", Some("b"), 0),
        ]);
        doc.push(Entity::new("revision_group", "g", json!({
            "conversation_id":"c", "message_ids":[message("a"), message("b")],
            "version_numbers":[4, 9], "selected_message_id":message("a")
        }))).unwrap();
        linearize(&mut doc).unwrap();
        let mut groups = doc.of("revision_group");
        assert_eq!(groups.next().unwrap().data["selected_message_id"], message("a"));
        let other = &groups.next().unwrap().data;
        assert_eq!(other["selected_message_id"], other["message_ids"][1]);
        assert_eq!(doc.of("message").last().unwrap().data["parent_id"], other["selected_message_id"]);
        doc.validate().unwrap();
    }

    #[test]
    fn explicit_group_with_distinct_replies_cannot_be_collapsed() {
        let mut doc = conversation(Some("b1"), &[
            ("a", None, 0), ("b", None, 1), ("a1", Some("a"), 0), ("b1", Some("b"), 0),
        ]);
        doc.push(Entity::new("revision_group", "g", json!({
            "conversation_id":"c", "message_ids":[message("a"), message("b")],
            "version_numbers":[5, 7], "selected_message_id":message("b")
        }))).unwrap();
        linearize(&mut doc).unwrap();
        assert_eq!(paths(&doc), vec![vec!["b", "b1"], vec!["a", "a1"]]);
        assert_eq!(doc.of("revision_group").count(), 0);
        assert_eq!(doc.of("message").next().unwrap().data["version"], 7);
        doc.validate().unwrap();
    }

    #[test]
    fn selected_middle_node_keeps_its_ancestors_and_all_continuations() {
        let mut doc = conversation(Some("mid"), &[
            ("other", Some("root"), 0), ("mid", Some("root"), 1),
            ("child", Some("mid"), 0), ("root", None, 0),
        ]);
        let child = doc.entities.iter_mut().find(|e| e.id == message("child")).unwrap();
        child.data["reply_id"] = message("root").into();
        linearize(&mut doc).unwrap();
        assert_eq!(paths(&doc), vec![vec!["root", "mid"], vec!["root", "other"], vec!["root", "mid", "child"]]);
        let main = doc.of("conversation").next().unwrap();
        assert_eq!(main.id, "c");
        assert_eq!(main.data["title"], "Tree");
        assert_eq!(main.data["active_node_id"], message("mid"));
        let extended = doc.of("message").skip(4).collect::<Vec<_>>();
        assert_eq!(extended[2].data["reply_id"], extended[0].id);
        assert_eq!(extended[2].data["parent_id"], extended[1].id);
        assert_eq!(doc.of("revision_group").count(), 0);
        doc.validate().unwrap();
    }

    #[test]
    fn missing_selection_uses_source_order_and_cycle_is_rejected() {
        let mut doc = conversation(None, &[("b", None, 0), ("a", None, 0)]);
        linearize(&mut doc).unwrap();
        assert_eq!(paths(&doc), vec![vec!["b"], vec!["a"]]);
        assert!(doc.diagnostics.iter().any(|d| d.code == "selection_unavailable" && d.severity == Severity::Info));
        let mut cycle = conversation(None, &[("a", Some("b"), 0), ("b", Some("a"), 0)]);
        assert!(linearize(&mut cycle).is_err());
        assert_eq!(cycle.of("message").count(), 2);
    }
}
