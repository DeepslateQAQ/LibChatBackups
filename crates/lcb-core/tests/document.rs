use lcb_core::{scoped_id, Blob, Document, Edit, Entity};
use serde_json::{json, Value};

fn remove(kind: &str, id: &str) -> Edit {
    Edit::Remove { kind: kind.into(), id: id.into() }
}

fn replace(id: &str, bytes: &[u8]) -> Edit {
    Edit::ReplaceAsset { id: id.into(), bytes: bytes.to_vec() }
}

fn reject(doc: &mut Document, edits: Vec<Edit>) {
    let before = doc.clone();
    let err = doc.apply(edits).unwrap_err();
    assert_eq!(err.code, "edit.invalid");
    assert!(!serde_json::to_string(&err).unwrap().contains("private-content"));
    assert_eq!(doc.entities, before.entities);
    assert_eq!(doc.dirty, before.dirty);
    assert_eq!(doc.scope, before.scope);
    assert_eq!(doc.native, before.native);
    assert_eq!(doc.diagnostics, before.diagnostics);
    assert_eq!(doc.assets.len(), before.assets.len());
    for (id, blob) in &before.assets {
        assert_eq!(doc.assets[id].sha256().unwrap(), blob.sha256().unwrap());
    }
}

fn mid(id: &str) -> String {
    scoped_id("c", id)
}

fn message(owner: &str, id: &str, parent: Option<&str>, pos: i64) -> Entity {
    Entity::new("message", scoped_id(owner, id), json!({
        "conversation_id": owner, "original_id": id, "position": pos,
        "parent_id": parent.map(|p| scoped_id(owner, p)), "role": "assistant",
        "parts": [{"kind":"text", "text":"private-content"}]
    }))
}

fn conversation(active: &str) -> Entity {
    Entity::new("conversation", "c", json!({"title":"Thread", "active_node_id":mid(active)}))
}

fn group() -> Entity {
    Entity::new("revision_group", "g", json!({
        "conversation_id":"c", "group_id":"g", "message_ids":[mid("a"),mid("b")],
        "version_numbers":[4,92], "selected_message_id":mid("b")
    }))
}

fn tree() -> Document {
    let mut doc = Document::new("source");
    doc.scope.insert("chats".into());
    doc.push(conversation("leaf")).unwrap();
    doc.push(message("c", "root", None, 0)).unwrap();
    for (id, n) in [("a", 4), ("b", 92)] {
        let mut revision = message("c", id, Some("root"), 1);
        revision.data["group_id"] = json!("g");
        revision.data["version"] = json!(n);
        doc.push(revision).unwrap();
    }
    doc.push(message("c", "leaf", Some("b"), 2)).unwrap();
    doc.push(group()).unwrap();
    doc.validate().unwrap();
    doc
}

#[test]
fn scoped_identity_is_unambiguous_and_duplicate_checks_are_per_kind() {
    assert_ne!(scoped_id("a:b", "c"), scoped_id("a", "b:c"));
    assert_ne!(scoped_id("会/话", "id"), scoped_id("会", "话/id"));
    let mut doc = tree();
    doc.push(Entity::new("conversation", "d", json!({"title":"Other"}))).unwrap();
    let other = message("d", "root", None, 0);
    doc.push(other.clone()).unwrap();
    assert_eq!(doc.push(other).unwrap_err().code, "input.conflict");
    doc.push(Entity::new("assistant", "d", json!({"name":"Other"}))).unwrap();
    doc.validate().unwrap();
    assert_ne!(doc.get("message", &mid("root")).unwrap().id, scoped_id("d", "root"));
}

