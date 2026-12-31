//! Tier 2 progressive skill loader (`load_skill`) confined to registered skill directories.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};

use crate::skills::{is_link_metadata, Skill};

/// Maximum UTF-8 file size read by `load_skill` (64 KiB).
pub const MAX_LOAD_SKILL_BYTES: usize = 64 * 1024;

/// Read-only Tier 2 tool that loads `SKILL.md` or bundled `references/` from a registered skill.
pub struct LoadSkillTool {
    skills: Arc<RwLock<Vec<Skill>>>,
}

impl LoadSkillTool {
    pub fn new(skills: Arc<RwLock<Vec<Skill>>>) -> Self {
        Self { skills }
    }
}

fn is_protected_skill_relative_path(rel_norm: &str) -> bool {
    let p = Path::new(rel_norm);
    if p.components().any(|c| {
        if let Component::Normal(part) = c {
            let s = part.to_string_lossy();
            s.eq_ignore_ascii_case("auth.json")
                || s.eq_ignore_ascii_case("settings.json")
                || s.eq_ignore_ascii_case(".env")
                || s.to_ascii_lowercase().starts_with(".env.")
        } else {
            false
        }
    }) {
        return true;
    }
    crate::tool_inspection::is_protected_resolved_path(rel_norm)
}

fn validate_relative_resource(raw: Option<&str>) -> Result<(&str, bool), String> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() || trimmed == "SKILL.md" {
        return Ok(("SKILL.md", true));
    }
    if trimmed.contains('\0') {
        return Err("Invalid resource path: NUL byte is not allowed".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("Invalid resource path: must be relative to the skill directory".to_string());
    }
    let normalized = trimmed.replace('\\', "/");
    let p = Path::new(&normalized);
    if p.is_absolute() {
        return Err("Invalid resource path: absolute paths are not allowed".to_string());
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Invalid resource path '{trimmed}': path traversal outside skill directory is not allowed"
                ));
            }
        }
    }
    if is_protected_skill_relative_path(&normalized) {
        return Err(format!(
            "Access denied: '{trimmed}' is a protected path"
        ));
    }
    Ok((raw.map(str::trim).unwrap_or("SKILL.md"), false))
}

