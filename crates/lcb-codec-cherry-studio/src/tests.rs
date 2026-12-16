use super::*;
use lcb_core::{scoped_id, Database, Edit, Entity, Members, Severity};
use serde_json::json;

fn registry() -> Result<Registry, Error> {
    let mut registry = Registry::new();
    register(&mut registry)?;
    Ok(registry)
}

fn fixture() -> Input {
    Input::Path(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/cherry-base.zip"))
}

fn json_blob(value: Value) -> Blob { Blob::from(serde_json::to_vec(&value).unwrap()) }

fn package(db: Database, full: bool, cache: Value) -> Result<Members, Error> {
    Ok(Members::from([
        ("metadata.json".into(), json_blob(json!({"appName":"Cherry Studio", "version":7, "platform":"darwin", "arch":"arm64",
            "resources":{"database":false, "data":true, "cache":true,"localStorage":full,"indexedDB":full,"appClaude":false}}))),
        ("cache.json".into(), json_blob(cache)),
        ("Data/cherrystudio.sqlite".into(), schema::finish(db)?),
    ]))
}

fn render(registry: &Registry, doc: &Document, base: Option<&Document>, options: &WriteOptions) -> Result<Input, Error> {
    let plan = registry.prepare(doc, base, options)?;
    Input::from_blob("result.zip", registry.render(&plan)?)
}

#[test]
fn independent_slim_archive_updates_settings_and_preserves_unedited_catalogs() -> Result<(), Error> {
    let r = registry()?;
    let detection = r.detect(&fixture())?;
    assert_eq!(detection[0].format_version, Some(7));
    assert_eq!(detection[0].schema_version, Some(52));
    let mut doc = r.parse(&fixture(), &Default::default())?;
    assert_eq!(doc.get("preference", "ui.theme_mode")?.data["value"], "dark");
    assert_eq!(doc.get("conversation", "base-only")?.data["title"], "base-only");
    let opt = WriteOptions::new(ID);
    let old = r.prepare(&doc, None, &opt)?;
    assert!(old.diagnostics.iter().any(|d| d.code == "restore_replaces_data"));
    let mut theme = doc.get("preference", "ui.theme_mode")?;
    theme.data["value"] = "light".into();
    doc.apply(vec![Edit::Put(theme), Edit::Remove { kind:"preference".into(), id:"app.language".into() }])?;
    let output = render(&r, &doc, None, &opt)?;
    let members = output.members()?;
    assert_eq!(members.len(), 3);
    assert_eq!(members["metadata.json"].json()?["resources"]["indexedDB"], false);
    let parsed = r.parse(&output, &Default::default())?;
    assert_eq!(parsed.get("preference", "ui.theme_mode")?.data["value"], "light");
    assert!(parsed.find("preference", "app.language").is_none());
    for kind in ["assistant", "agent", "model", "provider", "mini_app", "app_state", "translate_language"] {
        assert!(parsed.of(kind).eq(doc.of(kind)), "{kind}");
    }
    let frozen = Input::from_blob("frozen.zip", r.render(&old)?)?;
    assert_eq!(r.parse(&frozen, &Default::default())?.get("preference", "ui.theme_mode")?.data["value"], "dark");
    Ok(())
}

#[test]
fn legacy_browser_state_and_empty_directories_move_to_complete_layout() -> Result<(), Error> {
    let r = registry()?;
    let mut files = package(schema::create()?, true, json!({"window":{"width":960}}))?;
    let mut meta = files["metadata.json"].json()?;
    meta["resources"]["database"] = true.into();
    meta["resources"]["appClaude"] = true.into();
    meta["resources"]["data"] = false.into();
    files.insert("metadata.json".into(), json_blob(meta));
    let db = files.remove("Data/cherrystudio.sqlite").unwrap();
    files.insert("cherrystudio.sqlite".into(), db);
    files.insert(".claude/projects/data.txt".into(), Blob::from(vec![9]));
    files.insert("IndexedDB/empty/".into(), Blob::from(Vec::new()));
    files.insert("Local Storage/".into(), Blob::from(Vec::new()));
    let doc = r.parse(&Input::Staged(files), &Default::default())?;
    let input = render(&r, &doc, None, &WriteOptions::new(ID))?;
    let files = input.members()?;
    let meta = files["metadata.json"].json()?;
    assert_eq!(meta["arch"], "arm64");
    assert_eq!(meta["platform"], "darwin");
    assert_eq!(meta["resources"], json!({"database":false,"cache":true,"data":true,"indexedDB":true,"localStorage":true,"appClaude":false}));
    assert_eq!(files["cache.json"].json()?["window"]["width"], 960);
    assert_eq!(files["Data/Agents/.claude/projects/data.txt"].bytes()?, [9]);
    assert!(input.directories().iter().any(|x| x == "IndexedDB/empty"));
    assert!(files.contains_key("Data/cherrystudio.sqlite"));
    assert!(!files.contains_key("cherrystudio.sqlite"));
    Ok(())
}

#[test]
fn broken_declarations_version_and_reserved_paths_are_rejected() -> Result<(), Error> {
    let r = registry()?;
    let files = package(schema::create()?, false, json!({}))?;
    let mut bad = files.clone();
    bad.remove("cache.json");
    assert!(r.parse(&Input::Staged(bad), &Default::default()).is_err());
    let mut bad = files.clone();
    bad.insert("Data/restore-journal.json".into(), json_blob(json!({})));
    assert!(r.parse(&Input::Staged(bad), &Default::default()).is_err());
    let mut bad = files.clone();
    let mut meta = files["metadata.json"].json()?;
    meta["resources"]["indexedDB"] = true.into();
    bad.insert("metadata.json".into(), json_blob(meta.clone()));
    assert!(r.parse(&Input::Staged(bad), &Default::default()).is_err());
    let mut bad = files;
    meta["version"] = 8.into();
    bad.insert("metadata.json".into(), json_blob(meta));
    assert_eq!(r.detect(&Input::Staged(bad)).unwrap_err().code, "format.unsupported_version");
    Ok(())
}

#[test]
fn managed_files_replacement_externals_and_avatar_joins_survive() -> Result<(), Error> {
    let r = registry()?;
    let db = schema::create()?;
    db.batch("INSERT INTO file_entry(id,origin,name,ext,size,created_at,updated_at) VALUES('art','internal','data','bin',3,2,3);
        INSERT INTO file_entry(id,origin,name,ext,external_path,created_at,updated_at) VALUES('link','external','ref','txt','/not/a/local/file.txt',2,3);
        INSERT INTO assistant_avatar_file_ref(id,file_entry_id,source_id,created_at,updated_at) SELECT 'avatar','art',id,4,5 FROM assistant;
        INSERT INTO topic(id,name,order_key,last_activity_at,created_at,updated_at) VALUES('top','Title','a0',3,1,3);
        INSERT INTO pin(id,entity_type,entity_id,order_key,created_at,updated_at) VALUES('pin','topic','top','a0',3,3);
        INSERT INTO artifact(id,topic_id,file_entry_id,title,size,reported_at) VALUES('doc','top','art','Document',3,4);
        INSERT INTO knowledge_base(id,name,order_key,status,chunk_size,chunk_overlap,created_at,updated_at) VALUES('kb','KB','a0','completed',100,1,1,2);
        INSERT INTO knowledge_item(id,base_id,type,data,status,created_at,updated_at) VALUES('note','kb','note','{\"source\":\"memo\",\"content\":\"before\",\"unknown\":42}','idle',1,2);
        INSERT INTO assistant_knowledge_base(assistant_id,knowledge_base_id,created_at,updated_at) SELECT id,'kb',4,5 FROM assistant;")?;
    let mut files = package(db, true, json!({}))?;
    for (name, bytes) in [("Data/Files/art.bin",vec![1,2,3]), ("Data/Files/orphan",vec![7]), ("Data/Notes/foo.md",vec![0,4]), ("IndexedDB/",vec![]), ("Local Storage/",vec![])] {
        files.insert(name.into(), Blob::from(bytes));
    }
    let mut doc = r.parse(&Input::Staged(files), &Default::default())?;
    assert_eq!(doc.get("artifact", "doc")?.data["asset_id"], "art");
    assert!(doc.get("conversation", "top")?.data["is_pinned"] == true);
    assert!(doc.read_asset("link", 0, 1).is_err());
    let mut note = doc.get("document", "note")?;
    note.data["content"] = "after".into();
    doc.apply(vec![Edit::ReplaceAsset { id:"art".into(), bytes:vec![8,7] }, Edit::Put(note)])?;
    let output = render(&r, &doc, None, &WriteOptions::new(ID))?;
    let files = output.members()?;
    assert_eq!(files["Data/Files/art.bin"].bytes()?, [8,7]);
    assert_eq!(files["Data/Files/orphan"].bytes()?, [7]);
    assert_eq!(files["Data/Notes/foo.md"].bytes()?, [0,4]);
    assert!(!files.contains_key("Data/Files/link.txt"));
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let rows = db.query("SELECT f.size,f.content_hash,a.size AS artifact_size,ref.id FROM file_entry f JOIN artifact a ON a.file_entry_id=f.id JOIN assistant_avatar_file_ref ref ON ref.file_entry_id=f.id", &[])?;
    assert_eq!(rows[0]["artifact_size"], 2);
    assert_eq!(rows[0]["size"], 2);
    assert_eq!(rows[0]["id"], "avatar");
    assert_eq!(rows[0]["content_hash"], format!("sha256:{}", files["Data/Files/art.bin"].sha256()?));
    let doc = r.parse(&output, &Default::default())?;
    let note = doc.get("document", "note")?;
    assert_eq!(note.data["content"], "after");
    assert_eq!(note.data["payload"]["unknown"], 42);
    assert_eq!(doc.of("assistant").next().unwrap().data["knowledge_base_ids"], json!(["kb"]));
    Ok(())
}

#[test]
fn merging_foreign_topic_preserves_base_and_rekeys_nested_file_references() -> Result<(), Error> {
    let r = registry()?;
    let base = r.parse(&fixture(), &Default::default())?;
    let mut doc = Document::new("chatgpt");
    let mid = scoped_id("t", "a");
    doc.push(Entity::new("conversation", "t", json!({"title":"Imported", "created_ms":3, "active_node_id":mid})))?;
    doc.push(Entity::new("message", &mid, json!({"role":"assistant","original_id":"a","conversation_id":"t","created_ms":4,
        "parts":[{"kind":"tool","name":"sample","call_id":"call","input_json":"{}","output":[{"kind":"image","asset_id":"pic","mime":"image/png"}]}]})))?;
    doc.add_asset("pic", "library/picture.png", Blob::from(vec![0,1,2]))?;
    doc.push(Entity::new("artifact", "a", json!({"conversation_id":"t","asset_id":"pic","name":"cover"})))?;
    let mut opts = WriteOptions::new(ID);
    opts.strict = false;
    let input = render(&r, &doc, Some(&base), &opts)?;
    let files = input.members()?;
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let rows = db.query("SELECT f.id, f.name, f.ext FROM file_entry f JOIN artifact a ON a.file_entry_id=f.id JOIN chat_message_file_ref r ON r.file_entry_id=f.id WHERE r.role='tool_output'", &[])?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "picture");
    assert_eq!(rows[0]["ext"], "png");
    let doc = r.parse(&input, &Default::default())?;
    assert_eq!(doc.of("conversation").count(), 2);
    assert!(doc.find("conversation", "base-only").is_some());
    assert_eq!(doc.get("preference", "ui.theme_mode")?.data["value"], "dark");
    assert_eq!(doc.read_asset(rows[0]["id"].as_str().unwrap(), 1, 2)?, [1,2]);
    Ok(())
}

#[test]
fn credentials_are_filtered_in_providers_preference_rows_and_cache() -> Result<(), Error> {
    let r = registry()?;
    let db = schema::create()?;
    db.batch("UPDATE user_provider SET api_keys='[{\"id\":\"n\",\"key\":\"fixture-private\",\"isEnabled\":true}]' WHERE provider_id='cherryai';
        INSERT INTO preference(scope,key,value,created_at,updated_at) VALUES('default','sync.password','\"fixture-private\"',2,2);")?;
    let files = package(db, false, json!({"apiKey":"fixture-private","dark":false}))?;
    let doc = r.parse(&Input::Staged(files), &Default::default())?;
    let mut options = WriteOptions::new(ID);
    options.exclude_credentials = true;
    let plan = r.prepare(&doc, None, &options)?;
    assert!(plan.diagnostics.iter().any(|d| d.code == "credentials_excluded" && d.severity == Severity::Info));
    assert!(!format!("{:?}", plan.diagnostics).contains("fixture-private"));
    let input = Input::from_blob("scrubbed.zip", r.render(&plan)?)?;
    let output = r.parse(&input, &Default::default())?;
    assert_eq!(output.get("provider", "cherryai")?.data["api_keys"], json!([]));
    assert_eq!(output.get("preference", "sync.password")?.data["value"], "");
    let cache = input.members()?["cache.json"].json()?;
    assert_eq!(cache["apiKey"], "");
    assert_eq!(cache["dark"], false);
    assert_eq!(doc.get("provider", "cherryai")?.data["api_key"], "fixture-private");
    Ok(())
}

#[test]
fn metadata_only_foreign_attachments_keep_a_file_entry_and_usable_uri() -> Result<(), Error> {
    let r = registry()?;
    let mut doc = Document::new("chatgpt");
    doc.push(Entity::new("conversation", "c", json!({"title":"Imported"})))?;
    let mid = scoped_id("c", "m");
    doc.push(Entity::new("message", &mid, json!({
        "conversation_id":"c", "role":"user", "original_id":"m", "parts":[{
            "kind":"image", "asset_id":"missing", "name":"evil/photo.png", "mime":"image/png"
        }]
    })))?;
    doc.push(Entity::new("asset", "missing", json!({"name":"evil/photo.png", "mime":"image/png", "size":4096})))?;
    doc.push(Entity::new("asset", "negative", json!({"name":"clip.mp4", "mime":"video/mp4", "size":-5})))?;
    let mut options = WriteOptions::new(ID);
    options.strict = false;
    let plan = r.prepare(&doc, None, &options)?;
    let input = Input::from_blob("result.zip", r.render(&plan)?)?;
    let files = input.members()?;
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let entries = db.query("SELECT id,name,ext,origin,external_path,size,content_hash FROM file_entry ORDER BY ext", &[])?;
    assert_eq!(entries.len(), 2);
    let photo = entries.iter().find(|row| row["ext"] == "png").unwrap();
    let id = photo["id"].as_str().expect("generated asset ID");
    assert_eq!(photo["origin"], "internal");
    assert!(photo["external_path"].is_null());
    assert_eq!(photo["size"], 4096);
    assert!(photo["content_hash"].is_null());
    assert_eq!(photo["name"], "evil_photo");
    let video = entries.iter().find(|row| row["ext"] == "mp4").unwrap();
    assert_eq!(video["size"], 0);
    assert!(video["content_hash"].is_null());
    assert!(!files.contains_key(&format!("Data/Files/{id}.png")));

    let payload: Value = serde_json::from_str(db.query("SELECT data FROM message WHERE role='user'", &[])?[0]["data"].as_str().unwrap())?;
    assert_eq!(payload["parts"][0]["providerMetadata"]["cherry"]["fileEntryId"], id);
    assert_eq!(payload["parts"][0]["url"], format!("Data/Files/{id}.png"));
    let refs = db.query("SELECT file_entry_id,role FROM chat_message_file_ref", &[])?;
    assert_eq!(refs, [json!({"file_entry_id":id, "role":"attachment"})]);

    let reread = r.parse(&input, &Default::default())?;
    let asset = reread.get("asset", id)?;
    assert_eq!(asset.data["entry"], format!("Data/Files/{id}.png"));
    assert_eq!(asset.data["size"], 4096);
    assert_eq!(asset.data["unavailable"], true);
    assert!(!reread.assets.contains_key(id));
    Ok(())
}

#[test]
fn credential_exclusion_drops_browser_stores_and_scrubs_configuration_resources() -> Result<(), Error> {
    let r = registry()?;
    let mut files = package(schema::create()?, true, json!({"apiKey":"fixture-private"}))?;
    files.insert("IndexedDB/CURRENT".into(), Blob::from(b"fixture-private-idb".to_vec()));
    files.insert("IndexedDB/000001.log".into(), Blob::from(vec![1,2]));
    files.insert("Local Storage/CURRENT".into(), Blob::from(b"fixture-private-ls".to_vec()));
    files.insert("Data/Agents/.claude/settings.json".into(), json_blob(json!({
        "env":{"OPENAI_API_KEY":"fixture-private"}, "theme":"dark"
    })));
    files.insert("Data/Notes/keep.md".into(), Blob::from(b"# note\nbody".to_vec()));
    let doc = r.parse(&Input::Staged(files), &Default::default())?;
    let mut options = WriteOptions::new(ID);
    options.exclude_credentials = true;
    let plan = r.prepare(&doc, None, &options)?;
    assert!(plan.diagnostics.iter().any(|d| d.code == "credentials_excluded" && d.severity == Severity::Info));
    assert!(!format!("{:?}", plan.diagnostics).contains("fixture-private"));
    let input = Input::from_blob("scrubbed.zip", r.render(&plan)?)?;
    let output = input.members()?;
    assert!(!output.keys().any(|name| name.starts_with("IndexedDB/") || name.starts_with("Local Storage/")));
    let metadata = output["metadata.json"].json()?;
    assert_eq!(metadata["resources"]["indexedDB"], false);
    assert_eq!(metadata["resources"]["localStorage"], false);
    assert_eq!(metadata["resources"]["data"], true);
    let settings = output["Data/Agents/.claude/settings.json"].json()?;
    assert_eq!(settings["theme"], "dark");
    assert!(!settings.to_string().contains("fixture-private"));
    assert_eq!(output["Data/Notes/keep.md"].bytes()?, b"# note\nbody");
    let reread = r.parse(&input, &Default::default())?;
    assert!(!reread.scope.contains("browser_storage"));
    Ok(())
}

#[test]
fn merged_models_and_prompt_bindings_keep_canonical_references() -> Result<(), Error> {
    let r = registry()?;
    let base = r.parse(&fixture(), &Default::default())?;
    let mut doc = Document::new("kelivo");
    doc.push(Entity::new("provider", "cherryai", json!({"name":"Imported", "type":"openai", "api_key":"imported-key"})))?;
    doc.push(Entity::new("model", "model-row", json!({"provider_id":"cherryai", "model_id":"qwen", "name":"Imported Qwen"})))?;
    doc.push(Entity::new("assistant", "imported-assistant", json!({"name":"Imported", "provider_id":"cherryai", "model_id":"qwen"})))?;
    doc.push(Entity::new("conversation", "imported", json!({"title":"Imported", "assistant_id":"imported-assistant"})))?;
    doc.push(Entity::new("quick_phrase", "prompt", json!({"title":"Prompt", "content":"body", "assistant_id":"imported-assistant"})))?;
    doc.push(Entity::new("asset", "declared", json!({"name":"report.pdf", "mime":"application/pdf", "size":12})))?;
    let mid = scoped_id("imported", "m");
    doc.push(Entity::new("message", &mid, json!({
        "conversation_id":"imported", "role":"assistant", "original_id":"m", "model_id":"model-row",
        "parts":[{"kind":"text", "text":"hello"}]
    })))?;
    doc.push(Entity::new("message", scoped_id("imported","n"), json!({
        "conversation_id":"imported", "role":"user", "original_id":"n", "parent_id":mid,
        "parts":[{"kind":"file", "asset_id":"declared", "name":"report.pdf", "mime":"application/pdf"}]
    })))?;
    let mut options = WriteOptions::new(ID);
    options.strict = false;
    let plan = r.prepare(&doc, Some(&base), &options)?;
    let input = Input::from_blob("merged.zip", r.render(&plan)?)?;
    let files = input.members()?;
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let models = db.query("SELECT id,provider_id,model_id FROM user_model ORDER BY id", &[])?;
    for model in &models {
        let expected = format!("{}::{}", model["provider_id"].as_str().unwrap(), model["model_id"].as_str().unwrap());
        assert_eq!(model["id"], expected);
    }
    let assistant = db.query("SELECT id,model_id FROM assistant WHERE name='Imported'", &[])?;
    assert_eq!(assistant.len(), 1);
    assert!(models.iter().any(|model| model["id"] == assistant[0]["model_id"]));
    let bindings = db.query("SELECT prompt_id,target_type,target_id FROM prompt_binding", &[])?;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["target_type"], "assistant");
    assert_eq!(bindings[0]["target_id"], assistant[0]["id"]);

    let entries = db.query("SELECT id,name,origin,external_path,size,content_hash FROM file_entry", &[])?;
    assert_eq!(entries.len(), 1);
    let entry = entries[0]["id"].as_str().unwrap();
    assert_eq!(entries[0]["origin"], "internal");
    assert_eq!(entries[0]["size"], 12);
    assert!(entries[0]["external_path"].is_null());
    assert!(entries[0]["content_hash"].is_null());
    let payload: Value = serde_json::from_str(db.query(
        "SELECT m.data FROM message m JOIN topic t ON t.id=m.topic_id WHERE t.name='Imported' AND m.role='user'", &[])?[0]["data"].as_str().unwrap())?;
    assert_eq!(payload["parts"][0]["providerMetadata"]["cherry"]["fileEntryId"], entry);
    assert_eq!(payload["parts"][0]["url"], format!("Data/Files/{entry}.pdf"));
    Ok(())
}

#[test]
fn image_creations_become_paintings_and_the_rest_are_reported() -> Result<(), Error> {
    let r = registry()?;
    let mut doc = Document::new("kelivo");
    doc.scope.insert("creations".into());
    doc.push(Entity::new("generation_topic", "topic", json!({"title":"Library", "created_at":1, "updated_at":2})))?;
    doc.add_asset("input", "generations/batch/input.png", Blob::from(vec![9]))?;
    doc.add_asset("output", "generations/batch/output.png", Blob::from(vec![1,2,3]))?;
    doc.push(Entity::new("generation_batch", "batch", json!({
        "generation_topic_id":"topic", "provider_id":"p", "model_id":"m", "mode":"image", "prompt":"cat",
        "params_json":"{\"count\":1}", "status":"succeeded", "created_at":1_700_000_000_000_000i64,
        "finished_at":1_700_000_000_500_000i64, "asset_ids":["input"]
    })))?;
    doc.push(Entity::new("generation_item", "item", json!({
        "generation_batch_id":"batch", "ordinal":0, "asset_id":"output",
        "path":"generations/batch/output.png", "mime":"image/png"
    })))?;
    doc.push(Entity::new("generation_batch", "video", json!({
        "provider_id":"p", "model_id":"m", "mode":"video", "prompt":"clip", "created_at":1
    })))?;
    let mut options = WriteOptions::new(ID);
    options.strict = false;
    let plan = r.prepare(&doc, None, &options)?;
    assert!(plan.diagnostics.iter().any(|d| d.category == "media creation" && d.severity == Severity::Loss));
    let input = Input::from_blob("result.zip", r.render(&plan)?)?;
    let files = input.members()?;
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let paintings = db.query("SELECT id,provider_id,model_id,prompt,created_at,updated_at FROM painting", &[])?;
    assert_eq!(paintings.len(), 1);
    assert_eq!(paintings[0]["provider_id"], "p");
    assert_eq!(paintings[0]["model_id"], "m");
    assert_eq!(paintings[0]["prompt"], "cat");
    assert_eq!(paintings[0]["created_at"], 1_700_000_000_000i64);
    assert_eq!(paintings[0]["updated_at"], 1_700_000_000_500i64);
    let refs = db.query("SELECT file_entry_id,source_id,role FROM painting_file_ref ORDER BY role", &[])?;
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0]["role"], "input");
    assert_eq!(refs[1]["role"], "output");
    for reference in &refs { assert_eq!(reference["source_id"], paintings[0]["id"]); }
    let entries = db.query("SELECT id,size FROM file_entry", &[])?;
    assert_eq!(entries.len(), 2);
    let output = refs.iter().find(|reference| reference["role"] == "output").unwrap()["file_entry_id"].as_str().unwrap();
    assert_eq!(entries.iter().find(|entry| entry["id"] == output).unwrap()["size"], 3);
    assert_eq!(files[&format!("Data/Files/{output}.png")].bytes()?, [1,2,3]);
    let reread = r.parse(&input, &Default::default())?;
    assert_eq!(reread.of("painting").count(), 1);
    assert_eq!(reread.of("painting_file_ref").count(), 2);

    let mut room = Document::new("rikkahub");
    room.scope.insert("creations".into());
    room.push(Entity::new("media_creation_session", "session", json!({"title":"S"})))?;
    room.push(Entity::new("media_creation_node", "node", json!({"session_id":"session", "selected_record_id":"record"})))?;
    room.add_asset("rin", "media_creation/in.png", Blob::from(vec![4]))?;
    room.add_asset("rout", "media_creation/out.png", Blob::from(vec![5,6]))?;
    room.push(Entity::new("media_creation_record", "record", json!({
        "session_id":"session", "node_id":"node", "provider_id":"p2", "model_id":"m2", "kind":"IMAGE",
        "prompt":"dog", "created_ms":5, "updated_ms":6, "status":"SUCCEEDED",
        "inputs":"[{\"path\":\"media_creation/in.png\"}]", "outputs":"[{\"path\":\"media_creation/out.png\"}]",
        "file_refs":{"media_creation/in.png":{"asset_id":"rin"}, "media_creation/out.png":{"asset_id":"rout"}}
    })))?;
    let plan = r.prepare(&room, None, &options)?;
    let input = Input::from_blob("room.zip", r.render(&plan)?)?;
    let files = input.members()?;
    let db = schema::open(&files["Data/cherrystudio.sqlite"], None)?;
    let paintings = db.query("SELECT id,prompt FROM painting", &[])?;
    assert_eq!(paintings.len(), 1);
    assert_eq!(paintings[0]["prompt"], "dog");
    let refs = db.query("SELECT file_entry_id,role FROM painting_file_ref ORDER BY role", &[])?;
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0]["role"], "input");
    assert_eq!(refs[1]["role"], "output");
    let entries = db.query("SELECT id,size FROM file_entry", &[])?;
    let output = refs[1]["file_entry_id"].as_str().unwrap();
    assert_eq!(entries.iter().find(|entry| entry["id"] == output).unwrap()["size"], 2);
    assert!(r.parse(&input, &Default::default())?.of("painting").count() == 1);
    Ok(())
}
