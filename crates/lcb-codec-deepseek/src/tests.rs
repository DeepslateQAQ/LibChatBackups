use super::*;
use lcb_core::{scoped_id, Blob, Members, Output, Severity, WriteOptions};
use lcb_storage::pack;
use serde_json::{json, Value};
use std::path::Path;

const STAMP: &str = "2026-01-02T01:02:03.456789Z";

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn fixture(path: &str) -> Input {
    Input::Path(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(path))
}

fn parse(input: &Input) -> Result<Document, Error> {
    registry().parse(input, &ParseOptions::default())
}

fn forced() -> ParseOptions {
    ParseOptions { format: Some(ID.into()), ..Default::default() }
}

fn array_bytes(row: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!([row])).unwrap()
}

fn v3_message(id: u64, parent: Option<u64>, role: &str, fragments: Value, usage: u64) -> Value {
    json!({
        "id": id,
        "parent_id": parent,
        "role": role,
        "status": "FINISHED",
        "thinking_enabled": false,
        "search_enabled": false,
        "accumulated_token_usage": usage,
        "inserted_at": STAMP,
        "fragments": fragments
    })
}

fn request(text: &str) -> Value {
    json!({"type": "REQUEST", "content": text})
}

fn file_ref(id: &str, name: &str, size: u64, export_path: Value, is_image: bool) -> Value {
    json!({
        "id": id,
        "file_name": name,
        "file_size": size,
        "export_path": export_path,
        "is_image": is_image
    })
}

fn v3_members(id: &str, title: &str, messages: Value) -> Vec<(String, Vec<u8>)> {
    let count = messages.as_array().map_or(0, |items| items.len());
    let current = messages
        .as_array()
        .and_then(|items| items.last())
        .map(|message| message["id"].clone())
        .unwrap_or(Value::Null);
    let index = json!([{
        "id": id,
        "title": title,
        "pinned": false,
        "inserted_at": STAMP,
        "updated_at": STAMP,
        "message_count": count
    }]);
    let session = json!({
        "id": id,
        "title": title,
        "pinned": false,
        "inserted_at": STAMP,
        "updated_at": STAMP,
        "current_message_id": current,
        "messages": messages
    });
    vec![
        ("manifest.json".into(), serde_json::to_vec(&json!({"export_format_version": 3})).unwrap()),
        ("chat_session_index.json".into(), serde_json::to_vec(&index).unwrap()),
        (format!("chat_sessions/{id}.json"), serde_json::to_vec(&session).unwrap()),
    ]
}

fn v3_input(id: &str, title: &str, messages: Value) -> Input {
    Input::Files(v3_members(id, title, messages))
}

fn packed(files: Vec<(String, Vec<u8>)>) -> Blob {
    let members: Members = files.into_iter().map(|(name, bytes)| (name, Blob::from(bytes))).collect();
    pack(&members, &[]).unwrap()
}

fn legacy_row(id: &str, text: &str, stamp: &str) -> Value {
    json!({
        "id": id,
        "inserted_at": stamp,
        "mapping": {
            "root": {"id": "root", "parent": null, "children": ["1"], "message": null},
            "1": {"id": "1", "parent": "root", "children": [], "message": {
                "fragments": [{"type": "REQUEST", "content": text}]
            }}
        }
    })
}

fn legacy_graph_row(id: &str, current: Value) -> Value {
    json!({
        "id": id,
        "title": "Branches",
        "inserted_at": STAMP,
        "current_node": current,
        "mapping": {
            "root": {"id": "root", "parent": null, "children": ["q"], "message": null},
            "q": {"id": "q", "parent": "root", "children": ["a1", "a2"], "message": {
                "inserted_at": STAMP,
                "fragments": [{"type": "REQUEST", "content": "choose"}]
            }},
            "a1": {"id": "a1", "parent": "q", "children": [], "message": {
                "inserted_at": STAMP,
                "fragments": [
                    {"type": "THINK", "content": "one"},
                    {"type": "RESPONSE", "content": "first"}
                ]
            }},
            "a2": {"id": "a2", "parent": "q", "children": ["u2"], "message": {
                "inserted_at": STAMP,
                "fragments": [{"type": "RESPONSE", "content": "second"}]
            }},
            "u2": {"id": "u2", "parent": "a2", "children": [], "message": {
                "inserted_at": STAMP,
                "fragments": [{"type": "REQUEST", "content": "follow"}]
            }}
        }
    })
}

