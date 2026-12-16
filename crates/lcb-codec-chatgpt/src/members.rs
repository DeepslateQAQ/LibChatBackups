//! Sidecars are independent business records, not messages. In particular, do
//! not turn a share, or a file with no origin, into a synthetic conversation.
use crate::{assets::{attachment_member, Catalog}, conflict, invalid, layout::Member, nonempty, records, ID};
use lcb_core::{scoped_id, Diagnostic, Document, Entity, Error};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};

fn excluded(name: &str) -> Option<&'static str> {
    let key = name.split('.').next()?.to_ascii_lowercase().replace([' ', '-'], "_");
    match key.as_str() {
        "user" | "users" | "account" | "accounts" | "account_info" | "account_details"
        | "user_profile" | "user_info" | "profile" | "personal_information" | "email"
        | "email_address" | "phone" | "phone_number" | "user_id" | "account_id" => Some("account"),
        "billing" | "subscription" | "subscriptions" | "payment" | "payments" | "invoice"
        | "invoices" | "payment_history" | "billing_history" | "payment_methods" => Some("billing"),
        "login" | "logins" | "login_history" | "login_activity" | "sign_in_history"
        | "session_history" | "sessions" | "authentication" | "security" | "devices" => Some("login_history"),
        _ => None,
    }
}

fn first_byte(member: &Member) -> Result<Option<u8>, Error> {
    let mut reader = BufReader::new(member.blob.reader());
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() { return Ok(None) }
        if let Some(byte) = buf.iter().find(|b| !b.is_ascii_whitespace()) {
            return Ok(Some(*byte));
        }
        let n = buf.len();
        reader.consume(n);
    }
}

// Do not retain any part of an excluded record, not even its filename, keys
// or a content hash. A JSON array may contain more than one such record.
fn excluded_count(member: &Member) -> Result<usize, Error> {
    if member.name.ends_with(".json") && first_byte(member)? == Some(b'[') {
        let mut count = 0;
        match records(&member.blob, |_, _| { count += 1; Ok(()) }) {
            Ok(()) => return Ok(count),
            Err(error) if error.code == "input.invalid" => {}
            Err(error) => return Err(error),
        }
    }
    Ok(1)
}

fn settings(doc: &mut Document, counts: &mut BTreeMap<&'static str, usize>, file: &Member) -> Result<(), Error> {
    if file.blob.len() > 1 << 30 {
        return Err(Error::new("archive.limit_exceeded", "ChatGPT settings exceed the size limit"));
    }
    let Value::Object(values) = file.blob.json()? else { return Err(invalid()) };
    doc.scope.insert("settings".into());
    if doc.native.get("settings").is_none() { doc.native["settings"] = json!({}); }
    for (key, value) in values {
        if let Some(category) = excluded(&key) {
            *counts.entry(category).or_default() += 1;
            continue;
        }
        if let Some(previous) = doc.native["settings"].get(&key) {
            if previous != &value { return Err(conflict()) }
            continue;
        }
        doc.push(Entity::new("preference", &key, json!({"value":value, "source_member":file.source})))?;
        doc.native["settings"][key] = value;
    }
    Ok(())
}

fn share(doc: &mut Document, row: Value, source: &str, index: usize) -> Result<(), Error> {
    let id = nonempty(&row["id"]).or_else(|| nonempty(&row["share_id"])).ok_or_else(invalid)?;
    if let Some(existing) = doc.find("share", id) {
        if existing.data["native"] != row { return Err(conflict()) }
        return Ok(());
    }
    let mut data = json!({"source_member":source, "source_index":index, "original_id":id});
    for key in ["conversation_id", "title", "is_anonymous", "url", "create_time", "update_time"] {
        if let Some(value) = row.get(key) { data[key] = value.clone(); }
    }
    let id = id.to_owned();
    data["native"] = row;
    doc.push(Entity::new("share", id, data))
}

fn extension(doc: &mut Document, file: &Member) -> Result<(), Error> {
    let mut push = |index: usize, value: Value| {
        let id = scoped_id(&file.source, &index.to_string());
        let mut data = json!({"source":ID, "key":file.name, "source_member":file.source, "source_index":index});
        data["payload"] = value;
        doc.push(Entity::new("extension", id, data))
    };
    if first_byte(file)? == Some(b'[') {
        let mut any = false;
        records(&file.blob, |i, v| { any = true; push(i, v) })?;
        if !any { push(0, json!([]))?; }
    } else {
        push(0, file.blob.json()?)?;
    }
    Ok(())
}

pub(super) fn read(doc: &mut Document, catalog: &mut Catalog, files: Vec<Member>) -> Result<(), Error> {
    let mut counts = BTreeMap::<&'static str, usize>::new();
    for file in files {
        // Sidecar names are reserved at the export root. An upload called
        // files/profile.json still belongs to the user's attachments.
        if file.name.contains('/') && attachment_member(&file) {
            catalog.payload(file);
            continue;
        }
        if let Some(category) = file.name.split('/').find_map(excluded) {
            *counts.entry(category).or_default() += excluded_count(&file)?;
            continue;
        }
        match file.name.as_str() {
            "user_settings.json" | "settings.json" => settings(doc, &mut counts, &file)?,
            "shared_conversations.json" => {
                doc.scope.insert("shares".into());
                records(&file.blob, |i, row| share(doc, row, &file.source, i))?;
            }
            "library_files.json" => {
                doc.scope.insert("files".into());
                records(&file.blob, |i, row| catalog.library(row, &file.source, i))?;
            }
            "conversation_asset_file_names.json" => {
                let names: Map<String, Value> = match file.blob.json()? {
                    Value::Object(names) => names,
                    _ => return Err(invalid()),
                };
                for (key, value) in names {
                    catalog.name(&key, nonempty(&value).ok_or_else(invalid)?, &file.source)?;
                }
            }
            // An uploaded JSON or ZIP is opaque attachment data, even when
            // its filename resembles a sidecar or nested archive.
            _ if attachment_member(&file) => catalog.payload(file),
            "export_manifest.json" | "chat.html" | ".DS_Store" => {}
            name if name.starts_with("__MACOSX/") => {}
            name if name.starts_with("file-") || name.starts_with("file_") => catalog.payload(file),
            name if name.ends_with(".zip") => {}
            name if name.ends_with(".json") => {
                extension(doc, &file)?;
            }
            _ => catalog.payload(file),
        }
    }
    for (&category, &count) in &counts {
        doc.diagnostics.push(Diagnostic::info(
            "source_out_of_scope", category, "Non-conversation account records were excluded.",
        ).counted(count));
    }
    if !counts.is_empty() { doc.native["out_of_scope_counts"] = json!(counts); }
    Ok(())
}
