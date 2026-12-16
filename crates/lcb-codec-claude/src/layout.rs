//! Pick one Claude personal export out of a selected file set and classify its
//! business members.
//!
//! A Claude export is either a directory or ZIP containing the same flat
//! records (`conversations.json`, `projects.json`, `memories.json`,
//! `artifacts.json`, `users.json`, media below known directories), a set of
//! numbered category volumes such as `conversations-000.zip`, or the
//! `data_files` manifest that declares those local volumes. Registry already
//! unpacked the primary ZIP, so an isolated volume arrives as its inner
//! records.
//!
//! Member names are relative to the identified export root. A member that came
//! out of a nested volume is prefixed with that volume and `!/`, for example
//! `conversations-000.zip!/conversations.json`. The prefix is the only way two
//! volumes can expose the same inner path without flattening their namespaces.
//!
//! The manifest is consumed here and is not returned: it declares layout, not
//! business records. `users.json` is returned as an out-of-scope account
//! record so the caller can count it, but this module never reads its content.
//! Every nested read is accounted against the cumulative archive budget built
//! from the selected members.

use lcb_core::{Archive, Blob, Diagnostic, Error, Input, Members};
use lcb_storage::{json_records, StorageError};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};

/// The local declaration for split exports. It is not a format fingerprint.
const MANIFEST: &str = "manifest.json";
/// Same declaration limit used by the storage manifest reader.
const MANIFEST_LIMIT: u64 = 16 << 20;
/// A project snapshot is one object, so it cannot be streamed record by record.
const SNAPSHOT_LIMIT: u64 = 1 << 30;
/// Homogeneous exports are decided by the first records. Bound the probe on a
/// huge array belonging to another product rather than reading all of it.
const PROBE_ROWS: usize = 64;
const PROBE_DONE: &str = "probe.done";

/// Only these directories carry binaries that belong to Claude records. A
/// selected parent may contain unrelated exports; their media must not leak in.
pub(super) const MEDIA: [&str; 4] = ["voice_recordings", "files", "attachments", "artifacts"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Category {
    Conversations,
    Projects,
    Memories,
    Artifacts,
    Users,
    Snapshot,
}

impl Category {
    fn slug(self) -> &'static str {
        match self {
            Self::Conversations => "conversations",
            Self::Projects => "projects",
            Self::Memories => "memories",
            Self::Artifacts => "artifacts",
            Self::Users => "users",
            Self::Snapshot => "snapshot",
        }
    }
}

/// One business record file, named relative to the export root.
pub(super) struct Entry {
    pub name: String,
    pub category: Category,
    pub blob: Blob,
}

/// The chosen export: records, staged media and counted privacy sidecars.
pub(super) struct Selection {
    pub entries: Vec<Entry>,
    pub media: Vec<(String, Blob)>,
    pub sidecars: Vec<(String, &'static str, Blob)>,
    pub container: &'static str,
    pub completeness_unknown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    Record(Category),
    Empty,
    Other,
}

impl Probe {
    fn category(self) -> Option<Category> {
        match self {
            Self::Record(category) => Some(category),
            // An empty array establishes the conversation domain without a
            // platform-specific record; Registry reports it as a shared empty.
            Self::Empty => Some(Category::Conversations),
            Self::Other => None,
        }
    }
}

/// One member that established Claude evidence. `number` keeps both the
/// sequence value and its original digit width for gap diagnostics.
struct Lead {
    entry: String,
    category: Category,
    number: Option<(u64, usize)>,
    volume: bool,
    empty: bool,
}

struct Raw {
    blob: Blob,
    category: Category,
}

struct Volume {
    blob: Blob,
    /// Each volume is opened once. Account volumes never supply evidence, so
    /// they stay packed until a real Claude record selects this root.
    inner: Option<Members>,
}

#[derive(Default)]
struct Root {
    raw: BTreeMap<String, Raw>,
    volumes: BTreeMap<String, Volume>,
    manifest: Option<Blob>,
    leads: Vec<Lead>,
}

impl Root {
    /// A category may be split over numbered volumes, but it cannot be
    /// represented twice (for example both a raw file and a volume).
    fn check_representations(&self) -> Result<(), Error> {
        let mut seen: BTreeMap<Category, &Lead> = BTreeMap::new();
        let mut numbers = BTreeMap::new();
        let mut conflicts = BTreeSet::new();
        for lead in &self.leads {
            if let Some((number, _)) = lead.number {
                if let Some(previous) = numbers.insert((lead.category, number), lead) {
                    conflicts.insert(previous.entry.clone());
                    conflicts.insert(lead.entry.clone());
                }
            }
            match seen.get(&lead.category) {
                None => {
                    seen.insert(lead.category, lead);
                }
                Some(previous)
                    if previous.volume
                        && lead.volume
                        && previous.number.is_some()
                        && lead.number.is_some()
                        && previous.number.map(|number| number.0)
                            != lead.number.map(|number| number.0) => {}
                Some(previous) => {
                    conflicts.insert(previous.entry.clone());
                    conflicts.insert(lead.entry.clone());
                }
            }
        }
        if conflicts.is_empty() {
            Ok(())
        } else {
            Err(ambiguous(conflicts))
        }
    }

