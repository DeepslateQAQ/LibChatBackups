//! Select one backend before resolving any sibling files. Never flatten paths:
//! the same asset ID in another export is not evidence of a local attachment.

use crate::{assets::Catalog, backend, records, ASSETS, BACKEND, ID};
use lcb_core::{Blob, Detection, Diagnostic, Document, Entity, Error, Input, Members};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) struct Source<'a> {
    pub member: &'a str,
    prefix: &'a str,
    backend: &'a Blob,
    container: &'static str,
}

pub(super) fn select<'a>(input: &Input, files: &'a Members) -> Result<Option<Source<'a>>, Error> {
    let mut candidates = Vec::new();
    for (member, blob) in files {
        let (prefix, basename) = member.split_at(member.rfind('/').map_or(0, |i| i + 1));
        let named = basename == BACKEND;
        // A separately selected, renamed JSON still has to match by content.
        // No Grok layout defines nested ZIPs or numbered conversation shards.
        if !(named || files.len() == 1 && (input.is_raw() || basename.ends_with(".json"))) {
            continue;
        }
        if backend::probe(blob, named)? {
            candidates.push(Source {
                member,
                prefix,
                backend: blob,
                container: if files.len() == 1 { "json" } else { "archive" },
            });
        }
    }
    if candidates.len() > 1 {
        let mut error = Error::new("input.ambiguous_set", "Select a single Grok export root");
        for candidate in candidates {
            error.diagnostics.push(
                Diagnostic::info("input.candidate", "volume", "Candidate Grok export root.")
                    .at("volume", candidate.member, "entry"),
            );
        }
        return Err(error);
    }
    Ok(candidates.pop())
}

impl Source<'_> {
    pub fn detection(&self) -> Detection {
        Detection::hit(ID, self.container, "Grok backend conversation and response layout")
    }

    pub fn parse(self, files: &Members) -> Result<Document, Error> {
        let mut import = Import {
            doc: Document::new(ID),
            member: self.member,
            assets: Catalog::new(self.prefix, files),
            excluded: BTreeMap::new(),
        };
        import.doc.native["container"] = self.container.into();
        if self.container == "json" {
            import.doc.diagnostics.push(Diagnostic::info(
                "source_completeness_unknown", "conversation",
                "A standalone Grok backend does not establish export completeness.",
            ));
        }
        backend::parse(self.backend, &mut import)?;
        for (member, blob) in files {
            let Some(relative) = member.strip_prefix(self.prefix) else { continue };
            if member == self.member || is_payload(relative) {
                continue;
            }
            import.companion(relative, member, blob)?;
        }
        import.assets.finish(&mut import.doc)?;
        for (category, count) in &import.excluded {
            import.doc.diagnostics.push(Diagnostic::info(
                "source_out_of_scope", category, "Non-AI account data was excluded from the import.",
            ).counted(*count));
        }
        if !import.excluded.is_empty() {
            import.doc.native["out_of_scope_counts"] = json!(import.excluded);
        }
        Ok(import.doc)
    }
}

