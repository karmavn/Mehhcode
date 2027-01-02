//! Runtime tool governance pipeline: security inspection, permission modes, and repetition breakers.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Result of inspecting a candidate tool call before execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectionVerdict {
    /// Proceed with tool execution without user prompt.
    Allow,
    /// Tool requires interactive or external user approval.
    RequireApproval {
        reason: String,
        preview: Option<String>,
    },
    /// Tool call is blocked due to security or policy constraint.
    Deny { reason: String },
}

/// Categorizes which inspection stage denied a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialKind {
    Security,
    Permission,
    Repetition,
}

impl DenialKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Security => "security",
            Self::Permission => "permission",
            Self::Repetition => "repetition",
        }
    }
}

/// Key stored in `ToolResultMessage::details` when a tool call is blocked by inspection.
pub const BLOCK_KIND_DETAIL_KEY: &str = "block_kind";

/// Returns true when a tool result was blocked by the repetition breaker.
pub fn is_repetition_block_result(result: &mehh_ai::ToolResultMessage) -> bool {
    result.is_error
        && result
            .details
            .as_ref()
            .and_then(|d| d.get(BLOCK_KIND_DETAIL_KEY))
            .and_then(|v| v.as_str())
            == Some(DenialKind::Repetition.as_str())
}

/// Active permission mode controlling tool execution governance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Executes all safe and mutating tools without approval prompts (security flags still block).
    Auto,
    /// Default interactive mode: auto-allows read-only exploration and whitelisted inspection commands,
    /// prompts for file mutations, unknown shell commands, and destructive actions.
    #[default]
    SmartApprove,
    /// Prompts for all tool calls unless explicitly marked always allow.
    Approve,
    /// Conversational exploration only: allows read-only tools, strictly denies mutating tools and shell execution.
    Chat,
}

impl PermissionMode {
    pub const CLI_HELP: &'static str =
        "Approval mode: auto, smart_approve (smart), approve, or chat";
}

impl std::str::FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(PermissionMode::Auto),
            "smart_approve" | "smart" | "smartapprove" => Ok(PermissionMode::SmartApprove),
            "approve" => Ok(PermissionMode::Approve),
            "chat" => Ok(PermissionMode::Chat),
            other => Err(format!(
                "Invalid permission mode '{other}'. Supported modes: auto, smart_approve, approve, chat"
            )),
        }
    }
}

/// Context provided to each tool inspector.
#[derive(Debug, Clone)]
pub struct ToolInspectionContext {
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: serde_json::Map<String, serde_json::Value>,
    pub is_read_only: Option<bool>,
    pub cwd: PathBuf,
    /// Identifies the requesting agent (e.g. "subagent:#2:coding"); None = main session.
    pub origin: Option<String>,
}

/// Pluggable tool inspection component in the chain of responsibility.
#[async_trait]
pub trait ToolInspector: Send + Sync {
    fn name(&self) -> &str;
    async fn inspect(&self, ctx: &ToolInspectionContext) -> InspectionVerdict;
}

struct DangerousShellRule {
    id: &'static str,
    pattern: &'static str,
    desc: &'static str,
    hint: &'static str,
}

const ENV_FILE_RULE_ID: &str = "protected_env_file";
const ENV_FILE_PATTERN_STR: &str =
    r#"(?i)(?:^|[\s"'/\\<(|;&{,=@])\.?\.env(?:\.[A-Za-z0-9_-]+)*(?:[\s"';|&<>()},]|$)"#;

/// Dangerous shell patterns matched by `SecurityInspector`.
static DANGEROUS_SHELL_PATTERNS: &[DangerousShellRule] = &[
    DangerousShellRule {
        id: "rm_root_or_home",
        pattern: r#"(?i)\brm\s+(?:(?:-[a-zA-Z]+|--(?:recursive|force|no-preserve-root))\s+)*(?:--\s+)?(?:["']?(?:/+\*?|/\./\*?|~(?:/\*?|\\\*?)?|\$\{?HOME\}?(?:/\*?|\\\*?)?|\\\*?|[A-Za-z]:(?:\\\*?|/\*?)?)["']?)(?:\s|$|[;&|<>()])"#,
        desc: "Recursive root or home directory deletion",
        hint: "Target a specific subdirectory inside the workspace instead.",
    },
    DangerousShellRule {
        id: "mkfs",
        pattern: r"(?i)\bmkfs(\.\w+)?\b",
        desc: "Filesystem creation",
        hint: "Filesystem formatting is disallowed.",
    },
    DangerousShellRule {
        id: "dd_block_device",
        pattern: r"(?i)\bdd\b[^\r\n|;&<>]*\bof=/dev/",
        desc: "Raw block device write",
        hint: "Write to a regular workspace file instead of /dev/.",
    },
    DangerousShellRule {
        id: "fork_bomb",
        pattern: r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:",
        desc: "Fork bomb",
        hint: "Do not spawn unbounded recursive shells.",
    },
    DangerousShellRule {
        id: "pipe_download_to_shell",
        pattern: r"(?i)(curl|wget)\s+.*\|\s*(?:(?:[A-Za-z0-9_./\\-]*[/\\])?(?:sudo|doas|env|command|nohup|time)\s+(?:-[A-Za-z0-9]+\s+)*)*(?:[A-Za-z0-9_./\\-]*[/\\])?(sh|bash|zsh|dash|fish|ksh|pwsh\d*|powershell|python\d*|perl|ruby|node|iex|Invoke-Expression)\b",
        desc: "Piping web download directly to shell or script interpreter",
        hint: "Download to a file first and inspect it before executing.",
    },
    DangerousShellRule {
        id: "process_sub_download",
        pattern: r"(?i)\b(?:sh|bash|zsh|dash|fish|ksh)\s+<\(\s*(?:curl|wget)\b",
        desc: "Executing web download via process substitution",
        hint: "Download to a file first and inspect it before executing.",
    },
    DangerousShellRule {
        id: "protected_ssh",
        pattern: r#"(?i)(?:^|[\s"'/\\<(|;&{,=@])(?:[A-Za-z0-9_./\\~:-]*[/\\])?\.ssh(?:[\\/]|$|[\s"';|&<>()},])"#,
        desc: "Accessing .ssh directory or private keys",
        hint: "Re-run the command without referencing .ssh.",
    },
    DangerousShellRule {
        id: "protected_mehh",
        pattern: r#"(?i)(?:^|[\s"'/\\<(|;&{,=@])(?:[A-Za-z0-9_./\\~:-]*[/\\])?\.mehh(?:[\\/]|$|[\s"';|&<>()},])"#,
        desc: "Accessing .mehh configuration or credentials",
        hint: "Re-run without accessing .mehh (use load_skill for registered skills).",
    },
    DangerousShellRule {
        id: "protected_agent_credentials",
        pattern: r#"(?i)(?:^|[\s"'/\\<(|;&{,=@])(auth|mcp-auth|trust)\.json(?:$|[\s"';|&<>()},])"#,
        desc: "Accessing agent credentials",
        hint: "Re-run the command without accessing credential files.",
    },
    DangerousShellRule {
        id: ENV_FILE_RULE_ID,
        // Match `.env` and `.env.*` across whitespace, quotes, slashes, braces, commas,
        // redirections, pipes, separators, subshell delimiters, `=`, and `@`.
        // Public templates (`.env.example`, `.env.sample`, `.env.template`) are exempted
        // via `mehh_sandbox::is_public_env_template_name`.
        pattern: ENV_FILE_PATTERN_STR,
        desc: "Reading an environment file",
        hint: "Re-run without reading .env files (.env.example/.env.sample/.env.template are allowed).",
    },
    DangerousShellRule {
        id: "ps_remote_iex",
        pattern: r"(?is)(Invoke-Expression|iex)\s*\(.*(?:Net\.WebClient|Invoke-WebRequest|Invoke-RestMethod|\biwr\b|\birm\b)",
        desc: "PowerShell remote script execution",
        hint: "Download to a file first and inspect it before executing.",
    },
    DangerousShellRule {
        id: "ps_pipe_iex",
        pattern: r"(?is)\b(?:Invoke-WebRequest|Invoke-RestMethod|iwr|irm)\b[^\r\n|;&]*\|\s*(?:(?:ForEach-Object|foreach|%)\s*\{\s*[^}]*?)?(?:Invoke-Expression|iex)\b",
        desc: "Piping web download directly to PowerShell Invoke-Expression",
        hint: "Download to a file first and inspect it before executing.",
    },
];

fn is_env_match_public_template(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| {
        matches!(
            c,
            ' ' | '\t'
                | '\r'
                | '\n'
                | '"'
                | '\''
                | '/'
                | '\\'
                | '<'
                | '('
                | '|'
                | ';'
                | '&'
                | '{'
                | ','
                | '='
                | '@'
                | '>'
                | '}'
        )
    });
    mehh_sandbox::is_public_env_template_name(trimmed)
}

fn all_env_matches_are_public_templates(cmd: &str) -> bool {
    let mut pos = 0;
    let mut saw_match = false;
    while let Some(m) = ENV_FILE_PATTERN.find_at(cmd, pos) {
        saw_match = true;
        if !is_env_match_public_template(m.as_str()) {
            return false;
        }
        if m.end() == cmd.len() {
            break;
        }
        // Step back across the trailing delimiter so adjacent matches sharing
        // a single delimiter (e.g. `cat .env.example .env`) are not skipped.
        let first_len = cmd[m.start()..].chars().next().map_or(1, char::len_utf8);
        let last_len = cmd[..m.end()].chars().next_back().map_or(1, char::len_utf8);
        pos = m.end().saturating_sub(last_len).max(m.start() + first_len);
    }
    saw_match
}

fn match_dangerous_shell_rule(cmd: &str) -> Option<&'static DangerousShellRule> {
    for idx in DANGEROUS_PATTERN_SET.matches(cmd) {
        let rule = &DANGEROUS_SHELL_PATTERNS[idx];
        if rule.id == ENV_FILE_RULE_ID && all_env_matches_are_public_templates(cmd) {
            continue;
        }
        return Some(rule);
    }
    None
}

fn normalize_shell_arg_path(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | ','));
    let lower = trimmed.to_ascii_lowercase().replace('\\', "/");
    let has_drive =
        lower.len() >= 2 && lower.as_bytes()[0].is_ascii_alphabetic() && lower.as_bytes()[1] == b':';
    let (prefix, rest) = if has_drive && lower.as_bytes().get(2) == Some(&b'/') {
        (&lower[..3], &lower[3..])
    } else if has_drive {
        (&lower[..2], &lower[2..])
    } else if let Some(stripped) = lower.strip_prefix('/') {
        ("/", stripped)
    } else {
        ("", lower.as_str())
    };
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if !prefix.is_empty() || stack.last().is_some_and(|top| *top != "..") {
                stack.pop();
            } else {
                stack.push("..");
            }
        } else {
            stack.push(seg);
        }
    }
    let mut out = String::with_capacity(lower.len());
    out.push_str(prefix);
    out.push_str(&stack.join("/"));
    if lower.ends_with('/')
        && (out.is_empty() || (!prefix.is_empty() && stack.is_empty() && !out.ends_with('/')))
    {
        out.push('/');
    }
    out
}

fn escapes_home_or_env_root(raw_lower: &str) -> bool {
    const ROOTS: &[&str] = &[
        "~",
        "$home",
        "${home}",
        "$env:home",
        "${env:home}",
        "$env:userprofile",
        "${env:userprofile}",
        "%userprofile%",
        "$env:systemdrive",
        "${env:systemdrive}",
        "%systemdrive%",
    ];
    let norm = raw_lower.replace('\\', "/");
    let mut parts = norm.split('/').filter(|s| !s.is_empty() && *s != ".");
    let Some(first) = parts.next() else {
        return false;
    };
    if !ROOTS.contains(&first) {
        return false;
    }
    let mut depth = 0usize;
    for seg in parts {
        if seg == ".." {
            if depth == 0 {
                return true;
            }
            depth -= 1;
        } else {
            depth += 1;
        }
    }
    false
}

fn is_catastrophic_delete_target(raw_target: &str) -> bool {
    let stripped = raw_target
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\''))
        .trim();
    let lower = stripped.to_ascii_lowercase();
    let target_val = lower
        .split_once([':', '='])
        .and_then(|(flag, val)| {
            (flag.len() >= 2 && ("-path".starts_with(flag) || "-literalpath".starts_with(flag)))
                .then_some(val)
        })
        .unwrap_or(&lower);
    for item in split_top_level_commas(target_val) {
        let item_trimmed = item.trim().trim_matches(|c| matches!(c, '"' | '\'')).trim();
        if item_trimmed.is_empty() {
            continue;
        }
        if escapes_home_or_env_root(item_trimmed) {
            return true;
        }
        let mut norm = normalize_shell_arg_path(item_trimmed);
        if item_trimmed.ends_with('/') && !norm.ends_with('/') && !norm.ends_with('*') {
            norm.push('/');
        }
        if matches!(
            norm.as_str(),
            "/" | "/*"
                | "~"
                | "~/"
                | "~/*"
                | "$home"
                | "$home/"
                | "$home/*"
                | "${home}"
                | "${home}/"
                | "${home}/*"
                | "$env:home"
                | "$env:home/"
                | "$env:home/*"
                | "${env:home}"
                | "${env:home}/"
                | "${env:home}/*"
                | "$env:userprofile"
                | "$env:userprofile/"
                | "$env:userprofile/*"
                | "${env:userprofile}"
                | "${env:userprofile}/"
                | "${env:userprofile}/*"
                | "$env:systemdrive"
                | "$env:systemdrive/"
                | "$env:systemdrive/*"
                | "${env:systemdrive}"
                | "${env:systemdrive}/"
                | "${env:systemdrive}/*"
                | "%userprofile%"
                | "%userprofile%/"
                | "%userprofile%/*"
                | "%systemdrive%"
                | "%systemdrive%/"
                | "%systemdrive%/*"
                | "*"
        ) {
            return true;
        }
        let bytes = norm.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let rest = &norm[2..];
            if matches!(rest, "" | "/" | "/*" | "*") {
                return true;
            }
        }
    }
    false
}

fn is_ps_recurse_flag(tok_lower: &str) -> bool {
    let base = tok_lower.split([':', '=']).next().unwrap_or(tok_lower);
    if let Some(rest) = base.strip_prefix("-r") {
        return "ecurse".starts_with(rest)
            && !matches!(tok_lower.split_once([':', '=']), Some((_, "false" | "$false" | "0")));
    }
    false
}

fn is_posix_rm_recurse_flag(tok: &str) -> bool {
    if tok.eq_ignore_ascii_case("--recursive") {
        return true;
    }
    if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 {
        let lower = tok.to_ascii_lowercase();
        if !lower.starts_with("-re") {
            return tok[1..].chars().any(|c| c == 'r' || c == 'R');
        }
    }
    false
}

const MAX_SHELL_RECURSION: usize = 3;

/// Maximum nesting depth for the mutually recursive shell *parsers*
/// (`split_shell_segments_with_mode` / `extract_braced_param_scripts` /
/// `extract_paren_subshell_str`). Distinct from `MAX_SHELL_RECURSION`,
/// which bounds verdict-time nested-script extraction: tool-call arguments
/// are model-generated, so unbounded `$(...)` / `${...}` nesting must not
/// be able to recurse the parser into a stack overflow.
const MAX_SHELL_PARSER_DEPTH: usize = 64;

fn is_ps_executable(cmd_lower: &str) -> bool {
    cmd_lower == "powershell"
        || cmd_lower == "pwsh"
        || (cmd_lower.starts_with("pwsh")
            && cmd_lower[4..]
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.'))
}

fn strip_ps_switch_prefix(tok_lower: &str) -> Option<&str> {
    tok_lower
        .strip_prefix('-')
        .or_else(|| tok_lower.strip_prefix('/'))
}

fn has_ps_encoded_command_flag(tokens: &[String]) -> bool {
    tokens.iter().skip(1).any(|tok| {
        let l = tok.to_ascii_lowercase();
        let Some(after_prefix) = strip_ps_switch_prefix(&l) else {
            return false;
        };
        let flag_name = after_prefix.split([':', '=']).next().unwrap_or(after_prefix);
        flag_name == "ec"
            || (flag_name.starts_with('e') && "encodedcommand".starts_with(flag_name))
    })
}

fn extract_nested_shell_scripts(
    cmd_lower: &str,
    tokens: &[String],
    caller_mode: ShellParseMode,
) -> Vec<(ShellParseMode, String)> {
    let mut scripts = Vec::new();
    if cmd_lower == "eval" && tokens.len() > 1 {
        scripts.push((caller_mode, tokens[1..].join(" ")));
        return scripts;
    }
    if cmd_lower == "env" {
        if let Some(script) = extract_env_split_string_script(tokens) {
            scripts.push((ShellParseMode::Posix, script));
        }
        return scripts;
    }
    let is_ps = is_ps_executable(cmd_lower);
    let is_posix_shell = matches!(
        cmd_lower,
        "bash" | "sh" | "zsh" | "dash" | "fish" | "ksh" | "ash" | "csh" | "tcsh"
    );
    if is_ps {
        let mut saw_file_flag = false;
        for (i, tok) in tokens.iter().enumerate().skip(1) {
            let l = tok.to_ascii_lowercase();
            let Some(after_prefix) = strip_ps_switch_prefix(&l) else {
                continue;
            };
            if let Some((flag, _rhs)) = after_prefix.split_once([':', '=']) {
                if flag.starts_with('f') && "file".starts_with(flag) {
                    saw_file_flag = true;
                }
                if flag.starts_with('c') && "command".starts_with(flag) {
                    let raw_rhs = tok
                        .split_once([':', '='])
                        .map_or("", |(_, v)| v)
                        .trim();
                    let rest = if i + 1 < tokens.len() {
                        tokens[i + 1..].join(" ")
                    } else {
                        String::new()
                    };
                    let combined = if raw_rhs.is_empty() {
                        rest
                    } else if rest.is_empty() {
                        raw_rhs.to_string()
                    } else {
                        format!("{raw_rhs} {rest}")
                    };
                    if !combined.is_empty() {
                        scripts.push((ShellParseMode::WindowsPowerShell, combined));
                    }
                    return scripts;
                }
            } else {
                if after_prefix.starts_with('f') && "file".starts_with(after_prefix) {
                    saw_file_flag = true;
                }
                if after_prefix.starts_with('c') && "command".starts_with(after_prefix) {
                    if i + 1 < tokens.len() {
                        scripts.push((ShellParseMode::WindowsPowerShell, tokens[i + 1..].join(" ")));
                    }
                    return scripts;
                }
            }
        }
        if !saw_file_flag && !has_ps_encoded_command_flag(tokens) {
            let mut i = 1usize;
            while i < tokens.len() {
                let t = &tokens[i];
                if t == "--%" {
                    break;
                }
                let l = t.to_ascii_lowercase();
                if let Some(after_prefix) = strip_ps_switch_prefix(&l) {
                    let has_inline = after_prefix.contains([':', '=']);
                    let flag_name = after_prefix
                        .split([':', '='])
                        .next()
                        .unwrap_or(after_prefix);
                    let takes_val = matches!(
                        flag_name,
                        "ep" | "executionpolicy"
                            | "w"
                            | "windowstyle"
                            | "if"
                            | "inputformat"
                            | "of"
                            | "outputformat"
                            | "wd"
                            | "workingdirectory"
                            | "configurationname"
                            | "ss"
                            | "settingsfile"
                            | "v"
                            | "version"
                            | "custompipename"
                    );
                    i += if takes_val && !has_inline { 2 } else { 1 };
                    continue;
                }
                scripts.push((ShellParseMode::WindowsPowerShell, tokens[i..].join(" ")));
                break;
            }
        }
        return scripts;
    }
    if cmd_lower == "cmd" {
        for (i, tok) in tokens.iter().enumerate().skip(1) {
            let l = tok.to_ascii_lowercase();
            if matches!(l.as_str(), "/c" | "/k") {
                if i + 1 < tokens.len() {
                    scripts.push((ShellParseMode::Cmd, tokens[i + 1..].join(" ")));
                }
                break;
            }
            if (l.starts_with("/c") || l.starts_with("/k")) && tok.len() > 2 {
                let first = &tok[2..];
                let rest = if i + 1 < tokens.len() {
                    tokens[i + 1..].join(" ")
                } else {
                    String::new()
                };
                let combined = if rest.is_empty() {
                    first.to_string()
                } else {
                    format!("{first} {rest}")
                };
                scripts.push((ShellParseMode::Cmd, combined));
                break;
            }
        }
        return scripts;
    }
    if matches!(
        cmd_lower,
        "invoke-command" | "icm" | "start-process" | "saps"
    ) && tokens.len() > 1
    {
        scripts.push((ShellParseMode::WindowsPowerShell, tokens[1..].join(" ")));
        return scripts;
    }
    if is_posix_shell || matches!(cmd_lower, "su" | "runuser" | "flock") {
        fn next_script_operand(tokens: &[String], mut idx: usize) -> Option<&String> {
            let mut saw_double_dash = false;
            while let Some(t) = tokens.get(idx) {
                if !saw_double_dash && t == "--" {
                    saw_double_dash = true;
                    idx += 1;
                    continue;
                }
                if !saw_double_dash && (t.starts_with('-') || t.starts_with('+')) && t.len() > 1 {
                    let takes_opt_val = matches!(t.as_str(), "-o" | "+o" | "-O" | "+O");
                    idx += if takes_opt_val { 2 } else { 1 };
                    continue;
                }
                return Some(t);
            }
            None
        }
        let mut i = 1usize;
        while i < tokens.len() {
            let tok = &tokens[i];
            if tok == "--" {
                break;
            }
            if let Some(script) = tok.strip_prefix("--command=") {
                if !script.is_empty() {
                    scripts.push((ShellParseMode::Posix, script.to_string()));
                }
                break;
            }
            if tok == "--command" {
                if let Some(script) = next_script_operand(tokens, i + 1) {
                    scripts.push((ShellParseMode::Posix, script.clone()));
                }
                break;
            }
            if tok.starts_with('-') && !tok.starts_with("--") && tok[1..].chars().any(|c| c == 'c')
            {
                if let Some(c_pos) = tok.find('c') {
                    let after_c = &tok[c_pos + 1..];
                    if !after_c.is_empty() {
                        scripts.push((ShellParseMode::Posix, after_c.to_string()));
                    }
                }
                if let Some(script) = next_script_operand(tokens, i + 1) {
                    scripts.push((ShellParseMode::Posix, script.clone()));
                }
                break;
            }
            i += 1;
        }
    }
    scripts
}

fn dotfile_glob_matches_protected(comp: &str) -> bool {
    if comp == "." || comp == ".." || !comp.contains(['*', '?', '[', '{']) {
        return false;
    }
    const PROTECTED_PROBES: [&str; 7] = [
        ".env",
        ".env.local",
        ".ssh",
        ".mehh",
        "auth.json",
        "mcp-auth.json",
        "trust.json",
    ];
    const BENIGN_DECOYS: [&str; 6] = [
        "normal_file.txt",
        "readme.md",
        "src",
        "main.rs",
        "config.json",
        "package.json",
    ];
    if comp.starts_with('.') {
        if comp.to_ascii_lowercase().starts_with(".env") {
            return true;
        }
        let Ok(glob) = globset::GlobBuilder::new(comp)
            .case_insensitive(true)
            .literal_separator(true)
            .build()
        else {
            return false;
        };
        let matcher = glob.compile_matcher();
        return [".env", ".env.local", ".ssh", ".mehh"]
            .iter()
            .any(|name| matcher.is_match(name));
    }

    // Also detect wildcards / brace globs such as `?env`, `*env`, `[.]env`, `[a]uth.json`, or
    // `.{...,e}nv` directly via globset while avoiding false positives on `*`, `*.*`, `*.rs`, `*.json`.
    if comp.len() >= 4 {
        let Ok(glob) = globset::GlobBuilder::new(comp)
            .case_insensitive(true)
            .literal_separator(true)
            .build()
        else {
            return false;
        };
        let matcher = glob.compile_matcher();
        let hits_protected = PROTECTED_PROBES.iter().any(|name| matcher.is_match(name));
        let hits_benign_decoy = BENIGN_DECOYS.iter().any(|decoy| matcher.is_match(decoy));
        return hits_protected && !hits_benign_decoy;
    }
    false
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn expand_simple_braces(input: &str) -> Vec<String> {
    const MAX_EXPANSIONS: usize = 16;
    const MAX_TOTAL_OUT: usize = 64;
    let mut work = vec![input.to_string()];
    let mut out = Vec::new();
    while let Some(cur) = work.pop() {
        if out.len() >= MAX_TOTAL_OUT {
            break;
        }
        let Some(open_idx) = cur.find('{') else {
            out.push(cur);
            if out.len() >= MAX_EXPANSIONS {
                break;
            }
            continue;
        };
        let mut depth = 0usize;
        let mut close_idx = None;
        let mut comma_indices = Vec::new();
        for (rel_idx, ch) in cur[open_idx..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close_idx = Some(open_idx + rel_idx);
                        break;
                    }
                }
                ',' if depth == 1 => comma_indices.push(open_idx + rel_idx),
                _ => {}
            }
        }
        let Some(c_idx) = close_idx else {
            // Malformed braces: fall back to comma splitting with braces trimmed (bounded).
            for part in cur.split(',') {
                if out.len() >= MAX_TOTAL_OUT {
                    break;
                }
                out.push(part.replace(['{', '}'], ""));
            }
            continue;
        };
        if comma_indices.is_empty() {
            out.push(cur);
            continue;
        }
        let prefix = &cur[..open_idx];
        let suffix = &cur[c_idx + 1..];
        let inner = &cur[open_idx + 1..c_idx];
        let options = split_top_level_commas(inner);
        if out.len() + work.len() + options.len() > MAX_EXPANSIONS {
            // Keep checking up to MAX_TOTAL_OUT flat options so protected names past
            // index 16 (e.g. `{a,b,...,z,.env}`) are not skipped while strictly bounding `out`.
            let remaining = MAX_TOTAL_OUT.saturating_sub(out.len());
            for opt in options.into_iter().take(remaining) {
                out.push(format!("{prefix}{opt}{suffix}"));
            }
            if out.len() < MAX_TOTAL_OUT {
                out.push(cur);
            } else {
                break;
            }
            continue;
        }
        for opt in options.into_iter().rev() {
            work.push(format!("{prefix}{opt}{suffix}"));
        }
    }
    out
}

