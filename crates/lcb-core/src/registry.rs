use crate::*;
use crate::codec::{read_only,no_encryption};
use zeroize::Zeroizing;

#[derive(Default)]
pub struct Registry { codecs: Vec<Box<dyn Codec>> }
impl Registry {
    pub fn new()->Self {Self::default()}
    pub fn register(&mut self,codec:Box<dyn Codec>)->Result<(),Error>{
        if self.codecs.iter().any(|other|other.id()==codec.id()) {return Err(Error::new("format.duplicate","Codec ID already registered"))}
        self.codecs.push(codec); Ok(())
    }
    fn codec(&self,id:&str)->Result<&dyn Codec,Error>{
        self.codecs.iter().find(|c|c.id()==id).map(Box::as_ref).ok_or_else(unknown)
    }
    pub fn formats(&self)->Vec<Format>{self.codecs.iter().map(|c|Format{id:c.id().into(),capabilities:c.capabilities()}).collect()}
    fn candidates(&self,input:&Input)->Result<Vec<Detection>,Error>{
        let mut candidates=Vec::new();
        for codec in &self.codecs {
            let hit=codec.detect(input)?;
            if hit.matched {candidates.push(hit)}
        }
        if candidates.is_empty(){return Err(unknown())}
        if candidates.len()>1 && candidates.iter().any(|hit|!hit.shared && !hit.requires_password){return Err(ambiguous())}
        Ok(candidates)
    }
    pub fn detect(&self,input:&Input)->Result<Vec<Detection>,Error>{self.candidates(&input.stage()?) }
    pub fn parse(&self,input:&Input,options:&ParseOptions)->Result<Document,Error>{
        let mut staged=input.stage()?;
        let mut candidates=self.candidates(&staged)?;
        let encrypted=candidates.iter().any(|h|h.requires_password);
        if encrypted {
            let password=options.password.as_deref().filter(|p|!p.is_empty()).ok_or_else(||Error::new("password.required","This backup requires a password"))?;
            let outer=staged.members()?;
            let blob=outer.values().next().filter(|_|outer.len()==1).ok_or_else(ambiguous)?;
            let inner=self.codec(&candidates[0].id)?.decrypt(blob,password)?;
            staged=Input::from_blob("backup.zip",inner)?;
            let allowed=candidates;
            candidates=self.candidates(&staged)?;
            candidates.retain(|hit|allowed.iter().any(|h|h.id==hit.id));
            if candidates.is_empty() || candidates.iter().any(|hit|hit.requires_password) {
                return Err(Error::new("format.mismatch","Envelope and payload do not match"));
            }
        }
        let selected=match &options.format {
            Some(id)=>candidates.iter().find(|c|&c.id==id).ok_or_else(||Error::new("format.mismatch","The requested format does not match the input"))?,
            None if candidates[0].container=="empty"=>return Err(ambiguous()),
            None if candidates.len()==1 || candidates.iter().all(|c|c.shared && c.container==candidates[0].container)=>&candidates[0],
            None=>return Err(ambiguous()),
        };
        let mut doc=self.codec(&selected.id)?.parse(&staged,&ParseOptions{format:options.format.clone(),password:None})?;
        doc.validate()?;
        doc.encrypted=encrypted;
        if let Some(path)=input.path(){
            doc.sources.push(path.canonicalize()?);
            if path.is_symlink() {doc.sources.push(std::path::absolute(path)?);}
        }
        doc.diagnostics=merge_diagnostics(&doc.diagnostics);
        check_errors(&doc.diagnostics)?;
        Ok(doc)
    }
    fn writable(&self,opts:&WriteOptions)->Result<&dyn Codec,Error>{
        let codec=self.codec(&opts.format)?;
        let caps=codec.capabilities();
        if !caps.write{return Err(read_only())}
        if opts.legacy && !caps.legacy {return Err(Error::new("format.unsupported_version","Legacy output is unavailable for this format"))}
        match opts.password.as_deref(){
            None if opts.encryption.is_some()=>return Err(Error::new("password.required","An output password is required for encryption")),
            Some("")=>return Err(Error::new("password.required","The output password cannot be empty")),
            Some(_) if opts.allow_plaintext=>return Err(Error::new("options.invalid","Encrypted and plaintext output are mutually exclusive")),
            Some(_) if !caps.encryption.iter().any(|s|s==opts.encryption.as_deref().unwrap_or("aes256gcm"))=>return Err(no_encryption()),
            _=>(),
        }
        Ok(codec)
    }
    /// Validate target capabilities before staging input.
    pub fn validate_write_options(&self, options: &WriteOptions) -> Result<(), Error> {
        self.writable(options).map(|_| ())
    }