fn is_payload(relative: &str) -> bool {
    relative.strip_prefix(ASSETS).and_then(|path| path.strip_suffix("/content"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

pub(super) struct Import<'a> {
    pub doc: Document,
    pub member: &'a str,
    pub assets: Catalog<'a>,
    excluded: BTreeMap<&'static str, usize>,
}

impl Import<'_> {
    pub fn record(&mut self, key: &str, index: usize, mut raw: Value) -> Result<(), Error> {
        self.exclude_fields(&mut raw);
        if key == "conversations" {
            records::conversation(self, index, raw)
        } else {
            records::business(self, key, index, raw)
        }
    }

    pub fn extra(&mut self, key: &str, mut value: Value) -> Result<(), Error> {
        if let Some(category) = excluded_category(key) {
            self.exclude(category, &value);
            return Ok(());
        }
        self.exclude_fields(&mut value);
        self.extension("backend", key, self.member, value)
    }

    fn companion(&mut self, relative: &str, member: &str, blob: &Blob) -> Result<(), Error> {
        // Only the backend's own sidecars are part of this export. In
        // particular a folder selection may include unrelated subdirectories.
        let root = relative.split('/').next().unwrap_or_default();
        if let Some(category) = relative.split('/').find_map(excluded_category) {
            let mut count = 0;
            if relative.ends_with(".json") {
                match lcb_storage::json_records(blob, false, |_| {
                    count += 1;
                    Ok(())
                }) {
                    Ok(()) => {}
                    Err(e) if e.code == "input.invalid" => count = 1,
                    Err(e) => return Err(e.into()),
                }
            } else {
                count = 1;
            }
            *self.excluded.entry(category).or_default() += count;
        } else if relative.ends_with(".zip") || root == "__MACOSX" || root == ".DS_Store" {
            // Not a supported business member or volume.
        } else if relative.ends_with(".json") && (!relative.contains('/') || root.starts_with("prod-")) {
            let mut value = blob.json()?;
            self.exclude_fields(&mut value);
            self.extension("member", relative, member, value)?;
        } else if !relative.contains('/') || root.starts_with("prod-") {
            // Unknown binary business data stays accessible via read_asset,
            // never a byte array embedded in the extension JSON.
            let id = format!("{ID}:member:{relative}");
            self.doc.add_asset(&id, member, blob.clone())?;
            self.doc.scope.insert("files".into());
            self.extension("member", relative, member, json!({"asset_id":id}))?;
        }
        Ok(())
    }

    fn extension(&mut self, origin: &str, key: &str, member: &str, value: Value) -> Result<(), Error> {
        let mut data = json!({"source":ID, "key":key, "source_member":member});
        data["payload"] = value;
        self.doc.push(Entity::new("extension", format!("{ID}:{origin}:{key}"), data))
    }

    fn exclude(&mut self, category: &'static str, value: &Value) {
        let n = match value {
            Value::Null => 0,
            Value::Array(rows) => rows.len(),
            _ => 1,
        };
        if n != 0 {
            *self.excluded.entry(category).or_default() += n;
        }
    }

    // Remove structured exports before retaining native records, including
    // copies in wrappers. Never inspect or rewrite free-form message text.
    fn exclude_fields(&mut self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                let response = fields.contains_key("_id") && fields.contains_key("sender");
                fields.retain(|key, item| {
                    if response && matches!(key.as_str(), "agent_thinking_traces" | "steps" | "card_attachments_json") {
                        return true;
                    }
                    if let Some(category) = excluded_category(key) {
                        self.exclude(category, item);
                        return false;
                    }
                    self.exclude_fields(item);
                    true
                });
            }
            Value::Array(items) => {
                for item in items {
                    self.exclude_fields(item);
                }
            }
            _ => {}
        }
    }
}

// Match the service names as well as the snake/camel-case JSON categories.
// Only static category names, never a source key or value, enter diagnostics.
fn excluded_category(key: &str) -> Option<&'static str> {
    // This also runs for every field of a response. The longest known
    // category fits here, so avoid allocating normalized copies of keys.
    let mut buf = [0; 64];
    let key = key.split('.').next()?;
    let lower = buf.get_mut(..key.len())?;
    lower.copy_from_slice(key.as_bytes());
    lower.make_ascii_lowercase();
    let mut name = std::str::from_utf8(lower).ok()?;
    for prefix in ["prod-", "mc-", "grok-", "xai-"] {
        name = name.strip_prefix(prefix).unwrap_or(name);
    }
    let name = name.strip_suffix("-service").or_else(|| name.strip_suffix("-server")).unwrap_or(name);
    let mut normalized = [0; 64];
    let mut n = 0;
    for b in name.bytes().filter(|b| !matches!(b, b'-' | b'_' | b' ')) {
        normalized[n] = b;
        n += 1;
    }
    match std::str::from_utf8(&normalized[..n]).ok()? {
        "account" | "accounts" | "accountdata" | "accountinfo" | "accountdetails"
        | "user" | "users" | "userinfo" | "userprofile" | "profile" | "profiles"
        | "personalinfo" | "personalinformation" | "registration" | "registrationinfo"
        | "identity" | "auth" | "sso" | "email" | "emailaddress" | "phone" | "phonenumber"
        | "userid" | "accountid" | "useraccount" | "accountprofile" | "accountmetadata" => Some("account"),
        "billing" | "billinginfo" | "billinghistory" | "invoices" | "invoice" | "payments" | "payment"
        | "paymenthistory" | "paymentmethods" | "subscriptions" | "subscription" | "stripe" => Some("billing"),
        "login" | "logins" | "loginhistory" | "loginactivity" | "loginevents" | "sessions"
        | "signin" | "signins" | "signinhistory" | "securitylog" | "sessionhistory"
        | "authentication" | "security" | "devices" => Some("login_history"),
        _ => None,
    }
}
