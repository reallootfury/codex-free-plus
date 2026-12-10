//! Skill discovery, ported from `src/skills.ts`.
//!
//! A skill is a directory holding a `SKILL.md` whose YAML frontmatter names it
//! and says when to use it. Codex loads the catalogue at session start, puts the
//! names and descriptions in the prompt, and reads a body only once a skill is
//! chosen — the progressive disclosure that keeps a large library affordable.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::project_doc::project_dirs;
use crate::types::AppConfig;
use crate::util::home_dir;

pub const SKILL_FILENAME: &str = "SKILL.md";
/// Codex's `MAX_NAME_LEN`, counted in bytes as the Rust does.
pub const MAX_SKILL_NAME_BYTES: usize = 64;
/// Files listed after a SKILL.md body so the model can reach the rest of the package.
pub const MAX_SKILL_PACKAGE_FILES: usize = 50;
const SKILL_SCAN_RETAIN_BYTES: usize = 64 * 1024;

/// The skill subdirectory pairs searched inside each project directory and
/// under the home directory: `.agents/skills`, `.codex/skills`, and
/// `.claude/skills` (Claude Code's location).
const SKILL_DIR_NAMES: &[(&str, &str)] = &[
    (".agents", "skills"),
    (".codex", "skills"),
    (".claude", "skills"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    Repo,
    User,
    /// A skill bundled with an installed Claude Code plugin.
    Plugin,
}

impl SkillScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkillScope::Repo => "repo",
            SkillScope::User => "user",
            SkillScope::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SkillRoot {
    pub path: PathBuf,
    pub scope: SkillScope,
}

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub short_description: Option<String>,
    /// Directory holding SKILL.md. Resources resolve against it, never work-dir.
    pub dir: PathBuf,
    /// Absolute path of the SKILL.md itself.
    pub path: PathBuf,
    pub scope: SkillScope,
}

#[derive(Debug, Clone)]
pub struct SkillWarning {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    pub skills: Vec<Skill>,
    pub warnings: Vec<SkillWarning>,
    /// Roots searched, in precedence order, whether or not they exist.
    pub roots: Vec<SkillRoot>,
}

pub fn skills_enabled(config: &AppConfig) -> bool {
    config.skills.enabled.unwrap_or(true)
}

pub fn plugins_enabled(config: &AppConfig) -> bool {
    // Default on, but suppressed when `dirs` is set (an explicit "use exactly
    // these roots" override, which the test suite also relies on for isolation).
    // `includePlugins` explicitly wins either way.
    config
        .skills
        .include_plugins
        .unwrap_or_else(|| config.skills.dirs.is_none())
}

/// Roots to search, highest precedence first. Repo skills come before user
/// skills, so a project that ships a skill decides how that name behaves inside
/// it. Within the repo the walk runs outermost first.
pub fn skill_roots(config: &AppConfig) -> Vec<SkillRoot> {
    let mut roots: Vec<SkillRoot> = Vec::new();

    for dir in project_dirs(config) {
        for (a, b) in SKILL_DIR_NAMES {
            roots.push(SkillRoot {
                path: dir.join(a).join(b),
                scope: SkillScope::Repo,
            });
        }
    }

    match &config.skills.dirs {
        Some(configured) => {
            // Configured directories replace the home-directory defaults.
            for dir in configured {
                let p = Path::new(dir);
                let path = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    config.work_dir.join(p)
                };
                roots.push(SkillRoot {
                    path,
                    scope: SkillScope::User,
                });
            }
        }
        None => {
            if let Some(home) = home_dir() {
                for (a, b) in SKILL_DIR_NAMES {
                    roots.push(SkillRoot {
                        path: home.join(a).join(b),
                        scope: SkillScope::User,
                    });
                }
            }
        }
    }

    // Auto-generated gateway skills (one per gateway-mode MCP server).
    if let Some(dir) = &config.generated_skills_dir {
        roots.push(SkillRoot {
            path: dir.clone(),
            scope: SkillScope::Plugin,
        });
    }

    let mut seen = std::collections::HashSet::new();
    roots.retain(|r| seen.insert(r.path.clone()));
    roots
}