fn read_confined_skill_file(skill: &Skill, raw_resource: Option<&str>) -> Result<String, String> {
    if skill.disable_model_invocation {
        return Err(format!(
            "Skill '{}' has disable_model_invocation enabled and cannot be loaded by the model",
            skill.name
        ));
    }
    let (rel_str, is_default_skill_md) = validate_relative_resource(raw_resource)?;
    let rel_norm = rel_str.replace('\\', "/");

    let target_file: PathBuf = match &skill.root_dir {
        None => {
            if !is_default_skill_md {
                return Err(format!(
                    "Standalone skill '{}' has no skill root directory; only default SKILL.md may be loaded",
                    skill.name
                ));
            }
            let meta = std::fs::symlink_metadata(&skill.file_path).map_err(|e| {
                format!(
                    "Failed to inspect skill file '{}': {e}",
                    skill.file_path.display()
                )
            })?;
            if is_link_metadata(&meta) {
                return Err(format!(
                    "Refusing to follow symlink for standalone skill '{}'",
                    skill.name
                ));
            }
            let canon = std::fs::canonicalize(&skill.file_path).map_err(|e| {
                format!(
                    "Failed to resolve skill file '{}': {e}",
                    skill.file_path.display()
                )
            })?;
            if !canon.is_file() {
                return Err(format!("Skill '{}' target is not a regular file", skill.name));
            }
            canon
        }
        Some(canon_root) => {
            let canon_base = std::fs::canonicalize(&skill.base_dir).map_err(|e| {
                format!(
                    "Failed to resolve skill directory '{}': {e}",
                    skill.base_dir.display()
                )
            })?;
            let norm_root = mehh_tools::core::context::normalize_path_for_comparison(canon_root);
            let norm_base = mehh_tools::core::context::normalize_path_for_comparison(&canon_base);
            if !norm_base.starts_with(&norm_root) || !canon_base.is_dir() {
                return Err(format!(
                    "Skill '{}' base directory escapes registered skill root",
                    skill.name
                ));
            }
            let candidate = canon_base.join(&rel_norm);
            let meta = std::fs::symlink_metadata(&candidate).map_err(|e| {
                format!("Resource '{rel_norm}' not found in skill '{}': {e}", skill.name)
            })?;
            let canon_target = std::fs::canonicalize(&candidate).map_err(|e| {
                format!("Failed to resolve resource '{rel_norm}': {e}")
            })?;
            let norm_target =
                mehh_tools::core::context::normalize_path_for_comparison(&canon_target);
            // Match `skills.rs`: a symlinked default `SKILL.md` is valid as long
            // as it resolves within the registered skill root; all other skill
            // resources must stay strictly inside the skill's own base directory.
            let allowed_container = if is_default_skill_md && is_link_metadata(&meta) {
                let target_is_skill_md = canon_target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("skill.md"));
                if !target_is_skill_md {
                    return Err(format!(
                        "Access denied: symlink '{rel_norm}' in skill '{}' must target SKILL.md",
                        skill.name
                    ));
                }
                &norm_root
            } else {
                &norm_base
            };
            if !norm_target.starts_with(allowed_container) {
                return Err(if is_link_metadata(&meta) {
                    format!(
                        "Access denied: symlink '{rel_norm}' escapes skill '{}' directory",
                        skill.name
                    )
                } else {
                    format!(
                        "Access denied: resource '{rel_norm}' is outside skill '{}' directory",
                        skill.name
                    )
                });
            }
            if let Ok(resolved_rel) = norm_target.strip_prefix(allowed_container) {
                let resolved_rel_norm = resolved_rel.to_string_lossy().replace('\\', "/");
                if is_protected_skill_relative_path(&resolved_rel_norm) {
                    return Err(format!(
                        "Access denied: '{rel_norm}' resolves to a protected path"
                    ));
                }
            }
            if !canon_target.is_file() {
                return Err(format!("Resource '{rel_norm}' is not a regular file"));
            }
            canon_target
        }
    };

    let mut file = std::fs::File::open(&target_file)
        .map_err(|e| format!("Failed to open skill resource '{rel_norm}': {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed to stat skill resource '{rel_norm}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("Resource '{rel_norm}' is not a regular file"));
    }
    if meta.len() > MAX_LOAD_SKILL_BYTES as u64 {
        return Err(format!(
            "Skill resource '{rel_norm}' exceeds {MAX_LOAD_SKILL_BYTES} byte limit ({} bytes)",
            meta.len()
        ));
    }

    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_LOAD_SKILL_BYTES));
    file.by_ref()
        .take((MAX_LOAD_SKILL_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read skill resource '{rel_norm}': {e}"))?;
    if buf.len() > MAX_LOAD_SKILL_BYTES {
        return Err(format!(
            "Skill resource '{rel_norm}' exceeds {MAX_LOAD_SKILL_BYTES} byte limit"
        ));
    }
    if buf.contains(&0) {
        return Err(format!(
            "Refusing to load binary resource '{rel_norm}' in skill '{}'",
            skill.name
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| format!("Skill resource '{rel_norm}' is not valid UTF-8"))?;
    let clean = mehh_ai::strip_utf8_bom(&text);

    let base_display = skill.base_dir.to_string_lossy().replace('\\', "/");
    let has_scripts = skill.root_dir.is_some() && skill.base_dir.join("scripts").is_dir();
    let scripts_note = if has_scripts {
        format!(
            "\nBundled scripts directory: {base_display}/scripts (execute directly via shell without loading script source into context)."
        )
    } else {
        String::new()
    };

    Ok(format!(
        "<skill_resource name=\"{}\" resource=\"{}\" base_dir=\"{}\">{}\n\n{}\n</skill_resource>",
        crate::skills::escape_xml(&skill.name),
        crate::skills::escape_xml(&rel_norm),
        crate::skills::escape_xml(&base_display),
        scripts_note,
        clean
    ))
}

#[async_trait]
impl AgentTool for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn label(&self) -> &str {
        "Load Skill"
    }

    fn description(&self) -> &str {
        "Load Tier 2 instructions (SKILL.md or bundled references/) for a skill listed in <available_skills>. Read-only and strictly confined to the skill's directory. Execute bundled scripts/ directly via shell rather than loading script source."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact skill name from <available_skills>."
                },
                "resource": {
                    "type": "string",
                    "description": "Optional relative path inside the skill directory (default: 'SKILL.md', e.g. 'references/guide.md')."
                }
            },
            "required": ["name"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Map<String, Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("load_skill aborted".to_string());
        }
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing required parameter 'name'".to_string())?
            .to_string();
        let resource = params
            .get("resource")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let skill = {
            let guard = mehh_ai::read_recover(&self.skills);
            guard
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&name))
                .cloned()
        }
        .ok_or_else(|| format!("Unknown skill '{name}'"))?;

        let rendered = tokio::task::spawn_blocking(move || {
            read_confined_skill_file(&skill, resource.as_deref())
        })
        .await
        .map_err(|e| format!("load_skill task failed: {e}"))??;

        Ok(AgentToolResult::text(rendered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn load_skill_reads_skill_md_and_references_within_skill_base_dir_only() {
        let dir = crate::TempTestDir::new("load_skill_confined");
        let skills_root = dir.path().join(".mehh").join("skills");
        let my_skill_dir = skills_root.join("my-skill");
        let refs_dir = my_skill_dir.join("references");
        let other_skill_dir = skills_root.join("hidden-skill");
        std::fs::create_dir_all(&refs_dir).unwrap();
        std::fs::create_dir_all(&other_skill_dir).unwrap();
        std::fs::create_dir_all(my_skill_dir.join("scripts")).unwrap();

        std::fs::write(
            my_skill_dir.join("SKILL.md"),
            "---\nname: my-skill\ndescription: test\n---\n# My Skill\nBody",
        )
        .unwrap();
        std::fs::write(refs_dir.join("guide.md"), "# Guide\nReference details").unwrap();
        std::fs::write(refs_dir.join("bin.dat"), b"\x00\x01\x02").unwrap();
        std::fs::write(
            refs_dir.join("huge.md"),
            "x".repeat(MAX_LOAD_SKILL_BYTES + 128),
        )
        .unwrap();
        std::fs::write(other_skill_dir.join("SKILL.md"), "SECRET OTHER SKILL").unwrap();
        std::fs::write(dir.path().join(".mehh").join("settings.json"), "{}").unwrap();
        std::fs::write(dir.path().join(".mehh").join("auth.json"), "{}").unwrap();

        let canon_root = std::fs::canonicalize(&skills_root).unwrap();
        let skills = vec![
            Skill {
                name: "my-skill".to_string(),
                description: "test".to_string(),
                file_path: my_skill_dir.join("SKILL.md"),
                base_dir: my_skill_dir.clone(),
                disable_model_invocation: false,
                root_dir: Some(canon_root.clone()),
            },
            Skill {
                name: "disabled-skill".to_string(),
                description: "disabled".to_string(),
                file_path: other_skill_dir.join("SKILL.md"),
                base_dir: other_skill_dir.clone(),
                disable_model_invocation: true,
                root_dir: Some(canon_root),
            },
            Skill {
                name: "standalone".to_string(),
                description: "standalone".to_string(),
                file_path: my_skill_dir.join("SKILL.md"),
                base_dir: my_skill_dir.clone(),
                disable_model_invocation: false,
                root_dir: None,
            },
        ];

        let tool = LoadSkillTool::new(Arc::new(RwLock::new(skills)));
        assert_eq!(tool.is_read_only(), Some(true));

        // 1. Default SKILL.md under .mehh/skills/my-skill succeeds (even though path contains .mehh).
        let res = tool
            .execute(
                "tc1",
                Map::from_iter([("name".to_string(), json!("my-skill"))]),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("default SKILL.md should load");
        let txt = format!("{:?}", res.content);
        assert!(txt.contains("# My Skill"));
        assert!(txt.contains("scripts"));

        // 2. references/guide.md succeeds.
        let res_ref = tool
            .execute(
                "tc2",
                Map::from_iter([
                    ("name".to_string(), json!("my-skill")),
                    ("resource".to_string(), json!("references/guide.md")),
                ]),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("references/guide.md should load");
        assert!(format!("{:?}", res_ref.content).contains("Reference details"));

        // 3. Rejects traversal to sibling skill, settings.json, auth.json, binary, huge, disabled.
        for bad in [
            "../hidden-skill/SKILL.md",
            "../../settings.json",
            "auth.json",
            "references/bin.dat",
            "references/huge.md",
        ] {
            let err = tool
                .execute(
                    "tc-bad",
                    Map::from_iter([
                        ("name".to_string(), json!("my-skill")),
                        ("resource".to_string(), json!(bad)),
                    ]),
                    CancellationToken::new(),
                    None,
                )
                .await
                .expect_err(&format!("expected error for {bad}"));
            assert!(!err.is_empty());
        }

        // 4. Rejects disable_model_invocation: true.
        assert!(tool
            .execute(
                "tc-dis",
                Map::from_iter([("name".to_string(), json!("disabled-skill"))]),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());

        // 5. Standalone skill (root_dir == None) allows default SKILL.md, rejects arbitrary resource.
        assert!(tool
            .execute(
                "tc-st1",
                Map::from_iter([("name".to_string(), json!("standalone"))]),
                CancellationToken::new(),
                None,
            )
            .await
            .is_ok());
        assert!(tool
            .execute(
                "tc-st2",
                Map::from_iter([
                    ("name".to_string(), json!("standalone")),
                    ("resource".to_string(), json!("references/guide.md")),
                ]),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());
    }
}