fn for_each_token_path_candidate(tok: &str, mut f: impl FnMut(&str) -> bool) -> bool {
    fn strip_outer(s: &str) -> &str {
        s.trim()
            .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '>' | '<' | '&'))
            .trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')'))
    }
    let check_candidate = |raw: &str, f: &mut dyn FnMut(&str) -> bool| -> bool {
        let stripped = strip_outer(raw);
        for part in split_top_level_commas(stripped) {
            for seg in part.split(';') {
                let p = seg
                    .trim()
                    .trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')'));
                if !p.is_empty() && f(p) {
                    return true;
                }
            }
        }
        false
    };

    if check_candidate(tok, &mut f) {
        return true;
    }
    if let Some((_, rhs)) = tok.split_once('=') {
        if check_candidate(rhs, &mut f) {
            return true;
        }
        if let Some((_, at_rhs)) = rhs.split_once('@') {
            if check_candidate(at_rhs, &mut f) {
                return true;
            }
        }
    }
    if let Some((_, at_rhs)) = tok.split_once('@') {
        if check_candidate(at_rhs, &mut f) {
            return true;
        }
    }
    for (idx, _) in tok.match_indices(':') {
        if check_candidate(&tok[idx + 1..], &mut f) {
            return true;
        }
    }
    false
}

fn token_is_protected_dotfile_glob(tok: &str) -> bool {
    for_each_token_path_candidate(tok, |p| {
        for comp in p.split(['/', '\\']).filter(|c| !c.is_empty()) {
            let trimmed_comp = comp.trim_matches(|c| matches!(c, '"' | '\''));
            if dotfile_glob_matches_protected(trimmed_comp) {
                return true;
            }
        }
        for expanded in expand_simple_braces(p) {
            if is_protected_resolved_path(&expanded) {
                return true;
            }
            for comp in expanded.split(['/', '\\']).filter(|c| !c.is_empty()) {
                let trimmed_comp =
                    comp.trim_matches(|c| matches!(c, '"' | '\'' | '{' | '}' | ','));
                if dotfile_glob_matches_protected(trimmed_comp) {
                    return true;
                }
            }
        }
        false
    })
}

fn token_references_protected_path(tok: &str) -> bool {
    for_each_token_path_candidate(tok, |p| {
        for expanded in expand_simple_braces(p) {
            if is_protected_resolved_path(&expanded) {
                return true;
            }
        }
        false
    })
}

fn skip_dotfile_glob_arg_mask(cmd_lower: &str, tokens: &[String]) -> Vec<bool> {
    let mut skip = vec![false; tokens.len()];
    if tokens.len() <= 1 {
        return skip;
    }
    if cmd_lower == "cargo" {
        if tokens
            .get(1)
            .is_some_and(|s| matches!(s.as_str(), "test" | "nextest" | "bench"))
        {
            let mut i = 2usize;
            let mut after_double_dash = false;
            while i < tokens.len() {
                let t = tokens[i].as_str();
                if !after_double_dash && t == "--" {
                    after_double_dash = true;
                    i += 1;
                    continue;
                }
                if !after_double_dash
                    && matches!(
                        t,
                        "-p" | "--package"
                            | "--manifest-path"
                            | "--target"
                            | "--target-dir"
                            | "--features"
                            | "--test"
                            | "--bench"
                            | "--bin"
                            | "--example"
                    )
                {
                    i += 2.min(tokens.len() - i);
                    continue;
                }
                if after_double_dash || !t.starts_with('-') {
                    skip[i] = true;
                }
                i += 1;
            }
        }
        return skip;
    }

    if !matches!(
        cmd_lower,
        "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "gawk" | "mawk" | "nawk" | "jq"
    ) {
        return skip;
    }

    let mut i = 1usize;
    let mut after_double_dash = false;
    let mut saw_explicit_pattern_or_file = false;
    let mut skipped_first_positional = false;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if !after_double_dash && t == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && t.starts_with('-') && t.len() > 1 {
            if matches!(t, "-f" | "--file" | "--from-file") {
                saw_explicit_pattern_or_file = true;
                i += 2.min(tokens.len() - i);
                continue;
            }
            if t.starts_with("-f") || t.starts_with("--file=") || t.starts_with("--from-file=") {
                saw_explicit_pattern_or_file = true;
                i += 1;
                continue;
            }
            let takes_pattern = match cmd_lower {
                "grep" | "egrep" | "fgrep" | "rg" => matches!(t, "-e" | "--regexp"),
                "sed" => matches!(t, "-e" | "--expression"),
                "awk" | "gawk" | "mawk" | "nawk" => matches!(t, "-e" | "--source"),
                _ => false,
            };
            if takes_pattern {
                saw_explicit_pattern_or_file = true;
                if i + 1 < tokens.len() {
                    skip[i + 1] = true;
                }
                i += 2.min(tokens.len() - i);
                continue;
            }
            if matches!(
                cmd_lower,
                "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "gawk" | "mawk" | "nawk"
            ) && (t.starts_with("--regexp=")
                || t.starts_with("--expression=")
                || t.starts_with("--source=")
                || t.starts_with("-e"))
            {
                saw_explicit_pattern_or_file = true;
                skip[i] = true;
                i += 1;
                continue;
            }
            if !t.starts_with("--")
                && matches!(cmd_lower, "grep" | "egrep" | "fgrep" | "rg" | "sed")
            {
                let rest = &t[1..];
                let mut consumed_pair = false;
                for (b_idx, c) in rest.char_indices() {
                    if c == 'e' {
                        saw_explicit_pattern_or_file = true;
                        let is_last = b_idx + 1 == rest.len();
                        if is_last {
                            if i + 1 < tokens.len() {
                                skip[i + 1] = true;
                            }
                            i += 2.min(tokens.len() - i);
                        } else {
                            skip[i] = true;
                            i += 1;
                        }
                        consumed_pair = true;
                        break;
                    }
                    if c == 'f' {
                        saw_explicit_pattern_or_file = true;
                        let is_last = b_idx + 1 == rest.len();
                        i += if is_last {
                            2.min(tokens.len() - i)
                        } else {
                            1
                        };
                        consumed_pair = true;
                        break;
                    }
                }
                if consumed_pair {
                    continue;
                }
            }
            if cmd_lower == "jq" && matches!(t, "--arg" | "--argjson") {
                if i + 2 < tokens.len() {
                    skip[i + 2] = true;
                }
                i += 3.min(tokens.len() - i);
                continue;
            }
            if cmd_lower == "jq" && matches!(t, "--slurpfile" | "--rawfile") {
                i += 3.min(tokens.len() - i);
                continue;
            }
            let consumes_next_value = match cmd_lower {
                "grep" | "egrep" | "fgrep" | "rg" => matches!(
                    t,
                    "-m" | "--max-count"
                        | "-A"
                        | "--after-context"
                        | "-B"
                        | "--before-context"
                        | "-C"
                        | "--context"
                        | "-g"
                        | "--glob"
                        | "--iglob"
                        | "-t"
                        | "--type"
                        | "-T"
                        | "--type-not"
                        | "--type-add"
                        | "--color"
                        | "--colour"
                        | "--encoding"
                ),
                "awk" | "gawk" | "mawk" | "nawk" => {
                    matches!(t, "-F" | "--field-separator" | "-v" | "--assign" | "-W")
                }
                "jq" => matches!(t, "-L" | "--library-path" | "--indent"),
                _ => false,
            };
            if consumes_next_value {
                i += 2.min(tokens.len() - i);
                continue;
            }
            i += 1;
            continue;
        }

        if !saw_explicit_pattern_or_file && !skipped_first_positional {
            skip[i] = true;
            skipped_first_positional = true;
        }
        i += 1;
    }
    skip
}

fn detect_dangerous_shell_in_segments(
    segments: &[Vec<String>],
    mode: ShellParseMode,
    depth: usize,
) -> Option<&'static str> {
    for seg in segments {
        if seg.iter().any(|t| token_references_protected_path(t)) {
            return Some("Accessing protected path via shell");
        }
        let mut idx = 0usize;
        while idx < seg.len() && is_env_assignment_word(&seg[idx]) {
            idx += 1;
        }
        if idx >= seg.len() {
            if seg.iter().any(|t| token_is_protected_dotfile_glob(t)) {
                return Some("Globbing a dotfile may read environment files");
            }
            continue;
        }
        let (owned_tokens, skipped_tokens) = normalize_segment_tokens(&seg[idx..], mode);
        let tokens = owned_tokens.as_slice();
        if skipped_tokens
            .iter()
            .any(|t| token_is_protected_dotfile_glob(t))
        {
            return Some("Globbing a dotfile may read environment files");
        }
        if tokens.is_empty() {
            continue;
        }
        let cmd_word = tokens[0].trim_start_matches(['(', '{']);
        let cmd_key = mehh_execpolicy::executable_key(cmd_word);
        let cmd_lower = cmd_key.as_str();

        if is_ps_executable(cmd_lower) && has_ps_encoded_command_flag(tokens) {
            return Some("Encoded PowerShell command execution");
        }

        if depth < MAX_SHELL_RECURSION {
            for (nested_mode, script) in extract_nested_shell_scripts(cmd_lower, tokens, mode) {
                if let Some(reason) =
                    detect_dangerous_shell_with_depth(&script, &[nested_mode], depth + 1)
                {
                    return Some(reason);
                }
            }
        }

        if cmd_lower == "rm" {
            let has_recurse = tokens[1..]
                .iter()
                .any(|t| is_posix_rm_recurse_flag(t) || is_ps_recurse_flag(&t.to_ascii_lowercase()));
            if has_recurse && tokens[1..].iter().any(|t| is_catastrophic_delete_target(t)) {
                return Some("Recursive root or home directory deletion");
            }
        }

        if matches!(
            cmd_lower,
            "remove-item" | "ri" | "del" | "erase" | "rd" | "rmdir"
        ) {
            let has_recurse = tokens[1..].iter().any(|t| {
                let l = t.to_ascii_lowercase();
                is_ps_recurse_flag(&l)
                    || (l.starts_with('/') && l[1..].split('/').any(|part| part == "s"))
            });
            if has_recurse && tokens[1..].iter().any(|t| is_catastrophic_delete_target(t)) {
                return Some("Recursive deletion of root/drive/home");
            }
        }

        if cmd_lower == "dd"
            && (tokens[1..]
                .iter()
                .any(|t| t.to_ascii_lowercase().starts_with("of=/dev/"))
                || (mode == ShellParseMode::Cmd
                    && tokens[1..].windows(2).any(|w| {
                        w[0].eq_ignore_ascii_case("of")
                            && w[1].to_ascii_lowercase().starts_with("/dev/")
                    })))
        {
            return Some("Raw block device write");
        }

        let skip_mask = skip_dotfile_glob_arg_mask(cmd_lower, tokens);
        if tokens
            .iter()
            .enumerate()
            .any(|(i, t)| !skip_mask[i] && token_is_protected_dotfile_glob(t))
        {
            return Some("Globbing a dotfile may read environment files");
        }
    }
    None
}

fn detect_dangerous_shell_with_depth(
    cmd: &str,
    modes: &[ShellParseMode],
    depth: usize,
) -> Option<&'static str> {
    if depth > 0 {
        if let Some(rule) = match_dangerous_shell_rule(cmd) {
            return Some(rule.desc);
        }
    }
    for &mode in modes {
        let Ok(segments) = split_shell_segments_checked(cmd, mode, 0) else {
            return Some("Shell command nesting exceeded parser depth limit");
        };
        if let Some(reason) = detect_dangerous_shell_in_segments(&segments, mode, depth) {
            return Some(reason);
        }
    }
    None
}

fn detect_dangerous_shell_for_tool(tool_name: &str, cmd: &str) -> Option<&'static str> {
    detect_dangerous_shell_with_depth(cmd, ShellParseMode::modes_for_tool(tool_name), 0)
}

/// Returns the explicit `path` argument, or `"."` for `ls`/`find`/`grep` when omitted.
pub(crate) fn effective_path_arg(ctx: &ToolInspectionContext) -> Option<&str> {
    ctx.args.get("path").and_then(|v| v.as_str()).or_else(|| {
        matches!(
            ctx.tool_name.to_ascii_lowercase().as_str(),
            "ls" | "find" | "grep"
        )
        .then_some(".")
    })
}

/// Normalizes path for boundary and security checks.
fn normalize_path_for_check(base: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    let mut components = Vec::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Some(last) = components.last() {
                    if matches!(last, std::path::Component::Normal(_)) {
                        components.pop();
                        continue;
                    }
                }
                components.push(comp);
            }
            _ => components.push(comp),
        }
    }
    let collapsed: PathBuf = components.into_iter().collect();
    #[cfg(windows)]
    {
        PathBuf::from(
            collapsed
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace('/', "\\"),
        )
    }
    #[cfg(not(windows))]
    {
        collapsed
    }
}

/// Maximum symlink hops followed while resolving a path. A cycle or an
/// excessively chained link fails closed rather than looping forever.
const MAX_SYMLINK_HOPS: usize = 32;

/// Resolves symlinks in the part of `target` that exists, then appends the
/// remaining components. Returns `None` when resolution cannot be established,
/// so callers can fail closed instead of checking a misleading lexical path.
pub fn resolve_existing_path(base: &Path, target: &str) -> Option<PathBuf> {
    let path = Path::new(target);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    resolve_path_tail(joined.as_path(), Vec::new(), 0)
}

/// Strips trailing `/` and `/.` segments before `canonicalize`/`read_link`
/// so a dangling symlink queried as `notes/.` or `notes/` still resolves its target.
fn normalize_probe_trailing(probe: &Path) -> PathBuf {
    if probe.as_os_str().is_empty() {
        return probe.to_path_buf();
    }
    let collected: PathBuf = probe.components().collect();
    if collected.as_os_str().is_empty() {
        probe.to_path_buf()
    } else {
        collected
    }
}

/// Walks `probe` toward an existing ancestor, collecting missing components in
/// `tail`. When a missing component is itself a dangling symlink, its target is
/// resolved (relative targets against the link's parent) and the search
/// continues from there, matching `mehh_tools::core::fs::resolve_write_target`.
fn resolve_path_tail(
    probe: &Path,
    mut tail: Vec<std::ffi::OsString>,
    hops: usize,
) -> Option<PathBuf> {
    if hops > MAX_SYMLINK_HOPS {
        return None;
    }
    let normalized = normalize_probe_trailing(probe);
    let probe = normalized.as_path();
    match std::fs::canonicalize(probe) {
        Ok(resolved) => {
            let mut resolved = resolved;
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            Some(resolved)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // The old code only pushed the link's own name, so a dangling
            // symlink to a protected file looked benign. `read_link` reveals
            // the real target; an unresolvable link fails closed below.
            match std::fs::read_link(probe) {
                Ok(link_target) => {
                    let resolved_target = if link_target.is_absolute() {
                        link_target
                    } else {
                        probe.parent()?.join(link_target)
                    };
                    resolve_path_tail(&resolved_target, tail, hops + 1)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // An ordinary missing component, not a symlink: peel it.
                    tail.push(probe.file_name()?.to_os_string());
                    resolve_path_tail(probe.parent()?, tail, hops)
                }
                // A link we cannot read cannot be proven safe.
                Err(_) => None,
            }
        }
        Err(_) => None,
    }
}

/// Canonical paths carry a `\\?\` or `\\?\UNC\` prefix on Windows that does not
/// compare equal to the lexical paths used in inspection results. Drop it while
/// keeping the original `OsString` when no stripping is needed.
fn displayable_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match crate::settings::strip_windows_verbatim_prefix(&text) {
        std::borrow::Cow::Borrowed(stripped) if stripped == text.as_ref() => path,
        stripped => PathBuf::from(stripped.as_ref()),
    }
}

/// Returns true if a single normalized path component is a protected secret/config target.
/// Strips Windows NTFS Alternate Data Streams (`file::$DATA`) before comparison.
pub(crate) fn is_protected_path_component(component: &str) -> bool {
    let without_drive = if component.len() >= 2
        && component.as_bytes()[0].is_ascii_alphabetic()
        && component.as_bytes()[1] == b':'
    {
        &component[2..]
    } else {
        component
    };
    let has_ads = without_drive.contains(':');
    let base = without_drive
        .split_once(':')
        .map_or(without_drive, |(head, _)| head);
    let component = base.trim_end_matches(['.', ' ']);
    if !has_ads && mehh_sandbox::is_public_env_template_name(component) {
        return false;
    }
    component.eq_ignore_ascii_case(".mehh")
        || component.eq_ignore_ascii_case(".ssh")
        || component.eq_ignore_ascii_case(".env")
        || component
            .as_bytes()
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b".env."))
        || component.eq_ignore_ascii_case("auth.json")
        || component.eq_ignore_ascii_case("mcp-auth.json")
        || component.eq_ignore_ascii_case("trust.json")
}

/// Checks normalized path components (supporting both `/` and `\` and UNC paths)
/// rather than naive substring matching.
pub fn is_protected_resolved_path(resolved_str: &str) -> bool {
    resolved_str
        .split(['/', '\\'])
        .filter(|comp| !comp.is_empty())
        .any(is_protected_path_component)
}

#[expect(clippy::expect_used, reason = "compile-time constant regex set")]
static DANGEROUS_PATTERN_SET: std::sync::LazyLock<regex::RegexSet> =
    std::sync::LazyLock::new(|| {
        regex::RegexSet::new(DANGEROUS_SHELL_PATTERNS.iter().map(|rule| rule.pattern))
            .expect("dangerous shell patterns remain valid in RegexSet")
    });

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static ENV_FILE_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(ENV_FILE_PATTERN_STR).expect("env file pattern remains valid regex")
});

static SAFE_COMMAND_PATTERNS: &[(&str, &str)] = &[
    ("git status", r"^git\s+status(\s+.*)?$"),
    ("git diff", r"^git\s+diff(\s+.*)?$"),
    ("git log", r"^git\s+log(\s+.*)?$"),
    ("git show", r"^git\s+show(\s+.*)?$"),
    ("git branch", r"^git\s+branch(\s+.*)?$"),
    ("git rev-parse", r"^git\s+rev-parse(\s+.*)?$"),
    ("cargo tree", r"^cargo\s+tree$"),
    ("cargo version", r"^cargo\s+version$"),
    ("ls", r"^ls(\s+.*)?$"),
    ("dir", r"^dir(\s+.*)?$"),
    ("pwd", r"^pwd(\s+.*)?$"),
    ("which", r"^which(\s+.*)?$"),
    ("echo", r"^echo(\s+.*)?$"),
    ("Get-ChildItem", r"^Get-ChildItem(\s+.*)?$"),
    ("Get-Location", r"^Get-Location(\s+.*)?$"),
];

#[expect(clippy::expect_used, reason = "compile-time constant regex set")]
static SAFE_COMMAND_SET: std::sync::LazyLock<regex::RegexSet> = std::sync::LazyLock::new(|| {
    regex::RegexSet::new(SAFE_COMMAND_PATTERNS.iter().map(|&(_, pat)| pat))
        .expect("safe command patterns remain valid in RegexSet")
});

/// Shared optional `EditUndoStore` handle attached to `ToolInspectionManager` and inspectors.
pub type UndoStoreSlot =
    std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<mehh_tools::EditUndoStore>>>>;

fn new_undo_store_slot() -> UndoStoreSlot {
    std::sync::Arc::new(std::sync::RwLock::new(None))
}

const MAX_MULTI_FILE_PREVIEW_LINES: usize = 12;

pub(crate) struct ResolvedToolTarget {
    pub(crate) binding_key: Option<String>,
    pub(crate) display_label: String,
    pub(crate) resolved: PathBuf,
    pub(crate) resolved_utf8: String,
}

pub(crate) enum ExtractedTargets {
    SinglePath,
    Multi {
        targets: Vec<ResolvedToolTarget>,
        preview: Option<String>,
        tx_id: Option<u64>,
        single_approved_path: Option<PathBuf>,
    },
    Deny(String),
}

