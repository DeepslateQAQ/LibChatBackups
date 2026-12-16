//! Native and historical Kelivo-family archives. Each registered codec selects
//! a target vocabulary; the archive, schema and envelope versions are independent.
mod chats;
mod domains;
mod encryption;
mod legacy;
mod manifest;
mod project;
mod schema;
mod settings;

use lcb_core::{Blob, Capabilities, Codec, Detection, Diagnostic, Document, Error, Input, Members, ParseOptions, Plan, Registry, WriteOptions};
use serde_json::Value;
use std::sync::Arc;

const MANIFEST: &str = "manifest.json";
const SETTINGS: &str = "settings.json";
const DATABASE: &str = "database/kelivo.db";
const JSON: &str = "chats.json";
const META: &str = "chats_meta.json";
const MAGIC: &[u8] = b"KELIVENC";
const FORMAT: &str = "kelivo-backup";
const APP_VERSION: &str = concat!("libchatbackups/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Client {
    Kelivo,
    Cuplivo,
}

/// Register the two client profiles. The first is the common reader when the
/// producer of a historical archive is unknown, not an inferred producer.
pub fn register(registry: &mut Registry) -> Result<(), Error> {
    registry.register(Box::new(Client::Kelivo))?;
    registry.register(Box::new(Client::Cuplivo))
}

fn invalid() -> Error {
    Error::new("input.invalid", "Invalid or inconsistent Kelivo backup")
}

fn unsupported() -> Error {
    Error::new("format.unsupported_version", "Unsupported Kelivo backup version")
}

fn ambiguous() -> Error {
    Error::new("format.ambiguous", "Conflicting backup payloads or producer evidence")
}

fn asset_category(name: &str) -> Option<&'static str> {
    Some(match name.split_once('/')?.0 {
        "upload" | "images" | "avatars" | "fonts" | "sessions" => "files",
        "skills" => "skills",
        "workspaces" => "workspaces",
        "generations" => "creations",
        _ => return None,
    })
}

fn cuplivo_preferences(value: &Value) -> bool {
    ["group_chats_v1", "compression_templates_v1", "compression_recipes_v1", "harness_auto_open_assistant_id_v1"]
        .iter().any(|key| value.get(*key).is_some())
}

fn read_settings(doc: &mut Document, files: &Members) -> Result<(), Error> {
    if let Some(file) = files.get(SETTINGS) {
        let mut value = file.json()?;
        let fields = value.as_object_mut().ok_or_else(invalid)?;
        if doc.native["manifest"]["scope"].is_object() {
            fields.retain(|key, _| doc.scope.contains(settings::scope(key)));
        }
        settings::decode(doc, &value)?;
        doc.native["settings"] = value;
    }
    Ok(())
}

fn read_historical(doc: &mut Document, files: &Members, options: &ParseOptions) -> Result<(), Error> {
    let json = files.contains_key(JSON);
    let lines = files.contains_key(META);
    if json || lines {
        doc.scope.insert("chats".into());
    }
    if files.contains_key(SETTINGS) {
        doc.scope.insert("settings".into());
    }
    for (name, blob) in files {
        match name.as_str() {
            SETTINGS => (),
            JSON if json => (),
            "deleted.json" if json || lines => (),
            META | "conversations.jsonl" | "messages.jsonl" if lines => (),
            _ => {
                let category = asset_category(name).filter(|&s| s != "creations").ok_or_else(invalid)?;
                doc.scope.insert(category.into());
                doc.add_asset(name, name, blob.clone())?;
            }
        }
    }
    read_settings(doc, files)?;
    if json || lines {
        legacy::read(doc, files, options)?;
    } else if cuplivo_preferences(&doc.native["settings"]) {
        doc.native["producer"] = "cuplivo".into();
    }
    Ok(())
}

impl Client {
    fn version(self) -> u32 {
        match self { Self::Kelivo => 3, Self::Cuplivo => 4 }
    }

