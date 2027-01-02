//! Expansion of `@path` prompt arguments into file content and image blocks.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use mehh_ai::{ImageContent, TextContent, UserContentBlock};

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessedPromptArgs {
    pub text: String,
    pub blocks: Vec<UserContentBlock>,
}

const MAX_TEXT_FILE_BYTES: u64 = 1024 * 1024;
const MAX_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;

fn read_bounded_file(path: &Path, size_limit: u64, remaining_total: u64) -> Result<Vec<u8>> {
    let effective_limit = size_limit.min(remaining_total);
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open '{}'", path.display()))?;
    let mut bytes = Vec::new();
    file.take(effective_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read '{}'", path.display()))?;
    if (bytes.len() as u64) > effective_limit {
        if remaining_total < size_limit {
            anyhow::bail!(
                "File '{}' exceeds the {} byte total attachment limit ({} bytes remaining)",
                path.display(),
                MAX_TOTAL_ATTACHMENT_BYTES,
                remaining_total
            );
        }
        anyhow::bail!(
            "File '{}' exceeds the {} byte limit",
            path.display(),
            size_limit
        );
    }
    Ok(bytes)
}

fn checked_prompt_path(
    full_path: &Path,
    policy: Option<&mehh_tools::core::context::PathPolicy>,
) -> Result<std::path::PathBuf> {
    if crate::tool_inspection::is_protected_resolved_path(&full_path.to_string_lossy()) {
        anyhow::bail!(
            "Refusing to attach protected file '{}'",
            full_path.display()
        );
    }
    let canon_path = std::fs::canonicalize(full_path).with_context(|| {
        format!("Failed to resolve '{}'", full_path.display())
    })?;
    if crate::tool_inspection::is_protected_resolved_path(&canon_path.to_string_lossy()) {
        anyhow::bail!(
            "Refusing to attach protected file '{}'",
            full_path.display()
        );
    }
    if let Some(path_policy) = policy {
        path_policy
            .validate(&canon_path)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }

    Ok(canon_path)
}

/// Resolve CLI prompt files as plain UTF-8, using the attachment read limits and path checks.
pub fn resolve_system_prompt_arg(cwd: &Path, input: &str, trusted: bool) -> Result<String> {
    use mehh_tools::core::context::PathPolicy;
    if let Some(text) = input.strip_prefix("text:") {
        return Ok(text.to_owned());
    }
    let explicit = input.strip_prefix('@');
    let path = cwd.join(explicit.unwrap_or(input));
    if explicit.is_none() && !path.is_file() {
        return Ok(input.to_owned());
    }
    let policy = if trusted {
        PathPolicy::Unrestricted
    } else {
        PathPolicy::WorkspaceOnly(vec![cwd.to_path_buf()])
    };
    let canonical = checked_prompt_path(&path, Some(&policy))?;
    anyhow::ensure!(canonical.is_file(), "Expected a regular prompt file: {}", path.display());
    let bytes = read_bounded_file(&canonical, MAX_TEXT_FILE_BYTES, MAX_TOTAL_ATTACHMENT_BYTES)?;
    let text = String::from_utf8(bytes).context("System prompt file must be UTF-8")?;
    let text = mehh_ai::strip_utf8_bom(&text);
    anyhow::ensure!(!text.trim().is_empty(), "System prompt file is empty");
    Ok(text.to_owned())
}

/// Escapes a path for use inside a double-quoted XML attribute so a file name
/// cannot break out of the `<file name="…">` tag.
fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

/// Reads each `@path` argument into a text block or a base64 image block,
/// rejecting protected paths and out-of-policy symlink escapes before opening.
/// Non-`@` arguments and non-existent `@` tokens are joined verbatim.
pub fn process_file_arguments_with_policy(
    cwd: &Path,
    args: &[String],
    total_bytes: &mut u64,
    policy: Option<&mehh_tools::core::context::PathPolicy>,
) -> Result<ProcessedPromptArgs> {
    let mut text_parts = Vec::new();
    let mut blocks = Vec::new();

    for arg in args {
        if let Some(path_str) = arg.strip_prefix('@') {
            let p = Path::new(path_str);
            let full_path = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };

            if full_path.is_file() {
                let canon_path = checked_prompt_path(&full_path, policy)?;
                let ext = canon_path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
                let size_limit = if is_image {
                    MAX_IMAGE_FILE_BYTES
                } else {
                    MAX_TEXT_FILE_BYTES
                };
                let remaining_total = MAX_TOTAL_ATTACHMENT_BYTES.saturating_sub(*total_bytes);
                if remaining_total == 0 {
                    anyhow::bail!(
                        "Total attachment size exceeds the {} byte limit",
                        MAX_TOTAL_ATTACHMENT_BYTES
                    );
                }
                let bytes = read_bounded_file(&canon_path, size_limit, remaining_total)?;
                *total_bytes = total_bytes.saturating_add(bytes.len() as u64);

                if is_image {
                    let mime_type = match ext.as_str() {
                        "png" => "image/png",
                        "jpg" | "jpeg" => "image/jpeg",
                        "gif" => "image/gif",
                        "webp" => "image/webp",
                        _ => "application/octet-stream",
                    };
                    let b64 = crate::clipboard::base64_encode(&bytes);
                    blocks.push(UserContentBlock::Image(ImageContent {
                        data: b64,
                        mime_type: mime_type.to_string(),
                    }));
                    continue;
                } else {
                    if bytes.contains(&0) {
                        anyhow::bail!(
                            "File '{}' appears to be binary; refusing to attach it as text",
                            full_path.display()
                        );
                    }
                    let raw = String::from_utf8_lossy(&bytes);
                    let clean = mehh_ai::strip_utf8_bom(&raw);
                    let tag = format!(
                        "<file name=\"{}\">\n{}\n</file>",
                        escape_xml_attribute(path_str),
                        clean
                    );
                    text_parts.push(tag);
                    continue;
                }
            }
        }
        text_parts.push(arg.clone());
    }

    let text = text_parts.join(" ");
    if !text.is_empty() {
        blocks.insert(
            0,
            UserContentBlock::Text(TextContent {
                text: text.clone(),
                text_signature: None,
            }),
        );
    }

    Ok(ProcessedPromptArgs { text, blocks })
}

