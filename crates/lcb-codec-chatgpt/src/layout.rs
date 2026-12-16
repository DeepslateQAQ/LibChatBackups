//! Identify a single export before opening any sidecars. A volume has its own
//! member namespace; never flatten several ZIPs into one map of filenames.
use crate::{conflict, invalid, nonempty};
use lcb_core::{Archive, Blob, Diagnostic, Error, Input, Members};
use lcb_storage::{json_records, StorageError};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub(super) struct Member {
    pub name: String,
    pub source: String,
    pub blob: Blob,
}

pub(super) struct Export {
    pub container: &'static str,
    pub completeness_unknown: bool,
    pub shards: Vec<Member>,
    pub companions: Vec<Member>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    ChatGpt,
    Empty,
    Other,
}

// Stop as soon as a real message distinguishes this source. Parsing, unlike
// probing, will validate every record, including the rest of this same array.
fn probe(blob: &Blob) -> Result<Evidence, Error> {
    let mut evidence = Evidence::Empty;
    let result = json_records(blob, false, |row| {
        evidence = Evidence::Other;
        let Some(mapping) = row["mapping"].as_object() else {
            return Err(StorageError::new("probe.done", "Not a mapping"));
        };
        let mut messages = mapping.values().map(|n| &n["message"]).filter(|m| !m.is_null()).peekable();
        if messages.peek().is_none() {
            return Ok(());
        }
        if messages.any(|m| {
            nonempty(&m["author"]["role"]).is_some() && nonempty(&m["content"]["content_type"]).is_some()
        }) {
            evidence = Evidence::ChatGpt;
        }
        Err(StorageError::new("probe.done", "Message inspected"))
    });
    match result {
        Ok(()) => Ok(evidence),
        Err(e) if e.code == "probe.done" => Ok(evidence),
        Err(e) if e.code == "input.invalid" => Ok(Evidence::Other),
        Err(e) => Err(e.into()),
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn shard(name: &str) -> Option<Option<u64>> {
    if name == "conversations.json" {
        return Some(None);
    }
    let digits = name.strip_prefix("conversations-")?.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Some(digits.parse().unwrap_or(u64::MAX)))
}

// Privacy Portal labels, or individual ChatGPT data-control parts. In
// particular, conversations-NNN.zip belongs to a different product.
static VOLUME: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"^(?:(Conversations|Files)__([^/]+?)|([^/]+-chatgpt-[0-9]+))(?:-part-([0-9]+)(?:-of-([0-9]+))?)?\.zip$",
).expect("constant volume pattern"));

#[derive(Default)]
struct Sequence {
    numbers: BTreeSet<u64>,
    total: Option<u64>,
    unnumbered: bool,
}

