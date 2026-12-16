use lcb_storage::{Archive,Database};
use std::path::Path;

#[test]
fn real_zip_structure_and_wal_match_sqlite_recovery() {
    let fixtures=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let files=Archive::new().path(&fixtures.join("room35-wal.zip")).unwrap();
    let main=&files["rikka_hub.db"];
    let uncommitted=Database::open(main,None).unwrap();
    assert_eq!(uncommitted.query("select count(*) as n from message_node",&[]).unwrap()[0]["n"],0);
    let db=Database::open(main,Some(&files["rikka_hub.db-wal"])).unwrap();
    let rows=db.query("select title,messages from ConversationEntity c join message_node m on c.id=m.conversation_id",&[]).unwrap();
    assert_eq!(rows[0]["title"],"Wal topic");
    assert!(rows[0]["messages"].as_str().unwrap().contains("WAL committed"));
    db.verify().unwrap();
}
#[test]
fn exact_exported_schema_is_required_for_stored_triggers(){
    let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let template=lcb_storage::Blob::from_path(&root.join("schemas/cherry-studio/empty.sqlite")).unwrap();
    let trusted=Database::from_template(&template).unwrap();
    let allowed=trusted.query("SELECT name,tbl_name,sql FROM sqlite_schema WHERE type='trigger'",&[]).unwrap();
    let files=Archive::new().path(&root.join("tests/fixtures/cherry-base.zip")).unwrap();
    let source=&files["Data/cherrystudio.sqlite"];
    assert!(Database::open(source,None).is_err());
    let db=Database::open_with_triggers(source,None,&allowed).unwrap();
    db.verify().unwrap();
    let rows=db.query("SELECT id,active_node_id FROM topic",&[]).unwrap();
    assert_eq!(rows[0]["id"],"base-only");
    assert_eq!(rows[0]["active_node_id"],"base-answer");
    assert!(db.execute("DELETE FROM topic",&[]).is_err());
}