fn format_capped_preview_lines(lines: Vec<String>, header: Option<&str>) -> String {
    let total = lines.len();
    let mut rendered: Vec<String> = lines.into_iter().take(MAX_MULTI_FILE_PREVIEW_LINES).collect();
    if total > MAX_MULTI_FILE_PREVIEW_LINES {
        rendered.push(format!("... (+{} more)", total - MAX_MULTI_FILE_PREVIEW_LINES));
    }
    match header {
        Some(h) if rendered.is_empty() => h.to_string(),
        Some(h) => format!("{h}\n{}", rendered.join("\n")),
        None => rendered.join("\n"),
    }
}

fn format_patch_ops_preview(ops: &[mehh_tools::apply_patch::PatchPathOp]) -> String {
    use mehh_tools::apply_patch::PatchPathOp;
    let lines = ops
        .iter()
        .map(|op| match op {
            PatchPathOp::Add(p) => format!("A {p}"),
            PatchPathOp::Delete(p) => format!("D {p}"),
            PatchPathOp::Update(p) => format!("M {p}"),
            PatchPathOp::Move { from, to } => format!("R {from} -> {to}"),
        })
        .collect();
    format_capped_preview_lines(lines, None)
}

fn format_undo_targets_preview(tx_id: u64, labels: &[String]) -> String {
    let mut deduped = Vec::with_capacity(labels.len());
    for label in labels {
        if !deduped.iter().any(|seen| seen == label) {
            deduped.push(label.clone());
        }
    }
    format_capped_preview_lines(deduped, Some(&format!("undo tx #{tx_id}:")))
}

fn resolve_displayable_utf8(base: &Path, raw: &str, err_context: &str) -> Result<(PathBuf, String), String> {
    let resolved = resolve_existing_path(base, raw)
        .ok_or_else(|| format!("Cannot safely resolve {err_context} '{raw}'; access is denied."))?;
    let utf8 = resolved
        .to_str()
        .ok_or_else(|| format!("Cannot safely resolve {err_context} '{raw}'; access is denied."))?;
    let stripped = crate::settings::strip_windows_verbatim_prefix(utf8).into_owned();
    Ok((PathBuf::from(&stripped), stripped))
}

pub(crate) fn extract_multi_targets(
    ctx: &ToolInspectionContext,
    undo_store: Option<&UndoStoreSlot>,
) -> ExtractedTargets {
    if ctx.tool_name.eq_ignore_ascii_case("apply_patch") {
        let Some(raw_patch) = mehh_tools::apply_patch::extract_patch_input(&ctx.args) else {
            return ExtractedTargets::Deny(
                "Missing required parameter 'patch' for 'apply_patch'".to_string(),
            );
        };
        let ops = match mehh_tools::apply_patch::extract_patch_paths(raw_patch) {
            Ok(ops) if !ops.is_empty() => ops,
            Ok(_) => {
                return ExtractedTargets::Deny(
                    "Invalid patch: patch contains no file operations".to_string(),
                );
            }
            Err(err) => {
                return ExtractedTargets::Deny(format!(
                    "Invalid patch payload for 'apply_patch': {err}"
                ));
            }
        };

        let preview = format_patch_ops_preview(&ops);
        let mut targets = Vec::with_capacity(ops.len() * 2);
        for op in &ops {
            let pair: [&str; 2] = match op {
                mehh_tools::apply_patch::PatchPathOp::Add(p)
                | mehh_tools::apply_patch::PatchPathOp::Delete(p)
                | mehh_tools::apply_patch::PatchPathOp::Update(p) => [p.as_str(), ""],
                mehh_tools::apply_patch::PatchPathOp::Move { from, to } => {
                    [from.as_str(), to.as_str()]
                }
            };
            for raw in pair.into_iter().filter(|s| !s.is_empty()) {
                match resolve_displayable_utf8(&ctx.cwd, raw, "path") {
                    Ok((resolved, resolved_utf8)) => {
                        targets.push(ResolvedToolTarget {
                            binding_key: Some(raw.to_string()),
                            display_label: raw.to_string(),
                            resolved,
                            resolved_utf8,
                        });
                    }
                    Err(reason) => return ExtractedTargets::Deny(reason),
                }
            }
        }
        return ExtractedTargets::Multi {
            targets,
            preview: Some(preview),
            tx_id: None,
            single_approved_path: None,
        };
    }

    if ctx.tool_name.eq_ignore_ascii_case("undo_edit") {
        enum UndoScope {
            File,
            LastTx,
        }

        let path_arg = match ctx.args.get("path") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
            Some(_) => {
                return ExtractedTargets::Deny(
                    "Invalid parameter 'path' for 'undo_edit': expected a non-empty string"
                        .to_string(),
                );
            }
        };
        let scope_arg = match ctx.args.get("scope") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if s == "file" => Some(UndoScope::File),
            Some(serde_json::Value::String(s)) if s == "last_tx" => Some(UndoScope::LastTx),
            Some(_) => {
                return ExtractedTargets::Deny(
                    "Invalid parameter 'scope' for 'undo_edit': expected 'file' or 'last_tx'"
                        .to_string(),
                );
            }
        };
        match (path_arg, scope_arg) {
            (Some(_), Some(UndoScope::LastTx)) => {
                return ExtractedTargets::Deny(
                    "Conflicting arguments for 'undo_edit': 'path' cannot be set when scope is 'last_tx'"
                        .to_string(),
                );
            }
            (None, Some(UndoScope::File)) => {
                return ExtractedTargets::Deny(
                    "Missing required parameter 'path' for 'undo_edit' when scope is 'file'"
                        .to_string(),
                );
            }
            (Some(raw_path), None | Some(UndoScope::File)) => {
                if let Some(store) = undo_store.and_then(|slot| mehh_ai::read_recover(slot).clone())
                {
                    let (resolved_req, resolved_req_utf8) =
                        match resolve_displayable_utf8(&ctx.cwd, raw_path, "path") {
                            Ok(v) => v,
                            Err(reason) => return ExtractedTargets::Deny(reason),
                        };
                    let trimmed_path = raw_path.trim();
                    let trimmed_target = if trimmed_path != raw_path {
                        match resolve_displayable_utf8(&ctx.cwd, trimmed_path, "path") {
                            Ok(v) => Some(v),
                            Err(reason) => return ExtractedTargets::Deny(reason),
                        }
                    } else {
                        None
                    };
                    let (file_rev, recorded) =
                        store.peek_file_recorded_targets_with_rev(&resolved_req);
                    let mut targets = Vec::with_capacity(2 + recorded.len());
                    targets.push(ResolvedToolTarget {
                        binding_key: None,
                        display_label: trimmed_path.to_string(),
                        resolved: resolved_req.clone(),
                        resolved_utf8: resolved_req_utf8.clone(),
                    });
                    if let Some((res_trim, res_trim_utf8)) = trimmed_target {
                        if normalize_path_for_check(&ctx.cwd, &res_trim_utf8)
                            != normalize_path_for_check(&ctx.cwd, &resolved_req_utf8)
                        {
                            targets.push(ResolvedToolTarget {
                                binding_key: None,
                                display_label: trimmed_path.to_string(),
                                resolved: res_trim,
                                resolved_utf8: res_trim_utf8,
                            });
                        }
                    }
                    let mut diff_labels: Vec<String> = Vec::new();
                    for rec in recorded {
                        let Some(rec_str) = rec.to_str() else {
                            return ExtractedTargets::Deny(
                                "Cannot safely inspect non-UTF-8 recorded undo target; access is denied."
                                    .to_string(),
                            );
                        };
                        let (res_rec, res_rec_utf8) = match resolve_displayable_utf8(
                            &ctx.cwd,
                            rec_str,
                            "recorded undo target",
                        ) {
                            Ok(v) => v,
                            Err(reason) => return ExtractedTargets::Deny(reason),
                        };
                        if normalize_path_for_check(&ctx.cwd, &res_rec_utf8)
                            != normalize_path_for_check(&ctx.cwd, &resolved_req_utf8)
                        {
                            diff_labels.push(res_rec_utf8.clone());
                            targets.push(ResolvedToolTarget {
                                binding_key: None,
                                display_label: res_rec_utf8.clone(),
                                resolved: res_rec,
                                resolved_utf8: res_rec_utf8,
                            });
                        }
                    }
                    let preview = if diff_labels.is_empty() {
                        trimmed_path.to_string()
                    } else {
                        format!(
                            "{} (recorded target: {})",
                            trimmed_path,
                            diff_labels.join(", ")
                        )
                    };
                    return ExtractedTargets::Multi {
                        targets,
                        preview: Some(preview),
                        tx_id: Some(file_rev),
                        single_approved_path: Some(resolved_req),
                    };
                }
                return ExtractedTargets::SinglePath;
            }
            (None, None | Some(UndoScope::LastTx)) => {}
        }

        let Some(store) = undo_store.and_then(|slot| mehh_ai::read_recover(slot).clone()) else {
            return ExtractedTargets::Deny(
                "Cannot inspect undo_edit (scope='last_tx'): undo store is not attached".to_string(),
            );
        };
        let Some((tx_id, undo_targets)) = store.peek_last_transaction_targets() else {
            return ExtractedTargets::Multi {
                targets: Vec::new(),
                preview: Some("undo last transaction (no pending edits)".to_string()),
                tx_id: None,
                single_approved_path: None,
            };
        };
        if undo_targets.is_empty() {
            return ExtractedTargets::Multi {
                targets: Vec::new(),
                preview: Some("undo last transaction (no pending edits)".to_string()),
                tx_id: None,
                single_approved_path: None,
            };
        }

        let cwd_stripped = resolve_displayable_utf8(&ctx.cwd, "", "current working directory")
            .ok()
            .map(|(_, s)| s);
        let format_label = |utf8: &str| {
            cwd_stripped
                .as_deref()
                .and_then(|cwd_str| Path::new(utf8).strip_prefix(Path::new(cwd_str)).ok())
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| utf8.to_string())
        };
        let mut targets = Vec::with_capacity(undo_targets.len() * 2);
        let mut preview_labels = Vec::with_capacity(undo_targets.len());

        for ut in &undo_targets {
            let Some(path_str) = ut.path.to_str() else {
                return ExtractedTargets::Deny(
                    "Cannot safely inspect non-UTF-8 undo target path; access is denied."
                        .to_string(),
                );
            };
            let Some(rec_str) = ut.recorded_target.to_str() else {
                return ExtractedTargets::Deny(
                    "Cannot safely inspect non-UTF-8 recorded undo target; access is denied."
                        .to_string(),
                );
            };
            let (res_path, res_path_utf8) =
                match resolve_displayable_utf8(&ctx.cwd, path_str, "undo target") {
                    Ok(v) => v,
                    Err(reason) => return ExtractedTargets::Deny(reason),
                };
            let (res_rec, res_rec_utf8) =
                match resolve_displayable_utf8(&ctx.cwd, rec_str, "recorded undo target") {
                    Ok(v) => v,
                    Err(reason) => return ExtractedTargets::Deny(reason),
                };

            let display_label = format_label(&res_path_utf8);
            preview_labels.push(display_label.clone());

            targets.push(ResolvedToolTarget {
                binding_key: Some(ut.queue_key.clone()),
                display_label,
                resolved: res_path,
                resolved_utf8: res_path_utf8.clone(),
            });

            if normalize_path_for_check(&ctx.cwd, &res_rec_utf8)
                != normalize_path_for_check(&ctx.cwd, &res_path_utf8)
            {
                let rec_label = format_label(&res_rec_utf8);
                preview_labels.push(rec_label.clone());
                targets.push(ResolvedToolTarget {
                    binding_key: None,
                    display_label: rec_label,
                    resolved: res_rec,
                    resolved_utf8: res_rec_utf8,
                });
            }
        }

        return ExtractedTargets::Multi {
            targets,
            preview: Some(format_undo_targets_preview(tx_id, &preview_labels)),
            tx_id: Some(tx_id),
            single_approved_path: None,
        };
    }

    // Validate `edit` arguments before permission/approval prompts when edit
    // payload fields are supplied (path-only contexts remain allowed so policy
    // inspection and existing path-scoped tests stay unaffected).
    if ctx.tool_name.eq_ignore_ascii_case("edit") && mehh_tools::edit::has_edit_payload(&ctx.args) {
        if let Err(err) = mehh_tools::edit::validate_edit_params(&ctx.args) {
            return ExtractedTargets::Deny(err);
        }
    }

    ExtractedTargets::SinglePath
}

/// Priority 1 Inspector: Enforces invariant security constraints across ALL modes.
pub struct SecurityInspector {
    undo_store: UndoStoreSlot,
}

impl SecurityInspector {
    pub fn new() -> Self {
        Self::with_undo_store(new_undo_store_slot())
    }

    pub fn with_undo_store(undo_store: UndoStoreSlot) -> Self {
        Self { undo_store }
    }

    pub(crate) fn inspect_with_targets(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &ExtractedTargets,
    ) -> InspectionVerdict {
        match extracted {
            ExtractedTargets::Deny(reason) => {
                return InspectionVerdict::Deny {
                    reason: reason.clone(),
                };
            }
            ExtractedTargets::Multi {
                targets, preview, ..
            } => {
                for t in targets {
                    if is_protected_resolved_path(&t.resolved_utf8) {
                        return InspectionVerdict::Deny {
                            reason: format!(
                                "Access to protected path '{}' is blocked by security policy.",
                                t.display_label
                            ),
                        };
                    }
                }
                if !targets.is_empty() {
                    let (_, cwd_real_str) =
                        match resolve_displayable_utf8(&ctx.cwd, "", "current working directory") {
                            Ok(v) => v,
                            Err(reason) => return InspectionVerdict::Deny { reason },
                        };
                    let cwd_base = Path::new(&cwd_real_str);
                    let cwd_norm = normalize_path_for_check(cwd_base, "");
                    let mut out_of_cwd: Vec<String> = Vec::new();
                    for t in targets {
                        let target_path = normalize_path_for_check(cwd_base, &t.resolved_utf8);
                        if !target_path.starts_with(&cwd_norm)
                            && !out_of_cwd.iter().any(|seen| seen == &t.display_label)
                        {
                            out_of_cwd.push(t.display_label.clone());
                        }
                    }
                    if !out_of_cwd.is_empty() {
                        return InspectionVerdict::RequireApproval {
                            reason: format!(
                                "File modification outside current working directory requires approval: {}",
                                out_of_cwd.join(", ")
                            ),
                            preview: preview.clone(),
                        };
                    }
                }
            }
            ExtractedTargets::SinglePath => {
                // 1. Guard paths on any tool that carries one. Resolve symlinks first:
                // the lexical path can point inside cwd while the real target is outside.
                if let Some(raw_path_val) = effective_path_arg(ctx) {
                    let trimmed_path_val = raw_path_val.trim();
                    let variants: [&str; 2] = if trimmed_path_val != raw_path_val {
                        [raw_path_val, trimmed_path_val]
                    } else {
                        [raw_path_val, ""]
                    };
                    let mut out_of_cwd_verdict: Option<InspectionVerdict> = None;
                    for path_val in variants.into_iter().filter(|s| !s.is_empty()) {
                        let resolved = match resolve_existing_path(&ctx.cwd, path_val) {
                            Some(path) => path,
                            None => {
                                return InspectionVerdict::Deny {
                                    reason: format!(
                                        "Cannot safely resolve path '{path_val}'; access is denied."
                                    ),
                                };
                            }
                        };
                        let resolved_str = match resolved.to_str() {
                            Some(path) => crate::settings::strip_windows_verbatim_prefix(path),
                            None => {
                                return InspectionVerdict::Deny {
                                    reason: format!(
                                        "Cannot safely resolve path '{path_val}'; access is denied."
                                    ),
                                };
                            }
                        };
                        if is_protected_resolved_path(resolved_str.as_ref()) {
                            return InspectionVerdict::Deny {
                                reason: format!(
                                    "Access to protected path '{path_val}' is blocked by security policy."
                                ),
                            };
                        }

                        if matches!(
                            ctx.tool_name.to_ascii_lowercase().as_str(),
                            "edit" | "write" | "undo_edit"
                        ) {
                            // `resolved_str` is canonical, so the cwd must be canonical too;
                            // otherwise a symlinked/junction cwd causes a false out-of-cwd prompt.
                            let cwd_real = match resolve_existing_path(&ctx.cwd, "") {
                                Some(p) => p,
                                None => {
                                    return InspectionVerdict::Deny {
                                        reason: format!(
                                            "Cannot safely resolve current working directory '{}'; access is denied.",
                                            ctx.cwd.display()
                                        ),
                                    };
                                }
                            };
                            let cwd_real_str = match cwd_real.to_str() {
                                Some(s) => crate::settings::strip_windows_verbatim_prefix(s),
                                None => {
                                    return InspectionVerdict::Deny {
                                        reason: "Cannot safely resolve current working directory; access is denied."
                                            .to_string(),
                                    };
                                }
                            };
                            let cwd_base = Path::new(cwd_real_str.as_ref());
                            let target_path =
                                normalize_path_for_check(cwd_base, resolved_str.as_ref());
                            let cwd_norm = normalize_path_for_check(cwd_base, "");
                            if !target_path.starts_with(&cwd_norm)
                                && out_of_cwd_verdict.is_none()
                            {
                                out_of_cwd_verdict = Some(InspectionVerdict::RequireApproval {
                                    reason: format!(
                                        "File modification outside current working directory requires approval: '{path_val}'"
                                    ),
                                    preview: Some(path_val.to_string()),
                                });
                            }
                        }
                    }
                    if let Some(verdict) = out_of_cwd_verdict {
                        return verdict;
                    }
                }
            }
        }

        // 2. Guard against catastrophic shell commands across all shell tool aliases
        if mehh_execpolicy::is_shell_tool(&ctx.tool_name) {
            if let Some(cmd) = ctx.args.get("command").and_then(|v| v.as_str()) {
                if let Some(rule) = match_dangerous_shell_rule(cmd) {
                    return InspectionVerdict::Deny {
                        reason: format!(
                            "Command blocked by security policy [{}]: {}. {} ('{cmd}')",
                            rule.id, rule.desc, rule.hint
                        ),
                    };
                }
                if let Some(desc) = detect_dangerous_shell_for_tool(&ctx.tool_name, cmd) {
                    return InspectionVerdict::Deny {
                        reason: format!(
                            "Command blocked by security policy: {desc}. Re-run without the blocked segment or path ('{cmd}')"
                        ),
                    };
                }
            }
        }

        InspectionVerdict::Allow
    }
}

impl Default for SecurityInspector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ToolInspector for SecurityInspector {
    fn name(&self) -> &str {
        "security_inspector"
    }

    async fn inspect(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        let extracted = extract_multi_targets(ctx, Some(&self.undo_store));
        self.inspect_with_targets(ctx, &extracted)
    }
}

/// Priority 2 Inspector: Enforces user permission mode and granular rule overrides.
pub struct PermissionInspector {
    mode: PermissionMode,
    store: crate::permissions::PermissionStore,
    undo_store: UndoStoreSlot,
}

impl PermissionInspector {
    pub fn new(mode: PermissionMode) -> Self {
        Self::new_with_store(mode, crate::permissions::PermissionStore::default())
    }

    pub fn new_with_store(
        mode: PermissionMode,
        store: crate::permissions::PermissionStore,
    ) -> Self {
        Self::new_with_store_and_undo_store(mode, store, new_undo_store_slot())
    }

    pub fn new_with_store_and_undo_store(
        mode: PermissionMode,
        store: crate::permissions::PermissionStore,
        undo_store: UndoStoreSlot,
    ) -> Self {
        Self {
            mode,
            store,
            undo_store,
        }
    }

