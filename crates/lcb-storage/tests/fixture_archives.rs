use lcb_storage::{Archive,pack};
use std::{path::Path,fs};

#[test]
fn repack_preserves_each_member_and_logical_name() {
    let corpus=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/historical");
    for entry in fs::read_dir(corpus).unwrap(){
        let path=entry.unwrap().path();
        if !path.extension().is_some_and(|e|e=="zip"){continue}
        let mut a=Archive::new();
        let input=a.path(&path).unwrap();
        let output=pack(&input,a.directories()).unwrap();
        let staged=Archive::new().unpack(&output).unwrap();
        assert_eq!(input.keys().collect::<Vec<_>>(),staged.keys().collect::<Vec<_>>());
        for (key,source) in &input {assert_eq!(source.sha256().unwrap(),staged[key].sha256().unwrap());}
    }
}
#[test]
fn grok_exception_rejects_aliases_and_misplaced_separators(){
    let fixtures=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/cloud");
    let files=Archive::new().path(&fixtures.join("xai/asset-prefix.zip")).unwrap();
    assert!(files.keys().all(|k|!k.contains("//")));
    for case in ["xai-misplaced-slash.zip","xai-collision.zip"] {
        assert!(Archive::new().path(&fixtures.join("invalid").join(case)).is_err());
    }
}
