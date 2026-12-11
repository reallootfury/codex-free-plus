//! Path-traversal guard used by every filesystem-touching tool.
//!
//! Lexical normalization followed by a canonical containment check against
//! the deepest existing ancestor. Returned paths retain their original
//! spelling. This is defense in depth, not a race-proof filesystem sandbox.

use std::path::{Component, Path, PathBuf};

/// An operator-selected reference directory, pinned to an open directory
/// handle for the server lifetime. Only read operations consume this grant.
#[derive(Debug, Clone)]
pub(crate) struct ReadOnlyRoot {
    path: PathBuf,
    dir: std::sync::Arc<cap_std::fs::Dir>,
}

pub(crate) fn open_read_only_roots(paths: Vec<String>) -> Result<Vec<ReadOnlyRoot>, String> {
    if paths.len() > 16 {
        return Err("readOnlyRoots supports at most 16 directories".into());
    }
    let mut roots = Vec::<ReadOnlyRoot>::new();
    for raw in paths {
        let input = Path::new(&raw);
        if !input.is_absolute() || input.components().any(|c| c == Component::ParentDir) {
            return Err("readOnlyRoots requires absolute directory paths without parent traversal".into());
        }
        let path = lexical_normalize(input);
        let canonical = path.canonicalize()
            .map_err(|e| format!("Cannot resolve readOnlyRoots directory: {e}"))?;
        if path.parent().is_none() || canonical.parent().is_none() {
            return Err("readOnlyRoots cannot grant an entire filesystem root".into());
        }
        if roots.iter().any(|root| root.path == path) {
            continue;
        }
        let dir = cap_std::fs::Dir::open_ambient_dir(&canonical, cap_std::ambient_authority())
            .map_err(|e| format!("Cannot open readOnlyRoots directory: {e}"))?;
        roots.push(ReadOnlyRoot { path, dir: std::sync::Arc::new(dir) });
    }
    Ok(roots)
}

fn reference_target<'a>(
    input: &str,
    work_dir: &Path,
    roots: &'a [ReadOnlyRoot],
) -> Result<(&'a ReadOnlyRoot, PathBuf), String> {
    let path = Path::new(input);
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err("Reference files require an explicit absolute path without parent traversal".into());
    }
    let path = lexical_normalize(path);
    if path.starts_with(lexical_normalize(work_dir)) {
        return Err("Reference access cannot override workspace containment".into());
    }
    let (root, relative) = roots.iter()
        .filter_map(|root| path.strip_prefix(&root.path).ok().map(|relative| (root, relative)))
        .max_by_key(|(root, _)| root.path.components().count())
        .ok_or("Path must be within work directory or an approved read-only directory")?;
    #[cfg(windows)]
    if relative.components().any(|c| c.as_os_str().to_string_lossy().contains(':')) {
        return Err("Reference paths cannot contain alternate data stream selectors".into());
    }
    Ok((root, relative.to_path_buf()))
}

pub(crate) fn open_reference_dir(
    input: &str,
    work_dir: &Path,
    roots: &[ReadOnlyRoot],
) -> Result<cap_std::fs::Dir, String> {
    let (root, relative) = reference_target(input, work_dir, roots)?;
    let relative = if relative.as_os_str().is_empty() { Path::new(".") } else { &relative };
    root.dir.open_dir(relative).map_err(|_| "Reference directory could not be opened safely".into())
}

pub(crate) fn open_reference_file(
    input: &str,
    work_dir: &Path,
    roots: &[ReadOnlyRoot],
) -> Result<(std::fs::File, u64), String> {
    let (root, relative) = reference_target(input, work_dir, roots)?;
    if relative.as_os_str().is_empty() {
        return Err("Reference path must name a regular file".into());
    }
    let metadata = root.dir.metadata(&relative).map_err(|_| "Reference file could not be inspected safely")?;
    if !metadata.is_file() {
        return Err("Reference path must name a regular file".into());
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = root.dir.open_with(&relative, &options)
        .map_err(|_| "Reference file could not be opened safely")?;
    let metadata = file.metadata().map_err(|_| "Reference file metadata unavailable")?;
    if !metadata.is_file() {
        return Err("Reference path must name a regular file".into());
    }
    Ok((file.into_std(), metadata.len()))
}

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

    #[test]
    fn reference_roots_validate_and_pin_directory_handles() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let reference = root.path().join("reference");
        let other = root.path().join("other");
        for dir in [&work, &reference, &other] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(reference.join("file"), "reference contents").unwrap();
        std::fs::write(other.join("file"), "unapproved contents").unwrap();
        let roots = open_read_only_roots(vec![reference.to_string_lossy().into_owned(); 2]).unwrap();
        assert_eq!(roots.len(), 1);
        assert!(open_read_only_roots(vec!["relative".into()]).is_err());
        assert!(open_read_only_roots(vec![reference.join("missing").to_string_lossy().into_owned()]).is_err());
        assert!(open_read_only_roots(vec![reference.join("file").to_string_lossy().into_owned()]).is_err());
        let disk = reference.ancestors().last().unwrap();
        assert!(open_read_only_roots(vec![disk.to_string_lossy().into_owned()]).is_err());
        let path = reference.join("file");
        let mut body = String::new();
        open_reference_file(path.to_str().unwrap(), &work, &roots).unwrap().0
            .read_to_string(&mut body).unwrap();
        assert_eq!(body, "reference contents");
        assert!(open_reference_file(other.join("file").to_str().unwrap(), &work, &roots).is_err());
        assert!(open_reference_file("../reference/file", &work, &roots).is_err());
        assert!(open_reference_file(reference.join("../other/file").to_str().unwrap(), &work, &roots).is_err());
        assert!(open_reference_file(reference.to_str().unwrap(), &work, &roots).is_err());
        assert!(resolve_safe_path(path.to_str().unwrap(), &work, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn reference_roots_reject_external_links_and_pin_the_original_root() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let reference = root.path().join("reference");
        let other = root.path().join("other");
        for dir in [&work, &reference, &other] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(reference.join("file"), "original").unwrap();
        std::fs::write(other.join("file"), "outside").unwrap();
        std::os::unix::fs::symlink(other.join("file"), reference.join("escape")).unwrap();
        std::os::unix::fs::symlink(&other, reference.join("directory-escape")).unwrap();
        std::os::unix::fs::symlink("file", reference.join("inside")).unwrap();
        let roots = open_read_only_roots(vec![reference.to_string_lossy().into_owned()]).unwrap();
        for name in ["escape", "directory-escape/file"] {
            assert!(open_reference_file(reference.join(name).to_str().unwrap(), &work, &roots).is_err());
        }
        assert!(open_reference_dir(reference.join("directory-escape").to_str().unwrap(), &work, &roots).is_err());
        assert!(open_reference_dir(reference.to_str().unwrap(), &work, &roots).is_ok());
        assert!(open_reference_file(reference.join("inside").to_str().unwrap(), &work, &roots).is_ok());
        std::fs::rename(&reference, root.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&other, &reference).unwrap();
        let mut body = String::new();
        open_reference_file(reference.join("file").to_str().unwrap(), &work, &roots).unwrap().0
            .read_to_string(&mut body).unwrap();
        assert_eq!(body, "original");
    }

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