#[test]
fn paging_and_full_replacements_preserve_source_order_and_isolate_copies() {
    let mut doc = Document::new("source");
    for id in ["z", "a", "e"] {
        doc.push(Entity::new("preference", id, json!({"value":true,"old":1}))).unwrap();
        doc.push(Entity::new("assistant", id, json!({"name":id}))).unwrap();
    }
    let mut page = doc.list("preference", 1, 1).unwrap();
    assert_eq!(page[0].id, "a");
    page[0].data["value"] = json!(false);
    assert_eq!(doc.get("preference", "a").unwrap().data["value"], true);
    assert!(doc.list("preference", usize::MAX, usize::MAX).unwrap().is_empty());
    assert!(doc.list("preference", 0, 0).unwrap().is_empty());
    doc.apply(vec![
        Edit::Put(Entity::new("preference", "y", json!({"value":0}))),
        remove("preference", "z"),
        Edit::Put(Entity::new("preference", "a", json!({"value":null}))),
        Edit::Put(Entity::new("preference", "b", json!({"value":false}))),
    ]).unwrap();
    let page = doc.list("preference", 0, usize::MAX).unwrap();
    assert_eq!(page.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a", "e", "y", "b"]);
    assert_eq!(page[0].data, json!({"value":null}));
    assert_eq!(doc.get("preference", "z").unwrap_err().code, "entity.not_found");
    assert!(doc.find("assistant", "z").is_some());
    assert!(doc.dirty.contains(&("preference".into(), "z".into())));
    assert_eq!(doc.dirty.len(), 4);
}

#[test]
fn active_path_and_selection_must_agree_even_above_the_leaf() {
    let mut doc = tree();
    let mut first = group();
    first.data["selected_message_id"] = json!(mid("a"));
    reject(&mut doc, vec![Edit::Put(first.clone())]);
    reject(&mut doc, vec![Edit::Put(conversation("a"))]);
    doc.apply(vec![Edit::Put(first), Edit::Put(conversation("a"))]).unwrap();
    doc.validate().unwrap();
    assert_eq!(doc.get("revision_group", "g").unwrap().data["version_numbers"], json!([4,92]));
    assert!(doc.find("message", &mid("leaf")).is_some());
}

#[test]
fn revision_membership_and_version_vectors_are_checked_as_a_unit() {
    let mut doc = tree();
    for (field, bad) in [
        ("message_ids", json!([])),
        ("message_ids", json!([mid("b"), mid("b")])),
        ("message_ids", json!([mid("missing"), mid("b")])),
        ("selected_message_id", json!(mid("root"))),
        ("version_numbers", json!([4])),
        ("version_numbers", json!([4,"92"])),
    ] {
        let mut revision = group();
        revision.data[field] = bad;
        reject(&mut doc, vec![Edit::Put(revision)]);
    }
    let mut duplicate = group();
    duplicate.id = "second".into();
    reject(&mut doc, vec![Edit::Put(duplicate)]);
}

#[test]
fn no_cross_conversation_edges_even_if_a_local_id_exists_in_both() {
    let mut doc = tree();
    doc.push(Entity::new("conversation", "d", json!({"title":"Other"}))).unwrap();
    doc.push(message("d", "a", None, 0)).unwrap();
    let foreign = scoped_id("d", "a");
    let mut parent = doc.get("message", &mid("leaf")).unwrap();
    parent.data["parent_id"] = json!(foreign);
    let mut active = conversation("leaf");
    active.data["active_node_id"] = json!(foreign);
    let mut revision = group();
    revision.data["message_ids"][0] = json!(foreign);
    for entity in [parent, active, revision] {
        reject(&mut doc, vec![Edit::Put(entity)]);
    }
}

#[test]
fn graph_validation_covers_disconnected_cycles_and_missing_owners() {
    let mut doc = tree();
    reject(&mut doc, vec![
        Edit::Put(message("c", "x", Some("y"), 3)),
        Edit::Put(message("c", "y", Some("x"), 4)),
    ]);
    reject(&mut doc, vec![Edit::Put(message("c", "x", Some("x"), 3))]);
    reject(&mut doc, vec![Edit::Put(message("missing", "x", None, 0))]);
    reject(&mut doc, vec![remove("conversation", "c")]);
    doc.push(message("c", "x", Some("y"), 3)).unwrap();
    doc.push(message("c", "y", Some("x"), 4)).unwrap();
    assert!(doc.validate().is_err());
}

#[test]
fn deletion_is_explicit_and_validated_against_the_completed_batch() {
    let mut doc = tree();
    reject(&mut doc, vec![remove("message", &mid("b"))]);
    reject(&mut doc, vec![remove("message", &mid("leaf"))]);
    let mut remaining = group();
    remaining.data["message_ids"] = json!([mid("a")]);
    remaining.data["version_numbers"] = json!([4]);
    remaining.data["selected_message_id"] = json!(mid("a"));
    doc.apply(vec![
        remove("message", &mid("b")),
        Edit::Put(remaining),
        Edit::Put(conversation("a")),
        remove("message", &mid("leaf")),
    ]).unwrap();
    doc.validate().unwrap();
    assert_eq!(doc.of("message").count(), 2);
    for id in ["b", "leaf"] {
        assert!(doc.find("message", &mid(id)).is_none());
        assert!(doc.dirty.contains(&("message".into(), mid(id))));
    }
    assert_eq!(doc.get("conversation", "c").unwrap().data["active_node_id"], mid("a"));
}

#[test]
fn invalid_parent_rolls_back_content_assets_and_new_scope_after_prior_commit() {
    let mut doc = tree();
    doc.add_asset("photo", "images/a.png", Blob::from(vec![1,2,3])).unwrap();
    doc.apply(vec![replace("photo", &[3,2,1])]).unwrap();
    let mut root = doc.get("message", &mid("root")).unwrap();
    root.data["parts"][0]["text"] = json!("changed");
    reject(&mut doc, vec![
        Edit::Put(root), replace("photo", &[9]),
        Edit::Put(Entity::new("preference", "new", json!({"value":false}))),
        Edit::Put(message("c", "leaf", Some("private-content"), 2)),
    ]);
    assert_eq!(doc.read_asset("photo", 1, 100).unwrap(), [2,1]);
    assert!(doc.read_asset("photo", u64::MAX, 1).unwrap().is_empty());
    assert_eq!(doc.get("message", &mid("root")).unwrap().data["parts"][0]["text"], "private-content");
}

#[test]
fn new_asset_requires_matching_content_and_preserves_order_in_either_edit_order() {
    let mut doc = Document::new("source");
    let asset = |id: &str| Edit::Put(Entity::new("asset", id, json!({
        "entry":format!("images/{id}.png"), "size":999, "sha256":"stale"
    })));
    reject(&mut doc, vec![asset("a")]);
    reject(&mut doc, vec![replace("a", &[1])]);
    reject(&mut doc, vec![asset("a"), replace("b", &[1])]);
    doc.apply(vec![replace("b", &[]), asset("a"), replace("a", b"abc"), asset("b")]).unwrap();
    let rows = doc.list("asset", 0, 2).unwrap();
    assert_eq!(rows[0].id, "a");
    assert_eq!(rows[1].id, "b");
    assert_eq!(rows[0].data["size"], 3);
    assert_eq!(rows[0].data["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(rows[1].data["size"], 0);
    doc.apply(vec![remove("asset", "b")]).unwrap();
    assert_eq!(doc.read_asset("b", 0, 1).unwrap_err().code, "entity.not_found");
    doc.validate().unwrap();
}

#[test]
fn conflicting_edits_and_missing_deletions_are_rejected() {
    let mut doc = tree();
    doc.add_asset("file", "files/f", Blob::from(vec![0])).unwrap();
    for edits in [
        vec![remove("assistant", "private-content")],
        vec![Edit::Put(conversation("leaf")), Edit::Put(conversation("root"))],
        vec![remove("asset", "file"), remove("asset", "file")],
        vec![replace("file", &[1]), remove("asset", "file")],
        vec![replace("file", &[1]), replace("file", &[2])],
        vec![remove("conversation", "c"), Edit::Put(conversation("leaf"))],
        vec![Edit::Put(Entity::new("preference", "key", Value::Null))],
    ] {
        reject(&mut doc, edits);
    }
}

#[test]
fn nested_tool_outputs_protect_assets_but_opaque_native_data_is_not_a_link() {
    let mut doc = tree();
    doc.add_asset("picture", "images/p.png", Blob::from(vec![1])).unwrap();
    let mut leaf = doc.get("message", &mid("leaf")).unwrap();
    leaf.data["parts"] = json!([{"kind":"tool", "call_id":"call", "name":"tool",
        "input_json":"{}", "output":[{"kind":"image", "asset_id":"picture", "uri":"images/p.png"}]}]);
    doc.apply(vec![Edit::Put(leaf.clone())]).unwrap();
    reject(&mut doc, vec![remove("asset", "picture")]);
    leaf.data["parts"][0]["output"][0]["asset_id"] = json!("absent");
    reject(&mut doc, vec![Edit::Put(leaf.clone())]);
    leaf.data["parts"] = json!([{"kind":"text", "text":"picture"}]);
    leaf.data["native"] = json!({"asset_id":"picture"});
    doc.apply(vec![remove("asset", "picture"), Edit::Put(leaf)]).unwrap();
    assert!(doc.assets.is_empty());
}

#[test]
fn partial_source_metadata_can_survive_but_new_dangling_links_cannot() {
    let mut doc = Document::new("partial");
    let mut conversation = Entity::new("conversation", "c", json!({"assistant_id":"not-exported"}));
    doc.push(conversation.clone()).unwrap();
    let mut msg = message("c", "m", None, 0);
    msg.data["parts"] = json!([{"kind":"file", "uri":"missing.pdf", "unavailable":true}]);
    doc.push(msg).unwrap();
    doc.validate().unwrap();
    conversation.data["title"] = json!("Retitled");
    doc.apply(vec![Edit::Put(conversation.clone())]).unwrap();
    conversation.data["assistant_id"] = json!("different");
    reject(&mut doc, vec![Edit::Put(conversation.clone())]);
    doc.apply(vec![Edit::Put(conversation), Edit::Put(Entity::new("assistant", "different", json!({"name":"Owner"}))) ]).unwrap();
    reject(&mut doc, vec![remove("assistant", "different")]);
}

#[test]
fn business_entities_and_model_bindings_keep_their_typed_owners() {
    let mut doc = Document::new("source");
    for entity in [
        Entity::new("project", "p", json!({"name":"Project"})),
        Entity::new("knowledge_base", "k", json!({"name":"Knowledge"})),
        Entity::new("document", "d", json!({"project_id":"p", "knowledge_base_id":"k"})),
        Entity::new("provider", "p", json!({"name":"Provider"})),
        Entity::new("model", "internal", json!({"provider_id":"p", "model_id":"logical"})),
        Entity::new("provider", "q", json!({"name":"Other"})),
        Entity::new("model", "other", json!({"provider_id":"q", "model_id":"logical"})),
        Entity::new("assistant", "a", json!({"name":"A", "provider_id":"p", "model_id":"logical"})),
        Entity::new("conversation", "c", json!({"assistant_id":"a", "title":"Chat"})),
    ] {
        doc.push(entity).unwrap();
    }
    doc.validate().unwrap();
    for (kind, id) in [("project", "p"), ("knowledge_base", "k"), ("provider", "p"),
                       ("model", "internal"), ("assistant", "a")] {
        reject(&mut doc, vec![remove(kind, id)]);
    }
    doc.apply(vec![remove("model", "internal"), remove("provider", "p"),
        Edit::Put(Entity::new("assistant", "a", json!({"name":"A", "provider_id":"q", "model_id":"logical"})))
    ]).unwrap();
    assert!(doc.find("project", "p").is_some());
}

#[test]
fn long_parent_chains_are_validated_without_recursion_or_per_node_scans() {
    let mut doc = Document::new("source");
    const N: i64 = 12_000;
    doc.push(conversation(&(N - 1).to_string())).unwrap();
    for i in (0..N).rev() {
        let parent = (i > 0).then(|| (i - 1).to_string());
        doc.push(message("c", &i.to_string(), parent.as_deref(), i)).unwrap();
    }
    doc.validate().unwrap();
    let cycle = message("c", "0", Some(&(N - 1).to_string()), 0);
    assert_eq!(doc.apply(vec![Edit::Put(cycle)]).unwrap_err().code, "edit.invalid");
    assert!(doc.get("message", &mid("0")).unwrap().data["parent_id"].is_null());
}

#[test]
fn wire_edits_are_tagged_and_debug_does_not_print_record_contents() {
    let entity = Entity::new("preference", "private-content", json!({"value":"private-content"}));
    let edits = vec![Edit::Put(entity.clone()), remove("asset", "old"), replace("a", &[0, 255])];
    let wire = json!([
        {"op":"put", "entity":entity},
        {"op":"remove", "kind":"asset", "id":"old"},
        {"op":"replace_asset", "id":"a", "bytes":[0, 255]}
    ]);
    assert_eq!(serde_json::to_value(&edits).unwrap(), wire);
    assert_eq!(serde_json::from_value::<Vec<Edit>>(wire).unwrap(), edits);
    assert!(!format!("{edits:?}{entity:?}").contains("private-content"));
}

#[test]
fn related_assets_are_references_even_outside_the_chat_domain() {
    let mut doc = Document::new("source");
    doc.add_asset("a", "images/photo.jpg", Blob::from(vec![1])).unwrap();
    doc.add_asset("b", "images/thumb.jpg", Blob::from(vec![2])).unwrap();
    let mut file = Entity::new("document", "d", json!({
        "name":"Photo", "asset_id":"a", "related_asset_ids":["b"]
    }));
    doc.push(file.clone()).unwrap();
    doc.validate().unwrap();
    for id in ["a", "b"] {
        reject(&mut doc, vec![remove("asset", id)]);
    }
    file.data["related_asset_ids"] = json!([]);
    doc.apply(vec![Edit::Put(file), remove("asset", "b")]).unwrap();
    assert_eq!(doc.read_asset("a", 0, 1).unwrap(), [1]);
    assert!(!doc.scope.contains("chats"));
}

#[test]
fn source_unavailable_files_do_not_create_bytes_or_allow_unsafe_entries() {
    let mut doc = Document::new("source");
    doc.push(Entity::new("asset", "absent", json!({"unavailable":true, "entry":"files/a"}))).unwrap();
    doc.validate().unwrap();
    assert_eq!(doc.read_asset("absent", 0, 1).unwrap_err().code, "entity.not_found");
    doc.apply(vec![replace("absent", b"restored")]).unwrap();
    assert_eq!(doc.get("asset", "absent").unwrap().data["unavailable"], false);
    for entry in ["../escape", "/absolute", "files/", "FILES/A"] {
        reject(&mut doc, vec![
            Edit::Put(Entity::new("asset", "other", json!({"entry":entry}))),
            replace("other", b"content"),
        ]);
    }
}

#[test]
fn related_memory_and_workspace_references_must_be_cleared_before_removal() {
    let mut doc = Document::new("source");
    for entity in [
        Entity::new("workspace", "w", json!({"name":"Workspace"})),
        Entity::new("skill", "s", json!({"name":"Skill"})),
        Entity::new("conversation", "c", json!({
            "title":"Chat", "extras":{"workspace.id":"w", "skills.ids":["s"]}
        })),
        Entity::new("memory_entry", "a", json!({"scope":"global", "content":"A"})),
        Entity::new("memory_entry", "b", json!({"scope":"global", "content":"B", "related_ids":["a"]})),
    ] {
        doc.push(entity).unwrap();
    }
    doc.validate().unwrap();
    for (kind, id) in [("workspace", "w"), ("skill", "s"), ("memory_entry", "a")] {
        reject(&mut doc, vec![remove(kind, id)]);
    }
    doc.apply(vec![
        remove("workspace", "w"), remove("skill", "s"), remove("memory_entry", "a"),
        Edit::Put(Entity::new("conversation", "c", json!({"title":"Chat", "extras":{}}))),
        Edit::Put(Entity::new("memory_entry", "b", json!({"scope":"global", "content":"B", "related_ids":[]}))),
    ]).unwrap();
    assert_eq!(doc.entities.len(), 2);
}

#[test]
fn one_commit_changes_body_picture_and_active_branch_without_rewriting_other_records() {
    let mut doc = tree();
    doc.add_asset("image", "images/i.png", Blob::from(vec![0])).unwrap();
    let untouched = Entity::new("extension", "source:future", json!({
        "source":"source", "key":"future", "native":{"opaque":[null, false, {"x":5}]}
    }));
    doc.push(untouched.clone()).unwrap();
    let mut answer = doc.get("message", &mid("a")).unwrap();
    answer.data["parts"] = json!([
        {"kind":"text", "text":"revised"},
        {"kind":"image", "asset_id":"image", "uri":"images/i.png"}
    ]);
    let mut revisions = group();
    revisions.data["selected_message_id"] = json!(answer.id);
    doc.apply(vec![
        Edit::Put(answer.clone()),
        replace("image", b"picture"),
        Edit::Put(conversation("a")),
        Edit::Put(revisions),
        remove("message", &mid("leaf")),
    ]).unwrap();
    doc.validate().unwrap();
    assert_eq!(doc.get("message", &mid("a")).unwrap(), answer);
    assert_eq!(doc.get("conversation", "c").unwrap().data["active_node_id"], mid("a"));
    assert_eq!(doc.read_asset("image", 0, 7).unwrap(), b"picture");
    assert_eq!(doc.get("asset", "image").unwrap().data["sha256"], doc.assets["image"].sha256().unwrap());
    assert!(doc.find("message", &mid("leaf")).is_none());
    assert_eq!(doc.get("extension", "source:future").unwrap(), untouched);
    assert_eq!(doc.dirty.len(), 5);
    reject(&mut doc, vec![
        replace("image", b"incorrect"),
        Edit::Put(message("c", "new", Some("leaf"), 3)),
    ]);
}