    pub fn store(&self) -> &crate::permissions::PermissionStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut crate::permissions::PermissionStore {
        &mut self.store
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    fn parse_mode_for_tool(tool_name: &str) -> ShellParseMode {
        match mehh_execpolicy::ShellDialect::for_tool(tool_name) {
            mehh_execpolicy::ShellDialect::PowerShell => ShellParseMode::WindowsPowerShell,
            mehh_execpolicy::ShellDialect::Cmd => ShellParseMode::Cmd,
            mehh_execpolicy::ShellDialect::Posix => ShellParseMode::Posix,
        }
    }

    fn is_read_only_git_branch_flag(tok: &str) -> bool {
        matches!(
            tok,
            "-a" | "--all"
                | "-r"
                | "--remotes"
                | "-l"
                | "--list"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--show-current"
                | "--merged"
                | "--no-merged"
                | "--contains"
                | "--no-contains"
                | "--points-at"
                | "--color"
                | "--no-color"
                | "--column"
                | "--no-column"
                | "-i"
                | "--ignore-case"
                | "--abbrev"
                | "--no-abbrev"
        ) || tok.starts_with("--sort=")
            || tok.starts_with("--format=")
            || tok.starts_with("--color=")
            || tok.starts_with("--column=")
            || tok.starts_with("--abbrev=")
    }

    fn safe_git_read_only_args(prefix: &str, tool_name: &str, trimmed_cmd: &str) -> bool {
        let mode = Self::parse_mode_for_tool(tool_name);
        let Ok(segs) = split_shell_segments_checked(trimmed_cmd, mode, 0) else {
            return false;
        };
        if segs.len() != 1 || segs[0].len() < 2 {
            return false;
        }
        let args = &segs[0][2..];
        let mut after_double_dash = false;
        // Reject external/absolute/home paths and parent traversal segments
        // both directly and after any git `<rev>:` prefix or flag `:`/`=` separator
        // (e.g. `:0:../secret.txt`, `-L1,1:../sibling`, `--relative=..`).
        let has_unsafe_path = |p: &str| {
            p.starts_with('/')
                || p.starts_with('\\')
                || p.starts_with('~')
                || (p.len() >= 2
                    && p.as_bytes()[0].is_ascii_alphabetic()
                    && p.as_bytes()[1] == b':')
                || p.split(['/', '\\']).any(|seg| seg == "..")
        };
        for tok in args {
            if !after_double_dash && tok == "--" {
                after_double_dash = true;
                continue;
            }
            if token_references_protected_path(tok) || token_is_protected_dotfile_glob(tok) {
                return false;
            }
            if !after_double_dash && tok.starts_with('-') {
                let lower = tok.to_ascii_lowercase();
                let bundled_blocked = !tok.starts_with("--") && {
                    let mut blocked = false;
                    for ch in tok[1..].chars() {
                        if matches!(ch, 'O' | 'C') {
                            blocked = true;
                            break;
                        }
                        if matches!(ch, 'S' | 'G' | 'U' | 'l' | 'n' | 'M' | 'B' | 'X') {
                            break;
                        }
                    }
                    blocked
                };
                if matches!(
                    lower.as_str(),
                    "--ext-diff"
                        | "--textconv"
                        | "--no-index"
                        | "--output"
                        | "--exec"
                        | "--upload-pack"
                        | "--receive-pack"
                        | "--config-env"
                        | "--open-files-in-pager"
                        | "--sq-quote"
                        | "-c"
                        | "--work-tree"
                ) || lower.starts_with("--output=")
                    || lower.starts_with("--exec=")
                    || lower.starts_with("--upload-pack=")
                    || lower.starts_with("--receive-pack=")
                    || lower.starts_with("--config-env=")
                    || lower.starts_with("--open-files-in-pager=")
                    || lower.starts_with("--git-dir=")
                    || lower.starts_with("--work-tree=")
                    || bundled_blocked
                    || (prefix != "git rev-parse" && lower == "--git-dir")
                    || (prefix == "git status"
                        && (lower == "--ignored" || lower.starts_with("--ignored=")))
                    || tok
                        .match_indices([':', '='])
                        .any(|(i, _)| has_unsafe_path(&tok[i + 1..]))
                {
                    return false;
                }
                if prefix == "git branch" && !Self::is_read_only_git_branch_flag(tok) {
                    return false;
                }
                continue;
            }
            // Reject mutating `git branch <new-name>` positional args.
            if prefix == "git branch" {
                return false;
            }
            if has_unsafe_path(tok)
                || tok.match_indices(':').any(|(i, _)| has_unsafe_path(&tok[i + 1..]))
            {
                return false;
            }
        }
        true
    }

    fn safe_listing_args_benign(tool_name: &str, trimmed_cmd: &str, cwd: &Path) -> bool {
        let mode = Self::parse_mode_for_tool(tool_name);
        let Ok(segs) = split_shell_segments_checked(trimmed_cmd, mode, 0) else {
            return false;
        };
        if segs.len() != 1 || segs[0].is_empty() {
            return false;
        }
        let mut cwd_norm_cache: Option<(PathBuf, PathBuf)> = None;
        for tok in &segs[0][1..] {
            let lower = tok.to_ascii_lowercase();
            let is_plain_flag = tok.starts_with('-') && !tok.contains([':', '=']);
            let (raw_val, val) = if tok.starts_with('-') {
                let raw_rhs = tok.split_once([':', '=']).map_or(tok.as_str(), |(_, rhs)| rhs);
                let low_rhs = lower
                    .split_once([':', '='])
                    .map_or(lower.as_str(), |(_, rhs)| rhs);
                (raw_rhs, low_rhs)
            } else {
                (tok.as_str(), lower.as_str())
            };
            if val.contains("..")
                || token_references_protected_path(raw_val)
                || token_is_protected_dotfile_glob(raw_val)
            {
                return false;
            }
            if is_plain_flag {
                continue;
            }
            if val.starts_with('/')
                || val.starts_with('\\')
                || val.starts_with('~')
                || val.starts_with('$')
                || val.starts_with('%')
                || (val.len() >= 2 && val.as_bytes()[0].is_ascii_alphabetic() && val.as_bytes()[1] == b':')
                || val.contains(['*', '?', '[', ']'])
                || (mode == ShellParseMode::WindowsPowerShell && val.contains(','))
            {
                return false;
            }
            // Also verify relative listing targets do not traverse symlinks outside `cwd` or
            // into protected paths (e.g. `ls link_to_etc`).
            let (cwd_base, cwd_norm) = match cwd_norm_cache {
                Some(ref pair) => pair,
                None => {
                    let Some(cwd_real) = resolve_existing_path(cwd, "") else {
                        return false;
                    };
                    let Some(cwd_str) = cwd_real.to_str() else {
                        return false;
                    };
                    let cwd_clean =
                        PathBuf::from(crate::settings::strip_windows_verbatim_prefix(cwd_str).as_ref());
                    let norm = normalize_path_for_check(&cwd_clean, "");
                    cwd_norm_cache.insert((cwd_clean, norm))
                }
            };
            let Some(target_real) = resolve_existing_path(cwd, raw_val) else {
                return false;
            };
            let Some(target_str) = target_real.to_str() else {
                return false;
            };
            let target_clean = crate::settings::strip_windows_verbatim_prefix(target_str);
            if is_protected_resolved_path(target_clean.as_ref()) {
                return false;
            }
            if !normalize_path_for_check(cwd_base, target_clean.as_ref()).starts_with(cwd_norm) {
                return false;
            }
        }
        true
    }

    fn is_safe_shell_command(&self, tool_name: &str, cmd: &str, cwd: &Path) -> bool {
        let trimmed = cmd.trim();
        let dialect = mehh_execpolicy::ShellDialect::for_tool(tool_name);
        let mut parsed: Option<mehh_execpolicy::ParsedCommand> = None;
        SAFE_COMMAND_SET.matches(trimmed).into_iter().any(|idx| {
            let prefix = SAFE_COMMAND_PATTERNS[idx].0;
            let parsed_cmd = parsed.get_or_insert_with(|| {
                mehh_execpolicy::ParsedCommand::parse_with_dialect(trimmed, dialect)
            });
            let eval = parsed_cmd.check_prefix(prefix);
            if !eval.safe_parse || !eval.all_covered {
                return false;
            }
            if matches!(prefix, "ls" | "dir" | "Get-ChildItem") {
                return Self::safe_listing_args_benign(tool_name, trimmed, cwd);
            }
            if matches!(
                prefix,
                "git status" | "git diff" | "git log" | "git show" | "git branch" | "git rev-parse"
            ) {
                return Self::safe_git_read_only_args(prefix, tool_name, trimmed);
            }
            true
        })
    }

    /// Tools that only read or organize work, allowed without mutation rights.
    fn is_exploration_only(ctx: &ToolInspectionContext) -> bool {
        ctx.is_read_only == Some(true)
            || matches!(ctx.tool_name.as_str(), "tool_search" | "context_prune")
    }
}

impl PermissionInspector {
    /// Synchronously evaluates permission rules and active mode against `ctx`.
    pub fn inspect_sync(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        let extracted = extract_multi_targets(ctx, Some(&self.undo_store));
        self.inspect_sync_with_targets(ctx, &extracted)
    }

    pub(crate) fn inspect_sync_with_targets(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &ExtractedTargets,
    ) -> InspectionVerdict {
        // 0. Chat mode is a hard read-only gate. It must run before persisted
        //    rules: an earlier AlwaysAllow grant must not re-enable a mutation
        //    simply because the user switched into Chat mode.
        if self.mode == PermissionMode::Chat && !Self::is_exploration_only(ctx) {
            return InspectionVerdict::Deny {
                reason: format!("Tool '{}' is blocked in Chat mode (only read-only exploration tools are permitted).", ctx.tool_name),
            };
        }

        // 1. Explicit rule matching from persisted permissions (also fails closed on Deny targets).
        if let Some(rule_verdict) =
            self.store
                .evaluate_with_targets_for_mode(ctx, extracted, self.mode == PermissionMode::Auto)
        {
            if matches!(rule_verdict, InspectionVerdict::Allow)
                && self.mode != PermissionMode::Auto
                && mehh_execpolicy::is_shell_tool(&ctx.tool_name)
            {
                if let Some(cmd) = ctx.args.get("command").and_then(|v| v.as_str()) {
                    if let Some(egress_kind) = detect_outbound_egress_for_tool(&ctx.tool_name, cmd) {
                        return InspectionVerdict::RequireApproval {
                            reason: format!(
                                "Shell command performs outbound network data transfer ({egress_kind})"
                            ),
                            preview: Some(cmd.to_string()),
                        };
                    }
                }
            }
            return rule_verdict;
        }

        match self.mode {
            PermissionMode::Auto => InspectionVerdict::Allow,
            // The Chat gate above already rejected non-exploration tools;
            // anything reaching here is read-only exploration.
            PermissionMode::Chat => InspectionVerdict::Allow,
            PermissionMode::Approve => {
                let preview = match extracted {
                    ExtractedTargets::Multi { preview, .. } => preview.clone(),
                    ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => {
                        let (summary, _) = crate::audit::summarize_tool_args_for_tool_with_count(
                            Some(&ctx.tool_name),
                            &ctx.args,
                            false,
                        );
                        (!summary.is_empty()).then_some(summary)
                    }
                };
                InspectionVerdict::RequireApproval {
                    reason: format!(
                        "Mode 'approve' requires confirmation for tool '{}'",
                        ctx.tool_name
                    ),
                    preview,
                }
            }
            PermissionMode::SmartApprove => {
                // Read-only tools proceed automatically
                if Self::is_exploration_only(ctx) {
                    return InspectionVerdict::Allow;
                }

                // Check whitelisted shell commands and outbound egress transfers across all shell tools
                if mehh_execpolicy::is_shell_tool(&ctx.tool_name) {
                    if let Some(cmd) = ctx.args.get("command").and_then(|v| v.as_str()) {
                        if let Some(egress_kind) = detect_outbound_egress_for_tool(&ctx.tool_name, cmd) {
                            return InspectionVerdict::RequireApproval {
                                reason: format!(
                                    "Shell command performs outbound network data transfer ({egress_kind})"
                                ),
                                preview: Some(cmd.to_string()),
                            };
                        }
                        if self.is_safe_shell_command(&ctx.tool_name, cmd, &ctx.cwd) {
                            return InspectionVerdict::Allow;
                        }
                        return InspectionVerdict::RequireApproval {
                            reason: format!("Shell command requires approval: '{cmd}'"),
                            preview: Some(cmd.to_string()),
                        };
                    }
                }

                if let ExtractedTargets::Multi {
                    preview,
                    single_approved_path,
                    ..
                } = extracted
                {
                    let reason = if ctx.tool_name.eq_ignore_ascii_case("undo_edit")
                        && single_approved_path.is_none()
                    {
                        "Tool 'undo_edit' (last transaction) requires approval".to_string()
                    } else {
                        format!("Tool '{}' requires approval", ctx.tool_name)
                    };
                    return InspectionVerdict::RequireApproval {
                        reason,
                        preview: preview.clone(),
                    };
                }

                // File mutations require approval
                if matches!(
                    ctx.tool_name.to_ascii_lowercase().as_str(),
                    "edit" | "write" | "undo_edit"
                ) {
                    let path_str = ctx
                        .args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("(unknown)");
                    return InspectionVerdict::RequireApproval {
                        reason: format!(
                            "Tool '{}' on '{}' requires approval",
                            ctx.tool_name, path_str
                        ),
                        preview: Some(path_str.to_string()),
                    };
                }

                // Unannotated or unknown tool calls default to requiring approval
                let (summary, _) = crate::audit::summarize_tool_args_for_tool_with_count(
                    Some(&ctx.tool_name),
                    &ctx.args,
                    false,
                );
                InspectionVerdict::RequireApproval {
                    reason: format!("Tool '{}' requires approval", ctx.tool_name),
                    preview: (!summary.is_empty()).then_some(summary),
                }
            }
        }
    }
}

#[async_trait]
impl ToolInspector for PermissionInspector {
    fn name(&self) -> &str {
        "permission_inspector"
    }

    async fn inspect(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        self.inspect_sync(ctx)
    }
}

/// State tracking consecutive and alternating identical tool calls per origin.
#[derive(Debug, Default)]
struct RepetitionEntry {
    recent_hashes: std::collections::VecDeque<[u8; 32]>,
    last_used_seq: u64,
}

#[derive(Debug, Default)]
struct RepetitionState {
    per_origin: std::collections::HashMap<Option<String>, RepetitionEntry>,
    seq: u64,
}

const MAX_REPETITION_ORIGINS: usize = 256;

fn hash_json_canonical(hasher: &mut sha2::Sha256, val: &serde_json::Value) {
    hash_json_canonical_at_depth(hasher, val, 0);
}

/// Depth-capped worker for `hash_json_canonical`. Tool args normally arrive
/// via `serde_json` parsing (which bounds nesting), but a programmatically
/// built `Value` could be arbitrarily deep; past the cap the subtree is
/// replaced by a marker instead of recursing into a stack overflow. This
/// only feeds repetition detection, so truncating the hash input beyond
/// depth 128 is acceptable.
fn hash_json_canonical_at_depth(hasher: &mut sha2::Sha256, val: &serde_json::Value, depth: usize) {
    use sha2::Digest;
    if depth > 128 {
        hasher.update(b"...");
        return;
    }
    match val {
        serde_json::Value::Null => hasher.update(b"null"),
        serde_json::Value::Bool(b) => hasher.update(if *b { &b"true"[..] } else { &b"false"[..] }),
        serde_json::Value::Number(n) => {
            hasher.update(b"n:");
            hasher.update(n.to_string().as_bytes());
        }
        serde_json::Value::String(s) => {
            hasher.update(b"s:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        serde_json::Value::Array(items) => {
            hasher.update(b"[");
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                hash_json_canonical_at_depth(hasher, item, depth + 1);
            }
            hasher.update(b"]");
        }
        serde_json::Value::Object(map) => {
            hasher.update(b"{");
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            hasher.update((keys.len() as u64).to_le_bytes());
            for k in keys {
                hasher.update((k.len() as u64).to_le_bytes());
                hasher.update(k.as_bytes());
                hash_json_canonical_at_depth(hasher, &map[k], depth + 1);
            }
            hasher.update(b"}");
        }
    }
}

/// Priority 3 Inspector: Halts identical repeated tool calls after `max_repetitions`.
pub struct RepetitionInspector {
    max_repetitions: usize,
    state: std::sync::Mutex<RepetitionState>,
}

impl RepetitionInspector {
    pub fn new(max_repetitions: usize) -> Self {
        Self {
            max_repetitions,
            state: std::sync::Mutex::new(RepetitionState::default()),
        }
    }

    /// Clears all tracked repetition history (e.g. on policy reload).
    pub fn reset(&self) {
        let mut st = mehh_ai::lock_recover(&self.state);
        st.per_origin.clear();
        st.seq = 0;
    }

    fn compute_key_hash(ctx: &ToolInspectionContext, discriminator: Option<u64>) -> [u8; 32] {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(ctx.tool_name.as_bytes());
        hasher.update(b":");
        let mut keys: Vec<&String> = ctx.args.keys().collect();
        keys.sort_unstable();
        hasher.update((keys.len() as u64).to_le_bytes());
        for k in keys {
            hasher.update((k.len() as u64).to_le_bytes());
            hasher.update(k.as_bytes());
            hash_json_canonical(&mut hasher, &ctx.args[k]);
        }
        if let Some(d) = discriminator {
            hasher.update(b":tx:");
            hasher.update(d.to_le_bytes());
        }
        hasher.finalize().into()
    }

    fn check_window(
        recent: &std::collections::VecDeque<[u8; 32]>,
        key_hash: [u8; 32],
        max_repetitions: usize,
        tool_name: &str,
    ) -> InspectionVerdict {
        let consecutive = recent.iter().rev().take_while(|&&h| h == key_hash).count() + 1;
        if consecutive > max_repetitions {
            return InspectionVerdict::Deny {
                reason: format!(
                    "Repeated identical tool call '{}' detected ({} times). Change strategy or inspect prior output instead of repeating the exact same call.",
                    tool_name, consecutive
                ),
            };
        }

        let cycle_window = max_repetitions.saturating_mul(2).saturating_add(1).max(7);
        let mut window: Vec<[u8; 32]> = recent
            .iter()
            .rev()
            .take(cycle_window - 1)
            .copied()
            .collect();
        window.reverse();
        window.push(key_hash);

        let is_ping_pong = |slice: &[[u8; 32]], min_transitions: usize| -> bool {
            let mut distinct = Vec::<[u8; 32]>::new();
            let mut transitions = 0usize;
            for (idx, h) in slice.iter().enumerate() {
                if !distinct.contains(h) {
                    distinct.push(*h);
                }
                if idx > 0 && slice[idx - 1] != *h {
                    transitions += 1;
                }
            }
            distinct.len() == 2 && transitions >= min_transitions
        };

        if (window.len() >= 6 && is_ping_pong(&window[window.len() - 6..], 5))
            || (window.len() >= cycle_window && is_ping_pong(&window, 3))
        {
            return InspectionVerdict::Deny {
                reason: format!(
                    "Alternating ping-pong tool call loop detected on '{}'. Change strategy instead of repeating the same cycle.",
                    tool_name
                ),
            };
        }

        InspectionVerdict::Allow
    }

    /// Evaluates repetition state without incrementing any counters (used before user approval prompts).
    pub(crate) fn peek_sync_with_discriminator(
        &self,
        ctx: &ToolInspectionContext,
        discriminator: Option<u64>,
    ) -> InspectionVerdict {
        let key_hash = Self::compute_key_hash(ctx, discriminator);
        let st = mehh_ai::lock_recover(&self.state);
        let Some(entry) = st.per_origin.get(&ctx.origin) else {
            return InspectionVerdict::Allow;
        };
        Self::check_window(&entry.recent_hashes, key_hash, self.max_repetitions, &ctx.tool_name)
    }

    /// Synchronously evaluates and updates repetition state for `ctx`.
    pub fn inspect_sync(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        self.inspect_sync_with_discriminator(ctx, None)
    }

    pub(crate) fn inspect_sync_with_discriminator(
        &self,
        ctx: &ToolInspectionContext,
        discriminator: Option<u64>,
    ) -> InspectionVerdict {
        let key_hash = Self::compute_key_hash(ctx, discriminator);

        let mut st = mehh_ai::lock_recover(&self.state);
        if st.per_origin.len() >= MAX_REPETITION_ORIGINS && !st.per_origin.contains_key(&ctx.origin)
        {
            if let Some(evict_key) = st
                .per_origin
                .iter()
                .filter(|(k, _)| k.is_some())
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone())
            {
                st.per_origin.remove(&evict_key);
            }
        }
        st.seq = st.seq.saturating_add(1);
        let seq = st.seq;
        // Scope repetition tracking per origin so parallel subagents doing
        // legitimate identical reads do not trip each other's breaker.
        let entry = st.per_origin.entry(ctx.origin.clone()).or_default();
        entry.last_used_seq = seq;

        let verdict =
            Self::check_window(&entry.recent_hashes, key_hash, self.max_repetitions, &ctx.tool_name);
        let max_keep = self.max_repetitions.saturating_mul(2).saturating_add(1).max(7);
        while entry.recent_hashes.len() >= max_keep {
            entry.recent_hashes.pop_front();
        }
        entry.recent_hashes.push_back(key_hash);
        verdict
    }
}

impl Default for RepetitionInspector {
    fn default() -> Self {
        Self::new(3)
    }
}

#[async_trait]
impl ToolInspector for RepetitionInspector {
    fn name(&self) -> &str {
        "repetition_inspector"
    }

    async fn inspect(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        self.inspect_sync(ctx)
    }
}

/// Action returned by the sliding-window semantic anti-loop tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticAction {
    None,
    Warn,
    Break,
}

/// Returns true when a bare file extension is a common source/config extension
/// eligible for bare `file.ext:line[:col]` normalization.
fn is_known_source_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py" | "pyi" | "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
            | "go" | "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx"
            | "java" | "kt" | "kts" | "scala" | "rb" | "php" | "swift" | "cs"
            | "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd"
            | "toml" | "yaml" | "yml" | "json" | "jsonc" | "xml" | "html" | "css" | "scss"
            | "sql" | "md" | "txt" | "cfg" | "ini" | "vue" | "svelte" | "zig" | "lua" | "ex" | "exs"
    )
}

/// Scans an optional `:line[:col]` suffix starting at `pos`, returning the byte
/// index right after the suffix when it ends at a non-alphanumeric boundary.
fn scan_line_col_suffix(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() || bytes[pos] != b':' {
        return None;
    }
    let mut j = pos + 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j == pos + 1 {
        return None;
    }
    let mut end = j;
    if end < bytes.len() && bytes[end] == b':' {
        let mut m = end + 1;
        while m < bytes.len() && bytes[m].is_ascii_digit() {
            m += 1;
        }
        if m > end + 1 {
            end = m;
        }
    }
    if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        return None;
    }
    Some(end)
}

/// Returns true when `cmd` is a single unmasked shell command segment (quote-aware):
/// no pipelines/chaining/masking operators (`|`, `||`, `;`, `&&`, standalone `&`),
/// newlines, command substitutions (`$(`), or backticks outside single quotes, and
/// no unclosed quotes. Stderr/stdout redirects (`2>&1`, `>&2`, `&>`) are allowed.
fn is_single_unmasked_shell_command(cmd: &str, dialect: mehh_execpolicy::ShellDialect) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let is_ps = dialect == mehh_execpolicy::ShellDialect::PowerShell;
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if is_ps {
            if b == b'`' {
                if i + 1 >= bytes.len() {
                    return false;
                }
                i += 2;
                continue;
            }
        } else if in_double
            && b == b'\\'
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'\\' | b'"' | b'$' | b'`')
        {
            i += 2;
            continue;
        }
        match b {
            b'\'' if !in_double => in_single = true,
            b'"' => in_double = !in_double,
            b'\n' | b'\r' | b'`' => return false,
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'(' => return false,
            b'|' | b';' if !in_double => return false,
            b'&' if !in_double => {
                let prev_gt = i > 0 && bytes[i - 1] == b'>';
                let next_gt = !is_ps && i + 1 < bytes.len() && bytes[i + 1] == b'>';
                if !prev_gt && !next_gt {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    !in_single && !in_double
}

/// Normalizes a failure output for signature comparison: strips ANSI codes
/// (CSI, OSC, charset), hex addresses, path tokens and explicit file/line
/// `:line[:col]` positions, durations, collapses whitespace, and lowercases.
/// Standalone numeric pairs like `status:404`, `exit:1`, `localhost:5432` are
/// preserved. Only the first 8 KiB (UTF-8 safe) are considered; raw output is
/// never retained.
fn normalize_failure_signature(output: &str) -> String {
    let cap = 8 * 1024;
    let mut text = if output.len() > cap {
        let mut end = cap;
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        &output[..end]
    } else {
        output
    };
    let owned;
    // Strip ANSI escape sequences (CSI, OSC, and charset designations).
    if text.contains('\u{1b}') {
        let mut cleaned = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                match chars.next() {
                    Some('[') => {
                        for nc in chars.by_ref() {
                            if ('@'..='~').contains(&nc) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        while let Some(nc) = chars.next() {
                            if nc == '\u{07}' {
                                break;
                            }
                            if nc == '\u{1b}' && chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    Some('(' | ')' | '*' | '+') => {
                        let _ = chars.next();
                    }
                    Some(_) | None => {}
                }
            } else {
                cleaned.push(c);
            }
        }
        owned = cleaned;
        text = &owned;
    }
    // Redact secrets BEFORE path cleaning or lowercasing: `redact_secrets`
    // depends on uppercase env keys, case-sensitive key prefixes (`AKIA`,
    // `AIza`, `eyJ`), PEM headers, and mixed-case token entropy.
    let redacted_raw = mehh_sandbox::redact_secrets(text).0;
    let text: &str = &redacted_raw;
    // Collapse path-like tokens (including Windows drive prefixes like `C:\...`
    // and bare known-extension filenames with `:line[:col]`) to `<path>`, and
    // strip `:line[:col]` only after those tokens or standalone `line`.
    let is_path_char = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/' | b'\\' | b'~');
    let mut path_cleaned = String::with_capacity(text.len());
    {
        let bytes = text.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() {
            let is_win_drive = bytes.len() - idx >= 3
                && bytes[idx].is_ascii_alphabetic()
                && bytes[idx + 1] == b':'
                && matches!(bytes[idx + 2], b'\\' | b'/')
                && (idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric());
            if is_win_drive || is_path_char(bytes[idx]) {
                let start = idx;
                if is_win_drive {
                    idx += 2;
                }
                while idx < bytes.len() && is_path_char(bytes[idx]) {
                    idx += 1;
                }
                let token = &text[start..idx];
                let has_sep = token.contains('/') || token.contains('\\');
                let is_url_authority =
                    start > 0 && bytes[start - 1] == b':' && token.starts_with("//");
                let looks_like_path = !is_url_authority
                    && has_sep
                    && token.rsplit_once('.').is_some_and(|(stem, ext)| {
                        !ext.is_empty()
                            && ext.len() <= 8
                            && ext.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                            && stem.chars().any(|c| c.is_ascii_alphabetic())
                    });
                if looks_like_path {
                    path_cleaned.push_str("<path>");
                    if let Some(end) = scan_line_col_suffix(bytes, idx) {
                        idx = end;
                    }
                    continue;
                }
                let is_bare_source_file = !has_sep
                    && token.rsplit_once('.').is_some_and(|(stem, ext)| {
                        !stem.is_empty()
                            && stem.chars().any(|c| c.is_ascii_alphabetic())
                            && is_known_source_ext(ext)
                    });
                if is_bare_source_file {
                    if let Some(end) = scan_line_col_suffix(bytes, idx) {
                        path_cleaned.push_str("<path>");
                        idx = end;
                        continue;
                    }
                }
                path_cleaned.push_str(token);
                if token.eq_ignore_ascii_case("line") {
                    if let Some(end) = scan_line_col_suffix(bytes, idx) {
                        idx = end;
                    }
                }
            } else if let Some(c) = text[idx..].chars().next() {
                path_cleaned.push(c);
                idx += c.len_utf8();
            } else {
                break;
            }
        }
    }
    let text_owned = path_cleaned;
    let text: &str = &text_owned;
    let mut normalized = String::with_capacity(text.len());
    let mut last_was_space = true;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Hex address 0x...
        if b == b'0' && i + 2 < bytes.len() && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j > i + 2 {
                if !last_was_space {
                    normalized.push(' ');
                }
                normalized.push_str("0x#");
                last_was_space = false;
                i = j;
                continue;
            }
        }
        // Duration like 12.3s / 45ms / 2m (bounded on both sides, known units only).
        if b.is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let mut digits_end = j;
            if j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                digits_end = k;
            }
            let rem = &bytes[digits_end..];
            let unit_len = if rem.len() >= 2
                && (rem[..2].eq_ignore_ascii_case(b"ms")
                    || rem[..2].eq_ignore_ascii_case(b"us")
                    || rem[..2].eq_ignore_ascii_case(b"ns"))
            {
                2
            } else if rem
                .first()
                .is_some_and(|u| matches!(u.to_ascii_lowercase(), b's' | b'm' | b'h'))
            {
                1
            } else {
                0
            };
            let end = digits_end + unit_len;
            if unit_len > 0 && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric()) {
                i = end;
                continue;
            }
        }
        let Some(c) = text[i..].chars().next() else { break };
        if c.is_whitespace() {
            if !last_was_space {
                normalized.push(' ');
                last_was_space = true;
            }
        } else {
            for lc in c.to_lowercase() {
                normalized.push(lc);
            }
            last_was_space = false;
        }
        i += c.len_utf8();
    }
    normalized.trim().to_string()
}

