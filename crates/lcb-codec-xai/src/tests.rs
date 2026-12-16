use super::*;
use lcb_core::{linearize, scoped_id, types::{Conv, Msg, Projection}, Entity, Severity, WriteOptions};
use serde_json::{json, Value};
use std::path::Path;

const ORIGINAL: &[u8] = include_bytes!("../../../tests/fixtures/cloud/xai/prod-grok-backend.json");

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn fixture(name: &str) -> Input {
    Input::Path(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name))
}

fn input(data: &Value) -> Input {
    Input::Bytes { name: BACKEND.into(), bytes: serde_json::to_vec(data).unwrap() }
}

fn source() -> Value {
    serde_json::from_slice(ORIGINAL).unwrap()
}

fn parse(input: &Input) -> Document {
    registry().parse(input, &ParseOptions::default()).unwrap()
}

fn row<'a>(doc: &'a Document, cid: &str, id: &str) -> &'a Entity {
    doc.find("message", &scoped_id(cid, id)).unwrap()
}

fn message_path<'a>(doc: &'a Document, message: &'a Entity) -> Vec<&'a Value> {
    let mut cursor = Some(message);
    let mut path = Vec::new();
    while let Some(node) = cursor {
        path.push(&node.data["original_id"]);
        cursor = node.data["parent_id"].as_str().map(|id| doc.find("message", id).unwrap());
    }
    path.reverse();
    path
}

fn check_messages(doc: &Document, expected: &Value) {
    let cid = expected["id"].as_str().unwrap();
    let conversation = doc.find("conversation", cid).unwrap();
    let typed = Conv::from_entity(conversation).unwrap();
    assert_eq!(conversation.data["title"], expected["title"]);
    if let Some(starred) = expected.get("starred") {
        assert_eq!(&conversation.data["starred"], starred);
    }
    if let Some(active) = expected.get("active_node_id") {
        assert_eq!(typed.active_node_id, active.as_str().map(|id| scoped_id(cid, id)));
    }
    let messages: Vec<_> = doc.of("message").filter(|m| m.data["conversation_id"] == cid).collect();
    for (index, msg) in expected["messages"].as_array().unwrap().iter().enumerate() {
        let id = msg["id"].as_str().unwrap();
        let entity = row(doc, cid, id);
        let data = &entity.data;
        let typed = Msg::from_entity(entity).unwrap();
        assert_eq!(messages[index].id, entity.id);
        assert_eq!(data["original_id"], id);
        assert_eq!(data["position"], index);
        assert_eq!(data["role"], msg["role"]);
        assert_eq!(typed.created_ms.unwrap().to_string(), msg["created_unix_ms"].as_str().unwrap());
        assert_eq!(data["created_raw"], data["native"]["create_time"]);
        let parts = data["parts"].as_array().unwrap();
        let text = parts.iter().find(|p| p["kind"] == "text").unwrap();
        assert_eq!(text["text"], msg["text"]);
        if msg.get("reasoning").is_some() {
            assert_eq!(data["model_id"], msg["model"]);
            assert_eq!(parts[0]["kind"], "reasoning");
            assert_eq!(parts[0]["text"], msg["reasoning"]);
            assert_eq!(parts[1]["kind"], "tool");
            let steps: Vec<_> = parts[1]["output"].as_array().unwrap().iter().map(|p| &p["text"]).collect();
            assert_eq!(json!(steps), msg["step_values"]);
            assert_eq!(data["cards"][0]["id"], msg["card_id"]);
            assert_eq!(parts[3]["card_id"], msg["card_id"]);
            assert_eq!(parts[3]["uri"], msg["card_link"]);
            assert_eq!(parts[4]["uri"], msg["generated_image_urls"][0]);
            assert_eq!(data["generated_image_urls"], msg["generated_image_urls"]);
            assert!(parts[3].get("asset_id").is_none());
            assert!(parts[4].get("asset_id").is_none());
        }
    }
    if let Some(expected_paths) = expected.get("paths") {
        let paths: Vec<_> = messages.iter()
            .filter(|node| !messages.iter().any(|other| other.data["parent_id"] == node.id))
            .map(|node| message_path(doc, node))
            .collect();
        assert_eq!(&json!(paths), expected_paths);
    }
    if let Some(expected_active) = expected.get("active_path") {
        let path = typed.active_node_id.as_deref()
            .map(|id| message_path(doc, doc.find("message", id).unwrap()));
        assert_eq!(&json!(path), expected_active);
    }
}

