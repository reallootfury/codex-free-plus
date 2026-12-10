//! Explicit build/test recipes. No build is inferred or executed by inspection.
use crate::{
    exec_sessions::SessionState,
    safe_path::resolve_safe_path,
    tool::{Tool, ToolRequestContext},
    types::{AppConfig, ToolResult},
};
use async_trait::async_trait;
use serde_json::{Value, json};
pub struct BuildProject;
pub struct TestProject;
// Discovery is advisory: do not execute a discovered binary or change PATH.
// Absolute PATH directories only; no project-relative executable discovery.
fn installed_wrapper(name: &str) -> bool {
    let Some(path)=std::env::var_os("PATH") else{return false};
    std::env::split_paths(&path).filter(|p|p.is_absolute()).any(|dir|{
        let candidate=dir.join(if cfg!(windows){format!("{name}.exe")}else{name.to_owned()});
        let Ok(meta)=std::fs::metadata(candidate) else{return false};
        if !meta.is_file(){return false;}
        #[cfg(unix)]
        {use std::os::unix::fs::PermissionsExt; meta.permissions().mode()&0o111!=0}
        #[cfg(not(unix))]
        {true}
    })
}

fn choose_wrapper(system:&str, test:bool, existing:&[&str], cfg:&AppConfig, installed:impl Fn(&str)->bool)->Result<&'static str,String>{
    let candidates:&[&str]=match (system,test){("cargo",_)=>&["sccache"],("cmake",false)=>&["ccache","sccache"],_=>return Err("Automatic compiler cache supports Cargo or configured CMake builds".into())};
    for &name in candidates {
        if existing.iter().all(|v|v.is_empty()||*v==name) && installed(name) && crate::exec_policy::assert_exec_allowed(name,cfg).is_ok(){return Ok(name);}
    }
    Err("No installed, allowlisted compiler cache compatible with the existing configuration; specify a wrapper explicitly or omit compiler_cache".into())
}
fn automatic_plan(args:&Value,cfg:&AppConfig,test:bool,root:&std::path::Path,system:&str,installed:impl Fn(&str)->bool)->Result<Value,String>{
    if args["execute"]==true{return Err("Automatic cache discovery is plan-only; execute with the explicit returned compiler_cache and reuse_configured_cache to keep workflow identity stable".into());}
    let cache_text=if system=="cmake"&&!test {
        let mut scoped=cfg.clone();scoped.work_dir=root.to_path_buf();
        Some(String::from_utf8(super::project_context::read(&scoped,"build/CMakeCache.txt")?).map_err(|_|"CMake cache is not UTF-8")?)
    }else{None};
    let existing:Vec<_>=cache_text.as_deref().into_iter().flat_map(str::lines)
        .filter(|line|line.starts_with("CMAKE_C_COMPILER_LAUNCHER:")||line.starts_with("CMAKE_CXX_COMPILER_LAUNCHER:"))
        .filter_map(|line|line.split_once('=').map(|(_,v)|v)).collect();
    let selected=choose_wrapper(system,test,&existing,cfg,installed)?;
    let mut resolved=args.clone();resolved["compiler_cache"]=json!(selected);
    let mut result=plan(&resolved,cfg,test)?;
    // Automatically recommend skipping the configure subprocess only if
    // the same strict source-root/launcher verification already used for
    // explicit reuse succeeds. Never change an explicit caller decision.
    if system=="cmake"&&!test&&args.get("reuse_configured_cache").is_none(){
        resolved["reuse_configured_cache"]=json!(true);
        if let Ok(reused)=plan(&resolved,cfg,test){result=reused;}
    }
    result["cache_discovery"]=json!("Installed allowlisted wrapper selected from server PATH. Matching CMake configuration can be reused automatically in the plan. Execute with the returned explicit compiler_cache and reuse_configured_cache; shell environment or target-level overrides may differ.");
    Ok(result)
}
fn selectors(args:&Value,key:&str)->Result<Vec<String>,String>{
    let Some(value)=args.get(key) else{return Ok(Vec::new())};
    let values=value.as_array().filter(|a|!a.is_empty()&&a.len()<=16)
        .ok_or_else(||format!("{key} must contain 1..16 explicit names"))?;
    values.iter().map(|v|v.as_str().filter(|s|!s.is_empty()&&s.len()<=120
        && s.as_bytes()[0].is_ascii_alphanumeric()
        &&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-'|b'.'|b':')))
        .map(str::to_owned).ok_or_else(||format!("Invalid {key} selector"))).collect()
}
fn plan(args: &Value, cfg: &AppConfig, test: bool) -> Result<Value, String> {
    let cwd = args["workdir"].as_str().unwrap_or("");
    let root = resolve_safe_path(cwd, &cfg.work_dir, true)?;
    if !root.is_dir() {
        return Err("Project directory does not exist".into());
    }
    let system = args["system"]
        .as_str()
        .ok_or("Explicit build system required")?;
    if args["compiler_cache"]=="auto" {
        return automatic_plan(args,cfg,test,&root,system,installed_wrapper);
    }
    let compiler_cache=match args.get("compiler_cache"){
        None=>None,
        Some(value)=>{
            let cache=value.as_str().filter(|s|matches!(*s,"ccache"|"sccache"))
                .ok_or("compiler_cache must be ccache or sccache")?;
            if !(system=="cargo"&&cache=="sccache" || system=="cmake"&&!test){
                return Err("Compiler caching supports Cargo with sccache or CMake builds with ccache/sccache".into());
            }
            crate::exec_policy::assert_exec_allowed(cache,cfg).map_err(|e|e.to_string())?;
            Some(cache)
        }
    };
    let reuse_cache=match args.get("reuse_configured_cache"){
        None=>false,
        Some(value)=>value.as_bool().ok_or("reuse_configured_cache must be a boolean")?,
    };
    if reuse_cache && (system!="cmake" || test || compiler_cache.is_none()) {
        return Err("reuse_configured_cache requires an explicit CMake build compiler_cache".into());
    }
    let marker = |name: &str| root.join(name).is_file();
    let packages=selectors(args,"packages")?;
    let targets=selectors(args,"targets")?;
    let test_filter=match args.get("test_filter"){
        None=>None,
        Some(v)=>Some(v.as_str().filter(|s|!s.is_empty()&&s.len()<=256
            &&s.as_bytes()[0].is_ascii_alphanumeric()
            &&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-'|b':')))
            .ok_or("Invalid literal test_filter")?),
    };
    if (!packages.is_empty() && system!="cargo")
        || (!targets.is_empty() && !(system=="ninja" || (system=="cmake" && !test)))
        || (test_filter.is_some() && !(test && system=="cargo")){
        return Err("Unsupported selector for this build/test system".into());
    }
    let targeted=!packages.is_empty()||!targets.is_empty()||test_filter.is_some();
    let mut cmd=match system{
        "cargo" if marker("Cargo.toml")=>if test{"cargo test --locked"}else{"cargo build --locked"},
        "cmake" if marker("CMakeLists.txt")&&marker("build/CMakeCache.txt")=>if test{"ctest --test-dir build --output-on-failure"}else{"cmake --build build"},
        "ninja" if marker("build/build.ninja")=>if test{"ninja -C build test"}else{"ninja -C build"},
        "swift" if marker("Package.swift")=>if test{"swift test"}else{"swift build"},
        "gradle" if ["build.gradle","build.gradle.kts","settings.gradle","settings.gradle.kts"].iter().any(|m|marker(m))=>if test{"gradle test"}else{"gradle assemble"},
        "make" if marker("Makefile")||marker("GNUmakefile")=>if test{"make test"}else{"make"},
        "xcode"=>{
            let scheme=args["scheme"].as_str().filter(|s|!s.is_empty()&&s.len()<=120&&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-'|b'.'))).ok_or("Xcode requires a simple explicit scheme name")?;
            let project=args["project"].as_str().filter(|s|s.len()<=240&&!s.starts_with('-')&&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-'|b'.'|b'/'))).ok_or("Xcode requires an explicit project/workspace path without spaces")?;
            let path=resolve_safe_path(project,&root,false)?;
            let flag=if project.ends_with(".xcodeproj"){"-project"}else if project.ends_with(".xcworkspace"){"-workspace"}else{return Err("Expected .xcodeproj or .xcworkspace".into())};
            if !path.is_dir(){return Err("Xcode project/workspace not found".into())}
            return Ok(json!({"system":system,"steps":[{"cmd":format!("xcodebuild {flag} {project} -scheme {scheme} {}",if test{"test"}else{"build"}),"workdir":cwd,"label":if test{"test"}else{"build"}}],"scope":"Explicit recipe; inspect scheme and target settings before execution."}))
        },
        _=>return Err("Build marker or configured build directory missing, or unsupported build system. Use an explicit run_workflow for custom configurations.".into()),
    }.to_owned();
    for package in packages {cmd.push_str(" --package ");cmd.push_str(&package);}
    if !targets.is_empty(){
        if system=="cmake"{cmd.push_str(" --target");}
        if system=="ninja"&&test{cmd="ninja -C build".into();}
        for target in targets{cmd.push(' ');cmd.push_str(&target);}
    }
    if let Some(filter)=test_filter{cmd.push(' ');cmd.push_str(filter);}
    let mut steps=Vec::new();
    if let Some(cache)=compiler_cache {
        if system=="cargo" {
            // Fixed TOML literal inside a double-quoted shell argument.
            // Does not modify Cargo configuration or require env syntax.
            cmd=cmd.replacen("cargo ","cargo --config \"build.rustc-wrapper='sccache'\" ",1);
        }else{
            // Only reconfigure an already configured, supported CMake tree.
            // The normal CMake configure command owns its generated files.
            let mut scoped=cfg.clone();
            scoped.work_dir=root.clone();
            let bytes=super::project_context::read(&scoped,"build/CMakeCache.txt")?;
            let text=std::str::from_utf8(&bytes).map_err(|_|"CMake cache is not UTF-8")?;
            let generator=text.lines().find_map(|l|l.strip_prefix("CMAKE_GENERATOR:INTERNAL="))
                .ok_or("CMake generator missing")?;
            if !(generator=="Ninja"||generator=="Ninja Multi-Config"||generator.ends_with("Makefiles")){
                return Err("Compiler launcher requires a Ninja or Makefiles generator".into());
            }
            let home=text.lines().find_map(|l|l.strip_prefix("CMAKE_HOME_DIRECTORY:INTERNAL="));
            if let Some(home)=home{
                let source = std::path::Path::new(home).canonicalize().map_err(|_|"Cannot resolve CMake cache source directory")?;
                let expected = root.canonicalize().map_err(|_|"Cannot resolve project source directory")?;
                if source!=expected{
                    return Err("CMake cache belongs to a different source directory".into());
                }
            }
            let mut c_launcher=false;
            let mut cxx_launcher=false;
            for line in text.lines(){
                if (line.starts_with("CMAKE_C_COMPILER_LAUNCHER:")||line.starts_with("CMAKE_CXX_COMPILER_LAUNCHER:"))
                    && let Some((_,existing))=line.split_once('=') {
                    if !existing.is_empty()&&existing!=cache{
                        return Err("Existing compiler launcher differs; use explicit custom workflow to change it".into());
                    }
                    if line.starts_with("CMAKE_C_COMPILER_LAUNCHER:"){c_launcher=existing==cache;}
                    else {cxx_launcher=existing==cache;}
                }
            }
            // A matching, already configured tree needs no extra configure
            // subprocess. The build system remains responsible for normal
            // regeneration and dependency invalidation.
            if reuse_cache {
                if !(home.is_some() && c_launcher && cxx_launcher) {
                    return Err("Compiler cache is not already configured for this source tree; omit reuse_configured_cache to configure it".into());
                }
            } else {
                steps.push(json!({"cmd":format!("cmake -S . -B build -DCMAKE_C_COMPILER_LAUNCHER={cache} -DCMAKE_CXX_COMPILER_LAUNCHER={cache}"),"workdir":cwd,"label":"configure compiler cache"}));
            }
        }
    }
    steps.push(json!({"cmd":cmd,"workdir":cwd,"label":if test{"test"}else{"build"}}));
    if let Some(cache)=compiler_cache{
        return Ok(json!({"system":system,"steps":steps,"targeted":targeted,"compiler_cache":cache,"reuse_configured_cache":reuse_cache,
            "scope":"Explicit compiler cache recipe; requires an installed, allowlisted wrapper. CMake configuration persists in the selected build directory. Existing cache settings may use remote storage. Full build/test defaults otherwise unchanged."}));
    }
    Ok(
        json!({"system":system,"steps":steps,"targeted":targeted,"scope":if targeted{"Explicit selected targets/packages/tests; not full release verification. Build system handles its own dependencies."}else{"Fixed full/default recipe; use run_workflow for custom toolchains and flags."}}),
    )
}
async fn run(
    args: Value,
    cfg: &AppConfig,
    session: &SessionState,
    ctx: Option<&ToolRequestContext>,
    test: bool,
) -> ToolResult {
    let mut plan = match plan(&args, cfg, test) {
        Ok(p) => p,
        Err(e) => return ToolResult::error(e),
    };
    if let Some(paths)=args.get("changed_paths"){
        if args["execute"]==true{return ToolResult::error("changed_paths is advisory plan-only; explicitly select targets/packages before execution");}
        for (field,action) in [("impact","affected"),("compiler_impact","compiler_affected")] {
            let input=json!({"action":action,"paths":paths,"limit":64});
            let result=if let Some(c)=ctx {
                super::repository_index::RepositoryIndex.call_with_context(input,cfg,session,c).await
            }else{
                super::repository_index::RepositoryIndex.call(input,cfg,session).await
            };
            let text=result.joined_text();
            plan[field]=if result.is_error{json!({"error":text,"complete":false})}
                else{serde_json::from_str(&text).unwrap_or_else(|_|json!({"error":"Invalid impact response","complete":false}))};
        }
    }
    if args["execute"] != true {
        return ToolResult::text(plan.to_string());
    }
    let Some(key) = args["workflow_key"].as_str() else {
        return ToolResult::error("Execution requires a unique workflow_key");
    };
    plan["workflow_key"] = json!(key);
    plan["yield_time_ms"] = args["yield_time_ms"].clone();
    if let Some(ctx) = ctx {
        super::run_workflow::RunWorkflow
            .call_with_context(plan, cfg, session, ctx)
            .await
    } else {
        super::run_workflow::RunWorkflow
            .call(plan, cfg, session)
            .await
    }
}
macro_rules! impl_build{($type:ident,$name:literal,$test:expr)=>{
#[async_trait]
impl Tool for $type{
    fn name(&self)->&'static str{$name}
    fn description(&self)->String{"Inspect an explicit Cargo, CMake, Ninja, SwiftPM, Gradle, Make or Xcode build/test recipe. Optional explicit Cargo packages/test filter or CMake/Ninja targets. Optional compiler_cache enables an allowlisted compiler wrapper for Cargo or configured CMake builds. changed_paths adds lexical and compiler dependency impact hints in plan-only mode. execute=true with a workflow_key uses the normal authorized recoverable workflow. No inferred test omission or dependency installation.".into()}
    fn input_schema(&self)->Value{json!({"type":"object","properties":{"system":{"enum":["cargo","cmake","ninja","swift","gradle","make","xcode"]},"compiler_cache":{"enum":["ccache","sccache","auto"],"description":"Explicit compiler cache; Cargo requires sccache, configured CMake builds support either. Requires installed allowlisted wrapper. auto is plan-only discovery; execute with the returned explicit wrapper."},"reuse_configured_cache":{"type":"boolean","description":"Opt in to skipping the redundant configure command only if both CMake launchers and the source root already match. Otherwise refuse; default false."},"workdir":{"type":"string"},"scheme":{"type":"string"},"project":{"type":"string"},"packages":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"string"}},"targets":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"string"}},"test_filter":{"type":"string"},"changed_paths":{"type":"array","minItems":1,"maxItems":128,"items":{"type":"string"},"description":"Plan-only changed paths relative to bound project root, for lexical impact hints"},"execute":{"type":"boolean"},"workflow_key":{"type":"string","pattern":"^[0-9a-f]{32}$"},"yield_time_ms":{"type":"integer","minimum":250,"maximum":5000}},"required":["system"]})}
    fn may_modify_project(&self)->bool{true}
    fn uses_exec_session_state(&self)->bool{true}
    async fn call(&self,args:Value,cfg:&AppConfig,session:&SessionState)->ToolResult{run(args,cfg,session,None,$test).await}
    async fn call_with_context(&self,args:Value,cfg:&AppConfig,session:&SessionState,ctx:&ToolRequestContext)->ToolResult{run(args,cfg,session,Some(ctx),$test).await}
}
}}
impl_build!(BuildProject, "build_project", false);
impl_build!(TestProject, "test_project", true);
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_cache_plan_reuses_verified_tree_and_respects_explicit_override(){
        let root=tempfile::tempdir().unwrap();let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.allowed_commands.extend(["cmake","ccache"].map(str::to_owned));
        std::fs::create_dir(root.path().join("build")).unwrap();
        std::fs::write(root.path().join("CMakeLists.txt"),"cmake_minimum_required(VERSION 3.20)").unwrap();
        let path=root.path().join("build/CMakeCache.txt");
        let prefix=format!("CMAKE_GENERATOR:INTERNAL=Ninja\nCMAKE_HOME_DIRECTORY:INTERNAL={}\n",root.path().canonicalize().unwrap().display());
        let complete=format!("{prefix}CMAKE_C_COMPILER_LAUNCHER:STRING=ccache\nCMAKE_CXX_COMPILER_LAUNCHER:STRING=ccache\n");
        std::fs::write(&path,&complete).unwrap();
        let mut args=json!({"system":"cmake","compiler_cache":"auto"});
        let auto=|args:&Value|automatic_plan(args,&cfg,false,root.path(),"cmake",|name|name=="ccache");
        let result=auto(&args).unwrap();assert_eq!(result["reuse_configured_cache"],true);assert_eq!(result["steps"].as_array().unwrap().len(),1);
        args["reuse_configured_cache"]=json!(false);assert_eq!(auto(&args).unwrap()["steps"].as_array().unwrap().len(),2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(),complete);
        args.as_object_mut().unwrap().remove("reuse_configured_cache");
        std::fs::write(&path,format!("{prefix}CMAKE_C_COMPILER_LAUNCHER:STRING=ccache\n")).unwrap();
        assert_eq!(auto(&args).unwrap()["steps"].as_array().unwrap().len(),2);
        args["execute"]=json!(true);assert!(auto(&args).is_err());
    }
    #[test]
    fn automatic_cache_selection_respects_existing_wrappers_and_policy(){
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.allowed_commands.extend(["ccache","sccache"].map(str::to_owned));
        assert_eq!(choose_wrapper("cmake",false,&[],&cfg,|_|true).unwrap(),"ccache");
        assert_eq!(choose_wrapper("cmake",false,&["sccache",""],&cfg,|_|true).unwrap(),"sccache");
        assert_eq!(choose_wrapper("cargo",true,&[],&cfg,|_|true).unwrap(),"sccache");
        assert!(choose_wrapper("cmake",false,&["ccache","sccache"],&cfg,|_|true).is_err());
        assert!(choose_wrapper("cmake",false,&[],&cfg,|_|false).is_err());
        cfg.allowed_commands.retain(|c|c!="ccache"&&c!="sccache");
        assert!(choose_wrapper("cargo",false,&[],&cfg,|_|true).is_err());
        assert!(plan(&json!({"system":"cmake","compiler_cache":"auto","execute":true}),&cfg,false).is_err());
    }
    #[test]
    fn configured_cache_reuse_is_explicit_and_stable() {
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.allowed_commands.extend(["cmake","ccache"].map(str::to_owned));
        std::fs::create_dir(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join("CMakeLists.txt"),"").unwrap();
        let cache=dir.path().join("build/CMakeCache.txt");
        let args=json!({"system":"cmake","compiler_cache":"ccache","reuse_configured_cache":true});
        let prefix=format!("CMAKE_GENERATOR:INTERNAL=Ninja\nCMAKE_HOME_DIRECTORY:INTERNAL={}\n",dir.path().display());
        std::fs::write(&cache,&prefix).unwrap();
        assert!(plan(&args,&cfg,false).is_err());
        let contents=format!("{prefix}CMAKE_C_COMPILER_LAUNCHER:STRING=ccache\nCMAKE_CXX_COMPILER_LAUNCHER:STRING=ccache\n");
        std::fs::write(&cache,&contents).unwrap();
        let first=plan(&args,&cfg,false).unwrap();
        assert_eq!(first["steps"].as_array().unwrap().len(),1);
        assert_eq!(first["steps"][0]["cmd"],"cmake --build build");
        assert_eq!(first,plan(&args,&cfg,false).unwrap());
        assert_eq!(std::fs::read_to_string(&cache).unwrap(),contents);
        assert_eq!(plan(&json!({"system":"cmake","compiler_cache":"ccache"}),&cfg,false).unwrap()["steps"].as_array().unwrap().len(),2);
        assert!(plan(&json!({"system":"cmake","reuse_configured_cache":true}),&cfg,false).is_err());
        std::fs::write(&cache,contents.replace("CMAKE_CXX_COMPILER_LAUNCHER:STRING=ccache","CMAKE_CXX_COMPILER_LAUNCHER:STRING=sccache")).unwrap();
        assert!(plan(&args,&cfg,false).is_err());
    }
    #[test]
    fn compiler_cache_is_explicit_and_preserves_default_build() {
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.allowed_commands.extend(["cargo","cmake","ccache","sccache"].map(str::to_owned));
        std::fs::write(dir.path().join("Cargo.toml"),"").unwrap();
        let p=plan(&json!({"system":"cargo","compiler_cache":"sccache","packages":["core"]}),&cfg,false).unwrap();
        assert_eq!(p["steps"][0]["cmd"],"cargo --config \"build.rustc-wrapper='sccache'\" build --locked --package core");
        assert!(plan(&json!({"system":"cargo","compiler_cache":"ccache"}),&cfg,false).is_err());
        assert!(plan(&json!({"system":"cargo","compiler_cache":"sccache; echo bad"}),&cfg,false).is_err());
        std::fs::create_dir(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join("CMakeLists.txt"),"").unwrap();
        std::fs::write(dir.path().join("build/CMakeCache.txt"),"CMAKE_GENERATOR:INTERNAL=Unix Makefiles\n").unwrap();
        let p=plan(&json!({"system":"cmake","compiler_cache":"ccache","targets":["app"]}),&cfg,false).unwrap();
        assert_eq!(p["steps"][0]["cmd"],"cmake -S . -B build -DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache");
        assert_eq!(p["steps"][1]["cmd"],"cmake --build build --target app");
        assert!(plan(&json!({"system":"cmake","compiler_cache":"ccache"}),&cfg,true).is_err());
        assert_eq!(plan(&json!({"system":"cmake"}),&cfg,false).unwrap()["steps"][0]["cmd"],"cmake --build build");
        cfg.allowed_commands.retain(|c|c!="ccache");
        assert!(plan(&json!({"system":"cmake","compiler_cache":"ccache"}),&cfg,false).is_err());
    }
    #[tokio::test]
    async fn changed_paths_are_advisory_and_never_execute() {
        let dir=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(dir.path().to_path_buf());
        cfg.memory.dir=Some(dir.path().join("state").to_string_lossy().into_owned());
        cfg.performance.repository_index=true;
        std::fs::write(dir.path().join("Cargo.toml"),"").unwrap();
        std::fs::write(dir.path().join("a.h"),"int a;").unwrap();
        std::fs::write(dir.path().join("main.c"),"#include \"a.h\"").unwrap();
        let session=SessionState::new();
        let refresh=super::super::repository_index::RepositoryIndex.call(json!({"action":"refresh","paths":["a.h","main.c"]}),&cfg,&session).await;
        assert!(!refresh.is_error,"{}",refresh.joined_text());
        let result=BuildProject.call(json!({"system":"cargo","changed_paths":["a.h"]}),&cfg,&session).await;
        let result:Value=serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(result["impact"]["affected"],json!(["main.c"]));
        assert_eq!(result["impact"]["complete"],false);
        assert_eq!(result["compiler_impact"]["imported_translation_units"],0);
        std::fs::write(dir.path().join("main.d"),"main.o: main.c a.h\n").unwrap();
        let imported=super::super::repository_index::RepositoryIndex.call(json!({"action":"import_compiler_deps","path":"main.c","depfile":"main.d","workdir":""}),&cfg,&session).await;
        assert!(!imported.is_error,"{}",imported.joined_text());
        let result=BuildProject.call(json!({"system":"cargo","changed_paths":["a.h"]}),&cfg,&session).await;
        let result:Value=serde_json::from_str(&result.joined_text()).unwrap();
        assert_eq!(result["compiler_impact"]["affected"],json!(["main.c"]));
        assert_eq!(result["compiler_impact"]["complete"],false);
        assert_eq!(result["steps"][0]["cmd"],"cargo build --locked");
        let refused=BuildProject.call(json!({"system":"cargo","changed_paths":["a.h"],"execute":true}),&cfg,&session).await;
        assert!(refused.is_error);
        assert!(refused.joined_text().contains("plan-only"));
    }
    #[test]
    fn explicit_incremental_selectors_preserve_full_default_and_reject_shell_syntax() {
        let dir=tempfile::tempdir().unwrap();
        let cfg=crate::config::default_config(dir.path().to_path_buf());
        std::fs::write(dir.path().join("Cargo.toml"),"").unwrap();
        assert_eq!(plan(&json!({"system":"cargo","packages":["core-lib","frontend"]}),&cfg,false).unwrap()["steps"][0]["cmd"],
            "cargo build --locked --package core-lib --package frontend");
        assert_eq!(plan(&json!({"system":"cargo","packages":["core-lib"],"test_filter":"tools::grep"}),&cfg,true).unwrap()["steps"][0]["cmd"],
            "cargo test --locked --package core-lib tools::grep");
        assert!(plan(&json!({"system":"cargo","packages":["foo;echo"]}),&cfg,false).is_err());
        assert!(plan(&json!({"system":"cargo","packages":["--workspace"]}),&cfg,false).is_err());
        assert!(plan(&json!({"system":"cargo","test_filter":"foo"}),&cfg,false).is_err());
        std::fs::create_dir(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join("CMakeLists.txt"),"").unwrap();
        std::fs::write(dir.path().join("build/CMakeCache.txt"),"").unwrap();
        assert_eq!(plan(&json!({"system":"cmake","targets":["app","unit_tests"]}),&cfg,false).unwrap()["steps"][0]["cmd"],
            "cmake --build build --target app unit_tests");
        assert!(plan(&json!({"system":"cmake","targets":["app"]}),&cfg,true).is_err());
        assert_eq!(plan(&json!({"system":"cargo"}),&cfg,true).unwrap()["steps"][0]["cmd"],"cargo test --locked");
    }
    #[test]
    fn recipes_are_explicit_and_require_markers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(dir.path().to_path_buf());
        assert!(plan(&json!({"system":"cargo"}), &cfg, false).is_err());
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(
            plan(&json!({"system":"cargo"}), &cfg, false).unwrap()["steps"][0]["cmd"],
            "cargo build --locked"
        );
        assert_eq!(
            plan(&json!({"system":"cargo"}), &cfg, true).unwrap()["steps"][0]["cmd"],
            "cargo test --locked"
        );
        std::fs::write(dir.path().join("CMakeLists.txt"), "").unwrap();
        assert!(plan(&json!({"system":"cmake"}), &cfg, false).is_err());
        assert!(
            plan(
                &json!({"system":"xcode","scheme":"foo;bar","project":"a.xcodeproj"}),
                &cfg,
                false
            )
            .is_err()
        );
    }
}