impl Sequence {
    fn add(&mut self, number: Option<u64>, total: Option<u64>) -> Result<(), Error> {
        if let Some(n) = number {
            if !self.numbers.insert(n) {
                return Err(conflict());
            }
        } else if std::mem::replace(&mut self.unnumbered, true) {
            return Err(conflict());
        }
        if let Some(total) = total {
            if total == 0 || self.total.is_some_and(|n| n != total) {
                return Err(conflict());
            }
            self.total = Some(total);
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Error> {
        if self.unnumbered && !self.numbers.is_empty() {
            return Err(conflict());
        }
        check_numbers(&self.numbers)?;
        if let Some(total) = self.total {
            if self.numbers.len() as u64 != total || self.numbers.first().is_none_or(|n| *n > 1) {
                return Err(missing());
            }
        }
        Ok(())
    }
}

fn check_numbers(numbers: &BTreeSet<u64>) -> Result<(), Error> {
    if let (Some(first), Some(last)) = (numbers.first(), numbers.last()) {
        if *last == u64::MAX || last - first != numbers.len() as u64 - 1 {
            return Err(missing());
        }
    }
    Ok(())
}

fn missing() -> Error {
    Error::new("input.missing_part", "A ChatGPT export volume or conversation shard is missing")
}

fn ambiguous<'a>(entries: impl IntoIterator<Item = &'a str>) -> Error {
    // The caller can only resolve an ambiguous selection by naming one of the
    // relative entries, so both the detail and the path must carry the entry.
    let mut error = Error::new("input.ambiguous_set", "Select one of the ChatGPT export sets");
    for entry in entries {
        let mut diagnostic = Diagnostic::info("input.candidate", "volume", entry);
        diagnostic.path = Some(format!("volume/{entry}/entry"));
        error.diagnostics.push(diagnostic);
    }
    error
}

#[derive(Default)]
struct Batch {
    conversations: Sequence,
    files: Sequence,
    volumes: Vec<(bool, u64, String, Blob)>,
}

#[derive(Default)]
struct Candidate {
    entry: String,
    // The declared volume-set identity. Only an attachment set with this same
    // id and root belongs to the export; a flat file has no id to match.
    batch: Option<String>,
    volumes: Vec<String>,
    shards: Vec<(Option<u64>, Member)>,
    companions: Vec<Member>,
    portal: bool,
    declared: bool,
}

impl Candidate {
    fn add(&mut self, name: &str, source: String, blob: Blob) {
        let file = Member { name: name.into(), source, blob };
        if let Some(number) = shard(name) {
            self.shards.push((number, file));
        } else {
            self.companions.push(file);
        }
    }

    fn evidence(&self) -> Result<Evidence, Error> {
        let mut result = Evidence::Empty;
        for (_, member) in &self.shards {
            match probe(&member.blob)? {
                Evidence::ChatGpt => return Ok(Evidence::ChatGpt),
                Evidence::Other => result = Evidence::Other,
                Evidence::Empty => {}
            }
        }
        Ok(if self.shards.is_empty() { Evidence::Other } else { result })
    }

    fn finish(mut self, empty: bool, raw: bool) -> Result<Export, Error> {
        self.shards.sort_by_key(|(n, _)| *n);
        let numbers: BTreeSet<_> = self.shards.iter().filter_map(|(n, _)| *n).collect();
        if !numbers.is_empty() && self.shards[0].0.is_none() {
            return Err(ambiguous(self.shards.iter().map(|(_, m)| m.source.as_str())));
        }
        check_numbers(&numbers)?;
        if !self.portal && !numbers.is_empty() && numbers.len() != self.shards.len() {
            return Err(conflict());
        }
        let container = if empty {
            "empty"
        } else if self.portal {
            "privacy_portal"
        } else if !numbers.is_empty() {
            "shards"
        } else if raw {
            "json"
        } else {
            "archive"
        };
        Ok(Export {
            container,
            completeness_unknown: !self.declared && (raw || self.shards.len() == 1),
            shards: self.shards.into_iter().map(|(_, member)| member).collect(),
            companions: self.companions,
        })
    }
}

fn inside<'a>(prefix: &str, path: &'a str) -> Option<&'a str> {
    if prefix.is_empty() { Some(path) } else { path.strip_prefix(prefix)?.strip_prefix('/') }
}

fn add_volume(candidate: &mut Candidate, volume: &str, files: Members, attachment: bool) -> Result<(), Error> {
    let mut roots = files.keys().filter_map(|path| {
        let (root, name) = split(path);
        (shard(name).is_some() || matches!(name, "library_files.json" | "conversation_asset_file_names.json")).then_some(root)
    });
    let prefix = roots.next().unwrap_or_default();
    if roots.any(|p| p != prefix) {
        return Err(ambiguous(files.keys().filter(|p| shard(split(p).1).is_some()).map(String::as_str)));
    }
    let prefix = prefix.to_owned();
    for (path, blob) in files {
        let Some(name) = inside(&prefix, &path) else { continue };
        if attachment && shard(name).is_some() {
            return Err(conflict());
        }
        candidate.add(name, format!("{volume}!/{path}"), blob);
    }
    Ok(())
}

