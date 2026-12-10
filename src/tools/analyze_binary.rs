//! Read-only bounded object-file inspection. Does not execute the input.
use crate::{
    exec_sessions::SessionState,
    output_budget::{approx_bytes_for_tokens, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use object::{Object, ObjectSection, ObjectSymbol};
use serde_json::{Value, json};
use std::io::Read;
use tokio_util::sync::CancellationToken;
pub struct AnalyzeBinary;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
fn name(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).into_owned()
}
#[cfg(test)]
fn inspect(bytes: &[u8], limit: usize, token: &CancellationToken) -> Result<Value, String> {
    inspect_at(bytes, limit, token, &[])
}
fn inspect_at(
    bytes: &[u8],
    limit: usize,
    token: &CancellationToken,
    addresses: &[u64],
) -> Result<Value, String> {
    let file = object::File::parse(bytes)
        .map_err(|e| format!("Unsupported or invalid object file: {e}"))?;
    let mut sections = Vec::new();
    let mut symbols = Vec::new();
    let mut relocations = Vec::new();
    let mut limited = false;
    for section in file.sections() {
        if token.is_cancelled() {
            return Err("Binary analysis cancelled".into());
        }
        if sections.len() < limit {
            sections.push(json!({"name":name(section.name_bytes().unwrap_or_default()),"address":section.address(),"size":section.size(),"kind":format!("{:?}",section.kind()),"file_range":section.file_range(),"alignment":section.align()}));
        } else {
            limited = true;
            break;
        }
        for (offset, r) in section.relocations() {
            if relocations.len() >= limit {
                limited = true;
                break;
            }
            relocations.push(json!({"section":name(section.name_bytes().unwrap_or_default()),"offset":offset,"kind":format!("{:?}",r.kind()),"encoding":format!("{:?}",r.encoding()),"size_bits":r.size(),"target":format!("{:?}",r.target()),"addend":r.addend(),"flags":format!("{:?}",r.flags())}));
        }
    }
    for symbol in file.symbols().chain(file.dynamic_symbols()) {
        if token.is_cancelled() {
            return Err("Binary analysis cancelled".into());
        }
        if symbols.len() >= limit {
            limited = true;
            break;
        }
        symbols.push(json!({"name":name(symbol.name_bytes().unwrap_or_default()),"address":symbol.address(),"size":symbol.size(),"kind":format!("{:?}",symbol.kind()),"undefined":symbol.is_undefined(),"global":symbol.is_global()}));
    }
    let imports = match file.imports() {
        Ok(v) => {
            limited |= v.len() > limit;
            json!(
                v.iter()
                    .take(limit)
                    .map(|i| json!({"name":name(i.name()),"library":name(i.library())}))
                    .collect::<Vec<_>>()
            )
        }
        Err(e) => json!({"error":e.to_string()}),
    };
    let exports = match file.exports() {
        Ok(v) => {
            limited |= v.len() > limit;
            json!(
                v.iter()
                    .take(limit)
                    .map(|i| json!({"name":name(i.name()),"address":i.address()}))
                    .collect::<Vec<_>>()
            )
        }
        Err(e) => json!({"error":e.to_string()}),
    };
    let mut dynamic_relocations = Vec::new();
    if let Some(iter) = file.dynamic_relocations() {
        for (address, r) in iter {
            if token.is_cancelled() {
                return Err("Binary analysis cancelled".into());
            }
            if dynamic_relocations.len() >= limit {
                limited = true;
                break;
            }
            dynamic_relocations.push(json!({"address":address,"kind":format!("{:?}",r.kind()),"target":format!("{:?}",r.target()),"addend":r.addend(),"flags":format!("{:?}",r.flags())}));
        }
    }
    let mut address_matches = Vec::new();
    if !addresses.is_empty() {
        // Assign each symbol to the first query at or above its address.
        // Prefix propagation then supplies the predecessor for each query.
        let mut order: Vec<_> = addresses.iter().copied().enumerate().map(|(i,a)|(a,i)).collect();
        order.sort_unstable();
        let mut buckets: Vec<Option<_>> = (0..order.len()).map(|_|None).collect();
        for symbol in file.symbols().chain(file.dynamic_symbols()) {
            if token.is_cancelled() {
                return Err("Binary analysis cancelled".into());
            }
            if symbol.kind() != object::SymbolKind::Text || symbol.is_undefined() {
                continue;
            }
            let address = symbol.address();
            let i = order.partition_point(|&(target,_)|target<address);
            if i < order.len() && buckets[i].as_ref().is_none_or(|(previous,_)|address>*previous) {
                buckets[i]=Some((address,symbol));
            }
        }
        let mut best=vec![None;addresses.len()];
        let mut previous=None;
        for ((_,original),bucket) in order.into_iter().zip(buckets) {
            if let Some((address,symbol))=bucket {
                previous=Some((address,symbol.size(),name(symbol.name_bytes().unwrap_or_default())));
            }
            best[original]=previous.clone();
        }
        for (&target, entry) in addresses.iter().zip(best) {
            let section = file
                .sections()
                .find(|s| target >= s.address() && target - s.address() < s.size())
                .map(|s| name(s.name_bytes().unwrap_or_default()));
            let candidate=entry.map(|(address,size,name)|json!({"name":name,"symbol_address":address,"offset":target-address,"within_declared_size":size>0&&target-address<size}));
            address_matches.push(json!({"address":target,"section":section,"nearest_preceding_text_symbol":candidate}));
        }
    }
    Ok(
        json!({"format":format!("{:?}",file.format()),"architecture":format!("{:?}",file.architecture()),"is_64":file.is_64(),"little_endian":file.is_little_endian(),"kind":format!("{:?}",file.kind()),"entry":file.entry(),"flags":format!("{:?}",file.flags()),"file_bytes":bytes.len(),"sections":sections,"symbols":symbols,"imports":imports,"exports":exports,"relocations":relocations,"dynamic_relocations":dynamic_relocations,"address_matches":address_matches,"limited":limited,"scope":"Parsed object metadata; imports are not an exhaustive dependency list. Addresses must be link-time addresses with runtime load bias already removed. Nearest preceding symbols are candidates, not proven stack frames. Fat binaries require separate extraction."}),
    )
}
fn read_bytes(path: &str, cfg: &AppConfig) -> Result<Vec<u8>, String> {
    let path = resolve_safe_path(path, &cfg.work_dir, false)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("Expected a regular binary no larger than 64 MiB".into());
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Binary exceeds 64 MiB".into());
    }
    let after=file.metadata().map_err(|e|e.to_string())?;
    if bytes.len() as u64!=meta.len() || after.len()!=meta.len()
        || after.modified().ok()!=meta.modified().ok(){
        return Err("Binary changed during read; retry".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if after.ctime()!=meta.ctime() || after.ctime_nsec()!=meta.ctime_nsec(){
            return Err("Binary changed during read; retry".into());
        }
    }
    Ok(bytes)
}
fn fingerprint(bytes: &[u8]) -> String {
    crate::util::sha256_hex(bytes)
}
fn abi_delta(
    old: &[u8],
    new: &[u8],
    limit: usize,
    token: &CancellationToken,
) -> Result<Value, String> {
    let a = object::File::parse(old).map_err(|e| e.to_string())?;
    let b = object::File::parse(new).map_err(|e| e.to_string())?;
    fn sets(
        file: &object::File<'_>,
        token: &CancellationToken,
    ) -> Result<
        (
            std::collections::BTreeSet<Vec<u8>>,
            std::collections::BTreeSet<(Vec<u8>, Vec<u8>)>,
        ),
        String,
    > {
        let mut exports = std::collections::BTreeSet::new();
        for e in file.exports().map_err(|e| e.to_string())? {
            if token.is_cancelled() {
                return Err("ABI comparison cancelled".into());
            }
            if exports.len() >= 100000 || e.name().len() > 4096 {
                return Err("Export table exceeds bounded comparison limit".into());
            }
            exports.insert(e.name().to_vec());
        }
        let mut imports = std::collections::BTreeSet::new();
        for i in file.imports().map_err(|e| e.to_string())? {
            if token.is_cancelled() {
                return Err("ABI comparison cancelled".into());
            }
            if imports.len() >= 100000 || i.name().len() > 4096 || i.library().len() > 4096 {
                return Err("Import table exceeds bounded comparison limit".into());
            }
            imports.insert((i.library().to_vec(), i.name().to_vec()));
        }
        Ok((exports, imports))
    }
    let (ae, ai) = sets(&a, token)?;
    let (be, bi) = sets(&b, token)?;
    let export_delta = |x: &std::collections::BTreeSet<Vec<u8>>,
                        y: &std::collections::BTreeSet<Vec<u8>>| json!({"count":x.difference(y).count(),"examples":x.difference(y).take(limit).map(|s|name(s)).collect::<Vec<_>>()});
    let import_delta = |x: &std::collections::BTreeSet<(Vec<u8>, Vec<u8>)>,
                        y: &std::collections::BTreeSet<(Vec<u8>, Vec<u8>)>| json!({"count":x.difference(y).count(),"examples":x.difference(y).take(limit).map(|(l,s)|json!({"library":name(l),"name":name(s)})).collect::<Vec<_>>()});
    Ok(
        json!({"old_sha256":fingerprint(old),"new_sha256":fingerprint(new),"same_format":a.format()==b.format(),"same_architecture":a.architecture()==b.architecture(),"same_bitness":a.is_64()==b.is_64(),"same_endianness":a.is_little_endian()==b.is_little_endian(),"old_flags":format!("{:?}",a.flags()),"new_flags":format!("{:?}",b.flags()),"exports_removed":export_delta(&ae,&be),"exports_added":export_delta(&be,&ae),"imports_removed":import_delta(&ai,&bi),"imports_added":import_delta(&bi,&ai),"scope":"Import/export names and object header comparison only; cannot prove ABI compatibility, calling conventions, symbol versions or structure layout."}),
    )
}
fn read(args: Value, cfg: &AppConfig, token: &CancellationToken) -> Result<Value, String> {
    if token.is_cancelled(){return Err("Binary analysis cancelled".into());}
    let path = args["path"].as_str().ok_or("path required")?;
    let limit = args["limit"].as_u64().unwrap_or(64).clamp(1, 256) as usize;
    let bytes = read_bytes(path, cfg)?;
    if token.is_cancelled(){return Err("Binary analysis cancelled".into());}
    if let Some(previous) = args["compare_to"].as_str() {
        let old = read_bytes(previous, cfg)?;
        return abi_delta(&old, &bytes, limit.min(64), token);
    }
    let addresses = match args.get("addresses") {
        None => Vec::new(),
        Some(v) => v
            .as_array()
            .filter(|a| a.len() <= 32)
            .ok_or("addresses must contain at most 32 link-time addresses")?
            .iter()
            .map(|v| v.as_u64().ok_or("addresses must be unsigned integers"))
            .collect::<Result<Vec<_>, _>>()?,
    };
    let sha=fingerprint(&bytes);
    let requested=args["cache"]==true;
    let enabled=requested && cfg.performance.repository_index;
    // Version the key independently of the package version; change whenever
    // cached parser semantics or the output contract change.
    let key=enabled.then(||fingerprint(json!(["binary-analysis-v1",sha,limit,addresses]).to_string().as_bytes()));
    if let Some(key)=&key
        && let Ok(Some(mut value))=super::repository_index::binary_cache_get(cfg,key)
        && value["sha256"]==sha && value["file_bytes"]==bytes.len()
        && value["address_matches"].as_array().is_some_and(|a|a.len()==addresses.len() && a.iter().zip(&addresses).all(|(v,a)|v["address"]==*a))
    {
        if token.is_cancelled(){return Err("Binary analysis cancelled".into());}
        value["cache_hit"]=json!(true);
        value["cache_stored"]=json!(true);
        return Ok(value);
    }
    let mut value = inspect_at(&bytes, limit, token, &addresses)?;
    value["sha256"] = json!(sha);
    if token.is_cancelled(){return Err("Binary analysis cancelled".into());}
    if requested {
        let stored=key.as_ref().is_some_and(|k|super::repository_index::binary_cache_put(cfg,k,&value,token).unwrap_or(false));
        value["cache_hit"]=json!(false);
        value["cache_stored"]=json!(stored);
    }
    Ok(value)
}
async fn run(args: Value, cfg: &AppConfig, token: CancellationToken) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let permit = match cfg.scan_scheduler.acquire(2, &token).await {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    let cfg = cfg.clone();
    let worker = token.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut v = read(args, &cfg, &worker)?;
        let max = approx_bytes_for_tokens(tool_output_token_budget(&cfg));
        loop {
            let text = v.to_string();
            if text.len() <= max {
                return Ok::<_, String>((text, v["limited"] == true));
            }
            let key = [
                "symbols",
                "sections",
                "imports",
                "exports",
                "relocations",
                "dynamic_relocations",
            ]
            .into_iter()
            .max_by_key(|k| v[*k].as_array().map(Vec::len).unwrap_or(0))
            .unwrap();
            let Some(arr) = v[key].as_array_mut() else {
                return Err("Output budget too small".into());
            };
            if arr.is_empty() {
                return Err("Output budget too small".into());
            }
            arr.truncate(arr.len() / 2);
            v["limited"] = json!(true);
        }
    })
    .await;
    if token.is_cancelled() {
        return ToolResult::error("Binary analysis cancelled");
    }
    match result {
        Ok(Ok((v, truncated))) => ToolResult::text(v).with_truncation(truncated),
        Ok(Err(e)) => ToolResult::error(e),
        Err(e) => ToolResult::error(e.to_string()),
    }
}
#[async_trait]
impl Tool for AnalyzeBinary {
    fn name(&self) -> &'static str {
        "analyze_binary"
    }
    fn description(&self) -> String {
        "Read object metadata from a scoped ELF, Mach-O, PE/COFF or other supported object file up to 64 MiB. Architecture, endianness, flags, sections, symbols, imports, exports and relocations. Optional cache=true reuses exact hash-verified metadata in the enabled private repository index (not ABI comparisons). Bounded records; never executes the file.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"compare_to":{"type":"string","description":"Optional previous binary for import/export and header delta; returns comparison instead of normal inventory"},"limit":{"type":"integer","minimum":1,"maximum":256},"addresses":{"type":"array","maxItems":32,"items":{"type":"integer","minimum":0},"description":"Optional link-time addresses; remove runtime load bias first"},"cache":{"type":"boolean","description":"Explicitly cache bounded metadata in the enabled private repository index; rereads and hashes input on every lookup"}},"required":["path"]})
    }
    async fn call(&self, args: Value, cfg: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, cfg, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        cfg: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, cfg, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn content_cache_is_opt_in_and_revalidates_same_size_replacement() {
        let root=tempfile::tempdir().unwrap();
        let state=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.memory.dir=Some(state.path().to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        let mut bytes=[0u8;52];
        bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        bytes[16]=1; bytes[18]=40; bytes[20]=1; bytes[40]=52;
        std::fs::write(root.path().join("a.elf"),bytes).unwrap();
        std::fs::write(root.path().join("copy.elf"),bytes).unwrap();
        let token=CancellationToken::new();
        let args=|path:&str|json!({"path":path,"cache":true});
        let first=read(args("a.elf"),&cfg,&token).unwrap();
        assert_eq!(first["cache_hit"],false);
        let second=read(args("copy.elf"),&cfg,&token).unwrap();
        assert_eq!(second["cache_hit"],true);
        assert_eq!(first["sha256"],second["sha256"]);
        bytes[18]=3;
        std::fs::write(root.path().join("copy.elf"),bytes).unwrap();
        let changed=read(args("copy.elf"),&cfg,&token).unwrap();
        assert_eq!(changed["cache_hit"],false);
        assert_ne!(changed["sha256"],first["sha256"]);
        assert_ne!(changed["architecture"],first["architecture"]);
        assert!(read(json!({"path":"a.elf"}),&cfg,&token).unwrap().get("cache_hit").is_none());
        cfg.performance.repository_index=false;
        assert_eq!(read(args("a.elf"),&cfg,&token).unwrap()["cache_hit"],false);
        token.cancel();
        assert!(read(args("a.elf"),&cfg,&token).is_err());
    }
    #[test]
    fn parses_arm_elf_header_and_rejects_garbage() {
        let mut bytes = [0u8; 52];
        bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        bytes[16] = 1;
        bytes[18] = 40;
        bytes[20] = 1;
        bytes[40] = 52;
        let token = CancellationToken::new();
        let v = inspect(&bytes, 8, &token).unwrap();
        assert_eq!(v["format"], "Elf");
        assert_eq!(v["architecture"], "Arm");
        assert_eq!(v["is_64"], false);
        assert!(inspect(b"garbage", 8, &token).is_err());
    }
    #[test]
    fn parses_actual_test_executable() {
        let file = std::env::current_exe().unwrap();
        let bytes = std::fs::read(file).unwrap();
        let v = inspect(&bytes, 8, &CancellationToken::new()).unwrap();
        assert!(v["sections"].as_array().is_some_and(|a| !a.is_empty()));
        #[cfg(target_os = "macos")]
        assert_eq!(v["format"], "MachO");
        let delta = abi_delta(&bytes, &bytes, 8, &CancellationToken::new()).unwrap();
        assert_eq!(delta["same_architecture"], true);
        assert_eq!(delta["exports_removed"]["count"], 0);
        assert_eq!(delta["imports_added"]["count"], 0);
        assert_eq!(delta["old_sha256"], delta["new_sha256"]);
    }
}
