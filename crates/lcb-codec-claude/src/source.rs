//! Stage the selected Claude export: count privacy sidecars, stage media, then
//! dispatch each business record to its reader.
//!
//! Record order is independent of member name order. Projects are read before
//! snapshots so a snapshot's minimal project enriches rather than replaces the
//! full record, artifacts before conversations so tool-created artifacts merge
//! into their declared record, and conversations in numeric volume order.

use crate::business;
use crate::conversation;
use crate::layout::{self, Category, Entry, Selection};
use lcb_core::{Blob, Detection, Diagnostic, Document, Error, Input};
use lcb_storage::json_records;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const ID: &str = "claude";

pub(super) struct Source {
    selection: Selection,
}

pub(super) fn select(input: &Input) -> Result<Option<Source>, Error> {
    Ok(layout::select(input)?.map(|selection| Source { selection }))
}

impl Source {
    pub(super) fn detection(&self) -> Detection {
        if self.selection.container == "empty" {
            let mut hit = Detection::hit(ID, "empty", "Empty Claude conversation array");
            hit.shared = true;
            return hit;
        }
        Detection::hit(
            ID,
            self.selection.container,
            evidence(self.selection.container),
        )
    }

    pub(super) fn is_empty(&self) -> bool {
        self.selection.container == "empty"
    }

    pub(super) fn parse(self) -> Result<Document, Error> {
        let Selection { mut entries, media, sidecars, container, completeness_unknown } =
            self.selection;
        let mut doc = Document::new(ID);
        doc.native["container"] = container.into();
        if completeness_unknown {
            doc.diagnostics.push(Diagnostic::info(
                "source_completeness_unknown",
                "conversation",
                "The selected input does not establish whether all Claude export volumes were included.",
            ));
        }
        stage_assets(&mut doc, media)?;

        // Account and billing sidecars are counted, never parsed into records.
        let mut excluded = BTreeMap::<&'static str, usize>::new();
        for entry in entries.iter().filter(|entry| entry.category == Category::Users) {
            count(&mut excluded, "account", rows(&entry.blob)?);
        }
        for (_, category, blob) in &sidecars {
            count(&mut excluded, category, rows(blob)?);
        }

        // A present chat domain is recorded even when it has zero rows.
        if entries
            .iter()
            .any(|entry| matches!(entry.category, Category::Conversations | Category::Snapshot))
        {
            doc.scope.insert("chats".into());
        }
        entries.sort_by(|left, right| order(left).cmp(&order(right)).then_with(|| left.name.cmp(&right.name)));
        for entry in entries {
            match entry.category {
                Category::Projects => business::projects(&mut doc, &entry.blob, &entry.name)?,
                Category::Memories => business::memories(&mut doc, &entry.blob, &entry.name)?,
                Category::Artifacts => business::artifacts(&mut doc, &entry.blob, &entry.name)?,
                Category::Snapshot => conversation::snapshot(&mut doc, &entry.blob, &entry.name)?,
                Category::Conversations => conversation::read(&mut doc, &entry.blob, &entry.name)?,
                Category::Users => {}
            }
        }

        if doc.of("asset").next().is_some() {
            doc.scope.insert("files".into());
        }
        if doc.of("memory_entry").next().is_some() {
            doc.scope.insert("memories".into());
        }
        if !excluded.is_empty() {
            for (category, count) in &excluded {
                doc.diagnostics.push(
                    Diagnostic::info(
                        "source_out_of_scope",
                        category,
                        "Non-AI account data was excluded from the import.",
                    )
                    .counted(*count),
                );
            }
            doc.native["out_of_scope_counts"] = json!(excluded);
        }
        Ok(doc)
    }
}

fn evidence(container: &str) -> &'static str {
    match container {
        "empty" => "Empty Claude conversation array",
        "project_snapshot" => "Claude project snapshot with project and message records",
        "volumes" => "Numbered Claude export volumes or their data_files manifest",
        "json" => "Claude personal export records",
        _ => "Claude personal export records in an archive",
    }
}