fn register_volume(batches: &mut BTreeMap<(String, String), Batch>, path: &str, blob: &Blob) -> Result<(), Error> {
    let (prefix, name) = split(path);
    let Some(captures) = VOLUME.captures(name) else { return Ok(()) };
    // ChatGPT attachments can themselves be ZIPs. Only a branded volume
    // or a labelled entry in the portal directory is a nested container.
    if !name.contains("-chatgpt-") && split(prefix).1 != "User Online Activity" { return Ok(()) }
    let attachment = captures.get(1).is_some_and(|kind| kind.as_str() == "Files");
    let key = captures.get(2).or_else(|| captures.get(3)).ok_or_else(invalid)?.as_str();
    let number = |n| captures.get(n).map(|m| m.as_str().parse::<u64>().map_err(|_| invalid())).transpose();
    let part = number(4)?;
    let batch = batches.entry((prefix.into(), key.into())).or_default();
    let sequence = if attachment { &mut batch.files } else { &mut batch.conversations };
    sequence.add(part, number(5)?)?;
    batch.volumes.push((attachment, part.unwrap_or_default(), path.into(), blob.clone()));
    Ok(())
}

// A manifest is not a fingerprint. Consult it only after chat records have
// identified this input, and never follow a declared path outside the export.
// In particular, another selected export's member with the same basename must
// not satisfy a volume this export declares as missing.
fn check_manifest(candidate: &mut Candidate) -> Result<(), Error> {
    for member in &candidate.companions {
        if member.name != "export_manifest.json" { continue }
        if member.blob.len() > 16 << 20 {
            return Err(Error::new("archive.limit_exceeded", "ChatGPT export manifest is too large"));
        }
        let manifest = member.blob.json()?;
        // Only this export's conversation shards and its consumed outer
        // volumes can satisfy a declared member. A payload inside an
        // attachment volume is not a volume of its own.
        let names: BTreeSet<_> = candidate.shards.iter().map(|(_, m)| m.name.as_str())
            .chain(candidate.volumes.iter().map(String::as_str)).collect();
        let mut check = |path: &str| -> Result<(), Error> {
            let name = split(path).1;
            if shard(name).is_some() || VOLUME.is_match(name) {
                let found = names.contains(path)
                    || names.iter().any(|available| split(available).1 == name);
                if !found {
                    return Err(missing());
                }
                candidate.declared = true;
            }
            Ok(())
        };
        for list in [&manifest, &manifest["files"], &manifest["data_files"], &manifest["volumes"], &manifest["entries"]] {
            if let Some(rows) = list.as_array() {
                for row in rows {
                    if let Some(path) = row.as_str().or_else(|| ["name", "path", "filename", "file_name"].iter().find_map(|key| row[*key].as_str())) {
                        check(path)?;
                    }
                }
            } else if let Some(rows) = list.as_object() {
                for path in rows.keys() { check(path)?; }
            }
        }
    }
    Ok(())
}