/// Sliding-window tracker for semantically identical tool failures.
/// Keeps only normalized signatures of the last `window` failures (never raw output).
#[derive(Debug, Clone)]
pub struct SemanticAntiLoop {
    window: usize,
    warn_at: usize,
    deny_at: usize,
    recent: std::collections::VecDeque<String>,
    events: u64,
    break_pending: bool,
}

impl SemanticAntiLoop {
    pub fn new(window: usize, warn_at: usize, deny_at: usize) -> Self {
        let warn_at = warn_at.max(1);
        let deny_at = deny_at.max(warn_at);
        Self {
            window: window.max(deny_at),
            warn_at,
            deny_at,
            recent: std::collections::VecDeque::new(),
            events: 0,
            break_pending: false,
        }
    }

    pub fn reset(&mut self) {
        self.recent.clear();
        self.break_pending = false;
    }

    pub fn events(&self) -> u64 {
        self.events
    }

    /// Whether a semantic break was reached and not yet consumed by the turn-end plumbing.
    pub fn break_pending(&self) -> bool {
        self.break_pending
    }

    /// Consumes the pending-break flag exactly once (take-once semantics).
    pub fn take_break_pending(&mut self) -> bool {
        let pending = self.break_pending;
        self.break_pending = false;
        pending
    }

    /// Returns bounded normalized failure summaries that reached `warn_at` in the
    /// current sliding window, redacted and capped without raw tool outputs.
    pub fn repeated_failure_hypotheses(&self) -> Vec<String> {
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut order: Vec<&str> = Vec::new();
        for entry in &self.recent {
            let c = counts.entry(entry.as_str()).or_insert(0);
            if *c == 0 {
                order.push(entry.as_str());
            }
            *c += 1;
        }
        let mut out = Vec::new();
        for sig in order {
            let count = counts[sig];
            if count < self.warn_at {
                continue;
            }
            let (family, detail) = sig.split_once("::").unwrap_or((sig, ""));
            // `observe` stores only `normalize_failure_signature` output, which
            // already ran `redact_secrets` before lowercasing.
            let trimmed = detail.trim();
            let mut end = trimmed.len().min(120);
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            let snippet = &trimmed[..end];
            if snippet.is_empty() {
                out.push(format!("{family} failed repeatedly"));
            } else {
                out.push(format!("{family} failed repeatedly: {snippet}"));
            }
            if out.len() >= 8 {
                break;
            }
        }
        out
    }

    /// Observes one tool outcome. `family` is the tool name; `direct_pass` marks a
    /// successful DirectVerification run which resets the window.
    pub fn observe(&mut self, family: &str, output: &str, failed: bool, direct_pass: bool) -> SemanticAction {
        if direct_pass {
            self.reset();
            return SemanticAction::None;
        }
        if !failed {
            // Reset only the passing family's history; unrelated read/search passes stay no-ops.
            if !self.recent.is_empty() {
                self.recent.retain(|entry| {
                    !(entry.starts_with(family) && entry[family.len()..].starts_with("::"))
                });
            }
            return SemanticAction::None;
        }
        let sig = format!("{}::{}", family, normalize_failure_signature(output));
        self.recent.push_back(sig.clone());
        while self.recent.len() > self.window {
            self.recent.pop_front();
        }
        let count = self.recent.iter().filter(|s| **s == sig).count();
        if count >= self.deny_at {
            if count == self.deny_at {
                self.events = self.events.saturating_add(1);
            }
            self.break_pending = true;
            SemanticAction::Break
        } else if count == self.warn_at {
            self.events = self.events.saturating_add(1);
            SemanticAction::Warn
        } else {
            SemanticAction::None
        }
    }
}

/// Whether Task 16 `SemanticNudge` intervention is active in this build & turn policy.
/// Mirrors Task 15's `verification_state::enabled` so isolated Phase 3 A/B runs
/// never leak semantic warnings, terminations, or lead-worker rescue into other builds.
pub fn semantic_nudge_enabled(policy: crate::harness_policy::AntiLoopPolicy) -> bool {
    matches!(option_env!("MEHH_BENCH_VARIANT"), Some("loop" | "bundle"))
        && mehh_tools::bundle_mechanism_selected("loop")
        && matches!(policy, crate::harness_policy::AntiLoopPolicy::SemanticNudge { .. })
}

/// Verification families whose success must not reset the anti-loop window.
/// Versioned pythons (`python3.11 -m pytest`) count via the shared
/// execpolicy predicate instead of a hardcoded `python`/`python3` list.
fn is_verification_family(family: &str) -> bool {
    matches!(family, "cargo test" | "go test" | "npm test" | "pytest")
        || family
            .strip_suffix(" -m pytest")
            .is_some_and(mehh_execpolicy::is_python_executable)
}

/// Informational probe flags that must not reset the anti-loop window:
/// the command listed/described without actually exercising the code.
/// Universal flags apply everywhere; runner-specific flags are scoped by
/// family via `mehh_execpolicy::is_verification_probe_word`.
fn is_probe_word(family: &str, word: &str) -> bool {
    if matches!(word, "--help" | "-h" | "--version" | "--dry-run" | "--list")
        || word.starts_with("--dry-run=")
        || word.starts_with("--list=")
    {
        return true;
    }
    let kind = if matches!(family, "cargo test" | "cargo") {
        Some("cargo")
    } else if matches!(family, "go test" | "go") {
        Some("go")
    } else if matches!(family, "npm test" | "npm") {
        Some("npm")
    } else if family == "pytest"
        || family
            .strip_suffix(" -m pytest")
            .is_some_and(mehh_execpolicy::is_python_executable)
    {
        Some("pytest")
    } else {
        None
    };
    kind.is_some_and(|k| mehh_execpolicy::is_verification_probe_word(k, word))
}

fn first_unquoted_shell_segment(cmd: &str, dialect: mehh_execpolicy::ShellDialect) -> &str {
    let bytes = cmd.as_bytes();
    let is_ps = dialect == mehh_execpolicy::ShellDialect::PowerShell;
    let escape_byte = if is_ps { b'`' } else { b'\\' };
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == escape_byte && !in_single {
            escaped = true;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && matches!(b, b';' | b'|' | b'&' | b'\n' | b'\r') {
            return &cmd[..i];
        }
    }
    cmd
}

/// Derives the anti-loop failure family: shell commands use `executable [subcommand]`
/// (plus `-m <module>` for python) so unrelated commands do not collapse into `"bash"`.
pub fn semantic_tool_family(ctx: &mehh_agent::types::AfterToolCallContext) -> String {
    if mehh_execpolicy::is_shell_tool(&ctx.tool_call.name) {
        if let Some(cmd) = ctx.args.get("command").and_then(|c| c.as_str()) {
            let dialect = mehh_execpolicy::ShellDialect::for_tool(&ctx.tool_call.name);
            let first_seg = first_unquoted_shell_segment(cmd, dialect);
            let words: Vec<&str> = first_seg
                .split_ascii_whitespace()
                .skip_while(|w| w.contains('=') && !w.starts_with('-'))
                .collect();
            if let Some(first) = words.first() {
                let exec = mehh_execpolicy::executable_key(first);
                if !exec.is_empty() {
                    if words.get(1) == Some(&"-m") {
                        if let Some(module) = words.get(2).copied().filter(|w| !w.starts_with('-')) {
                            return format!("{exec} -m {module}");
                        }
                    }
                    if matches!(
                        exec.as_str(),
                        "cargo" | "git" | "npm" | "go" | "docker" | "yarn" | "pnpm" | "pip" | "pip3" | "uv"
                    ) {
                        let takes_value = |flag: &str| match exec.as_str() {
                            "git" => matches!(
                                flag,
                                "-C" | "-c"
                                    | "--git-dir"
                                    | "--work-tree"
                                    | "--namespace"
                                    | "--super-prefix"
                                    | "--config-env"
                            ),
                            "cargo" => matches!(
                                flag,
                                "--manifest-path"
                                    | "--target-dir"
                                    | "--color"
                                    | "--config"
                                    | "-Z"
                                    | "-C"
                            ),
                            "npm" | "yarn" | "pnpm" => matches!(
                                flag,
                                "--prefix"
                                    | "-C"
                                    | "--cwd"
                                    | "--dir"
                                    | "--workspace"
                                    | "-w"
                                    | "--filter"
                                    | "-F"
                                    | "--loglevel"
                                    | "--registry"
                                    | "--config"
                            ),
                            "docker" => matches!(
                                flag,
                                "-H" | "--host"
                                    | "-c"
                                    | "--context"
                                    | "--config"
                                    | "-l"
                                    | "--log-level"
                                    | "--tlscacert"
                                    | "--tlscert"
                                    | "--tlskey"
                            ),
                            "go" => flag == "-C",
                            "pip" | "pip3" | "uv" => matches!(
                                flag,
                                "--python"
                                    | "--project"
                                    | "--directory"
                                    | "--config-file"
                                    | "--cache-dir"
                                    | "--index-url"
                                    | "--extra-index-url"
                                    | "-i"
                                    | "--find-links"
                                    | "-f"
                                    | "--color"
                            ),
                            _ => false,
                        };
                        let mut i = 1;
                        while i < words.len() {
                            let w = words[i];
                            if exec == "cargo" && w.starts_with('+') {
                                i += 1;
                                continue;
                            }
                            if w == "--" {
                                break;
                            }
                            if w.starts_with('-') {
                                if !w.contains('=') && takes_value(w) {
                                    i += 2;
                                } else {
                                    i += 1;
                                }
                                continue;
                            }
                            return format!("{exec} {w}");
                        }
                    }
                    return exec;
                }
            }
        }
    }
    ctx.tool_call.name.clone()
}

/// Shared parent/child hook for Task 16 semantic anti-loop tracking.
/// Always observes passively and records `semantic_loop_events` milestones;
/// intervenes (notice, `terminate = Some(true)`, leaving `break_pending` set
/// for `finish_turn`) only when `semantic_nudge_enabled(policy)` is true.
pub fn apply_semantic_anti_loop(
    ctx: &mehh_agent::types::AfterToolCallContext,
    outcome: &mut mehh_agent::types::AfterToolCallResult,
    semantic: &std::sync::Mutex<SemanticAntiLoop>,
    ledger: Option<&crate::usage_ledger::SessionUsageLedger>,
    policy: crate::harness_policy::AntiLoopPolicy,
) {
    apply_semantic_anti_loop_inner(
        ctx,
        outcome,
        semantic,
        ledger,
        semantic_nudge_enabled(policy),
    );
}

fn apply_semantic_anti_loop_inner(
    ctx: &mehh_agent::types::AfterToolCallContext,
    outcome: &mut mehh_agent::types::AfterToolCallResult,
    semantic: &std::sync::Mutex<SemanticAntiLoop>,
    ledger: Option<&crate::usage_ledger::SessionUsageLedger>,
    intervene: bool,
) {
    let failed = ctx.is_error || ctx.result.is_error == Some(true);
    let is_shell = mehh_execpolicy::is_shell_tool(&ctx.tool_call.name);
    let cmd_opt = ctx.args.get("command").and_then(|c| c.as_str());
    let verification_class = if is_shell && !failed {
        cmd_opt.map(|cmd| {
            mehh_execpolicy::classify_verification(
                cmd,
                mehh_execpolicy::ShellDialect::for_tool(&ctx.tool_call.name),
            )
        })
    } else {
        None
    };
    let family = semantic_tool_family(ctx);
    let direct_pass =
        verification_class == Some(mehh_execpolicy::VerificationClass::DirectVerification);
    if is_shell && !failed && !direct_pass {
        let is_ver_family = is_verification_family(&family);
        let allow_family_reset = !is_ver_family
            && cmd_opt.is_some_and(|cmd| {
                verification_class != Some(mehh_execpolicy::VerificationClass::PipedVerification)
                    && is_single_unmasked_shell_command(
                        cmd,
                        mehh_execpolicy::ShellDialect::for_tool(&ctx.tool_call.name),
                    )
                    && !cmd.split_ascii_whitespace().any(|w| is_probe_word(&family, w))
            });
        if !allow_family_reset {
            return;
        }
    }
    let mut text = String::new();
    if failed {
        const CAP: usize = 8 * 1024;
        for block in &ctx.result.content {
            if let mehh_ai::ToolResultContentBlock::Text(t) = block {
                if !text.is_empty() {
                    if text.len() >= CAP {
                        break;
                    }
                    text.push('\n');
                }
                let remaining = CAP.saturating_sub(text.len());
                if t.text.len() <= remaining {
                    text.push_str(&t.text);
                } else {
                    let mut end = remaining;
                    while end > 0 && !t.text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.push_str(&t.text[..end]);
                    break;
                }
            }
        }
    }
    let (warn_at, deny_at, action, events_delta) = {
        let mut anti = mehh_ai::lock_recover(semantic);
        let before = anti.events();
        let action = anti.observe(&family, &text, failed, direct_pass);
        if !intervene {
            // Drain pending break so finish_turn never triggers LeadWorker rescue
            // when Task 16 intervention is disabled for this build/profile.
            anti.take_break_pending();
        }
        (anti.warn_at, anti.deny_at, action, anti.events() - before)
    };
    if events_delta > 0 {
        if let Some(ledger) = ledger {
            ledger.record_semantic_loop_events(events_delta);
        }
    }
    if !intervene {
        return;
    }
    let notice_owned;
    let notice = match action {
        SemanticAction::Warn => {
            notice_owned = format!(
                "[harness:semantic] The same failure signature has recurred {warn_at} times. Change strategy instead of repeating the same edit or command."
            );
            notice_owned.as_str()
        }
        SemanticAction::Break => {
            notice_owned = format!(
                "[harness:semantic] Repeated identical failure ({deny_at}x). Stopping this turn to avoid an unbounded loop; change strategy or report what remains blocked."
            );
            outcome.terminate = Some(true);
            let details = outcome.details.get_or_insert_with(|| {
                ctx.result
                    .details
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({}))
            });
            if !details.is_object() {
                let original = std::mem::replace(details, serde_json::json!({}));
                if let Some(obj) = details.as_object_mut() {
                    obj.insert("originalDetails".to_string(), original);
                }
            }
            if let Some(obj) = details.as_object_mut() {
                obj.insert(
                    "harnessSemanticBreakNotice".to_string(),
                    serde_json::Value::String(notice_owned.clone()),
                );
            }
            notice_owned.as_str()
        }
        SemanticAction::None => return,
    };
    // Preserve all existing content blocks (including images) when appending the notice.
    let blocks = outcome
        .content
        .get_or_insert_with(|| ctx.result.content.clone());
    blocks.push(mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
        text: notice.to_string(),
        text_signature: None,
    }));
}

const MAX_PERSISTED_RULE_LOG: usize = 256;

#[derive(Debug, Default)]
struct PersistLogState {
    last_applied_epoch: u64,
    entries: Vec<(u64, crate::permissions::PermissionRule)>,
}

/// Decision returned by an opt-in Auto Mode security classifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoClassifierDecision {
    Allow,
    RequireApproval { reason: String },
    Deny { reason: String },
}

/// Async Two-Stage classifier invoked when `PermissionMode::Auto` has `auto_mode_classifier` enabled.
#[async_trait::async_trait]
pub trait AutoModeClassifier: Send + Sync {
    async fn classify(
        &self,
        ctx: &ToolInspectionContext,
        transcript_intents: &[String],
        cancel: &CancellationToken,
    ) -> AutoClassifierDecision;
}

/// Manager orchestrating the priority chain of tool inspectors.
pub struct ToolInspectionManager {
    security: SecurityInspector,
    permission: std::sync::Arc<std::sync::Mutex<PermissionInspector>>,
    repetition: RepetitionInspector,
    cwd: PathBuf,
    undo_store: UndoStoreSlot,
    /// Serializes disk rule persistence with its in-memory store update.
    persist_lock: Mutex<()>,
    /// Monotonic epoch incremented each time `add_permission_rule` persists a rule.
    persist_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Log of `(epoch, rule)` persisted via `add_permission_rule` and last applied reload epoch
    /// so concurrent or out-of-order reloads never drop newer persisted rules.
    persisted_log: std::sync::Arc<std::sync::Mutex<PersistLogState>>,
    /// Serializes user approval prompts across the session and all subagents.
    approval_lock: Mutex<()>,
    /// Live sandbox network policy used to gate `web_search` and `web_fetch` URLs.
    sandbox_web_guard: std::sync::Mutex<Option<(mehh_tools::SharedSandboxConfig, bool, bool)>>,
    /// Opt-in Auto Mode classifier toggle (default `false`).
    auto_mode_classifier_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Live Auto Mode classifier implementation (shared with AgentSession).
    auto_mode_classifier: std::sync::RwLock<Option<std::sync::Arc<dyn AutoModeClassifier>>>,
}

impl ToolInspectionManager {
    pub fn new(mode: PermissionMode, cwd: PathBuf) -> Self {
        let store = crate::permissions::PermissionStore::load_fail_closed(&cwd, false);
        Self::new_with_store(mode, cwd, store)
    }

