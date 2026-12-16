//! Export sidecars stay independent of the transcript. No account record,
//! login entry, billing detail or digest of such a record is retained.
use crate::{assets::Assets, invalid, source::{first_byte, records, Layout, Source, INDEX, MANIFEST}, v3, ID};
use lcb_core::{scoped_id, Blob, Diagnostic, Document, Entity, Error};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn excluded(name: &str) -> Option<&'static str> {
    let stem = name.split('.').next()?;
    let normalized;
    let key = if stem.bytes().any(|b| b.is_ascii_uppercase() || matches!(b, b'-' | b' ')) {
        normalized = stem.to_ascii_lowercase().replace(['-', ' '], "_");
        normalized.as_str()
    } else { stem };
    match key {
        "user" | "users" | "user_info" | "userinfo" | "user_id" | "userid" | "user_profile"
        | "profile" | "account" | "accounts" | "account_info" | "accountinfo" | "account_details"
        | "account_id" | "accountid" | "account_uuid" | "personal_information" | "email" | "email_address"
        | "phone" | "mobile" | "phone_number" | "registration" => Some("account"),
        "payment" | "payments" | "invoice" | "invoices" | "billing" | "subscription" | "subscriptions"
        | "payment_methods" | "payment_history" | "billing_history" => Some("billing"),
        "login" | "logins" | "login_activity" | "login_history" | "loginhistory" | "sign_in_history"
        | "authentication" | "security" | "devices" | "session_history" | "login_records" => Some("login_history"),
        _ => None,
    }
}

fn count(doc: &mut Document, category: &str, n: u64) {
    let counts = &mut doc.native["out_of_scope_counts"];
    counts[category] = (counts[category].as_u64().unwrap_or(0) + n).into();
}

pub(super) fn remove_account_fields(doc: &mut Document, raw: &mut Value) {
    if let Some(row) = raw.as_object_mut() {
        row.retain(|key, value| {
            if let Some(category) = excluded(key) {
                count(doc, category, value.as_array().map_or(1, |a| a.len() as u64));
                false
            } else { true }
        });
    }
}

fn clean_metadata(doc: &mut Document, value: &mut Value) {
    remove_account_fields(doc, value);
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| clean_metadata(doc, item)),
        Value::Object(row) => row.values_mut().for_each(|item| clean_metadata(doc, item)),
        _ => {}
    }
}

fn excluded_count(blob: &Blob) -> Result<u64, Error> {
    if first_byte(blob)? == Some(b'[') {
        let mut n = 0;
        match records(blob, |_, _| { n += 1; Ok(()) }) {
            Ok(()) => return Ok(n),
            Err(e) if e.code != "input.invalid" => return Err(e),
            _ => {}
        }
    }
    Ok(1)
}

fn extension(doc: &mut Document, source: &Source, path: &str, blob: &Blob) -> Result<(), Error> {
    let member = source.member(path);
    let mut add = |index: usize, mut value: Value| {
        clean_metadata(doc, &mut value);
        let id = scoped_id(&member, &index.to_string());
        let mut data = json!({"source":ID, "key":path, "source_member":member, "source_index":index});
        data["payload"] = value;
        doc.push(Entity::new("extension", id, data))
    };
    if first_byte(blob)? == Some(b'[') {
        let mut any = false;
        records(blob, |i, row| { any = true; add(i, row) })?;
        if !any { add(0, json!([]))?; }
    } else {
        add(0, blob.json()?)?;
    }
    Ok(())
}

pub(super) fn read(source: &Source, doc: &mut Document, assets: &mut Assets<'_>) -> Result<(), Error> {
    let entries: HashSet<&str> = source.entries.iter().map(String::as_str).collect();
    for (path, blob) in &source.files {
        if entries.contains(path.as_str()) || assets.claimed(path) { continue; }
        if source.layout == Layout::Archive && (matches!(path.as_str(), MANIFEST | INDEX) || v3::session_path(path).is_some()) {
            continue;
        }
        if let Some(category) = path.split('/').find_map(excluded) {
            count(doc, category, excluded_count(blob)?);
            continue;
        }
        if path.starts_with("__MACOSX/") || path.ends_with(".DS_Store") { continue; }
        // A JSON document in a session's upload folder is an attachment,
        // never an index, account record or a source of more conversations.
        let upload = path.strip_prefix("chat_sessions/").and_then(|s| s.split_once("_files/"))
            .is_some_and(|(id, tail)| !tail.contains('/') && doc.find("conversation", id).is_some());
        if upload || path.starts_with("files/") {
            assets.unlinked(path, blob)?;
        } else if !path.contains('/') && path.ends_with(".json") {
            extension(doc, source, path, blob)?;
        } else {
            doc.diagnostics.push(Diagnostic::info("unknown_member", "file",
                "An unrecognized member outside the DeepSeek file layout was not attached.")
                .at("member", &source.member(path), "content"));
        }
    }
    if let Some(counts) = doc.native["out_of_scope_counts"].as_object() {
        for (category, n) in counts {
            doc.diagnostics.push(Diagnostic::info("source_out_of_scope", category,
                "Non-conversation account records were excluded.")
                .counted(n.as_u64().ok_or_else(invalid)? as usize));
        }
    }
    Ok(())
}