fn check_assets(doc: &Document, expected: &Value) {
    for asset in expected["assets"].as_array().unwrap() {
        let id = asset["id"].as_str().unwrap();
        let data = &doc.find("asset", id).unwrap().data;
        if let Some(mid) = asset["message_id"].as_str() {
            let message = row(doc, "x-key", mid);
            let parts = message.data["parts"].as_array().unwrap();
            let part = parts.iter().find(|p| p["asset_id"] == id).unwrap();
            assert_eq!(data["message_ids"], json!([message.id]));
            assert_eq!(part["unavailable"], asset["missing"]);
        }
        if asset["missing"] == true {
            assert_eq!(data["unavailable"], true);
            assert!(!doc.assets.contains_key(id));
            assert_eq!(doc.read_asset(id, 0, 16).unwrap_err().code, "entity.not_found");
        } else {
            assert_eq!(data["sha256"], asset["sha256"]);
            assert_eq!(data["size"], asset["size"]);
            assert_eq!(data["mime"], "image/png");
            assert_eq!(data["kind"], "image");
            assert_eq!(doc.read_asset(id, 1, 3).unwrap(), b"PNG");
            assert_eq!(doc.assets[id].sha256().unwrap(), asset["sha256"].as_str().unwrap());
            assert!(data["source_member"].as_str().unwrap().ends_with(&format!("/{ASSETS}{id}/content")));
        }
    }
}

#[test]
fn frozen_cloud_observations() {
    let cases: Value = serde_json::from_str(include_str!("../../../tests/conformance/cloud.json")).unwrap();
    let mut count = 0;
    for case in cases["cases"].as_array().unwrap().iter().filter(|c| c["expect"]["format"] == ID) {
        count += 1;
        let expected = &case["expect"];
        let input = fixture(case["input"].as_str().unwrap());
        let detection = registry().detect(&input).unwrap();
        assert_eq!(detection.len(), 1);
        assert_eq!(detection[0].id, ID);
        assert!(!detection[0].shared);
        let mut doc = parse(&input);
        assert_eq!(doc.format, ID);
        assert!(doc.scope.contains("chats"));
        assert_eq!(doc.of("message").count() as u64, expected["message_count"].as_u64().unwrap());
        let ids: Vec<_> = doc.of("conversation").map(|e| &e.id).collect();
        assert_eq!(json!(ids), expected["conversation_ids"]);
        for conv in expected["conversations"].as_array().into_iter().flatten() {
            check_messages(&doc, conv);
        }
        for kind in ["project", "task", "media_post"] {
            let ids: Vec<_> = doc.of(kind).map(|e| &e.id).collect();
            if let Some(wanted) = expected.get(format!("{kind}_ids")) {
                assert_eq!(&json!(ids), wanted);
            }
            for wanted in expected[format!("{kind}s")].as_array().into_iter().flatten() {
                let entity = doc.find(kind, wanted["id"].as_str().unwrap()).unwrap();
                for (key, value) in wanted.as_object().unwrap() {
                    if key != "id" { assert_eq!(&entity.data[key], value); }
                }
            }
        }
        assert_eq!(doc.find("media_post", "post-amber").unwrap().data["asset_id"], "post-amber");
        for code in expected["diagnostics_include"].as_array().unwrap() {
            assert!(doc.diagnostics.iter().any(|d| d.code == code.as_str().unwrap() && d.severity == Severity::Info));
        }
        assert!(!doc.diagnostics.iter().any(|d| d.code == "selection_unavailable"));
        check_assets(&doc, expected);
        if let Some(selection) = expected.get("selection_if_required") {
            assert_eq!(doc.assets.len(), 2);
            assert_eq!(doc.of("asset").count(), 3);
            linearize(&mut doc).unwrap();
            let cid = &selection["conversation_id"];
            let path: Vec<_> = doc.of("message").filter(|m| m.data["conversation_id"] == *cid)
                .map(|m| &m.data["original_id"]).collect();
            assert_eq!(json!(path), selection["path"]);
            assert!(doc.diagnostics.iter().any(|d| selection["diagnostic"] == d.code));
        } else {
            assert!(doc.assets.is_empty());
        }
    }
    assert_eq!(count, 2);
}

