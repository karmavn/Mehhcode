//! System prompt construction and project instruction file discovery.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::skills::{
    escape_xml, format_skills_for_prompt, read_bounded_utf8_file, Skill, MAX_MARKDOWN_FILE_BYTES,
};

fn tool_summary(name: &str) -> Option<&'static str> {
    match name {
        "read" => Some("Read file contents"),
        "write" => Some("Create or overwrite files"),
        "edit" => Some("Apply targeted edits to files"),
        "apply_patch" => {
            Some("Apply multi-file additions, edits, renames, and deletions atomically in one patch")
        }
        "undo_edit" => Some("Revert the last edit to a file or the last edit transaction"),
        "bash" => Some("Run shell commands"),
        "powershell" => Some("Run PowerShell commands"),
        "grep" => Some("Search text inside local workspace files"),
        "find" => Some("Find files by path or glob in the local workspace"),
        "ls" => Some("List files and directories in the local workspace"),
        "analyze" => Some("Inspect code structure and symbols in the local workspace"),
        "web_search" => Some(
            "Search the live internet for real-time info, docs, news, weather, releases, and external projects",
        ),
        "web_fetch" => {
            Some("Fetch and read content from a public HTTP/HTTPS URL as markdown, text, or HTML")
        }
        "subagent" => Some("Delegate focused subtasks to child agents"),
        "todo" => Some("Track multi-step tasks and progress"),
        "codemode" => Some(
            "Execute multi-tool workflows and discover deferred MCP tools via sandboxed JavaScript",
        ),
        "tool_search" => Some("Discover deferred MCP tools by keyword"),
        _ => None,
    }
}

fn current_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (year, m, d) = crate::session::civil_date_from_unix_days(days);
    format!("{year:04}-{m:02}-{d:02}")
}

fn format_lexical_project_key(abs: &Path) -> String {
    let raw = abs.to_string_lossy();
    let stripped = crate::settings::strip_windows_verbatim_prefix(&raw);
    let mut normalized = stripped.replace('\\', "/");

    while normalized.len() > 1 && normalized.ends_with('/') {
        // Keep drive roots like "C:/" intact.
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }

    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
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
                    if format_lexical_project_key(&current) == format_lexical_project_key(&canon) {
                        known_canonical = canon.parent().map(Path::to_path_buf);
                    }
                    Some(canon)
                }
                Err(_) => {
                    if let Some(ref hk) = home_key {
                        if format_lexical_project_key(&current) == *hk {
                            break;
                        }
                    }
                    None
                }
            },
        };
        if let Some(canon_dir) = canon_dir_opt {
            if let Some(ref hk) = home_key {
                if format_lexical_project_key(&canon_dir) == *hk {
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
                    if meta.file_type().is_symlink() {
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

const DEFAULT_PREAMBLE_BASIC: &str = "You are a coding assistant running inside mehh, a coding agent harness. Help users inspect files, run commands, and modify code.";
const DEFAULT_PREAMBLE_WEB: &str = "You are a coding assistant running inside mehh, a coding agent harness. Help users inspect files, run commands, modify code, and look up live information on the web using your enabled web tools.";

pub(crate) fn is_default_preamble(preamble: &str) -> bool {
    let trimmed = preamble.trim();
    trimmed == DEFAULT_PREAMBLE_BASIC || trimmed == DEFAULT_PREAMBLE_WEB
}

fn build_system_prompt_with_context_slice(
    cwd: &Path,
    custom_prompt: Option<&str>,
    append_prompt: Option<&str>,
    tool_names: &[&str],
    context_files: &[(PathBuf, String)],
    skills: &[Skill],
) -> String {
    let mut sections = Vec::new();

    let has_web_search = tool_names.contains(&"web_search");
    let has_web_fetch = tool_names.contains(&"web_fetch");

    let preamble = match custom_prompt {
        Some(cp) if !cp.trim().is_empty() => cp.to_string(),
        _ if has_web_search || has_web_fetch => DEFAULT_PREAMBLE_WEB.to_string(),
        _ => DEFAULT_PREAMBLE_BASIC.to_string(),
    };
    sections.push(preamble);

    if !tool_names.is_empty() {
        let mut tools_sec = String::from("<tools>\n");
        for tool in tool_names {
            if let Some(desc) = tool_summary(tool) {
                tools_sec.push_str(&format!("- {tool}: {desc}\n"));
            } else {
                tools_sec.push_str(&format!("- {tool}\n"));
            }
        }
        tools_sec.push_str("\nAdditional tools may be available.\n</tools>");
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
    if has_web_search && has_web_fetch {
        rules.push("You have live internet access through web_search and web_fetch. Do not claim you lack internet access or cannot look up current information.");
        rules.push("Use web_search for real-time or external queries (weather, news, latest library/tool releases, external open-source projects, documentation outside this workspace); use grep, find, and ls only for files inside the local workspace.");
        rules.push("Use web_fetch to read the full content of specific URLs provided by the user or returned by web_search.");
    } else if has_web_search {
        rules.push("You have live internet search through web_search. Do not claim you lack internet access; use web_search for real-time or external queries (weather, news, latest releases, external projects, documentation) instead of searching only local workspace files.");
    } else if has_web_fetch {
        rules.push("You can fetch live web pages through web_fetch. Use web_fetch whenever the user provides a URL or asks you to inspect a webpage.");
    }
    if tool_names.contains(&"apply_patch") {
        rules.push("Prefer apply_patch for multi-file edits, renames, or deletions; use edit for small single-file replacements");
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
    }

    sections.push(format!("<current_date>\n{}\n</current_date>", current_utc_date()));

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
    build_system_prompt_with_context_slice(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        &context_files,
        skills,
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
    build_system_prompt_with_context_slice(
        cwd,
        custom_prompt,
        append_prompt,
        tool_names,
        context_files,
        skills,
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
        assert!(with_both.contains("web_search:"));
        assert!(with_both.contains("web_fetch:"));
        assert!(with_both.contains("live internet"));
        assert!(with_both.contains("Do not claim you lack internet access"));
        assert!(with_both.contains("<current_date>"));

        let offline = build_system_prompt(Path::new("."), None, None, &["read", "grep"]);
        assert!(!offline.contains("web_search"));
        assert!(!offline.contains("web_fetch"));
        assert!(!offline.contains("live internet"));

        let search_only = build_system_prompt(Path::new("."), None, None, &["web_search"]);
        assert!(search_only.contains("web_search:"));
        assert!(search_only.contains("live internet"));
        assert!(!search_only.contains("web_fetch"));

        let fetch_only = build_system_prompt(Path::new("."), None, None, &["web_fetch"]);
        assert!(fetch_only.contains("web_fetch:"));
        assert!(!fetch_only.contains("web_search"));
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
            with_patch.contains("- apply_patch:"),
            "expected apply_patch summary, got: {with_patch}"
        );
        assert!(
            with_patch.contains("- undo_edit:") && with_patch.contains("transaction"),
            "expected updated undo_edit summary mentioning transaction, got: {with_patch}"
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
}
