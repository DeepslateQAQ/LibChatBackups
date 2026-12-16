use super::*;
use lcb_core::{scoped_id, Archive, Edit, Entity};
use std::path::Path;

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn historical(name: &str) -> Input {
    Input::Path(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/historical").join(name))
}

fn render(doc: &Document, legacy: bool) -> Members {
    let reg = registry();
    let mut opts = WriteOptions::new(FORMAT);
    opts.legacy = legacy;
    opts.strict = false;
    let plan = reg.prepare(doc,None,&opts).unwrap();
    Archive::new().unpack(&reg.render(&plan).unwrap()).unwrap()
}

fn parse(input: &Input) -> Document {
    registry().parse(input,&ParseOptions::default()).unwrap()
}

#[test]
fn historical_rooms_preserve_selection_and_domains() {
    let reg = registry();
    for version in 24..=34 {
        let input = historical(&format!("room{version}.zip"));
        let detection = reg.detect(&input).unwrap();
        assert_eq!(detection[0].schema_version,Some(version));
        let doc = parse(&input);
        assert_eq!(doc.native["schema_version"],version);
        assert!(doc.scope.contains("chats"));
        assert!(doc.scope.contains("settings"));
        assert_eq!(doc.of("conversation").count(),2);
        let selection: Vec<_> = doc.of("revision_group").map(|e|e.data["selected_message_id"].clone()).collect();
        let files = render(&doc,false);
        assert!(!files.contains_key("rikka_hub-wal"));
        let rebuilt = parse(&Input::Staged(files));
        assert_eq!(rebuilt.native["schema_version"],35);
        assert_eq!(rebuilt.of("message").count(),doc.of("message").count());
        for id in selection {
            assert!(rebuilt.of("revision_group").any(|g|g.data["selected_message_id"] == id));
        }
        for kind in ["translation_history", "favorite", "folder", "workspace", "media_creation_record", "gen_media"] {
            assert_eq!(rebuilt.of(kind).count(),doc.of(kind).count());
        }
        if version < 29 { assert_eq!(rebuilt.of("memory_consolidation").count(),2); }
        if version >= 28 { assert_eq!(rebuilt.of("memory_doc").count(),doc.of("memory_doc").count()); }
        if version >= 31 { assert_eq!(rebuilt.of("usage_record").count(),doc.of("usage_record").count()); }
    }
}

#[test]
fn empty_scope_is_not_missing_scope() {
    let settings = parse(&historical("rikkahub-settings.zip"));
    assert!(!settings.scope.contains("chats"));
    let files = render(&settings,false);
    assert!(files.contains_key(SETTINGS));
    assert!(!files.contains_key(DB));
    let blank = schema::create(35).unwrap().finish().unwrap();
    let db = parse(&Input::Staged(Members::from([(DB.to_owned(),blank)])));
    assert!(db.scope.contains("chats") && !db.scope.contains("settings"));
    let result = render(&db,false);
    assert!(result.contains_key(DB) && !result.contains_key(SETTINGS));
    assert_eq!(parse(&Input::Staged(result)).of("conversation").count(),0);
}

#[test]
fn reject_ambiguous_logs_and_empty_fingerprints() {
    let reg = registry();
    let bare = Input::Files(vec![(SETTINGS.into(),br#"{}"#.to_vec())]);
    assert_eq!(reg.detect(&bare).unwrap_err().code,"format.unknown");
    let mut files = historical("room24.zip").members().unwrap();
    for name in ["rikka_hub-wal","rikka_hub.db-wal"] { files.insert(name.into(),Blob::from(Vec::new())); }
    assert_eq!(reg.detect(&Input::Staged(files.clone())).unwrap_err().code,"input.conflict");
    files.remove(DB);
    files.remove("rikka_hub.db-wal");
    assert_eq!(reg.detect(&Input::Staged(files)).unwrap_err().code,"input.conflict");
}

#[test]
fn edits_rebuild_preview_fts_and_preserve_recursive_parts() {
    let db = schema::create(35).unwrap();
    let cid = room_id("conversation","topic");
    let node = room_id("node","slot");
    let mid = room_id("message","selected");
    let native = json!({"id":mid,"role":"assistant","createdAt":"2026-01-01T00:00:00.000001",
        "custom":{"nested":true},"translation":"old", "usage":{"promptTokens":1,"completionTokens":1},
        "parts":[{"type":"notice","title":"notice","text":"event"},
            {"type":"text","text":"OldText"},
            {"type":"tool","toolName":"fn","toolCallId":"test","input":"{}",
                "startedAt":"2026-01-01T01:00:00.123456789Z","finishedAt":"2026-01-01T01:00:01Z",
                "output":[{"type":"image","url":"file:///data/user/0/me.rerere.rikkahub/files/upload/pic.png"}]},
            {"type":"server_tool","toolCallId":"search1","toolName":"lookup","status":"completed",
                "input":[1.5,true],"output":{"items":[null,3],"key":"text"}}]});
    db.insert("ConversationEntity",&json!({"id":cid,"title":"test","create_at":0,"update_at":1,"nodes":"[]"})).unwrap();
    db.insert("message_node",&json!({"id":node,"conversation_id":cid,"node_index":0,"select_index":0,
        "messages":json!([native]).to_string()})).unwrap();
    let mut doc = parse(&Input::Staged(Members::from([(DB.to_owned(),db.finish().unwrap()),
        ("upload/pic.png".to_owned(),Blob::from(vec![0,1,2])),("media_creation/tmp.part".to_owned(),Blob::from(vec![3]))])));
    let mut msg = doc.find("message",&scoped_id(&cid,&mid)).unwrap().clone();
    assert_eq!(msg.data["parts"][2]["output"][0]["asset_id"],"upload/pic.png");
    msg.data["parts"][1]["text"] = "## **UpdatedText**\n [site](https://example.invalid)".into();
    msg.data.as_object_mut().unwrap().remove("translation");
    doc.apply(vec![Edit::Put(msg), Edit::ReplaceAsset{id:"upload/pic.png".into(),bytes:vec![4,5]}]).unwrap();
    let files = render(&doc,false);
    assert_eq!(files["upload/pic.png"].bytes().unwrap(),[4,5]);
    assert!(!files.contains_key("media_creation/tmp.part"));
    let out = Database::open(&files[DB],None).unwrap();
    let row = &out.query("SELECT preview,nodes FROM ConversationEntity",&[]).unwrap()[0];
    assert_eq!(row["preview"],"UpdatedText site");
    assert_eq!(row["nodes"],"[]");
    let rows = out.query("SELECT messages FROM message_node",&[]).unwrap();
    let msgs: Value = serde_json::from_str(rows[0]["messages"].as_str().unwrap()).unwrap();
    assert_eq!(msgs[0]["parts"][2],native["parts"][2]);
    assert_eq!(msgs[0]["parts"][3],native["parts"][3]);
    assert_eq!(msgs[0]["custom"],native["custom"]);
    assert_eq!(msgs[0]["createdAt"],native["createdAt"]);
    assert!(msgs[0].get("translation").is_none());
    let hits = out.query("SELECT f.message_id FROM message_fts f JOIN message_fts_rowid r ON f.rowid=r.fts_rowid WHERE f.text LIKE '%UpdatedText%'",&[]).unwrap();
    assert_eq!(hits,[json!({"message_id":mid})]);
    assert!(out.query("SELECT * FROM usage_record",&[]).unwrap().is_empty());
}

#[test]
fn historical_tool_arguments_keep_their_json_type() {
    let doc = Document::new(FORMAT);
    let raw = json!({"id":"m","role":"assistant","parts":[
        {"type":"tool_call","toolCallId":"a","toolName":"f","arguments":{"q":1}},
        {"type":"tool_result","toolCallId":"a","toolName":"f","arguments":"{\"q\":1}","content":true}
    ]});
    let data = messages::decode(raw.clone(), &doc).unwrap();
    let output = messages::encode(&data,"m",None).unwrap();
    assert_eq!(output["parts"],raw["parts"]);
}

#[test]
fn embedded_nodes_have_real_revision_groups_and_validate_selection() {
    let cid = room_id("conversation","old");
    let old = room_id("message","old");
    let latest = room_id("message","latest");
    for index in [0,2] {
        let db = schema::create(24).unwrap();
        let entries = json!([{"selectIndex":index,"messages":[
            {"id":old,"role":"assistant","parts":[{"type":"text","text":"chosen"}]},
            {"id":latest,"role":"assistant","parts":[{"type":"text","text":"hidden"}]}]}]);
        db.insert("ConversationEntity",&json!({"id":cid,"title":"test","nodes":entries.to_string(),"create_at":1,"update_at":1})).unwrap();
        let input = Input::Staged(Members::from([(DB.to_owned(),db.finish().unwrap())]));
        let parsed = registry().parse(&input,&ParseOptions::default());
        if index == 2 { assert!(parsed.is_err()); continue; }
        let out = render(&parsed.unwrap(),false);
        let decoded = parse(&Input::Staged(out));
        let conv = decoded.find("conversation",&cid).unwrap();
        assert_eq!(conv.data["active_node_id"],scoped_id(&cid,&old));
        assert_eq!(conv.data["preview"],"chosen");
    }
}

#[test]
fn independent_memory_workspace_and_legacy_downgrade() {
    let mut doc = Document::new(FORMAT);
    let owner = room_id("assistant","private");
    doc.push(Entity::new("memory_doc","mem",json!({"assistant_id":owner,"path":"/topics/alpha.md","content":"alpha","updated_ms":0}))).unwrap();
    doc.push(Entity::new("workspace",room_id("workspace","a"),json!({"kind":"ssh","name":"ssh","root":"test",
        "created_ms":0,"updated_ms":1,"shell_status":"DISABLED","ssh_config":{"host":"fixture.invalid"},"storage_mounts":[]}))).unwrap();
    let out = render(&doc,false);
    let modern = parse(&Input::Staged(out));
    assert_eq!(modern.of("memory_doc").next().unwrap().data["path"],"/topics/alpha.md");
    assert_eq!(modern.of("workspace").next().unwrap().data["ssh_config"]["host"],"fixture.invalid");
    assert_eq!(modern.of("conversation").count(),0);
    let legacy = parse(&Input::Staged(render(&modern,true)));
    assert_eq!(legacy.native["schema_version"],24);
    assert_eq!(legacy.of("memory").next().unwrap().data["content"],"alpha");
    assert!(legacy.of("workspace").next().unwrap().data["ssh_config"].is_null());
}

#[test]
fn empty_base_ledger_prevents_reconstructed_usage() {
    let reg = registry();
    let source = parse(&historical("room24.zip"));
    let blank = schema::create(35).unwrap().finish().unwrap();
    let base = parse(&Input::Staged(Members::from([(DB.to_owned(), blank)])));
    assert!(base.scope.contains("usage"));
    assert!(base.of("usage_record").next().is_none());

    let mut opts = WriteOptions::new(FORMAT);
    opts.strict = false;
    let standalone = reg.prepare(&source, None, &opts).unwrap();
    assert!(standalone.diagnostics.iter().any(|d| d.code == "usage_history_reconstructed"));

    let merged = reg.prepare(&source, Some(&base), &opts).unwrap();
    assert!(!merged.diagnostics.iter().any(|d| d.code == "usage_history_reconstructed"));
    let files = Archive::new().unpack(&reg.render(&merged).unwrap()).unwrap();
    let db = Database::open(&files[DB], None).unwrap();
    assert!(db.query("SELECT id FROM usage_record", &[]).unwrap().is_empty());
}
