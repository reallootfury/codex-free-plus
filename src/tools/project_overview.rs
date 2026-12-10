//! Read-only, bounded project manifest inventory. Source of truth is the
//! current filesystem; remembered notes are explicitly separate historical context.
use crate::{
    exec_sessions::SessionState,
    ignore_rules::{IgnoreMatcher, build_ignore},
    output_budget::{enforce_tool_result_budget, tool_output_token_budget},
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};
use tokio_util::sync::CancellationToken;

pub struct ProjectOverview;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_VISITED: usize = 20_000;
const MAX_MANIFESTS: usize = 128;
const MAX_DEPTH: usize = 5;

fn read_manifest(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_MANIFEST_BYTES).then_some(text)
}
fn keys(object: Option<&Value>) -> Vec<String> {
    object
        .and_then(Value::as_object)
        .map(|o| o.keys().take(256).cloned().collect())
        .unwrap_or_default()
}
fn cargo_summary(text: &str) -> Value {
    let Ok(manifest) = toml::from_str::<toml::Value>(text) else {
        return json!({"parse_error":true});
    };
    let deps = |name: &str| {
        manifest
            .get(name)
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().take(256).cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let package = manifest.get("package");
    let members = manifest
        .get("workspace")
        .and_then(|v| v.get("members"))
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(toml::Value::as_str)
                .take(128)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({"name":package.and_then(|p|p.get("name")).and_then(toml::Value::as_str),"dependencies":deps("dependencies"),"dev_dependencies":deps("dev-dependencies"),"build_dependencies":deps("build-dependencies"),"workspace_members":members})
}
fn package_summary(text: &str) -> Value {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return json!({"parse_error":true});
    };
    json!({"name":v.get("name").and_then(Value::as_str),"scripts":keys(v.get("scripts")),"dependencies":keys(v.get("dependencies")),"dev_dependencies":keys(v.get("devDependencies"))})
}
fn cmake_summary(text: &str) -> Value {
    // This is a lexical hint, not an evaluated CMake build graph.
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex=PATTERN.get_or_init(||regex::Regex::new(r"(?im)^\s*(add_executable|add_library|find_package|add_subdirectory)\s*\(\s*([A-Za-z0-9_./:+-]+)").unwrap());
    let mut hints: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for cap in regex.captures_iter(text).take(256) {
        hints
            .entry(cap[1].to_ascii_lowercase())
            .or_default()
            .insert(cap[2].to_owned());
    }
    json!({"lexical_hints":hints})
}
fn kind(name: &str) -> Option<&'static str> {
    match name {
        "Cargo.toml" => Some("cargo"),
        "package.json" => Some("npm"),
        "CMakeLists.txt" => Some("cmake"),
        "CMakePresets.json" => Some("cmake-presets"),
        "Makefile" | "GNUmakefile" => Some("make"),
        "Package.swift" => Some("swift"),
        "pyproject.toml" | "requirements.txt" => Some("python"),
        "build.gradle" | "build.gradle.kts" | "settings.gradle" | "settings.gradle.kts" => {
            Some("gradle")
        }
        "compile_commands.json" => Some("compile-database"),
        "project.pbxproj" => Some("xcode"),
        "meson.build" => Some("meson"),
        "go.mod" => Some("go"),
        _ => None,
    }
}

