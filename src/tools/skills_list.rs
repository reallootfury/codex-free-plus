use async_trait::async_trait;
use serde_json::{Value, json};

use crate::exec_sessions::SessionState;
use crate::output_budget::{serialized_token_count, tool_output_token_budget};
use crate::skills::{SKILL_FILENAME, SkillCatalog, discover_skills, skills_enabled};
use crate::tool::{Tool, arg_str, arg_u64};
use crate::types::{AppConfig, ToolResult};

/// Reproduces the TS `renderSkillList`.
pub fn render_skill_list(catalog: &SkillCatalog, enabled: bool) -> String {
    if !enabled {
        return "Skills are disabled by the server configuration. Nothing was searched."
            .to_string();
    }

    let mut lines: Vec<String> = Vec::new();

    if catalog.skills.is_empty() {
        lines.push(format!(
            "No skills found. A skill is a directory holding a {SKILL_FILENAME} whose frontmatter carries a name and a description."
        ));
        lines.push(String::new());
        lines.push("Searched:".to_string());
        for root in &catalog.roots {
            lines.push(format!(
                "- {} ({})",
                root.path.display(),
                root.scope.as_str()
            ));
        }
    } else {
        let count = catalog.skills.len();
        lines.push(format!(
            "{count} skill{} available. Read one with skills_read before acting on it — the description says when a skill applies, the body says what to do.",
            if count == 1 { "" } else { "s" }
        ));
        lines.push(String::new());
        for skill in &catalog.skills {
            lines.push(format!(
                "- {} ({}) — {}",
                skill.name,
                skill.scope.as_str(),
                skill.description
            ));
            lines.push(format!("  {}", skill.path.display()));
        }
    }

    if !catalog.warnings.is_empty() {
        lines.push(String::new());
        lines.push("Not offered:".to_string());
        for warning in &catalog.warnings {
            lines.push(format!("- {}: {}", warning.path.display(), warning.message));
        }
    }

    lines.join("\n")
}

pub struct SkillsList;

#[async_trait]
impl Tool for SkillsList {
    fn name(&self) -> &'static str {
        "skills_list"
    }

    fn description(&self) -> String {
        format!(
            "Search and page through the skills available for this project. Supply query keywords from the task to search names and descriptions, then use offset/limit to continue. Every skill remains discoverable without loading the full library into context. Call skills_read with a matching name to read its {SKILL_FILENAME} before acting on it."
        )
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Case-insensitive keywords; all words must match the name or description." },
                "offset": { "type": "integer", "minimum": 0, "description": "Zero-based index in the matching catalogue." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Page size; default 50, maximum 200, also bounded by the response budget." }
            },
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "skills": {
                    "type": "array",
                    "description": "The available skills, sorted by name.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Name to pass to skills_read." },
                            "description": { "type": "string", "description": "When this skill applies." },
                            "scope": { "type": "string", "description": "`repo` for a skill shipped with the project, `user` for a personal one." },
                            "path": { "type": "string", "description": format!("Absolute path of the {SKILL_FILENAME}.") }
                        },
                        "required": ["name", "description", "scope", "path"],
                        "additionalProperties": false
                    }
                },
                "content": { "type": "string", "description": "The same catalogue as readable text." },
                "total": { "type": "integer", "description": "Total matching skills before pagination." },
                "offset": { "type": "integer" },
                "next_offset": { "type": ["integer", "null"], "description": "Next page offset, or null when all matches have been returned." }
            },
            "required": ["skills", "content"],
            "additionalProperties": false
        }))
    }

    async fn call(&self, args: Value, config: &AppConfig, _session: &SessionState) -> ToolResult {
        let enabled = skills_enabled(config);
        let mut catalog = discover_skills(config);
        let query = arg_str(&args, "query").unwrap_or("").to_lowercase();
        let terms = query.split_whitespace().collect::<Vec<_>>();
        if !terms.is_empty() { catalog.skills.retain(|skill| {
            let text = format!("{} {}", skill.name, skill.description).to_lowercase();
            terms.iter().all(|term| text.contains(term))
        }); }
        let total = catalog.skills.len();
        let start = usize::try_from(arg_u64(&args, "offset").unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(total);
        let limit = usize::try_from(arg_u64(&args, "limit").unwrap_or(50))
            .unwrap_or(200)
            .clamp(1, 200);
        let mut end = start.saturating_add(limit).min(total);
        let budget = tool_output_token_budget(config);
        // Keep malformed/duplicate-root diagnostics from consuming the page
        // needed to discover otherwise usable skills.
        let diagnostic_bytes = budget.saturating_mul(4) / 8;
        let mut retained_warning_bytes = 0u64;
        let mut warnings = Vec::new();
        for warning in &catalog.warnings {
            let size =
                warning.path.to_string_lossy().len() as u64 + warning.message.len() as u64 + 8;
            if retained_warning_bytes.saturating_add(size) <= diagnostic_bytes && warnings.len() < 8
            {
                retained_warning_bytes += size;
                warnings.push(warning.clone());
            }
        }
        let omitted_warnings = catalog.warnings.len() - warnings.len();
        loop {
            if end == start && start < total {
                return ToolResult::error(
                    "The output budget cannot fit the next skill descriptor; narrow the query or increase the server output budget",
                );
            }
            let page = SkillCatalog {
                skills: catalog.skills[start..end].to_vec(),
                // Diagnostics belong on the first page only.
                warnings: if start == 0 {
                    warnings.clone()
                } else {
                    Vec::new()
                },
                roots: catalog.roots.clone(),
            };
            let skills: Vec<Value> = page
                .skills
                .iter()
                .map(|skill| {
                    json!({
                        "name": skill.name,
                        "description": skill.description,
                        "scope": skill.scope.as_str(),
                        "path": skill.path.display().to_string(),
                    })
                })
                .collect();
            let mut text = render_skill_list(&page, enabled);
            if start == 0 && omitted_warnings > 0 {
                text.push_str(&format!("\n{omitted_warnings} additional skill warnings omitted to preserve the result budget."));
            }
            let next = (end < total).then_some(end);
            if start > 0 || next.is_some() {
                text.push_str(&format!("\n\nShowing matches {start}-{end} of {total}."));
                if let Some(next) = next {
                    text.push_str(&format!(
                        " Call skills_list again with the same query and offset={next}."
                    ));
                }
            }
            let structured = json!({"skills":skills,"content":text,"total":total,"offset":start,"next_offset":next});
            if serialized_token_count(&structured) <= budget {
                return ToolResult::text(text)
                    .with_structured(structured)
                    .with_truncation(next.is_some());
            }
            if end == start {
                return ToolResult::error(
                    "The output budget cannot fit this skill page; narrow the query or increase the server output budget",
                );
            }
            // Halve oversized pages rather than repeatedly serializing almost
            // the whole catalogue one entry at a time.
            end = start + (end - start) / 2;
        }
    }
}