#[derive(Debug, Clone)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    pub short_description: Option<String>,
}

/// The YAML block between the leading `---` and the next one, or `None` when the
/// file does not open with one.
pub fn extract_frontmatter(contents: &str) -> Option<String> {
    frontmatter_yaml(contents).map(Cow::into_owned)
}

fn frontmatter_yaml(contents: &str) -> Option<Cow<'_, str>> {
    let text = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let (opening, rest) = text.split_once('\n')?;
    if opening.trim() != "---" {
        return None;
    }
    let mut end = 0usize;
    let mut normalize = false;
    for line in rest.split_inclusive('\n') {
        let bare = line.strip_suffix('\n').unwrap_or(line);
        if bare.trim() == "---" {
            let block = &rest[..end.saturating_sub(1)];
            if !normalize { return Some(Cow::Borrowed(block)); }
            let mut normalized = String::with_capacity(block.len());
            for (i, line) in block.split('\n').enumerate() {
                if i != 0 { normalized.push('\n'); }
                normalized.push_str(line.trim_end_matches('\r'));
            }
            return Some(Cow::Owned(normalized));
        }
        normalize |= bare.ends_with('\r');
        end += line.len();
    }
    None
}

/// Codex collapses runs of whitespace so a wrapped YAML scalar stays one line.
fn single_line(raw: Option<&serde_yaml::Value>) -> String {
    match raw.and_then(|v| v.as_str()) {
        Some(s) => s.split_whitespace().collect::<Vec<_>>().join(" "),
        None => String::new(),
    }
}

/// Parses and validates a SKILL.md frontmatter block. `name` falls back to the
/// directory name; `description` does not, because it is the only thing the
/// model sees before deciding whether to read the skill at all.
pub fn parse_skill_frontmatter(
    contents: &str,
    default_name: &str,
) -> Result<SkillFrontmatter, String> {
    let block = frontmatter_yaml(contents)
        .ok_or_else(|| "missing YAML frontmatter delimited by ---".to_string())?;

    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&block).map_err(|e| format!("invalid YAML: {e}"))?;

    let mapping = match &parsed {
        serde_yaml::Value::Mapping(_) => &parsed,
        _ => return Err("invalid YAML: frontmatter is not a mapping".to_string()),
    };

    let get = |key: &str| mapping.get(serde_yaml::Value::String(key.to_string()));
    let metadata = get("metadata");
    let short =
        metadata.and_then(|m| m.get(serde_yaml::Value::String("short-description".to_string())));

    let name = {
        let n = single_line(get("name"));
        if n.is_empty() {
            default_name.to_string()
        } else {
            n
        }
    };
    let description = single_line(get("description"));
    let short_description = single_line(short);

    if name.len() > MAX_SKILL_NAME_BYTES {
        return Err(format!(
            "invalid name: longer than {MAX_SKILL_NAME_BYTES} bytes"
        ));
    }
    if description.is_empty() {
        return Err("missing field `description`".to_string());
    }

    Ok(SkillFrontmatter {
        name,
        description,
        short_description: if short_description.is_empty() {
            None
        } else {
            Some(short_description)
        },
    })
}

fn is_directory(path: &Path) -> bool {
    path.is_dir()
}

fn read_catalog_frontmatter(path: &Path, name: &str, scratch: &mut String) -> Option<Result<SkillFrontmatter, String>> {
    scratch.clear();
    // Preserve whole-file UTF-8 validation, but retain only the frontmatter.
    let result = std::fs::File::open(path)
        .and_then(|file| read_catalog_header(file, scratch))
        .ok().map(|_| parse_skill_frontmatter(scratch, name));
    if scratch.capacity() > SKILL_SCAN_RETAIN_BYTES { *scratch = String::new(); }
    result
}

