//! Host-run exercises for the C ABI surface. Fixtures are synthetic and all
//! written outputs stay inside temporary directories.

use lcb_ffi::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn arg(bytes: &[u8]) -> LcbBytes {
    LcbBytes { ptr: bytes.as_ptr().cast_mut(), len: bytes.len() }
}

fn string_arg(value: &str) -> Vec<u8> {
    serde_json::to_vec(&Value::String(value.into())).unwrap()
}

fn take(out: LcbBytes) -> Vec<u8> {
    if out.ptr.is_null() {
        assert_eq!(out.len, 0, "a null output must have length 0");
        return Vec::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.ptr, out.len) }.to_vec();
    lcb_bytes_free(out);
    bytes
}

fn read_json(out: LcbBytes) -> Value {
    let bytes = take(out);
    assert!(!bytes.is_empty(), "expected a JSON output");
    serde_json::from_slice(&bytes).expect("library output is valid JSON")
}

fn error_json() -> Value {
    let error = lcb_last_error_json();
    assert!(!error.ptr.is_null(), "a failed call publishes an error");
    serde_json::from_slice(unsafe { std::slice::from_raw_parts(error.ptr, error.len) })
        .expect("the last error is valid JSON")
}

fn parse_chatgpt() -> (*mut LcbDocument, Value) {
    let input = serde_json::to_vec(&json!({"path": fixture("chatgpt-parts")})).unwrap();
    let mut document = std::ptr::null_mut();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_parse(arg(&input), std::ptr::null(), 0, LcbBytes::empty(), &mut document, &mut info),
        LCB_STATUS_OK,
        "parse failed: {}",
        error_json()
    );
    assert!(!document.is_null());
    (document, read_json(info))
}

fn list(doc: *const LcbDocument, kind: &str, offset: usize, limit: usize) -> (LcbStatus, Value) {
    let kind = string_arg(kind);
    let mut out = LcbBytes::empty();
    let status = lcb_list(doc, arg(&kind), offset, limit, &mut out);
    if status == LCB_STATUS_OK { (status, read_json(out)) } else { (status, error_json()) }
}

#[test]
fn abi_version_and_formats() {
    assert_eq!(lcb_abi_version(), 1);

    let mut out = LcbBytes::empty();
    assert_eq!(lcb_formats(&mut out), LCB_STATUS_OK);
    let formats = read_json(out).as_array().unwrap().clone();
    let ids: Vec<&str> = formats.iter().filter_map(|item| item["id"].as_str()).collect();
    for expected in ["rikkahub", "kelivo", "chatgpt", "deepseek", "xai", "claude"] {
        assert!(ids.contains(&expected), "missing format {expected}");
    }
    let chatgpt = formats.iter().find(|item| item["id"] == "chatgpt").unwrap();
    assert_eq!(chatgpt["capabilities"]["write"], false);

    assert_eq!(lcb_formats(std::ptr::null_mut()), LCB_STATUS_ERROR);
    let error = error_json();
    assert_eq!(error["code"], "input.invalid");
    assert!(error["diagnostics"].is_array());
}

#[test]
fn detect_accepts_path_and_buffer_inputs() {
    let path_input = serde_json::to_vec(&json!({"path": fixture("chatgpt-parts")})).unwrap();
    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_detect(arg(&path_input), std::ptr::null(), 0, &mut out),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    let detections = read_json(out).as_array().unwrap().clone();
    let chatgpt = detections.iter().find(|item| item["id"] == "chatgpt").unwrap();
    assert_eq!(chatgpt["matched"], true);

    let shard = std::fs::read(fixture("chatgpt-parts/conversations-001.json")).unwrap();
    let buffer_arg = arg(&shard);
    let buffer_input =
        serde_json::to_vec(&json!({"name": "conversations-001.json", "buffer_index": 0})).unwrap();
    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_detect(arg(&buffer_input), &buffer_arg as *const LcbBytes, 1, &mut out),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    let detections = read_json(out).as_array().unwrap().clone();
    assert!(detections.iter().any(|item| item["id"] == "chatgpt" && item["matched"] == true));

    let missing = serde_json::to_vec(&json!({"name": "conversations-001.json", "buffer_index": 1}))
        .unwrap();
    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_detect(arg(&missing), &buffer_arg as *const LcbBytes, 1, &mut out),
        LCB_STATUS_ERROR
    );
    assert_eq!(error_json()["code"], "input.invalid");
    assert!(out.ptr.is_null());
    assert_eq!(out.len, 0);
}