    /// A gap between selected volumes cannot be repaired by reordering.
    /// A standalone or partial selection may start at a nonzero number.
    fn check_sequence(&self) -> Result<(), Error> {
        let mut groups: BTreeMap<Category, Vec<(u64, usize)>> = BTreeMap::new();
        for lead in &self.leads {
            if let Some(number) = lead.number {
                groups.entry(lead.category).or_default().push(number);
            }
        }
        let mut missing = BTreeSet::new();
        for (category, numbers) in groups {
            let mut values: Vec<u64> = numbers.iter().map(|(number, _)| *number).collect();
            values.sort_unstable();
            values.dedup();
            let mut expected = values.first().copied().unwrap_or_default();
            for value in values {
                if value != expected {
                    let width = numbers.iter().map(|(_, width)| *width).max().unwrap_or(3).max(3);
                    missing.insert(format!("{}-{:0width$}.zip", category.slug(), expected));
                    break;
                }
                expected = expected.saturating_add(1);
            }
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(missing_error(missing))
        }
    }

    /// A manifest is only consulted after records identified the root. Its
    /// `export_url` values are never followed: the selected tree is the only
    /// input.
    fn validate_manifest(&self, selected: &Members, prefix: &str) -> Result<Option<Value>, Error> {
        let Some(blob) = &self.manifest else {
            return Ok(None);
        };
        if blob.len() > MANIFEST_LIMIT {
            return Err(Error::new(
                "archive.limit_exceeded",
                "Claude export manifest exceeds the size limit",
            ));
        }
        let value = blob.json()?;
        let Some(data_files) = value.get("data_files") else {
            // A generic manifest from another product supplies no layout.
            return Ok(None);
        };
        let Some(rows) = data_files.as_array() else {
            return Err(invalid());
        };
        if let Some(total) = value.get("total_files") {
            if total.as_u64() != Some(rows.len() as u64) {
                return Err(invalid());
            }
        }
        if rows.is_empty() {
            return Err(invalid());
        }
        let mut declared = BTreeSet::new();
        let mut absent = BTreeSet::new();
        for row in rows {
            let Some(filename) = row["filename"].as_str() else {
                return Err(invalid());
            };
            if !relative(filename) {
                return Err(invalid());
            }
            let Some(category) = row["category"].as_str().and_then(category_slug) else {
                return Err(invalid());
            };
            // The declared category and the declared file name must describe
            // the same records; a contradictory manifest is not repairable.
            let actual = volume_name(filename)
                .map(|(category, _, _)| category)
                .or_else(|| known_json(filename));
            if actual != Some(category) {
                return Err(invalid());
            }
            if !declared.insert(filename.to_lowercase()) {
                return Err(invalid());
            }
            if resolve(selected, prefix, filename).is_none() {
                absent.insert(filename.to_owned());
            }
        }
        if absent.is_empty() {
            Ok(Some(value))
        } else {
            Err(missing_error(absent))
        }
    }

