use crate::{Archive,Blob,Members,Document,Error,ParseOptions,Plan,WriteOptions};
use serde::{Serialize,Deserialize};
use std::path::{Path,PathBuf};

pub enum Input {
    Path(PathBuf), Bytes{name:String,bytes:Vec<u8>}, Files(Vec<(String,Vec<u8>)>), Staged(Members),
    /// Prepared resources retain the unpacking quota for nested members.
    Prepared{files:Members, directories:Vec<String>, raw:bool},
}
impl Input {
    pub fn path(&self)->Option<&Path> { if let Self::Path(path)=self {Some(path)} else {None} }
    pub fn members(&self)->Result<Members,Error> {Ok(match self {
        Self::Prepared{files,..}|Self::Staged(files)=>files.clone(),
        _=>self.stage()?.members()?,
    })}
    pub fn directories(&self)->&[String] {match self { Self::Prepared{directories,..}=>directories,_=>&[] }}
    pub fn is_raw(&self)->bool {matches!(self,Self::Prepared{raw:true,..})}
    pub fn from_blob(name:&str,blob:Blob)->Result<Self,Error>{
        let mut a=Archive::new();
        let prefix=blob.read_at(0,4)?;
        let raw=!matches!(prefix.as_slice(),b"PK\x03\x04"|b"PK\x05\x06"|b"PK\x07\x08");
        let files=if raw {a.files(vec![(name.to_owned(),blob)])?}else{a.unpack(&blob)?};
        Ok(Self::Prepared{files,directories:a.directories().to_vec(),raw})
    }
    pub fn stage(&self)->Result<Self,Error>{
        let mut a=Archive::new();
        let files=match self {
            Self::Path(p) if p.is_file()=>return Self::from_blob(p.file_name().and_then(|v|v.to_str()).unwrap_or("input"),Blob::from_path(p)?),
            Self::Path(p)=>a.path(p)?,
            Self::Bytes{name,bytes}=>return Self::from_blob(name,Blob::from(bytes.clone())),
            Self::Files(fs)=>a.files(fs.iter().map(|(k,v)|(k.clone(),Blob::from(v.clone()))).collect())?,
            Self::Staged(fs)=>a.files(fs.iter().map(|(k,v)|(k.clone(),v.clone())).collect())?,
            Self::Prepared{files,directories,raw}=>return Ok(Self::Prepared{files:files.clone(),directories:directories.clone(),raw:*raw}),
        };
        Ok(Self::Prepared{files,directories:a.directories().to_vec(),raw:false})
    }
}
#[derive(Clone,Default,Debug,Serialize,Deserialize)]
pub struct Capabilities {pub read:bool,pub write:bool,pub versions:Vec<String>,pub containers:Vec<String>,pub entities:Vec<String>,pub encryption:Vec<String>,pub legacy:bool}
#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct Format {pub id:String,pub capabilities:Capabilities}
#[derive(Clone,Debug,Default,Serialize,Deserialize)]
pub struct Detection {
    pub id:String,pub matched:bool,pub evidence:Vec<String>,pub container:String,
    pub format_version:Option<u32>,pub schema_version:Option<u32>,pub requires_password:bool,pub shared:bool,
}
impl Detection {
    pub fn miss(id:&str)->Self {Self{id:id.into(),..Default::default()}}
    pub fn hit(id:&str,container:&str,evidence:&str)->Self {Self{id:id.into(),matched:true,evidence:vec![evidence.into()],container:container.into(),..Default::default()}}
}
pub trait Codec: Send+Sync {
    fn id(&self)->&'static str;
    fn capabilities(&self)->Capabilities;
    fn detect(&self,input:&Input)->Result<Detection,Error>;
    fn parse(&self,input:&Input,options:&ParseOptions)->Result<Document,Error>;
    /// Apply target-dependent domain changes while the imported source is still distinct.
    fn project(&self,doc:&mut Document,options:&WriteOptions)->Result<(),Error>{
        let supported=self.capabilities().entities;
        if !supported.is_empty() && doc.format!=options.format {
            let kinds:Vec<_>=supported.iter().map(String::as_str).collect();
            crate::projection::project_domains(doc,&kinds);
        }
        Ok(())
    }
    fn prepare(&self,_:&Document,_:&WriteOptions)->Result<Plan,Error>{Err(read_only())}
    fn decrypt(&self,_:&Blob,_:&str)->Result<Blob,Error>{Err(no_encryption())}
    fn encrypt(&self,_:&Blob,_:&str,_:&str)->Result<Blob,Error>{Err(no_encryption())}
}
pub(crate) fn read_only()->Error {Error::new("format.read_only","This format supports import only")}
pub(crate) fn no_encryption()->Error { Error::new("encryption.unsupported","The selected target does not support this encryption algorithm") }