#[test]
fn parse_lists_and_reads_records() {
    let (doc, info) = parse_chatgpt();
    assert_eq!(info["format"], "chatgpt");
    assert!(info["diagnostics"].is_array());

    let (status, conversations) = list(doc, "conversation", 0, 10);
    assert_eq!(status, LCB_STATUS_OK);
    let conversations = conversations.as_array().unwrap().clone();
    assert_eq!(conversations.len(), 2);
    let ids: Vec<&str> = conversations.iter().filter_map(|item| item["id"].as_str()).collect();
    assert!(ids.contains(&"gpt-trail"));
    assert!(ids.contains(&"gpt-sky"));

    let (status, page) = list(doc, "conversation", 1, 1);
    assert_eq!(status, LCB_STATUS_OK);
    assert_eq!(page.as_array().unwrap().len(), 1);
    let (status, empty) = list(doc, "conversation", 10, 5);
    assert_eq!(status, LCB_STATUS_OK);
    assert_eq!(empty, json!([]));

    let kind = string_arg("conversation");
    let id = string_arg("gpt-trail");
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_get(doc, arg(&kind), arg(&id), &mut out), LCB_STATUS_OK);
    let conversation = read_json(out);
    assert_eq!(conversation["kind"], "conversation");
    assert_eq!(conversation["data"]["title"], "Two trails");

    let absent = string_arg("gpt-absent");
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_get(doc, arg(&kind), arg(&absent), &mut out), LCB_STATUS_ERROR);
    assert_eq!(error_json()["code"], "entity.not_found");
    assert!(out.ptr.is_null());
    assert_eq!(out.len, 0);

    let not_a_string = b"42";
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_list(doc, arg(not_a_string), 0, 1, &mut out), LCB_STATUS_ERROR);
    assert_eq!(error_json()["code"], "input.invalid");

    lcb_document_free(doc);
}

#[test]
fn assets_edits_and_rollback() {
    let (doc, _) = parse_chatgpt();

    let (status, assets) = list(doc, "asset", 0, 20);
    assert_eq!(status, LCB_STATUS_OK);
    let assets = assets.as_array().unwrap().clone();
    assert!(assets.len() >= 2);
    let asset = assets.first().unwrap().clone();
    let asset_id = asset["id"].as_str().unwrap().to_owned();
    let size = asset["data"]["size"].as_u64().unwrap() as usize;
    let id = string_arg(&asset_id);

    let mut out = LcbBytes::empty();
    assert_eq!(lcb_read_asset(doc, arg(&id), 0, size, &mut out), LCB_STATUS_OK);
    let content = take(out);
    assert_eq!(content.len(), size);
    assert_eq!(&content[..8], b"\x89PNG\r\n\x1a\n");

    let mut out = LcbBytes::empty();
    assert_eq!(lcb_read_asset(doc, arg(&id), 0, 4, &mut out), LCB_STATUS_OK);
    assert_eq!(take(out), content[..4].to_vec());

    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_read_asset(doc, arg(&id), size as u64, 16, &mut out),
        LCB_STATUS_OK
    );
    assert!(take(out).is_empty());

    let replacement = b"replacement pixels";
    let replacement_arg = arg(replacement);
    let edits = serde_json::to_vec(&json!([{
        "op": "replace_asset", "id": asset_id, "buffer_index": 0
    }]))
    .unwrap();
    assert_eq!(
        lcb_apply(doc, arg(&edits), &replacement_arg as *const LcbBytes, 1),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_read_asset(doc, arg(&id), 0, replacement.len(), &mut out),
        LCB_STATUS_OK
    );
    assert_eq!(take(out), replacement.to_vec());
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_get(doc, arg(&string_arg("asset")), arg(&id), &mut out), LCB_STATUS_OK);
    let updated = read_json(out);
    assert_eq!(updated["data"]["size"], replacement.len());
    assert_ne!(updated["data"]["sha256"], asset["data"]["sha256"]);

    let edits = serde_json::to_vec(&json!([{
        "op": "replace_asset", "id": asset_id, "buffer_index": 9
    }]))
    .unwrap();
    assert_eq!(
        lcb_apply(doc, arg(&edits), &replacement_arg as *const LcbBytes, 1),
        LCB_STATUS_ERROR
    );
    assert_eq!(error_json()["code"], "input.invalid");

    let edits = serde_json::to_vec(&json!([{
        "op": "put",
        "entity": {"kind": "preference", "id": "abi-test", "data": {"value": true}}
    }]))
    .unwrap();
    assert_eq!(lcb_apply(doc, arg(&edits), std::ptr::null(), 0), LCB_STATUS_OK);
    let (status, preferences) = list(doc, "preference", 0, 10);
    assert_eq!(status, LCB_STATUS_OK);
    assert!(preferences.as_array().unwrap().iter().any(|item| item["id"] == "abi-test"));

    let edits = serde_json::to_vec(&json!([
        {"op": "remove", "kind": "preference", "id": "abi-test"}
    ]))
    .unwrap();
    assert_eq!(lcb_apply(doc, arg(&edits), std::ptr::null(), 0), LCB_STATUS_OK);
    let (status, preferences) = list(doc, "preference", 0, 10);
    assert_eq!(status, LCB_STATUS_OK);
    assert!(!preferences.as_array().unwrap().iter().any(|item| item["id"] == "abi-test"));

    // Removing a conversation while its messages remain is a dangling edit and
    // must roll back as a whole batch.
    let edits = serde_json::to_vec(&json!([
        {"op": "remove", "kind": "conversation", "id": "gpt-trail"}
    ]))
    .unwrap();
    assert_eq!(lcb_apply(doc, arg(&edits), std::ptr::null(), 0), LCB_STATUS_ERROR);
    assert_eq!(error_json()["code"], "edit.invalid");
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_get(doc, arg(&string_arg("conversation")), arg(&string_arg("gpt-trail")), &mut out), LCB_STATUS_OK);
    assert_eq!(read_json(out)["data"]["title"], "Two trails");

    lcb_document_free(doc);
}

