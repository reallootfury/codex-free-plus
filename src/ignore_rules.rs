//! One ignore policy for every tool that walks the tree. Ports `src/ignore.ts`.
//!
//! glob, grep, tree and list_directory share this single place that decides what
//! a search should never surface: a default set, the project's `.gitignore`,
//! git's local excludes, and whatever the config adds. Only the work directory's
//! own `.gitignore` is read (plus `.git/info/exclude`); per-subdirectory
//! `.gitignore` files are not walked.

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::types::AppConfig;

/// Directories and files never worth returning to the model. Bare names (no
/// trailing slash) so each matches both the directory and its contents under
/// gitignore semantics.
pub const DEFAULT_IGNORE: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
];

/// Directories pruned from every walk no matter what the config says.
pub fn always_prune() -> HashSet<&'static str> {
    ["node_modules", ".git"].into_iter().collect()
}

pub fn use_gitignore(config: &AppConfig) -> bool {
    config.ignore.use_gitignore != Some(false)
}

pub fn use_default_patterns(config: &AppConfig) -> bool {
    config.ignore.use_default_patterns != Some(false)
}

/// The compiled ignore matcher for a work directory.
#[derive(Clone)]
pub struct IgnoreMatcher {
    gi: Arc<Gitignore>,
    work_dir: PathBuf,
}

impl IgnoreMatcher {
    /// True when an absolute path should be hidden from a search.
    pub fn is_ignored(&self, abs_path: &Path, is_dir: bool) -> bool {
        if abs_path == self.work_dir {
            return false;
        }
        // Paths outside the work directory are never matched (and would confuse
        // the relative matcher).
        if abs_path.strip_prefix(&self.work_dir).is_err() {
            return false;
        }
        self.gi
            .matched_path_or_any_parents(abs_path, is_dir)
            .is_ignore()
    }

    /// True when a directory should not be descended into during a walk.
    pub fn should_prune(&self, name: &str, abs_path: &Path) -> bool {
        matches!(name, "node_modules" | ".git") || self.is_ignored(abs_path, true)
    }
}

#[derive(PartialEq, Eq)]
struct StaticIgnoreKey {
    root: PathBuf,
    defaults: bool,
    tree: Vec<String>,
    custom: Option<Vec<String>>,
    git_files: Option<[Option<String>; 2]>,
}

type StaticIgnoreCache = VecDeque<(StaticIgnoreKey, Arc<Gitignore>)>;
static STATIC_IGNORE_CACHE: OnceLock<Mutex<StaticIgnoreCache>> = OnceLock::new();

const MAX_GITIGNORE_SNAPSHOT: u64 = 64 * 1024;

