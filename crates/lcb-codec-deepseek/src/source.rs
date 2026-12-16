//! Select one logical export root before looking at any business sidecars. The
//! registry has already unpacked the primary ZIP. Only a named DeepSeek export
//! in a selected file set is a candidate for one further level of unpacking.
use crate::{conflict, invalid, missing};
use lcb_core::{Archive, Blob, Diagnostic, Error, Input, Members};
use lcb_storage::{json_records, StorageError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};

pub(super) const MANIFEST: &str = "manifest.json";
pub(super) const INDEX: &str = "chat_session_index.json";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    Empty,
    Legacy,
    Archive,
    Session,
}

pub(super) struct Source {
    pub layout: Layout,
    pub container: &'static str,
    pub entries: Vec<String>,
    pub files: Members,
    prefix: String,
}

impl Source {
    pub fn member(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }
}

pub(super) fn first_byte(blob: &Blob) -> Result<Option<u8>, Error> {
    let mut reader = BufReader::new(blob.reader());
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() { return Ok(None); }
        if let Some(&b) = buf.iter().find(|b| !b.is_ascii_whitespace()) { return Ok(Some(b)); }
        let n = buf.len();
        reader.consume(n);
    }
}

// Propagate application errors through the storage visitor without replacing
// e.g. a duplicate-ID error by a generic JSON syntax error.
pub(super) fn records(blob: &Blob, mut visit: impl FnMut(usize, Value) -> Result<(), Error>) -> Result<(), Error> {
    let mut index = 0;
    let mut failure = None;
    let result = json_records(blob, false, |row| {
        if let Err(err) = visit(index, row) {
            failure = Some(err);
            return Err(StorageError::new("input.invalid", "Rejected export record"));
        }
        index += 1;
        Ok(())
    });
    if let Some(err) = failure { return Err(err); }
    Ok(result?)
}

fn legacy(row: &Value) -> bool {
    row["mapping"].as_object().is_some_and(|map| map.values().any(|node| {
        let msg = &node["message"];
        (row["inserted_at"].is_string() || msg["inserted_at"].is_string())
            && msg["fragments"].is_array()
    }))
}

fn session(row: &Value) -> bool {
    row["id"].is_string() && row["inserted_at"].is_string() && row.get("current_message_id").is_some()
        && row["messages"].as_array().is_some_and(|messages| messages.iter().any(|msg| {
            msg["id"].is_u64() && msg["fragments"].is_array() && msg["accumulated_token_usage"].is_number()
                && matches!(msg["role"].as_str(), Some("USER" | "ASSISTANT"))
        }))
}

fn probe(blob: &Blob) -> Result<Option<Layout>, Error> {
    match first_byte(blob)? {
        Some(b'[') => {
            let mut result = Some(Layout::Empty);
            let scan = json_records(blob, false, |row| {
                if legacy(&row) {
                    result = Some(Layout::Legacy);
                } else {
                    result = None;
                    // An empty structural mapping can precede a real conversation.
                    if row["mapping"].as_object().is_some_and(|map|
                        map.values().all(|node| node["message"].is_null())) { return Ok(()); }
                }
                Err(StorageError::new("probe.done", "Conversation fingerprint inspected"))
            });
            match scan {
                Err(e) if e.code == "input.invalid" => Ok(None),
                Err(e) if e.code != "probe.done" => Err(e.into()),
                _ => Ok(result),
            }
        }
        Some(b'{') => match blob.json() {
            Ok(row) if legacy(&row) => Ok(Some(Layout::Legacy)),
            Ok(row) if session(&row) => Ok(Some(Layout::Session)),
            Ok(_) => Ok(None),
            Err(e) if e.code == "input.invalid" => Ok(None),
            Err(e) => Err(e.into()),
        },
        _ => Ok(None),
    }
}

fn shard(name: &str) -> Option<Option<u64>> {
    if name == "conversations.json" { return Some(None); }
    let n = name.strip_prefix("conversations-")?.strip_suffix(".json")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) { return None; }
    Some(Some(n.parse().unwrap_or(u64::MAX)))
}

fn ambiguous<'a>(entries: impl IntoIterator<Item = &'a str>) -> Error {
    let mut error = Error::new("input.ambiguous_set", "Select one DeepSeek export root or archive");
    for name in entries {
        error.diagnostics.push(Diagnostic::info("input.candidate", "volume", "Candidate export entry")
            .at("volume", name, "entry"));
    }
    error
}

#[derive(Default)]
struct Root<'a> {
    manifest: Option<&'a Blob>,
    index: bool,
    sessions: Vec<&'a Blob>,
    shards: Vec<(Option<u64>, &'a str, &'a Blob)>,
}

