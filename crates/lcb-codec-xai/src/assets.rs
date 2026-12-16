//! The asset server stores extensionless files. Resolve by exact ID within
//! this backend's prefix, not by URL, basename, or a global suffix search.

use crate::{invalid, records::identifier, ASSETS};
use lcb_core::{Diagnostic, Document, Entity, Error, Members};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) struct Catalog<'a> {
    root: String,
    files: &'a Members,
    // Assets are inserted on first use. Subsequent uses only add links.
    positions: HashMap<String, usize>,
    missing: usize,
}

impl<'a> Catalog<'a> {
    pub fn new(prefix: &str, files: &'a Members) -> Self {
        Self {
            root: format!("{prefix}{ASSETS}"),
            files,
            positions: HashMap::new(),
            missing: 0,
        }
    }

    fn asset<'d>(&mut self, doc: &'d mut Document, id: &str, hint: &Value) -> Result<&'d mut Value, Error> {
        if let Some(&i) = self.positions.get(id) {
            return Ok(&mut doc.entities[i].data);
        }
        if id.contains('/') || id.trim().is_empty() {
            return Err(invalid());
        }
        let member = format!("{}{id}/content", self.root);
        lcb_storage::canonical_member_name(&member)?;
        let blob = self.files.get(&member);
        let index = doc.entities.len();
        let detected = if let Some(blob) = blob {
            doc.add_asset(id, &member, blob.clone())?;
            sniff(&blob.read_at(0, 32)?)
        } else {
            self.missing += 1;
            let mut data = json!({"entry":member, "unavailable":true});
            if let Some(size) = hint["size"].as_u64().or_else(|| hint["file_size"].as_u64()) {
                data["size"] = size.into();
            }
            doc.push(Entity::new("asset", id, data))?;
            None
        };
        self.positions.insert(id.into(), index);
        let data = &mut doc.entities[index].data;
        data["original_id"] = id.into();
        if blob.is_some() {
            data["source_member"] = member.into();
        }
        let mime = detected.map(|(mime, _)| mime)
            .or_else(|| identifier(&hint["mime_type"]))
            .or_else(|| identifier(&hint["content_type"]));
        if let Some(mime) = mime {
            data["mime"] = mime.into();
        }
        let kind = mime.and_then(|mime| mime.split_once('/').map(|(kind, _)| kind))
            .or_else(|| hint["media_type"].as_str());
        data["kind"] = match kind {
            Some(kind @ ("image" | "audio" | "video")) => kind,
            _ => "file",
        }.into();
        data["name"] = match identifier(&hint["name"]).or_else(|| identifier(&hint["file_name"])) {
            Some(name) => name.into(),
            None => match detected {
                Some((_, ext)) if !id.ends_with(ext) => format!("{id}{ext}").into(),
                _ => id.into(),
            },
        };
        Ok(data)
    }

    pub fn attachment(&mut self, doc: &mut Document, raw: &Value, mid: &str) -> Result<Value, Error> {
        let id = identifier(raw).or_else(|| identifier(&raw["id"]))
            .or_else(|| identifier(&raw["asset_id"]))
            .or_else(|| identifier(&raw["file_id"])).ok_or_else(invalid)?;
        let asset = self.asset(doc, id, raw)?;
        if asset.get("message_ids").is_none() {
            asset["message_ids"] = json!([]);
        }
        let links = asset["message_ids"].as_array_mut().ok_or_else(invalid)?;
        if links.last().and_then(Value::as_str) != Some(mid) {
            links.push(mid.into());
        }
        let mut part = json!({
            "kind":asset["kind"], "asset_id":id, "uri":asset["entry"], "name":asset["name"]
        });
        for field in ["mime", "unavailable"] {
            if let Some(value) = asset.get(field) {
                part[field] = value.clone();
            }
        }
        Ok(part)
    }

    pub fn post(&mut self, doc: &mut Document, post: &Value, id: &str) -> Result<(), Error> {
        let asset = self.asset(doc, id, post)?;
        asset["media_post_id"] = id.into();
        Ok(())
    }

    pub fn finish(mut self, doc: &mut Document) -> Result<(), Error> {
        // The export may include media that is no longer attached to a
        // response or post. Keep it as an independent, readable asset.
        for member in self.files.keys() {
            let Some(id) = member.strip_prefix(&self.root).and_then(|s| s.strip_suffix("/content")) else {
                continue;
            };
            if !id.contains('/') {
                self.asset(doc, id, &Value::Null)?;
            }
        }
        if !self.positions.is_empty() {
            doc.scope.insert("files".into());
        }
        if self.missing > 0 {
            doc.diagnostics.push(Diagnostic::info(
                "source_file_missing", "attachment",
                "The Grok export did not contain the referenced file. Its metadata was retained.",
            ).counted(self.missing));
        }
        Ok(())
    }
}

// Never read a whole attachment to determine the part type. Unknown data is
// still a file, including a ZIP or an empty upload; it isn't an export volume.
fn sniff(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => ("image/png", ".png"),
        [0xff, 0xd8, 0xff, ..] => ("image/jpeg", ".jpg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => ("image/gif", ".gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ("image/webp", ".webp"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => ("audio/wav", ".wav"),
        [b'I', b'D', b'3', ..] | [0xff, 0xfb | 0xf3 | 0xf2, ..] => ("audio/mpeg", ".mp3"),
        [b'O', b'g', b'g', b'S', ..] => ("audio/ogg", ".ogg"),
        [b'f', b'L', b'a', b'C', ..] => ("audio/flac", ".flac"),
        [_, _, _, _, b'f', b't', b'y', b'p', brand @ ..] => match brand.get(..4)? {
            b"avif" | b"avis" => ("image/avif", ".avif"),
            b"heic" | b"heix" | b"mif1" => ("image/heic", ".heic"),
            b"M4A " => ("audio/mp4", ".m4a"),
            b"qt  " => ("video/quicktime", ".mov"),
            _ => ("video/mp4", ".mp4"),
        },
        [0x1a, 0x45, 0xdf, 0xa3, ..] => ("video/webm", ".webm"),
        [b'%', b'P', b'D', b'F', b'-', ..] => ("application/pdf", ".pdf"),
        _ => return None,
    })
}