fn read_catalog_header(mut reader: impl Read, scratch: &mut String) -> std::io::Result<()> {
    const CHUNK: usize = SKILL_SCAN_RETAIN_BYTES;
    // At most three bytes of an unfinished UTF-8 scalar cross a read boundary.
    let mut buffer = [0u8; CHUNK + 3];
    let mut carry = 0;
    let mut line_start = 0;
    let mut opened = false;
    let mut finished = false;
    loop {
        let n = match reader.read(&mut buffer[carry..carry + CHUNK]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let end = carry + n;
        let valid = match std::str::from_utf8(&buffer[..end]) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() && n != 0 => {
                std::str::from_utf8(&buffer[..e.valid_up_to()]).expect("validated prefix")
            }
            Err(_) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid skill UTF-8")),
        };
        let valid_len = valid.len();
        if !finished {
            let mut text = valid;
            while let Some(newline) = memchr::memchr(b'\n', text.as_bytes()) {
                scratch.push_str(&text[..=newline]);
                let line = &scratch[line_start..scratch.len()-1];
                if !opened {
                    if line.strip_prefix('\u{feff}').unwrap_or(line).trim() != "---" {
                        scratch.clear(); finished = true; break;
                    }
                    opened = true;
                } else if line.trim() == "---" {
                    finished = true; break;
                }
                line_start = scratch.len();
                text = &text[newline+1..];
            }
            if !finished { scratch.push_str(text); }
        }
        if n == 0 { return Ok(()); }
        carry = end - valid_len;
        buffer.copy_within(valid_len..end, 0);
    }
}

