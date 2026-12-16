use super::*;
use lcb_core::{linearize, scoped_id, Entity, Members, WriteOptions};
use serde_json::json;
use std::path::Path;

fn fixture(path: &str) -> Input {
    Input::Path(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(path))
}

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn json_input(value: Value) -> Input {
    Input::Bytes { name: "renamed.json".into(), bytes: serde_json::to_vec(&value).unwrap() }
}

fn parse(input: &Input) -> Result<Document, Error> {
    registry().parse(input, &ParseOptions::default())
}

fn local_path(doc: &Document, end: &str) -> Value {
    let mut result = Vec::new();
    let mut current = Some(end);
    while let Some(id) = current {
        let msg = doc.find("message", id).unwrap();
        result.push(msg.data["original_id"].clone());
        current = msg.data["parent_id"].as_str();
    }
    result.reverse();
    Value::Array(result)
}

fn check_message(entity: &Entity, expect: &Value) {
    let data = &entity.data;
    assert_eq!(data["original_id"], expect["id"]);
    for key in ["role", "recipient", "name"] {
        if expect.get(key).is_some() { assert_eq!(data[key], expect[key]); }
    }
    let parts = data["parts"].as_array().unwrap();
    if let Some(expected) = expect["parts"].as_array() {
        assert_eq!(parts.len(), expected.len());
        for (actual, expected) in parts.iter().zip(expected) {
            if let Some(text) = expected.get("text") { assert_eq!(&actual["text"], text); }
            if let Some(asset) = expected.get("asset") {
                assert_eq!(actual["kind"], "image");
                assert_eq!(&actual["asset_id"], asset);
                assert_eq!(actual["mime"], "image/png");
            }
        }
    }
    if expect.get("text").is_some() { assert_eq!(parts[0]["text"], expect["text"]); }
    if expect.get("code").is_some() {
        assert_eq!(parts[0]["text"], expect["code"]);
        assert_eq!(parts[0]["kind"], "tool");
        assert_eq!(parts[0]["name"], expect["recipient"]);
    }
    if expect.get("output").is_some() { assert_eq!(parts[0]["output"][0]["text"], expect["output"]); }
    if expect.get("citation_url").is_some() {
        assert_eq!(data["annotations"][0]["metadata"]["url"], expect["citation_url"]);
    }
    if let Some(fields) = expect["metadata"].as_object() {
        for (key, value) in fields { assert_eq!(&data["native"]["metadata"][key], value); }
    }
}

fn check_conversation(doc: &Document, expected: &Value) {
    let cid = expected["id"].as_str().unwrap();
    let conv = &doc.find("conversation", cid).unwrap().data;
    for key in ["title", "empty_node_ids", "archived", "starred"] {
        if expected.get(key).is_some() { assert_eq!(conv[key], expected[key]); }
    }
    if let Some(seconds) = expected["created_unix_seconds"].as_str() {
        assert_eq!(conv["created_raw"].to_string(), seconds);
    }
    if let Some(id) = expected["active_node_id"].as_str() {
        let scoped = scoped_id(cid, id);
        assert_eq!(conv["active_node_id"], scoped);
        assert_eq!(local_path(doc, &scoped), expected["active_path"]);
    }
    if expected.get("paths").is_some() {
        let mut messages: Vec<_> = doc.of("message").filter(|m| m.data["conversation_id"] == cid).collect();
        messages.sort_by_key(|m| m.data["position"].as_i64().unwrap());
        let paths: Vec<_> = messages.iter().filter(|m| !messages.iter().any(|other| other.data["parent_id"] == m.id))
            .map(|m| local_path(doc, &m.id)).collect();
        assert_eq!(Value::Array(paths), expected["paths"]);
    }
    for msg in expected["messages"].as_array().into_iter().flatten() {
        check_message(doc.find("message", &scoped_id(cid, msg["id"].as_str().unwrap())).unwrap(), msg);
    }
}