    pub fn new_with_store(
        mode: PermissionMode,
        cwd: PathBuf,
        store: crate::permissions::PermissionStore,
    ) -> Self {
        let undo_store = new_undo_store_slot();
        Self {
            security: SecurityInspector::with_undo_store(std::sync::Arc::clone(&undo_store)),
            permission: std::sync::Arc::new(std::sync::Mutex::new(
                PermissionInspector::new_with_store_and_undo_store(
                    mode,
                    store,
                    std::sync::Arc::clone(&undo_store),
                ),
            )),
            repetition: RepetitionInspector::default(),
            cwd,
            undo_store,
            persist_lock: Mutex::new(()),
            persist_epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            persisted_log: std::sync::Arc::new(std::sync::Mutex::new(PersistLogState::default())),
            approval_lock: Mutex::new(()),
            sandbox_web_guard: std::sync::Mutex::new(None),
            auto_mode_classifier_enabled: std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            ),
            auto_mode_classifier: std::sync::RwLock::new(None),
        }
    }

    pub fn set_auto_mode_classifier_enabled(&self, enabled: bool) {
        self.auto_mode_classifier_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    pub fn auto_mode_classifier_enabled(&self) -> bool {
        self.auto_mode_classifier_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_auto_mode_classifier(
        &self,
        classifier: Option<std::sync::Arc<dyn AutoModeClassifier>>,
    ) {
        *mehh_ai::write_recover(&self.auto_mode_classifier) = classifier;
    }

    fn should_run_auto_classifier(&self, ctx: &ToolInspectionContext) -> bool {
        if !self.auto_mode_classifier_enabled() || self.mode_sync() != PermissionMode::Auto {
            return false;
        }
        // Skip only workspace-valid read-only local tools; classify shell, file mutations,
        // network egress, MCP, subagent, and out-of-workspace reads.
        let tool_lower = ctx.tool_name.to_ascii_lowercase();
        let is_local_ro = ctx.is_read_only == Some(true)
            && !tool_lower.starts_with("mcp__")
            && !matches!(
                tool_lower.as_str(),
                "web_fetch"
                    | "web_search"
                    | "web_research"
                    | "read_mcp_resource"
                    | "list_mcp_resources"
                    | "list_mcp_resource_templates"
                    | "call_deferred_tool"
                    | "subagent"
                    | "bash"
                    | "powershell"
            );
        if !is_local_ro {
            return true;
        }
        if let Some(raw_path) = ctx.args.get("path").and_then(|v| v.as_str()) {
            let trimmed = raw_path.trim();
            if !trimmed.is_empty() {
                let p = Path::new(trimmed);
                let joined = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    ctx.cwd.join(p)
                };
                let Ok(canon_cwd) = std::fs::canonicalize(&ctx.cwd) else {
                    return true;
                };
                let Ok(resolved) = std::fs::canonicalize(&joined) else {
                    return true;
                };
                let norm_cwd =
                    mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
                let norm_resolved =
                    mehh_tools::core::context::normalize_path_for_comparison(&resolved);
                if !norm_resolved.starts_with(&norm_cwd) {
                    return true;
                }
            }
        }
        false
    }

    /// Binds live sandbox network enforcement for `web_search` and `web_fetch`.
    pub fn set_sandbox_web_guard(
        &self,
        sb: mehh_tools::SharedSandboxConfig,
        trusted: bool,
        explicit_network_off: bool,
    ) {
        *mehh_ai::lock_recover(&self.sandbox_web_guard) =
            Some((sb, trusted, explicit_network_off));
    }

    fn check_sandbox_web_access(&self, url: Option<&str>) -> Result<(), String> {
        let guard = mehh_ai::lock_recover(&self.sandbox_web_guard).clone();
        let Some((sb, trusted, explicit_network_off)) = guard else {
            return Ok(());
        };
        if !trusted {
            return Err("Web access blocked while workspace is untrusted".to_string());
        }
        let cfg = mehh_ai::read_recover(&sb).clone();
        let host = match url {
            Some(raw_url) => {
                let parsed = mehh_ai::http_safety::normalize_and_validate_http_url(raw_url)
                    .map_err(|_| format!("Web URL '{raw_url}' is invalid"))?;
                let h = mehh_ai::http_safety::normalized_url_host(&parsed)
                    .ok_or_else(|| format!("Web URL '{raw_url}' has no host"))?;
                Some(h)
            }
            None => None,
        };
        mehh_sandbox::check_host_network_policy(&cfg, explicit_network_off, host.as_deref(), "Web")
    }

    fn check_sandbox_web_tool(&self, ctx: &ToolInspectionContext) -> Result<(), String> {
        if ctx.tool_name.eq_ignore_ascii_case("web_search")
            || ctx.tool_name.eq_ignore_ascii_case("web_research")
        {
            return self.check_sandbox_web_access(None);
        }
        if ctx.tool_name.eq_ignore_ascii_case("web_fetch") {
            if let Some(target_url) = ctx.args.get("url").and_then(|v| v.as_str()) {
                return self.check_sandbox_web_access(Some(target_url));
            }
            let guard = mehh_ai::lock_recover(&self.sandbox_web_guard).clone();
            if let Some((sb, trusted, explicit_network_off)) = guard {
                if !trusted {
                    return Err("Web access blocked while workspace is untrusted".to_string());
                }
                let cfg = mehh_ai::read_recover(&sb).clone();
                if cfg.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
                    && ((cfg.network == mehh_sandbox::NetworkMode::Off && explicit_network_off)
                        || cfg.network == mehh_sandbox::NetworkMode::Allowlist)
                {
                    return Err(
                        "Web fetch requires a valid URL under active sandbox network policy"
                            .to_string(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Attaches or updates the shared `EditUndoStore` used to inspect `undo_edit` (`scope="last_tx"`).
    pub fn set_undo_store(&self, store: std::sync::Arc<mehh_tools::EditUndoStore>) {
        *mehh_ai::write_recover(&self.undo_store) = Some(store);
    }

    /// Returns the active [`PermissionMode`] synchronously (lock is never held across `.await`).
    pub(crate) fn current_permission_mode(&self) -> PermissionMode {
        mehh_ai::lock_recover(&self.permission).mode()
    }

    /// Returns `true` if `PermissionStore` explicitly denies executing `command_preview`
    /// under either `bash` or `powershell`.
    pub(crate) fn is_command_denied_by_rules(&self, command_preview: &str, cwd: &Path) -> bool {
        let mut args = serde_json::Map::new();
        args.insert(
            "command".to_string(),
            serde_json::Value::String(command_preview.to_string()),
        );
        let perm = mehh_ai::lock_recover(&self.permission);
        let store = perm.store();
        for tool_name in ["bash", "powershell"] {
            let ctx = ToolInspectionContext {
                tool_call_id: format!("post_edit_check_{tool_name}"),
                tool_name: tool_name.to_string(),
                args: args.clone(),
                is_read_only: Some(false),
                cwd: cwd.to_path_buf(),
                origin: Some("post_edit_check".to_string()),
            };
            if matches!(store.evaluate(&ctx), Some(InspectionVerdict::Deny { .. })) {
                return true;
            }
        }
        false
    }

    pub async fn add_permission_rule(
        &self,
        rule: crate::permissions::PermissionRule,
    ) -> anyhow::Result<()> {
        crate::permissions::PermissionStore::validate_permission_rule(
            &rule,
            "PermissionStore::add_rule",
        )?;
        let _persist_guard = self.persist_lock.lock().await;
        let user_rules_path = mehh_ai::lock_recover(&self.permission)
            .store()
            .user_rules_path()
            .map(Path::to_path_buf);
        let perm_arc = std::sync::Arc::clone(&self.permission);
        let epoch_arc = std::sync::Arc::clone(&self.persist_epoch);
        let log_arc = std::sync::Arc::clone(&self.persisted_log);
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            if let Some(path) = user_rules_path {
                crate::permissions::PermissionStore::persist_rule_to_file(&path, &rule)?;
            }
            let mut perm = mehh_ai::lock_recover(&perm_arc);
            let mut log = mehh_ai::lock_recover(&log_arc);
            perm.store_mut().insert_in_memory_rule(rule.clone());
            let ep = epoch_arc.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if log.entries.len() >= MAX_PERSISTED_RULE_LOG {
                let drain = log.entries.len() - MAX_PERSISTED_RULE_LOG + 1;
                log.entries.drain(..drain);
            }
            log.entries.push((ep, rule));
            drop(log);
            drop(perm);
            Ok(())
        })
        .await
        .map_err(|e| anyhow::anyhow!("Permission persistence task failed: {e}"))??;
        Ok(())
    }

    pub fn persist_epoch(&self) -> u64 {
        self.persist_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Adds a validated rule to the in-memory store for this session only.
    pub async fn try_add_session_permission_rule(
        &self,
        rule: crate::permissions::PermissionRule,
    ) -> anyhow::Result<()> {
        mehh_ai::lock_recover(&self.permission)
            .store_mut()
            .add_session_rule(rule)
    }

    /// Adds a rule to the in-memory store for this session only, ignoring invalid/degenerate rules.
    pub async fn add_session_permission_rule(&self, rule: crate::permissions::PermissionRule) {
        let _ = self.try_add_session_permission_rule(rule).await;
    }

    pub async fn set_mode(&self, mode: PermissionMode) {
        mehh_ai::lock_recover(&self.permission).set_mode(mode);
    }

    pub fn set_mode_sync(&self, mode: PermissionMode) {
        mehh_ai::lock_recover(&self.permission).set_mode(mode);
    }

    pub(crate) fn try_snapshot_workspace_deny_rules(
        &self,
    ) -> Vec<crate::permissions::PermissionRule> {
        mehh_ai::lock_recover(&self.permission)
            .store()
            .workspace_deny_rules()
            .to_vec()
    }

    pub async fn mode(&self) -> PermissionMode {
        mehh_ai::lock_recover(&self.permission).mode()
    }

    /// Non-blocking snapshot of the active permission mode for synchronous UI rendering.
    pub fn try_mode(&self) -> Option<PermissionMode> {
        self.permission.try_lock().ok().map(|g| g.mode())
    }

    /// Blocking snapshot of the active permission mode for synchronous maintenance paths (e.g. `reload`).
    pub fn mode_sync(&self) -> PermissionMode {
        mehh_ai::lock_recover(&self.permission).mode()
    }

    /// Synchronous snapshot of active in-memory session permission rules (used across reload).
    pub fn try_snapshot_session_rules(&self) -> Vec<crate::permissions::PermissionRule> {
        mehh_ai::lock_recover(&self.permission)
            .store()
            .session_rules()
            .to_vec()
    }

    /// Atomically replaces the active permission mode and store in-place while preserving
    /// this `ToolInspectionManager` instance for existing `Arc` holders (web tools, subagents)
    /// and replaying any rules persisted after `loaded_at_epoch`.
    pub fn reload_policy_after_epoch(
        &self,
        mode: PermissionMode,
        mut store: crate::permissions::PermissionStore,
        loaded_at_epoch: u64,
    ) {
        let mut perm = mehh_ai::lock_recover(&self.permission);
        let mut log = mehh_ai::lock_recover(&self.persisted_log);
        if loaded_at_epoch < log.last_applied_epoch {
            return;
        }
        for (ep, rule) in &log.entries {
            if *ep > loaded_at_epoch {
                store.insert_in_memory_rule(rule.clone());
            }
        }
        log.last_applied_epoch = loaded_at_epoch;
        log.entries.retain(|(ep, _)| *ep > loaded_at_epoch);
        *perm = PermissionInspector::new_with_store_and_undo_store(
            mode,
            store,
            std::sync::Arc::clone(&self.undo_store),
        );
        drop(log);
        drop(perm);
        self.repetition.reset();
    }

    /// Atomically replaces the active permission mode and store in-place while preserving
    /// this `ToolInspectionManager` instance for existing `Arc` holders (web tools, subagents).
    /// Concurrent callers that read `store` from disk should capture `persist_epoch()` before
    /// loading and call [`Self::reload_policy_after_epoch`] instead.
    pub fn reload_policy(&self, mode: PermissionMode, store: crate::permissions::PermissionStore) {
        let ep = self.persist_epoch();
        self.reload_policy_after_epoch(mode, store, ep);
    }

    /// Clears in-memory session permission rules and resets repetition tracking on session switch.
    pub fn clear_session_rules(&self) {
        mehh_ai::lock_recover(&self.permission)
            .store_mut()
            .clear_session_rules();
        self.repetition.reset();
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn inspect_with_targets(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &ExtractedTargets,
    ) -> InspectionVerdict {
        let (verdict, _) = self.evaluate_sec_and_perm_only(ctx, extracted);
        if let InspectionVerdict::Deny { .. } = verdict {
            return verdict;
        }
        // Priority 3: Repetition Inspector (must run even when sec/perm asks
        // for approval so repeated out-of-cwd attempts still trip).
        let tx_id = match extracted {
            ExtractedTargets::Multi { tx_id, .. } => *tx_id,
            ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => None,
        };
        let rep_verdict = self.repetition.inspect_sync_with_discriminator(ctx, tx_id);
        if let InspectionVerdict::Deny { .. } = rep_verdict {
            return rep_verdict;
        }
        verdict
    }

    async fn run_auto_mode_classifier_checked(
        &self,
        ctx: &ToolInspectionContext,
        transcript_intents: &[String],
        cancel: &CancellationToken,
    ) -> (InspectionVerdict, Option<DenialKind>, bool, bool) {
        let classifier_opt = mehh_ai::read_recover(&self.auto_mode_classifier).clone();
        match classifier_opt {
            None => (
                InspectionVerdict::RequireApproval {
                    reason: "Auto Mode classifier is enabled but no auxiliary model is configured"
                        .to_string(),
                    preview: Some(ctx.tool_name.clone()),
                },
                None,
                true,
                false,
            ),
            Some(classifier) => {
                let decision = classifier.classify(ctx, transcript_intents, cancel).await;
                if cancel.is_cancelled() {
                    return (
                        InspectionVerdict::Deny {
                            reason: format!(
                                "Tool '{}' blocked: operation cancelled",
                                ctx.tool_name
                            ),
                        },
                        None,
                        false,
                        true,
                    );
                }
                match decision {
                    AutoClassifierDecision::Allow => (InspectionVerdict::Allow, None, false, false),
                    AutoClassifierDecision::RequireApproval { reason } => (
                        InspectionVerdict::RequireApproval {
                            reason,
                            preview: Some(ctx.tool_name.clone()),
                        },
                        None,
                        true,
                        false,
                    ),
                    AutoClassifierDecision::Deny { reason } => (
                        InspectionVerdict::Deny { reason },
                        Some(DenialKind::Security),
                        false,
                        false,
                    ),
                }
            }
        }
    }

    pub async fn inspect(&self, ctx: &ToolInspectionContext) -> InspectionVerdict {
        self.inspect_with_transcript(ctx, &[]).await
    }

    pub async fn inspect_with_transcript(
        &self,
        ctx: &ToolInspectionContext,
        transcript_intents: &[String],
    ) -> InspectionVerdict {
        let extracted = extract_multi_targets(ctx, Some(&self.undo_store));
        let verdict = self.inspect_with_targets(ctx, &extracted);
        if verdict == InspectionVerdict::Allow && self.should_run_auto_classifier(ctx) {
            let (clf_verdict, _, _, _) = self
                .run_auto_mode_classifier_checked(ctx, transcript_intents, &CancellationToken::new())
                .await;
            return clf_verdict;
        }
        verdict
    }

    /// Evaluates persisted/session `NeverAllow` rules for `web_fetch` against initial target URLs.
    pub async fn check_url_not_denied(&self, url: &str) -> Result<(), String> {
        let mut args = serde_json::Map::new();
        args.insert("url".to_string(), serde_json::Value::String(url.to_string()));
        let ctx = ToolInspectionContext {
            tool_call_id: "web_url_policy".to_string(),
            tool_name: "web_fetch".to_string(),
            args,
            is_read_only: Some(true),
            cwd: self.cwd.clone(),
            origin: None,
        };
        let verdict = mehh_ai::lock_recover(&self.permission)
            .store()
            .evaluate(&ctx);
        if let Some(InspectionVerdict::Deny { reason }) = verdict {
            return Err(reason);
        }
        self.check_sandbox_web_access(Some(url))?;
        Ok(())
    }

    /// Fail-closed policy check for redirect hops and post-redirect URLs: blocks both
    /// `NeverAllow` and `AskBefore` (`RequireApproval`) so a redirect cannot silently
    /// reach a URL that would have required user approval.
    pub async fn check_redirect_url_policy(&self, url: &str) -> Result<(), String> {
        let mut args = serde_json::Map::new();
        args.insert("url".to_string(), serde_json::Value::String(url.to_string()));
        let ctx = ToolInspectionContext {
            tool_call_id: "web_redirect_policy".to_string(),
            tool_name: "web_fetch".to_string(),
            args,
            is_read_only: Some(true),
            cwd: self.cwd.clone(),
            origin: None,
        };
        let verdict = mehh_ai::lock_recover(&self.permission).inspect_sync(&ctx);
        match verdict {
            InspectionVerdict::Allow => {}
            InspectionVerdict::Deny { reason } => return Err(reason),
            InspectionVerdict::RequireApproval { reason, .. } => {
                return Err(format!("Redirect blocked: {reason}"));
            }
        }
        self.check_sandbox_web_access(Some(url))?;
        Ok(())
    }

    /// Resolve the exact target a path-bearing tool will write, while the
    /// inspection decision is still being made. Passing this to the writer
    /// closes the window between inspection and execution.
    fn approved_target_sync(ctx: &ToolInspectionContext) -> Option<PathBuf> {
        let raw = ctx.args.get("path")?.as_str()?;
        // Use the same full symlink resolution as the security inspector so a
        // symlink in ANY component is bound to its resolved target. Resolving
        // only the final component let an intermediate link be retargeted after
        // approval while the writer's revalidation still matched.
        // `resolve_existing_path` fails closed, matching the inspector's rule.
        let resolved = resolve_existing_path(&ctx.cwd, raw)?;
        Some(displayable_path(resolved))
    }

    fn approved_from_extracted(
        ctx: &ToolInspectionContext,
        extracted: &ExtractedTargets,
    ) -> (
        Option<PathBuf>,
        Option<std::collections::HashMap<String, PathBuf>>,
    ) {
        match extracted {
            ExtractedTargets::SinglePath => (Self::approved_target_sync(ctx), None),
            ExtractedTargets::Multi {
                targets,
                single_approved_path,
                ..
            } => {
                if let Some(single) = single_approved_path {
                    return (Some(single.clone()), None);
                }
                let mut map = std::collections::HashMap::with_capacity(targets.len());
                for target in targets {
                    if let Some(ref key) = target.binding_key {
                        map.insert(key.clone(), target.resolved.clone());
                    }
                }
                (None, Some(map))
            }
            ExtractedTargets::Deny(_) => (None, None),
        }
    }

    fn extracted_resolved_targets(extracted: &ExtractedTargets) -> Vec<PathBuf> {
        match extracted {
            ExtractedTargets::Multi { targets, .. } => {
                targets.iter().map(|t| t.resolved.clone()).collect()
            }
            ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => Vec::new(),
        }
    }

    fn evaluate_sec_and_perm_only(
        &self,
        ctx: &ToolInspectionContext,
        extracted: &ExtractedTargets,
    ) -> (InspectionVerdict, Option<DenialKind>) {
        if let Err(reason) = self.check_sandbox_web_tool(ctx) {
            return (InspectionVerdict::Deny { reason }, Some(DenialKind::Security));
        }
        let sec_verdict = self.security.inspect_with_targets(ctx, extracted);
        if let InspectionVerdict::Deny { .. } = sec_verdict {
            return (sec_verdict, Some(DenialKind::Security));
        }
        // Priority 2: always evaluate even when security requested approval so a
        // persisted NeverAllow rule still denies out-of-cwd paths.
        let perm_verdict = mehh_ai::lock_recover(&self.permission)
            .inspect_sync_with_targets(ctx, extracted);
        if let InspectionVerdict::Deny { .. } = perm_verdict {
            return (perm_verdict, Some(DenialKind::Permission));
        }
        if let InspectionVerdict::RequireApproval { .. } = sec_verdict {
            return (sec_verdict, None);
        }
        if let InspectionVerdict::RequireApproval { .. } = perm_verdict {
            return (perm_verdict, None);
        }
        (InspectionVerdict::Allow, None)
    }

    /// Read-only preflight for speculative `ToolCallEnd` execution.
    /// Uses `evaluate_sec_and_perm_only` + `RepetitionInspector::peek_sync_with_discriminator`
    /// so repetition counters are never incremented during speculation.
    pub fn inspect_speculative(
        &self,
        ctx: &ToolInspectionContext,
    ) -> Option<mehh_agent::SpeculativeApproval> {
        if self.should_run_auto_classifier(ctx) {
            return None;
        }
        let extracted = extract_multi_targets(ctx, Some(&self.undo_store));
        let (approved_path, approved_paths) = Self::approved_from_extracted(ctx, &extracted);
        let initial_tx_id = match &extracted {
            ExtractedTargets::Multi { tx_id, .. } => *tx_id,
            ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => None,
        };
        let (combined_verdict, _) = self.evaluate_sec_and_perm_only(ctx, &extracted);
        if combined_verdict != InspectionVerdict::Allow {
            return None;
        }
        if self
            .repetition
            .peek_sync_with_discriminator(ctx, initial_tx_id)
            != InspectionVerdict::Allow
        {
            return None;
        }
        Some(mehh_agent::SpeculativeApproval {
            approved_path,
            approved_paths,
        })
    }

    /// Evaluates inspectors and queries the approval handler if `RequireApproval` is reached.
    pub async fn inspect_and_authorize(
        &self,
        ctx: &ToolInspectionContext,
        handler: Option<&dyn ApprovalHandler>,
    ) -> mehh_agent::BeforeToolCallResult {
        self.inspect_and_authorize_cancellable(ctx, handler, &CancellationToken::new())
            .await
    }

    /// Cancellable variant of `inspect_and_authorize`. Bails immediately on cancellation,
    /// cancels while waiting on `approval_lock` or `request_approval`, and re-evaluates
    /// security, permission, and target bindings both before and after approval under `approval_lock`.
    pub async fn inspect_and_authorize_cancellable(
        &self,
        ctx: &ToolInspectionContext,
        handler: Option<&dyn ApprovalHandler>,
        cancel: &CancellationToken,
    ) -> mehh_agent::BeforeToolCallResult {
        self.inspect_and_authorize_cancellable_with_transcript(ctx, handler, cancel, &[])
            .await
    }

    /// Cancellable inspection with bounded user/assistant-intent transcript context
    /// for the opt-in Auto Mode classifier.
    pub async fn inspect_and_authorize_cancellable_with_transcript(
        &self,
        ctx: &ToolInspectionContext,
        handler: Option<&dyn ApprovalHandler>,
        cancel: &CancellationToken,
        transcript_intents: &[String],
    ) -> mehh_agent::BeforeToolCallResult {
        if cancel.is_cancelled() {
            return mehh_agent::BeforeToolCallResult {
                block: true,
                reason: Some(format!(
                    "Tool '{}' blocked: operation cancelled",
                    ctx.tool_name
                )),
                ..Default::default()
            };
        }

        let extracted = extract_multi_targets(ctx, Some(&self.undo_store));
        let (approved, approved_paths) = Self::approved_from_extracted(ctx, &extracted);
        let initial_tx_id = match &extracted {
            ExtractedTargets::Multi { tx_id, .. } => *tx_id,
            ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => None,
        };
        let (mut combined_verdict, mut deny_kind) =
            self.evaluate_sec_and_perm_only(ctx, &extracted);
        let mut classifier_required_approval = false;
        if combined_verdict == InspectionVerdict::Allow && self.should_run_auto_classifier(ctx) {
            let (clf_verdict, clf_kind, req_approval, _cancelled) = self
                .run_auto_mode_classifier_checked(ctx, transcript_intents, cancel)
                .await;
            combined_verdict = clf_verdict;
            deny_kind = clf_kind;
            classifier_required_approval = req_approval;
        }
        match combined_verdict {
            InspectionVerdict::Deny { reason } => mehh_agent::BeforeToolCallResult {
                block: true,
                reason: Some(reason),
                details: deny_kind.map(|k| serde_json::json!({ BLOCK_KIND_DETAIL_KEY: k.as_str() })),
                ..Default::default()
            },
            InspectionVerdict::Allow => {
                if let InspectionVerdict::Deny { reason } =
                    self.repetition.inspect_sync_with_discriminator(ctx, initial_tx_id)
                {
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(reason),
                        details: Some(serde_json::json!({
                            BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                        })),
                        ..Default::default()
                    };
                }
                mehh_agent::BeforeToolCallResult {
                    approved_path: approved,
                    approved_paths,
                    ..Default::default()
                }
            }
            InspectionVerdict::RequireApproval { reason, preview } => {
                let Some(h) = handler else {
                    if let InspectionVerdict::Deny { reason: rep_reason } =
                        self.repetition.inspect_sync_with_discriminator(ctx, initial_tx_id)
                    {
                        return mehh_agent::BeforeToolCallResult {
                            block: true,
                            reason: Some(rep_reason),
                            details: Some(serde_json::json!({
                                BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                            })),
                            ..Default::default()
                        };
                    }
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(format!(
                            "Tool '{}' blocked: approval required but not granted ({})",
                            ctx.tool_name, reason
                        )),
                        ..Default::default()
                    };
                };

                // One prompt at a time across session + subagents; label
                // the request with its origin so the user knows who asks.
                let _gate = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return mehh_agent::BeforeToolCallResult {
                            block: true,
                            reason: Some(format!(
                                "Tool '{}' blocked: operation cancelled while waiting for approval",
                                ctx.tool_name
                            )),
                            ..Default::default()
                        };
                    }
                    gate = self.approval_lock.lock() => gate,
                };

                let fresh_extracted = extract_multi_targets(ctx, Some(&self.undo_store));
                let fresh_resolved_targets = Self::extracted_resolved_targets(&fresh_extracted);
                let (fresh_approved, fresh_approved_paths) =
                    Self::approved_from_extracted(ctx, &fresh_extracted);
                let fresh_tx_id = match &fresh_extracted {
                    ExtractedTargets::Multi { tx_id, .. } => *tx_id,
                    ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => None,
                };
                let (fresh_combined, fresh_kind) =
                    self.evaluate_sec_and_perm_only(ctx, &fresh_extracted);
                let (effective_reason, effective_preview) = match fresh_combined {
                    InspectionVerdict::Deny { reason } => {
                        return mehh_agent::BeforeToolCallResult {
                            block: true,
                            reason: Some(reason),
                            details: fresh_kind
                                .map(|k| serde_json::json!({ BLOCK_KIND_DETAIL_KEY: k.as_str() })),
                            ..Default::default()
                        };
                    }
                    InspectionVerdict::Allow if !classifier_required_approval => {
                        if let InspectionVerdict::Deny { reason } = self
                            .repetition
                            .peek_sync_with_discriminator(ctx, fresh_tx_id)
                        {
                            return mehh_agent::BeforeToolCallResult {
                                block: true,
                                reason: Some(reason),
                                details: Some(serde_json::json!({
                                    BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                                })),
                                ..Default::default()
                            };
                        }
                        if self.should_run_auto_classifier(ctx) {
                            // Mode flipped to Auto with classifier enabled while waiting on
                            // `approval_lock`: release the lock before the async classifier call.
                            drop(_gate);
                            let (clf_verdict, clf_kind, _, _) = self
                                .run_auto_mode_classifier_checked(ctx, transcript_intents, cancel)
                                .await;
                            match clf_verdict {
                                InspectionVerdict::Deny { reason } => {
                                    return mehh_agent::BeforeToolCallResult {
                                        block: true,
                                        reason: Some(reason),
                                        details: clf_kind.map(|k| {
                                            serde_json::json!({ BLOCK_KIND_DETAIL_KEY: k.as_str() })
                                        }),
                                        ..Default::default()
                                    };
                                }
                                InspectionVerdict::Allow => {
                                    if let InspectionVerdict::Deny { reason } = self
                                        .repetition
                                        .inspect_sync_with_discriminator(ctx, fresh_tx_id)
                                    {
                                        return mehh_agent::BeforeToolCallResult {
                                            block: true,
                                            reason: Some(reason),
                                            details: Some(serde_json::json!({
                                                BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                                            })),
                                            ..Default::default()
                                        };
                                    }
                                    return mehh_agent::BeforeToolCallResult {
                                        approved_path: fresh_approved,
                                        approved_paths: fresh_approved_paths,
                                        ..Default::default()
                                    };
                                }
                                InspectionVerdict::RequireApproval { reason, preview } => {
                                    return mehh_agent::BeforeToolCallResult {
                                        block: true,
                                        reason: Some(format!(
                                            "Tool '{}' blocked: approval required ({})",
                                            ctx.tool_name,
                                            preview.unwrap_or(reason)
                                        )),
                                        ..Default::default()
                                    };
                                }
                            }
                        }
                        if let InspectionVerdict::Deny { reason } = self
                            .repetition
                            .inspect_sync_with_discriminator(ctx, fresh_tx_id)
                        {
                            return mehh_agent::BeforeToolCallResult {
                                block: true,
                                reason: Some(reason),
                                details: Some(serde_json::json!({
                                    BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                                })),
                                ..Default::default()
                            };
                        }
                        return mehh_agent::BeforeToolCallResult {
                            approved_path: fresh_approved,
                            approved_paths: fresh_approved_paths,
                            ..Default::default()
                        };
                    }
                    InspectionVerdict::Allow => {
                        let refreshed_preview = match &fresh_extracted {
                            ExtractedTargets::Multi { preview: Some(p), .. } => Some(p.clone()),
                            _ => preview,
                        };
                        (reason, refreshed_preview)
                    }
                    InspectionVerdict::RequireApproval { reason, preview } => (reason, preview),
                };
                if let InspectionVerdict::Deny { reason } =
                    self.repetition.peek_sync_with_discriminator(ctx, fresh_tx_id)
                {
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(reason),
                        details: Some(serde_json::json!({
                            BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                        })),
                        ..Default::default()
                    };
                }

                let labeled = match &ctx.origin {
                    Some(o) => format!("[{o}] {effective_reason}"),
                    None => effective_reason.clone(),
                };
                let granted = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return mehh_agent::BeforeToolCallResult {
                            block: true,
                            reason: Some(format!(
                                "Tool '{}' blocked: operation cancelled during approval",
                                ctx.tool_name
                            )),
                            ..Default::default()
                        };
                    }
                    ok = h.request_approval(ctx, &labeled, effective_preview.as_deref()) => ok,
                };
                if !granted {
                    let _ = self
                        .repetition
                        .inspect_sync_with_discriminator(ctx, fresh_tx_id);
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(format!(
                            "Tool '{}' blocked: approval required but not granted ({})",
                            ctx.tool_name, effective_reason
                        )),
                        ..Default::default()
                    };
                }

                // Post-approval TOCTOU re-check: verify mode was not tightened (e.g. Chat),
                // no NeverAllow rule was added, and resolved paths / undo tx_id did not shift.
                let post_extracted = extract_multi_targets(ctx, Some(&self.undo_store));
                let post_resolved_targets = Self::extracted_resolved_targets(&post_extracted);
                let (post_approved, post_approved_paths) =
                    Self::approved_from_extracted(ctx, &post_extracted);
                let post_tx_id = match &post_extracted {
                    ExtractedTargets::Multi { tx_id, .. } => *tx_id,
                    ExtractedTargets::SinglePath | ExtractedTargets::Deny(_) => None,
                };
                let (post_combined, post_kind) =
                    self.evaluate_sec_and_perm_only(ctx, &post_extracted);
                if let InspectionVerdict::Deny { reason } = post_combined {
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(reason),
                        details: post_kind
                            .map(|k| serde_json::json!({ BLOCK_KIND_DETAIL_KEY: k.as_str() })),
                        ..Default::default()
                    };
                }
                if post_tx_id != fresh_tx_id
                    || post_approved != fresh_approved
                    || post_approved_paths != fresh_approved_paths
                    || post_resolved_targets != fresh_resolved_targets
                {
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(format!(
                            "Tool '{}' blocked: target or undo transaction changed during approval",
                            ctx.tool_name
                        )),
                        ..Default::default()
                    };
                }
                if let InspectionVerdict::Deny { reason } =
                    self.repetition.inspect_sync_with_discriminator(ctx, post_tx_id)
                {
                    return mehh_agent::BeforeToolCallResult {
                        block: true,
                        reason: Some(reason),
                        details: Some(serde_json::json!({
                            BLOCK_KIND_DETAIL_KEY: DenialKind::Repetition.as_str()
                        })),
                        ..Default::default()
                    };
                }
                mehh_agent::BeforeToolCallResult {
                    approved_path: post_approved,
                    approved_paths: post_approved_paths,
                    ..Default::default()
                }
            }
        }
    }
}