#[test]
fn prepare_write_and_convert() {
    let (doc, _) = parse_chatgpt();
    let options = serde_json::to_vec(&json!({"format": "kelivo", "strict": false})).unwrap();

    let mut plan = std::ptr::null_mut();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_prepare(doc, std::ptr::null(), arg(&options), &mut plan, &mut info),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    assert!(!plan.is_null());
    let prepared = read_json(info);
    assert_eq!(prepared["format"], "kelivo");
    assert!(prepared["counts"]["conversation"].as_u64().unwrap() >= 2);
    assert!(prepared["counts"]["message"].as_u64().unwrap() > 0);
    assert!(prepared["diagnostics"].is_array());

    let mut bytes = LcbBytes::empty();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_write(plan, arg(b"null"), &mut bytes, &mut info),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    let archive = take(bytes);
    assert!(archive.starts_with(b"PK"));
    let written = read_json(info);
    assert!(written["path"].is_null());
    assert!(written["counts"]["conversation"].as_u64().unwrap() >= 2);
    assert!(written["diagnostics"].is_array());
    lcb_plan_free(plan);

    let temp = tempfile::tempdir().unwrap();
    let output_path = temp.path().join("converted.zip");
    let output = serde_json::to_vec(&json!({"path": &output_path, "force": false})).unwrap();
    let input = serde_json::to_vec(&json!({"path": fixture("chatgpt-parts")})).unwrap();
    let mut bytes = LcbBytes::empty();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_convert(
            arg(&input),
            std::ptr::null(),
            0,
            LcbBytes::empty(),
            std::ptr::null(),
            arg(&options),
            arg(&output),
            &mut bytes,
            &mut info,
        ),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    assert!(take(bytes).is_empty(), "a path output returns no bytes");
    let converted = read_json(info);
    assert_eq!(converted["path"], json!(output_path));
    assert!(converted["counts"]["conversation"].as_u64().unwrap() >= 2);
    assert!(std::fs::read(&output_path).unwrap().starts_with(b"PK"));

    let mut bytes = LcbBytes::empty();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_convert(
            arg(&input),
            std::ptr::null(),
            0,
            LcbBytes::empty(),
            std::ptr::null(),
            arg(&options),
            arg(b"null"),
            &mut bytes,
            &mut info,
        ),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    assert!(take(bytes).starts_with(b"PK"));
    assert!(read_json(info)["path"].is_null());

    let mut empty_plan = std::ptr::null_mut();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_prepare(doc, std::ptr::null(), LcbBytes::empty(), &mut empty_plan, &mut info),
        LCB_STATUS_ERROR
    );
    assert!(empty_plan.is_null());
    assert_eq!(error_json()["code"], "input.invalid");

    lcb_document_free(doc);
}

