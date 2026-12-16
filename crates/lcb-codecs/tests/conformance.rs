use lcb_codecs::*;
use serde_json::Value;
use std::path::Path;

fn source(path:&str)->Input{
    Input::Path(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(path))
}
fn historical()->Value {serde_json::from_str(include_str!("../../../tests/conformance/historical.json")).unwrap()}
fn cloud()->Value {serde_json::from_str(include_str!("../../../tests/conformance/cloud.json")).unwrap()}

#[test]
fn frozen_client_versions(){
    let mut failed=vec![];
    for(name,case)in historical()["historical"].as_object().unwrap(){
        let expected=&case["expected"];
        let fmt=case["source"]["app"].as_str().unwrap();
        let input=source(&format!("historical/{name}"));
        let doc=match parse(&input,&ParseOptions{format:Some(fmt.into()),password:None}){Ok(d)=>d,Err(e)=>{failed.push(format!("{name}: {e}"));continue}};
        for (kind,key) in [("message","messages"),("conversation","conversations")]{
            if let Some(count)=expected[key].as_u64(){assert_eq!(doc.of(kind).count() as u64,count,"{name} {kind}");}
        }
        if let Some(text)=expected["selected_text"].as_str(){
            assert!(doc.of("revision_group").filter_map(|g|g.data["selected_message_id"].as_str()).filter_map(|id|doc.find("message",id)).any(|e|e.data["parts"].to_string().contains(text)),"{name}: selected answer");
        }
    }
    assert!(failed.is_empty(),"{}",failed.join("\n"));
}

#[test]
fn cloud_exports(){
    let mut failed=vec![];
    for case in cloud()["cases"].as_array().unwrap(){
        let id=case["id"].as_str().unwrap();let expected=&case["expect"];
        let options=case.get("parse_options").map(|v|serde_json::from_value(v.clone()).unwrap()).unwrap_or_default();
        let result=parse(&source(case["input"].as_str().unwrap()),&options);
        if expected["reject"]==true {
            match result {
                Ok(_)=>failed.push(format!("{id}: should reject")),
                Err(e) if expected["error_code"].is_string() && expected["error_code"]!=e.code=>failed.push(format!("{id}: expected {}, saw {e}",expected["error_code"])),
                Err(_)=>(),
            }
            continue
        }
        let doc=match result {Ok(d)=>d,Err(e)=>{failed.push(format!("{id}: {e}"));continue}};
        if expected["format"]!=doc.format{failed.push(format!("{id}: wrong format {}",doc.format));}
        let ids=doc.of("conversation").map(|c|Value::String(c.id.clone())).collect::<Vec<_>>();
        if expected["conversation_ids"]!=Value::Array(ids){failed.push(format!("{id}: conversation order"));}
        if expected["message_count"].as_u64()!=Some(doc.of("message").count() as u64){failed.push(format!("{id}: message count {}",doc.of("message").count()));}
        if let Some(items)=expected["diagnostics_include"].as_array(){for code in items{if !doc.diagnostics.iter().any(|d|code==&d.code){failed.push(format!("{id}: missing {code}"))}}}
        if let Some(assets)=expected["assets"].as_array(){for a in assets {if let Some(hash)=a["sha256"].as_str(){if !doc.assets.values().any(|b| b.sha256().unwrap()==hash){failed.push(format!("{id}: missing asset digest {hash}"))}}}}
    }
    assert!(failed.is_empty(),"{}",failed.join("\n"));
}

fn texts(doc:&Document)->Vec<&str>{doc.of("message").flat_map(|m|m.data["parts"].as_array().into_iter().flatten()).filter_map(|p|p["text"].as_str()).filter(|t|!t.trim().is_empty()).collect()}
#[test]
fn source_target_matrix(){
    let mut failed=vec![];
    for (format,path) in [("rikkahub","historical/room31.zip"),("kelivo","historical/kelivo-json1.zip"),("cuplivo","historical/cuplivo-jsonl2.zip"),("cherry-studio","cherry-base.zip"),("chatgpt","chatgpt-parts"),("deepseek","cloud/deepseek/v3"),("xai","cloud/xai/asset-prefix.zip"),("claude","cloud/claude/combined.zip")] {
        let doc=parse(&source(path),&ParseOptions{format:Some(format.into()),password:None}).unwrap_or_else(|e|panic!("{format}: {e}"));
        let original=texts(&doc);
        for target in ["rikkahub","kelivo","cuplivo","cherry-studio"]{
            let opts=WriteOptions{strict:false,..WriteOptions::new(target)};
            let result=prepare(&doc,None,&opts).and_then(|plan|write(&plan,Output::Bytes)).and_then(|written|parse(&Input::Bytes{name:"fixture.zip".into(),bytes:written.bytes.unwrap()},&ParseOptions{format:Some(target.to_owned()),password:None}));
            match result {
                Err(e)=>failed.push(format!("{format} -> {target}: {e}")),
                Ok(roundtrip)=>{
                    let visible=texts(&roundtrip);
                    if !original.iter().any(|t|visible.iter().any(|text|text.contains(t))){failed.push(format!("{format} -> {target}: message text not preserved"));}
                    if roundtrip.of("conversation").count()<doc.of("conversation").count(){failed.push(format!("{format} -> {target}: missing topic"));}
                }
            }
        }
    }
    assert!(failed.is_empty(),"{}",failed.join("\n"));
}