    pub fn prepare(&self,doc:&Document,base:Option<&Document>,options:&WriteOptions)->Result<Plan,Error>{
        let codec=self.writable(options)?;
        if (doc.encrypted || base.is_some_and(|b|b.encrypted)) && options.password.is_none() && !options.allow_plaintext {
            return Err(Error::new("encryption.plaintext_forbidden","Explicit plaintext permission is required for encrypted input"));
        }
        doc.validate()?;
        let safe_options=WriteOptions{format:options.format.clone(),legacy:options.legacy,strict:options.strict,exclude_credentials:options.exclude_credentials,allow_plaintext:options.allow_plaintext,encryption:options.encryption.clone(),password:None};
        let mut projected=doc.clone();
        codec.project(&mut projected,&safe_options)?;
        if let Some(base)=base {
            if base.format!=options.format {return Err(Error::new("merge.format_mismatch","The existing backup must belong to the output format"))}
            base.validate()?;
            projected=merge_documents(&projected,base)?;
        }
        if options.exclude_credentials{exclude_credentials(&mut projected);}
        check_errors(&projected.diagnostics)?;
        let mut plan=codec.prepare(&projected,&safe_options)?;
        plan.sources.clone_from(&doc.sources);
        if let Some(base)=base {plan.sources.extend(base.sources.iter().cloned());}
        plan.target.clone_from(&options.format);
        plan.strict=options.strict;
        plan.password=options.password.clone().map(Zeroizing::new);
        plan.encryption=options.password.as_ref().map(|_|options.encryption.clone().unwrap_or_else(||"aes256gcm".into()));
        plan.diagnostics=merge_diagnostics(&plan.diagnostics);
        check_errors(&plan.diagnostics)?;
        plan.blocked=options.strict && plan.diagnostics.iter().any(|d|d.severity==Severity::Loss);
        Ok(plan)
    }
    /// A sealed, verified result for chunked consumers. No destination is opened here.
    pub fn render(&self,plan:&Plan)->Result<Blob,Error>{
        check_errors(&plan.diagnostics)?;
        if plan.blocked || (plan.strict && plan.diagnostics.iter().any(|d|d.severity==Severity::Loss)) {return Err(Error::new("convert.lossy","Strict conversion would lose data").with_diagnostics(&plan.diagnostics))}
        let codec=self.codec(&plan.target)?;
        let blob=(plan.writer)()?;
        let input=Input::from_blob("output.zip",blob.clone())?;
        let parsed=self.parse(&input,&ParseOptions{format:Some(plan.target.clone()),password:None})?;
        if parsed.format!=plan.target && parsed.native.get("producer").is_some_and(|p|!p.is_null()) {return Err(Error::new("output.invalid","The writer returned an incompatible format"))}
        if let (Some(secret),Some(algorithm))=(&plan.password,&plan.encryption){
            return codec.encrypt(&blob,secret,algorithm);
        }
        Ok(blob)
    }
    pub fn write(&self,plan:&Plan,output:Output)->Result<WriteResult,Error>{
        let blob=self.render(plan)?;
        let (bytes,path)=match output {
            Output::Bytes=>(Some(blob.bytes()?),None),
            Output::Path{path,force}=>(None,Some(lcb_storage::publish(&blob,&path,force,&plan.sources)?)),
        };
        Ok(WriteResult{bytes,path,counts:plan.counts.clone(),diagnostics:plan.diagnostics.clone()})
    }
    pub fn convert(&self,input:&Input,parse_options:&ParseOptions,base:Option<&Document>,options:&WriteOptions,output:Output)->Result<WriteResult,Error>{
        self.validate_write_options(options)?;
        let doc=self.parse(input,parse_options)?;
        let plan=self.prepare(&doc,base,options)?;
        self.write(&plan,output)
    }
}
fn check_errors(report:&[Diagnostic])->Result<(),Error>{
    if let Some(d)=report.iter().find(|d|d.severity==Severity::Error){return Err(Error::new(&d.code,&d.detail).with_diagnostics(report))}
    Ok(())
}
fn unknown()->Error{Error::new("format.unknown","No registered format matched this input")}
fn ambiguous()->Error{Error::new("format.ambiguous","Conflicting or ambiguous format evidence")}
