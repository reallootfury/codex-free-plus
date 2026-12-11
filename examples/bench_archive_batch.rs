//! Same logical exact-key retrieval workload via individual or batch calls.
use codex_free::{config::default_config,exec_sessions::SessionState,tool::Tool,tools::{remember::Remember,recall::Recall}};
use serde_json::{Value,json};

#[tokio::main(flavor="multi_thread",worker_threads=2)]
async fn main(){
    let root=tempfile::tempdir().unwrap();
    let mut cfg=default_config(root.path().to_path_buf());
    cfg.memory.dir=Some(root.path().join("state").to_string_lossy().into_owned());
    let session=SessionState::new();
    if std::env::args().any(|a|a=="--compare-known"||a=="--compare-known-baseline"){
        use sha2::{Digest,Sha256};
        let compact=std::env::args().any(|a|a=="--compare-known");
        cfg.output.max_tool_output_tokens=Some(8192);
        let value=|i:usize|format!("verified reconciliation evidence {i} ÉTÉ \\ \n").repeat(100);
        let hashes=(0..64).map(|i|format!("{:x}",Sha256::digest(value(i).as_bytes()))).collect::<Vec<_>>();
        let notes=(0..64).map(|i|json!({"key":format!("note-{i:03}"),"value":value(i)})).collect::<Vec<_>>();
        let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        let mut request_bytes=0usize;
        let mut response_bytes=0usize;
        for round in 0..128{
            let start=round%32;
            let keys=(start..start+32).map(|i|format!("note-{i:03}")).collect::<Vec<_>>();
            let mut known=serde_json::Map::new();
            for (i,key) in keys.iter().enumerate(){known.insert(key.clone(),json!(hashes[start+i]));}
            let mut expected=serde_json::Map::new();
            if round%2==1{
                known.insert(keys[0].clone(),json!("none"));
                expected.insert(keys[0].clone(),json!(hashes[start]));
            }
            let args=if compact{json!({"scope":"archive","manifest":true,"known_values":known})}
                else{json!({"scope":"archive","manifest":true,"keys":keys,"limit":32})};
            request_bytes+=args.to_string().len();
            let r=Recall.call(args,&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let text=r.joined_text();
            response_bytes+=text.len();
            let page:Value=serde_json::from_str(&text).unwrap();
            if compact{
                assert_eq!(page["compared"],32);
                assert_eq!(page["unchanged"],32-expected.len());
                assert_eq!(page["differences"],json!(expected));
            }else{
                assert!(page["next_after_key"].is_null());
                let notes=page["notes"].as_array().unwrap();
                assert_eq!(notes.len(),32);
                let mut differences=serde_json::Map::new();
                for note in notes{
                    let key=note["key"].as_str().unwrap();
                    if known[key]!=note["value_sha256"]{differences.insert(key.to_owned(),note["value_sha256"].clone());}
                }
                assert_eq!(differences,expected);
            }
            std::hint::black_box(page);
        }
        println!("Comparison payload: {request_bytes} request bytes, {response_bytes} response bytes");
        return;
    }
    if std::env::args().any(|a|a=="--grouped-manifest"||a=="--grouped-manifest-baseline"){
        use sha2::{Digest,Sha256};
        let grouped=std::env::args().any(|a|a=="--grouped-manifest");
        cfg.output.max_tool_output_tokens=Some(16000);
        let value=|i:usize|format!("verified evidence {i} ÉTÉ \\ \n").repeat(200);
        let hashes=(0..256).map(|i|format!("{:x}",Sha256::digest(value(i).as_bytes()))).collect::<Vec<_>>();
        for start in (0..256).step_by(64){
            let notes=(start..start+64).map(|i|json!({"key":format!("note-{i:03}"),"value":value(i)})).collect::<Vec<_>>();
            let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
        }
        for round in 0..8{
            let sets=(0..16).map(|j|(0..8).map(|i|i*32+(round*4+j)%32).collect::<Vec<_>>()).collect::<Vec<_>>();
            let queries=sets.iter().map(|set|json!({"manifest":true,"keys":set.iter().map(|i|format!("note-{i:03}")).collect::<Vec<_>>(),"limit":8})).collect::<Vec<_>>();
            let mut pages=Vec::new();
            if grouped{
                let r=Recall.call(json!({"scope":"archive","queries":queries}),&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
                pages=v["pages"].as_array().unwrap().clone();
            }else{
                for mut q in queries{
                    q["scope"]="archive".into();
                    let r=Recall.call(q,&cfg,&session).await;
                    assert!(!r.is_error,"{}",r.joined_text());
                    pages.push(serde_json::from_str(&r.joined_text()).unwrap());
                }
            }
            assert_eq!(pages.len(),sets.len());
            for (page,set) in pages.iter().zip(&sets){
                assert!(page["next_after_key"].is_null());
                let notes=page["notes"].as_array().unwrap();
                assert_eq!(notes.len(),set.len());
                for (n,&i) in notes.iter().zip(set){
                    assert_eq!(n["key"],format!("note-{i:03}"));
                    assert_eq!(n["value_sha256"],hashes[i]);
                    assert!(n.get("value").is_none());
                }
            }
            std::hint::black_box(pages);
        }
        return;
    }
    if std::env::args().any(|a|a=="--selected-manifest"||a=="--selected-baseline"){
        use sha2::{Digest,Sha256};
        let manifest=std::env::args().any(|a|a=="--selected-manifest");
        cfg.output.max_tool_output_tokens=Some(10000);
        let value=|i:usize|format!("verified evidence {i} ÉTÉ \\ \n").repeat(200);
        let hashes=(0..256).map(|i|format!("{:x}",Sha256::digest(value(i).as_bytes()))).collect::<Vec<_>>();
        for start in (0..256).step_by(64){
            let notes=(start..start+64).map(|i|json!({"key":format!("note-{i:03}"),"value":value(i)})).collect::<Vec<_>>();
            let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
        }
        for round in 0..128{
            let selected=(0..8).map(|i|i*32+round%32).collect::<Vec<_>>();
            let keys=selected.iter().map(|i|format!("note-{i:03}")).collect::<Vec<_>>();
            let mut actual=Vec::new();
            let mut cursor=json!(0);
            loop{
                let mut args=json!({"scope":"archive","keys":keys,"limit":4});
                if manifest{
                    args["manifest"]=true.into();
                    if cursor.is_string(){args["after_key"]=cursor.clone();}
                }else{args["offset"]=cursor.clone();}
                let r=Recall.call(args,&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
                for n in v["notes"].as_array().unwrap(){
                    let i=selected[actual.len()];
                    assert_eq!(n["key"],format!("note-{i:03}"));
                    let hash=if manifest{n["value_sha256"].as_str().unwrap().to_owned()}else{format!("{:x}",Sha256::digest(n["value"].as_str().unwrap().as_bytes()))};
                    assert_eq!(hash,hashes[i]);
                    actual.push(hash);
                }
                cursor=v[if manifest{"next_after_key"}else{"next_offset"}].clone();
                if cursor.is_null(){break;}
            }
            assert_eq!(actual.len(),selected.len());
            std::hint::black_box(actual);
        }
        return;
    }
    if std::env::args().any(|a|a=="--manifest"||a=="--manifest-baseline"){
        use sha2::{Digest,Sha256};
        let manifest=std::env::args().any(|a|a=="--manifest");
        let value="verified evidence ÉTÉ \n".repeat(200);
        let hash=format!("{:x}",Sha256::digest(value.as_bytes()));
        cfg.output.max_tool_output_tokens=Some(10000);
        let notes=(0..64).map(|i|json!({"key":format!("note-{i:03}"),"value":value})).collect::<Vec<_>>();
        let r=Remember.call(json!({"scope":"archive","notes":notes}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
        for _ in 0..64{
            let mut after=String::new();
            let mut count=0;
            loop{
                let mut args=json!({"scope":"archive","after_key":after,"limit":8});
                if manifest{args["manifest"]=true.into();}
                let r=Recall.call(args,&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
                for note in v["notes"].as_array().unwrap(){
                    assert_eq!(note["key"],format!("note-{count:03}"));
                    if manifest{assert_eq!(note["value_sha256"],hash);}
                    else{assert_eq!(format!("{:x}",Sha256::digest(note["value"].as_str().unwrap().as_bytes())),hash);}
                    count+=1;
                }
                let Some(next)=v["next_after_key"].as_str()else{break;};
                after=next.to_owned();
            }
            assert_eq!(count,64);
            std::hint::black_box(count);
        }
        return;
    }
    for i in 0..64{
        let r=Remember.call(json!({"scope":"archive","key":format!("note-{i:03}"),"value":format!("verified evidence {i}")}),&cfg,&session).await;
        assert!(!r.is_error,"{}",r.joined_text());
    }
    let batch=std::env::args().any(|a|a=="--batch");
    for round in 0..128{
        let start=round%32;
        let keys=(start..start+32).map(|i|format!("note-{i:03}")).collect::<Vec<_>>();
        let mut actual=Vec::new();
        if batch{
            let r=Recall.call(json!({"scope":"archive","keys":keys,"limit":32,"keys_only":true}),&cfg,&session).await;
            assert!(!r.is_error,"{}",r.joined_text());
            let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
            assert!(v["next_offset"].is_null());
            actual.extend(v["notes"].as_array().unwrap().iter().map(|n|n["key"].as_str().unwrap().to_owned()));
        }else{
            for key in &keys{
                let r=Recall.call(json!({"scope":"archive","key":key,"keys_only":true}),&cfg,&session).await;
                assert!(!r.is_error,"{}",r.joined_text());
                let v:Value=serde_json::from_str(&r.joined_text()).unwrap();
                assert!(v["next_offset"].is_null());
                assert_eq!(v["notes"].as_array().unwrap().len(),1);
                actual.push(v["notes"][0]["key"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(actual,keys);
        std::hint::black_box(actual);
    }
}
