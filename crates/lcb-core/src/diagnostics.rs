use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all="lowercase")]
pub enum Severity { Info, Loss, Error }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code:String, pub category:String, pub count:usize, pub detail:String,
    pub severity:Severity, pub path:Option<String>,
}
impl Diagnostic {
    pub fn info(code:&str,category:&str,detail:&str)->Self {
        Self{code:code.into(),category:category.into(),count:1,detail:detail.into(),severity:Severity::Info,path:None}
    }
    pub fn loss(code:&str,category:&str,detail:&str)->Self {
        Self{severity:Severity::Loss,..Self::info(code,category,detail)}
    }
    pub fn counted(mut self,count:usize)->Self {self.count=count; self}
    pub fn at(mut self,kind:&str,id:&str,field:&str)->Self {
        self.path=Some(format!("{kind}/{:x}/{field}",Sha256::digest(id.as_bytes()))); self
    }
}
pub fn merge_diagnostics(items:&[Diagnostic])->Vec<Diagnostic> {
    let mut result:Vec<Diagnostic>=Vec::new();
    let mut groups=HashMap::new();
    for d in items.iter().filter(|d| d.count!=0) {
        let key=(&d.code,&d.category,&d.detail,d.severity,&d.path);
        if let Some(&index)=groups.get(&key) {
            let row:&mut Diagnostic=&mut result[index];
            row.count=row.count.saturating_add(d.count);
        } else { groups.insert(key,result.len()); result.push(d.clone()); }
    }
    result
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {pub code:String,pub message:String,pub diagnostics:Vec<Diagnostic>}
impl Error {
    pub fn new(code:impl Into<String>,message:impl Into<String>)->Self { Self{code:code.into(),message:message.into(),diagnostics:vec![]} }
    pub fn with_diagnostics(mut self, report:&[Diagnostic])->Self { self.diagnostics=merge_diagnostics(report); self }
}
impl std::fmt::Display for Error {fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {write!(f,"{}: {}",self.code,self.message)}}
impl std::error::Error for Error {}
impl From<lcb_storage::StorageError> for Error { fn from(e:lcb_storage::StorageError)->Self {Self::new(e.code,e.message)} }
impl From<std::io::Error> for Error {fn from(e:std::io::Error)->Self {lcb_storage::StorageError::from(e).into()} }
impl From<serde_json::Error> for Error {fn from(e:serde_json::Error)->Self {lcb_storage::StorageError::from(e).into()} }
