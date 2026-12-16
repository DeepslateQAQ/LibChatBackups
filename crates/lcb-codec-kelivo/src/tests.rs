use super::*;
use lcb_core::{Archive, Edit, Entity};
use serde_json::json;
use std::path::Path;

fn registry() -> Registry {
    let mut registry = Registry::new();
    register(&mut registry).unwrap();
    registry
}

fn historical(file: &str) -> Input {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/historical").join(file);
    Input::Path(path)
}

fn with_manifest(files: &Members, edit: impl FnOnce(&mut Value)) -> Input {
    let mut copy = files.clone();
    let mut manifest = copy[MANIFEST].json().unwrap();
    edit(&mut manifest);
    copy.insert(MANIFEST.into(), Blob::from(serde_json::to_vec(&manifest).unwrap()));
    Input::Staged(copy)
}

#[test]
fn archives_use_client_evidence_not_the_shared_schema() {
    let registry = registry();
    for id in ["kelivo", "cuplivo"] {
        let input = historical(&format!("{id}-drift3.zip"));
        let hits = registry.detect(&input).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id);
        assert_eq!(hits[0].schema_version, Some(3));
        let doc = registry.parse(&input, &ParseOptions::default()).unwrap();
        assert_eq!(doc.format, id);
        assert!(doc.scope.contains("chats"));
        assert!(!doc.scope.contains("creations"));
        assert_eq!(doc.of("conversation").count(), 2);
        assert_eq!(doc.of("message").count(), 6);
    }
    let files = historical("kelivo-drift3.zip").members().unwrap();
    let shared = with_manifest(&files, |m| m["appVersion"] = "unknown".into());
    let hits = registry.detect(&shared).unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.shared));
    let doc = registry.parse(&shared, &ParseOptions::default()).unwrap();
    assert!(doc.native["producer"].is_null());
    assert!(doc.diagnostics.iter().any(|d| d.code == "producer_unknown"));
}