struct Scan {
    visited: usize,
    truncated: bool,
    manifests: Vec<Value>,
    languages: BTreeMap<String, usize>,
    include_dependencies: bool,
    dependency_files: usize,
    dependency_edges: Vec<Value>,
    dependency_limited: bool,
}
fn include_edges(root: &Path, path: &Path, scan: &mut Scan) {
    const MAX_FILES: usize = 256;
    const MAX_EDGES: usize = 2048;
    if scan.dependency_files >= MAX_FILES || scan.dependency_edges.len() >= MAX_EDGES {
        scan.dependency_limited = true;
        return;
    }
    scan.dependency_files += 1;
    let Some(text) = read_manifest(path) else {
        scan.dependency_limited = true;
        return;
    };
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r#"^\s*#\s*(?:include|import)\s*(?:"([^"]+)"|<([^>]+)>)"#).unwrap()
    });
    let from = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    let canonical_root = root.canonicalize().ok();
    for (line, text) in text.lines().enumerate() {
        let Some(c) = re.captures(text) else { continue };
        if scan.dependency_edges.len() >= MAX_EDGES {
            scan.dependency_limited = true;
            break;
        }
        let quoted = c.get(1).is_some();
        let target = c.get(1).or_else(|| c.get(2)).unwrap().as_str();
        if target.len() > 512 {
            scan.dependency_limited = true;
            continue;
        }
        // Only report paths actually resolved inside the project. Compiler
        // include search flags and macros are deliberately not evaluated.
        let mut resolved = BTreeSet::new();
        if let Some(canonical_root) = &canonical_root {
            for base in [path.parent().unwrap_or(root), root] {
                let candidate = base.join(target);
                if let Ok(candidate) = candidate.canonicalize()
                    && candidate.is_file()
                    && let Ok(rel) = candidate.strip_prefix(canonical_root)
                {
                    resolved.insert(rel.to_string_lossy().into_owned());
                }
            }
        }
        scan.dependency_edges.push(json!({"from":from,"line":line+1,"include":target,"quoted":quoted,"project_candidates":resolved}));
    }
}
fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    matcher: &IgnoreMatcher,
    token: &CancellationToken,
    scan: &mut Scan,
) {
    if token.is_cancelled() {
        return;
    }
    if depth > MAX_DEPTH {
        scan.truncated = true;
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for item in entries.flatten() {
        if token.is_cancelled() {
            return;
        }
        if scan.visited >= MAX_VISITED || scan.manifests.len() >= MAX_MANIFESTS {
            scan.truncated = true;
            return;
        }
        scan.visited += 1;
        let path = item.path();
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(ty) = item.file_type() else { continue };
        if ty.is_dir() {
            if !matcher.should_prune(name, &path) {
                walk(root, &path, depth + 1, matcher, token, scan)
            }
            continue;
        }
        if !ty.is_file() || matcher.is_ignored(&path, false) {
            continue;
        }
        if scan.include_dependencies
            && path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
                matches!(
                    s,
                    "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "m" | "mm"
                )
            })
        {
            include_edges(root, &path, scan);
        }
        if let Some(ext) = path.extension().and_then(|s| s.to_str()).filter(|s| {
            matches!(
                *s,
                "rs" | "c"
                    | "h"
                    | "cpp"
                    | "cc"
                    | "hpp"
                    | "m"
                    | "mm"
                    | "swift"
                    | "py"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "java"
                    | "kt"
                    | "go"
                    | "sh"
            )
        }) {
            *scan.languages.entry(ext.to_owned()).or_default() += 1;
        }
        if let Some(kind) = kind(name) {
            let path_rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
            let summary = if matches!(kind, "cargo" | "npm" | "cmake") {
                match read_manifest(&path) {
                    Some(text) => match kind {
                        "cargo" => cargo_summary(&text),
                        "npm" => package_summary(&text),
                        _ => cmake_summary(&text),
                    },
                    None => json!({"skipped":"unreadable or over byte limit"}),
                }
            } else {
                Value::Null
            };
            scan.manifests
                .push(json!({"path":path_rel,"kind":kind,"summary":summary}));
        }
    }
}
async fn run(args: Value, config: &AppConfig, token: CancellationToken) -> ToolResult {
    let _guard = token.clone().drop_guard();
    let cfg = config.clone();
    let worker = token.clone();
    let compile_database=args.get("compile_database").and_then(Value::as_str).map(str::to_owned);
    let compile_file=args.get("compile_file").and_then(Value::as_str).map(str::to_owned);
    let compile_offset=args["compile_offset"].as_u64().unwrap_or(0).min(100000) as usize;
    let include_notes = args.get("include_notes").and_then(Value::as_bool) == Some(true);
    let pretty = args.get("pretty").and_then(Value::as_bool) == Some(true);
    let include_dependencies =
        args.get("include_dependencies").and_then(Value::as_bool) == Some(true);
    let permit = match config.scan_scheduler.acquire(1, &token).await {
        Ok(permit) => permit,
        Err(error) => return ToolResult::error(error),
    };
    let result=tokio::task::spawn_blocking(move||{
        let _permit=permit;
        // A targeted compiler-record request does not need a tree scan.
        if let Some(path)=compile_database{
            return match super::compile_database::inspect(&cfg,&path,compile_file.as_deref(),compile_offset,32){
                Ok(v)=>json!({"compilation_database":v}),
                Err(e)=>json!({"compilation_database":{"error":e}}),
            };
        }
        let mut scan=Scan{visited:0,truncated:false,manifests:Vec::new(),languages:BTreeMap::new(),include_dependencies,dependency_files:0,dependency_edges:Vec::new(),dependency_limited:false};
        let matcher=build_ignore(&cfg);
        walk(&cfg.work_dir,&cfg.work_dir,0,&matcher,&worker,&mut scan);
        scan.manifests.sort_by(|a,b|a["path"].as_str().cmp(&b["path"].as_str()));
        let profiles=cfg.inspection_profiles.iter().filter(|p|p.matches(&cfg.work_dir)).map(|p|p.name.as_str()).collect::<Vec<_>>();
        let mut value=json!({"source":"fresh bounded manifest inventory; CMake hints are lexical, not evaluated","visited_entries":scan.visited,"truncated":scan.truncated,"inspection_profiles":profiles,"source_extension_counts":scan.languages,"manifests":scan.manifests});
        if include_dependencies{
            scan.dependency_edges.sort_by(|a,b|a["from"].as_str().cmp(&b["from"].as_str()).then_with(||a["line"].as_u64().cmp(&b["line"].as_u64())));
            value["include_graph"]=json!({"files_examined":scan.dependency_files,"edges":scan.dependency_edges,"limited":scan.dependency_limited||scan.truncated,"scope":"Lexical C-family #include/#import; local candidates only, not compiler-resolved dependencies. Macros, conditionals and compiler search paths are not evaluated."});
        }
        if include_notes {
            let memory=crate::memory::load_memory(&cfg);
            value["historical_notes"]=json!(memory.notes);
        }
        value
    }).await;
    if token.is_cancelled() {
        return ToolResult::error("Overview cancelled");
    }
    match result {
        Ok(value) => {
            let truncated = value["truncated"] == true || value["include_graph"]["limited"] == true;
            let serialized = if pretty {
                serde_json::to_string_pretty(&value)
            } else {
                serde_json::to_string(&value)
            }
            .unwrap();
            let mut result = ToolResult::text(serialized).with_truncation(truncated);
            enforce_tool_result_budget(&mut result, tool_output_token_budget(config));
            result
        }
        Err(e) => ToolResult::error(e.to_string()),
    }
}
#[async_trait]
impl Tool for ProjectOverview {
    fn name(&self) -> &'static str {
        "project_overview"
    }
    fn description(&self) -> String {
        "Discover build manifests, dependency names, CMake target hints and source-language counts in a bounded fresh project scan. Optionally include persistent historical project notes separately. Does not execute builds or evaluate the full dependency graph.".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"include_notes":{"type":"boolean","description":"Include existing remembered notes as historical context (default false)"},"include_dependencies":{"type":"boolean","description":"Include bounded lexical C-family include/import graph and project-local candidate paths"},"compile_database":{"type":"string","description":"Inspect this explicit compile_commands.json instead of scanning the tree (max 4 MiB)"},"compile_file":{"type":"string","description":"Optional exact project-relative source path in compilation database"},"compile_offset":{"type":"integer","minimum":0},"pretty":{"type":"boolean","description":"Indented JSON (default compact)"}},"additionalProperties":false})
    }
    async fn call(&self, args: Value, config: &AppConfig, _: &SessionState) -> ToolResult {
        run(args, config, CancellationToken::new()).await
    }
    async fn call_with_context(
        &self,
        args: Value,
        config: &AppConfig,
        _: &SessionState,
        ctx: &ToolRequestContext,
    ) -> ToolResult {
        run(args, config, ctx.cancellation.child_token()).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn include_graph_reports_local_candidates_not_external_paths() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.h"), "").unwrap();
        std::fs::write(dir.path().join("local.h"), "").unwrap();
        std::fs::write(
            dir.path().join("main.c"),
            "#include \"local.h\"\n#include <stdio.h>\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path().join("secret.h"),
                dir.path().join("escape.h"),
            )
            .unwrap();
            std::fs::write(
                dir.path().join("main.c"),
                "#include \"local.h\"\n#include <stdio.h>\n#include \"escape.h\"\n",
            )
            .unwrap();
        }
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        let result = run(
            json!({"include_dependencies":true}),
            &cfg,
            CancellationToken::new(),
        )
        .await;
        let v: Value = serde_json::from_str(&result.joined_text()).unwrap();
        let edges = v["include_graph"]["edges"].as_array().unwrap();
        assert!(edges.iter().any(|e|e["include"]=="local.h"&&e["project_candidates"]==json!(["local.h"])));
        assert!(
            edges
                .iter()
                .any(|e| e["include"] == "stdio.h" && e["project_candidates"] == json!([]))
        );
        assert!(
            edges
                .iter()
                .filter(|e| e["include"] == "escape.h")
                .all(|e| e["project_candidates"] == json!([]))
        );
    }
    #[tokio::test]
    async fn manifest_inventory_is_fresh_and_ignores_generated_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, "[package]\nname='test'\n[dependencies]\nserde='1'\n").unwrap();
        std::fs::write(
            dir.path().join("CMakeLists.txt"),
            "add_executable(game main.cpp)\nfind_package(SDL2)\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        std::fs::write(
            dir.path().join("node_modules/package.json"),
            "{\"name\":\"ignored\"}",
        )
        .unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        let a = run(json!({}), &cfg, CancellationToken::new())
            .await
            .joined_text();
        assert!(
            a.contains("serde")
                && a.contains("game")
                && a.contains("SDL2")
                && !a.contains("node_modules"),
            "{a}"
        );
        std::fs::write(&path, "[package]\nname='test'\n[dependencies]\nregex='1'\n").unwrap();
        let b = run(json!({}), &cfg, CancellationToken::new())
            .await
            .joined_text();
        assert!(b.contains("regex") && !b.contains("serde"), "{b}");
    }
}