fn legacy_file_row() -> Value {
    json!({
        "id": "legacy-files",
        "title": "Legacy files",
        "inserted_at": "2025-11-07T10:00:03.000456+05:30",
        "mapping": {
            "root": {"id": "root", "parent": null, "children": ["1"], "message": null},
            "1": {"id": "1", "parent": "root", "children": ["2"], "message": {
                "inserted_at": "2025-11-07T10:00:04.000000+05:30",
                "model": "deepseek-chat",
                "files": [{
                    "id": "note",
                    "file_name": "note.txt",
                    "file_size": 5,
                    "export_path": "files/note.txt",
                    "is_image": false
                }],
                "fragments": [{"type": "REQUEST", "content": "read the note"}]
            }},
            "2": {"id": "2", "parent": "1", "children": [], "message": {
                "inserted_at": "2025-11-07T10:00:05.000000+05:30",
                "files": [],
                "fragments": [{"type": "RESPONSE", "content": "done"}]
            }}
        }
    })
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().unwrap().iter()
        .map(|item| match item {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect()
}

fn local_path(doc: &Document, end: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = Some(end.to_owned());
    while let Some(id) = current {
        let entity = doc.find("message", &id).unwrap_or_else(|| panic!("missing message {id}"));
        let original = match &entity.data["original_id"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        result.push(original);
        current = entity.data["parent_id"].as_str().map(str::to_owned);
    }
    result.reverse();
    result
}

#[test]
fn registration_is_import_only_and_unique() {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    assert_eq!(registry.register(Box::new(DeepSeek)).unwrap_err().code, "format.duplicate");
    let formats = registry.formats();
    assert_eq!(formats.len(), 1);
    let format = &formats[0];
    assert_eq!(format.id, ID);
    assert!(format.capabilities.read);
    assert!(!format.capabilities.write);
    assert!(!format.capabilities.legacy);
    assert!(format.capabilities.encryption.is_empty());
    assert_eq!(format.capabilities.versions, vec!["legacy".to_string(), "3".to_string()]);
    assert_eq!(format.capabilities.containers, vec![
        "json".to_string(), "archive".to_string(), "shards".to_string(), "empty".to_string()
    ]);
    assert_eq!(format.capabilities.entities, vec![
        "conversation".to_string(), "message".to_string(), "asset".to_string(), "extension".to_string()
    ]);
}

#[test]
fn cloud_observations() {
    let spec: Value = serde_json::from_str(include_str!("../../../tests/conformance/cloud.json")).unwrap();
    let mut covered = 0;
    for case in spec["cases"].as_array().unwrap() {
        let expected = &case["expect"];
        if expected["format"] != ID {
            continue;
        }
        let input = fixture(case["input"].as_str().unwrap());
        let hits = registry().detect(&input).unwrap_or_else(|error| panic!("{}: {error}", case["id"]));
        assert_eq!(hits.len(), 1, "{}", case["id"]);
        assert_eq!(hits[0].id, ID);
        let options = case.get("parse_options")
            .map(|value| serde_json::from_value::<ParseOptions>(value.clone()).unwrap())
            .unwrap_or_default();
        assert_eq!(hits[0].shared, case["id"] == "empty-as-deepseek", "{}", case["id"]);
        if let Some(version) = expected.get("format_version") {
            assert_eq!(hits[0].format_version, Some(version.as_u64().unwrap() as u32), "{}", case["id"]);
        }
        let doc = registry().parse(&input, &options)
            .unwrap_or_else(|error| panic!("{}: {error}", case["id"]));
        covered += 1;
        assert_eq!(doc.format, ID);
        assert!(doc.scope.contains("chats"));
        assert_eq!(
            json!(doc.of("conversation").map(|entity| &entity.id).collect::<Vec<_>>()),
            expected["conversation_ids"],
            "{}",
            case["id"]
        );
        assert_eq!(doc.of("message").count() as u64, expected["message_count"].as_u64().unwrap());
        if let Some(version) = expected.get("format_version") {
            assert_eq!(&doc.native["format_version"], version);
        }
        for code in expected["diagnostics_include"].as_array().into_iter().flatten() {
            assert!(doc.diagnostics.iter().any(|item| &item.code == code.as_str().unwrap()), "{}: {code}", case["id"]);
        }
        if let Some(wanted) = expected["missing_asset_count"].as_u64() {
            let diagnostic = doc.diagnostics.iter().find(|item| item.code == "source_file_missing").unwrap();
            assert_eq!(diagnostic.count as u64, wanted, "{}", case["id"]);
        }
        for conversation in expected["conversations"].as_array().into_iter().flatten() {
            check_conversation(&doc, conversation);
        }
        let fallback = expected["conversations"].as_array()
            .and_then(|items| items.first())
            .and_then(|item| item["id"].as_str())
            .unwrap_or("");
        for asset in expected["assets"].as_array().into_iter().flatten() {
            check_asset(&doc, asset, fallback);
        }
    }
    assert!(covered >= 3);
}

fn check_conversation(doc: &Document, expected: &Value) {
    let cid = expected["id"].as_str().unwrap();
    let conversation = &doc.find("conversation", cid).unwrap_or_else(|| panic!("missing conversation {cid}")).data;
    if let Some(title) = expected.get("title") {
        assert_eq!(&conversation["title"], title, "{cid} title");
    }
    if let Some(pinned) = expected.get("pinned") {
        assert_eq!(&conversation["is_pinned"], pinned, "{cid} pinned");
    }
    if let Some(empty) = expected.get("empty_node_ids") {
        assert_eq!(&conversation["empty_node_ids"], empty, "{cid} empty nodes");
    }
    if let Some(active) = expected.get("active_node_id") {
        if active.is_null() {
            assert!(conversation["active_node_id"].is_null(), "{cid} active");
        } else {
            let original = active.as_str().map(str::to_owned).unwrap_or_else(|| active.to_string());
            let scoped = scoped_id(cid, &original);
            assert_eq!(conversation["active_node_id"].as_str(), Some(scoped.as_str()), "{cid} active");
            if let Some(path) = expected.get("active_path") {
                assert_eq!(json!(local_path(doc, &scoped)), json!(strings(path)), "{cid} active path");
            }
        }
    }
    if let Some(paths) = expected.get("paths") {
        let mut messages: Vec<_> = doc.of("message")
            .filter(|message| message.data["conversation_id"].as_str() == Some(cid))
            .collect();
        messages.sort_by_key(|message| message.data["position"].as_u64().unwrap_or(0));
        let mut actual: Vec<Vec<String>> = messages.iter()
            .filter(|message| !messages.iter().any(|other| other.data["parent_id"].as_str() == Some(message.id.as_str())))
            .map(|message| local_path(doc, &message.id))
            .collect();
        let mut wanted: Vec<Vec<String>> = paths.as_array().unwrap().iter().map(strings).collect();
        actual.sort();
        wanted.sort();
        assert_eq!(actual, wanted, "{cid} paths");
    }
    for message in expected["messages"].as_array().into_iter().flatten() {
        check_message(doc, cid, message);
    }
}

fn tool_part<'a>(parts: &'a [Value], name: &str) -> &'a Value {
    parts.iter().find(|part| part["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing tool {name}"))
}

fn check_message(doc: &Document, cid: &str, expected: &Value) {
    let original = match &expected["id"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mid = scoped_id(cid, &original);
    let entity = doc.find("message", &mid).unwrap_or_else(|| panic!("missing message {mid}"));
    let data = &entity.data;
    assert_eq!(&data["role"], &expected["role"], "{mid} role");
    if let Some(created) = expected.get("created_at") {
        assert_eq!(&data["created_raw"], created, "{mid} created");
    }
    if let Some(model) = expected.get("model") {
        assert_eq!(&data["model_id"], model, "{mid} model");
    }
    if let Some(status) = expected.get("status") {
        assert_eq!(&data["status"], status, "{mid} status");
    }
    if let Some(usage) = expected.get("accumulated_token_usage") {
        assert_eq!(&data["accumulated_token_usage"], usage, "{mid} usage");
    }
    if let Some(flag) = expected.get("thinking_enabled") {
        assert_eq!(&data["thinking_enabled"], flag, "{mid} thinking");
    }
    if let Some(flag) = expected.get("search_enabled") {
        assert_eq!(&data["search_enabled"], flag, "{mid} search");
    }
    let parts = data["parts"].as_array().unwrap_or_else(|| panic!("missing parts {mid}"));
    if let Some(types) = expected.get("fragment_types") {
        assert_eq!(&data["fragment_types"], types, "{mid} fragment types");
    }
    if let Some(wanted) = expected.get("parts").and_then(Value::as_array) {
        for (part, expect) in parts.iter().zip(wanted) {
            if let Some(reasoning) = expect.get("reasoning") {
                assert_eq!(part["kind"], "reasoning", "{mid} reasoning kind");
                assert_eq!(&part["text"], reasoning, "{mid} reasoning");
            }
            if let Some(text) = expect.get("text") {
                assert_eq!(part["kind"], "text", "{mid} text kind");
                assert_eq!(&part["text"], text, "{mid} text");
            }
        }
    }
    if let Some(ratio) = expected.get("partial_file_ratio") {
        assert!(
            parts.iter().any(|part| part["notice_type"] == "PARTIAL_FILE_READ" && part.get("ratio") == Some(ratio)),
            "{mid} partial ratio"
        );
    }
    if let Some(reasoning) = expected.get("reasoning") {
        let part = parts.iter().find(|part| part["kind"] == "reasoning").unwrap();
        assert_eq!(&part["text"], reasoning, "{mid} reasoning");
    }
    if let Some(elapsed) = expected.get("elapsed_secs") {
        let part = parts.iter().find(|part| part["kind"] == "reasoning").unwrap();
        assert_eq!(&part["elapsed_secs"], elapsed, "{mid} elapsed");
    }
    if let Some(text) = expected.get("text") {
        if text.is_null() {
            assert!(parts.iter().all(|part| part["kind"] != "text"), "{mid} unexpected text");
        } else {
            let part = parts.iter().find(|part| part["kind"] == "text").unwrap();
            assert_eq!(&part["text"], text, "{mid} text");
        }
    }
    if let Some(tip) = expected.get("tip") {
        let part = parts.iter().find(|part| part["notice_type"] == "TIP").unwrap();
        assert_eq!(&part["text"], tip, "{mid} tip");
    }
    if let Some(risk) = expected.get("content_risk") {
        let part = parts.iter().find(|part| part["notice_type"] == "CONTENT_RISK").unwrap();
        assert_eq!(&part["text"], risk, "{mid} risk");
    }
    if let Some(template) = expected.get("template_response") {
        let part = parts.iter().find(|part| part["notice_type"] == "TEMPLATE_RESPONSE").unwrap();
        assert_eq!(&part["text"], template, "{mid} template");
    }
    if let Some(queries) = expected.get("search_queries") {
        let part = tool_part(parts, "TOOL_SEARCH");
        let input: Value = serde_json::from_str(part["input_json"].as_str().unwrap()).unwrap();
        assert_eq!(&input["queries"], queries, "{mid} queries");
    }
    if let Some(url) = expected.get("search_url") {
        assert!(parts.iter().any(|part| {
            part["output"].as_array().is_some_and(|results| {
                results.iter().any(|result| result["metadata"].get("url") == Some(url))
            })
        }), "{mid} search url");
    }
    if let Some(pattern) = expected.get("find_pattern") {
        let part = tool_part(parts, "TOOL_FIND");
        let input: Value = serde_json::from_str(part["input_json"].as_str().unwrap()).unwrap();
        assert_eq!(input.get("pattern"), Some(pattern), "{mid} pattern");
    }
    if let Some(stage) = expected.get("tool_stage_id") {
        assert!(parts.iter().any(|part| part.get("stage_id") == Some(stage)), "{mid} stage");
    }
    if let Some(group) = expected.get("tool_group_id") {
        assert!(parts.iter().any(|part| part.get("group_id") == Some(group)), "{mid} group");
    }
}

fn check_asset(doc: &Document, expected: &Value, fallback: &str) {
    let id = expected["id"].as_str().unwrap();
    let asset = doc.find("asset", id).unwrap_or_else(|| panic!("missing asset {id}"));
    if let Some(name) = expected.get("name") {
        assert_eq!(&asset.data["name"], name, "{id} name");
    }
    if let Some(size) = expected.get("size") {
        assert_eq!(&asset.data["size"], size, "{id} size");
    }
    if let Some(path) = expected.get("export_path") {
        assert_eq!(&asset.data["export_path"], path, "{id} export path");
    }
    let cid = expected.get("conversation_id").and_then(Value::as_str).unwrap_or(fallback);
    if let Some(message) = expected.get("message_id") {
        let original = match message {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let scoped = scoped_id(cid, &original);
        assert_eq!(asset.data["message_id"].as_str(), Some(scoped.as_str()), "{id} message");
        assert_eq!(asset.data["message_ids"][0].as_str(), Some(scoped.as_str()), "{id} message list");
        let entity = doc.find("message", &scoped).unwrap();
        assert!(
            entity.data["parts"].as_array().unwrap().iter().any(|part| part["asset_id"].as_str() == Some(id)),
            "{id} part"
        );
    }
    if expected["missing"].as_bool() == Some(true) {
        assert_eq!(asset.data["unavailable"], true, "{id} unavailable");
        assert!(!doc.assets.contains_key(id), "{id} has bytes");
        assert_eq!(doc.read_asset(id, 0, 1).unwrap_err().code, "entity.not_found");
    } else {
        let hash = expected["sha256"].as_str().unwrap();
        assert_eq!(asset.data["sha256"].as_str(), Some(hash), "{id} digest");
        assert_eq!(doc.assets[id].sha256().unwrap(), hash, "{id} blob digest");
        let blob = doc.assets[id].bytes().unwrap();
        assert_eq!(doc.read_asset(id, 2, 4).unwrap(), blob[2..6].to_vec(), "{id} range");
    }
}

#[test]
fn legacy_export_preserves_offset_precision_and_missing_assets() {
    let input = fixture("cloud/deepseek/conversations.json");
    let hits = registry().detect(&input).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].container, "json");
    assert_eq!(hits[0].format_version, None);
    let doc = parse(&input).unwrap();
    assert_eq!(doc.format, ID);
    assert_eq!(doc.native["container"], "json");
    assert!(doc.native.get("format_version").is_none());
    assert_eq!(doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(), vec!["ds-offset"]);
    assert_eq!(doc.of("message").count(), 2);
    assert!(doc.scope.contains("chats"));
    assert!(doc.scope.contains("files"));

    let conversation = &doc.find("conversation", "ds-offset").unwrap().data;
    assert_eq!(conversation["title"], "Time at the pier");
    assert_eq!(conversation["position"], 0);
    assert_eq!(conversation["empty_node_ids"], json!(["root"]));
    assert!(conversation["active_node_id"].is_null());
    assert_eq!(conversation["created_raw"], "2025-11-07T10:00:03.000456+05:30");
    assert_eq!(conversation["created_us"].as_i64(), Some(1_762_489_803_000_456));
    assert_eq!(conversation["created_ms"].as_i64(), Some(1_762_489_803_000));
    assert_eq!(conversation["updated_raw"], "2025-11-07T10:00:07.456789+05:30");
    assert_eq!(conversation["updated_us"].as_i64(), Some(1_762_489_807_456_789));
    assert_eq!(conversation["updated_ms"].as_i64(), Some(1_762_489_807_456));
    assert_eq!(conversation["native"]["mapping"]["root"]["message"], Value::Null);

    let question = &doc.find("message", &scoped_id("ds-offset", "1")).unwrap().data;
    assert!(question["parent_id"].is_null());
    assert_eq!(question["role"], "user");
    assert_eq!(question["model_id"], "deepseek-reasoner");
    assert_eq!(question["created_raw"], "2025-11-07T10:00:03.000456+05:30");
    assert_eq!(question["created_us"].as_i64(), Some(1_762_489_803_000_456));
    assert_eq!(question["fragment_types"], json!(["REQUEST"]));
    assert_eq!(question["parts"][0]["asset_id"], "file-pier");
    assert_eq!(question["parts"][1]["text"], "When is the last ferry?");
    assert_eq!(question["native"]["model"], "deepseek-reasoner");

    let answer = &doc.find("message", &scoped_id("ds-offset", "2")).unwrap().data;
    assert_eq!(answer["parent_id"].as_str(), Some(scoped_id("ds-offset", "1").as_str()));
    assert_eq!(answer["role"], "assistant");
    assert_eq!(answer["created_raw"], "2025-11-07T10:00:07.456789+05:30");
    assert_eq!(answer["created_us"].as_i64(), Some(1_762_489_807_456_789));
    let parts = answer["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["kind"], "reasoning");
    assert_eq!(parts[0]["text"], "The final row lists evening service.");
    assert_eq!(parts[1]["kind"], "text");
    assert_eq!(parts[1]["text"], "The last ferry is at 19:40.");
    assert_eq!(answer["native"]["fragments"][0]["type"], "THINK");

    assert_eq!(doc.of("usage").count(), 0);
    let asset = &doc.find("asset", "file-pier").unwrap().data;
    assert_eq!(asset["name"], "timetable.txt");
    assert_eq!(asset["size"].as_u64(), Some(140));
    assert_eq!(asset["unavailable"], true);
    assert!(!doc.assets.contains_key("file-pier"));
    assert_eq!(doc.read_asset("file-pier", 0, 1).unwrap_err().code, "entity.not_found");
    let diagnostic = doc.diagnostics.iter().find(|item| item.code == "source_file_missing").unwrap();
    assert_eq!(diagnostic.severity, Severity::Info);
    assert_eq!(diagnostic.count, 1);
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
}

#[test]
fn legacy_graph_selection_and_optional_times() {
    let branches = legacy_graph_row("branches", json!("a2"));
    let none = legacy_graph_row("none", Value::Null);
    let input = Input::Bytes {
        name: "old.json".into(),
        bytes: serde_json::to_vec(&json!([branches, none])).unwrap(),
    };
    let doc = parse(&input).unwrap();
    let conversation = &doc.find("conversation", "branches").unwrap().data;
    assert_eq!(conversation["title"], "Branches");
    assert_eq!(conversation["active_node_id"].as_str(), Some(scoped_id("branches", "a2").as_str()));
    assert_eq!(conversation["empty_node_ids"], json!(["root"]));
    assert_eq!(conversation["created_raw"], STAMP);
    assert_eq!(local_path(&doc, &scoped_id("branches", "a2")), vec!["q".to_string(), "a2".to_string()]);
    assert_eq!(doc.of("message").count(), 8);
    assert!(doc.find("message", &scoped_id("branches", "a1")).is_some());
    assert!(doc.find("message", &scoped_id("branches", "u2")).is_some());
    let follow = &doc.find("message", &scoped_id("branches", "u2")).unwrap().data;
    assert_eq!(follow["role"], "user");
    assert_eq!(follow["parent_id"].as_str(), Some(scoped_id("branches", "a2").as_str()));
    assert_eq!(follow["created_raw"], STAMP);
    let unselected = &doc.find("conversation", "none").unwrap().data;
    assert!(unselected["active_node_id"].is_null());
    assert_eq!(unselected["empty_node_ids"], json!(["root"]));

    let untimed = legacy_row("untimed", "no clock", STAMP);
    let doc = parse(&Input::Bytes {
        name: "untimed.json".into(),
        bytes: serde_json::to_vec(&json!([untimed])).unwrap(),
    }).unwrap();
    let message = &doc.find("message", &scoped_id("untimed", "1")).unwrap().data;
    assert!(message.get("created_raw").is_none());
    assert!(message.get("created_us").is_none());

    let mut epoch = legacy_row("zero", "epoch", STAMP);
    epoch["mapping"]["1"]["message"]["inserted_at"] = json!("1970-01-01T00:00:00Z");
    let doc = parse(&Input::Bytes {
        name: "epoch.json".into(),
        bytes: serde_json::to_vec(&json!([epoch])).unwrap(),
    }).unwrap();
    let message = &doc.find("message", &scoped_id("zero", "1")).unwrap().data;
    assert_eq!(message["created_raw"], "1970-01-01T00:00:00Z");
    assert_eq!(message["created_us"].as_i64(), Some(0));
    assert_eq!(message["created_ms"].as_i64(), Some(0));
}

#[test]
fn legacy_files_attach_without_fabricating_payloads() {
    let files = vec![
        ("conversations.json".to_string(), serde_json::to_vec(&json!([legacy_file_row()])).unwrap()),
        ("files/note.txt".to_string(), b"hello".to_vec()),
        ("files/spare.bin".to_string(), b"spare".to_vec()),
    ];
    let doc = parse(&Input::Files(files)).unwrap();
    assert_eq!(doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(), vec!["legacy-files"]);
    assert_eq!(doc.of("message").count(), 2);
    assert!(doc.scope.contains("files"));

    let note = &doc.find("asset", "note").unwrap().data;
    assert_eq!(note["name"], "note.txt");
    assert_eq!(note["size"].as_u64(), Some(5));
    assert_eq!(note["kind"], "file");
    assert_eq!(note["entry"], "files/note.txt");
    assert_eq!(note["source_member"], "files/note.txt");
    assert_eq!(doc.assets["note"].sha256().unwrap(), note["sha256"].as_str().unwrap());
    assert_eq!(doc.read_asset("note", 0, 5).unwrap(), b"hello".to_vec());

    let question = &doc.find("message", &scoped_id("legacy-files", "1")).unwrap().data;
    assert_eq!(question["model_id"], "deepseek-chat");
    assert_eq!(question["created_raw"], "2025-11-07T10:00:04.000000+05:30");
    let parts = question["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["asset_id"], "note");
    assert_eq!(parts[0]["size"].as_u64(), Some(5));
    assert_eq!(parts[0]["uri"], "files/note.txt");
    assert_eq!(parts[1]["kind"], "text");

    let answer = &doc.find("message", &scoped_id("legacy-files", "2")).unwrap().data;
    assert_eq!(answer["fragment_types"], json!(["RESPONSE"]));
    assert_eq!(answer["parts"].as_array().unwrap().len(), 1);
    assert_eq!(answer["parts"][0]["text"], "done");

    let spare = &doc.find("asset", "member:files/spare.bin").unwrap().data;
    assert_eq!(spare["unlinked"], true);
    assert_eq!(spare["name"], "spare.bin");
    assert_eq!(spare["entry"], "files/spare.bin");
    assert_eq!(doc.read_asset("member:files/spare.bin", 0, 5).unwrap(), b"spare".to_vec());
    assert_eq!(doc.assets.len(), 2);
    assert!(!doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
}

#[test]
fn v3_directory_zip_and_zip64_share_the_same_projection() {
    let directory = parse(&fixture("cloud/deepseek/v3")).unwrap();
    for archive in ["cloud/deepseek/v3.zip", "cloud/deepseek/v3-zip64.zip"] {
        let hits = registry().detect(&fixture(archive)).unwrap();
        assert_eq!(hits.len(), 1, "{archive}");
        assert_eq!(hits[0].container, "archive");
        assert_eq!(hits[0].format_version, Some(3));
        let packed = parse(&fixture(archive)).unwrap();
        assert_eq!(json!(packed.entities), json!(directory.entities), "{archive}");
        assert_eq!(json!(packed.native), json!(directory.native), "{archive}");
        assert_eq!(packed.assets.keys().collect::<Vec<_>>(), directory.assets.keys().collect::<Vec<_>>());
        for (id, blob) in &directory.assets {
            assert_eq!(packed.assets[id.as_str()].sha256().unwrap(), blob.sha256().unwrap(), "{archive}: {id}");
        }
    }
}

#[test]
fn v3_directory_projects_fragments_assets_and_precision() {
    let doc = parse(&fixture("cloud/deepseek/v3")).unwrap();
    assert_eq!(doc.native["format_version"], 3);
    assert_eq!(doc.native["container"], "archive");
    assert_eq!(doc.native["manifest_member"], "manifest.json");
    assert_eq!(doc.native["index_member"], "chat_session_index.json");
    assert_eq!(
        doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(),
        vec!["ds-pier", "ds-hour"]
    );
    assert_eq!(doc.of("message").count(), 7);

    let pier = &doc.find("conversation", "ds-pier").unwrap().data;
    assert_eq!(pier["title"], "Pier colours");
    assert_eq!(pier["is_pinned"], true);
    assert_eq!(pier["position"], 0);
    assert_eq!(pier["source_index"], 0);
    assert_eq!(pier["active_node_id"].as_str(), Some(scoped_id("ds-pier", "2").as_str()));
    assert_eq!(pier["created_raw"], "2026-01-02T01:02:03.456789Z");
    assert_eq!(pier["created_us"].as_i64(), Some(1767315723456789));
    assert_eq!(pier["created_ms"].as_i64(), Some(1767315723456));
    assert_eq!(pier["updated_raw"], "2026-01-02T01:02:19.82Z");
    assert_eq!(pier["updated_us"].as_i64(), Some(1767315739820000));
    assert_eq!(pier["native"]["current_message_id"], 2);

    let question = &doc.find("message", &scoped_id("ds-pier", "1")).unwrap().data;
    assert_eq!(question["position"], 0);
    assert_eq!(question["source_index"], 0);
    assert_eq!(question["source_member"], "chat_sessions/ds-pier.json");
    assert_eq!(question["accumulated_token_usage"].as_u64(), Some(25));
    assert_eq!(question["fragment_types"], json!(["FILE", "PARTIAL_FILE_READ", "REQUEST"]));
    let question_parts = question["parts"].as_array().unwrap();
    assert_eq!(question_parts.len(), 5);
    assert_eq!(question_parts[3]["kind"], "notice");
    assert_eq!(question_parts[3]["notice_type"], "PARTIAL_FILE_READ");
    assert_eq!(question_parts[3]["ratio"], 45);
    assert_eq!(question_parts[4]["kind"], "text");
    assert_eq!(question_parts[4]["text"], "What colour marks the pier?");

    let answer = &doc.find("message", &scoped_id("ds-pier", "2")).unwrap().data;
    assert_eq!(answer["parent_id"].as_str(), Some(scoped_id("ds-pier", "1").as_str()));
    assert_eq!(answer["position"], 1);
    assert_eq!(answer["status"], "FINISHED");
    assert_eq!(answer["thinking_enabled"], true);
    assert_eq!(answer["search_enabled"], true);
    assert_eq!(answer["accumulated_token_usage"].as_u64(), Some(64));
    assert!(answer.get("model_id").is_none());
    assert_eq!(answer["created_raw"], "2026-01-02T01:02:07.123456789Z");
    assert_eq!(answer["created_us"].as_i64(), Some(1767315727123456));
    assert_eq!(answer["created_ms"].as_i64(), Some(1767315727123));
    assert_eq!(answer["fragment_types"], json!([
        "THINK", "TOOL_SEARCH", "TOOL_OPEN", "TOOL_FIND", "READ_LINK",
        "TOOL_IMAGE_SEARCH", "TIP", "RESPONSE", "CONTENT_RISK"
    ]));
    let parts = answer["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 9);
    assert_eq!(parts[0]["kind"], "reasoning");
    assert_eq!(parts[0]["text"], "Look up the pier guide.");
    assert_eq!(parts[0]["elapsed_secs"], 0.875);
    assert_eq!(parts[1]["kind"], "tool");
    assert_eq!(parts[1]["name"], "TOOL_SEARCH");
    let search: Value = serde_json::from_str(parts[1]["input_json"].as_str().unwrap()).unwrap();
    assert_eq!(search["queries"], json!(["pier colour"]));
    assert_eq!(parts[1]["output"][0]["metadata"]["url"], "https://example.invalid/pier");
    assert_eq!(parts[2]["name"], "TOOL_OPEN");
    assert_eq!(parts[3]["name"], "TOOL_FIND");
    assert_eq!(parts[4]["name"], "READ_LINK");
    assert!(!parts[4].to_string().contains("synthetic-link-marker"));
    assert!(parts[4]["output"][0].get("metadata").is_some());
    assert_eq!(parts[5]["name"], "TOOL_IMAGE_SEARCH");
    assert_eq!(parts[6]["kind"], "notice");
    assert_eq!(parts[6]["notice_type"], "TIP");
    assert_eq!(parts[6]["text"], "The timetable is incomplete.");
    assert_eq!(parts[7]["kind"], "text");
    assert_eq!(parts[7]["text"], "The pier has a purple sign.");
    assert_eq!(parts[8]["notice_type"], "CONTENT_RISK");
    assert_eq!(parts[8]["text"], "Check current notices.");
    assert_eq!(answer["native"]["fragments"][4]["results"][0]["signature"], "synthetic-link-marker");
    assert_eq!(parts[1]["stage_id"], 2);
    assert_eq!(parts[1]["group_id"], 9);

    let timed_out = &doc.find("message", &scoped_id("ds-pier", "3")).unwrap().data;
    assert_eq!(timed_out["status"], "TIMEOUT");
    assert_eq!(timed_out["created_raw"], "2026-01-02T01:02:10.4Z");
    assert_eq!(timed_out["created_us"].as_i64(), Some(1767315730400000));
    assert_eq!(timed_out["parts"].as_array().unwrap().len(), 1);
    assert_eq!(timed_out["parts"][0]["kind"], "notice");
    assert_eq!(timed_out["parts"][0]["notice_type"], "TEMPLATE_RESPONSE");
    assert_eq!(timed_out["parts"][0]["text"], "The service timed out.");
    assert!(timed_out["parts"].as_array().unwrap().iter().all(|part| part["kind"] != "text"));

    let fourth = &doc.find("message", &scoped_id("ds-pier", "4")).unwrap().data;
    assert_eq!(fourth["created_raw"], "2026-01-02T01:02:17.30Z");
    assert_eq!(fourth["created_us"].as_i64(), Some(1767315737300000));
    let fifth = &doc.find("message", &scoped_id("ds-pier", "5")).unwrap().data;
    assert_eq!(fifth["parent_id"].as_str(), Some(scoped_id("ds-pier", "4").as_str()));
    assert_eq!(fifth["parts"][0]["text"], "Use the west gate.");

    let hour = &doc.find("conversation", "ds-hour").unwrap().data;
    assert_eq!(hour["title"], Value::Null);
    assert_eq!(hour["is_pinned"], false);
    assert_eq!(hour["position"], 1);
    assert_eq!(hour["active_node_id"].as_str(), Some(scoped_id("ds-hour", "2").as_str()));
    assert_eq!(hour["created_raw"], "2026-01-02T01:03:00Z");
    assert_eq!(hour["updated_us"].as_i64(), Some(1767315781300000));
    let hour_answer = &doc.find("message", &scoped_id("ds-hour", "2")).unwrap().data;
    assert_eq!(hour_answer["created_raw"], "2026-01-02T01:03:01.3Z");
    assert_eq!(hour_answer["created_us"].as_i64(), Some(1767315781300000));

    let asset = &doc.find("asset", "10000000-0000-4000-8000-000000000001").unwrap().data;
    assert_eq!(asset["size"].as_u64(), Some(69));
    assert_eq!(asset["sha256"], "dbb38424e97564024a12c7c3fcbb184b98385e3d848e2f2a2173b3397baf900a");
    assert_eq!(asset["mime"], "image/png");
    assert_eq!(asset["kind"], "image");
    assert_eq!(asset["width"], 1);
    assert_eq!(asset["height"], 1);
    assert_eq!(
        doc.read_asset("10000000-0000-4000-8000-000000000001", 0, 8).unwrap(),
        b"\x89PNG\r\n\x1a\n".to_vec()
    );
    assert_eq!(question_parts[0]["asset_id"], "10000000-0000-4000-8000-000000000001");
    assert_eq!(question_parts[0]["uri"], "chat_sessions/ds-pier_files/10000000-0000-4000-8000-000000000001_pier.png");

    let missing = &doc.find("asset", "10000000-0000-4000-8000-000000000002").unwrap().data;
    assert_eq!(missing["size"].as_u64(), Some(503));
    assert_eq!(missing["unavailable"], true);
    assert!(!doc.assets.contains_key("10000000-0000-4000-8000-000000000002"));
    assert_eq!(question_parts[1]["asset_id"], "10000000-0000-4000-8000-000000000002");
    assert!(question_parts[1]["export_path"].is_null());
    assert!(question_parts[1].get("uri").is_none());

    let absent = &doc.find("asset", "10000000-0000-4000-8000-000000000003").unwrap().data;
    assert_eq!(absent["unavailable"], true);
    assert!(!doc.assets.contains_key("10000000-0000-4000-8000-000000000003"));
    assert_eq!(
        question_parts[2]["uri"],
        "chat_sessions/ds-pier_files/10000000-0000-4000-8000-000000000003_flag.png"
    );
    let diagnostic = doc.diagnostics.iter().find(|item| item.code == "source_file_missing").unwrap();
    assert_eq!(diagnostic.count, 2);
    assert_eq!(doc.of("usage").count(), 0);
}

#[test]
fn v3_raw_session_needs_no_index_and_reports_completeness() {
    let input = fixture("cloud/deepseek/v3/chat_sessions/ds-hour.json");
    let hits = registry().detect(&input).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].container, "json");
    assert_eq!(hits[0].format_version, Some(3));
    let doc = parse(&input).unwrap();
    assert_eq!(doc.native["format_version"], 3);
    assert_eq!(doc.native["container"], "json");
    assert_eq!(doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(), vec!["ds-hour"]);
    assert_eq!(doc.find("conversation", "ds-hour").unwrap().data["source_member"], "ds-hour.json");
    assert_eq!(doc.find("conversation", "ds-hour").unwrap().data["position"], 0);
    assert_eq!(
        doc.find("message", &scoped_id("ds-hour", "2")).unwrap().data["created_us"].as_i64(),
        Some(1767315781300000)
    );
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
}

#[test]
fn v3_empty_assets_do_not_create_records() {
    let messages = json!([
        v3_message(1, None, "USER", json!([
            {"type": "FILE", "files": []},
            request("hi")
        ]), 3),
        v3_message(2, Some(1), "ASSISTANT", json!([]), 7)
    ]);
    let doc = parse(&v3_input("empty-assets", "Empty", messages)).unwrap();
    assert!(doc.assets.is_empty());
    assert_eq!(doc.of("asset").count(), 0);
    assert!(!doc.scope.contains("files"));
    assert!(!doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
    let question = &doc.find("message", &scoped_id("empty-assets", "1")).unwrap().data;
    assert_eq!(question["fragment_types"], json!(["FILE", "REQUEST"]));
    assert_eq!(question["parts"].as_array().unwrap().len(), 1);
    assert_eq!(question["parts"][0]["kind"], "text");
    let answer = &doc.find("message", &scoped_id("empty-assets", "2")).unwrap().data;
    assert_eq!(answer["fragment_types"], json!([]));
    assert_eq!(answer["parts"], json!([]));
}

#[test]
fn missing_payload_and_orphan_upload_stay_inspectable() {
    let missing_file = file_ref(
        "f-missing",
        "gone.txt",
        12,
        json!("chat_sessions/attach_files/gone.txt"),
        false,
    );
    let messages = json!([
        v3_message(1, None, "USER", json!([
            {"type": "FILE", "files": [missing_file]},
            request("see")
        ]), 4)
    ]);
    let mut files = v3_members("attach", "Attach", messages);
    files.push(("chat_sessions/attach_files/orphan.bin".into(), b"orphan".to_vec()));
    let doc = parse(&Input::Files(files)).unwrap();

    let missing = &doc.find("asset", "f-missing").unwrap().data;
    assert_eq!(missing["size"].as_u64(), Some(12));
    assert_eq!(missing["unavailable"], true);
    assert!(!doc.assets.contains_key("f-missing"));
    let diagnostic = doc.diagnostics.iter().find(|item| item.code == "source_file_missing").unwrap();
    assert_eq!(diagnostic.count, 1);
    let parts = doc.find("message", &scoped_id("attach", "1")).unwrap().data["parts"].clone();
    let parts = parts.as_array().unwrap();
    assert_eq!(parts[0]["asset_id"], "f-missing");
    assert_eq!(parts[0]["uri"], "chat_sessions/attach_files/gone.txt");

    let orphan = &doc.find("asset", "member:chat_sessions/attach_files/orphan.bin").unwrap().data;
    assert_eq!(orphan["unlinked"], true);
    assert_eq!(orphan["name"], "orphan.bin");
    assert_eq!(orphan["kind"], "file");
    assert_eq!(orphan["entry"], "chat_sessions/attach_files/orphan.bin");
    assert_eq!(
        doc.read_asset("member:chat_sessions/attach_files/orphan.bin", 0, 6).unwrap(),
        b"orphan".to_vec()
    );
    assert!(doc.scope.contains("files"));
}

#[test]
fn unknown_fragments_remain_raw_and_native_fields_survive() {
    let mut second = v3_message(2, Some(1), "ASSISTANT", json!([
        {"type": "RESPONSE", "content": "world"},
        {"type": "FUTURE_FRAGMENT", "payload": {"deep": [1, 2]}, "nested": {"keep": true}}
    ]), 5);
    second["future_field"] = json!({"keep": true});
    let messages = json!([
        v3_message(1, None, "USER", json!([request("hello")]), 2),
        second
    ]);
    let doc = parse(&v3_input("future", "Future", messages)).unwrap();
    let message = &doc.find("message", &scoped_id("future", "2")).unwrap().data;
    assert_eq!(message["fragment_types"], json!(["RESPONSE", "FUTURE_FRAGMENT"]));
    let parts = message["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["kind"], "text");
    assert_eq!(parts[1]["kind"], "raw");
    assert!(parts[1]["raw_payload"].as_str().unwrap().contains("FUTURE_FRAGMENT"));
    assert_eq!(message["native"]["fragments"][1]["nested"]["keep"], true);
    assert_eq!(message["native"]["future_field"]["keep"], true);
    assert_eq!(message["native"]["fragments"][1]["payload"]["deep"], json!([1, 2]));
}

#[test]
fn empty_array_is_shared_and_needs_an_explicit_format() {
    let input = fixture("cloud/empty/conversations.json");
    let hits = registry().detect(&input).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].shared);
    assert_eq!(hits[0].container, "empty");
    assert_eq!(hits[0].format_version, None);
    assert_eq!(
        registry().parse(&input, &ParseOptions::default()).unwrap_err().code,
        "format.ambiguous"
    );
    let doc = registry().parse(&input, &forced()).unwrap();
    assert!(doc.entities.is_empty());
    assert!(doc.scope.contains("chats"));
    assert_eq!(doc.native["container"], "empty");
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));

    let direct = Input::Bytes { name: "anything.bin".into(), bytes: b"[]".to_vec() };
    let hit = DeepSeek.detect(&direct).unwrap();
    assert!(hit.matched);
    assert!(hit.shared);
    assert_eq!(hit.container, "empty");

    let wrong = ParseOptions { format: Some("chatgpt".into()), ..Default::default() };
    assert_eq!(
        registry().parse(&fixture("cloud/deepseek/conversations.json"), &wrong).unwrap_err().code,
        "format.mismatch"
    );
}

#[test]
fn unrelated_platform_fixtures_never_match() {
    for path in [
        "cloud/chatgpt/conversations.json",
        "cloud/claude/combined/conversations.json",
        "cloud/xai/prod-grok-backend.json",
        "cloud/invalid/unknown/conversations.json",
        "cloud/invalid/unknown/manifest.json",
    ] {
        let staged = fixture(path).stage().unwrap();
        let hit = DeepSeek.detect(&staged).unwrap();
        assert!(!hit.matched, "{path}");
        assert_eq!(
            registry().parse(&fixture(path), &forced()).unwrap_err().code,
            "format.unknown",
            "{path}"
        );
    }
}

#[test]
fn invalid_fixtures_report_contract_errors() {
    for (path, code) in [
        ("cloud/invalid/deepseek-count.zip", "input.conflict"),
        ("cloud/invalid/deepseek-id.zip", "input.conflict"),
        ("cloud/invalid/contradictory.zip", "format.ambiguous"),
    ] {
        let error = registry().parse(&fixture(path), &forced()).unwrap_err();
        assert_eq!(error.code, code, "{path}");
    }
    for input in [
        fixture("cloud/invalid/deepseek-future.zip"),
    ] {
        assert_eq!(registry().parse(&input, &forced()).unwrap_err().code, "format.unsupported_version");
        assert_eq!(registry().detect(&input).unwrap_err().code, "format.unsupported_version");
    }
}

fn broken_files() -> Vec<(String, Vec<u8>)> {
    v3_members("broken", "Broken", json!([
        v3_message(1, None, "USER", json!([request("hi")]), 2)
    ]))
}

#[test]
fn corrupt_members_and_graphs_are_rejected() {
    let base = broken_files();
    let mut truncated = base.clone();
    for (name, bytes) in &mut truncated {
        if name.ends_with("broken.json") {
            bytes.truncate(bytes.len() / 2);
        }
    }
    assert_eq!(parse(&Input::Files(truncated)).unwrap_err().code, "input.invalid");

    let mut missing = base.clone();
    missing.retain(|(name, _)| !name.ends_with("broken.json"));
    assert_eq!(parse(&Input::Files(missing)).unwrap_err().code, "input.missing_part");

    let mut extra = base.clone();
    extra.push((
        "chat_sessions/ghost.json".into(),
        serde_json::to_vec(&json!({
            "id": "ghost", "title": null, "pinned": false,
            "inserted_at": STAMP, "updated_at": STAMP,
            "current_message_id": null, "messages": []
        })).unwrap(),
    ));
    assert_eq!(parse(&Input::Files(extra)).unwrap_err().code, "input.conflict");

    let mut duplicate = base.clone();
    for (name, bytes) in &mut duplicate {
        if name.as_str() == "chat_session_index.json" {
            let row = json!({
                "id": "broken", "title": "Broken", "pinned": false,
                "inserted_at": STAMP, "updated_at": STAMP, "message_count": 1
            });
            *bytes = serde_json::to_vec(&json!([row, row])).unwrap();
        }
    }
    assert_eq!(parse(&Input::Files(duplicate)).unwrap_err().code, "input.conflict");

    let mut unsafe_index = base.clone();
    for (name, bytes) in &mut unsafe_index {
        if name.as_str() == "chat_session_index.json" {
            let row = json!({
                "id": "../escape", "title": "Broken", "pinned": false,
                "inserted_at": STAMP, "updated_at": STAMP, "message_count": 1
            });
            *bytes = serde_json::to_vec(&json!([row])).unwrap();
        }
    }
    assert_eq!(parse(&Input::Files(unsafe_index)).unwrap_err().code, "input.invalid");

    let cycle = json!([v3_message(1, Some(1), "ASSISTANT", json!([]), 1)]);
    assert_eq!(parse(&v3_input("cycle", "Cycle", cycle)).unwrap_err().code, "input.conflict");

    let mut offset = v3_message(1, None, "USER", json!([request("hi")]), 1);
    offset["inserted_at"] = json!("2026-01-02T01:02:03.456789+05:30");
    assert_eq!(
        parse(&v3_input("offset", "Offset", json!([offset]))).unwrap_err().code,
        "input.invalid"
    );
}

#[test]
fn unsafe_or_conflicting_asset_paths_are_rejected() {
    let traversal = json!([
        {"type": "FILE", "files": [file_ref(
            "bad", "x", 4,
            json!("chat_sessions/traversal_files/../../etc/passwd"), false
        )]},
        request("x")
    ]);
    let error = parse(&v3_input("traversal", "Traversal", json!([
        v3_message(1, None, "USER", traversal, 2)
    ]))).unwrap_err();
    assert_eq!(error.code, "archive.unsafe_path");

    let duplicate = json!([
        {"type": "FILE", "files": [
            file_ref("same", "a", 3, json!("chat_sessions/dup_files/a"), false),
            file_ref("same", "b", 4, json!("chat_sessions/dup_files/b"), false)
        ]},
        request("x")
    ]);
    assert_eq!(
        parse(&v3_input("duplicate", "Duplicate", json!([
            v3_message(1, None, "USER", duplicate, 2)
        ]))).unwrap_err().code,
        "input.conflict"
    );

    let wrong_scope = json!([
        {"type": "FILE", "files": [file_ref("wrong", "a", 3, json!("files/a"), false)]},
        request("x")
    ]);
    assert_eq!(
        parse(&v3_input("scope", "Scope", json!([
            v3_message(1, None, "USER", wrong_scope, 2)
        ]))).unwrap_err().code,
        "input.conflict"
    );
}

#[test]
fn sharded_legacy_sets_follow_numeric_order_and_deduplicate() {
    let input = Input::Files(vec![
        ("conversations-000.json".into(), array_bytes(&legacy_row("first", "one", STAMP))),
        ("conversations-001.json".into(), array_bytes(&legacy_row("second", "two", STAMP))),
    ]);
    let hits = registry().detect(&input).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].container, "shards");
    assert_eq!(hits[0].format_version, None);
    let doc = parse(&input).unwrap();
    assert_eq!(
        doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(),
        vec!["first", "second"]
    );
    assert_eq!(doc.of("message").count(), 2);
    assert_eq!(doc.find("conversation", "second").unwrap().data["position"], 1);

    let duplicate = legacy_row("same", "same", STAMP);
    let input = Input::Files(vec![
        ("conversations-000.json".into(), array_bytes(&duplicate)),
        ("conversations-001.json".into(), array_bytes(&duplicate)),
    ]);
    let doc = parse(&input).unwrap();
    assert_eq!(doc.of("conversation").count(), 1);
    assert_eq!(doc.of("message").count(), 1);
    let conversation = &doc.find("conversation", "same").unwrap().data;
    let sources = conversation["additional_sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["member"], "conversations-001.json");

    let input = Input::Files(vec![
        ("conversations-000.json".into(), array_bytes(&duplicate)),
        ("conversations-001.json".into(), array_bytes(&legacy_row("same", "different", STAMP))),
    ]);
    assert_eq!(parse(&input).unwrap_err().code, "input.conflict");
}