fn check_asset(doc: &Document, expected: &Value) {
    let id = expected["id"].as_str().unwrap();
    let asset = &doc.find("asset", id).unwrap().data;
    for key in ["size", "sha256", "name", "generation_id", "conversation_id", "origination_message_id"] {
        if expected.get(key).is_some() { assert_eq!(asset[key], expected[key], "{id}: {key}"); }
    }
    if let Some(member) = expected.get("member") { assert_eq!(&asset["entry"], member); }
    if let Some(mid) = expected["message_id"].as_str() {
        let scoped = scoped_id(asset["conversation_id"].as_str().unwrap(), mid);
        assert_eq!(asset["message_id"], scoped);
        let parts = doc.find("message", &scoped).unwrap().data["parts"].as_array().unwrap();
        assert_eq!(parts.iter().filter(|part| part["asset_id"] == id).count(), 1);
    }
    assert_eq!(doc.assets[id].sha256().unwrap(), expected["sha256"]);
    assert_eq!(doc.read_asset(id, 2, 4).unwrap(), doc.assets[id].bytes().unwrap()[2..6]);
}

#[test]
fn cloud_observations() {
    let spec: Value = serde_json::from_str(include_str!("../../../tests/conformance/cloud.json")).unwrap();
    let registry = registry();
    let mut covered = 0;
    for case in spec["cases"].as_array().unwrap() {
        let expected = &case["expect"];
        if expected["format"] != ID { continue }
        let options = case.get("parse_options").map(|v| serde_json::from_value(v.clone()).unwrap()).unwrap_or_default();
        let input = fixture(case["input"].as_str().unwrap());
        let doc = registry.parse(&input, &options).unwrap_or_else(|e| panic!("{}: {e}", case["id"]));
        covered += 1;
        assert_eq!(doc.format, ID);
        assert!(doc.scope.contains("chats"));
        assert_eq!(json!(doc.of("conversation").map(|e| &e.id).collect::<Vec<_>>()), expected["conversation_ids"]);
        assert_eq!(doc.of("message").count() as u64, expected["message_count"].as_u64().unwrap());
        if let Some(n) = expected["asset_count"].as_u64() { assert_eq!(doc.of("asset").count() as u64, n); }
        for code in expected["diagnostics_include"].as_array().into_iter().flatten() {
            assert!(doc.diagnostics.iter().any(|d| code == &d.code));
        }
        for conv in expected["conversations"].as_array().into_iter().flatten() { check_conversation(&doc, conv); }
        for asset in expected["assets"].as_array().into_iter().flatten() { check_asset(&doc, asset); }
        for share in expected["shares"].as_array().into_iter().flatten() {
            let record = &doc.find("share", share["id"].as_str().unwrap()).unwrap().data;
            for (key, value) in share.as_object().unwrap() {
                if key != "id" { assert_eq!(&record[key], value); }
            }
        }
        if let Some(settings) = expected["settings"].as_object() {
            for (key, value) in settings {
                assert_eq!(&doc.find("preference", key).unwrap().data["value"], value);
            }
        }
        if let Some(counts) = expected.get("out_of_scope_counts") {
            assert_eq!(&doc.native["out_of_scope_counts"], counts);
            let all = json!([doc.native, doc.entities, doc.diagnostics]).to_string();
            for canary in expected["forbidden_values"].as_array().unwrap() {
                assert!(!all.contains(canary.as_str().unwrap()));
            }
        }
        let error = registry.prepare(&doc, None, &WriteOptions::new(ID)).err().unwrap();
        assert_eq!(error.code, spec["write_error_code"]);
    }
    assert!(covered >= 6);
}

#[test]
fn graph_and_raw_precision_survive_the_portable_view() {
    let mut doc = parse(&fixture("chatgpt-parts")).unwrap();
    let conv = &doc.find("conversation", "gpt-trail").unwrap().data;
    assert_eq!(conv["created_us"], 1_767_225_600_123_456_i64);
    assert_eq!(conv["created_ms"], 1_767_225_600_123_i64);
    assert_eq!(conv["native"]["mapping"]["trail-q"]["children"], json!(["river-answer", "ridge-answer"]));
    assert_eq!(conv["native"]["mapping"]["trail-root"]["message"], Value::Null);
    let question = doc.find("message", &scoped_id("gpt-trail", "trail-q")).unwrap();
    assert!(question.data["parent_id"].is_null());
    assert_eq!(question.data["native"]["content"]["parts"][1]["asset_pointer"], "sediment://file_ae1201");
    linearize(&mut doc).unwrap();
    assert_eq!(doc.of("conversation").count(), 3);
    assert_eq!(doc.assets.len(), 2);
    let ends: Vec<_> = doc.of("conversation").map(|conv| {
        let active = doc.find("message", conv.data["active_node_id"].as_str().unwrap()).unwrap();
        active.data["parts"][0]["text"].as_str().unwrap()
    }).collect();
    assert_eq!(ends, ["At the summit.", "At the ferry.", "蓝色。"]);
}

