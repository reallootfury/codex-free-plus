//! Bounded compilation database inspection. Commands are data, never executed.
use crate::types::AppConfig;
use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::{Value, json};
use std::{fmt, path::Path};
fn canonical_local(root: &Path, path: &Path) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    Some(relative.to_string_lossy().into_owned())
}
pub(super) fn inspect(
    cfg: &AppConfig,
    path: &str,
    filter: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value, String> {
    let bytes = super::project_context::read(cfg, path)?;
    // Resolve each recorded source and include path independently.
    // Resolve their common containment boundary once for this inspection.
    let root = cfg.work_dir.canonicalize().ok();
    let mut parser = serde_json::Deserializer::from_slice(&bytes);
    let result = parser.deserialize_seq(CompilationPage {
        root: root.as_deref(),
        filter,
        offset,
        limit,
    });
    result
        .and_then(|report| {
            parser.end()?;
            Ok(report)
        })
        .map_err(|e| format!("Invalid compilation database: {e}"))
}

struct CompilationPage<'a> {
    root: Option<&'a Path>,
    filter: Option<&'a str>,
    offset: usize,
    limit: usize,
}

impl<'de> Visitor<'de> for CompilationPage<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a sequence")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut rows: A) -> Result<Value, A::Error> {
        let Self {
            root,
            filter,
            offset,
            limit,
        } = self;
        let mut matches = 0usize;
        let mut entries = Vec::new();
        let mut outside = 0;
        let mut records = 0;
        // Keep only one decoded command and the requested page alive.
        // Read through the end for exact counts and normal JSON validation.
        while let Some(row) = rows.next_element::<Value>()? {
            records += 1;
            let (Some(directory), Some(file)) = (row["directory"].as_str(), row["file"].as_str())
            else {
                continue;
            };
            let base = Path::new(directory);
            if !base.is_absolute() {
                continue;
            }
            let Some((root, relative)) = root.and_then(|root| {
                let relative = canonical_local(root, &base.join(file))?;
                Some((root, relative))
            }) else {
                outside += 1;
                continue;
            };
            if filter.is_some_and(|f| f != relative) {
                continue;
            }
            matches += 1;
            if matches > offset && entries.len() < limit {
                entries.push(compile_entry(root, &row, base, relative));
            }
        }
        let next = offset.saturating_add(entries.len());
        Ok(
            json!({"entries":entries,"matching_records":matches,"database_records":records,"outside_or_missing_files":outside,"next_offset":if next<matches{Some(next)}else{None},"scope":"Recorded compilation flags only; command strings are POSIX-tokenized, not shell-expanded or executed. Macro values and arbitrary arguments are omitted. Include paths are not a complete compiler-evaluated dependency graph."}),
        )
    }
}

