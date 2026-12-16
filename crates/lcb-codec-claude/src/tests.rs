use super::*;
use lcb_core::{
    scoped_id, Blob, Codec, Detection, Document, Entity, Error, Input, Members, ParseOptions,
    Registry,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const C1: &str = "cc000000-0000-4000-8000-000000000001";
const C2: &str = "cc000000-0000-4000-8000-000000000002";
const C3: &str = "cc000000-0000-4000-8000-000000000003";
const P1: &str = "cb000000-0000-4000-8000-000000000001";
const M1: &str = "ce000000-0000-4000-8000-000000000001";
const M2: &str = "ce000000-0000-4000-8000-000000000002";
const M3: &str = "ce000000-0000-4000-8000-000000000003";
const M4: &str = "ce000000-0000-4000-8000-000000000004";
const M5: &str = "ce000000-0000-4000-8000-000000000005";
const MISSING: &str = "cf000000-0000-4000-8000-000000000001";
const VOICE: &str = "voice_recordings/ce000000-0000-4000-8000-000000000004.wav";

fn path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(relative)
}

fn fixture(relative: &str) -> Input {
    Input::Path(path(relative))
}

fn codec() -> Claude {
    Claude
}

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn parse(relative: &str) -> Result<Document, Error> {
    registry().parse(&fixture(relative), &ParseOptions::default())
}

fn parse_as(relative: &str, format: &str) -> Result<Document, Error> {
    registry().parse(
        &fixture(relative),
        &ParseOptions { format: Some(format.into()), password: None },
    )
}

fn parse_files(files: Vec<(String, Vec<u8>)>) -> Result<Document, Error> {
    codec().parse(&Input::Files(files), &ParseOptions::default())
}

fn bytes(relative: &str) -> Vec<u8> {
    std::fs::read(path(relative)).unwrap()
}

fn detect(relative: &str) -> Detection {
    codec().detect(&fixture(relative)).unwrap()
}

fn ids(doc: &Document) -> Vec<&str> {
    doc.of("conversation").map(|entity| entity.id.as_str()).collect()
}

fn messages<'a>(doc: &'a Document, cid: &str) -> Vec<&'a Entity> {
    let mut rows: Vec<&Entity> = doc
        .of("message")
        .filter(|entity| entity.data["conversation_id"] == cid)
        .collect();
    rows.sort_by_key(|entity| entity.data["position"].as_i64().unwrap_or(0));
    rows
}

fn message<'a>(doc: &'a Document, original: &str) -> &'a Entity {
    doc.of("message")
        .find(|entity| entity.data["original_id"] == original)
        .unwrap_or_else(|| panic!("message {original}"))
}

fn texts(entity: &Entity) -> Vec<&str> {
    entity.data["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect()
}

fn scoped(cid: &str, mid: &str) -> String {
    scoped_id(cid, mid)
}

/// Complete root-to-leaf message paths in source child order.
fn paths(doc: &Document, cid: &str) -> Vec<Vec<String>> {
    let rows = messages(doc, cid);
    let mut children: BTreeMap<&str, Vec<&Entity>> = BTreeMap::new();
    for row in &rows {
        children
            .entry(row.data["parent_id"].as_str().unwrap_or(""))
            .or_default()
            .push(row);
    }
    fn walk(
        key: &str,
        children: &BTreeMap<&str, Vec<&Entity>>,
        prefix: &mut Vec<String>,
        out: &mut Vec<Vec<String>>,
    ) {
        let Some(list) = children.get(key) else {
            return;
        };
        for row in list {
            prefix.push(row.data["original_id"].as_str().unwrap_or_default().to_owned());
            if children.contains_key(row.id.as_str()) {
                walk(row.id.as_str(), children, prefix, out);
            } else {
                out.push(prefix.clone());
            }
            prefix.pop();
        }
    }
    let mut out = Vec::new();
    walk("", &children, &mut Vec::new(), &mut out);
    out
}

fn volume(files: &[(&str, &[u8])]) -> Vec<u8> {
    let members: Members = files
        .iter()
        .map(|(name, bytes)| ((*name).to_owned(), Blob::from(bytes.to_vec())))
        .collect();
    lcb_storage::pack(&members, &[]).unwrap().bytes().unwrap()
}

fn conversation(id: &str, message: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "uuid": id,
        "name": "Volume record",
        "chat_messages": [{
            "uuid": message,
            "sender": "human",
            "text": text,
            "created_at": "2026-01-01T00:00:00.000000Z",
            "content": [],
            "attachments": [],
            "files": []
        }]
    }]))
    .unwrap()
}