#[test]
fn reject_unrelated_content_and_corrupt_inputs_even_when_forced() {
    let options = ParseOptions { format: Some(ID.into()), ..Default::default() };
    for other in ["deepseek/conversations.json", "deepseek/v3.zip", "claude/combined.zip", "xai/asset-prefix.zip",
                  "invalid/unknown/conversations.json", "invalid/unknown/manifest.json", "invalid/unknown-wrapper.zip"] {
        let input = fixture(&format!("cloud/{other}"));
        assert!(!ChatGpt.detect(&input.stage().unwrap()).unwrap().matched, "{other}");
        assert!(ChatGpt.parse(&input.stage().unwrap(), &options).is_err());
    }
    for (name, code) in [("chatgpt-cycle.json", "input.conflict"), ("shard-gap.zip", "input.missing_part"),
                         ("batches", "input.ambiguous_set"), ("overlapping-fingerprints.json", "format.ambiguous")] {
        let err = registry().parse(&fixture(&format!("cloud/invalid/{name}")), &options).unwrap_err();
        assert_eq!(err.code, code, "{name}");
    }
    let input = json_input(json!([]));
    let hit = &registry().detect(&input).unwrap()[0];
    assert!(hit.shared && hit.container == "empty");
    assert_eq!(parse(&input).unwrap_err().code, "format.ambiguous");
    assert!(registry().parse(&input, &options).unwrap().scope.contains("chats"));
}

fn one(id: &str) -> Value {
    json!({"id":id,"current_node":"root", "mapping":{
        "root":{"children":["empty"], "message":{"id":"m", "author":{"role":"system"},
            "create_time":0,"content":{"content_type":"text","parts":["first"]}}},
        "empty":{"parent":"root","children":["leaf"],"message":null},
        "leaf":{"parent":"empty", "message":{"id":"reply","author":{"role":"assistant"},
            "content":{"content_type":"reasoning_recap", "content":"Answer briefly."}}}
    }})
}

#[test]
fn scoped_message_ids_prefix_selection_and_unknown_parts() {
    let mut other = one("b");
    other["current_node"] = Value::Null;
    other["mapping"]["leaf"]["message"]["content"] = json!({"content_type":"new_type","future":{"keep":true}});
    let doc = parse(&json_input(json!([one("a"), other]))).unwrap();
    assert_eq!(doc.find("conversation", "a").unwrap().data["active_node_id"], scoped_id("a", "m"));
    assert!(doc.find("conversation", "b").unwrap().data["active_node_id"].is_null());
    for cid in ["a", "b"] {
        let reply = doc.find("message", &scoped_id(cid, "reply")).unwrap();
        assert_eq!(reply.data["parent_id"], scoped_id(cid, "m"));
        assert_eq!(reply.data["parts"][0]["kind"], if cid == "a" { "reasoning" } else { "raw" });
        let system = doc.find("message", &scoped_id(cid, "m")).unwrap();
        assert_eq!(system.data["role"], "system");
        assert_eq!(system.data["created_us"], 0);
        assert!(system.data.get("updated_ms").is_none());
    }
    assert_eq!(doc.find("message", &scoped_id("b", "reply")).unwrap().data["native"]["content"]["future"]["keep"], true);
}

fn volume(name: &str, row: Value) -> Vec<u8> {
    let files = Members::from([(name.into(), Blob::from(serde_json::to_vec(&json!([row])).unwrap()))]);
    lcb_storage::pack(&files, &[]).unwrap().bytes().unwrap()
}