/// Sorted directory entry names, or empty when the directory cannot be read.
fn sorted_entries(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every skill reachable from the configured roots, sorted by name.
pub fn discover_skills(config: &AppConfig) -> SkillCatalog {
    discover_skills_for_read(config, "")
}

// Named reads can return a single winner; misses retain the full catalogue
// so the public tool's available-name diagnostic remains unchanged.
pub fn discover_skills_for_read(config: &AppConfig, name: &str) -> SkillCatalog {
    if !skills_enabled(config) {
        return SkillCatalog::default();
    }

    let wanted = name.trim().to_lowercase();
    let roots = skill_roots(config);
    let mut skills: Vec<Skill> = Vec::new();
    let mut warnings: Vec<SkillWarning> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut scratch = String::new();

    for root in &roots {
        for entry in sorted_entries(&root.path) {
            let dir = root.path.join(&entry);
            if !is_directory(&dir) {
                continue;
            }
            let path = dir.join(SKILL_FILENAME);
            let Some(frontmatter) = read_catalog_frontmatter(&path, &entry, &mut scratch) else {
                continue;
            };

            let parsed = match frontmatter {
                Ok(p) => p,
                Err(message) => {
                    warnings.push(SkillWarning { path, message });
                    continue;
                }
            };

            let key = parsed.name.to_lowercase();
            if let Some(&index) = by_name.get(&key) {
                let shadowed = &skills[index];
                warnings.push(SkillWarning {
                    path,
                    message: format!(
                        "shadowed by the {} skill at {}",
                        shadowed.scope.as_str(),
                        shadowed.path.display()
                    ),
                });
                continue;
            }

            let skill = Skill {
                name: parsed.name,
                description: parsed.description,
                short_description: parsed.short_description,
                dir,
                path,
                scope: root.scope,
            };
            if !wanted.is_empty() && key == wanted {
                // The shadow map admits only the first case-folded name.
                // No later root or alias can replace this winner.
                return SkillCatalog { skills: vec![skill], warnings, roots };
            }
            by_name.insert(key, skills.len());
            skills.push(skill);
        }
    }

    // Skills bundled with installed Claude Code plugins, discovered from the
    // plugins cache and namespaced as `<plugin>:<skill>`.
    if plugins_enabled(config) {
        let (plugin_skills, plugin_warnings) = discover_plugin_skills(&mut scratch, &wanted);
        for skill in plugin_skills {
            let key = skill.name.to_lowercase();
            if let Some(&index) = by_name.get(&key) {
                let shadowed = &skills[index];
                warnings.push(SkillWarning {
                    path: skill.path.clone(),
                    message: format!(
                        "shadowed by the {} skill at {}",
                        shadowed.scope.as_str(),
                        shadowed.path.display()
                    ),
                });
                continue;
            }
            if !wanted.is_empty() && key == wanted {
                return SkillCatalog { skills: vec![skill], warnings, roots };
            }
            by_name.insert(key, skills.len());
            skills.push(skill);
        }
        warnings.extend(plugin_warnings);
    }

    skills.sort_by(|a, b| a.name.cmp(&b.name));
    SkillCatalog {
        skills,
        warnings,
        roots,
    }
}

/// A version-dir name as a sort key. The numeric dotted core is compared first
/// (so `0.0.14` ranks above `0.0.9`), then a prerelease/build suffix ranks
/// *below* the same core without one (so `1.0.0` beats `1.0.0-rc1`).
fn version_key(v: &str) -> (Vec<u64>, u8) {
    let core = v.split(['-', '+']).next().unwrap_or(v);
    let nums: Vec<u64> = core
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect();
    let no_suffix = u8::from(!(v.contains('-') || v.contains('+')));
    (nums, no_suffix)
}

/// Skills bundled with installed Claude Code plugins.
///
/// The layout is `~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/skills/<skill>/SKILL.md`.
/// For each plugin the highest installed version is used, and each skill is
/// namespaced `<plugin>:<name>` to keep it distinct from standalone skills.
fn discover_plugin_skills(scratch: &mut String, wanted: &str) -> (Vec<Skill>, Vec<SkillWarning>) {
    let mut skills: Vec<Skill> = Vec::new();
    let mut warnings: Vec<SkillWarning> = Vec::new();

    let Some(home) = home_dir() else {
        return (skills, warnings);
    };
    let cache = home.join(".claude").join("plugins").join("cache");

    for marketplace in sorted_entries(&cache) {
        let mp_dir = cache.join(&marketplace);
        if !is_directory(&mp_dir) {
            continue;
        }
        for plugin in sorted_entries(&mp_dir) {
            let plugin_dir = mp_dir.join(&plugin);
            if !is_directory(&plugin_dir) {
                continue;
            }
            // Pick the highest installed version directory.
            let version = sorted_entries(&plugin_dir)
                .into_iter()
                .filter(|v| is_directory(&plugin_dir.join(v)))
                .max_by(|a, b| version_key(a).cmp(&version_key(b)));
            let Some(version) = version else { continue };

            let skills_dir = plugin_dir.join(&version).join("skills");
            for entry in sorted_entries(&skills_dir) {
                let dir = skills_dir.join(&entry);
                if !is_directory(&dir) {
                    continue;
                }
                let path = dir.join(SKILL_FILENAME);
                let Some(frontmatter) = read_catalog_frontmatter(&path, &entry, scratch) else {
                    continue;
                };
                match frontmatter {
                    Ok(parsed) => {
                        let skill=Skill {
                            name: format!("{plugin}:{}", parsed.name),
                            description: parsed.description,
                            short_description: parsed.short_description,
                            dir,
                            path,
                            scope: SkillScope::Plugin,
                        };
                        if !wanted.is_empty() && skill.name.to_lowercase()==wanted {
                            return (vec![skill],warnings);
                        }
                        skills.push(skill);
                    }
                    Err(message) => warnings.push(SkillWarning { path, message }),
                }
            }
        }
    }

    (skills, warnings)
}

/// Lookup by name, exact first and case-insensitively after.
pub fn find_skill<'a>(catalog: &'a SkillCatalog, name: &str) -> Option<&'a Skill> {
    let wanted = name.trim();
    // Case-insensitive fallback uses full-Unicode lowercasing, matching the TS
    // `toLowerCase()` and the shadow-map key built in `discover_skills`.
    let wanted_lower = wanted.to_lowercase();
    catalog
        .skills
        .iter()
        .find(|s| s.name == wanted)
        .or_else(|| {
            catalog
                .skills
                .iter()
                .find(|s| s.name.to_lowercase() == wanted_lower)
        })
}

