use std::{env, fs, path::Path};

fn gather(dir: &Path, names: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            gather(&path, names);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("json" | "sql" | "sqlite")
        ) {
            names.push(path.to_str().unwrap().replace('\\', "/"));
        }
    }
}

fn main() {
    let mut names = Vec::new();
    for family in ["rikkahub", "kelivo", "cuplivo", "cherry-studio"] {
        let feature = if family == "cuplivo" {
            "kelivo"
        } else {
            family
        };
        if env::var_os(format!(
            "CARGO_FEATURE_{}",
            feature.to_uppercase().replace('-', "_")
        ))
        .is_some()
        {
            println!("cargo:rerun-if-changed={family}");
            if Path::new(family).is_dir() {
                gather(Path::new(family), &mut names);
            }
        }
    }
    names.sort();
    let mut code = String::from("pub const RESOURCES: &[(&str, &[u8])] = &[\n");
    for name in names {
        code.push_str(&format!(
            r#"({name:?}, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/", {name:?}))),"#
        ));
    }
    code.push_str("];\n");
    fs::write(
        Path::new(&env::var_os("OUT_DIR").unwrap()).join("resources.rs"),
        code,
    )
    .unwrap();
}
