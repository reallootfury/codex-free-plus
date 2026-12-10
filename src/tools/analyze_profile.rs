//! Read-only, bounded analysis of saved samples and normalized benchmark metrics.
use crate::{
    exec_sessions::SessionState,
    output_budget::{approx_bytes_for_tokens, tool_output_token_budget},
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Read, path::Path};
use tokio_util::sync::CancellationToken;

pub struct AnalyzeProfile;
const MAX_BYTES: u64 = 8 * 1024 * 1024;

fn read_profile(path: &Path) -> Result<String, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err("Expected regular profile file at most 8 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != metadata.len() || bytes.len() as u64 > MAX_BYTES {
        return Err("Profile size changed while reading".into());
    }
    String::from_utf8(bytes)
        .map_err(|_| "Profile must be UTF-8 text; export binary traces first".into())
}

fn sample_report(text: &str, limit: usize) -> Result<Value, String> {
    let mut metadata = BTreeMap::new();
    let mut rows = Vec::new();
    let mut section = 0;
    let mut found = false;
    let mut thread_samples = 0u64;
    let mut threads = 0usize;
    let mut omitted = 0usize;
    for (index, line) in text.lines().enumerate() {
        if line == "Call graph:" {
            section = 1;
            continue;
        }
        if line.starts_with("Total number in stack") {
            section = 2;
            continue;
        }
        if line.starts_with("Sort by top of stack, same collapsed") {
            section = 3;
            found = true;
            continue;
        }
        if line == "Binary Images:" {
            break;
        }
        if section == 0 {
            if let Some((key, value)) = line.split_once(':') {
                if matches!(
                    key,
                    "Process"
                        | "Code Type"
                        | "Physical footprint"
                        | "Physical footprint (peak)"
                        | "Report Version"
                ) {
                    metadata.insert(key, value.trim().chars().take(256).collect::<String>());
                }
            }
            if line.starts_with("Analysis of sampling ") {
                metadata.insert("Sampling", line.chars().take(512).collect());
            }
        } else if section == 1 {
            let mut fields = line.split_whitespace();
            if let (Some(count), Some(thread)) = (fields.next(), fields.next()) {
                if thread.starts_with("Thread_") {
                    if let Ok(count) = count.parse::<u64>() {
                        thread_samples = thread_samples
                            .checked_add(count)
                            .ok_or("Thread count overflow")?;
                        threads += 1;
                    }
                }
            }
        } else if section == 3 && !line.trim().is_empty() {
            let trimmed = line.trim();
            let Some((name, count)) = trimmed.rsplit_once(char::is_whitespace) else {
                continue;
            };
            let Ok(count) = count.parse::<u64>() else {
                continue;
            };
            let name = name.trim_end();
            if name.is_empty() || name.len() > 512 {
                omitted += 1;
                continue;
            }
            rows.push((count, name, index + 1));
        }
    }
    if !found || threads == 0 {
        return Err(
            "Unrecognized sample report: expected thread roots and collapsed top-of-stack section"
                .into(),
        );
    }
    rows.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)).then(a.2.cmp(&b.2)));
    omitted += rows.len().saturating_sub(limit);
    let rows: Vec<_> = rows
        .into_iter()
        .take(limit)
        .map(|(count, name, line)| json!({"symbol":name,"samples":count,"source_line":line}))
        .collect();
    Ok(
        json!({"format":"sample","metadata":metadata,"thread_roots":threads,"thread_samples_sum":thread_samples,"top_of_stack":rows,"omitted_rows":omitted,"scope":"Apple sample collapsed stack counts, including waiting threads; not CPU utilization. Apple's report can omit rare frames. Inspect the original call graph before inferring bottlenecks."}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricFile {
    workload: String,
    metrics: Vec<Metric>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metric {
    name: String,
    unit: String,
    value: f64,
}
fn metric_report(text: &str, baseline: Option<&str>, limit: usize) -> Result<Value, String> {
    fn parse(text: &str) -> Result<MetricFile, String> {
        let file: MetricFile = serde_json::from_str(text)
            .map_err(|e| format!("Invalid normalized metric JSON: {e}"))?;
        if file.workload.trim().is_empty()
            || file.workload.len() > 256
            || file.metrics.is_empty()
            || file.metrics.len() > 256
        {
            return Err("Expected workload ID and 1..256 metrics".into());
        }
        let mut names = std::collections::BTreeSet::new();
        for m in &file.metrics {
            if m.name.trim().is_empty()
                || m.name.len() > 128
                || m.unit.trim().is_empty()
                || m.unit.len() > 32
                || !m.value.is_finite()
                || !names.insert(&m.name)
            {
                return Err("Invalid or duplicate metric name, unit, or value".into());
            }
        }
        Ok(file)
    }
    let current = parse(text)?;
    let old = baseline.map(parse).transpose()?;
    if old.as_ref().is_some_and(|v| v.workload != current.workload) {
        return Err("Workload IDs differ; cannot compare".into());
    }
    let current_map: BTreeMap<_, _> = current.metrics.iter().map(|m| (&m.name, m)).collect();
    let old_map: BTreeMap<_, _> = old
        .iter()
        .flat_map(|f| &f.metrics)
        .map(|m| (&m.name, m))
        .collect();
    let names: std::collections::BTreeSet<_> =
        current_map.keys().chain(old_map.keys()).copied().collect();
    let count = names.len();
    let rows: Vec<_> = names.into_iter().take(limit).map(|name| {
        let a = current_map.get(name); let b = old_map.get(name);
        let comparable = matches!((a,b),(Some(a),Some(b)) if a.unit == b.unit);
        let delta = if comparable { let d=a.unwrap().value-b.unwrap().value; d.is_finite().then_some(d) } else { None };
        let percent = if let (Some(d),Some(b)) = (delta,b) { if b.value != 0.0 { let p=d/b.value.abs()*100.0; p.is_finite().then_some(p) } else { None } } else { None };
        json!({"name":name,"current":a.map(|m|m.value),"current_unit":a.map(|m|&m.unit),"baseline":b.map(|m|m.value),"baseline_unit":b.map(|m|&m.unit),"delta":delta,"delta_percent":percent,"status":if old.is_none() {"current_only"} else if comparable {"matched"} else if a.is_none() {"missing_current"} else if b.is_none() {"missing_baseline"} else {"unit_mismatch"}})
    }).collect();
    Ok(
        json!({"format":"metrics","workload":current.workload,"metrics":rows,"omitted_rows":count.saturating_sub(limit),"scope":"Caller-normalized metrics, not raw GPU trace decoding. Verify matching device, settings, duration, scene, and measurement definitions. A delta is not proof of a speedup."}),
    )
}

async fn run(args: Value, cfg: &AppConfig, token: CancellationToken) -> ToolResult {
    let result = (|| -> Result<_, String> {
        let path = args["path"].as_str().ok_or("path is required")?;
        let path = resolve_safe_path(path, &cfg.work_dir, false)?;
        let format = args["format"].as_str().unwrap_or("sample");
        if !matches!(format, "sample" | "metrics") {
            return Err("format must be sample or metrics".into());
        }
        let baseline = if let Some(value) = args.get("baseline") {
            if format != "metrics" {
                return Err("baseline is supported only for normalized metrics".into());
            }
            Some(resolve_safe_path(
                value.as_str().ok_or("baseline must be a path")?,
                &cfg.work_dir,
                false,
            )?)
        } else {
            None
        };
        let limit = args
            .get("limit")
            .map(|v| v.as_u64().ok_or("limit must be an integer"))
            .transpose()?
            .unwrap_or(20);
        if !(1..=64).contains(&limit) {
            return Err("limit must be 1..64".into());
        }
        Ok((path, format.to_owned(), baseline, limit as usize))
    })();
    let (path, format, baseline, limit) = match result {
        Ok(v) => v,
        Err(e) => return ToolResult::error(e),
    };
    let _guard = token.clone().drop_guard();
    let permit = match cfg.scan_scheduler.acquire(1, &token).await {
        Ok(v) => v,
        Err(e) => return ToolResult::error(e),
    };
    let worker = token.clone();
    let report = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let _permit = permit;
        if worker.is_cancelled() {
            return Err("Cancelled".into());
        }
        let text = read_profile(&path)?;
        if format == "sample" {
            sample_report(&text, limit)
        } else {
            let old = baseline.as_deref().map(read_profile).transpose()?;
            metric_report(&text, old.as_deref(), limit)
        }
    })
    .await;
    match report {
        Ok(Ok(value)) => {
            let truncated = value["omitted_rows"].as_u64().unwrap_or(0) > 0;
            let text = serde_json::to_string(&value).unwrap();
            if text.len() > approx_bytes_for_tokens(tool_output_token_budget(cfg)) {
                ToolResult::error(
                    "Profile report exceeds output budget; reduce limit or increase output_tokens",
                )
            } else {
                ToolResult::text(text).with_truncation(truncated)
            }
        }
        Ok(Err(e)) => ToolResult::error(e),
        Err(e) => ToolResult::error(e.to_string()),
    }
}

#[async_trait]
impl Tool for AnalyzeProfile {
    fn name(&self) -> &'static str {
        "analyze_profile"
    }
    fn description(&self) -> String {
        "Read a saved Apple sample text report, or compare normalized JSON metrics (workload plus metrics array of name, unit, value) from two scoped files. Bounded, read-only; not live profiling or raw GPU trace decoding.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"format":{"type":"string","enum":["sample","metrics"]},"baseline":{"type":"string","description":"Optional earlier normalized metric JSON for matching workload"},"limit":{"type":"integer","minimum":1,"maximum":64}},"required":["path"]})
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
    fn real_sample_layout_and_wait_counts() {
        let report = "Analysis of sampling sleep (pid 123) every 10 milliseconds\nProcess: sleep [123]\nPhysical footprint: 1040K\nCall graph:\n    92 Thread_883093   DispatchQueue_1: com.apple.main-thread  (serial)\n      92 start  (in dyld) + 6652 [0x123]\nSort by top of stack, same collapsed (when >= 5):\n        __semwait_signal  (in libsystem_kernel.dylib)        92\nBinary Images:\n";
        let v = sample_report(report, 20).unwrap();
        assert_eq!(v["thread_samples_sum"], 92);
        assert_eq!(v["top_of_stack"][0]["samples"], 92);
        assert_eq!(v["top_of_stack"][0]["source_line"], 8);
        assert!(sample_report("random input", 20).is_err());
    }
    #[test]
    fn compares_only_matching_metrics_and_units() {
        let a = r#"{"workload":"scene1","metrics":[{"name":"fps","unit":"fps","value":60},{"name":"gpu","unit":"ms","value":10}]}"#;
        let b = r#"{"workload":"scene1","metrics":[{"name":"fps","unit":"fps","value":50},{"name":"gpu","unit":"percent","value":80},{"name":"old","unit":"ms","value":1}]}"#;
        let v = metric_report(a, Some(b), 20).unwrap();
        assert_eq!(v["metrics"][0]["delta_percent"], 20.0);
        assert_eq!(v["metrics"][1]["status"], "unit_mismatch");
        assert!(v["metrics"][1]["delta"].is_null());
        assert_eq!(v["metrics"][2]["status"], "missing_current");
        assert!(metric_report(a, Some(&b.replace("scene1", "scene2")), 20).is_err());
        assert!(metric_report(&a.replace("gpu", "fps"), None, 20).is_err());
    }
    #[tokio::test]
    async fn scoped_file_and_output_limit() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        std::fs::write(
            dir.path().join("metrics.json"),
            r#"{"workload":"a","metrics":[{"name":"x","unit":"ms","value":3}]}"#,
        )
        .unwrap();
        let result = run(
            json!({"path":"metrics.json","format":"metrics"}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.joined_text());
        assert!(
            run(
                json!({"path":"../metrics.json","format":"metrics"}),
                &cfg,
                CancellationToken::new()
            )
            .await
            .is_error
        );
        assert!(
            run(
                json!({"path":"metrics.json","format":"metrics","limit":0}),
                &cfg,
                CancellationToken::new()
            )
            .await
            .is_error
        );
        #[cfg(unix)]
        {
            let other = tempfile::tempdir().unwrap();
            std::fs::write(other.path().join("metrics.json"), "secret").unwrap();
            std::os::unix::fs::symlink(other.path().join("metrics.json"), dir.path().join("link"))
                .unwrap();
            assert!(
                run(json!({"path":"link"}), &cfg, CancellationToken::new())
                    .await
                    .is_error
            );
        }
    }
}
