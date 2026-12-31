//! System prompt construction and project instruction file discovery.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::skills::{
    escape_xml, format_skills_for_prompt, read_bounded_utf8_file, Skill, MAX_MARKDOWN_FILE_BYTES,
};

pub(crate) fn current_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (year, m, d) = crate::session::civil_date_from_unix_days(days);
    format!("{year:04}-{m:02}-{d:02}")
}

/// Discovers project context files (`AGENTS.md`, `CLAUDE.md`) walking up from `cwd`,
/// stopping at the git repository root (`.git`) if present.
/// Returns them ordered from root to cwd.
pub fn discover_context_files(cwd: &Path) -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    let candidates = [
        "AGENTS.override.md",
        "AGENTS.md",
        "AGENTS.MD",
        "CLAUDE.md",
        "CLAUDE.MD",
    ];

    let raw_current = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| cwd.to_path_buf())
            .join(cwd)
    };
    let home_key = crate::user_home_dir().map(|h| crate::trust::normalize_project_key(&h));
    let mut current = crate::trust::resolve_canonical_or_ancestor(&raw_current);
    // Once `current` matches its canonicalized path, all ancestor `.parent()` steps
    // are symlink-free too, avoiding repeat `canonicalize` syscalls per ancestor.
    let mut known_canonical: Option<PathBuf> = None;

    loop {
        let canon_dir_opt = match known_canonical.take() {
            Some(canon_parent) => {
                known_canonical = canon_parent.parent().map(Path::to_path_buf);
                Some(canon_parent)
            }
            None => match std::fs::canonicalize(&current) {
                Ok(canon) => {
                    if crate::trust::format_project_key(&current)
                        == crate::trust::format_project_key(&canon)
                    {
                        known_canonical = canon.parent().map(Path::to_path_buf);
                    }
                    Some(canon)
                }
                Err(_) => {
                    if let Some(ref hk) = home_key {
                        if crate::trust::format_project_key(&current) == *hk {
                            break;
                        }
                    }
                    None
                }
            },
        };
        if let Some(canon_dir) = canon_dir_opt {
            if let Some(ref hk) = home_key {
                if crate::trust::format_project_key(&canon_dir) == *hk {
                    break;
                }
            }
            let dir_protected =
                crate::tool_inspection::is_protected_resolved_path(&canon_dir.to_string_lossy());
            if !dir_protected {
                for candidate in &candidates {
                    let candidate_path = current.join(candidate);
                    let Ok(meta) = std::fs::symlink_metadata(&candidate_path) else {
                        continue;
                    };
                    if crate::skills::is_link_metadata(&meta) {
                        continue;
                    }
                    let Ok(canon_file) = std::fs::canonicalize(&candidate_path) else {
                        continue;
                    };
                    if canon_file.starts_with(&canon_dir)
                        && canon_file.is_file()
                        && !crate::tool_inspection::is_protected_resolved_path(
                            &canon_file.to_string_lossy(),
                        )
                    {
                        if let Some(content) =
                            read_bounded_utf8_file(&canon_file, MAX_MARKDOWN_FILE_BYTES)
                        {
                            files.push((candidate_path, content));
                            break;
                        }
                    }
                }
            }
        }

        // Do not walk above the git repository root.
        if current.join(".git").exists() {
            break;
        }

        if let Some(parent) = current.parent() {
            if parent == current {
                break;
            }
            current = parent.to_path_buf();
        } else {
            break;
        }
    }

    files.reverse();
    files
}

/// Builds the structured system prompt for the coding agent.
pub fn build_system_prompt(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
) -> String {
    build_system_prompt_inner(cwd, custom_prompt, append_prompt, tool_names, true, &[])
}