#[test]
fn combined_zip_and_directory_share_one_projection() {
    let archive = parse("cloud/claude/combined.zip").unwrap();
    let directory = parse("cloud/claude/combined").unwrap();
    assert_eq!(archive.format, "claude");
    assert_eq!(ids(&archive), vec![C1, C2]);
    assert_eq!(ids(&directory), vec![C1, C2]);
    assert_eq!(archive.of("message").count(), 5);
    assert_eq!(archive.entities, directory.entities, "archive and directory differ");
    assert!(archive.diagnostics.iter().any(|item| item.code == "source_file_missing"));
    assert!(!archive
        .diagnostics
        .iter()
        .any(|item| item.code == "source_completeness_unknown"));

    let first = archive.find("conversation", C1).unwrap();
    assert_eq!(first.data["title"], "Lantern records");
    assert_eq!(first.data["summary"], "Two plans for the lantern room.");
    assert_eq!(first.data["starred"], true);
    assert_eq!(first.data["model"], "claude-sonnet-4-5");
    assert_eq!(first.data["project_id"], P1);
    assert_eq!(first.data["active_node_id"], scoped(C1, M3));
    assert_eq!(first.data["created_ms"], 1767225602000_i64);
    assert_eq!(first.data["updated_us"], 1767225615000123_i64);
    assert!(first.data["native"]["chat_messages"].is_null());
    assert_eq!(first.data["source_member"], "conversations.json");

    let second = archive.find("conversation", C2).unwrap();
    assert_eq!(second.data["title"], "Morning record");
    assert!(second.data["active_node_id"].is_null());
    assert!(second.data["summary"].is_null());

    let m1 = message(&archive, M1);
    assert_eq!(m1.id, scoped(C1, M1));
    assert_eq!(m1.data["role"], "user");
    assert_eq!(m1.data["sender"], "human");
    assert!(m1.data["parent_id"].is_null());
    assert_eq!(m1.data["position"], 0);
    assert_eq!(texts(m1), vec!["Draft a closing note."]);
    let attachment = &m1.data["parts"][1];
    assert_eq!(attachment["name"], "requirements.txt");
    assert_eq!(attachment["metadata"]["size"], 120);
    assert_eq!(attachment["unavailable"], true);
    assert_eq!(attachment["asset_id"], MISSING);

    let m2 = message(&archive, M2);
    assert_eq!(m2.data["role"], "assistant");
    assert_eq!(m2.data["parent_id"], scoped(C1, M1));
    assert_eq!(texts(m2), vec!["Use a paper reminder."]);

    let m3 = message(&archive, M3);
    let parts = m3.data["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 5);
    assert_eq!(parts[0]["kind"], "reasoning");
    assert_eq!(parts[0]["text"], "The lock comes last.");
    assert_eq!(parts[1]["text"], "Lights off. ");
    assert_eq!(parts[2]["call_id"], "tool-lamp");
    assert_eq!(parts[2]["name"], "artifacts");
    assert_eq!(parts[2]["artifact_id"], "lamp-note");
    assert_eq!(parts[3]["call_id"], "tool-lamp");
    assert_eq!(parts[3]["output"][0]["text"], "Card created.");
    assert_eq!(parts[4]["text"], "Lock the door.");
    assert_eq!(parts[4]["metadata"]["citations"][0]["url"], "https://example.invalid/lock");

    assert_eq!(
        paths(&archive, C1),
        vec![
            vec![M1.to_owned(), M2.to_owned()],
            vec![M1.to_owned(), M3.to_owned()],
        ]
    );
    assert_eq!(paths(&archive, C2), vec![vec![M4.to_owned(), M5.to_owned()]]);

    // Conversation two keeps the flat text and the staged voice recording.
    let m4 = message(&archive, M4);
    assert_eq!(texts(m4), vec!["What is first?"]);
    assert_eq!(m4.data["parts"][1]["kind"], "audio");
    assert_eq!(m4.data["parts"][1]["asset_id"], VOICE);
    assert_eq!(texts(message(&archive, M5)), vec!["Unlock the door."]);

    let project = archive.find("project", P1).unwrap();
    assert_eq!(project.data["name"], "Lantern room");
    assert_eq!(project.data["private"], true);
    assert_eq!(project.data["description"], "Opening and closing procedures.");
    assert_eq!(project.data["prompt_template"], "Use short checklist items.");
    assert!(project.data["native"]["docs"].is_null());
    let document = archive
        .find("document", "cd000000-0000-4000-8000-000000000001")
        .unwrap();
    assert_eq!(document.data["project_id"], P1);
    assert_eq!(document.data["name"], "shift.txt");
    assert_eq!(document.data["content"], "Morning shift starts at 07:30.");

    let memories: Vec<&Entity> = archive.of("memory_entry").collect();
    assert_eq!(memories.len(), 3);
    let account = memories.iter().find(|item| item.data["claude_scope"] == "account").unwrap();
    assert_eq!(account.data["scope"], "global");
    assert_eq!(account.data["text"], "Give times in 24-hour format.");
    let project_memory = memories.iter().find(|item| item.data["claude_scope"] == "project").unwrap();
    assert_eq!(project_memory.data["project_id"], P1);
    assert_eq!(project_memory.data["text"], "Use the north entrance.");
    let file = memories.iter().find(|item| item.data["claude_scope"] == "file").unwrap();
    assert_eq!(file.data["path"], "/profile.md");
    assert_eq!(file.data["updated_at"], "2026-01-01T00:00:16.000123Z");
    assert_eq!(file.data["updated_us"], 1767225616000123_i64);

    let card = archive
        .find("artifact", "cb000000-0000-4000-8000-000000000002")
        .unwrap();
    assert_eq!(card.data["title"], "Safety card");
    assert_eq!(card.data["url"], "https://example.invalid/artifacts/card");
    let created = archive.find("artifact", "lamp-note").unwrap();
    assert_eq!(created.data["kind"], "artifact");
    assert_eq!(created.data["payload"]["title"], "Closing card");
    assert_eq!(created.data["payload"]["content"], "# Close\n\nLamp off, then lock.\n");

    let voice = archive.find("asset", VOICE).unwrap();
    assert_eq!(voice.data["size"], 684);
    assert_eq!(
        archive.assets[VOICE].sha256().unwrap(),
        "f7192a5bf71df516bd7087f58b0ded8ec436a44da8f6ca5dd52c06c75420c4b7"
    );
    let missing = archive.find("asset", MISSING).unwrap();
    assert_eq!(missing.data["unavailable"], true);
    assert_eq!(missing.data["name"], "requirements.txt");
    assert_eq!(missing.data["size"], 120);
    assert!(!archive.assets.contains_key(MISSING));

    assert_eq!(archive.native["out_of_scope_counts"]["account"], 1);
    assert!(archive
        .diagnostics
        .iter()
        .any(|item| item.code == "source_out_of_scope" && item.category == "account"));
    let serialized = serde_json::to_string(&archive.entities).unwrap()
        + &serde_json::to_string(&archive.native).unwrap();
    assert!(!serialized.contains("account-canary@example.invalid"));
    assert!(archive.scope.contains("chats"));
    assert!(archive.scope.contains("memories"));
    assert!(archive.scope.contains("files"));
}

#[test]
fn standalone_conversations_record_unknown_completeness() {
    let doc = parse("cloud/claude/combined/conversations.json").unwrap();
    assert_eq!(ids(&doc), vec![C1, C2]);
    assert_eq!(doc.of("message").count(), 5);
    assert_eq!(doc.of("project").count(), 0);
    assert_eq!(doc.of("memory_entry").count(), 0);
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
    // The project reference survives even though its record is absent.
    assert_eq!(doc.find("conversation", C1).unwrap().data["project_id"], P1);
}

#[test]
fn standalone_projects_keep_documents_without_a_chat_domain() {
    let doc = parse("cloud/claude/combined/projects.json").unwrap();
    assert!(ids(&doc).is_empty());
    assert!(!doc.scope.contains("chats"));
    assert_eq!(doc.of("project").count(), 1);
    assert_eq!(doc.of("document").count(), 1);
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
    let project = doc.find("project", P1).unwrap();
    assert_eq!(project.data["name"], "Lantern room");
    assert_eq!(project.data["private"], true);
    assert_eq!(project.data["prompt_template"], "Use short checklist items.");
}

#[test]
fn standalone_memories_cover_all_three_scopes() {
    let doc = parse("cloud/claude/combined/memories.json").unwrap();
    assert!(ids(&doc).is_empty());
    assert!(!doc.scope.contains("chats"));
    assert!(doc.scope.contains("memories"));
    let memories: Vec<&Entity> = doc.of("memory_entry").collect();
    assert_eq!(memories.len(), 3);
    let mut scopes: Vec<&str> = memories
        .iter()
        .map(|item| item.data["claude_scope"].as_str().unwrap())
        .collect();
    scopes.sort_unstable();
    assert_eq!(scopes, vec!["account", "file", "project"]);
    assert!(memories.iter().all(|item| item.data["scope"] == "global"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
}

#[test]
fn standalone_artifacts_and_users_are_not_conversations() {
    let doc = parse("cloud/claude/combined/artifacts.json").unwrap();
    assert!(ids(&doc).is_empty());
    let card = doc.find("artifact", "cb000000-0000-4000-8000-000000000002").unwrap();
    assert_eq!(card.data["title"], "Safety card");
    assert_eq!(card.data["url"], "https://example.invalid/artifacts/card");

    let users = fixture("cloud/claude/combined/users.json");
    assert!(!codec().detect(&users).unwrap().matched);
    assert_eq!(
        codec().parse(&users, &ParseOptions::default()).unwrap_err().code,
        "format.mismatch"
    );
    assert_eq!(
        registry().parse(&users, &ParseOptions::default()).unwrap_err().code,
        "format.unknown"
    );
}

#[test]
fn project_snapshot_builds_a_conversation_and_a_minimal_project() {
    let doc = parse("cloud/claude/project-snapshot.json").unwrap();
    assert_eq!(ids(&doc), vec![C3]);
    assert_eq!(doc.of("message").count(), 2);
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
    let conversation = doc.find("conversation", C3).unwrap();
    assert_eq!(conversation.data["title"], "Shift snapshot");
    assert_eq!(conversation.data["project_id"], P1);
    assert!(conversation.data["active_node_id"].is_null());
    assert!(conversation.data["native"]["messages"].is_null());

    let project = doc.find("project", P1).unwrap();
    assert_eq!(project.data["name"], "Lantern room");

    let question = message(&doc, "ce000000-0000-4000-8000-000000000007");
    assert_eq!(question.data["role"], "user");
    assert_eq!(texts(question), vec!["When does the morning shift start?"]);
    let answer = message(&doc, "ce000000-0000-4000-8000-000000000008");
    assert_eq!(answer.data["role"], "assistant");
    assert_eq!(answer.data["parent_id"], scoped(C3, "ce000000-0000-4000-8000-000000000007"));
    assert_eq!(answer.data["input_tokens"], 22);
    assert_eq!(texts(answer), vec!["At 07:30."]);
    let tool = &answer.data["parts"][0];
    assert_eq!(tool["call_id"], "shift-tool");
    assert_eq!(tool["name"], "shift_lookup");
    assert_eq!(tool["output"][0]["text"], "Morning shift");
    assert_eq!(paths(&doc, C3), vec![vec![
        "ce000000-0000-4000-8000-000000000007".to_owned(),
        "ce000000-0000-4000-8000-000000000008".to_owned(),
    ]]);
}

#[test]
fn numbered_volumes_keep_their_own_namespace() {
    let doc = parse("cloud/claude/numbered").unwrap();
    assert_eq!(ids(&doc), vec![C1, C2]);
    assert_eq!(doc.of("message").count(), 5);
    let first = doc.find("conversation", C1).unwrap();
    assert_eq!(first.data["source_member"], "conversations-000.zip!/conversations.json");
    assert!(first.data["additional_sources"].is_null());
    assert!(!doc
        .diagnostics
        .iter()
        .any(|item| item.code == "source_completeness_unknown"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
}

#[test]
fn manifest_volumes_flatten_every_declared_record() {
    let doc = parse("cloud/claude/volumes").unwrap();
    assert_eq!(ids(&doc), vec![C1, C2]);
    assert_eq!(doc.of("message").count(), 5);
    assert_eq!(doc.of("project").count(), 1);
    assert_eq!(doc.of("memory_entry").count(), 3);
    assert!(!doc
        .diagnostics
        .iter()
        .any(|item| item.code == "source_completeness_unknown"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
    let first = doc.find("conversation", C1).unwrap();
    assert_eq!(first.data["source_member"], "conversations-000.zip!/conversations.json");
    let additional = first.data["additional_sources"].as_array().unwrap();
    assert_eq!(additional.len(), 1);
    assert_eq!(
        additional[0]["member"],
        "conversations-001.zip!/conversations.json"
    );
}

#[test]
fn an_isolated_volume_is_a_complete_input_with_unknown_completeness() {
    let doc = parse("cloud/claude/numbered/conversations-001.zip").unwrap();
    assert_eq!(ids(&doc), vec![C2]);
    assert_eq!(doc.of("message").count(), 2);
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
}

#[test]
fn a_conversation_without_a_selected_leaf_keeps_every_path() {
    let doc = parse("cloud/claude/no-selection.json").unwrap();
    assert_eq!(ids(&doc), vec![C1]);
    assert_eq!(doc.of("message").count(), 3);
    assert!(doc.find("conversation", C1).unwrap().data["active_node_id"].is_null());
    assert_eq!(
        paths(&doc, C1),
        vec![
            vec![M1.to_owned(), M2.to_owned()],
            vec![M1.to_owned(), M3.to_owned()],
        ]
    );
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_file_missing"));
}

#[test]
fn a_missing_manifest_volume_is_rejected() {
    let error = parse("cloud/invalid/missing-volume").unwrap_err();
    assert_eq!(error.code, "input.missing_part");
    assert!(error
        .diagnostics
        .iter()
        .any(|item| item.detail == "conversations-001.zip"));
}

#[test]
fn a_differing_duplicate_conversation_is_a_conflict() {
    let error = parse("cloud/invalid/conflict").unwrap_err();
    assert_eq!(error.code, "input.conflict");
}

#[test]
fn unrelated_roots_are_ambiguous() {
    let error = parse("cloud/invalid/ambiguous").unwrap_err();
    assert_eq!(error.code, "input.ambiguous_set");
    let details: Vec<&str> = error.diagnostics.iter().map(|item| item.detail.as_str()).collect();
    assert!(details.contains(&"north/conversations.json"), "{details:?}");
    assert!(details.contains(&"south/conversations.json"), "{details:?}");

    // Selecting one subtree resolves the ambiguity.
    let doc = parse("cloud/invalid/ambiguous/north").unwrap();
    assert_eq!(ids(&doc), vec![C2]);
}

#[test]
fn two_representations_of_one_category_are_ambiguous() {
    let input = Input::Files(vec![
        (
            "conversations.json".into(),
            bytes("cloud/claude/combined/conversations.json"),
        ),
        (
            "conversations-000.zip".into(),
            bytes("cloud/claude/numbered/conversations-000.zip"),
        ),
    ]);
    let error = codec().parse(&input, &ParseOptions::default()).unwrap_err();
    assert_eq!(error.code, "input.ambiguous_set");
    let details: Vec<&str> = error.diagnostics.iter().map(|item| item.detail.as_str()).collect();
    assert!(details.contains(&"conversations.json"), "{details:?}");
    assert!(details.contains(&"conversations-000.zip"), "{details:?}");
}

#[test]
fn a_numbering_gap_is_a_missing_part() {
    let input = Input::Files(vec![
        (
            "conversations-000.zip".into(),
            bytes("cloud/claude/numbered/conversations-000.zip"),
        ),
        (
            "conversations-002.zip".into(),
            bytes("cloud/claude/numbered/conversations-001.zip"),
        ),
    ]);
    let error = codec().parse(&input, &ParseOptions::default()).unwrap_err();
    assert_eq!(error.code, "input.missing_part");
    assert!(error
        .diagnostics
        .iter()
        .any(|item| item.detail == "conversations-001.zip"));
}

#[test]
fn unsafe_and_inconsistent_manifests_are_invalid() {
    let conversations = bytes("cloud/claude/combined/conversations.json");
    let volume = bytes("cloud/claude/numbered/conversations-000.zip");
    let cases: Vec<(Value, Vec<(String, Vec<u8>)>)> = vec![
        (
            json!({"version": "1.0", "total_files": 1,
                   "data_files": [{"category": "conversations", "filename": "../conversations.json"}]}),
            vec![("conversations.json".into(), conversations.clone())],
        ),
        (
            json!({"version": "1.0", "total_files": 2,
                   "data_files": [{"category": "conversations", "filename": "conversations-000.zip"}]}),
            vec![("conversations-000.zip".into(), volume.clone())],
        ),
        (
            json!({"version": "1.0", "total_files": 1,
                   "data_files": [{"category": "projects", "filename": "conversations-000.zip"}]}),
            vec![("conversations-000.zip".into(), volume.clone())],
        ),
        (
            json!({"version": "1.0", "total_files": 2,
                   "data_files": [
                       {"category": "conversations", "filename": "conversations-000.zip"},
                       {"category": "conversations", "filename": "CONVERSATIONS-000.ZIP"}]}),
            vec![("conversations-000.zip".into(), volume.clone())],
        ),
    ];
    for (manifest, mut files) in cases {
        files.push(("manifest.json".into(), serde_json::to_vec(&manifest).unwrap()));
        let error = codec()
            .parse(&Input::Files(files), &ParseOptions::default())
            .unwrap_err();
        assert_eq!(error.code, "input.invalid", "{manifest}");
    }
}

#[test]
fn account_only_sidecars_never_fingerprint_claude() {
    let users = bytes("cloud/claude/combined/users.json");
    let input = Input::Files(vec![
        ("users.json".into(), users.clone()),
        ("account/details.json".into(), br#"[{"email":"north@example.invalid"}]"#.to_vec()),
        ("billing/invoice.json".into(), br#"[{"total":0}]"#.to_vec()),
        ("login/sessions.json".into(), br#"[{"device":"laptop"}]"#.to_vec()),
    ]);
    assert!(!codec().detect(&input).unwrap().matched);
    assert_eq!(
        registry().detect(&input).unwrap_err().code,
        "format.unknown"
    );
}

#[test]
fn privacy_sidecars_are_counted_and_never_imported() {
    let input = Input::Files(vec![
        (
            "conversations.json".into(),
            bytes("cloud/claude/combined/conversations.json"),
        ),
        ("users.json".into(), bytes("cloud/claude/combined/users.json")),
        ("account/details.json".into(), br#"[{"email":"north@example.invalid"}]"#.to_vec()),
        ("billing/invoice.json".into(), br#"[{"total":0}]"#.to_vec()),
    ]);
    let doc = codec().parse(&input, &ParseOptions::default()).unwrap();
    assert_eq!(doc.native["out_of_scope_counts"]["account"], 2);
    assert_eq!(doc.native["out_of_scope_counts"]["billing"], 1);
    let serialized = serde_json::to_string(&doc.entities).unwrap()
        + &serde_json::to_string(&doc.native).unwrap();
    assert!(!serialized.contains("north@example.invalid"));
    assert!(doc.diagnostics.iter().any(|item| {
        item.code == "source_out_of_scope" && item.category == "account" && item.count == 2
    }));
}

#[test]
fn multi_volume_media_members_merge_by_bytes_and_conflict_otherwise() {
    let same = Input::Files(vec![
        (
            "conversations-000.zip".into(),
            volume(&[
                ("conversations.json", &conversation(C1, M1, "First")),
                ("files/notes.txt", b"shared"),
            ]),
        ),
        (
            "conversations-001.zip".into(),
            volume(&[
                ("conversations.json", &conversation(C2, M4, "Second")),
                ("files/notes.txt", b"shared"),
            ]),
        ),
    ]);
    let doc = codec().parse(&same, &ParseOptions::default()).unwrap();
    assert_eq!(ids(&doc), vec![C1, C2]);
    let assets: Vec<&Entity> = doc.of("asset").collect();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].data["entry"], "files/notes.txt");
    assert_eq!(doc.assets.len(), 1);
    assert_eq!(
        assets[0].id,
        "conversations-000.zip!/files/notes.txt"
    );

    let different = Input::Files(vec![
        (
            "conversations-000.zip".into(),
            volume(&[
                ("conversations.json", &conversation(C1, M1, "First")),
                ("files/notes.txt", b"shared"),
            ]),
        ),
        (
            "conversations-001.zip".into(),
            volume(&[
                ("conversations.json", &conversation(C2, M4, "Second")),
                ("files/notes.txt", b"changed"),
            ]),
        ),
    ]);
    assert_eq!(
        codec().parse(&different, &ParseOptions::default()).unwrap_err().code,
        "input.conflict"
    );
}

#[test]
fn duplicate_conversations_in_volumes_must_be_identical() {
    let first = conversation(C1, M1, "Same");
    let input = Input::Files(vec![
        (
            "conversations-000.zip".into(),
            volume(&[("conversations.json", &first)]),
        ),
        (
            "conversations-001.zip".into(),
            volume(&[("conversations.json", &first)]),
        ),
    ]);
    let doc = codec().parse(&input, &ParseOptions::default()).unwrap();
    assert_eq!(ids(&doc), vec![C1]);
    assert_eq!(doc.of("message").count(), 1);
    assert_eq!(
        doc.find("conversation", C1).unwrap().data["additional_sources"][0]["member"],
        "conversations-001.zip!/conversations.json"
    );

    let changed = conversation(C1, M1, "Changed");
    let input = Input::Files(vec![
        (
            "conversations-000.zip".into(),
            volume(&[("conversations.json", &first)]),
        ),
        (
            "conversations-001.zip".into(),
            volume(&[("conversations.json", &changed)]),
        ),
    ]);
    assert_eq!(
        codec().parse(&input, &ParseOptions::default()).unwrap_err().code,
        "input.conflict"
    );
}

#[test]
fn empty_arrays_need_an_explicit_format() {
    let empty = fixture("cloud/empty/conversations.json");
    let hit = codec().detect(&empty).unwrap();
    assert!(hit.matched);
    assert!(hit.shared);
    assert_eq!(hit.container, "empty");
    assert_eq!(
        codec().parse(&empty, &ParseOptions::default()).unwrap_err().code,
        "format.ambiguous"
    );
    assert_eq!(
        registry().parse(&empty, &ParseOptions::default()).unwrap_err().code,
        "format.ambiguous"
    );
    let doc = parse_as("cloud/empty/conversations.json", "claude").unwrap();
    assert_eq!(doc.format, "claude");
    assert!(doc.of("conversation").next().is_none());
    assert!(doc.scope.contains("chats"));
    assert!(doc.diagnostics.iter().any(|item| item.code == "source_completeness_unknown"));
}

#[test]
fn other_products_and_account_records_do_not_match() {
    for relative in [
        "cloud/chatgpt/conversations.json",
        "cloud/deepseek/conversations.json",
        "cloud/deepseek/v3",
        "cloud/deepseek/v3.zip",
        "cloud/xai/asset-prefix.zip",
        "cloud/invalid/unknown/conversations.json",
        "cloud/invalid/unknown/manifest.json",
        "cloud/invalid/unknown-wrapper.zip",
        "cloud/invalid/contradictory.zip",
        "cloud/invalid/shard-gap.zip",
        "cloud/invalid/x-account.zip",
        "cloud/invalid/rejected-manifest.zip",
        "cloud/claude/combined/users.json",
    ] {
        let hit = codec().detect(&fixture(relative)).unwrap();
        assert!(!hit.matched, "{relative}");
    }
    let error = codec().detect(&fixture("cloud/invalid/ambiguous")).unwrap_err();
    assert_eq!(error.code, "input.ambiguous_set");
}

#[test]
fn a_record_with_two_fingerprints_still_supplies_claude_evidence() {
    // Registry decides the ambiguity against ChatGPT; this codec must not hide
    // the Claude half of the same record.
    let doc = parse("cloud/invalid/overlapping-fingerprints.json").unwrap();
    assert_eq!(ids(&doc), vec![C2]);
    assert_eq!(doc.of("message").count(), 2);
}

#[test]
fn detection_reports_the_selected_container() {
    assert_eq!(detect("cloud/claude/combined.zip").container, "archive");
    assert_eq!(detect("cloud/claude/combined").container, "archive");
    assert_eq!(detect("cloud/claude/numbered").container, "volumes");
    assert_eq!(detect("cloud/claude/volumes").container, "volumes");
    assert_eq!(
        detect("cloud/claude/project-snapshot.json").container,
        "project_snapshot"
    );
    assert_eq!(
        detect("cloud/claude/combined/conversations.json").container,
        "json"
    );
    assert_eq!(detect("cloud/empty/conversations.json").container, "empty");
}

#[test]
fn a_project_snapshot_requires_its_project_shape() {
    let input = Input::Bytes {
        name: "project-snapshot.json".into(),
        bytes: serde_json::to_vec(&json!({"project": {}})).unwrap(),
    };
    assert!(!codec().detect(&input).unwrap().matched);
    let input = Input::Bytes {
        name: "random.json".into(),
        bytes: serde_json::to_vec(&json!({"messages": [{"uuid": "m"}]})).unwrap(),
    };
    assert!(!codec().detect(&input).unwrap().matched);
}

#[test]
fn unsafe_member_names_are_rejected_before_parsing() {
    let error = codec()
        .parse(
            &Input::Files(vec![("../conversations.json".into(), bytes("cloud/claude/combined/conversations.json"))]),
            &ParseOptions::default(),
        )
        .unwrap_err();
    assert!(error.code.starts_with("archive."), "{}", error.code);
}

#[test]
fn values_are_json_and_never_duplicate_identities() {
    let doc = parse("cloud/claude/combined.zip").unwrap();
    doc.validate().unwrap();
    for entity in &doc.entities {
        assert!(entity.data.is_object(), "{} {}", entity.kind, entity.id);
        assert!(!entity.id.trim().is_empty());
    }
    let mut seen = std::collections::HashSet::new();
    for entity in &doc.entities {
        assert!(seen.insert((entity.kind.clone(), entity.id.clone())), "{} {}", entity.kind, entity.id);
    }
    assert!(doc.entities.iter().any(|entity| entity.kind == "asset"));
    assert!(doc.entities.iter().any(|entity| entity.kind == "artifact"));
    assert!(doc.entities.iter().any(|entity| entity.kind == "memory_entry"));
    assert!(doc.entities.iter().any(|entity| entity.kind == "project"));
    assert!(doc.entities.iter().any(|entity| entity.kind == "document"));
    let kinds: Vec<&str> = doc.entities.iter().map(|entity| entity.kind.as_str()).collect();
    assert!(!kinds.iter().any(|kind| *kind == "user" || *kind == "account"));
}

#[test]
fn snapshot_accepts_message_roles_and_preserves_branch_selection() {
    let snapshot = json!({
        "uuid": C1, "project": {"uuid": P1, "name": "Project"},
        "model": "claude", "is_starred": true, "current_leaf_message_uuid": M2,
        "messages": [
            {"uuid": M1, "role": "user", "content": {"content": "Question"}},
            {"uuid": M2, "sender": "assistant", "parent_message_uuid": M1,
             "updated_at": "2026-01-01T00:00:01Z", "text": "First answer",
             "content": {"contentBlocks": [{"type":"thinking", "thinking":"Planning"}]}},
            {"uuid": M3, "role": "assistant", "parent_message_uuid": M1,
             "content": {"content": [{"type":"text", "text":"Second answer"}]}}
        ]
    });
    let doc = parse_files(vec![("project-snapshot.json".into(), serde_json::to_vec(&snapshot).unwrap())]).unwrap();
    let conversation = &doc.find("conversation", C1).unwrap().data;
    assert_eq!(conversation["model"], "claude");
    assert_eq!(conversation["starred"], true);
    assert_eq!(conversation["active_node_id"], scoped(C1, M2));
    assert_eq!(message(&doc, M2).data["sender"], "assistant");
    assert_eq!(message(&doc, M2).data["updated_ms"], 1767225601000_i64);
    assert_eq!(message(&doc, M2).data["parts"][1]["text"], "First answer");
    assert_eq!(message(&doc, M3).data["parent_id"], scoped(C1, M1));
    assert_eq!(texts(message(&doc, M3)), ["Second answer"]);
}

#[test]
fn same_named_missing_attachments_keep_their_file_identities() {
    let rows = json!([{"uuid": C1, "chat_messages": [
        {"uuid": M1, "sender":"human", "files":[{"file_uuid":"old", "file_name":"notes.txt"}]},
        {"uuid": M2, "sender":"human",
         "attachments":[{"file_uuid":"one", "file_name":"notes.txt", "extracted_content":"excerpt"}],
         "files":[{"file_uuid":"two", "file_name":"notes.txt"}]}
    ]}]);
    let doc = parse_files(vec![("conversations.json".into(), serde_json::to_vec(&rows).unwrap())]).unwrap();
    let parts = &message(&doc, M2).data["parts"];
    assert_eq!(parts[0]["asset_id"], "one");
    assert_eq!(parts[0]["metadata"]["extracted_content"], "excerpt");
    assert_eq!(parts[1]["asset_id"], "two");
    assert!(parts[1]["metadata"]["extracted_content"].is_null());
    assert_eq!(doc.find("asset", "old").unwrap().data["message_id"], scoped(C1, M1));
}

#[test]
fn volume_uploads_keep_bytes_even_when_named_like_export_records() {
    let rows = json!([{"uuid": C1, "chat_messages": [{
        "uuid": M1, "sender":"human", "content":[
            {"type":"tool_result", "content":[{"type":"document", "path":"files/conversations.json"}]}
        ],
        "files":[{"file_uuid":"image-id", "file_name":"photo.png"}]
    }]}]);
    let input = volume(&[
        ("conversations.json", &serde_json::to_vec(&rows).unwrap()),
        ("files/conversations.json", b"[42]"),
        ("files/image-id", b"image"),
    ]);
    let doc = parse_files(vec![("conversations-000.zip".into(), input)]).unwrap();
    let parts = &message(&doc, M1).data["parts"];
    let upload = parts[0]["output"][0]["asset_id"].as_str().unwrap();
    assert_eq!(doc.read_asset(upload, 0, 4).unwrap(), b"[42]");
    assert_eq!(doc.read_asset(parts[1]["asset_id"].as_str().unwrap(), 0, 5).unwrap(), b"image");
    assert_eq!(parts[1]["kind"], "image");
    assert_eq!(parts[1]["name"], "photo.png");
}

#[test]
fn unpadded_volume_numbers_determine_conversation_order() {
    let doc = parse_files(vec![
        ("conversations-10.zip".into(), volume(&[("conversations.json", &conversation(C2, M2, "Later"))])),
        ("conversations-9.zip".into(), volume(&[("conversations.json", &conversation(C1, M1, "Earlier"))])),
    ]).unwrap();
    assert_eq!(ids(&doc), [C1, C2]);
}

#[test]
fn non_sentinel_uuid_keeps_its_parent_and_selection_links() {
    let parent = "00000000-0000-7000-8000-000000000000";
    let rows = json!([{"uuid": C1, "current_leaf_message_uuid": parent, "chat_messages": [
        {"uuid": parent, "sender":"human", "text":"Question", "parent_message_uuid":"00000000-0000-0000-0000-000000000000"},
        {"uuid": M2, "sender":"assistant", "text":"Answer", "parent_message_uuid":parent}
    ]}]);
    let doc = parse_files(vec![("conversations.json".into(), serde_json::to_vec(&rows).unwrap())]).unwrap();
    assert_eq!(doc.find("conversation", C1).unwrap().data["active_node_id"], scoped(C1, parent));
    assert_eq!(message(&doc, M2).data["parent_id"], scoped(C1, parent));
}