#[test]
fn ambiguous_or_incomplete_shard_sets_are_rejected() {
    let first = array_bytes(&legacy_row("a", "a", STAMP));
    let conflicting = array_bytes(&legacy_row("b", "b", STAMP));
    let session_shard = serde_json::to_vec(&json!({
        "id": "s", "title": null, "pinned": false,
        "inserted_at": STAMP, "updated_at": STAMP,
        "current_message_id": 1,
        "messages": [v3_message(1, None, "USER", json!([request("x")]), 1)]
    })).unwrap();
    let cases = vec![
        (
            vec![
                ("conversations.json".to_string(), first.clone()),
                ("conversations-000.json".to_string(), first.clone()),
            ],
            "input.ambiguous_set",
        ),
        (
            vec![
                ("conversations-000.json".to_string(), first.clone()),
                ("conversations-002.json".to_string(), conflicting.clone()),
            ],
            "input.missing_part",
        ),
        (
            vec![
                ("conversations-000.json".to_string(), first.clone()),
                ("conversations-001.json".to_string(), session_shard),
            ],
            "input.conflict",
        ),
        (
            vec![
                ("conversations-0.json".to_string(), first.clone()),
                ("conversations-00.json".to_string(), first.clone()),
            ],
            "input.conflict",
        ),
        (
            vec![
                ("north/conversations.json".to_string(), first),
                ("south/conversations.json".to_string(), conflicting),
            ],
            "input.ambiguous_set",
        ),
    ];
    for (files, code) in cases {
        let error = registry().parse(&Input::Files(files), &ParseOptions::default()).unwrap_err();
        assert_eq!(error.code, code);
    }
}

