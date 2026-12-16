//! Immutable upstream exports. Paths are relative to the resource crate.
include!(concat!(env!("OUT_DIR"), "/resources.rs"));

pub fn get(name: &str) -> Option<&'static [u8]> {
    RESOURCES
        .binary_search_by_key(&name, |(key, _)| *key)
        .ok()
        .map(|i| RESOURCES[i].1)
}

pub fn text(name: &str) -> Option<&'static str> {
    std::str::from_utf8(get(name)?).ok()
}

#[cfg(all(test, feature = "rikkahub", feature = "kelivo"))]
mod tests {
    #[test]
    fn historical_exports_are_available_offline() {
        for version in 24..=35 {
            let schema: serde_json::Value = serde_json::from_slice(
                super::get(&format!("rikkahub/room_{version}.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(schema["database"]["version"], version);
            assert_eq!(
                schema["database"]["identityHash"].as_str().unwrap().len(),
                32
            );
            if version == 35 {
                assert_eq!(
                    schema["database"]["identityHash"],
                    "37b2c7f9be2f1c2ee4bb9841212d328e"
                );
            }
        }
        for version in (1..=3).chain(5..=9) {
            let schema: serde_json::Value = serde_json::from_slice(
                super::get(&format!("kelivo/drift_{version}.json")).unwrap(),
            )
            .unwrap();
            assert!(schema["entities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["data"]["name"] == "message_rows"));
            if (5..=8).contains(&version) {
                let cuplivo = super::text(&format!("cuplivo/drift_{version}.json")).unwrap();
                let shared: serde_json::Value =
                    serde_json::from_str(&cuplivo.replace("package:Cuplivo/", "package:Kelivo/"))
                        .unwrap();
                assert_eq!(schema, shared);
            }
        }
    }
}