/// Reads each `@path` argument into a text block or a base64 image block.
/// Non-`@` arguments are joined into the text prompt verbatim.
pub fn process_file_arguments(cwd: &Path, args: &[String]) -> Result<ProcessedPromptArgs> {
    let mut total_bytes = 0u64;
    process_file_arguments_with_policy(cwd, args, &mut total_bytes, None)
}

/// Scans `text` for `@"..."`, `@'...'`, and bare `@<non-whitespace>` tokens at
/// token boundaries (start-of-string or after whitespace) and expands them via
/// `process_file_arguments_with_policy` using a shared `total_bytes` budget.
pub fn expand_prompt_with_files_with_policy_and_total(
    cwd: &Path,
    text: &str,
    total_bytes: &mut u64,
    policy: Option<&mehh_tools::core::context::PathPolicy>,
) -> Result<(String, Vec<UserContentBlock>)> {
    let mut out = String::with_capacity(text.len());
    let mut blocks: Vec<UserContentBlock> = Vec::new();
    let mut last_copied = 0usize;
    let mut saw_at_token = false;
    let mut any_expanded = false;
    let mut any_image = false;

    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ch = text[..i].chars().next_back();
            let at_boundary = crate::file_complete::is_at_token_boundary(prev_ch);
            if at_boundary {
                let outer_closer = crate::file_complete::paired_at_closer(prev_ch);
                let after = &text[i + 1..];
                let starts_quoted = after.starts_with('"') || after.starts_with('\'');
                let parsed = if let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') {
                    let rest = &after[1..];
                    rest.find(q).and_then(|end_rel| {
                        let inner = &rest[..end_rel];
                        if inner.contains('\n') || inner.contains('\r') {
                            None
                        } else {
                            Some((inner, i + 1 + 1 + end_rel + 1))
                        }
                    })
                } else {
                    None
                };
                if starts_quoted && parsed.is_none() {
                    i += 1;
                    continue;
                }
                let (path_slice, token_end) = match parsed {
                    Some(pair) => pair,
                    None => {
                        let len = after
                            .char_indices()
                            .find(|&(_, c)| c.is_whitespace() || outer_closer == Some(c))
                            .map(|(idx, _)| idx)
                            .unwrap_or(after.len());
                        (&after[..len], i + 1 + len)
                    }
                };
                if !path_slice.is_empty() {
                    saw_at_token = true;
                    out.push_str(&text[last_copied..i]);
                    let token = format!("@{path_slice}");
                    let processed = process_file_arguments_with_policy(
                        cwd,
                        std::slice::from_ref(&token),
                        total_bytes,
                        policy,
                    )?;
                    if processed
                        .blocks
                        .iter()
                        .any(|b| matches!(b, UserContentBlock::Image(_)))
                    {
                        any_expanded = true;
                        any_image = true;
                        for b in processed.blocks {
                            if matches!(b, UserContentBlock::Image(_)) {
                                blocks.push(b);
                            }
                        }
                    } else if processed.text != token {
                        any_expanded = true;
                        out.push_str(&processed.text);
                    } else {
                        out.push_str(&text[i..token_end]);
                    }
                    last_copied = token_end;
                    i = token_end;
                    continue;
                }
            }
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if !saw_at_token {
        return Ok((text.to_string(), Vec::new()));
    }

    out.push_str(&text[last_copied..]);
    if any_image && out.trim().is_empty() {
        out.clear();
    }
    if any_expanded && !out.is_empty() {
        blocks.insert(
            0,
            UserContentBlock::Text(TextContent {
                text: out.clone(),
                text_signature: None,
            }),
        );
    }
    Ok((out, blocks))
}