#[test]
fn named_volume_is_unpacked_and_namespaced() {
    let inner = packed(v3_members("nested", "Nested", json!([
        v3_message(1, None, "USER", json!([request("inside")]), 2)
    ])));
    let mut outer = Members::new();
    outer.insert("deepseek_data.zip".into(), inner);
    let blob = pack(&outer, &[]).unwrap();
    let input = Input::Bytes { name: "download.zip".into(), bytes: blob.bytes().unwrap() };
    let hits = registry().detect(&input).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].format_version, Some(3));
    assert_eq!(hits[0].container, "archive");
    let doc = parse(&input).unwrap();
    assert_eq!(doc.of("conversation").map(|entity| entity.id.as_str()).collect::<Vec<_>>(), vec!["nested"]);
    let conversation = &doc.find("conversation", "nested").unwrap().data;
    assert_eq!(conversation["source_member"], "deepseek_data.zip!/chat_sessions/nested.json");
    assert_eq!(doc.native["manifest_member"], "deepseek_data.zip!/manifest.json");
    assert_eq!(doc.native["index_member"], "deepseek_data.zip!/chat_session_index.json");
}

#[test]
fn account_and_billing_sidecars_are_counted_not_embedded() {
    let messages = json!([v3_message(1, None, "USER", json!([request("hello")]), 2)]);
    let mut files = v3_members("privacy", "Privacy", messages);
    for (name, bytes) in &mut files {
        match name.as_str() {
            "manifest.json" => {
                *bytes = serde_json::to_vec(&json!({
                    "export_format_version": 3,
                    "user": {"email": "canary@example.invalid"}
                })).unwrap();
            }
            "chat_sessions/privacy.json" => {
                let mut session: Value = serde_json::from_slice(bytes).unwrap();
                session["account"] = json!({"token": "canary-token"});
                session["messages"][0]["login_history"] = json!([{"device": "canary-device"}]);
                *bytes = serde_json::to_vec(&session).unwrap();
            }
            _ => {}
        }
    }
    files.push(("user.json".into(), serde_json::to_vec(&json!({"email": "canary@example.invalid"})).unwrap()));
    files.push(("payments.json".into(), serde_json::to_vec(&json!([
        {"invoice": "canary-invoice"},
        {"invoice": "canary-invoice-2"}
    ])).unwrap()));
    files.push(("login-records.json".into(), serde_json::to_vec(&json!([
        {"device": "canary-device-2"}
    ])).unwrap()));
    files.push(("settings.json".into(), serde_json::to_vec(&json!({
        "theme": "dark",
        "user": {"secret": "canary-secret"}
    })).unwrap()));
    files.push(("notes.txt".into(), b"unknown notes".to_vec()));
    let doc = parse(&Input::Files(files)).unwrap();

    let counts = &doc.native["out_of_scope_counts"];
    assert_eq!(counts["account"].as_u64(), Some(4));
    assert_eq!(counts["billing"].as_u64(), Some(2));
    assert_eq!(counts["login_history"].as_u64(), Some(2));
    for category in ["account", "billing", "login_history"] {
        let expected = counts[category].as_u64().unwrap();
        let diagnostic = doc.diagnostics.iter()
            .find(|item| item.code == "source_out_of_scope" && item.category == category)
            .unwrap_or_else(|| panic!("missing {category} diagnostic"));
        assert_eq!(diagnostic.count as u64, expected);
        assert_eq!(diagnostic.severity, Severity::Info);
    }
    assert!(doc.diagnostics.iter().any(|item| item.code == "unknown_member"));
    let extension = doc.of("extension").find(|entity| entity.data["key"] == "settings.json").unwrap();
    assert_eq!(extension.data["payload"]["theme"], "dark");
    assert!(extension.data["payload"].get("user").is_none());
    let conversation = &doc.find("conversation", "privacy").unwrap().data;
    assert!(conversation["native"].get("account").is_none());
    assert!(doc.native["manifest"].get("user").is_none());

    let serialized = json!({
        "entities": doc.entities,
        "native": doc.native,
        "diagnostics": doc.diagnostics
    }).to_string();
    for canary in [
        "canary@example.invalid",
        "canary-token",
        "canary-device",
        "canary-secret",
        "canary-invoice",
    ] {
        assert!(!serialized.contains(canary), "{canary}");
    }
}

#[test]
fn writing_is_rejected_before_an_output_is_created() {
    let doc = parse(&fixture("cloud/deepseek/conversations.json")).unwrap();
    let error = registry().prepare(&doc, None, &WriteOptions::new(ID))
        .err().expect("read-only target must fail");
    assert_eq!(error.code, "format.read_only");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("output.zip");
    let error = registry().convert(
        &fixture("cloud/deepseek/conversations.json"),
        &ParseOptions::default(),
        None,
        &WriteOptions::new(ID),
        Output::Path { path: path.clone(), force: true },
    ).err().expect("read-only target must fail");
    assert_eq!(error.code, "format.read_only");
    assert!(!path.exists());
}
