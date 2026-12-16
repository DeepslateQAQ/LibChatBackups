use lcb_codecs::*;

struct Duplicate(&'static str);
impl Codec for Duplicate {
    fn id(&self) -> &'static str { self.0 }
    fn capabilities(&self)->Capabilities {Capabilities{read:true,..Default::default()}}
    fn detect(&self,_:&Input)->Result<Detection,Error>{Ok(Detection::miss(self.id()))}
    fn parse(&self,_:&Input,_:&ParseOptions)->Result<Document,Error>{Err(Error::new("format.unknown","Unrecognized"))}
}

#[test]
fn feature_selection_is_exact_and_duplicate_registration_is_atomic(){
    let supplied=formats();
    let expected:&[&str]=&[
        #[cfg(feature = "rikkahub")] "rikkahub",
        #[cfg(feature = "kelivo")] "kelivo",
        #[cfg(feature = "kelivo")] "cuplivo",
        #[cfg(feature = "cherry-studio")] "cherry-studio",
        #[cfg(feature = "chatgpt")] "chatgpt",
        #[cfg(feature = "deepseek")] "deepseek",
        #[cfg(feature = "xai")] "xai",
        #[cfg(feature = "claude")] "claude",
    ];
    assert_eq!(supplied.iter().map(|f|f.id.as_str()).collect::<Vec<_>>(),expected);
    let mut r=registry();
    for &id in expected {
        assert_eq!(r.register(Box::new(Duplicate(id))).unwrap_err().code,"format.duplicate");
    }
    assert_eq!(r.formats().len(),expected.len());
}

#[test]
fn import_only_formats_reject_writes_before_input_io(){
    for id in ["chatgpt","deepseek","xai","claude"]{
        if let Some(f)=formats().into_iter().find(|f|f.id==id){
            assert!(!f.capabilities.write);
            let absent=tempfile::tempdir().unwrap();
            let source=Input::Path(absent.path().join("missing.json"));
            let path=absent.path().join("must-not-exist");
            let err=convert(&source,&ParseOptions::default(),None,&WriteOptions::new(id),Output::Path{path:path.clone(),force:true}).err().unwrap();
            assert_eq!(err.code,"format.read_only");
            assert!(!path.exists());
        }
    }
}