pub(super) fn discover(input: &Input) -> Result<Option<Export>, Error> {
    let selected = input.members()?;
    let mut batches = BTreeMap::new();
    let mut roots = BTreeMap::<&str, Candidate>::new();
    for (path, blob) in &selected {
        let (prefix, name) = split(path);
        if shard(name).is_some() {
            let root = roots.entry(prefix).or_insert_with(|| Candidate { entry: path.clone(), ..Default::default() });
            root.add(name, path.clone(), blob.clone());
        } else if name.ends_with(".zip") {
            register_volume(&mut batches, path, blob)?;
        }
    }
    if roots.is_empty() && batches.is_empty() && selected.len() == 1 {
        let (path, blob) = selected.first_key_value().ok_or_else(invalid)?;
        if !input.is_raw() && !path.ends_with(".json") { return Ok(None) }
        if matches!(split(path).1, "manifest.json" | "export_manifest.json" | "projects.json" | "memories.json"
            | "library_files.json" | "shared_conversations.json" | "user_settings.json" | "chat_session_index.json") {
            return Ok(None);
        }
        let mut single = Candidate { entry: path.clone(), ..Default::default() };
        single.add("conversations.json", path.clone(), blob.clone());
        roots.insert(split(path).0, single);
    }

    let mut matches = Vec::new();
    let mut empty = Vec::new();
    for (prefix, candidate) in roots {
        match candidate.evidence()? {
            Evidence::ChatGpt => matches.push((prefix, candidate)),
            Evidence::Empty if selected.len() == 1 || ["library_files.json", "user_settings.json", "conversation_asset_file_names.json"]
                .iter().any(|name| selected.contains_key(&if prefix.is_empty() { (*name).to_owned() } else { format!("{prefix}/{name}") })) => {
                empty.push((prefix, candidate));
            }
            _ => {}
        }
    }
    let mut archive = if batches.is_empty() { None } else { Some(Archive::from_members(&selected)?) };
    let mut attachments = Vec::new();
    for ((prefix, key), mut batch) in batches {
        let Some(archive) = &mut archive else { break };
        batch.volumes.sort_by_key(|(files, part, _, _)| (*files, *part));
        if !batch.volumes.iter().any(|volume| !volume.0) {
            // An attachment set is not a fingerprint. Hold it until the
            // conversation set that declares the same id is identified.
            attachments.push((prefix, key, batch));
            continue;
        }
        let entry = batch.volumes.iter().find(|volume| !volume.0)
            .map(|volume| volume.2.clone()).ok_or_else(invalid)?;
        let mut candidate = Candidate { portal: true, batch: Some(key), entry, ..Default::default() };
        let volumes = std::mem::take(&mut batch.volumes);
        let mut files = Vec::new();
        for (attachment, _, name, blob) in volumes {
            if attachment { files.push((name, blob)); continue }
            candidate.volumes.push(name.clone());
            add_volume(&mut candidate, &name, archive.unpack(&blob)?, false)?;
        }
        let evidence = candidate.evidence()?;
        if evidence == Evidence::Other { continue }
        batch.conversations.check()?;
        batch.files.check()?;
        candidate.declared = batch.conversations.total.is_some();
        for (name, blob) in files {
            candidate.volumes.push(name.clone());
            add_volume(&mut candidate, &name, archive.unpack(&blob)?, true)?;
        }
        let prefix = selected.get_key_value(&candidate.entry).map(|(p, _)| split(p).0).ok_or_else(invalid)?;
        if evidence == Evidence::Empty { empty.push((prefix, candidate)); }
        else { matches.push((prefix, candidate)); }
    }
    for (prefix, key, batch) in attachments {
        let Some(archive) = &mut archive else { break };
        let found = matches.iter_mut().chain(empty.iter_mut())
            .find(|(root, candidate)| *root == prefix && candidate.batch.as_deref() == Some(key.as_str()));
        let Some((_, candidate)) = found else { continue };
        batch.files.check()?;
        for (_, _, name, blob) in batch.volumes {
            candidate.volumes.push(name.clone());
            add_volume(candidate, &name, archive.unpack(&blob)?, true)?;
        }
    }
    let no_messages = matches.is_empty();
    if no_messages { matches = empty; }
    if matches.len() > 1 {
        return Err(ambiguous(matches.iter().map(|(_, c)| c.entry.as_str())));
    }
    let Some((prefix, mut candidate)) = matches.pop() else { return Ok(None) };
    for (path, blob) in &selected {
        let Some(name) = inside(prefix, path) else { continue };
        if path == &candidate.entry || shard(name).is_some() || VOLUME.is_match(name) { continue }
        if candidate.portal && name != "export_manifest.json" { continue }
        if let Some((directory, _)) = name.split_once('/') {
            // A selected parent may also contain unrelated exports. Never
            // import their sidecars, account information or attachments.
            if !matches!(directory, "dalle-generations" | "files" | "audio" | "assets" | "attachments" | "images" | "video")
                && !name.contains("/audio/") && !name.contains("/video/") { continue }
        }
        candidate.add(name, path.clone(), blob.clone());
    }
    check_manifest(&mut candidate)?;
    Ok(Some(candidate.finish(no_messages, input.is_raw())?))
}