// Read exact bounded contents, not just timestamps. An unreadable, nonregular,
// oversized, or non-UTF-8 file uses the original builder's fallback behavior.
fn ignore_snapshot(path: &Path) -> Option<Option<String>> {
    let metadata = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    if !metadata.is_file() || metadata.len() > MAX_GITIGNORE_SNAPSHOT {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > MAX_GITIGNORE_SNAPSHOT {
        return None;
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize + 1);
    file.take(MAX_GITIGNORE_SNAPSHOT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_GITIGNORE_SNAPSHOT { return None; }
    String::from_utf8(bytes).ok().map(Some)
}

/// Reuse compiled rules only when configuration and exact current ignore-file
/// contents match. Re-read the two files every call, including when missing.
pub fn build_ignore(config: &AppConfig) -> IgnoreMatcher {
    let mut custom = Cow::Borrowed(&config.ignore.custom_patterns);
    for profile in &config.inspection_profiles {
        if profile.matches(&config.work_dir){
            custom.to_mut().get_or_insert_with(Vec::new).extend(profile.ignore_patterns.iter().cloned());
        }
    }
    let defaults = use_default_patterns(config);
    let paths = use_gitignore(config).then(|| [
        config.work_dir.join(".gitignore"),
        config.work_dir.join(".git/info/exclude"),
    ]);
    let git_files = paths.as_ref().and_then(|paths| {
        ignore_snapshot(&paths[0]).zip(ignore_snapshot(&paths[1])).map(|(a, b)| [a, b])
    });
    let cache = (paths.is_none() || git_files.is_some())
        .then(|| STATIC_IGNORE_CACHE.get_or_init(|| Mutex::new(VecDeque::new())));
    if let Some(cache) = cache {
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        // Borrow configuration until a miss needs an owned cache key. A warm
        // lookup may otherwise clone hundreds of pattern strings per walk.
        if let Some(i) = entries.iter().position(|(key, _)| {
            key.root == config.work_dir
                && key.defaults == defaults
                && key.tree == config.tree.ignore
                && &key.custom == custom.as_ref()
                && key.git_files == git_files
        }) {
            let entry = entries.remove(i).unwrap();
            let gi = Arc::clone(&entry.1);
            entries.push_front(entry);
            return IgnoreMatcher { gi, work_dir: config.work_dir.clone() };
        }
    }
    let mut builder = GitignoreBuilder::new(&config.work_dir);

    if defaults {
        for pat in DEFAULT_IGNORE {
            let _ = builder.add_line(None, pat);
        }
    }

    if let Some(paths) = &paths {
        if let Some(files) = &git_files {
            for (path, contents) in paths.iter().zip(files) {
                if let Some(contents) = contents {
                    for (index, line) in contents.lines().enumerate() {
                        // Match ignore::GitignoreBuilder::add for valid UTF-8.
                        let line = if index == 0 { line.trim_start_matches('\u{feff}') } else { line };
                        let _ = builder.add_line(Some(path.clone()), line);
                    }
                }
            }
        } else {
            for path in paths { let _ = builder.add(path); }
        }
    }

    // config.tree.ignore predates the shared module and was tree-only; honour it
    // for every tool now so existing configs keep working and stay consistent.
    for pat in &config.tree.ignore {
        let _ = builder.add_line(None, pat);
    }
    if let Some(custom) = custom.as_ref() {
        for pat in custom {
            let _ = builder.add_line(None, pat);
        }
    }

    let gi = Arc::new(builder.build().unwrap_or_else(|_| Gitignore::empty()));
    if let Some(cache) = cache {
        let key = StaticIgnoreKey {
            root: config.work_dir.clone(),
            defaults,
            tree: config.tree.ignore.clone(),
            custom: custom.into_owned(),
            git_files,
        };
        let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(k, _)| k != &key);
        entries.push_front((key, Arc::clone(&gi)));
        entries.truncate(16);
    }
    IgnoreMatcher {
        gi,
        work_dir: config.work_dir.clone(),
    }
}

#[cfg(test)]
mod profile_tests{
    use super::*;
    #[test]
    fn relative_path_format_matches_component_reference() {
        let root = Path::new("fixture");
        for name in ["", "a", "a/b/c", "a//b/./c/", "./a", "a/../b", "é/中/🦀", "../outside"] {
            let path = root.join(name);
            let expected = path.strip_prefix(root).ok().filter(|p| !p.as_os_str().is_empty())
                .map(|p|p.components().map(|c|c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/"));
            assert_eq!(to_rel_posix(&path,root), expected, "{name}");
        }
        assert_eq!(to_rel_posix(Path::new("other"),root),None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let name = std::ffi::OsStr::from_bytes(b"bad\xff/child");
            let path = root.join(name);
            assert_eq!(to_rel_posix(&path,root).as_deref(), Some("bad�/child"));
        }
    }
    #[test]
    fn gitignore_cache_reuses_exact_contents_and_observes_changes() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let ignore = root.path().join(".gitignore");
        let exclude = root.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&ignore, "\u{feff}alpha\r\n!alpha/keep.txt\n").unwrap();
        std::fs::write(&exclude, "local\n").unwrap();
        let a = build_ignore(&cfg);
        let b = build_ignore(&cfg);
        assert!(Arc::ptr_eq(&a.gi, &b.gi));
        assert!(b.is_ignored(&root.path().join("alpha"), true));
        assert!(b.is_ignored(&root.path().join("local"), true));
        std::fs::write(&ignore, "\u{feff}bravo\r\n!bravo/keep.txt\n").unwrap();
        let c = build_ignore(&cfg);
        assert!(!Arc::ptr_eq(&b.gi, &c.gi));
        assert!(!c.is_ignored(&root.path().join("alpha"), true));
        assert!(c.is_ignored(&root.path().join("bravo"), true));
        std::fs::remove_file(&exclude).unwrap();
        assert!(!build_ignore(&cfg).is_ignored(&root.path().join("local"), true));
        std::fs::remove_file(&ignore).unwrap();
        let missing = build_ignore(&cfg);
        assert!(!missing.is_ignored(&root.path().join("bravo"), true));
        assert!(Arc::ptr_eq(&missing.gi, &build_ignore(&cfg).gi));
    }
    #[test]
    fn warm_cache_checks_live_policy_and_keeps_rule_precedence() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::default_config(root.path().to_path_buf());
        let relative = root.path().join("keep.txt");
        let local = root.path().join("only-local.txt");
        std::fs::write(root.path().join(".gitignore"), "keep.txt\nonly-local.txt\n").unwrap();
        cfg.tree.ignore = vec!["keep.txt".into()];
        cfg.ignore.custom_patterns = Some(vec!["!keep.txt".into()]);

        let first = build_ignore(&cfg);
        assert!(Arc::ptr_eq(&first.gi, &build_ignore(&cfg).gi));
        assert!(!first.is_ignored(&relative, false));
        assert!(first.is_ignored(&local, false));

        cfg.ignore.custom_patterns = None;
        let without_override = build_ignore(&cfg);
        assert!(without_override.is_ignored(&relative, false));
        assert!(!Arc::ptr_eq(&first.gi, &without_override.gi));

        cfg.ignore.use_gitignore = Some(false);
        let without_files = build_ignore(&cfg);
        assert!(without_files.is_ignored(&relative, false));
        assert!(!without_files.is_ignored(&local, false));
        cfg.tree.ignore.clear();
        assert!(!build_ignore(&cfg).is_ignored(&relative, false));
    }
    #[test]
    fn invalid_utf8_ignore_file_falls_back_to_original_parser() {
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::config::default_config(root.path().to_path_buf());
        let ignore = root.path().join(".gitignore");
        std::fs::write(&ignore, b"first\n\xff\nlast\n").unwrap();
        let matcher = build_ignore(&cfg);
        let mut original = GitignoreBuilder::new(root.path());
        let _ = original.add(&ignore);
        let original = original.build().unwrap();
        for name in ["first", "last", "other"] {
            let path = root.path().join(name);
            assert_eq!(matcher.is_ignored(&path, false), original.matched_path_or_any_parents(&path, false).is_ignore());
        }
        assert!(!Arc::ptr_eq(&matcher.gi, &build_ignore(&cfg).gi));
    }
    #[test]
    fn profiles_match_current_project_and_invalidate_on_marker_removal(){
        let root=tempfile::tempdir().unwrap();
        let mut cfg=crate::config::default_config(root.path().to_path_buf());
        cfg.ignore.use_gitignore=Some(false);
        cfg.inspection_profiles.push(crate::types::InspectionProfile{name:"native".into(),markers:vec!["CMakeLists.txt".into()],ignore_patterns:vec!["**/generated-native/".into()]});
        let dir=root.path().join("generated-native");
        std::fs::create_dir(&dir).unwrap();
        assert!(!build_ignore(&cfg).is_ignored(&dir,true));
        std::fs::write(root.path().join("CMakeLists.txt"),"").unwrap();
        assert!(build_ignore(&cfg).is_ignored(&dir,true));
        std::fs::remove_file(root.path().join("CMakeLists.txt")).unwrap();
        assert!(!build_ignore(&cfg).is_ignored(&dir,true));
        cfg.inspection_profiles[0].markers=vec!["../outside".into()];
        assert!(cfg.inspection_profiles[0].validate().is_err());
    }
}

/// The work-dir-relative POSIX path, or `None` when `abs_path` is the work
/// directory itself or lies outside it.
pub fn to_rel_posix(abs_path: &Path, work_dir: &Path) -> Option<String> {
    let rel = abs_path.strip_prefix(work_dir).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    // Allocate the destination once. Component iteration retains the old
    // lexical handling and lossiness, including platform-specific separators.
    let mut result = String::with_capacity(rel.as_os_str().len());
    for (i, component) in rel.components().enumerate() {
        if i != 0 { result.push('/'); }
        result.push_str(&component.as_os_str().to_string_lossy());
    }
    Some(result)
}