/// Scans `text` for `@path` tokens with an optional [`mehh_tools::core::context::PathPolicy`].
pub fn expand_prompt_with_files_with_policy(
    cwd: &Path,
    text: &str,
    policy: Option<&mehh_tools::core::context::PathPolicy>,
) -> Result<(String, Vec<UserContentBlock>)> {
    let mut total_bytes = 0u64;
    expand_prompt_with_files_with_policy_and_total(cwd, text, &mut total_bytes, policy)
}

#[cfg(test)]
mod tests {
    use super::{escape_xml_attribute, process_file_arguments, resolve_system_prompt_arg, MAX_TEXT_FILE_BYTES};

    #[test]
    fn system_prompt_respects_literals_limits_and_workspace_policy() {
        let dir = crate::TempTestDir::new("system_prompt");
        let cwd = dir.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("rules.md"), "\u{feff}hello").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "outside").unwrap();
        std::fs::write(cwd.join(".env"), "private").unwrap();
        let load = |arg| resolve_system_prompt_arg(&cwd, arg, false);
        assert_eq!(load("rules.md").unwrap(), "hello");
        assert_eq!(load("@rules.md").unwrap(), "hello");
        assert_eq!(load("text:rules.md").unwrap(), "rules.md");
        assert_eq!(load("answer briefly").unwrap(), "answer briefly");
        assert!(load("@missing").is_err());
        assert!(load("../outside.txt").is_err());
        assert!(load(".env").is_err());
        std::fs::write(cwd.join("rules.md"), [0xff]).unwrap();
        assert!(load("rules.md").is_err());
        std::fs::write(cwd.join("rules.md"), vec![b'x'; MAX_TEXT_FILE_BYTES as usize + 1]).unwrap();
        assert!(load("rules.md").is_err());
    }

    #[test]
    fn escape_xml_attribute_neutralizes_markup_characters() {
        assert_eq!(
            escape_xml_attribute("a\"b&c<d>'e"),
            "a&quot;b&amp;c&lt;d&gt;&apos;e"
        );
    }

    #[test]
    fn process_file_arguments_preserves_code_punctuation_verbatim() {
        let dir = crate::TempTestDir::new("file_args_verbatim");
        let code = "fn f(&self, xs: Vec<T>) -> bool { a && b && a < c }\n";
        std::fs::write(dir.path().join("lib.rs"), code).unwrap();
        let processed = process_file_arguments(dir.path(), &["@lib.rs".to_string()]).unwrap();
        assert!(
            processed.text.contains(code),
            "attached file body must stay verbatim without XML entity escaping: {}",
            processed.text
        );
    }

    #[test]
    fn process_file_arguments_rejects_protected_paths_and_untrusted_escapes() {
        let root = crate::TempTestDir::new("file_args_policy");
        let ws = root.path().join("ws");
        let mehh_dir = ws.join(".mehh");
        std::fs::create_dir_all(&mehh_dir).unwrap();
        std::fs::write(ws.join(".env"), "SECRET=topsecret").unwrap();
        std::fs::write(mehh_dir.join("settings.json"), r#"{"trusted":true}"#).unwrap();
        std::fs::write(ws.join("ok.txt"), "safe content").unwrap();
        std::fs::write(root.path().join("outside.txt"), "outside secret").unwrap();

        let policy = mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![ws.clone()]);
        let mut total = 0u64;

        let ok_res = super::process_file_arguments_with_policy(
            &ws,
            &["@ok.txt".to_string(), "@username".to_string()],
            &mut total,
            Some(&policy),
        )
        .unwrap();
        assert!(ok_res.text.contains("safe content"));
        assert!(ok_res.text.contains("@username"));

        for bad in ["@.env", "@.mehh/settings.json", "@../outside.txt"] {
            let mut b = 0u64;
            let err = super::process_file_arguments_with_policy(
                &ws,
                &[bad.to_string()],
                &mut b,
                Some(&policy),
            )
            .unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "expected rejection for {bad}"
            );
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("outside.txt"), ws.join("escape_link.txt"))
                .unwrap();
            let mut b = 0u64;
            assert!(super::process_file_arguments_with_policy(
                &ws,
                &["@escape_link.txt".to_string()],
                &mut b,
                Some(&policy),
            )
            .is_err());

            std::os::unix::fs::symlink(ws.join(".env"), ws.join("env_link.txt")).unwrap();
            let mut b2 = 0u64;
            assert!(super::process_file_arguments_with_policy(
                &ws,
                &["@env_link.txt".to_string()],
                &mut b2,
                Some(&policy),
            )
            .is_err());
        }
    }

    #[test]
    fn template_expansion_does_not_expand_body_at_refs_or_corrupt_user_file_args() {
        let dir = crate::TempTestDir::new("tpl_at_file_args");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join(".env"), "TOP_SECRET=do_not_attach").unwrap();
        std::fs::write(
            dir.path().join("src/sample.txt"),
            "let s = \"hello world\";\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("space file.txt"), "spaced file ok").unwrap();
        let fake_png = b"\x89PNG\r\n\x1a\npayload";
        std::fs::write(dir.path().join("img.png"), fake_png).unwrap();

        let templates = vec![crate::PromptTemplate {
            name: "review".to_string(),
            description: "Review".to_string(),
            argument_hint: None,
            content: "Never touch @.env in template.\nInspect $1 and $2 and $3".to_string(),
            file_path: dir.path().join("review.md"),
        }];
        let policy = mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![dir.path().to_path_buf()]);
        let processed = crate::prompt_templates::expand_prompt_template_with_files(
            dir.path(),
            "/review @src/sample.txt @img.png @'space file.txt'",
            &templates,
            Some(&policy),
        )
        .unwrap()
        .expect("template should match");

        assert!(
            processed.text.contains("Never touch @.env in template."),
            "@.env in template body must remain literal: {}",
            processed.text
        );
        assert!(
            !processed.text.contains("TOP_SECRET"),
            ".env must not be read or expanded: {}",
            processed.text
        );
        assert!(
            processed.text.contains("<file name=\"src/sample.txt\">\nlet s = \"hello world\";\n\n</file>"),
            "quoted/spaced file content must arrive intact in $1: {}",
            processed.text
        );
        assert!(
            processed.text.contains("<file name=\"space file.txt\">\nspaced file ok\n</file>"),
            "@'space file.txt' single-quoted path must expand: {}",
            processed.text
        );
        assert!(
            processed
                .blocks
                .iter()
                .any(|b| matches!(b, mehh_ai::UserContentBlock::Image(img) if img.mime_type == "image/png")),
            "image attachment from template arg must be preserved"
        );
    }

    #[test]
    fn skill_command_with_files_does_not_expand_skill_body_at_refs() {
        let dir = crate::TempTestDir::new("skill_at_file_args");
        std::fs::write(dir.path().join(".env"), "TOP_SECRET=do_not_attach").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello \"world\"").unwrap();
        let skill_dir = dir.path().join("skills").join("audit");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        std::fs::write(&skill_md, "---\nname: audit\ndescription: Audit\n---\nNever read @.env inside skill body.").unwrap();
        let skill = crate::Skill {
            name: "audit".to_string(),
            description: "Audit".to_string(),
            file_path: skill_md,
            base_dir: skill_dir,
            root_dir: Some(std::fs::canonicalize(dir.path().join("skills")).unwrap()),
            disable_model_invocation: false,
        };
        let policy = mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![dir.path().to_path_buf()]);
        let mut total = 0u64;
        let processed = crate::skills::expand_skill_command_with_files(
            dir.path(),
            &skill,
            "@notes.txt",
            &[],
            &mut total,
            Some(&policy),
        )
        .unwrap()
        .expect("skill should render");

        assert!(processed.text.contains("Never read @.env inside skill body."));
        assert!(!processed.text.contains("TOP_SECRET"));
        assert!(processed.text.contains("<file name=\"notes.txt\">\nhello \"world\"\n</file>"));
    }

    #[test]
    fn prepare_prompt_content_with_expand_false_preserves_literal_slash() {
        let dir = crate::TempTestDir::new("literal_slash_no_expand");
        let model = mehh_ai::faux_model();
        let provider = std::sync::Arc::new(mehh_ai::FauxProvider::new());
        let sm = crate::SessionManager::in_memory(dir.path());
        let mut session = crate::AgentSession::new_with_trust(
            dir.path().to_path_buf(),
            model,
            provider,
            sm,
            crate::Settings::default(),
            true,
        );
        session.prompt_templates.push(crate::PromptTemplate {
            name: "review".to_string(),
            description: "Review".to_string(),
            argument_hint: None,
            content: "EXPANDED_TEMPLATE".to_string(),
            file_path: dir.path().join("review.md"),
        });

        let (msg, _, _) = session.prepare_prompt_content_with_expand(
            mehh_ai::UserContent::Text("/review".to_string()),
            false,
        );
        match msg {
            mehh_ai::Message::User(u) => match u.content {
                mehh_ai::UserContent::Text(t) => assert_eq!(t, "/review"),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected user message, got {other:?}"),
        }
    }
}
