//! Extract structured macOS IPS crash evidence without inferring a runtime
//! load bias or identifying a binary solely from a reported image name.
use crate::types::AppConfig;
use serde_json::{Value, json};
fn parse(bytes: &[u8]) -> Result<Value, String> {
    // Apple IPS files can contain a JSON metadata header followed by a
    // separate JSON crash body. Accept either form, reject malformed bodies.
    let mut stream = serde_json::Deserializer::from_slice(bytes).into_iter::<Value>();
    let first = stream
        .next()
        .ok_or("Empty IPS report")?
        .map_err(|e| e.to_string())?;
    let body = if first["threads"].is_array() {
        first
    } else {
        stream
            .next()
            .ok_or("Missing IPS crash body")?
            .map_err(|e| e.to_string())?
    };
    let threads = body["threads"]
        .as_array()
        .ok_or("IPS body has no threads array")?;
    let images = body["usedImages"]
        .as_array()
        .ok_or("IPS body has no usedImages array")?;
    let reported = body["faultingThread"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n < threads.len());
    let thread = reported
        .or_else(|| threads.iter().position(|t| t["triggered"] == true))
        .ok_or("No faulting or triggered thread identified")?;
    let frames = threads[thread]["frames"]
        .as_array()
        .ok_or("No frames in selected thread")?;
    let small = |v: &Value| v.as_str().map(|s| s.chars().take(512).collect::<String>());
    let mut result = Vec::new();
    for (index, frame) in frames.iter().take(64).enumerate() {
        let image = frame["imageIndex"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| images.get(i));
        let offset = frame["imageOffset"].as_u64();
        let address = image
            .and_then(|i| i["base"].as_u64())
            .zip(offset)
            .and_then(|(base, off)| base.checked_add(off));
        let in_range = image
            .and_then(|i| i["size"].as_u64())
            .zip(offset)
            .map(|(size, off)| off < size);
        result.push(json!({"frame":index,"image_index":frame["imageIndex"],"image":image.and_then(|i|small(&i["name"])),"uuid":image.and_then(|i|small(&i["uuid"])),"architecture":image.and_then(|i|small(&i["arch"])),"image_offset":offset,"runtime_address":address,"offset_within_image":in_range,"reported_symbol":small(&frame["symbol"]),"reported_symbol_location":frame["symbolLocation"].as_u64()}));
    }
    Ok(
        json!({"faulting_thread":thread,"exception_type":small(&body["exception"]["type"]),"exception_signal":small(&body["exception"]["signal"]),"termination_namespace":small(&body["termination"]["namespace"]),"termination_code":body["termination"]["code"].as_i64(),"frames":result,"total_frames":frames.len(),"limited":frames.len()>64,"scope":"Structured report evidence. Runtime addresses are base plus imageOffset, not link-time addresses. Match image UUID to the exact executable/dSYM before symbolication."}),
    )
}
pub(super) fn inspect(cfg: &AppConfig, path: &str) -> Result<Value, String> {
    parse(&super::project_context::read(cfg, path)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_json_objects_and_image_offsets() {
        let fixture=br#"{"app_name":"fixture"}
{"faultingThread":1,"threads":[{"frames":[]},{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":32,"symbol":"render"},{"imageIndex":99,"imageOffset":4}]}],"usedImages":[{"name":"game","uuid":"fixture-id","base":4096,"size":4096,"arch":"arm64"}],"exception":{"type":"EXC_BAD_ACCESS","signal":"SIGSEGV"}}"#;
        let v = parse(fixture).unwrap();
        assert_eq!(v["faulting_thread"], 1);
        assert_eq!(v["frames"][0]["runtime_address"], 4128);
        assert_eq!(v["frames"][0]["uuid"], "fixture-id");
        assert!(v["frames"][1]["runtime_address"].is_null());
        assert!(parse(b"{}").is_err());
    }
}