/// Lower numbers are read first. Snapshot projects then enrich the full
/// project record instead of replacing it.
fn order(entry: &Entry) -> (u8, u64) {
    let priority = match entry.category {
        Category::Projects => 0,
        Category::Memories => 1,
        Category::Artifacts => 2,
        Category::Snapshot => 3,
        Category::Conversations => 4,
        Category::Users => 5,
    };
    let number = layout::volume_name(&entry.name)
        .map(|(_, number, _)| number)
        .unwrap_or(0);
    (priority, number)
}

/// Stage each media member once. The asset ID keeps the volume namespace while
/// the entry stays the export-relative path so message references can find it.
fn stage_assets(doc: &mut Document, media: Vec<(String, Blob)>) -> Result<(), Error> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    for (name, blob) in media {
        let entry = name
            .split_once("!/")
            .map(|(_, inner)| inner)
            .unwrap_or(name.as_str())
            .to_owned();
        let key = entry.to_lowercase();
        let digest = blob.sha256()?;
        if let Some(existing) = entries.get(&key) {
            // Two volumes may repeat the same media member. Identical bytes
            // are one asset; different bytes are a real source conflict.
            if existing == &digest {
                continue;
            }
            return Err(Error::new(
                "input.conflict",
                "Two Claude volumes expose the same asset path with different bytes",
            ));
        }
        doc.add_asset(&name, &entry, blob)?;
        entries.insert(key, digest);
    }
    Ok(())
}

fn count(counts: &mut BTreeMap<&'static str, usize>, category: &'static str, rows: usize) {
    if rows != 0 {
        *counts.entry(category).or_default() += rows;
    }
}

/// Count rows of an out-of-scope JSON sidecar without retaining its content.
fn rows(blob: &Blob) -> Result<usize, Error> {
    let mut count = 0usize;
    let result = json_records(blob, false, |_| {
        count += 1;
        Ok(())
    });
    match result {
        Ok(()) => Ok(count),
        // A sidecar may be a single JSON object rather than an array. Only a
        // file that parses as JSON at all can be counted.
        Err(error) if error.code == "input.invalid" => match blob.json() {
            Ok(Value::Null) => Ok(0),
            Ok(_) => Ok(1),
            Err(error) => Err(error.into()),
        },
        Err(error) => Err(error.into()),
    }
}

/// Static category names for personal data that is never imported. Only these
/// names are matched; no source key or value enters a diagnostic.
pub(super) fn excluded_category(name: &str) -> Option<&'static str> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = base.split_once('.').map(|(stem, _)| stem).unwrap_or(base);
    let mut buffer = [0u8; 64];
    if stem.is_empty() || stem.len() > buffer.len() {
        return None;
    }
    let lower = &mut buffer[..stem.len()];
    lower.copy_from_slice(stem.as_bytes());
    lower.make_ascii_lowercase();
    let name = std::str::from_utf8(lower).ok()?;
    let name = name.strip_prefix("claude-").unwrap_or(name);
    match name {
        "account" | "accounts" | "accountdata" | "accountinfo" | "accountdetails"
        | "user" | "users" | "userinfo" | "userprofile" | "profile" | "profiles"
        | "personalinfo" | "personalinformation" | "registration" | "registrationinfo"
        | "identity" | "auth" | "sso" | "email" | "emailaddress" | "phone" | "phonenumber"
        | "userid" | "accountid" | "useraccount" | "accountprofile" | "accountmetadata" => {
            Some("account")
        }
        "billing" | "billinginfo" | "billinghistory" | "invoices" | "invoice" | "payments"
        | "payment" | "paymenthistory" | "paymentmethods" | "subscriptions" | "subscription"
        | "stripe" | "credits" | "credit" | "usage" => Some("billing"),
        "login" | "logins" | "loginhistory" | "loginactivity" | "loginevents" | "sessions"
        | "session" | "signin" | "signins" | "signinhistory" | "securitylog"
        | "sessionhistory" | "authentication" | "security" | "devices" => Some("login_history"),
        _ => None,
    }
}