#[test]
fn volumes_have_distinct_namespaces_and_require_exact_duplicates() {
    let input = |row: Value, part: u64| Input::Files(vec![
        (format!("bundle/Conversations__sample-chatgpt-1-part-{part}.zip"), volume("conversations.json", row)),
        ("bundle/Conversations__sample-chatgpt-1-part-1.zip".into(), volume("conversations.json", one("a"))),
        ("bundle/other.zip".into(), b"not an archive".to_vec()),
    ]);
    let doc = parse(&input(one("b"), 2)).unwrap();
    assert_eq!(doc.of("conversation").map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    let same = parse(&input(one("a"), 2)).unwrap();
    assert_eq!(same.of("message").count(), 2);
    assert_eq!(same.of("conversation").next().unwrap().data["additional_sources"][0]["index"], 0);
    let mut different = one("a");
    different["mapping"]["root"]["message"]["content"]["parts"][0] = "other".into();
    assert_eq!(parse(&input(different, 2)).unwrap_err().code, "input.conflict");
    assert_eq!(parse(&input(one("b"), 3)).unwrap_err().code, "input.missing_part");
}

#[test]
fn local_file_types_and_absent_metadata_do_not_fabricate_payloads() {
    let mut row = one("a");
    row["mapping"]["leaf"]["message"]["content"] = json!({"content_type":"multimodal_text", "parts":[
        {"content_type":"audio_asset_pointer", "asset_pointer":"sediment://file_voice"},
        {"content_type":"audio_transcription", "text":"Listen"},
        {"content_type":"image_asset_pointer", "asset_pointer":"file-service://file-pic", "size_bytes":20}
    ]});
    row["mapping"]["leaf"]["message"]["metadata"] = json!({"attachments":[{"id":"file-doc","name":"document.pdf","mime_type":"application/pdf"}]});
    let input = Input::Files(vec![
        ("t/conversations.json".into(), serde_json::to_vec(&json!([row])).unwrap()),
        ("t/file_voice.dat".into(), b"voice".to_vec()),
        ("t/file-doc-document.pdf".into(), b"%PDF-document".to_vec()),
        ("t/future_records.json".into(), br#"[{"task":"one"}]"#.to_vec()),
        ("sibling/file-pic.dat".into(), b"unrelated".to_vec()),
    ]);
    let doc = parse(&input).unwrap();
    let msg = doc.find("message", &scoped_id("a", "reply")).unwrap();
    assert_eq!(msg.data["parts"][0]["kind"], "audio");
    assert_eq!(msg.data["parts"][1]["text"], "Listen");
    assert_eq!(msg.data["parts"][2]["unavailable"], true);
    assert_eq!(msg.data["parts"][3]["mime"], "application/pdf");
    assert_eq!(doc.find("asset", "file-pic").unwrap().data["size"], 20);
    assert!(doc.read_asset("file-pic", 0, 1).is_err());
    assert_eq!(doc.of("extension").next().unwrap().data["payload"]["task"], "one");
    assert!(doc.diagnostics.iter().any(|d| d.code == "source_file_missing"));
}

fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
    let files: Members = members.iter()
        .map(|(name, bytes)| ((*name).into(), Blob::from(bytes.to_vec()))).collect();
    lcb_storage::pack(&files, &[]).unwrap().bytes().unwrap()
}

#[test]
fn attachment_volumes_bind_only_to_their_declared_conversation_batch() {
    let flat = Input::Files(vec![
        ("export/conversations.json".into(), serde_json::to_vec(&json!([one("a")])).unwrap()),
        ("export/Files__unrelated-chatgpt-1-part-1.zip".into(), archive(&[("file-orphan.png", b"image")])),
    ]);
    let doc = parse(&flat).unwrap();
    assert_eq!(doc.of("conversation").map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a"]);
    assert_eq!(doc.of("asset").count(), 0);
    assert!(doc.assets.is_empty());

    let paired = Input::Files(vec![
        ("export/Conversations__same-chatgpt-1-part-1.zip".into(), volume("conversations.json", one("a"))),
        ("export/Files__same-chatgpt-1-part-1.zip".into(), archive(&[("file-pair.png", b"image")])),
    ]);
    let doc = parse(&paired).unwrap();
    let asset = doc.find("asset", "file-pair").unwrap();
    assert_eq!(asset.data["entry"], "file-pair.png");
    assert_eq!(doc.read_asset("file-pair", 0, 5).unwrap(), b"image");
}

#[test]
fn manifest_volumes_must_exist_inside_their_own_export() {
    let manifest = serde_json::to_vec(&json!({
        "version": "1.0",
        "data_files": [{"category": "conversations", "filename": "Conversations__alpha-chatgpt-1-part-2.zip"}]
    })).unwrap();
    let payload = archive(&[("Conversations__alpha-chatgpt-1-part-2.zip", &archive(&[]))]);
    let input = Input::Files(vec![
        ("x/Conversations__alpha-chatgpt-1-part-1.zip".into(), volume("conversations.json", one("a"))),
        ("x/Files__alpha-chatgpt-1-part-1.zip".into(), payload),
        ("x/export_manifest.json".into(), manifest),
        ("other/Conversations__alpha-chatgpt-1-part-2.zip".into(), archive(&[])),
    ]);
    let error = parse(&input).unwrap_err();
    assert_eq!(error.code, "input.missing_part");
}

#[test]
fn ambiguous_sets_name_their_relative_entries() {
    let input = Input::Files(vec![
        ("north/conversations.json".into(), serde_json::to_vec(&json!([one("a")])).unwrap()),
        ("south/conversations.json".into(), serde_json::to_vec(&json!([one("b")])).unwrap()),
    ]);
    let error = parse(&input).unwrap_err();
    assert_eq!(error.code, "input.ambiguous_set");
    let mut details: Vec<&str> = error.diagnostics.iter()
        .filter(|diagnostic| diagnostic.code == "input.candidate")
        .map(|diagnostic| diagnostic.detail.as_str()).collect();
    details.sort();
    assert_eq!(details, ["north/conversations.json", "south/conversations.json"]);
    assert!(error.diagnostics.iter().any(|diagnostic| {
        diagnostic.path.as_deref() == Some("volume/north/conversations.json/entry")
    }));
}

#[test]
fn unrecognized_attachment_members_keep_their_bytes_and_provenance() {
    let input = Input::Files(vec![
        ("t/conversations.json".into(), serde_json::to_vec(&json!([one("a")])).unwrap()),
        ("t/attachments/mystery.bin".into(), b"\x00\x01mystery".to_vec()),
    ]);
    let doc = parse(&input).unwrap();
    assert!(doc.diagnostics.iter().any(|diagnostic| diagnostic.code == "unknown_member"));
    let asset = doc.of("asset").next().unwrap();
    assert_eq!(asset.data["entry"], "attachments/mystery.bin");
    assert_eq!(asset.data["source_member"], "t/attachments/mystery.bin");
    assert_eq!(asset.data["name"], "mystery.bin");
    assert_eq!(asset.data["size"], 9);
    assert_eq!(asset.data["native"]["unknown_member"], true);
    assert_eq!(doc.read_asset(&asset.id, 0, 9).unwrap(), b"\x00\x01mystery");
}

#[test]
fn fractional_timestamp_lexemes_survive_into_created_raw() {
    let raw = br#"[{"id":"precise","current_node":"root","create_time":1767225600.123456789,
        "update_time":-1.999999,"mapping":{"root":{"message":{"id":"q",
        "author":{"role":"user"},"create_time":1767225600.987654321,
        "content":{"content_type":"text","parts":["hello"]}}}}}]"#;
    let input = Input::Bytes { name: "conversations.json".into(), bytes: raw.to_vec() };
    let doc = parse(&input).unwrap();
    let conversation = &doc.find("conversation", "precise").unwrap().data;
    assert_eq!(conversation["created_raw"].to_string(), "1767225600.123456789");
    assert_eq!(conversation["created_us"], 1_767_225_600_123_456_i64);
    assert_eq!(conversation["updated_raw"].to_string(), "-1.999999");
    assert_eq!(conversation["updated_us"], -1_999_999_i64);
    let message = &doc.find("message", &scoped_id("precise", "q")).unwrap().data;
    assert_eq!(message["created_raw"].to_string(), "1767225600.987654321");
    assert_eq!(message["created_us"], 1_767_225_600_987_654_i64);
}