    fn schema(self) -> u32 {
        match self { Self::Kelivo => 9, Self::Cuplivo => 8 }
    }

    fn encryption(self) -> &'static [&'static str] {
        match self {
            Self::Kelivo => &["aes256gcm", "chacha20poly1305"],
            Self::Cuplivo => &["aes256gcm"],
        }
    }

    fn envelope(self, blob: &Blob) -> Result<Option<Detection>, Error> {
        let header = blob.read_at(0, 9)?;
        if !header.starts_with(MAGIC) {
            return Ok(None);
        }
        let version = *header.get(8).ok_or_else(invalid)?;
        match version {
            2 | 3 => (),
            4 if self == Self::Cuplivo => return Ok(Some(Detection::miss(self.id()))),
            4 => (),
            _ => return Err(unsupported()),
        }
        let mut hit = Detection::hit(self.id(), "kelivenc", "KELIVENC");
        hit.format_version = Some(version.into());
        hit.shared = true;
        hit.requires_password = true;
        Ok(Some(hit))
    }

    fn hit(self, producer: Option<&str>, container: &str, evidence: &str) -> Detection {
        if producer.is_some_and(|id| id != self.id()) {
            return Detection::miss(self.id());
        }
        let mut hit = Detection::hit(self.id(), container, evidence);
        hit.shared = producer.is_none();
        hit
    }

    fn identify(self, files: &Members, raw: bool) -> Result<Detection, Error> {
        let miss = Detection::miss(self.id());
        if raw {
            if let Some(blob) = files.values().next() {
                if let Some(hit) = self.envelope(blob)? {
                    return Ok(hit);
                }
            }
        }
        let manifest = files.get(MANIFEST);
        let database = files.contains_key(DATABASE);
        let json = files.contains_key(JSON);
        let lines = files.contains_key(META);
        let line_data = files.contains_key("conversations.jsonl") || files.contains_key("messages.jsonl");
        if database && manifest.is_none() {
            return Err(invalid());
        }
        if let Some(file) = manifest {
            let value = file.json()?;
            if value["format"] != FORMAT {
                return if database || json || lines { Err(ambiguous()) } else { Ok(miss) };
            }
            if json || lines || line_data || files.contains_key("rikka_hub.db") || files.contains_key("deleted.json") {
                return Err(ambiguous());
            }
            return manifest::detect(self, &value);
        }
        if json || lines {
            if (json && (lines || line_data)) || files.contains_key("rikka_hub.db") {
                return Err(ambiguous());
            }
            let Some(dialect) = legacy::detect(files)? else { return Ok(miss) };
            let producer = (dialect != "shared").then_some(dialect);
            let mut hit = if lines {
                self.hit(producer, "jsonl", META)
            } else {
                self.hit(producer, "json", JSON)
            };
            if hit.matched {
                hit.format_version = if lines { Some(2) } else { legacy_version(&files[JSON])? };
            }
            return Ok(hit);
        }
        if let Some(file) = files.get(SETTINGS) {
            if files.contains_key("rikka_hub.db") {
                return Ok(miss);
            }
            let value = file.json()?;
            if value.as_object().is_some_and(|o| o.keys().any(|key| key.ends_with("_v1"))) {
                if line_data || files.contains_key("deleted.json") {
                    return Err(invalid());
                }
                let producer = cuplivo_preferences(&value).then_some("cuplivo");
                return Ok(self.hit(producer, "settings", "Kelivo versioned preferences"));
            }
        }
        Ok(miss)
    }

    fn encode(self, doc: &Document, settings: &Value, old: bool, timestamp: &str) -> Result<Blob, Error> {
        let mut files = Members::new();
        files.insert(SETTINGS.into(), Blob::from(serde_json::to_vec(settings)?));
        for asset in doc.of("asset") {
            let name = asset.data["entry"].as_str().ok_or_else(invalid)?;
            let data = doc.assets.get(&asset.id).ok_or_else(invalid)?;
            if asset_category(name).is_none() || files.insert(name.to_owned(), data.clone()).is_some() {
                return Err(invalid());
            }
        }
        if old {
            if doc.scope.contains("chats") {
                legacy::write(doc, self.id(), settings, &mut files)?;
            }
        } else {
            manifest::write(self, doc, settings, &mut files, timestamp)?;
        }
        Ok(lcb_storage::pack(&files, &[])?)
    }
}

