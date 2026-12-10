//! Path-traversal guard used by every filesystem-touching tool.
//!
//! Lexical normalization followed by a canonical containment check against
//! the deepest existing ancestor. Returned paths retain their original
//! spelling. This is defense in depth, not a race-proof filesystem sandbox.

use std::path::{Component, Path, PathBuf};

/// Fold `.` and `..` segments lexically, keeping any root/prefix. Never walks
/// above the root; a leading `..` on a rooted path is dropped, matching how
/// `path.normalize` collapses traversal that would escape the anchor.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop the last *normal* component; never pop a root or prefix.
                let popped = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if popped {
                    out.pop();
                } else if out.components().next().is_none() {
                    // Relative path with no anchor yet: preserve the `..`.
                    out.push("..");
                }
                // Otherwise (rooted, at the top) drop the `..`.
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Resolve `input_path` against `work_dir` and guarantee the result stays within
/// `work_dir`. This is the security boundary that prevents reads/writes outside
/// the configured work directory.
///
/// When `allow_empty` is set, an empty `input_path` resolves to the work
/// directory itself (used by `exec_command`'s optional `workdir`).
pub fn resolve_safe_path(
    input_path: &str,
    work_dir: &Path,
    allow_empty: bool,
) -> Result<PathBuf, String> {
    let normalized_work_dir = lexical_normalize(work_dir);

    if input_path.is_empty() {
        if allow_empty {
            return Ok(normalized_work_dir);
        }
        return Err("Path must not be empty".to_string());
    }

    // `Path::join` mirrors Node's `path.resolve`: an absolute `input_path`
    // replaces the base entirely, otherwise it is appended to `work_dir`.
    let joined = normalized_work_dir.join(input_path);
    let resolved = lexical_normalize(&joined);

    if resolved == normalized_work_dir || resolved.starts_with(&normalized_work_dir) {
        validate_containment(&resolved, &normalized_work_dir)?;
        Ok(resolved)
    } else {
        Err("Path must be within work directory".to_string())
    }
}

fn validate_containment(path:&Path,root:&Path)->Result<(),String>{
    let canonical_root=match root.canonicalize(){
        Ok(root)=>root,
        // Preserve lexical resolution for not-yet-created project roots.
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(()),
        Err(e)=>return Err(format!("Cannot resolve project root: {e}")),
    };
    // Existing paths are the common read/search case. Successful
    // canonicalization already establishes existence and resolves every
    // symlink; the preliminary symlink_metadata syscall is redundant.
    // Retain the original ancestor walk on any failure, in particular
    // for dangling symlinks and not-yet-created paths.
    if let Ok(canonical)=path.canonicalize(){
        return if canonical.starts_with(&canonical_root){Ok(())}else{Err("Resolved path must be within work directory".into())};
    }
    let mut ancestor=path;
    loop {
        match std::fs::symlink_metadata(ancestor){
            Ok(_)=>{
                let canonical=ancestor.canonicalize().map_err(|e|format!("Cannot resolve path: {e}"))?;
                return if canonical.starts_with(&canonical_root){Ok(())}else{Err("Resolved path must be within work directory".into())};
            }
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{
                ancestor=ancestor.parent().ok_or("Cannot resolve path ancestor")?;
            }
            Err(e)=>return Err(format!("Cannot resolve path: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wd() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from("C:\\work\\project")
        } else {
            PathBuf::from("/work/project")
        }
    }

    #[test]
    fn resolves_relative_within() {
        let p = resolve_safe_path("src/main.rs", &wd(), false).unwrap();
        assert!(p.ends_with("src/main.rs"));
        assert!(p.starts_with(wd()));
    }

    #[test]
    fn empty_allowed_returns_workdir() {
        assert_eq!(
            resolve_safe_path("", &wd(), true).unwrap(),
            lexical_normalize(&wd())
        );
        assert!(resolve_safe_path("", &wd(), false).is_err());
    }

    #[test]
    fn rejects_traversal() {
        assert!(resolve_safe_path("../secret", &wd(), false).is_err());
        assert!(resolve_safe_path("a/../../secret", &wd(), false).is_err());
    }

    #[test]
    fn allows_workdir_itself() {
        assert!(resolve_safe_path(".", &wd(), false).is_ok());
    }

    #[test]
    fn absolute_outside_rejected() {
        let outside = if cfg!(windows) {
            "C:\\other\\x"
        } else {
            "/other/x"
        };
        assert!(resolve_safe_path(outside, &wd(), false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_external_and_dangling_symlinks_including_new_children(){
        let root=tempfile::tempdir().unwrap();
        let outside=tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(),root.path().join("external")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("missing"),root.path().join("dangling")).unwrap();
        std::fs::create_dir(root.path().join("inner")).unwrap();
        std::os::unix::fs::symlink(root.path().join("inner"),root.path().join("internal")).unwrap();
        for path in ["external","external/new.txt","dangling","dangling/new.txt"]{
            assert!(resolve_safe_path(path,root.path(),false).is_err(),"{path}");
        }
        assert!(resolve_safe_path("internal/new.txt",root.path(),false).is_ok());
    }
}