    /// Flatten the chosen root. Raw records keep their own names, media keeps
    /// its relative directory, and each volume keeps a namespace of its own.
    fn finish(
        &self,
        selected: &Members,
        prefix: &str,
        archive: &mut Archive,
        manifest: Option<&Value>,
    ) -> Result<(Vec<Entry>, Vec<(String, Blob)>, Vec<(String, &'static str, Blob)>), Error> {
        let mut entries = Vec::new();
        let mut media = Vec::new();
        let mut sidecars = Vec::new();
        let mut seen = BTreeSet::new();

        for (name, raw) in &self.raw {
            if seen.insert(name.clone()) {
                entries.push(Entry {
                    name: name.clone(),
                    category: raw.category,
                    blob: raw.blob.clone(),
                });
            }
        }
        for (path, blob) in selected {
            let Some(relative_path) = inside(prefix, path) else {
                continue;
            };
            if relative_path == MANIFEST || self.volumes.contains_key(relative_path) {
                continue;
            }
            if !seen.insert(relative_path.to_owned()) {
                continue;
            }
            if is_media(relative_path) {
                media.push((relative_path.to_owned(), blob.clone()));
            } else if let Some(category) = sidecar_category(relative_path) {
                sidecars.push((relative_path.to_owned(), category, blob.clone()));
            }
        }
        for (name, volume) in &self.volumes {
            let inner = match &volume.inner {
                Some(inner) => Members::clone(inner),
                None => archive.unpack(&volume.blob)?,
            };
            for (inner_name, blob) in &inner {
                let full = format!("{name}!/{inner_name}");
                if !seen.insert(full.clone()) {
                    continue;
                }
                if is_media(inner_name) {
                    media.push((full, blob.clone()));
                } else if let Some(category) = member_category(inner_name, blob)? {
                    entries.push(Entry {
                        name: full,
                        category,
                        blob: blob.clone(),
                    });
                } else if let Some(category) = sidecar_category(inner_name) {
                    sidecars.push((full, category, blob.clone()));
                }
            }
        }
        if let Some(manifest) = manifest {
            for row in manifest["data_files"].as_array().into_iter().flatten() {
                let Some(filename) = row["filename"].as_str() else {
                    continue;
                };
                let Some(actual) = resolve(selected, prefix, filename) else {
                    continue;
                };
                let relative_path = inside(prefix, actual).unwrap_or(filename);
                if relative_path.rsplit('/').next() == Some(MANIFEST)
                    || self.volumes.contains_key(relative_path)
                    || !seen.insert(relative_path.to_owned())
                {
                    continue;
                }
                let Some(blob) = selected.get(actual) else {
                    continue;
                };
                if is_media(relative_path) {
                    media.push((relative_path.to_owned(), blob.clone()));
                } else if let Some(category) = sidecar_category(relative_path) {
                    sidecars.push((relative_path.to_owned(), category, blob.clone()));
                } else if let Some(category) = member_category(relative_path, blob)? {
                    entries.push(Entry {
                        name: relative_path.to_owned(),
                        category,
                        blob: blob.clone(),
                    });
                }
            }
        }
        Ok((entries, media, sidecars))
    }
}

/// Locate one Claude export, keeping the selected root and volume namespaces.
pub(super) fn select(input: &Input) -> Result<Option<Selection>, Error> {
    let staged = input.stage()?;
    let selected = staged.members()?;
    if selected.is_empty() {
        return Ok(None);
    }
    // Count the whole selected set first; nested volumes then share the same
    // entry, byte and path-conflict budget.
    let mut archive = Archive::from_members(&selected)?;
    let single = selected.len() == 1;
    let mut roots: BTreeMap<String, Root> = BTreeMap::new();

    for (path, blob) in &selected {
        let (prefix, name) = split(path);
        let root = roots.entry(prefix.to_owned()).or_default();
        if name == MANIFEST {
            root.manifest = Some(blob.clone());
            continue;
        }
        if let Some((category, number, width)) = volume_name(name) {
            if category == Category::Users {
                root.volumes
                    .insert(name.to_owned(), Volume { blob: blob.clone(), inner: None });
                continue;
            }
            let inner = archive.unpack(blob)?;
            if let Some(empty) = volume_evidence(&inner, category)? {
                root.leads.push(Lead {
                    entry: path.clone(),
                    category,
                    number: Some((number, width)),
                    volume: true,
                    empty,
                });
            }
            root.volumes
                .insert(name.to_owned(), Volume { blob: blob.clone(), inner: Some(inner) });
            continue;
        }
        if !name.ends_with(".json") && !single {
            continue;
        }
        let known = known_json(name);
        if known == Some(Category::Users) {
            // Account data is out of scope, but the caller still counts it.
            root.raw.insert(name.to_owned(), Raw { blob: blob.clone(), category: Category::Users });
            continue;
        }
        let probe = probe_json(name, blob, single)?;
        let category = known.or(probe.category());
        if let Some(category) = category {
            root.raw.insert(name.to_owned(), Raw { blob: blob.clone(), category });
        }
        // Only content evidence claims a root. A file whose name merely looks
        // like a Claude record must not create a fingerprint.
        if let Some(category) = probe.category() {
            root.leads.push(Lead {
                entry: path.clone(),
                category,
                number: None,
                volume: false,
                empty: probe == Probe::Empty,
            });
        }
    }

    let mut candidates: Vec<(String, Root)> = roots
        .into_iter()
        .filter(|(_, root)| !root.leads.is_empty())
        .collect();
    // An empty generic conversation array cannot compete with a real
    // fingerprint in a different root.
    if candidates.iter().any(|(_, root)| root.leads.iter().any(|lead| !lead.empty)) {
        candidates.retain(|(_, root)| root.leads.iter().any(|lead| !lead.empty));
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    if candidates.len() > 1 {
        return Err(ambiguous(
            candidates
                .iter()
                .filter_map(|(_, root)| root.leads.first().map(|lead| lead.entry.clone())),
        ));
    }
    let Some((prefix, root)) = candidates.pop() else {
        return Ok(None);
    };
    root.check_representations()?;
    let manifest = root.validate_manifest(&selected, &prefix)?;
    root.check_sequence()?;
    let empty = root.leads.iter().all(|lead| lead.empty);
    let container = if empty {
        "empty"
    } else if manifest.is_some() || root.leads.iter().any(|lead| lead.volume) {
        "volumes"
    } else if root.leads.iter().any(|lead| lead.category == Category::Snapshot) {
        "project_snapshot"
    } else if staged.is_raw() {
        "json"
    } else {
        "archive"
    };
    let completeness_unknown = manifest.is_none() && root.leads.len() == 1;
    let (entries, media, sidecars) = root.finish(&selected, &prefix, &mut archive, manifest.as_ref())?;
    Ok(Some(Selection { entries, media, sidecars, container, completeness_unknown }))
}

/// Classify one member by its file name and a bounded content probe.
pub(super) fn member_category(name: &str, blob: &Blob) -> Result<Option<Category>, Error> {
    let (_, base) = split(name);
    if let Some(category) = known_json(base) {
        return Ok(Some(category));
    }
    if snapshot_name(base) || base.ends_with(".json") || !base.contains('.') {
        return Ok(probe_json(base, blob, true)?.category());
    }
    Ok(None)
}

fn missing_error<N: Into<String>>(names: impl IntoIterator<Item = N>) -> Error {
    let mut error = Error::new(
        "input.missing_part",
        "A Claude export member declared by the manifest or its numbering is missing",
    );
    for name in names {
        let name: String = name.into();
        error.diagnostics.push(
            Diagnostic::info("input.missing_part", "volume", &name).at("volume", &name, "file"),
        );
    }
    error
}

fn ambiguous<E: AsRef<str>>(entries: impl IntoIterator<Item = E>) -> Error {
    let mut error = Error::new(
        "input.ambiguous_set",
        "Select one Claude export root or volume set",
    );
    for entry in entries {
        let entry: &str = entry.as_ref();
        error.diagnostics.push(
            Diagnostic::info("input.candidate", "volume", entry).at("volume", entry, "entry"),
        );
    }
    error
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid or inconsistent Claude export layout")
}

fn probe_done() -> StorageError {
    StorageError::new(PROBE_DONE, "Claude record probe finished")
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn inside<'a>(prefix: &str, path: &'a str) -> Option<&'a str> {
    if prefix.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(prefix)?.strip_prefix('/')
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

/// Match a manifest entry against the selected names. Storage already rejects
/// case-folded duplicates, so the fallback can only find one file.
fn resolve<'a>(selected: &'a Members, prefix: &str, filename: &str) -> Option<&'a str> {
    let target = join(prefix, filename);
    if let Some((key, _)) = selected.get_key_value(&target) {
        return Some(key.as_str());
    }
    let folded = target.to_lowercase();
    selected
        .keys()
        .find(|key| key.to_lowercase() == folded)
        .map(String::as_str)
}

/// Keep a declared local path inside the selected tree.
fn relative(name: &str) -> bool {
    if name.is_empty()
        || name.contains(['\\', '\0'])
        || name.starts_with('/')
        || name.contains("://")
    {
        return false;
    }
    name.split('/').all(|part| {
        let bytes = part.as_bytes();
        !matches!(part, "" | "." | "..")
            && !(bytes.get(1) == Some(&b':') && bytes[0].is_ascii_alphabetic())
    })
}

fn known_json(name: &str) -> Option<Category> {
    match name {
        "conversations.json" => Some(Category::Conversations),
        "projects.json" => Some(Category::Projects),
        "memories.json" => Some(Category::Memories),
        "artifacts.json" => Some(Category::Artifacts),
        "users.json" => Some(Category::Users),
        // Claude splits records into numbered ZIP volumes, never numbered
        // JSON shards. `conversations-NNN.json` belongs to other exports.
        _ => None,
    }
}

fn category_slug(slug: &str) -> Option<Category> {
    match slug {
        "conversations" => Some(Category::Conversations),
        "projects" => Some(Category::Projects),
        "memories" => Some(Category::Memories),
        "artifacts" => Some(Category::Artifacts),
        "users" => Some(Category::Users),
        _ => None,
    }
}

/// Parse a numbered volume file name, including one behind a volume prefix.
pub(super) fn volume_name(name: &str) -> Option<(Category, u64, usize)> {
    let name = name.split_once("!/").map_or(name, |(volume, _)| volume);
    let (_, base) = split(name);
    let stem = base.strip_suffix(".zip")?;
    let (slug, digits) = stem.rsplit_once('-')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((category_slug(slug)?, digits.parse().ok()?, digits.len()))
}

fn snapshot_name(name: &str) -> bool {
    name == "project-snapshot.json" || name.ends_with("snapshot.json")
}

fn is_conversations(name: &str) -> bool {
    name == "conversations.json"
}

fn is_media(name: &str) -> bool {
    split(name).0.split('/').next().is_some_and(|directory| MEDIA.contains(&directory))
}

fn sidecar_category(name: &str) -> Option<&'static str> {
    let (first, _) = split(name);
    first
        .split('/')
        .next()
        .and_then(super::source::excluded_category)
        .or_else(|| super::source::excluded_category(name))
}