// Only deserialize the stamp, not the entirety of a second transcript.
fn legacy_version(blob: &Blob) -> Result<Option<u32>, Error> {
    #[derive(serde::Deserialize)]
    struct Stamp { version: Option<u32> }
    let stamp: Stamp = serde_json::from_reader(std::io::BufReader::new(blob.reader()))?;
    Ok(Some(stamp.version.unwrap_or(1)))
}

impl Codec for Client {
    fn id(&self) -> &'static str {
        match self { Self::Kelivo => "kelivo", Self::Cuplivo => "cuplivo" }
    }

    fn capabilities(&self) -> Capabilities {
        let (versions, containers): (&[&str], &[&str]) = match self {
            Self::Kelivo => (&["archive 3 + Drift 9", "chats.json v1"], &["zip", "settings", "json", "kelivenc"]),
            Self::Cuplivo => (&["archive 4 + Drift 8", "chats.json v2"], &["zip", "settings", "json", "jsonl", "kelivenc"]),
        };
        Capabilities {
            read: true, write: true, legacy: true,
            versions: versions.iter().map(|&s| String::from(s)).collect(),
            containers: containers.iter().map(|&s| String::from(s)).collect(),
            encryption: self.encryption().iter().map(|&s| s.to_owned()).collect(),
            entities: project::kinds(*self).into_iter().map(str::to_owned).collect(),
        }
    }

    fn detect(&self, input: &Input) -> Result<Detection, Error> {
        self.identify(&input.members()?, input.is_raw())
    }

    fn parse(&self, input: &Input, options: &ParseOptions) -> Result<Document, Error> {
        let files = input.members()?;
        let mut doc = Document::new(self.id());
        if let Some(file) = files.get(MANIFEST) {
            manifest::read(*self, &mut doc, &files, file.json()?)?;
        } else {
            read_historical(&mut doc, &files, options)?;
        }
        if doc.native["producer"].is_null() {
            doc.diagnostics.push(Diagnostic::info("producer_unknown", "archive", "The source uses a shared Kelivo-family format without a producer identifier."));
        }
        Ok(doc)
    }

    fn project(&self, doc: &mut Document, options: &WriteOptions) -> Result<(), Error> {
        project::import(*self, doc, options.legacy)
    }

    fn prepare(&self, doc: &Document, options: &WriteOptions) -> Result<Plan, Error> {
        let target = *self;
        let old = options.legacy;
        let mut projected = doc.clone();
        let settings = project::prepare(target, &mut projected, old)?;
        let created = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let projected = Arc::new(projected);
        let snapshot = Arc::clone(&projected);
        Ok(Plan::new(&projected, options, move || target.encode(&snapshot, &settings, old, &created)))
    }

    fn decrypt(&self, blob: &Blob, password: &str) -> Result<Blob, Error> {
        if !self.envelope(blob)?.is_some_and(|hit| hit.matched) {
            return Err(unsupported());
        }
        encryption::decrypt(blob, password)
    }

    fn encrypt(&self, blob: &Blob, password: &str, algorithm: &str) -> Result<Blob, Error> {
        if !self.encryption().contains(&algorithm) {
            return Err(Error::new("encryption.unsupported", "Unsupported encryption algorithm for this target"));
        }
        encryption::encrypt(blob, password, algorithm)
    }
}

#[cfg(test)]
mod tests;