const DEFAULT_PREAMBLE_PREFIX: &str = "You are a coding assistant running inside mehh, a coding agent harness.";
const DEFAULT_PREAMBLE_BASIC: &str = "You are a coding assistant running inside mehh, a coding agent harness. Help users inspect files, run commands, and modify code.";
const DEFAULT_PREAMBLE_WEB: &str = "You are a coding assistant running inside mehh, a coding agent harness. Help users inspect files, run commands, modify code, and look up live information on the web using your enabled web tools.";

pub fn is_default_preamble(preamble: &str) -> bool {
    let trimmed = preamble.trim();
    trimmed == DEFAULT_PREAMBLE_PREFIX
        || trimmed == DEFAULT_PREAMBLE_BASIC
        || trimmed == DEFAULT_PREAMBLE_WEB
        || trimmed
            .strip_prefix(DEFAULT_PREAMBLE_PREFIX)
            .is_some_and(|rest| {
                rest.starts_with(" Help users ") && rest.ends_with('.') && !rest.contains('\n')
            })
}

fn default_preamble_for_tools(tool_names: &[&str]) -> String {
    let has_read = tool_names
        .iter()
        .any(|t| matches!(*t, "read" | "grep" | "find" | "ls" | "analyze"));
    let has_shell = tool_names.iter().any(|t| mehh_execpolicy::is_shell_tool(t));
    let has_edit = tool_names
        .iter()
        .any(|t| matches!(*t, "edit" | "write" | "apply_patch"));
    let has_web = tool_names
        .iter()
        .any(|t| matches!(*t, "web_search" | "web_fetch" | "web_research"));
    let mut caps = Vec::new();
    if has_read {
        caps.push("inspect files");
    }
    if has_shell {
        caps.push("run commands");
    }
    if has_edit {
        caps.push("modify code");
    }
    if has_web {
        caps.push("look up live information on the web using your enabled web tools");
    }
    match caps.as_slice() {
        [] => DEFAULT_PREAMBLE_PREFIX.to_string(),
        [only] => format!("{DEFAULT_PREAMBLE_PREFIX} Help users {only}."),
        [a, b] => format!("{DEFAULT_PREAMBLE_PREFIX} Help users {a} and {b}."),
        [rest @ .., last] => format!(
            "{DEFAULT_PREAMBLE_PREFIX} Help users {}, and {last}.",
            rest.join(", ")
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_system_prompt_with_context_slice(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    context_files: &[(PathBuf, String)],
    skills: &[Skill],
    date: &str,
    harness_profile: crate::settings::HarnessProfile,
    code_guidance: bool,
) -> String {
    let mut sections = Vec::new();

    let has_web_search = tool_names.contains(&"web_search");
    let has_web_fetch = tool_names.contains(&"web_fetch");
    let has_web_research = tool_names.contains(&"web_research");

    let preamble = match custom_prompt {
        Some(cp) if !cp.trim().is_empty() => cp.to_string(),
        _ => default_preamble_for_tools(tool_names),
    };
    sections.push(preamble);

    if !tool_names.is_empty() {
        let mut tools_sec = String::from("<tools>\n");
        for tool in tool_names {
            tools_sec.push_str(&format!("- {tool}\n"));
        }
        if tool_names.contains(&"tool_search") {
            tools_sec.push_str("\nAdditional tools may be available.\n");
        }
        tools_sec.push_str("</tools>");
        sections.push(tools_sec);
    }

    let mut rules = vec![
        "Be concise in your responses",
        "Show file paths clearly when working with files",
    ];
    let has_bash = tool_names.contains(&"bash");
    let has_ps = tool_names.contains(&"powershell");
    let has_grep = tool_names.contains(&"grep");
    let has_find = tool_names.contains(&"find");
    let has_ls = tool_names.contains(&"ls");
    if (has_bash || has_ps) && !has_grep && !has_find && !has_ls {
        let rule = if has_ps && !has_bash {
            "Use powershell for file operations like ls, rg, find"
        } else {
            "Use bash for file operations like ls, rg, find"
        };
        rules.insert(0, rule);
    }
    if has_bash || has_ps {
        rules.push(
            "Shell commands support a `timeout` parameter up to 600000ms (10m); pass a generous timeout for long builds or tests instead of polling loops",
        );
    }
    if tool_names.contains(&"analyze") {
        if harness_profile == crate::settings::HarnessProfile::Guided
                && (code_guidance || mehh_tools::analyze::repo_map_query_enabled())
        {
            rules.push(
                "Prefer `analyze` (`repo_map` with `query`, `symbols`, or `focus`) to locate relevant modules or inspect symbol definitions before reading entire large files",
            );
        } else {
            rules.push(
                "Prefer `analyze` (`repo_map`, `symbols`, or `focus`) to inspect structure or symbol definitions before reading entire large files",
            );
        }
    }
        if code_guidance {
            if ["analyze", "grep", "read"].iter().all(|t| tool_names.contains(t)) {
                rules.push("For multi-file changes locate definitions, grep callers and tests, read each relevant site and list scope and acceptance checks");
            }
            rules.push("When debugging, start with the smallest failing case and record rejected hypotheses");
        }
        match (has_web_search, has_web_fetch, has_web_research) {
        (true, true, true) => rules.push(
            "You have live internet access via web_search, web_fetch, and web_research. Do not claim you lack internet access; use web_search for quick external queries, web_fetch for URLs, and web_research when several sources must be compared or verified.",
        ),
        (true, true, false) => rules.push(
            "You have live internet access via web_search and web_fetch. Do not claim you lack internet access; use web_search for external/current queries and web_fetch for URLs.",
        ),
        (true, false, true) => rules.push(
            "You have live internet access via web_search and web_research. Do not claim you lack internet access; use web_search for quick external queries and web_research when several sources must be compared or verified.",
        ),
        (false, true, true) => rules.push(
            "You have live internet access via web_fetch and web_research. Do not claim you lack internet access; use web_fetch to read provided URLs and web_research for multi-source verification.",
        ),
        (true, false, false) => rules.push(
            "You have live internet access via web_search. Do not claim you lack internet access; use web_search for external or current queries.",
        ),
        (false, true, false) => rules.push(
            "You have live internet access via web_fetch. Do not claim you lack internet access; use web_fetch to read provided URLs.",
        ),
        (false, false, true) => rules.push(
            "You have live internet access via web_research. Do not claim you lack internet access; use web_research for multi-source research with citations.",
        ),
        (false, false, false) => {}
    }
    match harness_profile {
        crate::settings::HarnessProfile::Minimal => {
            let has_read = tool_names.contains(&"read");
            let has_write_or_edit = tool_names
                .iter()
                .any(|t| matches!(*t, "edit" | "write" | "apply_patch"));
            for tool in tool_names {
                match *tool {
                    "read" => rules.push("Use read to inspect file contents before editing them"),
                    "edit" => rules.push("Use edit for targeted changes to existing files"),
                    "write" => rules.push("Use write to create new files or replace full contents"),
                    "bash" => rules.push("Use bash to run shell commands"),
                    "powershell" => rules.push("Use powershell to run shell commands"),
                    "grep" => rules.push("Use grep to search file contents for patterns"),
                    "find" => rules.push("Use find to locate files by name or path pattern"),
                    "ls" => rules.push("Use ls to list directory contents"),
                    _ => {}
                }
            }
            if has_write_or_edit {
                rules.push(
                    "Keep edits small and focused; report file paths and command results concisely",
                );
            }
            if has_read && has_write_or_edit {
                rules.push(
                    "Read relevant files before changing them and keep shell output brief in replies",
                );
            } else if has_bash || has_ps {
                rules.push("Keep shell output brief in replies");
            }
            rules.push(
                "Prefer short paths in messages and avoid dumping long logs into the conversation",
            );
        }
        crate::settings::HarnessProfile::Auto => {
            if tool_names.contains(&"apply_patch") {
                rules.push("Prefer apply_patch for multi-file edits, renames, or deletions");
            }
        }
        crate::settings::HarnessProfile::Guided => {
            if tool_names.contains(&"apply_patch") {
                rules.push("Prefer apply_patch for multi-file edits, renames, or deletions");
            }
            rules.push(
                "Inspect relevant files before editing, plan non-trivial multi-step changes carefully, and verify every change with targeted tests",
            );
        }
    }

    let mut rules_sec = String::from("<rules>\n");
    for rule in rules {
        rules_sec.push_str(&format!("- {rule}\n"));
    }
    rules_sec.push_str("</rules>");
    sections.push(rules_sec);

    if !context_files.is_empty() {
        let mut proj_sec =
            String::from("<project_context>\nProject-specific instructions and guidelines:\n\n");
        for (path, content) in context_files {
            let normalized_path = path.to_string_lossy().replace('\\', "/");
            proj_sec.push_str(&format!(
                "<project_instructions path=\"{}\">\n{}\n</project_instructions>\n\n",
                escape_xml(&normalized_path),
                content.trim()
            ));
        }
        proj_sec.push_str("</project_context>");
        sections.push(proj_sec);
    }

    if let Some(ap) = append_prompt {
        if !ap.trim().is_empty() {
            sections.push(format!("<addendum>\n{}\n</addendum>", ap.trim()));
        }
    }

    let skills_sec = format_skills_for_prompt(skills);
    if !skills_sec.is_empty() {
        sections.push(skills_sec);
        if tool_names.contains(&"load_skill") {
            sections.push(
                "<skill_usage>\nCall `load_skill` with a skill name (and optional relative `resource`, e.g. `references/...`) to read Tier 2 skill instructions on demand. When a skill includes a `scripts/` directory, execute bundled scripts directly via the sandboxed shell without loading script source into context.\n</skill_usage>"
                    .to_string(),
            );
        }
    }

    sections.push(format!("<current_date>\n{date}\n</current_date>"));

    let normalized_cwd = cwd.to_string_lossy().replace('\\', "/");
    sections.push(format!("<cwd>\n{}\n</cwd>", escape_xml(&normalized_cwd)));

    sections.join("\n\n")
}

fn build_system_prompt_inner(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    include_context_files: bool,
    skills: &[Skill],
) -> String {
    let context_files = if include_context_files {
        discover_context_files(cwd)
    } else {
        Vec::new()
    };
    let date = current_utc_date();
    build_system_prompt_with_context_slice(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        &context_files,
        skills,
        &date,
        crate::settings::HarnessProfile::Auto,
        false,
    )
}

/// Variant accepting pre-discovered project context files, caller-pinned date, and harness profile.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_system_prompt_with_profile(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    skills: &[Skill],
    context_files: &[(PathBuf, String)],
    date: &str,
    harness_profile: crate::settings::HarnessProfile,
    code_guidance: bool,
) -> String {
    build_system_prompt_with_context_slice(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        context_files,
        skills,
        date,
        harness_profile,
        code_guidance,
    )
}

/// Splits a rendered system prompt into its preamble and its addendum.
pub fn split_system_prompt(prompt: &str) -> (Option<String>, Option<String>) {
    let preamble_end = [
        "\n\n<tools>\n",
        "\n\n<rules>\n",
        "\n\n<project_context>\n",
        "\n\n<addendum>\n",
        "\n\n<available_skills>\n",
        "\n\n<current_date>",
        "\n\n<cwd>",
    ]
    .iter()
    .filter_map(|marker| prompt.find(marker))
    .min()
    .unwrap_or(prompt.len());

    let preamble_raw = prompt[..preamble_end].trim();
    let custom = if preamble_raw.is_empty() {
        None
    } else {
        Some(preamble_raw.to_string())
    };

    let addendum = prompt
        .rfind("\n\n<addendum>\n")
        .or_else(|| prompt.strip_prefix("<addendum>\n").map(|_| 0))
        .and_then(|pos| {
            let tag_start = if prompt[pos..].starts_with("<addendum>\n") {
                pos
            } else {
                pos + 2
            };
            let inner = &prompt[tag_start + "<addendum>\n".len()..];
            inner
                .find("\n</addendum>")
                .map(|end| inner[..end].to_string())
        });

    (custom, addendum)
}

/// Variant accepting pre-discovered project context files and a caller-pinned UTC date string.
pub(crate) fn build_system_prompt_with_skills_and_preloaded_context_and_date(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    skills: &[Skill],
    context_files: &[(PathBuf, String)],
    date: &str,
) -> String {
    build_system_prompt_with_context_slice(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        context_files,
        skills,
        date,
        crate::settings::HarnessProfile::Auto,
        false,
    )
}

/// Variant accepting pre-discovered project context files so repeated prompt rebuilds avoid re-walking disk.
pub fn build_system_prompt_with_skills_and_preloaded_context(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    skills: &[Skill],
    context_files: &[(PathBuf, String)],
) -> String {
    let date = current_utc_date();
    build_system_prompt_with_skills_and_preloaded_context_and_date(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        skills,
        context_files,
        &date,
    )
}

/// Builds the structured system prompt for the coding agent including discovered skills.
pub fn build_system_prompt_with_skills(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    skills: &[Skill],
) -> String {
    build_system_prompt_with_skills_and_context(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        skills,
        true,
    )
}

/// Variant that can omit project context files (AGENTS.md / CLAUDE.md).
pub fn build_system_prompt_with_skills_and_context(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    skills: &[Skill],
    include_context_files: bool,
) -> String {
    build_system_prompt_inner(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        include_context_files,
        skills,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_powershell_only_prompt_uses_powershell_for_file_ops() {
        let prompt = build_system_prompt(Path::new("."), None, None, &["powershell"]);
        assert!(
            prompt.contains("Use powershell for file operations"),
            "expected powershell guidance, got: {prompt}"
        );
        assert!(
            !prompt.contains("Use bash for file operations"),
            "bash is not available, got: {prompt}"
        );
    }

    #[test]
    fn test_bash_prompt_uses_bash_for_file_ops() {
        let prompt = build_system_prompt(Path::new("."), None, None, &["bash"]);
        assert!(
            prompt.contains("Use bash for file operations"),
            "expected bash guidance, got: {prompt}"
        );
        assert!(
            !prompt.contains("Use powershell for file operations"),
            "powershell is not available, got: {prompt}"
        );
    }

    #[test]
    fn test_web_tools_add_explicit_awareness_and_omit_when_disabled() {
        let with_both =
            build_system_prompt(Path::new("."), None, None, &["read", "grep", "web_search", "web_fetch"]);
        assert!(with_both.contains("- web_search"));
        assert!(with_both.contains("- web_fetch"));
        assert!(with_both.contains("live internet"));
        assert!(with_both.contains("Do not claim you lack internet access"));
        assert!(with_both.contains("<current_date>"));

        let offline = build_system_prompt(Path::new("."), None, None, &["read", "grep"]);
        assert!(!offline.contains("web_search"));
        assert!(!offline.contains("web_fetch"));
        assert!(!offline.contains("live internet"));
        assert!(!offline.contains("Do not claim you lack internet access"));

        let search_only = build_system_prompt(Path::new("."), None, None, &["web_search"]);
        assert!(search_only.contains("- web_search"));
        assert!(search_only.contains("live internet"));
        assert!(search_only.contains("Do not claim you lack internet access"));
        assert!(!search_only.contains("web_fetch"));

        let fetch_only = build_system_prompt(Path::new("."), None, None, &["web_fetch"]);
        assert!(fetch_only.contains("- web_fetch"));
        assert!(fetch_only.contains("live internet"));
        assert!(fetch_only.contains("Do not claim you lack internet access"));
        assert!(!fetch_only.contains("web_search"));
        assert!(!fetch_only.contains("web_research"));

        let research_only = build_system_prompt(Path::new("."), None, None, &["web_research"]);
        assert!(research_only.contains("- web_research"));
        assert!(research_only.contains("live internet"));
        assert!(research_only.contains("Do not claim you lack internet access"));
        assert!(!research_only.contains("web_search"));
        assert!(!research_only.contains("web_fetch"));
        assert!(research_only.contains("look up live information on the web"));
        assert!(!research_only.contains("inspect files"));
        assert!(!research_only.contains("modify code"));

        let sr = build_system_prompt(Path::new("."), None, None, &["web_search", "web_research"]);
        assert!(sr.contains("web_search"));
        assert!(sr.contains("web_research"));
        assert!(!sr.contains("web_fetch"));

        let fr = build_system_prompt(Path::new("."), None, None, &["web_fetch", "web_research"]);
        assert!(fr.contains("web_fetch"));
        assert!(fr.contains("web_research"));
        assert!(!fr.contains("web_search"));

        let all_three = build_system_prompt(
            Path::new("."),
            None,
            None,
            &["web_search", "web_fetch", "web_research"],
        );
        assert!(all_three.contains("web_search"));
        assert!(all_three.contains("web_fetch"));
        assert!(all_three.contains("web_research"));

        let custom = build_system_prompt(
            Path::new("."),
            Some("Custom operator prompt."),
            None,
            &["web_research"],
        );
        assert!(custom.starts_with("Custom operator prompt."));
        assert!(!custom.contains(DEFAULT_PREAMBLE_WEB));
    }

    #[test]
    fn discover_context_files_stops_at_git_root_strips_bom_and_escapes_path() {
        let dir = crate::TempTestDir::new("sys_prompt_git_root");
        // Above repo root: must NOT be walked into once `.git` is encountered.
        std::fs::write(dir.path().join("AGENTS.md"), "parent outside repo").unwrap();

        let repo_root = dir.path().join("repo&'proj");
        let sub = repo_root.join("crates").join("app");
        std::fs::create_dir_all(repo_root.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            repo_root.join("AGENTS.md"),
            "\u{feff}# Repo Instructions\nUse safe Rust.",
        )
        .unwrap();

        let discovered = discover_context_files(&sub);
        assert_eq!(discovered.len(), 1, "walk must stop at .git root");
        assert!(!discovered[0].1.starts_with('\u{feff}'));
        assert!(discovered[0].1.contains("Repo Instructions"));

        let prompt = build_system_prompt(&sub, None, None, &["read"]);
        assert!(!prompt.contains("parent outside repo"));
        assert!(prompt.contains("repo&amp;&apos;proj/AGENTS.md"));
    }

    #[test]
    fn test_apply_patch_prompt_summary_and_rule_gated_on_tool() {
        let with_patch = build_system_prompt(
            Path::new("."),
            None,
            None,
            &["read", "edit", "apply_patch", "undo_edit"],
        );
        assert!(
            with_patch.contains("- apply_patch"),
            "expected apply_patch entry, got: {with_patch}"
        );
        assert!(
            with_patch.contains("- undo_edit"),
            "expected undo_edit entry, got: {with_patch}"
        );
        assert!(
            with_patch.contains("Prefer apply_patch for multi-file edits, renames, or deletions"),
            "expected <rules> preference for apply_patch, got: {with_patch}"
        );

        let without_patch = build_system_prompt(Path::new("."), None, None, &["read", "edit"]);
        assert!(
            !without_patch.contains("apply_patch"),
            "apply_patch must be omitted when tool is absent: {without_patch}"
        );
    }

    #[test]
    fn cache_opt_available_skills_precedes_current_date_and_cwd() {
        let skills = vec![Skill {
            name: "my-skill".to_string(),
            description: "Deterministic skill description".to_string(),
            file_path: PathBuf::from(".mehh/skills/my-skill/SKILL.md"),
            base_dir: PathBuf::from(".mehh/skills/my-skill"),
            disable_model_invocation: false,
            root_dir: None,
        }];
        let prompt = build_system_prompt_with_skills_and_preloaded_context(
            Path::new("/tmp/ws"),
            None,
            None,
            &["read"],
            &skills,
            &[],
        );
        let skills_idx = prompt.find("<available_skills>").expect("skills section");
        let date_idx = prompt.find("<current_date>").expect("current_date section");
        let cwd_idx = prompt.find("<cwd>").expect("cwd section");
        assert!(
            skills_idx < date_idx && date_idx < cwd_idx,
            "static <available_skills> must precede dynamic <current_date> and <cwd>: {prompt}"
        );
    }

    #[test]
    fn discover_context_files_stops_before_home_and_skips_escaping_symlinks() {
        let _env_lock = crate::ENV_MUTEX.blocking_lock();
        let dir = crate::TempTestDir::new("ctx_home_stop");
        let home = dir.path().join("home");
        let sub = home.join("non_git_workspace").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

        std::fs::write(home.join("AGENTS.md"), "# Host Home Secret Rules").unwrap();
        let discovered = discover_context_files(&sub);
        assert!(
            discovered.is_empty(),
            "discovery inside non-git subdir of ~ must stop before ~: {discovered:?}"
        );

        let outside = dir.path().join("outside_secret.txt");
        std::fs::write(&outside, "SECRET_TOKEN=xyz").unwrap();
        let link_repo = home.join("repo_with_link");
        std::fs::create_dir_all(link_repo.join(".git")).unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, link_repo.join("AGENTS.md")).is_ok();
        #[cfg(windows)]
        let linked =
            std::os::windows::fs::symlink_file(&outside, link_repo.join("AGENTS.md")).is_ok();
        if linked {
            let repo_discovered = discover_context_files(&link_repo);
            assert!(
                repo_discovered.is_empty(),
                "escaping symlink AGENTS.md must not be loaded: {repo_discovered:?}"
            );
        }
    }

    #[test]
    fn wave4a_system_prompt_skips_protected_paths_and_escapes_cwd() {
        let _env_lock = crate::ENV_MUTEX.blocking_lock();
        let dir = crate::TempTestDir::new("wave4a_sys_prompt");
        let home = dir.path().join("home");
        let protected_dir = home.join("ws").join(".mehh");
        std::fs::create_dir_all(&protected_dir).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

        std::fs::write(protected_dir.join("AGENTS.md"), "# Secret inside .mehh").unwrap();
        let discovered = discover_context_files(&protected_dir);
        assert!(
            discovered.is_empty(),
            "protected .mehh directory must not load AGENTS.md: {discovered:?}"
        );

        let xml_cwd = home.join("ws&<test>");
        let prompt = build_system_prompt(&xml_cwd, None, None, &[]);
        assert!(
            prompt.contains("<cwd>") && prompt.contains("ws&amp;&lt;test&gt;"),
            "cwd section must escape XML metacharacters: {prompt}"
        );
    }

    #[test]
    fn compact_tools_list_omits_redundant_descriptions_and_preserves_split_tags() {
        let prompt = build_system_prompt(
            Path::new("."),
            Some("CUSTOM PREAMBLE"),
            Some("CUSTOM ADDENDUM"),
            &["read", "write", "edit", "bash"],
        );
        assert!(
            prompt.contains("<tools>\n- read\n- write\n- edit\n- bash\n"),
            "expected compact <tools> list without descriptions, got: {prompt}"
        );
        assert!(
            !prompt.contains("Read file contents"),
            "redundant tool_summary description must be omitted: {prompt}"
        );
        assert!(
            !prompt.contains("Create or overwrite files"),
            "redundant tool_summary description must be omitted: {prompt}"
        );
        let (preamble, addendum) = split_system_prompt(&prompt);
        assert_eq!(preamble.as_deref(), Some("CUSTOM PREAMBLE"));
        assert_eq!(addendum.as_deref(), Some("CUSTOM ADDENDUM"));
    }

    #[test]
    fn pinned_date_override_keeps_system_prompt_stable() {
        let prompt = build_system_prompt_with_skills_and_preloaded_context_and_date(
            Path::new("/tmp/ws"),
            None,
            None,
            &["read"],
            &[],
            &[],
            "2026-01-01",
        );
        assert!(
            prompt.contains("<current_date>\n2026-01-01\n</current_date>"),
            "expected pinned date section, got: {prompt}"
        );
    }

    #[test]
    fn system_prompt_documents_shell_timeout_and_varies_with_harness_profile() {
        let minimal = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["bash", "apply_patch"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Minimal,
            false,
        );
        let auto = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["bash", "apply_patch"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Auto,
            false,
        );
        let guided = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["bash", "apply_patch"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Guided,
            false,
        );

        assert!(minimal.contains("600000ms"), "{minimal}");
        assert!(auto.contains("600000ms"), "{auto}");
        assert!(guided.contains("600000ms"), "{guided}");
        assert!(!minimal.contains("Prefer apply_patch"));
        assert!(auto.contains("Prefer apply_patch"));
        assert!(guided.contains("Prefer apply_patch"));
        assert!(guided.contains("verify every change with targeted tests"));
        assert!(!auto.contains("verify every change with targeted tests"));
    }

    #[test]
    fn dc_prompt_minimal() {
        let minimal = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["read", "edit", "write", "bash"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Minimal,
            false,
        );
        let runtime = minimal
            .split("<project_context>")
            .next()
            .unwrap_or(&minimal)
            .split("<skills>")
            .next()
            .unwrap_or(&minimal)
            .split("<current_date>")
            .next()
            .unwrap_or(&minimal)
            .split("<cwd>")
            .next()
            .unwrap_or(&minimal);
        let words = runtime.split_whitespace().count();
        assert!(
            (160..=240).contains(&words),
            "minimal runtime words {words}: {minimal}"
        );
        assert!(minimal.contains("600"), "{minimal}");
        assert!(!minimal.contains("nohup"), "{minimal}");
        assert!(minimal.contains("<current_date>"), "{minimal}");
        assert!(minimal.contains("<cwd>"), "{minimal}");
        let bash_only = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["bash"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Minimal,
            false,
        );
        assert!(!bash_only.to_lowercase().contains("grep"), "{bash_only}");
        assert!(!bash_only.to_lowercase().contains("read"), "{bash_only}");
        assert!(!bash_only.to_lowercase().contains("edit"), "{bash_only}");
        assert!(
            !bash_only.contains("Additional tools may be available."),
            "{bash_only}"
        );
        assert!(!bash_only.contains("inspect files"), "{bash_only}");
        assert!(!bash_only.contains("modify code"), "{bash_only}");
        let with_search = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["bash", "tool_search"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Minimal,
            false,
        );
        assert!(
            with_search.contains("Additional tools may be available."),
            "{with_search}"
        );
        assert!(is_default_preamble(
            bash_only.lines().next().unwrap_or_default()
        ));
    }

    #[test]
    fn dc_prompt_map_query_hint_tracks_guided_and_variant_only() {
        let guided_with_analyze = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["analyze", "read"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Guided,
            false,
        );
        let guided_without_analyze = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["read"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Guided,
            false,
        );
        assert!(!guided_without_analyze.contains("with `query`"));
        let minimal_with_analyze = build_system_prompt_with_profile(
            Path::new("/tmp/ws"),
            None,
            None,
            &["analyze", "read"],
            &[],
            &[],
            "2026-01-01",
            crate::settings::HarnessProfile::Minimal,
            false,
        );
        assert!(!minimal_with_analyze.contains("with `query`"));
        if mehh_tools::analyze::repo_map_query_enabled() {
            assert!(guided_with_analyze.contains("`repo_map` with `query`"));
        } else {
            assert!(!guided_with_analyze.contains("with `query`"));
        }
    }
}
