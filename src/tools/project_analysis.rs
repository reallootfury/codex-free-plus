//! Compose existing bounded analysis tools without expanding permissions.
//! Results distinguish semantic, lexical and object-file evidence.
use crate::{
    exec_sessions::SessionState,
    output_budget::{enforce_tool_result_budget, tool_output_token_budget},
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
pub struct ProjectGraph;
pub struct FindReferences;
pub struct AnalyzeCrash;
async fn call(
    tool: &dyn Tool,
    args: Value,
    cfg: &AppConfig,
    session: &SessionState,
    ctx: Option<&ToolRequestContext>,
) -> ToolResult {
    if let Some(ctx) = ctx {
        tool.call_with_context(args, cfg, session, ctx).await
    } else {
        tool.call(args, cfg, session).await
    }
}
fn report(r: ToolResult) -> Value {
    let text = r.joined_text();
    json!({"error":r.is_error,"truncated":r.audit.truncated.unwrap_or(false),"result":serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))})
}
async fn run(
    args: Value,
    cfg: &AppConfig,
    session: &SessionState,
    ctx: Option<&ToolRequestContext>,
    kind: u8,
) -> ToolResult {
    let token = ctx
        .map(|c| c.cancellation.child_token())
        .unwrap_or_else(CancellationToken::new);
    let _guard = token.clone().drop_guard();
    let mut scoped = cfg.clone();
    scoped.output.max_tool_output_tokens =
        Some(tool_output_token_budget(cfg).saturating_sub(128) / 3);
    let value = match kind {
        0 => {
            let graph = call(
                &super::project_overview::ProjectOverview,
                json!({"include_dependencies":true}),
                &scoped,
                session,
                ctx,
            )
            .await;
            let mut result = json!({"build_and_include_graph":report(graph),"scope":"Lexical manifest/include graph plus optional one-hop semantic edges; not an exhaustive compiler dependency graph."});
            if let Some(position) = args.get("symbol") {
                result["call_graph"]=report(call(&super::code_navigate::CodeNavigate,json!({"path":position["path"],"queries":[{"kind":"callers","line":position["line"],"column":position["column"]},{"kind":"callees","line":position["line"],"column":position["column"]}]}),&scoped,session,ctx).await);
            }
            result
        }
        1 => {
            let Some(symbol) = args["symbol"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512)
            else {
                return ToolResult::error("symbol required");
            };
            let semantic = if let Some(position) = args.get("position") {
                report(call(&super::code_navigate::CodeNavigate,json!({"path":position["path"],"queries":[{"kind":"definition","line":position["line"],"column":position["column"]},{"kind":"references","line":position["line"],"column":position["column"]}]}),&scoped,session,ctx).await)
            } else {
                Value::Null
            };
            if token.is_cancelled() {
                return ToolResult::error("Reference search cancelled");
            }
            let lexical=call(&super::grep::Grep,json!({"literals":[symbol],"path":args["path"].as_str().unwrap_or(""),"maxResults":100,"index_literals":true}),&scoped,session,ctx).await;
            json!({"semantic":semantic,"lexical":report(lexical),"scope":"Semantic references and lexical literal candidates are separate evidence. Neither is guaranteed exhaustive; lexical hits may not refer to the symbol."})
        }
        _ => {
            let log = call(
                &super::analyze_log::AnalyzeLog,
                json!({"path":args["path"],"correlate_source":true,"max_diagnostics":24}),
                &scoped,
                session,
                ctx,
            )
            .await;
            let mut result = json!({"log":report(log),"scope":"Text crash triage and optional binary metadata. No automatic load-address inference or binary dump decoding."});
            if args["format"] == "ips" || args["path"].as_str().is_some_and(|p| p.ends_with(".ips"))
            {
                if let Some(path) = args["path"].as_str() {
                    let path = path.to_owned();
                    let cfg = scoped.clone();
                    let parsed = tokio::task::spawn_blocking(move || {
                        super::ips_report::inspect(&cfg, &path)
                    })
                    .await;
                    result["ips"] = match parsed {
                        Ok(Ok(v)) => v,
                        Ok(Err(e)) => json!({"error":e}),
                        Err(e) => json!({"error":e.to_string()}),
                    };
                }
            }
            if let Some(binary) = args.get("binary") {
                result["binary"]=report(call(&super::analyze_binary::AnalyzeBinary,json!({"path":binary,"addresses":args.get("link_addresses").cloned().unwrap_or(json!([])),"limit":16}),&scoped,session,ctx).await);
            }
            result
        }
    };
    let mut result = ToolResult::text(value.to_string());
    enforce_tool_result_budget(&mut result, tool_output_token_budget(cfg));
    result
}
macro_rules! tool_impl {
    ($ty:ident,$name:literal,$kind:expr,$desc:literal,$schema:expr) => {
        #[async_trait]
        impl Tool for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> String {
                $desc.into()
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            async fn call(
                &self,
                args: Value,
                cfg: &AppConfig,
                session: &SessionState,
            ) -> ToolResult {
                run(args, cfg, session, None, $kind).await
            }
            async fn call_with_context(
                &self,
                args: Value,
                cfg: &AppConfig,
                session: &SessionState,
                ctx: &ToolRequestContext,
            ) -> ToolResult {
                run(args, cfg, session, Some(ctx), $kind).await
            }
        }
    };
}
tool_impl!(
    ProjectGraph,
    "project_graph",
    0,
    "Combine current manifest/include dependency hints with optional semantic one-hop caller/callee edges for an explicit source position.",
    json!({"type":"object","properties":{"symbol":{"type":"object","properties":{"path":{"type":"string"},"line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1}},"required":["path","line","column"]}}})
);
tool_impl!(
    FindReferences,
    "find_references",
    1,
    "Combine lexical symbol-name search and optional semantic definition/references. Reports them separately; no exhaustive reference guarantee.",
    json!({"type":"object","properties":{"symbol":{"type":"string"},"path":{"type":"string"},"position":{"type":"object","properties":{"path":{"type":"string"},"line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1}},"required":["path","line","column"]}},"required":["symbol"]})
);
tool_impl!(
    AnalyzeCrash,
    "analyze_crash",
    2,
    "Triage a text crash log, correlate scoped diagnostic source locations and optionally inspect an explicit binary at supplied link-time addresses. No automatic binary dump decoding.",
    json!({"type":"object","properties":{"path":{"type":"string"},"format":{"enum":["text","ips"],"description":"Structured macOS IPS JSON parsing; .ips extension also detected"},"binary":{"type":"string"},"link_addresses":{"type":"array","maxItems":32,"items":{"type":"integer","minimum":0}}},"required":["path"]})
);
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn composed_analyses_keep_evidence_separate() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        std::fs::write(root.path().join("a.c"), "int needle;").unwrap();
        std::fs::write(
            root.path().join("crash.log"),
            "Exception Type: EXC_BAD_ACCESS\n",
        )
        .unwrap();
        let session = SessionState::new();
        let r = FindReferences
            .call(json!({"symbol":"needle"}), &cfg, &session)
            .await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert!(v["semantic"].is_null());
        assert!(v["lexical"]["result"].as_str().unwrap().contains("a.c"));
        let r = AnalyzeCrash
            .call(json!({"path":"crash.log"}), &cfg, &session)
            .await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["log"]["result"]["first_candidate"]["kind"], "crash");
        let r = ProjectGraph.call(json!({}), &cfg, &session).await;
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert!(v["build_and_include_graph"]["result"]["include_graph"].is_object());
    }
}