#[test]
fn fractional_library_timestamp_lexemes_are_preserved() {
    let library = br#"[{"id":"lib-1","file_id":"file-lib","file_name":"table.txt",
        "created_at":1767225600.123456789}]"#;
    let input = Input::Files(vec![
        ("t/conversations.json".into(), serde_json::to_vec(&json!([one("a")])).unwrap()),
        ("t/library_files.json".into(), library.to_vec()),
    ]);
    let doc = parse(&input).unwrap();
    let asset = &doc.find("asset", "file-lib").unwrap().data;
    assert_eq!(asset["created_raw"].to_string(), "1767225600.123456789");
    assert_eq!(asset["name"], "table.txt");
}

#[test]
fn uploaded_json_and_zip_remain_readable_as_attachments() {
    let mut row = one("a");
    row["mapping"]["root"]["message"]["metadata"] = json!({"attachments":[
        {"id":"file-data", "name":"sample.json"}, {"id":"file-pack", "name":"export.zip"}
    ]});
    let payload = archive(&[("inside.txt", b"payload")]);
    let input = Input::Files(vec![
        ("conversations.json".into(), serde_json::to_vec(&json!([row])).unwrap()),
        ("files/file-data-sample.json".into(), b"[1,2]".to_vec()),
        ("attachments/file-pack-export.zip".into(), payload.clone()),
        ("files/profile.json".into(), b"{}".to_vec()),
    ]);
    let doc = parse(&input).unwrap();
    assert_eq!(doc.read_asset("file-data", 0, 5).unwrap(), b"[1,2]");
    assert_eq!(doc.read_asset("file-pack", 0, payload.len()).unwrap(), payload);
    let profile = doc.of("asset").find(|asset| asset.data["entry"] == "files/profile.json").unwrap();
    assert_eq!(doc.read_asset(&profile.id, 0, 2).unwrap(), b"{}");
    assert!(doc.of("extension").next().is_none());
}