#[async_trait]
impl mehh_tools::web::UrlPolicyChecker for ToolInspectionManager {
    async fn check_url(&self, url: &str) -> Result<(), String> {
        self.check_url_not_denied(url).await
    }

    async fn check_redirect_url(&self, url: &str) -> Result<(), String> {
        self.check_redirect_url_policy(url).await
    }
}

/// Handler deciding whether to authorize a tool call requiring user approval.
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn request_approval(
        &self,
        ctx: &ToolInspectionContext,
        reason: &str,
        preview: Option<&str>,
    ) -> bool;
}

/// Thread-safe live slot for updating the active approval handler in-place.
pub type ApprovalHandlerSlot =
    std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<dyn ApprovalHandler>>>>;

/// Headless approval handler: fails closed on any approval requirement.
pub struct HeadlessDenyHandler;

#[async_trait]
impl ApprovalHandler for HeadlessDenyHandler {
    async fn request_approval(
        &self,
        _ctx: &ToolInspectionContext,
        _reason: &str,
        _preview: Option<&str>,
    ) -> bool {
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellParseMode {
    Posix,
    WindowsPowerShell,
    Cmd,
}

impl ShellParseMode {
    fn modes_for_tool(tool_name: &str) -> &'static [Self] {
        if cfg!(windows) && mehh_execpolicy::executable_key(tool_name) == "bash" {
            return &[Self::WindowsPowerShell, Self::Posix];
        }
        match mehh_execpolicy::ShellDialect::for_tool(tool_name) {
            mehh_execpolicy::ShellDialect::Posix => &[Self::Posix],
            mehh_execpolicy::ShellDialect::PowerShell => &[Self::WindowsPowerShell],
            mehh_execpolicy::ShellDialect::Cmd => &[Self::Cmd],
        }
    }
}

use mehh_execpolicy::PosixCaseTracker;

enum SubshellKind {
    DollarParen {
        paren_depth: usize,
        case_tracker: PosixCaseTracker,
    },
    Backtick,
}

struct SavedShellFrame {
    seg: Vec<String>,
    word: String,
    in_double: bool,
    kind: SubshellKind,
}

fn is_ps_single_quote_char(c: char) -> bool {
    c == '\'' || matches!(c, '\u{2018}'..='\u{201B}')
}

fn is_ps_double_quote_char(c: char) -> bool {
    c == '"' || matches!(c, '\u{201C}'..='\u{201E}')
}

struct ShellParseOverflow;

fn extract_paren_subshell_str(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    mode: ShellParseMode,
    parse_depth: usize,
    overflowed: &mut bool,
) -> String {
    if parse_depth >= MAX_SHELL_PARSER_DEPTH {
        *overflowed = true;
        return String::new();
    }
    let mut inner = String::new();
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut at_word_start = true;
    let mut case_tracker = PosixCaseTracker::new();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                inner.push(c);
                let is_close = if mode == ShellParseMode::WindowsPowerShell {
                    is_ps_single_quote_char(c)
                } else {
                    c == '\''
                };
                if is_close {
                    if mode == ShellParseMode::WindowsPowerShell
                        && chars.peek().is_some_and(|&n| is_ps_single_quote_char(n))
                    {
                        if let Some(nq) = chars.next() {
                            inner.push(nq);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                }
            }
            Some('"') => {
                inner.push(c);
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') {
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    if parse_depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, parse_depth + 1, overflowed);
                        inner.push_str(&nested);
                        inner.push(')');
                        if *overflowed {
                            return inner;
                        }
                    } else {
                        *overflowed = true;
                        return inner;
                    }
                    continue;
                }
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') {
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    let mut dummy_scripts = Vec::new();
                    extract_braced_param_scripts(
                        chars,
                        mode,
                        true,
                        &mut inner,
                        &mut dummy_scripts,
                        parse_depth + 1,
                        overflowed,
                    );
                    if *overflowed {
                        return inner;
                    }
                    continue;
                }
                if c == '`' && mode == ShellParseMode::Posix {
                    let nested = extract_backtick_subshell_str(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    continue;
                }
                let is_close = if mode == ShellParseMode::WindowsPowerShell {
                    is_ps_double_quote_char(c)
                } else {
                    c == '"'
                };
                if is_close {
                    if mode == ShellParseMode::WindowsPowerShell
                        && chars.peek().is_some_and(|&n| is_ps_double_quote_char(n))
                    {
                        if let Some(nq) = chars.next() {
                            inner.push(nq);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                } else if (c == '`' && mode == ShellParseMode::WindowsPowerShell)
                    || (c == '\\' && mode == ShellParseMode::Posix)
                {
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                }
            }
            _ => match c {
                '<' if mode == ShellParseMode::WindowsPowerShell && chars.peek() == Some(&'#') => {
                    inner.push(c);
                    if let Some(hash) = chars.next() {
                        inner.push(hash);
                    }
                    while let Some(comment_ch) = chars.next() {
                        inner.push(comment_ch);
                        if comment_ch == '#' && chars.peek() == Some(&'>') {
                            if let Some(gt) = chars.next() {
                                inner.push(gt);
                            }
                            break;
                        }
                    }
                    at_word_start = true;
                }
                '#' if mode != ShellParseMode::Cmd && at_word_start => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                    }
                    inner.push(c);
                    for comment_ch in chars.by_ref() {
                        inner.push(comment_ch);
                        if comment_ch == '\n' || comment_ch == '\r' {
                            break;
                        }
                    }
                    at_word_start = true;
                    case_tracker.set_at_cmd_pos(true);
                }
                '\'' if mode != ShellParseMode::Cmd => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if mode != ShellParseMode::WindowsPowerShell || at_word_start {
                        quote = Some('\'');
                    }
                    at_word_start = false;
                }
                c if mode == ShellParseMode::WindowsPowerShell && is_ps_single_quote_char(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some('\'');
                    }
                    at_word_start = false;
                }
                c if mode == ShellParseMode::WindowsPowerShell && is_ps_double_quote_char(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some('"');
                    }
                    at_word_start = false;
                }
                '"' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if mode != ShellParseMode::WindowsPowerShell || at_word_start {
                        quote = Some('"');
                    }
                    at_word_start = false;
                }
                ';' if mode == ShellParseMode::Posix
                    && case_tracker.in_body()
                    && matches!(chars.peek(), Some(';' | '&')) =>
                {
                    case_tracker.flush_word();
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                    case_tracker.next_pattern();
                    at_word_start = true;
                }
                '(' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            inner.push(c);
                            at_word_start = false;
                            continue;
                        }
                        case_tracker.set_at_cmd_pos(true);
                    }
                    depth += 1;
                    inner.push(c);
                    at_word_start = true;
                }
                ')' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            inner.push(c);
                            case_tracker.enter_body();
                            at_word_start = true;
                            continue;
                        }
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    inner.push(c);
                    at_word_start = false;
                }
                '\\' if mode == ShellParseMode::Posix => {
                    case_tracker.mark_non_keyword();
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '`' if mode == ShellParseMode::WindowsPowerShell => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '`' if mode == ShellParseMode::Posix => {
                    case_tracker.mark_non_keyword();
                    inner.push(c);
                    let nested = extract_backtick_subshell_str(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    at_word_start = false;
                }
                '^' if mode == ShellParseMode::Cmd => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    let mut dummy_scripts = Vec::new();
                    extract_braced_param_scripts(
                        chars,
                        mode,
                        false,
                        &mut inner,
                        &mut dummy_scripts,
                        parse_depth + 1,
                        overflowed,
                    );
                    if *overflowed {
                        return inner;
                    }
                    at_word_start = false;
                }
                c if c.is_whitespace() => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                    }
                    inner.push(c);
                    at_word_start = true;
                }
                ';' | '&' | '|' | '\n' | '\r' | '{' | '}' | '<' | '>' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if matches!(c, ';' | '&' | '|' | '\n' | '\r' | '{') {
                            case_tracker.set_at_cmd_pos(true);
                        }
                    }
                    inner.push(c);
                    at_word_start = true;
                }
                _ => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.push_char(c);
                    }
                    inner.push(c);
                    at_word_start = false;
                }
            },
        }
    }
    inner
}

fn extract_backtick_subshell_str(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut inner = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c == '\\' {
            if let Some(esc) = chars.next() {
                inner.push(esc);
            }
        } else {
            inner.push(c);
        }
    }
    inner
}

fn extract_braced_param_scripts(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    mode: ShellParseMode,
    in_double_quotes: bool,
    out_word: &mut String,
    extra_scripts: &mut Vec<String>,
    depth: usize,
    overflowed: &mut bool,
) {
    if depth >= MAX_SHELL_PARSER_DEPTH {
        *overflowed = true;
        return;
    }
    let mut brace_depth = 1usize;
    if mode == ShellParseMode::WindowsPowerShell {
        // In PowerShell, `${...}` is a variable-name literal, so quotes do not delimit.
        while let Some(c) = chars.next() {
            out_word.push(c);
            match c {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                '`' => {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                }
                _ => {}
            }
        }
        return;
    }
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        out_word.push(c);
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') {
                    if let Some(open) = chars.next() {
                        out_word.push(open);
                    }
                    if depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, depth + 1, overflowed);
                        out_word.push_str(&nested);
                        out_word.push(')');
                        extra_scripts.push(nested);
                        if *overflowed {
                            return;
                        }
                    } else {
                        *overflowed = true;
                        return;
                    }
                } else if c == '`' && mode == ShellParseMode::Posix {
                    let nested = extract_backtick_subshell_str(chars);
                    out_word.push_str(&nested);
                    out_word.push('`');
                    extra_scripts.push(nested);
                } else if c == '\\' && mode == ShellParseMode::Posix {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                } else if c == '"' {
                    quote = None;
                }
            }
            _ => match c {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                '\'' if mode != ShellParseMode::Cmd && !in_double_quotes => quote = Some('\''),
                '"' => quote = Some('"'),
                '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') => {
                    if let Some(open) = chars.next() {
                        out_word.push(open);
                    }
                    if depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, depth + 1, overflowed);
                        out_word.push_str(&nested);
                        out_word.push(')');
                        extra_scripts.push(nested);
                        if *overflowed {
                            return;
                        }
                    } else {
                        *overflowed = true;
                        return;
                    }
                }
                '`' if mode == ShellParseMode::Posix => {
                    let nested = extract_backtick_subshell_str(chars);
                    out_word.push_str(&nested);
                    out_word.push('`');
                    extra_scripts.push(nested);
                }
                '\\' if mode == ShellParseMode::Posix => {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                }
                _ => {}
            },
        }
    }
}

fn split_shell_segments_checked(
    cmd: &str,
    mode: ShellParseMode,
    depth: usize,
) -> Result<Vec<Vec<String>>, ShellParseOverflow> {
    if depth > MAX_SHELL_PARSER_DEPTH {
        return Err(ShellParseOverflow);
    }
    let mut overflowed = false;
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut extra_scripts: Vec<String> = Vec::new();
    let mut current_seg: Vec<String> = Vec::new();
    let mut current_word = String::new();
    let mut has_word = false;
    let mut at_word_start = true;
    let mut in_single = false;
    let mut in_double = false;
    let mut brace_word_depth: usize = 0;
    let mut stack: Vec<SavedShellFrame> = Vec::new();
    let mut chars = cmd.chars().peekable();

    let flush_word = |word: &mut String, has_word: &mut bool, seg: &mut Vec<String>| {
        if *has_word || !word.is_empty() {
            seg.push(std::mem::take(word));
            *has_word = false;
        }
    };
    let flush_seg = |seg: &mut Vec<String>, segs: &mut Vec<Vec<String>>| {
        if !seg.is_empty() {
            segs.push(std::mem::take(seg));
        }
    };
    let pop_subshell = |frame: SavedShellFrame,
                        seg: &mut Vec<String>,
                        word: &mut String,
                        has_word: &mut bool,
                        double: &mut bool,
                        at_start: &mut bool| {
        *seg = frame.seg;
        *word = if frame.word.is_empty() {
            "__sub__".to_string()
        } else {
            frame.word
        };
        *has_word = true;
        *double = frame.in_double;
        *at_start = false;
        if !*double {
            flush_word(word, has_word, seg);
            *at_start = true;
        }
    };

    while let Some(ch) = chars.next() {
        if in_single {
            let is_close = if mode == ShellParseMode::WindowsPowerShell {
                is_ps_single_quote_char(ch)
            } else {
                ch == '\''
            };
            if is_close {
                if mode == ShellParseMode::WindowsPowerShell
                    && chars.peek().is_some_and(|&n| is_ps_single_quote_char(n))
                {
                    chars.next();
                    current_word.push('\'');
                } else {
                    in_single = false;
                }
            } else {
                current_word.push(ch);
            }
            at_word_start = false;
            continue;
        }
        if in_double {
            let is_close = if mode == ShellParseMode::WindowsPowerShell {
                is_ps_double_quote_char(ch)
            } else {
                ch == '"'
            };
            if is_close {
                if mode == ShellParseMode::WindowsPowerShell
                    && chars.peek().is_some_and(|&n| is_ps_double_quote_char(n))
                {
                    chars.next();
                    current_word.push('"');
                } else {
                    in_double = false;
                }
            } else if ch == '\\' {
                if mode != ShellParseMode::Posix {
                    // In PowerShell and cmd double quotes, `\` is ALWAYS literal.
                    current_word.push('\\');
                } else if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else if matches!(next_ch, '$' | '`' | '"' | '\\') {
                        current_word.push(next_ch);
                    } else {
                        current_word.push('\\');
                        current_word.push(next_ch);
                    }
                }
            } else if ch == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') {
                current_word.push('$');
                if let Some(open) = chars.next() {
                    current_word.push(open);
                }
                extract_braced_param_scripts(
                    &mut chars,
                    mode,
                    true,
                    &mut current_word,
                    &mut extra_scripts,
                    depth + 1,
                    &mut overflowed,
                );
                if overflowed {
                    return Err(ShellParseOverflow);
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: true,
                    kind: SubshellKind::DollarParen {
                        paren_depth: 0,
                        case_tracker: PosixCaseTracker::new(),
                    },
                });
                in_double = false;
            } else if ch == '`' && mode == ShellParseMode::Posix {
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: true,
                    kind: SubshellKind::Backtick,
                });
                in_double = false;
            } else if ch == '`' && mode == ShellParseMode::WindowsPowerShell {
                if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else {
                        current_word.push(next_ch);
                    }
                }
            } else {
                current_word.push(ch);
            }
            if !matches!(ch, '$') || in_double {
                at_word_start = false;
            }
            continue;
        }
        match ch {
            '<' if mode == ShellParseMode::WindowsPowerShell && chars.peek() == Some(&'#') => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '#' && chars.peek() == Some(&'>') {
                        chars.next();
                        break;
                    }
                }
                at_word_start = true;
            }
            '#' if mode != ShellParseMode::Cmd && at_word_start => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                for comment_ch in chars.by_ref() {
                    if comment_ch == '\n' || comment_ch == '\r' {
                        break;
                    }
                }
                at_word_start = true;
            }
            '\\' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                if mode != ShellParseMode::Posix {
                    current_word.push('\\');
                    has_word = true;
                } else if matches!(chars.peek(), Some('\n' | '\r')) {
                    if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                } else if let Some(next_ch) = chars.next() {
                    current_word.push(next_ch);
                    has_word = true;
                }
                at_word_start = false;
            }
            '^' if mode == ShellParseMode::Cmd => {
                if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else {
                        current_word.push(next_ch);
                        has_word = true;
                    }
                }
                at_word_start = false;
            }
            ',' | '=' | ';' if mode == ShellParseMode::Cmd => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            '`' if mode == ShellParseMode::Cmd => {
                current_word.push('`');
                has_word = true;
                at_word_start = false;
            }
            '`' => {
                if matches!(chars.peek(), Some('\n' | '\r')) {
                    if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    at_word_start = false;
                } else if mode == ShellParseMode::WindowsPowerShell {
                    if let Some(next_ch) = chars.next() {
                        current_word.push(next_ch);
                        has_word = true;
                    }
                    at_word_start = false;
                } else if matches!(
                    stack.last(),
                    Some(SavedShellFrame {
                        kind: SubshellKind::Backtick,
                        ..
                    })
                ) {
                    flush_word(&mut current_word, &mut has_word, &mut current_seg);
                    flush_seg(&mut current_seg, &mut segments);
                    if let Some(frame) = stack.pop() {
                        pop_subshell(
                            frame,
                            &mut current_seg,
                            &mut current_word,
                            &mut has_word,
                            &mut in_double,
                            &mut at_word_start,
                        );
                    }
                } else {
                    if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                        return Err(ShellParseOverflow);
                    }
                    has_word = false;
                    at_word_start = true;
                    stack.push(SavedShellFrame {
                        seg: std::mem::take(&mut current_seg),
                        word: std::mem::take(&mut current_word),
                        in_double: false,
                        kind: SubshellKind::Backtick,
                    });
                }
            }
            '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                current_word.push('$');
                if let Some(open) = chars.next() {
                    current_word.push(open);
                }
                extract_braced_param_scripts(
                    &mut chars,
                    mode,
                    false,
                    &mut current_word,
                    &mut extra_scripts,
                    depth + 1,
                    &mut overflowed,
                );
                if overflowed {
                    return Err(ShellParseOverflow);
                }
                has_word = true;
                at_word_start = false;
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: false,
                    kind: SubshellKind::DollarParen {
                        paren_depth: 0,
                        case_tracker: PosixCaseTracker::new(),
                    },
                });
            }
            '\'' if mode == ShellParseMode::Cmd => {
                current_word.push('\'');
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell && is_ps_single_quote_char(c) => {
                if !has_word {
                    in_single = true;
                } else {
                    current_word.push(c);
                }
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell && is_ps_double_quote_char(c) => {
                if !has_word {
                    in_double = true;
                } else {
                    current_word.push(c);
                }
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell
                && matches!(c, '\u{2013}'..='\u{2015}') =>
            {
                current_word.push('-');
                has_word = true;
                at_word_start = false;
            }
            '\'' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                in_single = true;
                has_word = true;
                at_word_start = false;
            }
            '"' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                in_double = true;
                has_word = true;
                at_word_start = false;
            }
            '<' | '>' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                    }
                }
                brace_word_depth = 0;
                if !current_word.is_empty()
                    && !current_word.bytes().all(|b| b.is_ascii_digit())
                {
                    flush_word(&mut current_word, &mut has_word, &mut current_seg);
                }
                current_word.push(ch);
                let mut saw_amp = false;
                while let Some(&next) = chars.peek() {
                    if matches!(next, '<' | '>' | '|') && !(saw_amp && next == '|') {
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    } else if next == '&' {
                        saw_amp = true;
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    } else {
                        break;
                    }
                }
                if saw_amp {
                    while chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    }
                }
                has_word = true;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            ';' if mode == ShellParseMode::Posix
                && matches!(
                    stack.last(),
                    Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) if case_tracker.in_body()
                )
                && matches!(chars.peek(), Some(';' | '&')) =>
            {
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { case_tracker, .. },
                    ..
                }) = stack.last_mut()
                {
                    case_tracker.flush_word();
                    case_tracker.next_pattern();
                }
                chars.next();
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            '(' => {
                brace_word_depth = 0;
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            at_word_start = false;
                            continue;
                        }
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { paren_depth, .. },
                    ..
                }) = stack.last_mut()
                {
                    *paren_depth += 1;
                }
                at_word_start = true;
            }
            ')' => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            case_tracker.enter_body();
                            at_word_start = true;
                            continue;
                        }
                    }
                }
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { paren_depth, .. },
                    ..
                }) = stack.last_mut()
                {
                    if *paren_depth > 0 {
                        *paren_depth -= 1;
                    } else if let Some(frame) = stack.pop() {
                        pop_subshell(
                            frame,
                            &mut current_seg,
                            &mut current_word,
                            &mut has_word,
                            &mut in_double,
                            &mut at_word_start,
                        );
                        continue;
                    }
                }
                at_word_start = false;
            }
            '{' if mode == ShellParseMode::Posix
                && (has_word || chars.peek().is_some_and(|c| !c.is_whitespace())) =>
            {
                brace_word_depth += 1;
                current_word.push('{');
                has_word = true;
                at_word_start = false;
            }
            '}' if brace_word_depth > 0 => {
                brace_word_depth -= 1;
                current_word.push('}');
                has_word = true;
                at_word_start = false;
            }
            '{' | '}' | '\n' | '\r' | ';' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if ch != '}' {
                            case_tracker.set_at_cmd_pos(true);
                        }
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            c if c.is_whitespace() => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            '&' | '|' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                brace_word_depth = 0;
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            _ => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.push_char(ch);
                    }
                }
                current_word.push(ch);
                has_word = true;
                at_word_start = false;
            }
        }
    }
    flush_word(&mut current_word, &mut has_word, &mut current_seg);
    flush_seg(&mut current_seg, &mut segments);
    while let Some(mut frame) = stack.pop() {
        if !frame.word.is_empty() {
            frame.seg.push(std::mem::take(&mut frame.word));
        }
        flush_seg(&mut frame.seg, &mut segments);
    }
    for script in extra_scripts {
        segments.extend(split_shell_segments_checked(&script, mode, depth + 1)?);
    }
    Ok(segments)
}