#[test]
fn unrelated_platforms_and_empty_arrays_never_match() {
    let forced = ParseOptions { format: Some(ID.into()), ..Default::default() };
    for path in [
        "chatgpt-parts", "cloud/empty/conversations.json", "cloud/chatgpt/conversations.json",
        "cloud/deepseek/conversations.json", "cloud/deepseek/v3.zip", "cloud/claude/combined.zip",
        "cloud/invalid/x-account.zip", "cloud/invalid/unknown-wrapper.zip",
    ] {
        let input = fixture(path);
        assert!(!Grok.detect(&input.stage().unwrap()).unwrap().matched, "{path}");
        assert_eq!(registry().parse(&input, &forced).unwrap_err().code, "format.unknown", "{path}");
    }
    for raw in [json!([]), json!({}), json!({"conversations":[{"id":"x","responses":[]}]}),
                json!({"conversations":[{"conversation":{"id":"x"},"responses":[{"message":"not wrapped"}]}]})] {
        assert!(!Grok.detect(&input(&raw)).unwrap().matched);
    }
    let doc = parse(&input(&json!({"conversations":[]})));
    assert!(doc.scope.contains("chats"));
    assert!(doc.entities.is_empty());
    let raw = Input::Bytes { name:"download.dat".into(), bytes:ORIGINAL.to_vec() };
    assert_eq!(registry().parse(&raw, &forced).unwrap().format, ID);
    let other = ParseOptions { format: Some("deepseek".into()), ..Default::default() };
    assert_eq!(registry().parse(&raw, &other).unwrap_err().code, "format.mismatch");
    assert_eq!(Grok.parse(&raw, &other).unwrap_err().code, "format.mismatch");
}

#[test]
fn unsupported_layouts_conflicts_and_unsafe_paths() {
    for (file, code) in [("xai-collision.zip", "archive.duplicate"), ("xai-misplaced-slash.zip", "archive.unsafe_path")] {
        let input = fixture(&format!("cloud/invalid/{file}"));
        assert_eq!(registry().parse(&input, &ParseOptions::default()).unwrap_err().code, code);
    }
    let inputs = Input::Files(vec![
        (format!("west/{BACKEND}"), ORIGINAL.to_vec()), (format!("east/{BACKEND}"), ORIGINAL.to_vec()),
    ]);
    let err = registry().detect(&inputs).unwrap_err();
    assert_eq!(err.code, "input.ambiguous_set");
    assert_eq!(err.diagnostics.len(), 2);
    assert!(!serde_json::to_string(&err).unwrap().contains("west"));
    let nested = Input::Files(vec![("unrelated.zip".into(), include_bytes!("../../../tests/fixtures/cloud/xai/asset-prefix.zip").to_vec())]);
    assert!(!Grok.detect(&nested).unwrap().matched);
    let mut root = source();
    root["conversations"][1]["responses"][0]["response"]["file_attachments"] = json!(["../sign"]);
    assert!(registry().parse(&input(&root), &ParseOptions::default()).is_err());
}

#[test]
fn malformed_later_records_and_graphs_never_produce_partial_imports() {
    for (pointer, value) in [
        ("/conversations/1/conversation/leaf_response_id", json!("map-q")),
        ("/conversations/1/conversation/id", json!("contradiction")),
        ("/conversations/1/responses/0/response/parent_response_id", json!("key-a")),
        ("/conversations/1/responses/1/response/conversation_id", json!("x-map")),
        ("/conversations/1/responses/1/response/_id", json!("key-q")),
        ("/conversations/1/responses/1/response/path", json!(["different"])),
        ("/conversations/1/responses/1/response/create_time", json!({"$date":{"$numberLong":"not-ms"}})),
        ("/conversations/1/responses/1/response/message", json!(42)),
        ("/conversations/1/responses/1/response/sender", json!(null)),
        ("/conversations/1/responses", json!({})),
        ("/tasks", json!({})),
    ] {
        let mut root = source();
        *root.pointer_mut(pointer).unwrap() = value;
        let error = registry().parse(&input(&root), &ParseOptions::default()).unwrap_err();
        assert!(matches!(error.code.as_str(), "input.invalid" | "input.conflict"), "{pointer}: {error}");
    }
    let mut bytes = ORIGINAL.to_vec();
    bytes.extend_from_slice(b" null");
    let malformed = Input::Bytes { name: BACKEND.into(), bytes };
    assert_eq!(registry().parse(&malformed, &ParseOptions::default()).unwrap_err().code, "input.invalid");
}

#[test]
fn importer_is_read_only() {
    let registry = registry();
    let formats = registry.formats();
    assert!(formats[0].capabilities.read && !formats[0].capabilities.write);
    let target = WriteOptions::new(ID);
    let error = registry.prepare(&Document::new(ID), None, &target).err().unwrap();
    assert_eq!(error.code, "format.read_only");
}
