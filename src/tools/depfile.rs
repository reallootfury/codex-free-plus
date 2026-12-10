//! Conservative parser for GCC/Clang Make-style dependency files.
//! Input is data, never evaluated as Make or shell syntax.
use crate::{
    safe_path::resolve_safe_path,
    types::AppConfig,
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const MAX_BYTES: usize = 512 * 1024;
const MAX_DEPS: usize = 4096;

fn parse(text: &str) -> Result<Vec<String>, String> {
    if text.len() > MAX_BYTES || text.contains('\0') {
        return Err("Invalid or oversized depfile".into());
    }
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut primary = None;
    for line in joined.lines().filter(|l| !l.trim().is_empty()) {
        let mut chars = line.chars().peekable();
        let mut lhs = Vec::new();
        let mut rhs = Vec::new();
        let mut token = String::new();
        let mut separator = false;
        let push = |token: &mut String, side: &mut Vec<String>| {
            if !token.is_empty() {
                side.push(std::mem::take(token));
            }
        };
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some(c @ (' ' | '\t' | '#' | ':' | '\\')) => token.push(c),
                    _ => return Err("Unsupported depfile escape".into()),
                },
                '$' => {
                    if chars.next() != Some('$') {
                        return Err("Make variable expansion is unsupported".into());
                    }
                    token.push('$');
                }
                ':' => {
                    if separator {
                        return Err("Unexpected colon (use Make-style non-drive paths)".into());
                    }
                    push(&mut token, &mut lhs);
                    separator = true;
                }
                ' ' | '\t' => push(&mut token, if separator { &mut rhs } else { &mut lhs }),
                '#' | ';' | '|' | '\r' => return Err("Unsupported Make syntax in depfile".into()),
                c => token.push(c),
            }
            if token.len() > 1024 || lhs.len() + rhs.len() > MAX_DEPS + 16 {
                return Err("Depfile path or dependency count exceeds limit".into());
            }
        }
        push(&mut token, if separator { &mut rhs } else { &mut lhs });
        if !separator || lhs.is_empty() {
            return Err("Expected Make-style dependency rule".into());
        }
        if !rhs.is_empty() {
            if primary.is_some() || rhs.len() > MAX_DEPS {
                return Err(
                    "Expected one translation-unit rule, at most 4096 prerequisites".into(),
                );
            }
            primary = Some(rhs);
        } else if primary.is_none() {
            return Err("Expected primary rule before optional phony rules".into());
        }
    }
    primary.ok_or_else(|| "No dependency rule found".into())
}

fn canonical_relative(root: &Path, path: &Path) -> Option<String> {
    if !path.starts_with(root) {
        return None;
    }
    // Resolve symlinks before interpreting parent components, as the
    // compiler's filesystem lookup does. Check the resulting scope before
    // inspecting the target or opening any file.
    let actual = path.canonicalize().ok()?;
    let name = actual.strip_prefix(root).ok()?.to_str()?;
    if name.is_empty() || name.len() > 1024 || !actual.is_file() {
        return None;
    }
    #[cfg(windows)]
    return Some(name.replace('\\', "/"));
    #[cfg(not(windows))]
    Some(name.to_owned())
}

pub(super) fn snapshot(cfg: &AppConfig, name: &str) -> Result<(String, Vec<u8>), String> {
    let root = cfg.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let path = resolve_safe_path(name, &cfg.work_dir, false)?;
    let canonical = canonical_relative(&root, &path.canonicalize().map_err(|e| e.to_string())?)
        .ok_or("Expected local regular depfile")?;
    let bytes = super::project_context::read(cfg, &canonical)?;
    if bytes.len() > MAX_BYTES {
        return Err("Depfile exceeds 512 KiB".into());
    }
    Ok((canonical, bytes))
}

pub(super) fn dependencies(
    cfg: &AppConfig,
    workdir: &str,
    bytes: &[u8],
    token: &CancellationToken,
) -> Result<(BTreeSet<String>, usize), String> {
    let root = cfg.work_dir.canonicalize().map_err(|e| e.to_string())?;
    let base = resolve_safe_path(workdir, &cfg.work_dir, true)?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !base.is_dir() || !base.starts_with(&root) {
        return Err("Invalid compiler working directory".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "Depfile is not UTF-8")?;
    let mut local = BTreeSet::new();
    let mut outside = 0;
    for name in parse(text)? {
        if token.is_cancelled() {
            return Err("Dependency import cancelled".into());
        }
        let path = PathBuf::from(name);
        if let Some(relative) = canonical_relative(&root, &base.join(path)) {
            local.insert(relative);
        } else {
            outside += 1;
        }
    }
    Ok((local, outside))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn compiler_resolution_preserves_parent_after_symlink() {
        let root=tempfile::tempdir().unwrap();
        let root=root.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/sub")).unwrap();
        std::fs::write(root.join("real/a.h"),"actual").unwrap();
        std::fs::write(root.join("a.h"),"wrong").unwrap();
        std::os::unix::fs::symlink(root.join("real/sub"),root.join("link")).unwrap();
        assert_eq!(canonical_relative(&root,&root.join("link/../a.h")).as_deref(),Some("real/a.h"));
    }
    #[test]
    fn parse_supported_rules_without_evaluation() {
        assert_eq!(
            parse("a.o: src/a.c \\\r\n include/a\\ b.h dollar$$.h hash\\#.h\ninclude/a\\ b.h:\n")
                .unwrap(),
            vec!["src/a.c", "include/a b.h", "dollar$.h", "hash#.h"]
        );
        for bad in [
            "a.o: $(shell x)",
            "a.o: a.c | b.h",
            "a.o: a.c\nb.o: b.c",
            "a.o:",
            "a.o: a\\q.c",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