#[test]
fn parse_accepts_named_buffer_set() {
    let names = [
        "conversations-000.json",
        "conversations-001.json",
        "library_files.json",
        "conversation_asset_file_names.json",
        "file_ae1201.dat",
        "file-BC2402.dat",
    ];
    let contents: Vec<Vec<u8>> = names
        .iter()
        .map(|name| std::fs::read(fixture("chatgpt-parts").join(name)).unwrap())
        .collect();
    let buffers: Vec<LcbBytes> = contents.iter().map(|content| arg(content)).collect();
    let files: Vec<Value> = names
        .iter()
        .enumerate()
        .map(|(index, name)| json!({"name": name, "buffer_index": index}))
        .collect();
    let input = serde_json::to_vec(&json!({"files": files})).unwrap();

    let mut doc = std::ptr::null_mut();
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_parse(
            arg(&input),
            buffers.as_ptr(),
            buffers.len(),
            LcbBytes::empty(),
            &mut doc,
            &mut info
        ),
        LCB_STATUS_OK,
        "{}",
        error_json()
    );
    assert_eq!(read_json(info)["format"], "chatgpt");

    let (status, conversations) = list(doc, "conversation", 0, 10);
    assert_eq!(status, LCB_STATUS_OK);
    assert_eq!(conversations.as_array().unwrap().len(), 2);

    let (status, assets) = list(doc, "asset", 0, 10);
    assert_eq!(status, LCB_STATUS_OK);
    assert!(assets.as_array().unwrap().len() >= 2);
    let asset = assets[0].clone();
    let id = string_arg(asset["id"].as_str().unwrap());
    let mut out = LcbBytes::empty();
    assert_eq!(lcb_read_asset(doc, arg(&id), 0, 8, &mut out), LCB_STATUS_OK);
    assert_eq!(take(out), b"\x89PNG\r\n\x1a\n".to_vec());

    lcb_document_free(doc);
}

#[test]
fn error_lifetime_and_initialized_outputs() {
    let bad = b"{";
    let mut out = LcbBytes::empty();
    assert_eq!(
        lcb_detect(arg(bad), std::ptr::null(), 0, &mut out),
        LCB_STATUS_ERROR
    );
    assert!(out.ptr.is_null());
    assert_eq!(out.len, 0);
    assert_eq!(error_json()["code"], "input.invalid");

    // A worker thread's error is independent; the main thread's error stays
    // readable until its next business call.
    std::thread::spawn(|| {
        let mut out = LcbBytes::empty();
        assert_eq!(lcb_get(std::ptr::null(), arg(b"\"x\""), arg(b"\"y\""), &mut out), LCB_STATUS_ERROR);
        assert_eq!(error_json()["code"], "input.invalid");
    })
    .join()
    .unwrap();
    assert_eq!(error_json()["code"], "input.invalid");

    let mut out = LcbBytes::empty();
    assert_eq!(lcb_formats(&mut out), LCB_STATUS_OK);
    take(out);
    let cleared = lcb_last_error_json();
    assert!(cleared.ptr.is_null());
    assert_eq!(cleared.len, 0);

    // Freeing empty or null values is a no-op.
    lcb_bytes_free(LcbBytes::empty());
    lcb_document_free(std::ptr::null_mut());
    lcb_plan_free(std::ptr::null_mut());

    // Two-output calls initialize every available output before validating
    // pointers.
    let mut info = LcbBytes::empty();
    assert_eq!(
        lcb_parse(
            arg(b"{}"),
            std::ptr::null(),
            0,
            LcbBytes::empty(),
            std::ptr::null_mut(),
            &mut info
        ),
        LCB_STATUS_ERROR
    );
    assert!(info.ptr.is_null());
    assert_eq!(info.len, 0);

    let mut document = std::ptr::dangling_mut::<LcbDocument>();
    assert_eq!(
        lcb_parse(
            arg(b"{}"),
            std::ptr::null(),
            0,
            LcbBytes::empty(),
            &mut document,
            std::ptr::null_mut()
        ),
        LCB_STATUS_ERROR
    );
    assert!(document.is_null());
    assert_eq!(error_json()["code"], "input.invalid");
}