fn compile_entry(root: &Path, row: &Value, base: &Path, relative: String) -> Value {
    let recorded = row["arguments"].as_array();
    let command = if recorded.is_none() {
        row["command"].as_str().and_then(shlex::split)
    } else {
        None
    };
    // Validate the authoritative array before inspecting it. Borrow those
    // strings instead of copying fields that will never leave this function.
    let parsed = recorded.map_or(command.is_some(), |args| args.iter().all(Value::is_string));
    let stored = recorded.filter(|_| parsed).into_iter().flatten();
    let mut arguments = stored
        .filter_map(Value::as_str)
        .chain(command.iter().flatten().map(String::as_str));
    let compiler = arguments.next().and_then(|arg| Path::new(arg).file_name());
    let mut flags = Vec::new();
    let mut includes = Vec::new();
    let mut defines = 0;
    let mut limited = false;
    while let Some(arg) = arguments.next() {
        if arg.starts_with("-D") {
            defines += 1;
            if arg == "-D" {
                arguments.next();
            }
        } else if let Some(prefix) = ["-isystem", "-iquote", "-idirafter", "-I"]
            .into_iter()
            .find(|p| arg.starts_with(p))
        {
            let suffix = &arg[prefix.len()..];
            let value = if suffix.is_empty() {
                arguments.next()
            } else {
                Some(suffix)
            };
            if let Some(value) = value {
                if includes.len() < 64 && value.len() <= 1024 {
                    let candidate = base.join(value);
                    includes.push(json!({"kind":prefix,"path":value,"project_relative":canonical_local(root,&candidate)}));
                } else {
                    limited = true;
                }
            }
        } else if [
            "-std=",
            "-march=",
            "-mcpu=",
            "-mfpu=",
            "-mfloat-abi=",
            "--target=",
            "-mabi=",
            "-O",
        ]
        .iter()
        .any(|p| arg.starts_with(p))
            || matches!(arg, "-marm" | "-mthumb" | "-m32" | "-m64" | "-g")
        {
            if flags.len() < 64 && arg.len() <= 256 {
                flags.push(arg)
            } else {
                limited = true;
            }
        }
    }
    json!({"file":relative,"working_directory_project_relative":canonical_local(root,base),"compiler":compiler.map(|v|v.to_string_lossy()),"selected_flags":flags,"include_paths":includes,"define_count":defines,"arguments_parsed":parsed,"limited":limited})
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compile_flags_and_scope_are_preserved_without_execution() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        std::fs::write(root.path().join("a.c"), "int x;").unwrap();
        std::fs::create_dir(root.path().join("headers")).unwrap();
        let rows = json!([{"directory":root.path(),"file":"a.c","arguments":["arm-vita-eabi-gcc","-mfloat-abi=hard","-mcpu=cortex-a9","-I","headers","-DSECRET=value","-c","a.c"]},{"directory":root.path(),"file":"../not-in-project.c","command":"cc -c ../not-in-project.c"}]);
        std::fs::write(root.path().join("compile_commands.json"), rows.to_string()).unwrap();
        let v = inspect(&cfg, "compile_commands.json", Some("a.c"), 0, 16).unwrap();
        assert_eq!(v["matching_records"], 1);
        assert_eq!(
            v["entries"][0]["selected_flags"],
            json!(["-mfloat-abi=hard", "-mcpu=cortex-a9"])
        );
        assert_eq!(
            v["entries"][0]["include_paths"][0]["project_relative"],
            "headers"
        );
        assert!(!v.to_string().contains("SECRET"));
        assert!(crate::safe_path::resolve_safe_path("../outside", &cfg.work_dir, false).is_err());
    }

    #[test]
    fn compile_database_reads_past_page_and_rejects_trailing_json() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let database = root.path().join("compile_commands.json");
        for name in ["a.c", "b.c"] {
            std::fs::write(root.path().join(name), "int x;").unwrap();
        }
        let rows = json!([
            {"directory":root.path(),"file":"a.c","arguments":["cc","-O0"]},
            null,
            {"directory":root.path(),"file":"b.c","command":"cc -O2 -c b.c"},
            {"directory":root.path(),"file":"missing.c","arguments":["cc"]},
        ]);
        std::fs::write(&database, rows.to_string()).unwrap();
        let report = inspect(&cfg, "compile_commands.json", None, 0, 1).unwrap();
        assert_eq!(report["entries"][0]["file"], "a.c");
        assert_eq!(report["entries"].as_array().unwrap().len(), 1);
        assert_eq!(report["matching_records"], 2);
        assert_eq!(report["database_records"], 4);
        assert_eq!(report["outside_or_missing_files"], 1);
        assert_eq!(report["next_offset"], 1);

        let malformed = format!("{rows}\nfalse");
        let expected = serde_json::from_str::<Vec<Value>>(&malformed).unwrap_err();
        std::fs::write(&database, malformed).unwrap();
        assert_eq!(
            inspect(&cfg, "compile_commands.json", None, 0, 1).unwrap_err(),
            format!("Invalid compilation database: {expected}"),
        );
    }
}