fn first_byte(blob: &Blob) -> Result<Option<u8>, Error> {
    let mut reader = BufReader::new(blob.reader());
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(None);
        }
        if let Some(&byte) = bytes.iter().find(|byte| !byte.is_ascii_whitespace()) {
            return Ok(Some(byte));
        }
        let skip = bytes.len();
        reader.consume(skip);
    }
}

fn probe_json(name: &str, blob: &Blob, single: bool) -> Result<Probe, Error> {
    if blob.is_empty() {
        return Ok(Probe::Other);
    }
    match first_byte(blob)? {
        Some(b'[') => probe_array(name, blob, single),
        Some(b'{') if single || snapshot_name(name) => probe_snapshot(blob),
        _ => Ok(Probe::Other),
    }
}

fn probe_array(name: &str, blob: &Blob, single: bool) -> Result<Probe, Error> {
    let conversations = is_conversations(name);
    // A bare empty file is a shared empty conversation root only when its name
    // does not already identify a different known business record.
    let empty_root = conversations || (single && known_json(name).is_none());
    let mut rows = 0usize;
    let mut found = Probe::Other;
    let result = json_records(blob, false, |row| {
        rows += 1;
        if let Some(category) = classify(&row) {
            found = Probe::Record(category);
            return Err(probe_done());
        }
        if rows >= PROBE_ROWS {
            return Err(probe_done());
        }
        Ok(())
    });
    match result {
        Ok(()) if rows == 0 && empty_root => Ok(Probe::Empty),
        Ok(()) => Ok(Probe::Other),
        Err(error) if error.code == PROBE_DONE => Ok(found),
        // A malformed array may belong to another product. Its own detector
        // reports the damage; a probe never invents a Claude fingerprint.
        Err(_) => Ok(Probe::Other),
    }
}