/// Absolute path of a file inside a skill package. Containment is checked
/// against the skill's own directory, since skills live outside work-dir.
pub fn resolve_skill_resource(skill: &Skill, resource: &str) -> Result<PathBuf, String> {
    let relative = resource.replace('\\', "/");
    let relative = relative.strip_prefix("./").unwrap_or(&relative).to_string();

    let is_drive = {
        let b = resource.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    if relative.is_empty() || Path::new(resource).is_absolute() || is_drive {
        return Err(format!(
            "Resource must be a path inside the skill: {resource}"
        ));
    }
    if relative
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!(
            "Resource must be a path inside the skill: {resource}"
        ));
    }

    let full = skill.dir.join(&relative);
    if full != skill.dir && full.strip_prefix(&skill.dir).is_err() {
        return Err(format!(
            "Resource must be a path inside the skill: {resource}"
        ));
    }
    Ok(full)
}

/// Package files other than SKILL.md, as paths to pass back as `resource`.
pub fn skill_package_files(skill: &Skill, max: usize) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();

    fn walk(dir: &Path, prefix: &str, found: &mut Vec<String>, max: usize) {
        if found.len() >= max {
            return;
        }
        for entry in sorted_entries(dir) {
            if found.len() >= max {
                return;
            }
            let child = dir.join(&entry);
            let relative = if prefix.is_empty() {
                entry.clone()
            } else {
                format!("{prefix}/{entry}")
            };
            if is_directory(&child) {
                walk(&child, &relative, found, max);
            } else if relative != SKILL_FILENAME {
                found.push(relative);
            }
        }
    }

    walk(&skill.dir, "", &mut found, max);
    found
}

/// The catalogue as the model should see it. `None` when there is nothing to
/// offer, so callers can leave the whole section out.
pub fn render_skill_catalog(catalog: &SkillCatalog) -> Option<String> {
    if catalog.skills.is_empty() {
        return None;
    }
    let mut output = String::new();
    for (i, skill) in catalog.skills.iter().enumerate() {
        if i != 0 { output.push('\n'); }
        let _ = write!(output, "- {} ({}) — {}", skill.name, skill.scope.as_str(), skill.description);
    }
    Some(output)
}

#[cfg(test)]
mod plugin_tests {
    use super::*;
    use crate::config::default_config;

    #[test]
    fn catalog_borrows_lf_headers_and_preserves_crlf_and_file_validation() {
        let lf = "---\nname: fixture\ndescription: Example\n---\nbody\n---\n";
        assert!(matches!(frontmatter_yaml(lf), Some(Cow::Borrowed(_))));
        let crlf = "\u{feff} ---\r\nname: fixture\r\r\ndescription: Example\r\n---\r\nbody";
        assert_eq!(extract_frontmatter(crlf), extract_frontmatter(lf));
        assert!(extract_frontmatter("---\nname: no closing delimiter\n").is_none());

        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join(SKILL_FILENAME);
        let mut scratch = String::new();
        std::fs::write(&path, [lf.as_bytes(), &[0xff]].concat()).unwrap();
        assert!(read_catalog_frontmatter(&path, "fixture", &mut scratch).is_none());
        std::fs::write(&path, format!("{lf}{}", "body\n".repeat(SKILL_SCAN_RETAIN_BYTES / 4))).unwrap();
        assert_eq!(read_catalog_frontmatter(&path, "fixture", &mut scratch).unwrap().unwrap().name, "fixture");
        assert!(scratch.capacity() <= SKILL_SCAN_RETAIN_BYTES);
    }