fn archive_layout(root: &Root<'_>) -> Result<bool, Error> {
    if !root.index && root.sessions.is_empty() { return Ok(false); }
    if let Some(blob) = root.manifest {
        match blob.json() {
            Ok(row) if row.get("export_format_version").is_some() => {
                let version = row["export_format_version"].as_u64().ok_or_else(invalid)?;
                if version != 3 {
                    return Err(Error::new("format.unsupported_version", "Unsupported DeepSeek export version"));
                }
                if !root.index { return Err(missing()); }
                return Ok(true);
            }
            Err(e) if e.code != "input.invalid" => return Err(e.into()),
            _ => {}
        }
    }
    // A typed member plus a partial envelope is not an independent session.
    if root.index || root.manifest.is_some() {
        for blob in &root.sessions {
            if probe(blob)? == Some(Layout::Session) {
                return Err(if root.manifest.is_none() { missing() } else { invalid() });
            }
        }
    }
    Ok(false)
}

fn select(files: Members, volume: &str, raw: bool) -> Result<Option<Source>, Error> {
    let mut roots = BTreeMap::<&str, Root<'_>>::new();
    for (path, blob) in &files {
        let (prefix, name) = path.split_at(path.rfind('/').map_or(0, |pos| pos + 1));
        if let Some(parent) = prefix.strip_suffix("chat_sessions/").filter(|_| name.ends_with(".json")) {
            roots.entry(parent).or_default().sessions.push(blob);
        } else if name == MANIFEST {
            roots.entry(prefix).or_default().manifest = Some(blob);
        } else if name == INDEX {
            roots.entry(prefix).or_default().index = true;
        } else if let Some(number) = shard(name) {
            roots.entry(prefix).or_default().shards.push((number, name, blob));
        }
    }
    let mut candidates = Vec::new();
    for (prefix, root) in roots {
        if archive_layout(&root)? {
            if !root.shards.is_empty() {
                return Err(Error::new("format.ambiguous", "Conflicting conversation and session roots"));
            }
            candidates.push((prefix, Layout::Archive, vec![MANIFEST.to_owned()]));
            continue;
        }
        let mut shards = root.shards;
        shards.sort_unstable_by_key(|s| s.0);
        let mut found = false;
        let mut other = false;
        for (_, _, blob) in &shards {
            match probe(blob)? {
                Some(Layout::Legacy) => found = true,
                Some(Layout::Empty) => {}
                _ => other = true,
            }
        }
        if !found { continue; }
        if other { return Err(conflict()); }
        for pair in shards.windows(2) {
            match (pair[0].0, pair[1].0) {
                (Some(a), Some(b)) if a == b => return Err(conflict()),
                (Some(a), Some(b)) if b - a != 1 => return Err(missing()),
                (None, _) => return Err(ambiguous(shards.iter().map(|s| s.1))),
                _ => {}
            }
        }
        candidates.push((prefix, Layout::Legacy, shards.iter().map(|s| s.1.to_owned()).collect()));
    }
    if candidates.is_empty() && files.len() == 1 {
        let (path, blob) = files.first_key_value().ok_or_else(invalid)?;
        let (prefix, name) = path.split_at(path.rfind('/').map_or(0, |pos| pos + 1));
        if (raw || name.ends_with(".json")) && name != INDEX && name != MANIFEST
            && crate::members::excluded(name).is_none() {
            if let Some(layout) = probe(blob)? {
                candidates.push((prefix, layout, vec![name.to_owned()]));
            }
        }
    }
    if candidates.len() > 1 {
        let names: Vec<_> = candidates.iter().map(|(root, _, entries)| format!("{volume}{root}{}", entries[0])).collect();
        return Err(ambiguous(names.iter().map(String::as_str)));
    }
    let Some((prefix, layout, entries)) = candidates.pop() else { return Ok(None); };
    let container = if layout == Layout::Empty { "empty" }
        else if entries.len() > 1 { "shards" }
        else if raw { "json" } else { "archive" };
    let prefix = prefix.to_owned();
    drop(candidates);
    let selected = if prefix.is_empty() { files } else {
        files.into_iter().filter_map(|(path, blob)| {
            path.strip_prefix(&prefix).map(|name| (name.to_owned(), blob))
        }).collect()
    };
    Ok(Some(Source {layout, container, entries, files: selected, prefix: format!("{volume}{prefix}")}))
}

fn volume_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    let Some(stem) = name.strip_suffix(".zip") else { return false; };
    stem == "deepseek_data" || stem.strip_prefix("deepseek_data-").is_some_and(|batch| !batch.is_empty())
}

pub(super) fn locate(input: &Input) -> Result<Option<Source>, Error> {
    let staged;
    let input = if matches!(input, Input::Prepared { .. }) {
        input
    } else {
        staged = input.stage()?;
        &staged
    };
    let files = input.members()?;
    let mut nested = Vec::new();
    let mut budget = None;
    for (name, blob) in &files {
        if !volume_name(name) || name.split('/').any(|part| part.ends_with("_files")) { continue; }
        if budget.is_none() { budget = Some(Archive::from_members(&files)?); }
        let members = budget.as_mut().ok_or_else(invalid)?.unpack(blob)?;
        if let Some(source) = select(members, &format!("{name}!/"), false)? {
            nested.push(source);
        }
    }
    if let Some(source) = select(files, "", input.is_raw())? { nested.push(source); }
    if nested.len() > 1 {
        let names: Vec<_> = nested.iter().map(|s| s.member(&s.entries[0])).collect();
        return Err(ambiguous(names.iter().map(String::as_str)));
    }
    Ok(nested.pop())
}