fn classify(row: &Value) -> Option<Category> {
    if row.get("uuid").is_some() && row.get("chat_messages").is_some() {
        return Some(Category::Conversations);
    }
    if row["uuid"].is_string() {
        if row["name"].is_string() && row["docs"].is_array() {
            return Some(Category::Projects);
        }
        if row["title"].is_string()
            && row["type"].is_string()
            && (row.get("url").is_some() || row.get("content").is_some())
        {
            return Some(Category::Artifacts);
        }
    }
    if row["account_uuid"].is_string()
        && (row.get("conversations_memory").is_some()
            || row.get("project_memories").is_some()
            || row.get("memory_files").is_some())
    {
        return Some(Category::Memories);
    }
    None
}

fn probe_snapshot(blob: &Blob) -> Result<Probe, Error> {
    if blob.len() > SNAPSHOT_LIMIT {
        return Err(Error::new(
            "archive.limit_exceeded",
            "Claude project snapshot exceeds the size limit",
        ));
    }
    let value = match blob.json() {
        Ok(value) => value,
        // A file that merely ends in `snapshot.json` may belong to another
        // product. Its own detector reports the damage.
        Err(_) => return Ok(Probe::Other),
    };
    let project = &value["project"];
    let messages = value["messages"].as_array();
    let hit = project["uuid"].is_string()
        && project["name"].is_string()
        && messages.is_some_and(|rows| {
            rows.is_empty()
                || rows.iter().any(|message| {
                    let content = &message["content"];
                    (message["sender"].is_string() || message["role"].is_string() || content["role"].is_string())
                        && (content["content"].is_string() || content["content"].is_array()
                            || content["contentBlocks"].is_array())
                })
        });
    Ok(if hit {
        Probe::Record(Category::Snapshot)
    } else {
        Probe::Other
    })
}

/// Inspect only the record files a volume can carry. Account data alone does
/// not identify an export.
fn volume_evidence(inner: &Members, declared: Category) -> Result<Option<bool>, Error> {
    let mut empty = false;
    for (name, blob) in inner {
        let (_, base) = split(name);
        if is_media(name) || base == MANIFEST || known_json(base) == Some(Category::Users) || !base.ends_with(".json") {
            continue;
        }
        match probe_json(base, blob, false)? {
            Probe::Record(category) if category == declared => return Ok(Some(false)),
            Probe::Empty if declared == Category::Conversations => empty = true,
            _ => {}
        }
    }
    Ok(empty.then_some(true))
}
