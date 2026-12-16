use lcb_core::*;
use serde_json::json;
use std::fs;

// A caller-supplied line-oriented format exercises the public Rust extension API.
struct Titles;
impl Codec for Titles {
    fn id(&self)->&'static str {"titles"}
    fn capabilities(&self)->Capabilities {Capabilities{read:true,write:true,..Default::default()}}
    fn detect(&self,input:&Input)->Result<Detection,Error>{
        let files=input.members()?;
        Ok(if files.len()==1 && files.values().next().unwrap().read_at(0,6)? == b"TITLE:" {
            Detection::hit(self.id(),"text","title header")
        } else {Detection::miss(self.id())})
    }
    fn parse(&self,input:&Input,_:&ParseOptions)->Result<Document,Error>{
        let mut doc=Document::new(self.id());
        let content=input.members()?.values().next().unwrap().bytes()?;
        let title=std::str::from_utf8(&content[6..]).map_err(|_|Error::new("input.invalid","Invalid title"))?;
        doc.push(Entity::new("conversation","topic",json!({"title":title})))?;
        Ok(doc)
    }
    fn prepare(&self,doc:&Document,opts:&WriteOptions)->Result<Plan,Error>{
        let title=doc.get("conversation","topic")?.data["title"].as_str().unwrap().to_owned();
        let mut projected=doc.clone();
        if doc.of("message").next().is_some() {
            projected.diagnostics.push(Diagnostic::loss("unsupported_data","message","Only titles are supported"));
        }
        Ok(Plan::new(&projected,opts,move||Ok(Blob::from(format!("TITLE:{title}").into_bytes()))))
    }
}
fn registry()->Registry {let mut r=Registry::new();r.register(Box::new(Titles)).unwrap();r}
fn input()->Input{Input::Bytes{name:"book.txt".into(),bytes:b"TITLE:before".to_vec()}}
#[test]
fn document_changes_do_not_affect_an_earlier_preview(){
    let mut reg=registry();
    assert_eq!(reg.register(Box::new(Titles)).unwrap_err().code,"format.duplicate");
    let mut doc=reg.parse(&input(),&Default::default()).unwrap();
    let opts=WriteOptions::new("titles");
    let preview=reg.prepare(&doc,None,&opts).unwrap();
    doc.apply(vec![Edit::Put(Entity::new("conversation","topic",json!({"title":"after"})))]).unwrap();
    let updated=reg.prepare(&doc,None,&opts).unwrap();
    assert_eq!(reg.write(&updated,Output::Bytes).unwrap().bytes.unwrap(),b"TITLE:after");
    assert_eq!(reg.write(&preview,Output::Bytes).unwrap().bytes.unwrap(),b"TITLE:before");
}
#[test]
fn strict_loss_has_a_report_and_never_replaces_the_target(){
    let reg=registry();
    let mut doc=reg.parse(&input(),&Default::default()).unwrap();
    doc.push(Entity::new("message",scoped_id("topic","node"),json!({"conversation_id":"topic","original_id":"node","position":0,"role":"user","parts":[{"kind":"text","text":"private"}]}))).unwrap();
    let plan=reg.prepare(&doc,None,&WriteOptions::new("titles")).unwrap();
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("old");
    fs::write(&path,b"original").unwrap();
    let error=reg.write(&plan,Output::Path{path:path.clone(),force:true}).err().unwrap();
    assert_eq!(error.code,"convert.lossy");
    assert_eq!(error.diagnostics,plan.diagnostics);
    assert!(!serde_json::to_string(&error).unwrap().contains("private"));
    assert_eq!(fs::read(path).unwrap(),b"original");
}
#[test]
fn failed_writer_and_malformed_output_leave_original_bytes(){
    let reg=registry();
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("previous");
    fs::write(&path,b"keep").unwrap();
    let doc=Document::new("titles");
    for failed in [true,false] {
        let plan=Plan::new(&doc,&WriteOptions::new("titles"),move||{
            if failed {Err(Error::new("write.failed","Writer failed"))} else {Ok(Blob::from(b"invalid".to_vec()))}
        });
        let error=reg.write(&plan,Output::Path{path:path.clone(),force:true}).err().unwrap();
        assert_eq!(error.code,if failed {"write.failed"} else {"format.unknown"});
        assert_eq!(fs::read(&path).unwrap(),b"keep");
    }
}
#[test]
fn input_secrets_cannot_leak_into_debug_or_be_silently_downgraded(){
    let reg=registry();
    let mut doc=reg.parse(&input(),&Default::default()).unwrap();
    doc.encrypted=true;
    let mut opts=WriteOptions::new("titles");
    assert_eq!(reg.prepare(&doc,None,&opts).err().unwrap().code,"encryption.plaintext_forbidden");
    opts.password=Some("sensitive-example".into());
    let parse=ParseOptions{password:opts.password.clone(),..Default::default()};
    assert!(!format!("{parse:?}{opts:?}").contains("sensitive-example"));
    assert_eq!(reg.prepare(&doc,None,&opts).err().unwrap().code,"encryption.unsupported");
}
