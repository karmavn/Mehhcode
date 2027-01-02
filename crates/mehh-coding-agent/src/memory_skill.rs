//! Evidence-backed project memory (`MOIM.md`) and reusable skill (`SKILL.md`) writer tool.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_sandbox::SandboxPolicy;

pub const MAX_MOIM_BYTES: usize = 8192;
const MAX_EXISTING_MOIM_READ_BYTES: usize = 32 * 1024;
const MAX_SECTION_CHARS: usize = 120;
const MAX_SKILL_DESC_CHARS: usize = 300;
const MAX_SKILL_BODY_BYTES: usize = crate::load_skill::MAX_LOAD_SKILL_BYTES;

/// Tool for persisting evidence-backed rules into `<cwd>/.mehh/MOIM.md` and
/// reusable workflows into project or global `SKILL.md` files.
pub struct MemorySkillTool {
    cwd: PathBuf,
    trusted: bool,
    sandbox_config: mehh_tools::SharedSandboxConfig,
    moim_file_cache: Arc<Mutex<crate::todo::MoimFileCache>>,
    skills_dirty: Arc<AtomicBool>,
}

impl MemorySkillTool {
    pub(crate) fn new(
        cwd: PathBuf,
        trusted: bool,
        sandbox_config: mehh_tools::SharedSandboxConfig,
        moim_file_cache: Arc<Mutex<crate::todo::MoimFileCache>>,
        skills_dirty: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cwd,
            trusted,
            sandbox_config,
            moim_file_cache,
            skills_dirty,
        }
    }

    pub fn new_standalone(
        cwd: PathBuf,
        trusted: bool,
        sandbox_config: mehh_tools::SharedSandboxConfig,
    ) -> Self {
        Self::new(
            cwd,
            trusted,
            sandbox_config,
            Arc::new(Mutex::new(crate::todo::MoimFileCache::new())),
            Arc::new(AtomicBool::new(false)),
        )
    }
}

