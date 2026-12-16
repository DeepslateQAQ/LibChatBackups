//! Stream the arrays in the backend object, retaining at most one source
//! conversation at a time. A probe stops at the first Grok response; the
//! import always consumes and validates the entire document.

use crate::{conflict, invalid, records::identifier, source::Import};
use lcb_core::{Blob, Error};
use serde::de::{DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{collections::HashSet, fmt, io::BufReader};

pub(super) fn probe(blob: &Blob, named: bool) -> Result<bool, Error> {
    let mut stream = Stream::default();
    let result = stream.read(blob);
    // The canonical filename and an explicitly empty conversation domain
    // identify an empty export. A renamed file needs the other domain keys.
    let recognized = stream.matched || stream.empty && (named || stream.has_media && stream.has_projects);
    match result {
        Ok(()) => Ok(recognized),
        Err(e) if matches!(e.code.as_str(), "input.invalid" | "input.conflict") => Ok(recognized),
        Err(e) => Err(e),
    }
}

pub(super) fn parse(blob: &Blob, target: &mut Import<'_>) -> Result<(), Error> {
    Stream { target: Some(target), ..Stream::default() }.read(blob)
}

#[derive(Default)]
struct Stream<'a, 'm> {
    target: Option<&'a mut Import<'m>>,
    failure: Option<Error>,
    matched: bool,
    empty: bool,
    has_media: bool,
    has_projects: bool,
}

impl Stream<'_, '_> {
    fn read(&mut self, blob: &Blob) -> Result<(), Error> {
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(blob.reader()));
        let result = (&mut de).deserialize_map(&mut *self).and_then(|()| de.end());
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        if let Err(error) = result {
            if let Some(kind) = error.io_error_kind() {
                return Err(std::io::Error::from(kind).into());
            }
            return Err(invalid());
        }
        Ok(())
    }

    fn fail<E: serde::de::Error>(&mut self, error: Error) -> E {
        self.failure = Some(error);
        E::custom("invalid backend entry")
    }
}

impl<'de> Visitor<'de> for &mut Stream<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Grok backend object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if seen.contains(&key) {
                return Err(self.fail(conflict()));
            }
            match key.as_str() {
                "projects" | "tasks" | "media_posts" if self.target.is_none() => {
                    self.has_media |= key == "media_posts";
                    self.has_projects |= key == "projects";
                    map.next_value::<IgnoredAny>()?;
                }
                "conversations" | "projects" | "tasks" | "media_posts" => {
                    if let Some(target) = self.target.as_deref_mut() {
                        let domain = if key == "conversations" { "chats" } else { &key };
                        target.doc.scope.insert(domain.into());
                    }
                    map.next_value_seed(Rows { key: &key, stream: self })?;
                }
                _ => {
                    if let Some(target) = self.target.as_deref_mut() {
                        let value = map.next_value()?;
                        if let Err(error) = target.extra(&key, value) {
                            return Err(self.fail(error));
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            seen.insert(key);
        }
        if !seen.contains("conversations") {
            return Err(self.fail(invalid()));
        }
        Ok(())
    }
}

struct Rows<'a, 'b, 'm> {
    key: &'a str,
    stream: &'a mut Stream<'b, 'm>,
}

impl<'de> DeserializeSeed<'de> for Rows<'_, '_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Rows<'_, '_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of Grok records")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let mut index = 0;
        while let Some(record) = seq.next_element::<Value>()? {
            if let Some(target) = self.stream.target.as_deref_mut() {
                if let Err(error) = target.record(self.key, index, record) {
                    return Err(self.stream.fail(error));
                }
            } else if fingerprint(&record) {
                self.stream.matched = true;
                // DeserializeSeed has no early-success signal. Distinguish
                // this intentional stop from malformed or truncated input.
                return Err(S::Error::custom("Grok record found"));
            }
            index += 1;
        }
        if self.key == "conversations" {
            self.stream.empty = index == 0;
        }
        Ok(())
    }
}

fn fingerprint(record: &Value) -> bool {
    let conversation = &record["conversation"];
    if identifier(&conversation["id"]).or_else(|| identifier(&conversation["conversation_id"])).is_none() {
        return false;
    }
    let Some(responses) = record["responses"].as_array() else { return false };
    responses.is_empty() || responses.iter().any(|wrapper| {
        let response = &wrapper["response"];
        identifier(&response["_id"]).is_some() && identifier(&response["sender"]).is_some()
    })
}