#[test]
fn library_message_origin_must_be_unique_without_a_thread() {
    let mut first = one("a");
    first["mapping"]["leaf"]["message"]["id"] = "unique".into();
    let library = json!([
        {"file_id":"file-report", "origination_message_id":"unique", "library_artifact_type":"report"},
        {"file_id":"file-ambiguous", "origination_message_id":"m", "library_artifact_type":"report"}
    ]);
    let doc = parse(&Input::Files(vec![
        ("conversations.json".into(), serde_json::to_vec(&json!([first, one("b")])).unwrap()),
        ("library_files.json".into(), serde_json::to_vec(&library).unwrap()),
    ])).unwrap();
    let mid = scoped_id("a", "unique");
    assert_eq!(doc.find("artifact", "file-report").unwrap().data["message_id"], mid);
    assert_eq!(doc.find("message", &mid).unwrap().data["parts"][1]["asset_id"], "file-report");
    assert!(doc.find("artifact", "file-ambiguous").unwrap().data["message_id"].is_null());
}

#[test]
fn flat_content_survives_empty_and_null_part_lists() {
    let mut row = one("a");
    row["mapping"]["root"]["message"]["content"] = json!({"content_type":"text", "parts":null, "text":"answer"});
    let reply = &mut row["mapping"]["leaf"]["message"];
    reply["recipient"] = "python".into();
    reply["content"] = json!({"content_type":"code", "parts":[], "text":"print(123)"});
    let doc = parse(&json_input(json!([row]))).unwrap();
    assert_eq!(doc.find("message", &scoped_id("a", "m")).unwrap().data["parts"][0]["text"], "answer");
    let part = &doc.find("message", &scoped_id("a", "reply")).unwrap().data["parts"][0];
    assert_eq!(part["kind"], "tool");
    assert_eq!(part["text"], "print(123)");
}

#[test]
fn duplicate_volume_cannot_drop_a_message_from_an_existing_node() {
    let mut changed = one("a");
    changed["mapping"]["leaf"].as_object_mut().unwrap().remove("message");
    let input = Input::Files(vec![
        ("Conversations__sample-chatgpt-1-part-1.zip".into(), volume("conversations.json", one("a"))),
        ("Conversations__sample-chatgpt-1-part-2.zip".into(), volume("conversations.json", changed)),
    ]);
    assert_eq!(parse(&input).unwrap_err().code, "input.conflict");
}