    #[test]
    fn catalog_retains_only_header_even_for_large_unicode_body() {
        let fixture=tempfile::tempdir().unwrap();
        let path=fixture.path().join(SKILL_FILENAME);
        let header="\u{feff}---\r\nname: fixture\r\ndescription: Example\r\n---\r\n";
        let mut text=header.to_owned();
        // Each possible split of a multi-byte character at the 64KiB read boundary.
        for shift in 0..4 {
            let target=SKILL_SCAN_RETAIN_BYTES*(shift+1)-shift;
            text.extend(std::iter::repeat_n('x',target-text.len()));
            text.push('🚀');
        }
        text.push_str(&"é\n".repeat(80_000));
        std::fs::write(&path,&text).unwrap();
        let mut scratch=String::new();
        let parsed=read_catalog_frontmatter(&path,"fixture",&mut scratch).unwrap().unwrap();
        assert_eq!(parsed.name,"fixture");
        assert_eq!(parsed.description,"Example");
        assert_eq!(scratch,header);
        let mut invalid=text.into_bytes();invalid.extend_from_slice(&[0xf0,0x9f]);
        std::fs::write(&path,invalid).unwrap();
        assert!(read_catalog_frontmatter(&path,"fixture",&mut scratch).is_none());
        std::fs::write(&path,"---\nname: fixture\ndescription: Example\n---").unwrap();
        assert!(read_catalog_frontmatter(&path,"fixture",&mut scratch).unwrap().is_ok());
    }

    #[test]
    fn named_discovery_preserves_alias_precedence_and_complete_misses() {
        let fixture=tempfile::tempdir().unwrap();
        let mut cfg=default_config(fixture.path().to_path_buf());
        cfg.skills.dirs=Some(Vec::new());
        for (folder,name,desc) in [("a-alias","Same-Name","first"),("b-duplicate","same-name","shadowed"),("z-other","other","last")] {
            let dir=fixture.path().join(".agents/skills").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(SKILL_FILENAME),format!("---\nname: {name}\ndescription: {desc}\n---\nbody")).unwrap();
        }
        let full=discover_skills(&cfg);
        assert_eq!(full.skills.len(),2);
        let partial=discover_skills_for_read(&cfg,"same-name");
        assert_eq!(partial.skills.len(),1);
        assert_eq!(find_skill(&partial,"same-name").unwrap().path,find_skill(&full,"same-name").unwrap().path);
        assert_eq!(partial.skills[0].description,"first");
        let miss=discover_skills_for_read(&cfg,"not-present");
        assert_eq!(miss.skills.iter().map(|s|&s.name).collect::<Vec<_>>(),full.skills.iter().map(|s|&s.name).collect::<Vec<_>>());
    }

    #[test]
    fn version_key_orders_numerically() {
        assert!(version_key("0.0.14") > version_key("0.0.9"));
        assert!(version_key("1.2.0") > version_key("1.1.9"));
        // A stable release outranks its own prerelease.
        assert!(version_key("1.0.0") > version_key("1.0.0-rc1"));
        assert!(version_key("1.0.0") > version_key("1.0.0+build5"));
    }

    #[test]
    fn plugins_default_on_but_off_when_dirs_overridden() {
        let mut config = default_config(std::env::temp_dir());
        assert!(
            plugins_enabled(&config),
            "default (no dirs) should scan plugins"
        );

        config.skills.dirs = Some(vec!["/some/dir".into()]);
        assert!(
            !plugins_enabled(&config),
            "explicit dirs suppress plugin scan"
        );

        config.skills.include_plugins = Some(true);
        assert!(plugins_enabled(&config), "includePlugins=true always wins");

        config.skills.include_plugins = Some(false);
        config.skills.dirs = None;
        assert!(
            !plugins_enabled(&config),
            "includePlugins=false always wins"
        );
    }
}