fn is_valid_skill_slug(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    first_ok
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Safely creates `base_root/<rel_dirs...>` without calling `is_link_entry` on
/// non-existent path components, verifies canonical containment inside `base_root`,
/// and checks that an existing target file is neither a symlink/reparse point nor a directory.
fn prepare_safe_target_file(
    base_root: &Path,
    rel_dirs: &[&str],
    file_name: &str,
) -> Result<PathBuf, String> {
    if crate::skills::is_link_entry(base_root) {
        return Err(format!(
            "Refusing symlinked base directory '{}'",
            base_root.display()
        ));
    }
    let canon_base = std::fs::canonicalize(base_root).map_err(|e| {
        format!(
            "Failed resolving base directory '{}': {e}",
            base_root.display()
        )
    })?;
    if !canon_base.is_dir() {
        return Err(format!(
            "Base path '{}' is not a directory",
            base_root.display()
        ));
    }

    let mut cursor = base_root.to_path_buf();
    for comp in rel_dirs {
        cursor.push(comp);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if crate::skills::is_link_entry(&cursor) || !meta.is_dir() {
                    return Err(format!(
                        "Refusing unsafe or symlinked directory entry '{}'",
                        cursor.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(e) => {
                return Err(format!(
                    "Failed inspecting directory '{}': {e}",
                    cursor.display()
                ));
            }
        }
    }

    let mut target_dir = base_root.to_path_buf();
    for comp in rel_dirs {
        target_dir.push(comp);
    }
    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("Failed creating directory '{}': {e}", target_dir.display()))?;
    if crate::skills::is_link_entry(&target_dir) {
        return Err(format!(
            "Refusing symlinked target directory '{}'",
            target_dir.display()
        ));
    }
    let canon_dir = std::fs::canonicalize(&target_dir).map_err(|e| {
        format!(
            "Failed resolving target directory '{}': {e}",
            target_dir.display()
        )
    })?;
    if !canon_dir.is_dir() || !canon_dir.starts_with(&canon_base) {
        return Err(format!(
            "Target directory '{}' escaped base directory",
            target_dir.display()
        ));
    }

    let target_file = canon_dir.join(file_name);
    match std::fs::symlink_metadata(&target_file) {
        Ok(meta) => {
            if crate::skills::is_link_entry(&target_file) || !meta.is_file() {
                return Err(format!(
                    "Refusing unsafe or symlinked target file '{}'",
                    target_file.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Failed inspecting target file '{}': {e}",
                target_file.display()
            ));
        }
    }

    Ok(target_file)
}

fn parse_moim_sections(raw: &str) -> (String, Vec<(String, String)>) {
    let clean = mehh_ai::strip_utf8_bom(raw);
    let mut preamble_lines: Vec<&str> = Vec::new();
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();

    for line in clean.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            let heading = rest.trim().to_string();
            if !heading.is_empty() {
                sections.push((heading, Vec::new()));
                continue;
            }
        }
        if let Some((_, body_lines)) = sections.last_mut() {
            body_lines.push(line);
        } else {
            preamble_lines.push(line);
        }
    }

    let preamble = preamble_lines.join("\n").trim().to_string();
    let parsed_sections = sections
        .into_iter()
        .map(|(h, lines)| (h, lines.join("\n").trim().to_string()))
        .collect();
    (preamble, parsed_sections)
}

fn render_moim(preamble: &str, sections: &[(String, String)]) -> String {
    let mut out = String::new();
    if !preamble.trim().is_empty() {
        out.push_str(preamble.trim());
        if !sections.is_empty() {
            out.push_str("\n\n");
        }
    }
    for (idx, (heading, body)) in sections.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        out.push_str("## ");
        out.push_str(heading.trim());
        out.push('\n');
        if !body.trim().is_empty() {
            out.push_str(body.trim());
        }
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn read_existing_moim(path: &Path) -> Result<String, String> {
    match std::fs::File::open(path) {
        Ok(file) => {
            let mut buf = Vec::new();
            file.take((MAX_EXISTING_MOIM_READ_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|e| format!("Failed reading MOIM.md: {e}"))?;
            if buf.len() > MAX_EXISTING_MOIM_READ_BYTES {
                return Err(format!(
                    "Existing MOIM.md exceeds {} bytes; please clean it up before editing.",
                    MAX_EXISTING_MOIM_READ_BYTES
                ));
            }
            String::from_utf8(buf).map_err(|e| format!("Existing MOIM.md is not valid UTF-8: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("Failed opening MOIM.md: {e}")),
    }
}

enum SaveMemoryAction {
    Upsert { content: String, evidence: String },
    Delete,
}

fn execute_save_memory(
    cwd: &Path,
    section: &str,
    action: SaveMemoryAction,
) -> Result<String, String> {
    let target_file = prepare_safe_target_file(cwd, &[".mehh"], "MOIM.md")?;
    crate::file_lock::with_file_lock(&target_file, || {
        let existing = read_existing_moim(&target_file).map_err(anyhow::Error::msg)?;
        let (preamble, mut sections) = parse_moim_sections(&existing);

        let verb = match action {
            SaveMemoryAction::Upsert { content, evidence } => {
                let entry = format!("{content}\n\n_Evidence: {evidence}_");
                if let Some((_, existing_body)) = sections
                    .iter_mut()
                    .find(|(h, _)| h.trim().eq_ignore_ascii_case(section))
                {
                    *existing_body = entry;
                    "updated"
                } else {
                    sections.push((section.to_string(), entry));
                    "added"
                }
            }
            SaveMemoryAction::Delete => {
                let prev_len = sections.len();
                sections.retain(|(h, _)| !h.trim().eq_ignore_ascii_case(section));
                if sections.len() == prev_len {
                    anyhow::bail!("Section '{section}' not found in MOIM.md");
                }
                "deleted"
            }
        };

        let rendered = render_moim(&preamble, &sections);
        if rendered.len() > MAX_MOIM_BYTES {
            anyhow::bail!(
                "MOIM.md would be {} bytes, exceeding MAX_MOIM_BYTES ({MAX_MOIM_BYTES}). Use action='delete' to prune obsolete sections before saving.",
                rendered.len()
            );
        }

        crate::settings::write_file_atomic(&target_file, rendered.as_bytes(), false)
            .map_err(|e| anyhow::anyhow!("Failed writing MOIM.md: {e}"))?;

        Ok(format!(
            "Memory section '{section}' {verb} in .mehh/MOIM.md ({} bytes / {MAX_MOIM_BYTES} max).",
            rendered.len()
        ))
    })
    .map_err(|e| format!("{e:#}"))
}

fn execute_save_skill(
    cwd: &Path,
    name: &str,
    description: &str,
    body: &str,
    scope: &str,
) -> Result<String, String> {
    let doc = format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n");
    if doc.len() > crate::load_skill::MAX_LOAD_SKILL_BYTES {
        return Err(format!(
            "Rendered SKILL.md ({} bytes) exceeds MAX_LOAD_SKILL_BYTES ({})",
            doc.len(),
            crate::load_skill::MAX_LOAD_SKILL_BYTES
        ));
    }
    let (fm, parsed_body) = crate::skills::parse_frontmatter(&doc);
    if fm.get("name").map(String::as_str) != Some(name)
        || fm.get("description").map(String::as_str) != Some(description)
        || parsed_body.trim().is_empty()
    {
        return Err("Skill frontmatter validation failed: name/description/body could not roundtrip safely".to_string());
    }

    let target_file = match scope {
        "project" => prepare_safe_target_file(cwd, &[".mehh", "skills", name], "SKILL.md")?,
        "global" => {
            let home = crate::user_home_dir()
                .ok_or_else(|| "Failed to determine user home directory".to_string())?;
            prepare_safe_target_file(&home, &[".mehh", "agent", "skills", name], "SKILL.md")?
        }
        other => {
            return Err(format!(
                "Invalid 'scope' '{other}'; expected 'project' or 'global'"
            ));
        }
    };

    crate::settings::write_file_atomic(&target_file, doc.as_bytes(), false)
        .map_err(|e| format!("Failed writing SKILL.md: {e}"))?;

    Ok(format!(
        "Saved skill '{name}' ({scope}) to {}.",
        target_file.display()
    ))
}

#[async_trait]
impl AgentTool for MemorySkillTool {
    fn name(&self) -> &str {
        "memory_skill"
    }

    fn description(&self) -> &str {
        "Persist evidence-backed project conventions/notes to `<cwd>/.mehh/MOIM.md` (`save_memory`, capped at 8192 bytes) or save reusable skills to `SKILL.md` (`save_skill`). Requires trusted workspace and non-ReadOnly sandbox (`scope: \"global\"` requires `DangerFullAccess`)."
    }

    fn parameters(&self) -> Value {
        // CRITICAL: Never add a field named "path" so SecurityInspector's `.mehh` guard on
        // generic file-path tools does not conflict with memory_skill's whitelisted writes.
        json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["save_memory", "save_skill"],
                    "description": "Operation: 'save_memory' (update/delete MOIM.md section) or 'save_skill' (write validated SKILL.md)."
                },
                "action": {
                    "type": "string",
                    "enum": ["upsert", "delete"],
                    "description": "For save_memory: 'upsert' (default) or 'delete'."
                },
                "section": {
                    "type": "string",
                    "description": "For save_memory: single-line section heading."
                },
                "content": {
                    "type": "string",
                    "description": "For save_memory upsert: concise rule/fact content."
                },
                "evidence": {
                    "type": "string",
                    "description": "For save_memory upsert: required short verification evidence (e.g., passing command/test or observed file proof)."
                },
                "name": {
                    "type": "string",
                    "description": "For save_skill: lowercase slug matching ^[a-z0-9][a-z0-9_-]{0,63}$."
                },
                "description": {
                    "type": "string",
                    "description": "For save_skill: single-line description without newlines or '---'."
                },
                "body": {
                    "type": "string",
                    "description": "For save_skill: markdown skill instructions."
                },
                "scope": {
                    "type": "string",
                    "enum": ["project", "global"],
                    "description": "For save_skill: 'project' (default, .mehh/skills/<name>/SKILL.md) or 'global' (~/.mehh/agent/skills/<name>/SKILL.md, requires DangerFullAccess sandbox)."
                }
            },
            "required": ["operation"]
        })
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        _cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        // Fail closed for ALL operations and ALL scopes when project is untrusted.
        if !self.trusted {
            return Err("Untrusted workspace: memory_skill is disabled for both project and global scopes until the project is trusted.".to_string());
        }
        let policy = mehh_ai::read_recover(&self.sandbox_config).policy;
        if policy == SandboxPolicy::ReadOnly {
            return Err("Sandbox policy is ReadOnly: memory_skill mutations are disabled.".to_string());
        }

        let op = params
            .get("operation")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing required 'operation' parameter".to_string())?
            .to_ascii_lowercase();

        let cwd = self.cwd.clone();
        match op.as_str() {
            "save_memory" => {
                let action_str = match params.get("action") {
                    None | Some(Value::Null) => "upsert".to_string(),
                    Some(v) => v
                        .as_str()
                        .map(str::trim)
                        .ok_or_else(|| "Invalid 'action': expected a string".to_string())?
                        .to_ascii_lowercase(),
                };
                let raw_section = params
                    .get("section")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().trim_start_matches('#').trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "save_memory requires a non-empty 'section'".to_string())?;
                if raw_section.contains(['\r', '\n', '\0']) || raw_section.chars().count() > MAX_SECTION_CHARS {
                    return Err("Invalid 'section': must be a single line under 120 characters".to_string());
                }
                let section = raw_section.to_string();

                let action = match action_str.as_str() {
                    "upsert" => {
                        let content = params
                            .get("content")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.contains('\0'))
                            .ok_or_else(|| {
                                "save_memory upsert requires non-empty 'content'".to_string()
                            })?
                            .to_string();
                        if content.lines().any(|l| l.trim_start().starts_with("## ")) {
                            return Err("Invalid 'content': must not inject nested '## ' section headers".to_string());
                        }
                        let evidence = params
                            .get("evidence")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
                            .ok_or_else(|| {
                                "save_memory upsert requires single-line verification 'evidence' (e.g., passing command or observed proof)".to_string()
                            })?
                            .to_string();
                        SaveMemoryAction::Upsert { content, evidence }
                    }
                    "delete" => SaveMemoryAction::Delete,
                    other => {
                        return Err(format!(
                            "Invalid 'action' '{other}'; expected 'upsert' or 'delete'"
                        ));
                    }
                };

                let section_label = section.clone();
                let msg = tokio::task::spawn_blocking(move || {
                    execute_save_memory(&cwd, &section, action)
                })
                .await
                .map_err(|e| format!("memory_skill save_memory task failed: {e}"))??;

                mehh_ai::lock_recover(&self.moim_file_cache).invalidate();

                let mut res = AgentToolResult::text(msg);
                res.details = Some(json!({
                    "operation": "save_memory",
                    "action": action_str,
                    "section": section_label,
                }));
                Ok(res)
            }
            "save_skill" => {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| is_valid_skill_slug(s))
                    .ok_or_else(|| {
                        "Invalid 'name': expected lowercase slug matching ^[a-z0-9][a-z0-9_-]{0,63}$".to_string()
                    })?
                    .to_string();
                let desc = params
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "save_skill requires non-empty 'description'".to_string())?;
                if desc.contains(['\r', '\n', '\0'])
                    || desc.contains("---")
                    || desc.starts_with(['"', '\''])
                    || desc.ends_with(['"', '\''])
                    || desc.chars().count() > MAX_SKILL_DESC_CHARS
                {
                    return Err("Invalid 'description': must be a single line <= 300 chars without newlines, '---', or wrapping quotes".to_string());
                }
                let description = desc.to_string();

                let body = params
                    .get("body")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .ok_or_else(|| "save_skill requires non-empty 'body'".to_string())?;
                if body.len() > MAX_SKILL_BODY_BYTES {
                    return Err(format!(
                        "Skill body exceeds MAX_SKILL_BODY_BYTES ({MAX_SKILL_BODY_BYTES})"
                    ));
                }
                let body = body.to_string();

                let scope = match params.get("scope") {
                    None | Some(Value::Null) => "project".to_string(),
                    Some(v) => v
                        .as_str()
                        .map(str::trim)
                        .ok_or_else(|| "Invalid 'scope': expected 'project' or 'global'".to_string())?
                        .to_ascii_lowercase(),
                };
                if !matches!(scope.as_str(), "project" | "global") {
                    return Err(format!(
                        "Invalid 'scope' '{scope}'; expected 'project' or 'global'"
                    ));
                }
                if scope == "global" && policy != SandboxPolicy::DangerFullAccess {
                    return Err(
                        "Sandbox policy restricts writes to the workspace: memory_skill save_skill(scope=\"global\") requires DangerFullAccess; use scope=\"project\" instead."
                            .to_string(),
                    );
                }

                let name_label = name.clone();
                let scope_label = scope.clone();
                let msg = tokio::task::spawn_blocking(move || {
                    execute_save_skill(&cwd, &name, &description, &body, &scope)
                })
                .await
                .map_err(|e| format!("memory_skill save_skill task failed: {e}"))??;

                self.skills_dirty.store(true, Ordering::Release);

                let mut res = AgentToolResult::text(msg);
                res.details = Some(json!({
                    "operation": "save_skill",
                    "name": name_label,
                    "scope": scope_label,
                }));
                Ok(res)
            }
            other => Err(format!(
                "Invalid 'operation' '{other}'; expected 'save_memory' or 'save_skill'"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_sandbox::SandboxConfig;

    fn make_tool(cwd: &Path, trusted: bool, policy: SandboxPolicy) -> (MemorySkillTool, Arc<Mutex<crate::todo::MoimFileCache>>, Arc<AtomicBool>) {
        let cfg = SandboxConfig {
            policy,
            ..Default::default()
        };
        let sb = Arc::new(std::sync::RwLock::new(cfg));
        let moim_cache = Arc::new(Mutex::new(crate::todo::MoimFileCache::new()));
        let skills_dirty = Arc::new(AtomicBool::new(false));
        let tool = MemorySkillTool::new(
            cwd.to_path_buf(),
            trusted,
            sb,
            moim_cache.clone(),
            skills_dirty.clone(),
        );
        (tool, moim_cache, skills_dirty)
    }

    #[test]
    fn schema_has_no_path_property_and_is_not_read_only() {
        let dir = crate::TempTestDir::new("mem_skill_schema");
        let (tool, _, _) = make_tool(dir.path(), true, SandboxPolicy::WorkspaceWrite);
        assert_eq!(tool.is_read_only(), Some(false));
        assert_eq!(tool.execution_mode(), ToolExecutionMode::Sequential);
        let schema = tool.parameters();
        assert!(schema["properties"].get("path").is_none());
    }

    #[tokio::test]
    async fn untrusted_blocks_all_operations_and_global_scope() {
        let env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("mem_skill_untrusted");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &env_lock);

        let (tool, _, _) = make_tool(dir.path(), false, SandboxPolicy::WorkspaceWrite);

        let mut mem_args = Map::new();
        mem_args.insert("operation".into(), json!("save_memory"));
        mem_args.insert("section".into(), json!("Rule"));
        mem_args.insert("content".into(), json!("Do X"));
        mem_args.insert("evidence".into(), json!("cargo test"));
        assert!(tool
            .execute("m1", mem_args, CancellationToken::new(), None)
            .await
            .is_err());

        let mut skill_args = Map::new();
        skill_args.insert("operation".into(), json!("save_skill"));
        skill_args.insert("name".into(), json!("my-skill"));
        skill_args.insert("description".into(), json!("Does X"));
        skill_args.insert("body".into(), json!("Step 1"));
        skill_args.insert("scope".into(), json!("global"));
        let err = tool
            .execute("s1", skill_args, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("Untrusted workspace"), "{err}");
        assert!(!home.join(".mehh/agent/skills/my-skill/SKILL.md").exists());
    }

    #[tokio::test]
    async fn readonly_sandbox_blocks_mutations() {
        let dir = crate::TempTestDir::new("mem_skill_ro");
        let (tool, _, _) = make_tool(dir.path(), true, SandboxPolicy::ReadOnly);
        let mut args = Map::new();
        args.insert("operation".into(), json!("save_memory"));
        args.insert("section".into(), json!("Rule"));
        args.insert("content".into(), json!("Do X"));
        args.insert("evidence".into(), json!("cargo test"));
        let err = tool
            .execute("ro1", args, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("ReadOnly"), "{err}");
    }

    #[tokio::test]
    async fn save_memory_requires_evidence_caps_8192_and_invalidates_moim_cache() {
        let dir = crate::TempTestDir::new("mem_skill_moim");
        let (tool, cache, _) = make_tool(dir.path(), true, SandboxPolicy::WorkspaceWrite);

        // Missing evidence fails
        let mut no_ev = Map::new();
        no_ev.insert("operation".into(), json!("save_memory"));
        no_ev.insert("section".into(), json!("Build"));
        no_ev.insert("content".into(), json!("Use cargo check"));
        assert!(tool
            .execute("m_noev", no_ev, CancellationToken::new(), None)
            .await
            .is_err());

        // Valid upsert writes MOIM.md and populates + invalidates cache
        let mut add = Map::new();
        add.insert("operation".into(), json!("save_memory"));
        add.insert("section".into(), json!("Build"));
        add.insert("content".into(), json!("Run cargo check -p mehh-cli"));
        add.insert("evidence".into(), json!("cargo check -p mehh-cli ok"));
        tool.execute("m_add", add, CancellationToken::new(), None)
            .await
            .expect("upsert 1");

        // Warm cache after future-aged timestamp simulation
        let initial_read = mehh_ai::lock_recover(&cache).read_cached(dir.path()).unwrap();
        assert!(initial_read.contains("Run cargo check -p mehh-cli"));

        // Overwriting MOIM.md even immediately (<2s racy window) must invalidate cache cleanly
        let mut upd = Map::new();
        upd.insert("operation".into(), json!("save_memory"));
        upd.insert("section".into(), json!("Build"));
        upd.insert("content".into(), json!("Run cargo test -p mehh-cli"));
        upd.insert("evidence".into(), json!("cargo test ok"));
        tool.execute("m_upd", upd, CancellationToken::new(), None)
            .await
            .expect("upsert 2");

        let refreshed = mehh_ai::lock_recover(&cache).read_cached(dir.path()).unwrap();
        assert!(refreshed.contains("Run cargo test -p mehh-cli"));
        assert!(!refreshed.contains("Run cargo check -p mehh-cli"));

        // Exceeding MAX_MOIM_BYTES rejects without truncating
        let mut huge = Map::new();
        huge.insert("operation".into(), json!("save_memory"));
        huge.insert("section".into(), json!("Huge"));
        huge.insert("content".into(), json!("X".repeat(MAX_MOIM_BYTES)));
        huge.insert("evidence".into(), json!("measured"));
        let err = tool
            .execute("m_huge", huge, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("8192"), "{err}");
        let after_err = std::fs::read_to_string(dir.path().join(".mehh/MOIM.md")).unwrap();
        assert!(after_err.contains("Run cargo test -p mehh-cli"));

        // Delete removes section cleanly
        let mut del = Map::new();
        del.insert("operation".into(), json!("save_memory"));
        del.insert("action".into(), json!("delete"));
        del.insert("section".into(), json!("Build"));
        tool.execute("m_del", del, CancellationToken::new(), None)
            .await
            .expect("delete");
        let after_del = std::fs::read_to_string(dir.path().join(".mehh/MOIM.md")).unwrap();
        assert!(!after_del.contains("## Build"));
    }

    #[tokio::test]
    async fn save_skill_validates_slug_frontmatter_sets_dirty_and_handles_missing_dirs() {
        let env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("mem_skill_skill");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &env_lock);
        let (tool, _, skills_dirty) = make_tool(&ws, true, SandboxPolicy::WorkspaceWrite);

        // Bad slug rejected
        let mut bad_slug = Map::new();
        bad_slug.insert("operation".into(), json!("save_skill"));
        bad_slug.insert("name".into(), json!("../escape"));
        bad_slug.insert("description".into(), json!("desc"));
        bad_slug.insert("body".into(), json!("body"));
        assert!(tool
            .execute("sk_bad1", bad_slug, CancellationToken::new(), None)
            .await
            .is_err());

        // Frontmatter newline / --- injection rejected
        let mut bad_desc = Map::new();
        bad_desc.insert("operation".into(), json!("save_skill"));
        bad_desc.insert("name".into(), json!("valid-slug"));
        bad_desc.insert("description".into(), json!("ok\n---\nbody"));
        bad_desc.insert("body".into(), json!("body"));
        assert!(tool
            .execute("sk_bad2", bad_desc, CancellationToken::new(), None)
            .await
            .is_err());

        // Valid write when .mehh/skills/<slug> does NOT exist yet (tests NotFound-safe link walk)
        let mut ok_args = Map::new();
        ok_args.insert("operation".into(), json!("save_skill"));
        ok_args.insert("name".into(), json!("verify-build"));
        ok_args.insert("description".into(), json!("Run fast build verification"));
        ok_args.insert("body".into(), json!("1. Run cargo check."));
        tool.execute("sk_ok", ok_args, CancellationToken::new(), None)
            .await
            .expect("save_skill");

        assert!(skills_dirty.load(Ordering::Acquire));
        let skills = crate::skills::load_skills_with_trust(&ws, true);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "verify-build");
        assert_eq!(skills[0].description, "Run fast build verification");
    }

    #[tokio::test]
    async fn save_skill_global_requires_danger_full_access() {
        let env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("mem_skill_global_sb");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &env_lock);

        let (ws_tool, _, _) = make_tool(&ws, true, SandboxPolicy::WorkspaceWrite);
        let mut args = Map::new();
        args.insert("operation".into(), json!("save_skill"));
        args.insert("name".into(), json!("global-helper"));
        args.insert("description".into(), json!("Helps everywhere"));
        args.insert("body".into(), json!("1. Check things."));
        args.insert("scope".into(), json!("global"));
        let err = ws_tool
            .execute("sk_glob_ws", args.clone(), CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("DangerFullAccess"), "{err}");
        assert!(!home.join(".mehh/agent/skills/global-helper/SKILL.md").exists());

        let (full_tool, _, dirty_full) = make_tool(&ws, true, SandboxPolicy::DangerFullAccess);
        full_tool
            .execute("sk_glob_full", args, CancellationToken::new(), None)
            .await
            .expect("global save_skill must succeed under DangerFullAccess");
        assert!(home.join(".mehh/agent/skills/global-helper/SKILL.md").is_file());
        assert!(dirty_full.load(Ordering::Acquire));
    }

    #[test]
    fn concurrent_save_memory_preserves_all_sections_under_file_lock() {
        let dir = crate::TempTestDir::new("mem_skill_concurrent");
        let ws = dir.path().to_path_buf();
        std::fs::create_dir_all(ws.join(".mehh")).unwrap();

        let n = 8usize;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            let ws_i = ws.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                execute_save_memory(
                    &ws_i,
                    &format!("Section {i}"),
                    SaveMemoryAction::Upsert {
                        content: format!("Rule {i}"),
                        evidence: format!("file_{i}.rs:1"),
                    },
                )
            }));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let body = std::fs::read_to_string(ws.join(".mehh").join("MOIM.md")).unwrap();
        for i in 0..n {
            assert!(
                body.contains(&format!("## Section {i}")),
                "lost concurrent MOIM section {i} in:\n{body}"
            );
        }
    }
}