fn is_env_assignment_word(word: &str) -> bool {
    let Some((lhs, _)) = word.split_once('=') else {
        return false;
    };
    !lhs.is_empty()
        && !lhs.starts_with('-')
        && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_redirection_only(tok: &str) -> bool {
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    matches!(
        rest,
        ">" | ">>" | "<" | "<<" | "<<<" | "&>" | "&>>" | ">|" | "<>"
    )
}

fn is_attached_redirection(tok: &str) -> bool {
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.strip_prefix('&').unwrap_or(rest);
    rest.starts_with('>') || rest.starts_with('<')
}

fn slice_starts_with_c_script_flag(
    tokens: &[String],
    has_value_flags: &[&str],
    max_positional: usize,
) -> bool {
    let mut i = 1usize;
    let mut positionals = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return false;
        }
        if t == "-c"
            || t == "--command"
            || t.starts_with("--command=")
            || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('c'))
        {
            return true;
        }
        if has_value_flags.contains(&t) {
            i += 2.min(tokens.len() - i);
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        if positionals < max_positional {
            positionals += 1;
            i += 1;
            continue;
        }
        return false;
    }
    false
}

fn flock_uses_c_script_flag(tokens: &[String]) -> bool {
    let mut i = 1usize;
    let mut consumed_lockfile = false;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return false;
        }
        if t == "-c" || t == "--command" || t.starts_with("--command=") {
            return true;
        }
        if matches!(t, "-w" | "--timeout" | "-E" | "--conflict-exit-code") {
            i += 2.min(tokens.len() - i);
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        if !consumed_lockfile {
            consumed_lockfile = true;
            i += 1;
            continue;
        }
        return false;
    }
    false
}

fn extract_env_split_string_script(tokens: &[String]) -> Option<String> {
    let join_split_and_rest = |rhs: &str, rest_slice: &[String]| -> Option<String> {
        let rest = rest_slice.join(" ");
        let combined = if rhs.is_empty() {
            rest
        } else if rest.is_empty() {
            rhs.to_string()
        } else {
            format!("{rhs} {rest}")
        };
        (!combined.trim().is_empty()).then(|| format!("env {combined}"))
    };
    let mut i = 1usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return None;
        }
        if let Some(rhs) = t.strip_prefix("--split-string=") {
            let rest = tokens.get(i + 1..).unwrap_or(&[]);
            return join_split_and_rest(rhs, rest);
        }
        if t == "--split-string" {
            let rhs = tokens.get(i + 1).map(String::as_str).unwrap_or("");
            let rest = tokens.get(i + 2..).unwrap_or(&[]);
            return join_split_and_rest(rhs, rest);
        }
        if matches!(t, "--ignore-environment" | "--null" | "--debug")
            || t.starts_with("--unset=")
            || t.starts_with("--chdir=")
            || is_env_assignment_word(t)
        {
            i += 1;
            continue;
        }
        if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
            i += 2;
            continue;
        }
        if t.starts_with('-') && !t.starts_with("--") && t.len() > 1 {
            let rest_flags = &t[1..];
            for (byte_idx, c) in rest_flags.char_indices() {
                match c {
                    'S' => {
                        let inline = &rest_flags[byte_idx + c.len_utf8()..];
                        let (rhs, after_idx) = if !inline.is_empty() {
                            (inline, i + 1)
                        } else {
                            (
                                tokens.get(i + 1).map(String::as_str).unwrap_or(""),
                                i + 2,
                            )
                        };
                        let rest = tokens.get(after_idx..).unwrap_or(&[]);
                        return join_split_and_rest(rhs, rest);
                    }
                    'u' | 'C' => {
                        if rest_flags[byte_idx + c.len_utf8()..].is_empty() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            i += 1;
            continue;
        }
        break;
    }
    None
}

fn normalize_segment_tokens(seg: &[String], mode: ShellParseMode) -> (Vec<String>, Vec<String>) {
    let mut clean: Vec<String> = Vec::with_capacity(seg.len());
    let mut skipped: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < seg.len() {
        let tok = &seg[i];
        if is_redirection_only(tok) {
            skipped.push(tok.clone());
            if let Some(target) = seg.get(i + 1) {
                skipped.push(target.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if is_attached_redirection(tok) {
            skipped.push(tok.clone());
            i += 1;
            continue;
        }
        clean.push(tok.clone());
        i += 1;
    }

    let mut idx = 0usize;
    loop {
        if idx >= clean.len() {
            return (Vec::new(), skipped);
        }
        if is_env_assignment_word(&clean[idx]) {
            idx += 1;
            continue;
        }
        if mode == ShellParseMode::Cmd && clean[idx].starts_with('@') {
            let stripped = clean[idx].trim_start_matches('@');
            if stripped.is_empty() {
                idx += 1;
                continue;
            }
            clean[idx] = stripped.to_string();
        }
        let head_word = clean[idx].trim_start_matches(['(', '{']);
        let head_key = mehh_execpolicy::executable_key(head_word);
        let head = head_key.as_str();
        if mode == ShellParseMode::WindowsPowerShell && head == "." {
            idx += 1;
            continue;
        }
        let tokens = &clean[idx..];
        match head {
            "!" | "if" | "then" | "elif" | "else" | "fi" | "while" | "until" | "do" | "done"
            | "coproc" => {
                idx += 1;
            }
            "time" => {
                let mut skip = 1usize;
                while skip < tokens.len() && matches!(tokens[skip].as_str(), "-p" | "--") {
                    let stop = tokens[skip] == "--";
                    skip += 1;
                    if stop {
                        break;
                    }
                }
                idx += skip;
            }
            "command" | "exec" | "nohup" | "setsid" | "busybox" => {
                let mut skip = 1usize;
                if head == "command" {
                    while skip < tokens.len()
                        && matches!(tokens[skip].as_str(), "-p" | "-v" | "-V" | "--")
                    {
                        let stop = tokens[skip] == "--";
                        skip += 1;
                        if stop {
                            break;
                        }
                    }
                }
                idx += skip;
            }
            "sudo" | "doas" | "runuser" | "su" => {
                if matches!(head, "runuser" | "su")
                    && slice_starts_with_c_script_flag(
                        tokens,
                        &["-u", "-g", "-s", "-C", "-h", "-r", "-t", "-U"],
                        1,
                    )
                {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "wsl" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if matches!(t, "-e" | "--exec" | "--") {
                        skip += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "timeout" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-k" | "-s" | "--kill-after" | "--signal") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                if skip < tokens.len() {
                    skip += 1;
                }
                idx += skip;
            }
            "nice" | "chrt" | "taskset" | "flock" => {
                if head == "flock" && flock_uses_c_script_flag(tokens) {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                let mut has_cpu_list = false;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if head == "taskset"
                        && (matches!(t, "-c" | "--cpu-list")
                            || t.starts_with("--cpu-list=")
                            || (t.starts_with("-c") && t.len() > 2))
                    {
                        has_cpu_list = true;
                        let takes_next = matches!(t, "-c" | "--cpu-list");
                        skip += if takes_next { 2 } else { 1 }.min(tokens.len() - skip);
                        continue;
                    }
                    if matches!(
                        t,
                        "-n" | "--adjustment"
                            | "-c"
                            | "--cpu-list"
                            | "-p"
                            | "--pid"
                            | "-w"
                            | "--timeout"
                            | "-E"
                            | "--conflict-exit-code"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    if head != "nice" && !(head == "taskset" && has_cpu_list) {
                        skip += 1;
                    }
                    break;
                }
                idx += skip;
            }
            "stdbuf" | "ionice" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-i" | "-o" | "-e" | "-c" | "-n" | "-p" | "-t") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "xargs" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "-a" | "--arg-file"
                            | "-n"
                            | "--max-args"
                            | "-L"
                            | "--max-lines"
                            | "-P"
                            | "--max-procs"
                            | "-I"
                            | "--replace"
                            | "-J"
                            | "-d"
                            | "--delimiter"
                            | "-s"
                            | "--max-chars"
                            | "-E"
                            | "--eof"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "env" => {
                if extract_env_split_string_script(tokens).is_some() {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if t == "-i" || t == "--ignore-environment" || t == "-0" {
                        skip += 1;
                        continue;
                    }
                    if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with("--unset=")
                        || t.starts_with("--chdir=")
                        || is_env_assignment_word(t)
                    {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            _ => return (clean.split_off(idx), skipped),
        }
    }
}

fn ps_param_matches_prefix(flag_name: &str, min_prefix: &str, full_name: &str) -> bool {
    flag_name.len() >= min_prefix.len()
        && flag_name.starts_with(min_prefix)
        && full_name.starts_with(flag_name)
}

fn detect_ps_web_transfer_params(tokens: &[String], allow_short_b: bool) -> Option<&'static str> {
    let body_min = if allow_short_b { "b" } else { "bo" };
    for (i, tok) in tokens.iter().enumerate() {
        let lower = tok.to_ascii_lowercase();
        let Some(after_dash) = lower.strip_prefix('-') else {
            continue;
        };
        let (name, inline_val) = match after_dash.split_once([':', '=']) {
            Some((n, v)) => (n, Some(v)),
            None => (after_dash, None),
        };
        if ps_param_matches_prefix(name, "in", "infile")
            || ps_param_matches_prefix(name, body_min, "body")
        {
            return Some("PowerShell web transfer");
        }
        if ps_param_matches_prefix(name, "me", "method") {
            let method_val = inline_val.or_else(|| tokens.get(i + 1).map(String::as_str));
            if method_val.is_some_and(|m| {
                matches!(
                    m.to_ascii_lowercase().as_str(),
                    "post" | "put" | "patch" | "delete"
                )
            }) {
                return Some("PowerShell HTTP write method");
            }
        }
    }
    None
}

fn detect_outbound_egress_in_segments(
    segments: &[Vec<String>],
    mode: ShellParseMode,
    depth: usize,
) -> Option<&'static str> {
    for seg in segments {
        let (owned_tokens, _) = normalize_segment_tokens(seg, mode);
        let tokens = owned_tokens.as_slice();
        if tokens.is_empty() {
            continue;
        }
        let cmd_word = tokens[0].trim_start_matches(['(', '{']);
        let cmd_key = mehh_execpolicy::executable_key(cmd_word);
        let cmd_lower = cmd_key.as_str();

        if depth < MAX_SHELL_RECURSION {
            for (nested_mode, script) in extract_nested_shell_scripts(cmd_lower, tokens, mode) {
                if let Some(kind) =
                    detect_outbound_egress_with_depth(&script, &[nested_mode], depth + 1)
                {
                    return Some(kind);
                }
            }
        }

        if cmd_lower == "curl" {
            let mut i = 1usize;
            while i < tokens.len() {
                let tok = &tokens[i];
                let lower = tok.to_ascii_lowercase();
                if lower == "--data"
                    || lower.starts_with("--data=")
                    || lower.starts_with("--data-")
                    || lower == "--form"
                    || lower.starts_with("--form=")
                    || lower == "--form-string"
                    || lower.starts_with("--form-string=")
                    || lower == "--upload-file"
                    || lower.starts_with("--upload-file=")
                    || lower == "--json"
                    || lower.starts_with("--json=")
                    || lower == "--mail-from"
                    || lower.starts_with("--mail-from=")
                    || lower == "--mail-rcpt"
                    || lower.starts_with("--mail-rcpt=")
                    || lower
                        .strip_prefix("--request=")
                        .is_some_and(|m| matches!(m, "post" | "put" | "patch" | "delete"))
                {
                    return Some("curl upload/request");
                }
                if lower == "--config" || lower.starts_with("--config=") {
                    return Some("curl config file");
                }
                if lower == "--request" {
                    if tokens.get(i + 1).is_some_and(|next| {
                        matches!(
                            next.to_ascii_uppercase().as_str(),
                            "POST" | "PUT" | "PATCH" | "DELETE"
                        )
                    }) {
                        return Some("curl HTTP write request");
                    }
                    i += 2;
                    continue;
                }
                if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 {
                    let rest = &tok[1..];
                    for (byte_idx, c) in rest.char_indices() {
                        match c {
                            'd' | 'F' | 'T' => return Some("curl upload/request"),
                            'K' => return Some("curl config file"),
                            'X' => {
                                let inline = &rest[byte_idx + 1..];
                                let method = if !inline.is_empty() {
                                    Some(inline)
                                } else {
                                    tokens.get(i + 1).map(String::as_str)
                                };
                                if method.is_some_and(|m| {
                                    matches!(
                                        m.to_ascii_uppercase().as_str(),
                                        "POST" | "PUT" | "PATCH" | "DELETE"
                                    )
                                }) {
                                    return Some("curl HTTP write request");
                                }
                                if inline.is_empty() {
                                    i += 1;
                                }
                                break;
                            }
                            'o' | 'u' | 'A' | 'H' | 'e' | 'b' | 'c' | 'w' | 'm' | 'r' | 'x'
                            | 'E' => {
                                if rest[byte_idx + c.len_utf8()..].is_empty() {
                                    i += 1;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                i += 1;
            }
            if mode == ShellParseMode::WindowsPowerShell {
                if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], false) {
                    return Some(ps_hit);
                }
            }
        }

        if cmd_lower == "wget" {
            for (i, t) in tokens.iter().enumerate().skip(1) {
                let lower = t.to_ascii_lowercase();
                if lower == "--post-data"
                    || lower.starts_with("--post-data=")
                    || lower == "--post-file"
                    || lower.starts_with("--post-file=")
                    || lower == "--body-data"
                    || lower.starts_with("--body-data=")
                    || lower == "--body-file"
                    || lower.starts_with("--body-file=")
                    || lower
                        .strip_prefix("--method=")
                        .is_some_and(|m| matches!(m, "post" | "put" | "patch" | "delete"))
                {
                    return Some("wget POST");
                }
                if lower == "--method"
                    && tokens.get(i + 1).is_some_and(|next| {
                        matches!(
                            next.to_ascii_lowercase().as_str(),
                            "post" | "put" | "patch" | "delete"
                        )
                    })
                {
                    return Some("wget POST");
                }
            }
            if mode == ShellParseMode::WindowsPowerShell {
                if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], false) {
                    return Some(ps_hit);
                }
            }
        }

        if matches!(
            cmd_lower,
            "invoke-restmethod" | "invoke-webrequest" | "irm" | "iwr"
        ) {
            if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], true) {
                return Some(ps_hit);
            }
        }

        if matches!(
            cmd_lower,
            "scp"
                | "rsync"
                | "nc"
                | "ncat"
                | "netcat"
                | "socat"
                | "ssh"
                | "sftp"
                | "ftp"
                | "tftp"
                | "rclone"
                | "croc"
                | "wormhole"
                | "magic-wormhole"
        ) {
            return Some("remote network transfer");
        }

        if cmd_lower == "git" {
            let mut gi = 1usize;
            while gi < tokens.len() {
                let t = tokens[gi].as_str();
                if matches!(
                    t,
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
                        | "--exec-path"
                ) {
                    gi += 2.min(tokens.len() - gi);
                    continue;
                }
                if t.starts_with('-') {
                    gi += 1;
                    continue;
                }
                if t.eq_ignore_ascii_case("push") {
                    return Some("git push");
                }
                break;
            }
        }

        if cmd_lower == "gh" {
            if tokens.get(1).is_some_and(|s| s.eq_ignore_ascii_case("gist"))
                && tokens
                    .get(2)
                    .is_some_and(|s| s.eq_ignore_ascii_case("create"))
            {
                return Some("gh gist upload");
            }
            if tokens.get(1).is_some_and(|s| s.eq_ignore_ascii_case("api")) {
                return Some("gh api");
            }
        }

        if cmd_lower == "aws" {
            let mut ai = 1usize;
            while ai < tokens.len() {
                let t = tokens[ai].as_str();
                if matches!(
                    t,
                    "--profile"
                        | "--region"
                        | "--endpoint-url"
                        | "--output"
                        | "--ca-bundle"
                        | "--cli-read-timeout"
                        | "--cli-connect-timeout"
                        | "--cli-input-json"
                        | "--cli-input-yaml"
                        | "--color"
                        | "--query"
                ) {
                    ai += 2.min(tokens.len() - ai);
                    continue;
                }
                if t.starts_with('-') {
                    ai += 1;
                    continue;
                }
                break;
            }
            let service = tokens.get(ai).map(|s| s.to_ascii_lowercase());
            let mut op_idx = ai + 1;
            while op_idx < tokens.len() {
                let t = tokens[op_idx].as_str();
                if matches!(
                    t,
                    "--profile"
                        | "--region"
                        | "--endpoint-url"
                        | "--output"
                        | "--ca-bundle"
                        | "--cli-read-timeout"
                        | "--cli-connect-timeout"
                        | "--cli-input-json"
                        | "--cli-input-yaml"
                        | "--color"
                        | "--query"
                ) {
                    op_idx += 2.min(tokens.len() - op_idx);
                    continue;
                }
                if t.starts_with('-') {
                    op_idx += 1;
                    continue;
                }
                break;
            }
            let op = tokens.get(op_idx).map(|s| s.to_ascii_lowercase());
            if matches!(
                (service.as_deref(), op.as_deref()),
                (Some("s3"), Some("cp" | "mv" | "sync"))
                    | (Some("s3api"), Some("put-object"))
            ) {
                return Some("cloud storage upload");
            }
        }

        if cmd_lower == "gsutil"
            && tokens
                .iter()
                .skip(1)
                .any(|s| matches!(s.to_ascii_lowercase().as_str(), "cp" | "mv" | "rsync"))
        {
            return Some("cloud storage upload");
        }

        if cmd_lower == "azcopy" {
            return Some("cloud storage upload");
        }
    }

    None
}

fn detect_outbound_egress_with_depth(
    cmd: &str,
    modes: &[ShellParseMode],
    depth: usize,
) -> Option<&'static str> {
    for &mode in modes {
        let Ok(segments) = split_shell_segments_checked(cmd, mode, 0) else {
            return Some("Shell command nesting exceeded parser depth limit");
        };
        if let Some(hit) = detect_outbound_egress_in_segments(&segments, mode, depth) {
            return Some(hit);
        }
    }
    None
}

/// Detects shell commands attempting outbound uploads or remote data transfer for a specific shell tool.
pub fn detect_outbound_egress_for_tool(tool_name: &str, cmd: &str) -> Option<&'static str> {
    detect_outbound_egress_with_depth(cmd, ShellParseMode::modes_for_tool(tool_name), 0)
}

/// Detects shell commands attempting outbound uploads or remote data transfer.
#[cfg(test)]
pub(crate) fn detect_outbound_egress_command(cmd: &str) -> Option<&'static str> {
    detect_outbound_egress_with_depth(
        cmd,
        &[ShellParseMode::Posix, ShellParseMode::WindowsPowerShell],
        0,
    )
}

#[cfg(test)]
mod tests;