#[test]
fn foreign_manifest_does_not_claim_a_client() {
    let input = Input::Files(vec![(MANIFEST.into(), br#"{"export_format_version":3}"#.to_vec())]);
    assert_eq!(registry().detect(&input).unwrap_err().code, "format.unknown");
    let empty = Input::Files(vec![(SETTINGS.into(), b"{}".to_vec())]);
    assert_eq!(registry().detect(&empty).unwrap_err().code, "format.unknown");
}

#[test]
fn reject_damaged_inventory_scope_and_database_even_if_forced() {
    let registry = registry();
    let files = historical("kelivo-drift3.zip").members().unwrap();
    let options = ParseOptions { format: Some("kelivo".into()), ..Default::default() };
    for broken in [
        with_manifest(&files, |m| m["entries"][SETTINGS]["bytes"] = 1.into()),
        with_manifest(&files, |m| m["entries"][DATABASE]["sha256"] = "0".repeat(64).into()),
        with_manifest(&files, |m| m["entries"]["upload/note.txt"]["sha256"] = Value::Null),
        with_manifest(&files, |m| m["database"]["messageCount"] = 2.into()),
        with_manifest(&files, |m| m["database"]["schemaVersion"] = 5.into()),
        with_manifest(&files, |m| m["scope"]["chats"] = false.into()),
        with_manifest(&files, |m| m["scope"]["providers"] = Value::Null),
        with_manifest(&files, |m| m["businessEntityRowIds"]["assistants_v1"] = json!([1])),
        with_manifest(&files, |m| m["payloadKind"] = "settings-only".into()),
        with_manifest(&files, |m| m["includeFiles"] = false.into()),
    ] {
        assert!(registry.parse(&broken, &options).is_err());
    }
    let mut extra = files.clone();
    extra.insert("upload/other.txt".into(), Blob::from(vec![1]));
    assert!(registry.parse(&Input::Staged(extra), &options).is_err());
    let mut mixed = files;
    mixed.insert(JSON.into(), Blob::from(b"{}".to_vec()));
    assert_eq!(registry.detect(&Input::Staged(mixed)).unwrap_err().code, "format.ambiguous");
}

#[test]
fn forward_compatibility_requires_declaration_and_reports_members() {
    let mut files = historical("kelivo-settings.zip").members().unwrap();
    let registry = registry();
    let bad = with_manifest(&files, |m| {
        m["formatVersion"] = 8.into();
        m.as_object_mut().unwrap().remove("minimumReadableFormatVersion");
    });
    assert_eq!(registry.detect(&bad).unwrap_err().code, "format.unsupported_version");
    let blob = Blob::from(vec![1,2,3]);
    let entry = json!({"sha256":blob.sha256().unwrap(), "bytes":blob.len()});
    files.insert("future/opaque.bin".into(), blob);
    let readable = with_manifest(&files, |m| {
        m["formatVersion"] = 8.into();
        m["entries"]["future/opaque.bin"] = entry;
        m["skippedEntries"] = json!(["upload/missing.png"]);
    });
    let doc = registry.parse(&readable, &ParseOptions::default()).unwrap();
    assert!(doc.diagnostics.iter().any(|d| d.code == "forward_extensions_dropped"));
    assert!(doc.diagnostics.iter().any(|d| d.code == "source_file_missing"));
    assert!(doc.diagnostics.iter().all(|d| !d.detail.contains("missing.png")));
    let plan = registry.prepare(&doc, None, &WriteOptions::new("kelivo")).unwrap();
    assert_eq!(registry.render(&plan).err().unwrap().code, "convert.lossy");
}

#[test]
fn settings_only_respects_scope_and_frozen_asset_replacements() {
    let registry = registry();
    let files = historical("kelivo-settings.zip").members().unwrap();
    let input = with_manifest(&files, |m| {
        m["scope"]["providers"] = false.into();
        m["scope"]["workspaces"] = false.into();
    });
    let mut doc = registry.parse(&input, &ParseOptions::default()).unwrap();
    assert_eq!(doc.of("provider").count(), 0);
    assert_eq!(doc.of("workspace").count(), 0);
    assert!(!doc.scope.contains("chats"));
    assert!(!doc.assets.keys().any(|key| key.starts_with("workspaces/")));
    let options = WriteOptions { strict: false, ..WriteOptions::new("kelivo") };
    let original = registry.prepare(&doc, None, &options).unwrap();
    let name = "upload/note.txt";
    doc.apply(vec![Edit::ReplaceAsset { id: name.into(), bytes: b"changed".to_vec() }]).unwrap();
    let changed = registry.prepare(&doc, None, &options).unwrap();
    for (plan, expected) in [(&original, b"fixture-note".as_slice()), (&changed, b"changed".as_slice())] {
        let files = Archive::new().unpack(&registry.render(plan).unwrap()).unwrap();
        let manifest = files[MANIFEST].json().unwrap();
        assert!(!files.contains_key(DATABASE));
        assert_eq!(manifest["scope"]["chats"], false);
        assert_eq!(manifest["scope"]["workspaces"], false);
        assert_eq!(manifest["payloadKind"], "settings-only");
        assert_eq!(files[name].bytes().unwrap(), expected);
        assert_eq!(manifest["entries"][name]["sha256"], files[name].sha256().unwrap());
        assert!(files[SETTINGS].json().unwrap().get("provider_configs_v1").is_none());
    }
}

#[test]
fn empty_chats_still_have_a_verified_database_for_each_profile() {
    let registry = registry();
    let mut doc = Document::new("kelivo");
    doc.scope.insert("chats".into());
    for (target, archive, schema) in [("kelivo", 3, 9), ("cuplivo", 4, 8)] {
        let plan = registry.prepare(&doc, None, &WriteOptions::new(target)).unwrap();
        let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
        let m = files[MANIFEST].json().unwrap();
        assert_eq!(m["appVersion"], APP_VERSION);
        assert_eq!(m["formatVersion"], archive);
        assert_eq!(m["minimumReadableFormatVersion"], archive);
        assert_eq!(m["scope"].as_object().unwrap().len(), 16);
        assert_eq!(m["scope"]["chats"], true);
        assert_eq!(m["database"]["schemaVersion"], schema);
        assert_eq!(m["database"]["minimumReadableSchemaVersion"], 2);
        assert_eq!(m["database"]["conversationCount"], 0);
        assert_eq!(m["database"]["messageCount"], 0);
        assert_eq!(m["entries"].as_object().unwrap().len(), files.len() - 1);
        assert!(m["entries"].get(MANIFEST).is_none());
        assert!(!files.contains_key(JSON));
        assert!(!files.contains_key("database/kelivo.db-wal"));
        assert!(!files.contains_key("database/kelivo.db-shm"));
        for (name, meta) in m["entries"].as_object().unwrap() {
            assert_eq!(meta["bytes"], files[name].len());
            assert_eq!(meta["sha256"], files[name].sha256().unwrap());
        }
        let db = schema::open(&files[DATABASE], None).unwrap();
        db.verify().unwrap();
        assert_eq!(db.query("PRAGMA user_version", &[]).unwrap()[0]["user_version"], schema);
    }
}

#[test]
fn header_detection_is_distinct_from_the_archive_dialect() {
    let registry = registry();
    for (version, clients) in [(2, 2), (3, 2), (4, 1)] {
        let mut header = vec![0; 41];
        header[..8].copy_from_slice(MAGIC);
        header[8] = version;
        let input = Input::Bytes { name: "arbitrary.bin".into(), bytes: header };
        let hits = registry.detect(&input).unwrap();
        assert_eq!(hits.len(), clients);
        assert!(hits.iter().all(|hit| hit.requires_password && hit.shared));
        assert_eq!(hits[0].id, "kelivo");
        assert_eq!(registry.parse(&input, &ParseOptions::default()).unwrap_err().code, "password.required");
    }
    let input = Input::Bytes { name: "v1".into(), bytes: b"KELIVENC\x01".to_vec() };
    assert_eq!(registry.detect(&input).unwrap_err().code, "format.unsupported_version");
    let options = WriteOptions { password: Some("synthetic".into()), encryption: Some("chacha20poly1305".into()), ..WriteOptions::new("cuplivo") };
    assert_eq!(registry.prepare(&Document::new("cuplivo"), None, &options).err().unwrap().code, "encryption.unsupported");
}

#[test]
fn scoped_numeric_ids_survive_native_export() {
    let registry = registry();
    let mut doc = Document::new("deepseek");
    doc.scope.insert("chats".into());
    for cid in ["a", "b"] {
        let id = lcb_core::scoped_id(cid, "1");
        doc.push(Entity::new("conversation", cid, json!({"title":cid, "active_node_id":id, "created_ms":0, "updated_ms":0}))).unwrap();
        doc.push(Entity::new("message", id, json!({"original_id":1, "role":"user", "created_ms":0, "conversation_id":cid, "position":0, "parts":[{"kind":"text","text":cid}]}))).unwrap();
    }
    let options = WriteOptions { strict: false, ..WriteOptions::new("kelivo") };
    let plan = registry.prepare(&doc, None, &options).unwrap();
    let rendered = registry.render(&plan).unwrap();
    let input = Input::from_blob("test.zip", rendered).unwrap();
    let result = registry.parse(&input, &ParseOptions::default()).unwrap();
    assert_eq!(result.of("message").count(), 2);
    assert_eq!(result.of("conversation").count(), 2);
    assert!(result.of("message").all(|m| m.data["conversation_id"] == m.data["parts"][0]["text"]));
}


#[test]
fn creation_only_uses_a_scoped_database_not_an_empty_chat_export() {
    let registry = registry();
    let mut doc = Document::new("kelivo");
    doc.scope.insert("creations".into());
    doc.push(Entity::new("generation_topic", "t", json!({
        "title":"Synthetic library", "title_source":"user", "created_at":1, "updated_at":2
    }))).unwrap();
    let entry = "generations/refs/input.png";
    doc.add_asset(entry, entry, Blob::from(vec![1,2,3])).unwrap();
    doc.push(Entity::new("generation_batch", "b", json!({
        "generation_topic_id":"t", "provider_id":"p", "model_id":"m", "mode":"image",
        "prompt":"Synthetic library", "params_json":"{}", "status":"failed", "source":"studio",
        "created_at":1, "finished_at":2, "references_json":json!([{"path":entry}]).to_string()
    }))).unwrap();
    let plan = registry.prepare(&doc, None, &WriteOptions::new("kelivo")).unwrap();
    let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
    let m = files[MANIFEST].json().unwrap();
    assert_eq!(m["includeChats"], true);
    assert_eq!(m["includeFiles"], true);
    assert_eq!(m["scope"]["chats"], false);
    assert_eq!(m["scope"]["creations"], true);
    assert_eq!(m["database"]["minimumReadableSchemaVersion"], 6);
    assert_eq!(m["database"]["messageCount"], 0);
    assert_eq!(files[entry].bytes().unwrap(), [1,2,3]);
    let parsed = registry.parse(&Input::Staged(files), &ParseOptions::default()).unwrap();
    assert!(!parsed.scope.contains("chats"));
    assert_eq!(parsed.get("generation_topic", "t").unwrap().data["title"], "Synthetic library");
}

#[test]
fn legacy_transcripts_are_dispatched_by_payload_and_dialect() {
    let registry = registry();
    for (file, target, version) in [
        ("kelivo-json1.zip", "kelivo", 1),
        ("cuplivo-json2.zip", "cuplivo", 2),
        ("cuplivo-jsonl2.zip", "cuplivo", 2),
    ] {
        let input = historical(file);
        let doc = registry.parse(&input, &ParseOptions { format: Some(target.into()), ..Default::default() }).unwrap();
        let options = WriteOptions { strict: false, legacy: true, ..WriteOptions::new(target) };
        let plan = registry.prepare(&doc, None, &options).unwrap();
        let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
        assert_eq!(files[JSON].json().unwrap()["version"], version);
        assert!(!files.contains_key(DATABASE));
        assert!(!files.contains_key(MANIFEST));
        assert!(files.contains_key(SETTINGS));
    }
}

#[test]
fn credential_opt_out_covers_both_native_mirrors() {
    let registry = registry();
    let source = historical("kelivo-drift3.zip");
    let doc = registry.parse(&source, &ParseOptions::default()).unwrap();
    for exclude in [false, true] {
        let options = WriteOptions { strict: false, exclude_credentials: exclude, ..WriteOptions::new("kelivo") };
        let plan = registry.prepare(&doc, None, &options).unwrap();
        assert_eq!(plan.diagnostics.iter().any(|d| d.code == "credentials_excluded"), exclude);
        assert!(!serde_json::to_string(&plan.diagnostics).unwrap().contains("fixture-key"));
        let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
        let settings = files[SETTINGS].json().unwrap();
        let db = schema::open(&files[DATABASE], None).unwrap();
        let providers = db.query("SELECT payload FROM provider_rows", &[]).unwrap();
        assert_eq!(settings.to_string().contains("fixture-key"), !exclude);
        assert_eq!(serde_json::to_string(&providers).unwrap().contains("fixture-key"), !exclude);
        let assistants: Value = serde_json::from_str(settings["assistants_v1"].as_str().unwrap()).unwrap();
        let ids: Vec<_> = assistants.as_array().unwrap().iter().map(|a| a["id"].clone()).collect();
        assert_eq!(files[MANIFEST].json().unwrap()["businessEntityRowIds"]["assistants_v1"], Value::Array(ids));
    }
}

#[test]
fn ambiguous_json1_dialect_stays_shared_and_forced_target_renders() {
    // A v1 selection index that happens to equal a member's version value is
    // readable both ways: the dialect must stay shared, and an explicit target
    // must still be able to write and re-read its own output.
    let mut files = historical("kelivo-json1.zip").members().unwrap();
    let mut root = files[JSON].json().unwrap();
    // The fixture selects ordinal 1 of a group whose versions are 0, 2 and 5.
    // Give the selected member version 1 so both readings agree.
    for message in root["messages"].as_array_mut().unwrap() {
        if message["id"] == "k-a2" { message["version"] = 1.into(); }
    }
    files.insert(JSON.into(), Blob::from(serde_json::to_vec(&root).unwrap()));
    let input = Input::Staged(files);
    let registry = registry();
    let hits = registry.detect(&input).unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, ["kelivo", "cuplivo"]);
    assert!(hits.iter().all(|hit| hit.shared));
    let doc = registry.parse(&input, &ParseOptions { format: Some("kelivo".into()), ..Default::default() }).unwrap();
    let options = WriteOptions { format: "kelivo".into(), legacy: true, strict: false, ..Default::default() };
    let plan = registry.prepare(&doc, None, &options).unwrap();
    let files = Archive::new().unpack(&registry.render(&plan).unwrap()).unwrap();
    assert_eq!(files[JSON].json().unwrap()["version"], 1);
    let reread = registry.parse(&Input::Staged(files), &ParseOptions { format: Some("kelivo".into()), ..Default::default() }).unwrap();
    assert_eq!(reread.of("message").count(), 6);
}
