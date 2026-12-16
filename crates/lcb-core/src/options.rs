use crate::{Blob,Diagnostic,Document,Error,merge_diagnostics};
use std::{path::PathBuf,collections::BTreeMap,sync::Arc};
use serde::{Serialize,Deserialize};
use zeroize::Zeroizing;

#[derive(Default,Clone,Deserialize)]
#[serde(default,deny_unknown_fields)]
pub struct ParseOptions { pub format:Option<String>, pub password:Option<String> }
#[derive(Clone,Deserialize)]
#[serde(default,deny_unknown_fields)]
pub struct WriteOptions {
    pub format:String, pub legacy:bool, pub strict:bool, pub exclude_credentials:bool,
    pub allow_plaintext:bool, pub password:Option<String>, pub encryption:Option<String>,
}
impl Default for WriteOptions {
    fn default()->Self {Self::new("")}
}
impl WriteOptions {
    pub fn new(format:impl Into<String>)->Self {Self{format:format.into(),legacy:false,strict:true,exclude_credentials:false,allow_plaintext:false,password:None,encryption:None}}
}
impl std::fmt::Debug for ParseOptions {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {f.debug_struct("ParseOptions").field("format",&self.format).finish_non_exhaustive()}
}
impl std::fmt::Debug for WriteOptions {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {f.debug_struct("WriteOptions").field("format",&self.format).field("strict",&self.strict).field("legacy",&self.legacy).finish_non_exhaustive()}
}
#[derive(Debug,Clone)]
pub enum Output {Bytes, Path{path:PathBuf, force:bool}}
pub type Counts=BTreeMap<String,usize>;
#[derive(Clone,Serialize)]
pub struct WriteResult { #[serde(skip)]pub bytes:Option<Vec<u8>>, pub path:Option<PathBuf>,pub counts:Counts,pub diagnostics:Vec<Diagnostic> }
#[derive(Clone)]
pub struct Plan {
    pub counts:Counts, pub diagnostics:Vec<Diagnostic>,
    pub(crate) target:String, pub(crate) strict:bool, pub(crate) sources:Vec<PathBuf>,
    pub(crate) password:Option<Zeroizing<String>>,pub(crate) encryption:Option<String>,
    pub(crate) writer:Arc<dyn Fn()->Result<Blob,Error>+Send+Sync>,
    pub(crate) blocked:bool,
}
impl Plan {
    pub fn new(doc:&Document,options:&WriteOptions,writer:impl Fn()->Result<Blob,Error>+Send+Sync+'static)->Self {
        let mut counts=Counts::new();
        for e in &doc.entities {*counts.entry(e.kind.clone()).or_default()+=1;}
        Self{counts,diagnostics:merge_diagnostics(&doc.diagnostics),target:options.format.clone(),strict:options.strict,sources:doc.sources.clone(),password:None,encryption:None,writer:Arc::new(writer),blocked:false}
    }
    pub fn format(&self)->&str {&self.target}
}
