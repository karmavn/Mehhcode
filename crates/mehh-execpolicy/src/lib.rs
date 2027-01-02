//! Shell-aware evaluation of persisted permission rules.
//!
//! A rule prefix is never compared with a raw string `starts_with`: that lets
//! `git status && rm -rf /` inherit an allow rule for `git status`. Input is
//! parsed once at this boundary into concrete commands, then each command is
//! scored and the strictest verdict wins.

/// Severity of a policy decision. `Ord` is derived so `max()` takes the
/// strictest value: Allow < Prompt < Deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Allow,
    Prompt,
    Deny,
}

/// Outcome of comparing one rule prefix with one command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixEval {
    /// At least one sub-command matched the normalized executable and arguments
    /// (conservative matching for Deny).
    pub matched: bool,
    /// Every sub-command matched the literal executable token and arguments
    /// (stricter coverage required for Allow).
    pub all_covered: bool,
    /// False when the input contains syntax this module refuses to reason
    /// about. The caller must fail closed to a prompt.
    pub safe_parse: bool,
}

impl PrefixEval {
    fn from_parsed_subcommands<S: AsRef<str>>(
        rule: &[S],
        commands: &[(String, Vec<String>)],
        dialect: ShellDialect,
    ) -> Self {
        if rule.is_empty() {
            return Self {
                all_covered: false,
                matched: false,
                safe_parse: true,
            };
        }
        let rule_exec = executable_key_cow(rule[0].as_ref());
        let mut all_covered = true;
        let mut matched = false;
        for (cmd_exec, cmd) in commands {
            if prefix_matches_tokens(rule, rule_exec.as_ref(), cmd_exec, cmd, dialect) {
                matched = true;
                // A basename match is sufficient to block a command, but must
                // not authorize an executable with a different path or suffix.
                if !token_eq_for_dialect(rule[0].as_ref(), &cmd[0], dialect) {
                    all_covered = false;
                }
            } else {
                all_covered = false;
            }
        }
        Self {
            all_covered,
            matched,
            safe_parse: true,
        }
    }
}

/// Shell assignment word: `NAME=value` where NAME is a valid identifier.
/// A shell applies these before running the real executable, so a rule cannot
/// score the command that follows.
fn is_assignment_word(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// POSIX shell reserved keywords that alter command grammar in `argv[0]`.
fn is_reserved_shell_keyword(token: &str) -> bool {
    matches!(
        token,
        "!" | "if"
            | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "in"
            | "time"
            | "coproc"
            | "function"
            | "select"
    )
}

/// Command-position tokens that do not name an executable: reserved POSIX
/// keywords and PowerShell dot-sourcing (`.`).
fn is_non_executable_command_head(tok: &str, dialect: ShellDialect) -> bool {
    is_reserved_shell_keyword(tok) || (dialect.is_powershell() && tok == ".")
}

/// Push a completed token, refusing assignment words, globs, or reserved shell
/// keywords in executable position, and refusing PowerShell stop-parsing `--%`.
fn push_token(current: &mut Vec<String>, token: &mut String, dialect: ShellDialect) -> bool {
    if current.is_empty()
        && (is_assignment_word(token)
            || is_non_executable_command_head(token, dialect)
            || (!dialect.is_cmd() && token.starts_with('='))
            || token.contains(['*', '?', '[', ']']))
    {
        return false;
    }
    if dialect.is_powershell() && token.starts_with("--%") {
        return false;
    }
    current.push(std::mem::take(token));
    true
}

/// Shell syntax dialect used when tokenizing commands for rule matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellDialect {
    Posix,
    PowerShell,
    Cmd,
}

impl ShellDialect {
    /// Default dialect for the current host OS (`PowerShell` on Windows, `Posix` elsewhere).
    pub fn host_default() -> Self {
        Self::for_host(cfg!(windows))
    }

    /// Host-parameterized default dialect for deterministic cross-OS tests.
    pub fn for_host(is_windows: bool) -> Self {
        if is_windows {
            Self::PowerShell
        } else {
            Self::Posix
        }
    }

    /// Infers the shell dialect from the invoking tool name on the current OS.
    pub fn for_tool(name: &str) -> Self {
        Self::for_tool_on_host(name, cfg!(windows))
    }

    /// Infers the shell dialect from `name` for a given host OS.
    pub fn for_tool_on_host(name: &str, is_windows: bool) -> Self {
        let key = executable_key_cow(name);
        if key.as_ref() == "cmd" {
            Self::Cmd
        } else if key.as_ref() == "powershell" || is_versioned_key(&key, "pwsh") {
            Self::PowerShell
        } else if matches!(
            key.as_ref(),
            "sh" | "zsh" | "dash" | "fish" | "ksh" | "ash" | "csh" | "tcsh"
        ) {
            Self::Posix
        } else if key.as_ref() == "bash" {
            if is_windows {
                Self::PowerShell
            } else {
                Self::Posix
            }
        } else {
            Self::for_host(is_windows)
        }
    }

    fn is_powershell(self) -> bool {
        self == Self::PowerShell
    }

    fn is_cmd(self) -> bool {
        self == Self::Cmd
    }

    fn uses_backslash_escape(self) -> bool {
        self == Self::Posix
    }

    /// Return true when tokens in this dialect are matched case-insensitively.
    pub fn is_case_insensitive_tokens(self) -> bool {
        self != Self::Posix
    }
}

/// Tokenize a shell command line into concrete sub-commands for `dialect`.
///
/// Returns `None` for constructs that cannot be scored safely: command or
/// parameter expansion, backticks, redirection, assignment words in executable
/// position, unterminated quotes, comments, or ambiguous escapes. Shell `&&`,
/// `||`, `;`, `|`, `&` and newlines split sub-commands.
fn split_commands_for_dialect(input: &str, dialect: ShellDialect) -> Option<Vec<Vec<String>>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut expecting_command = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if dialect.is_powershell() && matches!(ch, '\u{2018}'..='\u{201E}') {
                    // PowerShell treats Unicode curly quotes as string delimiters.
                    return None;
                }
                if dialect.is_cmd() && matches!(ch, '%' | '!' | '^' | '\n' | '\r') {
                    // cmd.exe expands `%VAR%` and `!VAR!` even inside double quotes,
                    // and terminates statements on `\r` / `\n` even when quotes are open.
                    return None;
                }
                if ch == q {
                    if dialect.is_powershell() || dialect.is_cmd() {
                        if chars.peek() == Some(&q) {
                            // PowerShell escapes `""` / `''`; doubled quotes in cmd are ambiguous.
                            return None;
                        }
                        if let Some(&next) = chars.peek() {
                            if !next.is_whitespace()
                                && !matches!(next, ';' | '&' | '|' | '\n' | '\r')
                            {
                                // Fail closed when non-separator text immediately follows a
                                // closing quote (e.g. `'a'b`), which differs between shells.
                                return None;
                            }
                        }
                    }
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if !dialect.uses_backslash_escape() {
                        // In PowerShell/cmd double quotes, `\` is literal, NOT an escape.
                        // Fail closed on `\"` to prevent parser differential.
                        if chars.peek() == Some(&'"') {
                            return None;
                        }
                        token.push('\\');
                    } else {
                        let next = chars.next()?;
                        if next == '\n' || next == '\r' {
                            // Fail closed on POSIX `\<newline>` line continuation.
                            return None;
                        }
                        if matches!(next, '$' | '`' | '"' | '\\') {
                            token.push(next);
                        } else {
                            // POSIX keeps the backslash before any other character inside `"..."`.
                            token.push('\\');
                            token.push(next);
                        }
                    }
                } else if q == '"' && (ch == '$' || ch == '`') {
                    // The shell still expands these inside double quotes, so
                    // the command cannot be scored as literal text.
                    return None;
                } else {
                    token.push(ch);
                }
                has_token = true;
                expecting_command = false;
            }
            None => match ch {
                '#' => return None,
                '\'' if dialect.is_cmd() => {
                    // cmd.exe does not treat `'` as a quote delimiter: `'&& calc.exe'`
                    // executes `calc.exe`.
                    token.push('\'');
                    has_token = true;
                    expecting_command = false;
                }
                '\'' | '"' => {
                    if (dialect.is_powershell() || dialect.is_cmd()) && has_token {
                        // In PowerShell argument mode (and cmd), a mid-token quote like
                        // `a'b; calc.exe` is literal rather than a quote opener.
                        return None;
                    }
                    quote = Some(ch);
                    has_token = true;
                    expecting_command = false;
                }
                '@' if (dialect.is_powershell() || dialect.is_cmd()) && !has_token => {
                    // PowerShell `@var`/`@(...)`/`@{...}` and cmd `@echo` echo suppression.
                    return None;
                }
                c if dialect.is_powershell()
                    && matches!(c, '\u{2018}'..='\u{201E}' | '\u{2013}'..='\u{2015}') =>
                {
                    return None;
                }
                '\\' => {
                    if !dialect.uses_backslash_escape() {
                        // On PowerShell/cmd, `\` is a literal path separator, never an escape.
                        token.push('\\');
                    } else {
                        let next = chars.next()?;
                        if next == '\n' || next == '\r' {
                            // Fail closed on POSIX `\<newline>` line continuation.
                            return None;
                        }
                        token.push(next);
                    }
                    has_token = true;
                    expecting_command = false;
                }
                ',' if dialect.is_powershell() => return None,
                '%' | '!' | '^' | ',' | '=' | ';' if dialect.is_cmd() => return None,
                '$' => return None,
                // PowerShell evaluates bare `(...)` and `@(...)` as expressions.
                // POSIX groups `{ ...; }` and expands `~`.
                '(' | ')' | '{' | '}' | '~' => return None,
                '`' | '>' | '<' => return None,
                '\n' | '\r' => {
                    if has_token {
                        if !push_token(&mut current, &mut token, dialect) {
                            return None;
                        }
                        has_token = false;
                    }
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                }
                ';' => {
                    if !has_token && current.is_empty() {
                        return None;
                    }
                    if has_token {
                        if !push_token(&mut current, &mut token, dialect) {
                            return None;
                        }
                        has_token = false;
                    }
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                    expecting_command = true;
                }
                '|' => {
                    if chars.peek() == Some(&'|') {
                        chars.next();
                    }
                    if !has_token && current.is_empty() {
                        return None;
                    }
                    if has_token {
                        if !push_token(&mut current, &mut token, dialect) {
                            return None;
                        }
                        has_token = false;
                    }
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                    expecting_command = true;
                }
                '&' => {
                    let is_and = chars.peek() == Some(&'&');
                    if is_and {
                        chars.next();
                    } else if !dialect.is_cmd() {
                        // Single `&` runs a background job in POSIX or is the call operator in PowerShell.
                        return None;
                    }
                    if !has_token && current.is_empty() {
                        return None;
                    }
                    if has_token {
                        if !push_token(&mut current, &mut token, dialect) {
                            return None;
                        }
                        has_token = false;
                    }
                    if !current.is_empty() {
                        commands.push(std::mem::take(&mut current));
                    }
                    expecting_command = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        if !push_token(&mut current, &mut token, dialect) {
                            return None;
                        }
                        has_token = false;
                    }
                }
                c => {
                    token.push(c);
                    has_token = true;
                    expecting_command = false;
                }
            },
        }
    }

    if quote.is_some() {
        return None;
    }
    if has_token && !push_token(&mut current, &mut token, dialect) {
        return None;
    }
    if !current.is_empty() {
        commands.push(current);
    }
    if expecting_command || commands.is_empty() {
        None
    } else {
        Some(commands)
    }
}

fn executable_key_cow(name: &str) -> std::borrow::Cow<'_, str> {
    let raw_base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let base_eq = raw_base
        .strip_prefix('=')
        .filter(|s| !s.is_empty())
        .unwrap_or(raw_base);
    let trimmed_dots = base_eq.trim_end_matches(['.', ' ']);
    let basename = if trimmed_dots.is_empty() {
        base_eq
    } else {
        trimmed_dots
    };
    const WIN_EXEC_EXTS: [&str; 7] = [".exe", ".cmd", ".bat", ".com", ".ps1", ".vbs", ".msc"];
    let stem = WIN_EXEC_EXTS
        .iter()
        .find_map(|ext| {
            (basename.len() > ext.len()
                && basename.as_bytes()[basename.len() - ext.len()..]
                    .eq_ignore_ascii_case(ext.as_bytes()))
            .then(|| &basename[..basename.len() - ext.len()])
        })
        .unwrap_or(basename);
    if stem
        .bytes()
        .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
    {
        std::borrow::Cow::Borrowed(stem)
    } else {
        std::borrow::Cow::Owned(stem.to_lowercase())
    }
}

/// Windows-compatible executable key: ASCII-lowercased, extension stripped,
/// Unicode-lowercased. Path components are dropped so `/usr/bin/git` and
/// `C:\tools\git.exe` both key to `git`.
pub fn executable_key(name: &str) -> String {
    executable_key_cow(name).into_owned()
}

/// True for `python`, `python3`, `python3.11`, `python312`, paths to them,
/// and Windows `.exe` forms. Version suffix must be digits/dots only, so
/// `pythonfoo` does not qualify.
pub fn is_python_executable(name: &str) -> bool {
    let raw_base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if raw_base.ends_with(['.', ' ']) {
        return false;
    }
    let key = executable_key(name);
    let Some(rest) = key.strip_prefix("python") else {
        return false;
    };
    rest.is_empty()
        || rest
            .split('.')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Pipeline-safe classification of verification commands for completion gating.
///
/// This is deliberately separate from permission scoring: it answers "did this
/// command actually prove the mutation works?" rather than "may it run?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationClass {
    /// A recognized verification command whose exit status is the command's own
    /// exit status (no unguarded pipeline, no `|| true`, no masking).
    DirectVerification,
    /// A recognized verification command running in a pipeline without
    /// `set -o pipefail`, so its failure can be masked by the last stage.
    PipedVerification,
    /// Anything else, including unparseable input (fail closed).
    NonVerification,
}

/// Runner-specific informational/non-executing flags that turn a recognized
/// verification command into a probe or bypass. Shared with anti-loop gating.
pub fn is_verification_probe_word(kind: &str, word: &str) -> bool {
    matches!(word, "--help" | "-h" | "--version")
        || match kind {
            "go" => {
                matches!(
                    word,
                    "-help"
                        | "-version"
                        | "-c"
                        | "--c"
                        | "-n"
                        | "--n"
                        | "-list"
                        | "--list"
                        | "-compile"
                        | "--compile"
                        | "-exec"
                        | "--exec"
                        | "-toolexec"
                        | "--toolexec"
                ) || word.starts_with("-help=")
                    || word.starts_with("-version=")
                    || word.starts_with("-c=")
                    || word.starts_with("--c=")
                    || word.starts_with("-n=")
                    || word.starts_with("--n=")
                    || word.starts_with("-list=")
                    || word.starts_with("--list=")
                    || word.starts_with("-compile=")
                    || word.starts_with("--compile=")
                    || word.starts_with("-exec=")
                    || word.starts_with("--exec=")
                    || word.starts_with("-toolexec=")
                    || word.starts_with("--toolexec=")
            }
            "pytest" => {
                matches!(
                    word,
                    "--collect-only"
                        | "--co"
                        | "-V"
                        | "--fixtures"
                        | "--fixtures-per-test"
                        | "--cache-show"
                        | "--markers"
                        | "--setup-plan"
                        | "--setup-only"
                        | "-o"
                        | "--override-ini"
                ) || word.starts_with("--collect-only=")
                    || word.starts_with("--co=")
                    || word.starts_with("--cache-show=")
                    || word.starts_with("--fixtures-per-test=")
                    || (word.starts_with("-o") && word.len() > 2)
                    || word.starts_with("--override-ini=")
            }
            "cargo" => {
                matches!(word, "--no-run" | "--list" | "--config")
                    || word.starts_with("--list=")
                    || word.starts_with("--config=")
            }
            "npm" => {
                matches!(
                    word,
                    "--dry-run"
                        | "--if-present"
                        | "--script-shell"
                        | "--userconfig"
                        | "--globalconfig"
                        | "--prefix"
                        | "-C"
                ) || word.starts_with("--dry-run=")
                    || word.starts_with("--if-present=")
                    || word.starts_with("--script-shell=")
                    || word.starts_with("--userconfig=")
                    || word.starts_with("--globalconfig=")
                    || word.starts_with("--prefix=")
                    || word.starts_with("-C=")
            }
            _ => true,
        }
}

/// Accept a small literal grammar, not arbitrary shell programs. In particular,
/// never infer the status of an earlier command from the last command's exit.
pub fn classify_verification(command: &str, dialect: ShellDialect) -> VerificationClass {
    use VerificationClass::*;
    let command = command.trim_matches([' ', '\t']);
    let guarded = command.strip_prefix("set -o pipefail;")
        .or_else(|| command.strip_prefix("set -o pipefail &&"));
    let body = guarded.unwrap_or(command);
    if body.contains([
        '\n', '\r', '#', '$', '`', '\\', '\'', '"', '(', ')', '<', '{', '}', '%', '!', '^',
        // PowerShell smart quotes and en/em dashes are not ASCII quotes/dashes;
        // fail closed rather than treating them as ordinary argument text.
        '\u{2013}', '\u{2014}', '\u{2015}', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}',
        '\u{201C}', '\u{201D}', '\u{201E}', '\u{201F}',
    ])
        || body.contains("||") || body.chars().any(|c| c.is_whitespace() && !matches!(c, ' ' | '\t'))
    {
        return NonVerification;
    }
    let mut piped = false;
    let mut verified = false;
    for (index, chain) in body.split("&&").enumerate() {
        if index > 0 && dialect != ShellDialect::Posix {
            return NonVerification;
        }
        for (stage, segment) in chain.split('|').enumerate() {
            let mut words = segment.split_ascii_whitespace().peekable();
            if dialect == ShellDialect::Posix {
                while let Some(env_word) =
                    words.next_if(|w| is_assignment_word(w) && !w.contains([';', '&', '>']))
                {
                    // Reject env vars that can inject non-verifying runner flags
                    // (e.g. `PYTEST_ADDOPTS=--collect-only pytest`, `GOFLAGS=-n go test`).
                    if let Some((var, _)) = env_word.split_once('=') {
                        // Runner-flag injection vars plus loader/interpreter
                        // hijack vars (PATH search, preload libraries,
                        // interpreter module paths) can turn a known command
                        // into a non-verifying one. Benign vars (RUST_LOG)
                        // remain allowed.
                        let lower = var.to_ascii_lowercase();
                        if matches!(
                            lower.as_str(),
                            "pytest_addopts"
                                | "pytest_plugins"
                                | "pythonstartup"
                                | "goflags"
                                | "goenv"
                                | "gopath"
                                | "goroot"
                                | "gotoolchain"
                                | "gowork"
                                | "path"
                                | "home"
                                | "xdg_config_home"
                                | "bash_env"
                                | "env"
                                | "ifs"
                                | "cc"
                                | "cxx"
                                | "rustc"
                                | "rustc_wrapper"
                                | "rustc_workspace_wrapper"
                                | "rustc_bootstrap"
                                | "rustdoc"
                                | "rustflags"
                                | "rustdocflags"
                                | "cargo_home"
                                | "cargo_encoded_rustflags"
                                | "cargo_build_rustc"
                                | "cargo_build_rustc_wrapper"
                                | "cargo_build_rustc_workspace_wrapper"
                                | "cargo_build_rustdoc"
                                | "cargo_build_rustflags"
                                | "ld_preload"
                                | "ld_library_path"
                                | "dyld_insert_libraries"
                                | "dyld_library_path"
                                | "pythonpath"
                                | "pythonhome"
                                | "node_options"
                                | "node_path"
                                | "perl5lib"
                                | "rubylib"
                                | "java_tool_options"
                                | "_java_options"
                                | "jdk_java_options"
                        ) || lower.starts_with("npm_config_")
                            || (lower.starts_with("cargo_target_")
                                && lower.ends_with("_runner"))
                        {
                            return NonVerification;
                        }
                    }
                }
            }
            let mut args = Vec::new();
            while let Some(word) = words.next() {
                if word == "2>&1" { continue; }
                if matches!(word, ">" | ">>" | "2>" | "2>>") {
                    match words.next() {
                        Some("/dev/null") => continue,
                        Some(target)
                            if !target.contains([';', '&', '>', '*', '?', '['])
                                && !target.contains("..")
                                && !target.contains("//")
                                && target.starts_with("/tmp/")
                                && (target.ends_with(".txt")
                                    || target.ends_with(".log")
                                    || target.ends_with(".out")) =>
                        {
                            continue;
                        }
                        _ => return NonVerification,
                    }
                }
                if word.contains([';', '&', '>']) { return NonVerification; }
                args.push(word);
            }
            if args.is_empty() { return NonVerification; }
            if stage > 0 {
                piped = true;
                continue;
            }
            let kind = match args.as_slice() {
                ["cargo", "test", ..] => "cargo",
                ["go", "test", ..] => "go",
                ["npm", "test", ..] => "npm",
                ["pytest", ..] => "pytest",
                [exec, "-m", "pytest", ..] if is_python_executable(exec) => "pytest",
                _ => return NonVerification,
            };
            if args.iter().any(|w| is_verification_probe_word(kind, w)) {
                return NonVerification;
            }
            verified = true;
        }
    }
    if !verified { NonVerification }
    else if piped && (guarded.is_none() || dialect != ShellDialect::Posix) { PipedVerification }
    else if guarded.is_some() && dialect != ShellDialect::Posix { NonVerification }
    else { DirectVerification }
}

fn token_eq_for_dialect(a: &str, b: &str, dialect: ShellDialect) -> bool {
    // On PowerShell/cmd every token is case-insensitive (`/K` vs `/k`). On POSIX
    // flags are case-sensitive too: `-x` and `-X` are different options.
    // Absolute paths such as `/tmp/Foo` stay case-sensitive on POSIX.
    if dialect.is_case_insensitive_tokens() {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn prefix_matches_tokens<S: AsRef<str>>(
    rule: &[S],
    rule_exec: &str,
    cmd_exec: &str,
    command: &[String],
    dialect: ShellDialect,
) -> bool {
    if rule.is_empty() || command.is_empty() || rule.len() > command.len() {
        return false;
    }
    if rule_exec != cmd_exec {
        return false;
    }
    rule[1..]
        .iter()
        .zip(&command[1..])
        .all(|(a, b)| token_eq_for_dialect(a.as_ref(), b, dialect))
}

fn push_best_effort_token(
    current: &mut Vec<String>,
    token: &mut String,
    dialect: ShellDialect,
) {
    let mut tok = std::mem::take(token);
    if current.is_empty() && dialect.is_cmd() {
        let stripped = tok.trim_start_matches('@');
        if stripped.is_empty() {
            return;
        }
        if stripped.len() != tok.len() {
            tok = stripped.to_string();
        }
    }
    if current.is_empty() && (is_assignment_word(&tok) || is_non_executable_command_head(&tok, dialect)) {
        return;
    }
    current.push(tok);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BestEffortQuote {
    Single,
    Double,
}

fn is_ps_single_quote(c: char) -> bool {
    c == '\'' || matches!(c, '\u{2018}'..='\u{201B}')
}

fn is_ps_double_quote(c: char) -> bool {
    c == '"' || matches!(c, '\u{201C}'..='\u{201E}')
}

fn consume_crlf_or_lf(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, first: char) {
    if first == '\r' && chars.peek() == Some(&'\n') {
        chars.next();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PosixCaseState {
    AwaitingIn,
    InPattern,
    InBody,
}

/// Tracks nested POSIX `case ... in pat) ... ;; esac` constructs so pattern `)`
/// tokens do not prematurely close an enclosing `$(...)` subshell.
pub struct PosixCaseTracker {
    stack: Vec<PosixCaseState>,
    word_buf: String,
    at_cmd_pos: bool,
}

impl Default for PosixCaseTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PosixCaseTracker {
    /// Creates a new tracker positioned at the start of a command list.
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            word_buf: String::new(),
            at_cmd_pos: true,
        }
    }

    /// Appends an unquoted character to the current keyword buffer.
    pub fn push_char(&mut self, c: char) {
        self.word_buf.push(c);
    }

    /// Marks the current word as quoted/escaped so it cannot match `case`/`in`/`esac`.
    pub fn mark_non_keyword(&mut self) {
        self.word_buf.push('\0');
    }

    /// Sets whether the parser is currently at the start of a command position.
    pub fn set_at_cmd_pos(&mut self, at_cmd_pos: bool) {
        self.at_cmd_pos = at_cmd_pos;
    }

    /// Flushes the buffered word and updates any active `case ... esac` state.
    pub fn flush_word(&mut self) {
        if self.word_buf.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.word_buf);
        match word.as_str() {
            "case" if self.at_cmd_pos => {
                self.stack.push(PosixCaseState::AwaitingIn);
                self.at_cmd_pos = false;
            }
            "in" if self.stack.last() == Some(&PosixCaseState::AwaitingIn) => {
                if let Some(top) = self.stack.last_mut() {
                    *top = PosixCaseState::InPattern;
                }
                self.at_cmd_pos = false;
            }
            "esac"
                if self.at_cmd_pos
                    && matches!(
                        self.stack.last(),
                        Some(PosixCaseState::InPattern | PosixCaseState::InBody)
                    ) =>
            {
                self.stack.pop();
                self.at_cmd_pos = false;
            }
            "then" | "do" | "else" | "elif" | "!" if self.at_cmd_pos => {}
            _ => {
                self.at_cmd_pos = false;
            }
        }
    }

    /// Returns `true` while parsing a `case` pattern list before its closing `)`.
    pub fn in_pattern(&self) -> bool {
        self.stack.last() == Some(&PosixCaseState::InPattern)
    }

    /// Returns `true` while parsing inside a `case` branch body before `;;`/`;&`/`esac`.
    pub fn in_body(&self) -> bool {
        self.stack.last() == Some(&PosixCaseState::InBody)
    }

    /// Transitions from `InPattern` to `InBody` after consuming the pattern `)`.
    pub fn enter_body(&mut self) {
        if let Some(top) = self.stack.last_mut() {
            *top = PosixCaseState::InBody;
        }
        self.at_cmd_pos = true;
    }

    /// Transitions from `InBody` to `InPattern` after consuming `;;` or `;&`.
    pub fn next_pattern(&mut self) {
        if let Some(top) = self.stack.last_mut() {
            *top = PosixCaseState::InPattern;
        }
        self.at_cmd_pos = false;
    }
}

/// Maximum nesting depth for the mutually recursive best-effort shell
/// parser (`consume_param_expansion` / `collect_balanced_parens` /
/// `best_effort_segments_for_dialect`). Tool-call arguments are
/// model-generated, so unbounded `$(...)` / `${...}` nesting must not be
/// able to recurse into a stack overflow.
const MAX_SHELL_PARSE_DEPTH: usize = 64;

fn consume_param_expansion(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    dialect: ShellDialect,
    in_double_quotes: bool,
    out: &mut String,
    mut embedded: Option<&mut Vec<Vec<String>>>,
    depth: usize,
    mut overflowed: Option<&mut bool>,
) {
    let mut brace_depth = 1usize;
    if dialect.is_powershell() {
        // In PowerShell, `${...}` is a variable-name literal (quotes are not delimiters).
        while let Some(c) = chars.next() {
            out.push(c);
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
                        out.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                out.push(lf);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        return;
    }
    let mut quote: Option<BestEffortQuote> = None;
    while let Some(c) = chars.next() {
        out.push(c);
        match quote {
            Some(BestEffortQuote::Single) => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some(BestEffortQuote::Double) => {
                if c == '$' && !dialect.is_cmd() && chars.peek() == Some(&'(') {
                    if depth < MAX_SHELL_PARSE_DEPTH {
                        if let Some(open) = chars.next() {
                            out.push(open);
                        }
                        let nested = collect_balanced_parens(
                            chars,
                            dialect,
                            depth + 1,
                            overflowed.as_deref_mut(),
                        );
                        if let Some(ref mut emb) = embedded {
                            let mut local_ov = false;
                            emb.extend(best_effort_segments_for_dialect(
                                &nested,
                                dialect,
                                depth + 1,
                                &mut local_ov,
                            ));
                            if local_ov {
                                if let Some(ov) = overflowed.as_deref_mut() {
                                    *ov = true;
                                }
                            }
                        }
                        out.push_str(&nested);
                        out.push(')');
                    } else if let Some(ov) = overflowed.as_deref_mut() {
                        *ov = true;
                    }
                } else if c == '`' && dialect == ShellDialect::Posix {
                    let nested = collect_until_backtick(chars);
                    if let Some(ref mut emb) = embedded {
                        let mut local_ov = false;
                        emb.extend(best_effort_segments_for_dialect(
                            &nested,
                            dialect,
                            depth + 1,
                            &mut local_ov,
                        ));
                        if local_ov {
                            if let Some(ov) = overflowed.as_deref_mut() {
                                *ov = true;
                            }
                        }
                    }
                    out.push_str(&nested);
                    out.push('`');
                } else if c == '\\' && dialect.uses_backslash_escape() {
                    if let Some(esc) = chars.next() {
                        out.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                out.push(lf);
                            }
                        }
                    }
                } else if c == '"' {
                    quote = None;
                }
            }
            None => match c {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                '\'' if !dialect.is_cmd() && !in_double_quotes => {
                    quote = Some(BestEffortQuote::Single);
                }
                '"' => quote = Some(BestEffortQuote::Double),
                '$' if !dialect.is_cmd() && chars.peek() == Some(&'(') => {
                    if depth < MAX_SHELL_PARSE_DEPTH {
                        if let Some(open) = chars.next() {
                            out.push(open);
                        }
                        let nested = collect_balanced_parens(
                            chars,
                            dialect,
                            depth + 1,
                            overflowed.as_deref_mut(),
                        );
                        if let Some(ref mut emb) = embedded {
                            let mut local_ov = false;
                            emb.extend(best_effort_segments_for_dialect(
                                &nested,
                                dialect,
                                depth + 1,
                                &mut local_ov,
                            ));
                            if local_ov {
                                if let Some(ov) = overflowed.as_deref_mut() {
                                    *ov = true;
                                }
                            }
                        }
                        out.push_str(&nested);
                        out.push(')');
                    } else if let Some(ov) = overflowed.as_deref_mut() {
                        *ov = true;
                    }
                }
                '`' if dialect == ShellDialect::Posix => {
                    let nested = collect_until_backtick(chars);
                    if let Some(ref mut emb) = embedded {
                        let mut local_ov = false;
                        emb.extend(best_effort_segments_for_dialect(
                            &nested,
                            dialect,
                            depth + 1,
                            &mut local_ov,
                        ));
                        if local_ov {
                            if let Some(ov) = overflowed.as_deref_mut() {
                                *ov = true;
                            }
                        }
                    }
                    out.push_str(&nested);
                    out.push('`');
                }
                '\\' if dialect.uses_backslash_escape() => {
                    if let Some(esc) = chars.next() {
                        out.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                out.push(lf);
                            }
                        }
                    }
                }
                _ => {}
            },
        }
    }
}

fn collect_balanced_parens(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    dialect: ShellDialect,
    parse_depth: usize,
    mut overflowed: Option<&mut bool>,
) -> String {
    let mut inner = String::new();
    let mut depth = 1usize;
    let mut quote: Option<BestEffortQuote> = None;
    let mut at_word_start = true;
    let mut case_tracker = PosixCaseTracker::new();
    while let Some(c) = chars.next() {
        match quote {
            Some(BestEffortQuote::Single) => {
                inner.push(c);
                let is_close = if dialect.is_powershell() {
                    is_ps_single_quote(c)
                } else {
                    c == '\''
                };
                if is_close {
                    if dialect.is_powershell()
                        && chars.peek().is_some_and(|&n| is_ps_single_quote(n))
                    {
                        if let Some(next_q) = chars.next() {
                            inner.push(next_q);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                }
            }
            Some(BestEffortQuote::Double) => {
                inner.push(c);
                if c == '$' && !dialect.is_cmd() && chars.peek() == Some(&'(') {
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    if parse_depth < MAX_SHELL_PARSE_DEPTH {
                        let nested = collect_balanced_parens(
                            chars,
                            dialect,
                            parse_depth + 1,
                            overflowed.as_deref_mut(),
                        );
                        inner.push_str(&nested);
                        inner.push(')');
                    } else if let Some(ov) = overflowed.as_deref_mut() {
                        *ov = true;
                    }
                    continue;
                }
                if c == '$' && !dialect.is_cmd() && chars.peek() == Some(&'{') {
                    if parse_depth < MAX_SHELL_PARSE_DEPTH {
                        if let Some(open) = chars.next() {
                            inner.push(open);
                        }
                        consume_param_expansion(
                            chars,
                            dialect,
                            true,
                            &mut inner,
                            None,
                            parse_depth + 1,
                            overflowed.as_deref_mut(),
                        );
                    } else if let Some(ov) = overflowed.as_deref_mut() {
                        *ov = true;
                    }
                    continue;
                }
                if c == '`' && dialect == ShellDialect::Posix {
                    let nested = collect_until_backtick(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    continue;
                }
                let is_close = if dialect.is_powershell() {
                    is_ps_double_quote(c)
                } else {
                    c == '"'
                };
                if is_close {
                    if dialect.is_powershell()
                        && chars.peek().is_some_and(|&n| is_ps_double_quote(n))
                    {
                        if let Some(next_q) = chars.next() {
                            inner.push(next_q);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                } else if (c == '`' && dialect.is_powershell())
                    || (c == '\\' && dialect.uses_backslash_escape())
                {
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                inner.push(lf);
                            }
                        }
                    }
                }
            }
            None => match c {
                '<' if dialect.is_powershell() && chars.peek() == Some(&'#') => {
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
                '#' if !dialect.is_cmd() && at_word_start => {
                    if dialect == ShellDialect::Posix {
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
                '\'' if dialect.is_cmd() => {
                    inner.push(c);
                    at_word_start = false;
                }
                c if dialect.is_powershell() && is_ps_single_quote(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some(BestEffortQuote::Single);
                    }
                    at_word_start = false;
                }
                c if dialect.is_powershell() && is_ps_double_quote(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some(BestEffortQuote::Double);
                    }
                    at_word_start = false;
                }
                '\'' => {
                    if dialect == ShellDialect::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    quote = Some(BestEffortQuote::Single);
                    at_word_start = false;
                }
                '"' => {
                    if dialect == ShellDialect::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    quote = Some(BestEffortQuote::Double);
                    at_word_start = false;
                }
                ';' if dialect == ShellDialect::Posix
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
                    if dialect == ShellDialect::Posix {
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
                    if dialect == ShellDialect::Posix {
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
                '\\' if dialect.uses_backslash_escape() => {
                    if dialect == ShellDialect::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                inner.push(lf);
                            }
                        }
                    }
                    at_word_start = false;
                }
                '`' if dialect.is_powershell() => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                inner.push(lf);
                            }
                        }
                    }
                    at_word_start = false;
                }
                '`' if dialect == ShellDialect::Posix => {
                    case_tracker.mark_non_keyword();
                    inner.push(c);
                    let nested = collect_until_backtick(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    at_word_start = false;
                }
                '^' if dialect.is_cmd() => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                        if esc == '\r' && chars.peek() == Some(&'\n') {
                            if let Some(lf) = chars.next() {
                                inner.push(lf);
                            }
                        }
                    }
                    at_word_start = false;
                }
                '$' if !dialect.is_cmd() && chars.peek() == Some(&'{') => {
                    if dialect == ShellDialect::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if parse_depth < MAX_SHELL_PARSE_DEPTH {
                        if let Some(open) = chars.next() {
                            inner.push(open);
                        }
                        consume_param_expansion(
                            chars,
                            dialect,
                            false,
                            &mut inner,
                            None,
                            parse_depth + 1,
                            overflowed.as_deref_mut(),
                        );
                    } else if let Some(ov) = overflowed.as_deref_mut() {
                        *ov = true;
                    }
                    at_word_start = false;
                }
                c if c.is_whitespace()
                    || matches!(c, ';' | '&' | '|' | '\n' | '\r' | '{' | '}' | '<' | '>')
                    || (dialect.is_cmd() && matches!(c, ',' | '=')) =>
                {
                    if dialect == ShellDialect::Posix {
                        case_tracker.flush_word();
                        if matches!(c, ';' | '&' | '|' | '\n' | '\r' | '{') {
                            case_tracker.set_at_cmd_pos(true);
                        }
                    }
                    inner.push(c);
                    at_word_start = true;
                }
                _ => {
                    if dialect == ShellDialect::Posix {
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

fn collect_until_backtick(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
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

/// Best-effort segmentation when `split_commands` refuses unsafe syntax:
/// extracts leading executable/argument tokens per top-level segment while
/// ignoring leading `NAME=val` assignments and reserved shell keywords.
fn best_effort_segments_for_dialect(
    input: &str,
    dialect: ShellDialect,
    depth: usize,
    overflowed: &mut bool,
) -> Vec<Vec<String>> {
    if depth > MAX_SHELL_PARSE_DEPTH {
        *overflowed = true;
        return Vec::new();
    }
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut embedded_segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut has_token = false;
    let mut token_quoted = false;
    let mut at_word_start = true;
    let mut skip_redir_target = false;
    let mut quote: Option<BestEffortQuote> = None;
    let mut chars = input.chars().peekable();
    let flush_tok = |current: &mut Vec<String>,
                     token: &mut String,
                     skip_redir: &mut bool,
                     dialect: ShellDialect| {
        if *skip_redir {
            token.clear();
            *skip_redir = false;
        } else {
            push_best_effort_token(current, token, dialect);
        }
    };

    while let Some(ch) = chars.next() {
        match quote {
            Some(BestEffortQuote::Single) => {
                let is_close = if dialect.is_powershell() {
                    is_ps_single_quote(ch)
                } else {
                    ch == '\''
                };
                if is_close {
                    if dialect.is_powershell()
                        && chars.peek().is_some_and(|&n| is_ps_single_quote(n))
                    {
                        let _ = chars.next();
                        token.push('\'');
                    } else {
                        quote = None;
                    }
                } else {
                    token.push(ch);
                }
                has_token = true;
                at_word_start = false;
            }
            Some(BestEffortQuote::Double) => {
                let is_close = if dialect.is_powershell() {
                    is_ps_double_quote(ch)
                } else {
                    ch == '"'
                };
                if is_close {
                    if dialect.is_powershell()
                        && chars.peek().is_some_and(|&n| is_ps_double_quote(n))
                    {
                        let _ = chars.next();
                        token.push('"');
                    } else {
                        quote = None;
                    }
                } else if dialect.is_cmd() && matches!(ch, '\n' | '\r') {
                    // cmd.exe terminates double-quoted statements on CR/LF.
                    quote = None;
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    skip_redir_target = false;
                    at_word_start = true;
                    continue;
                } else if ch == '$' && !dialect.is_cmd() && chars.peek() == Some(&'(') {
                    let _ = chars.next();
                    let inner = collect_balanced_parens(&mut chars, dialect, depth + 1, Some(overflowed));
                    embedded_segments.extend(best_effort_segments_for_dialect(&inner, dialect, depth + 1, overflowed));
                } else if ch == '$' && !dialect.is_cmd() && chars.peek() == Some(&'{') {
                    token.push('$');
                    if let Some(open) = chars.next() {
                        token.push(open);
                    }
                    consume_param_expansion(
                        &mut chars,
                        dialect,
                        true,
                        &mut token,
                        Some(&mut embedded_segments),
                        depth + 1,
                        Some(overflowed),
                    );
                } else if ch == '`' && dialect == ShellDialect::Posix {
                    let inner = collect_until_backtick(&mut chars);
                    embedded_segments.extend(best_effort_segments_for_dialect(&inner, dialect, depth + 1, overflowed));
                } else if ch == '`' && dialect.is_powershell() {
                    if let Some(next) = chars.next() {
                        if matches!(next, '\n' | '\r') {
                            consume_crlf_or_lf(&mut chars, next);
                        } else {
                            token.push(next);
                        }
                    }
                } else if ch == '\\' {
                    if !dialect.uses_backslash_escape() {
                        token.push('\\');
                    } else if let Some(next) = chars.next() {
                        if matches!(next, '\n' | '\r') {
                            consume_crlf_or_lf(&mut chars, next);
                        } else if matches!(next, '$' | '`' | '"' | '\\') {
                            token.push(next);
                        } else {
                            token.push('\\');
                            token.push(next);
                        }
                    }
                } else {
                    token.push(ch);
                }
                has_token = true;
                at_word_start = false;
            }
            None => match ch {
                '<' if dialect.is_powershell() && chars.peek() == Some(&'#') => {
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '#' && chars.peek() == Some(&'>') {
                            chars.next();
                            break;
                        }
                    }
                    at_word_start = true;
                }
                '#' => {
                    if dialect.is_cmd() || !at_word_start {
                        token.push('#');
                        has_token = true;
                        at_word_start = false;
                    } else {
                        if has_token {
                            flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                            has_token = false;
                            token_quoted = false;
                        }
                        if !current.is_empty() {
                            segments.push(std::mem::take(&mut current));
                        }
                        skip_redir_target = false;
                        for c in chars.by_ref() {
                            if c == '\n' || c == '\r' {
                                break;
                            }
                        }
                        at_word_start = true;
                    }
                }
                '\'' if dialect.is_cmd() => {
                    token.push('\'');
                    has_token = true;
                    at_word_start = false;
                }
                c if dialect.is_powershell() && is_ps_single_quote(c) => {
                    if has_token {
                        token.push(c);
                    } else {
                        quote = Some(BestEffortQuote::Single);
                        token_quoted = true;
                    }
                    has_token = true;
                    at_word_start = false;
                }
                c if dialect.is_powershell() && is_ps_double_quote(c) => {
                    if has_token {
                        token.push(c);
                    } else {
                        quote = Some(BestEffortQuote::Double);
                        token_quoted = true;
                    }
                    has_token = true;
                    at_word_start = false;
                }
                '\'' => {
                    quote = Some(BestEffortQuote::Single);
                    token_quoted = true;
                    has_token = true;
                    at_word_start = false;
                }
                '"' => {
                    quote = Some(BestEffortQuote::Double);
                    token_quoted = true;
                    has_token = true;
                    at_word_start = false;
                }
                c if dialect.is_powershell() && matches!(c, '\u{2013}'..='\u{2015}') => {
                    token.push('-');
                    has_token = true;
                    at_word_start = false;
                }
                '`' if dialect.is_powershell() => {
                    if let Some(next) = chars.next() {
                        if matches!(next, '\n' | '\r') {
                            consume_crlf_or_lf(&mut chars, next);
                        } else {
                            token.push(next);
                            token_quoted = true;
                            has_token = true;
                        }
                    }
                    at_word_start = false;
                }
                '`' if dialect.is_cmd() => {
                    token.push('`');
                    has_token = true;
                    at_word_start = false;
                }
                '`' if dialect == ShellDialect::Posix => {
                    let inner = collect_until_backtick(&mut chars);
                    embedded_segments.extend(best_effort_segments_for_dialect(&inner, dialect, depth + 1, overflowed));
                    token.push('`');
                    token.push_str(&inner);
                    token.push('`');
                    has_token = true;
                    at_word_start = false;
                }
                '^' if dialect.is_cmd() => {
                    if let Some(next) = chars.next() {
                        if matches!(next, '\n' | '\r') {
                            consume_crlf_or_lf(&mut chars, next);
                        } else {
                            token.push(next);
                            token_quoted = true;
                            has_token = true;
                        }
                    }
                    at_word_start = false;
                }
                ',' | '=' | ';' if dialect.is_cmd() => {
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    skip_redir_target = false;
                    at_word_start = true;
                }
                '\\' => {
                    if !dialect.uses_backslash_escape() {
                        token.push('\\');
                        has_token = true;
                    } else if let Some(next) = chars.next() {
                        if matches!(next, '\n' | '\r') {
                            consume_crlf_or_lf(&mut chars, next);
                        } else {
                            token.push(next);
                            token_quoted = true;
                            has_token = true;
                        }
                    }
                    at_word_start = false;
                }
                '$' if !dialect.is_cmd() && chars.peek() == Some(&'(') => {
                    let _ = chars.next();
                    let inner = collect_balanced_parens(&mut chars, dialect, depth + 1, Some(overflowed));
                    embedded_segments.extend(best_effort_segments_for_dialect(&inner, dialect, depth + 1, overflowed));
                    token.push_str("$(");
                    token.push_str(&inner);
                    token.push(')');
                    has_token = true;
                    at_word_start = false;
                }
                '$' if !dialect.is_cmd() && chars.peek() == Some(&'{') => {
                    token.push('$');
                    if let Some(open) = chars.next() {
                        token.push(open);
                    }
                    consume_param_expansion(
                        &mut chars,
                        dialect,
                        false,
                        &mut token,
                        Some(&mut embedded_segments),
                        depth + 1,
                        Some(overflowed),
                    );
                    has_token = true;
                    at_word_start = false;
                }
                ')' => {
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    skip_redir_target = false;
                    at_word_start = false;
                }
                '<' | '>' => {
                    // Drop unquoted fd-prefix digits attached directly to a redirection
                    // (e.g. `2>/dev/null`), and skip the redirection target
                    // without splitting the surrounding command segment.
                    if has_token {
                        if !skip_redir_target
                            && !token_quoted
                            && !token.is_empty()
                            && token.chars().all(|c| c.is_ascii_digit())
                        {
                            token.clear();
                        } else {
                            flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        }
                        has_token = false;
                        token_quoted = false;
                    }
                    let single_gt = ch == '>' && !matches!(chars.peek(), Some('<' | '>' | '&'));
                    if single_gt && dialect == ShellDialect::Posix && chars.peek() == Some(&'|') {
                        let _ = chars.next();
                    } else {
                        while let Some(&next) = chars.peek() {
                            if matches!(next, '<' | '>' | '&') {
                                let _ = chars.next();
                            } else {
                                break;
                            }
                        }
                    }
                    skip_redir_target = true;
                    at_word_start = true;
                }
                ';' | '&' | '|' | '\n' | '\r' | '(' | '{' | '}' => {
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    if !current.is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    skip_redir_target = false;
                    at_word_start = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
                        has_token = false;
                        token_quoted = false;
                    }
                    at_word_start = true;
                }
                c => {
                    token.push(c);
                    has_token = true;
                    at_word_start = false;
                }
            },
        }
    }

    if has_token {
        flush_tok(&mut current, &mut token, &mut skip_redir_target, dialect);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments.extend(embedded_segments);
    segments
}

fn is_plain_unquoted_rule_prefix(rule_prefix: &str) -> bool {
    !rule_prefix.is_empty()
        && rule_prefix.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'\t' | b'-' | b'_' | b'.' | b'/' | b':')
        })
}

fn map_exec_keys(commands: Vec<Vec<String>>) -> Vec<(String, Vec<String>)> {
    commands
        .into_iter()
        .map(|tokens| {
            let key = tokens.first().map(|c| executable_key(c)).unwrap_or_default();
            (key, tokens)
        })
        .collect()
}

/// Pre-parsed shell command reused across multiple prefix rule checks.
#[derive(Debug, Clone)]
pub struct ParsedCommand {
    dialect: ShellDialect,
    subcommands: Option<Vec<(String, Vec<String>)>>,
    fallback_segments: Vec<(String, Vec<String>)>,
    parse_overflow: bool,
}

impl ParsedCommand {
    /// Parse a command line once for repeated [`Self::check_prefix`] evaluations using the host dialect.
    pub fn parse(command: &str) -> Self {
        Self::parse_with_dialect(command, ShellDialect::host_default())
    }

    /// Parse a command line once for repeated [`Self::check_prefix`] evaluations under an explicit `dialect`.
    pub fn parse_with_dialect(command: &str, dialect: ShellDialect) -> Self {
        match split_commands_for_dialect(command, dialect) {
            Some(c) => Self {
                dialect,
                subcommands: Some(map_exec_keys(c)),
                fallback_segments: Vec::new(),
                parse_overflow: false,
            },
            None => {
                let mut overflowed = false;
                let fallback_segments = map_exec_keys(best_effort_segments_for_dialect(
                    command,
                    dialect,
                    0,
                    &mut overflowed,
                ));
                Self {
                    dialect,
                    subcommands: None,
                    fallback_segments,
                    parse_overflow: overflowed,
                }
            }
        }
    }

    /// Returns true when the command parsed cleanly without unsafe shell constructs.
    pub fn is_safe_parse(&self) -> bool {
        self.subcommands.is_some()
    }

    fn eval_rule_tokens<S: AsRef<str>>(&self, rule: &[S]) -> PrefixEval {
        match &self.subcommands {
            Some(commands) => PrefixEval::from_parsed_subcommands(rule, commands, self.dialect),
            None => {
                let matched = self.parse_overflow
                    || (!rule.is_empty() && {
                        let rule_exec = executable_key_cow(rule[0].as_ref());
                        self.fallback_segments.iter().any(|(seg_exec, seg)| {
                            prefix_matches_tokens(
                                rule,
                                rule_exec.as_ref(),
                                seg_exec,
                                seg,
                                self.dialect,
                            )
                        })
                    });
                PrefixEval {
                    matched,
                    all_covered: false,
                    safe_parse: false,
                }
            }
        }
    }

    /// Compare a persisted `arg_prefix` with this pre-parsed command.
    pub fn check_prefix(&self, rule_prefix: &str) -> PrefixEval {
        if is_plain_unquoted_rule_prefix(rule_prefix) {
            let mut fast_buf = [""; 8];
            let mut count = 0usize;
            let mut overflow = false;
            for tok in rule_prefix.split([' ', '\t']).filter(|t| !t.is_empty()) {
                if count == fast_buf.len() {
                    overflow = true;
                    break;
                }
                fast_buf[count] = tok;
                count += 1;
            }
            if !overflow {
                if count == 0 || is_non_executable_command_head(fast_buf[0], self.dialect) {
                    return PrefixEval {
                        matched: false,
                        all_covered: false,
                        safe_parse: false,
                    };
                }
                return self.eval_rule_tokens(&fast_buf[..count]);
            }
        }

        let rule = match split_commands_for_dialect(rule_prefix, self.dialect) {
            Some(mut c) if c.len() == 1 => c.remove(0),
            _ => {
                return PrefixEval {
                    matched: false,
                    all_covered: false,
                    safe_parse: false,
                };
            }
        };
        self.eval_rule_tokens(&rule)
    }
}

/// Compare a persisted `arg_prefix` with a command line under the host default dialect.
pub fn check_prefix(rule_prefix: &str, command: &str) -> PrefixEval {
    ParsedCommand::parse(command).check_prefix(rule_prefix)
}

/// Compare a persisted `arg_prefix` with a command line under an explicit `dialect`.
pub fn check_prefix_for_dialect(
    rule_prefix: &str,
    command: &str,
    dialect: ShellDialect,
) -> PrefixEval {
    ParsedCommand::parse_with_dialect(command, dialect).check_prefix(rule_prefix)
}

/// Turn a verdict from a rule into the verdict for the whole command line.
pub fn verdict_for(eval: PrefixEval, action_allows: bool) -> Verdict {
    if !action_allows && eval.matched {
        return Verdict::Deny;
    }
    if !eval.safe_parse {
        return Verdict::Prompt;
    }
    if action_allows {
        if eval.all_covered {
            Verdict::Allow
        } else {
            Verdict::Prompt
        }
    } else {
        // An unmatched Deny rule means "no deny matched", NOT "allow execution".
        Verdict::Prompt
    }
}

fn is_versioned_key(key: &str, base: &str) -> bool {
    key.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_dangerous_argv(argv: &[String]) -> bool {
    if argv.len() < 2 {
        return true;
    }
    let key = executable_key_cow(&argv[0]);
    let is_versioned_interpreter = ["python", "ruby", "perl", "php", "node", "pwsh", "pip"]
        .iter()
        .any(|base| is_versioned_key(&key, base));
    if is_versioned_interpreter
        || key.starts_with("mkfs.")
        || matches!(
            key.as_ref(),
            "bash"
                | "sh"
                | "zsh"
                | "dash"
                | "fish"
                | "ksh"
                | "csh"
                | "tcsh"
                | "ash"
                | "busybox"
                | "cmd"
                | "powershell"
                | "wsl"
                | "py"
                | "pythonw"
                | "iex"
                | "invoke-expression"
                | "invoke-command"
                | "icm"
                | "start-process"
                | "saps"
                | "start"
                | "cscript"
                | "wscript"
                | "deno"
                | "bun"
                | "awk"
                | "gawk"
                | "mawk"
                | "nawk"
                | "sed"
                | "find"
                | "xargs"
                | "eval"
                | "exec"
                | "."
                | "source"
                | "sudo"
                | "su"
                | "doas"
                | "runas"
                | "command"
                | "nohup"
                | "timeout"
                | "nice"
                | "env"
                | "ssh"
                | "docker"
                | "podman"
                | "kubectl"
                | "tar"
                | "npx"
                | "npm"
                | "pnpm"
                | "yarn"
                | "uv"
                | "cargo"
                | "go"
                | "make"
                | "just"
                | "rm"
                | "rmdir"
                | "rd"
                | "del"
                | "erase"
                | "remove-item"
                | "ri"
                | "chmod"
                | "chown"
                | "chgrp"
                | "dd"
                | "mkfs"
                | "mv"
                | "cp"
                | "tee"
                | "ln"
                | "install"
                | "shred"
                | "truncate"
                | "kill"
                | "pkill"
                | "killall"
                | "taskkill"
                | "stop-process"
                | "set-content"
                | "add-content"
                | "out-file"
                | "move-item"
                | "copy-item"
                | "new-item"
                | "rename-item"
                | "curl"
                | "wget"
                | "irm"
                | "iwr"
                | "invoke-restmethod"
                | "invoke-webrequest"
                | "scp"
                | "rsync"
                | "sftp"
                | "ftp"
                | "tftp"
                | "nc"
                | "ncat"
                | "netcat"
                | "socat"
                | "rclone"
                | "gh"
                | "aws"
                | "gsutil"
                | "az"
                | "azcopy"
                | "mshta"
                | "rundll32"
                | "regsvr32"
                | "msiexec"
                | "certutil"
                | "bitsadmin"
                | "osascript"
                | "lua"
                | "luajit"
                | "java"
                | "javac"
                | "jshell"
                | "dotnet"
                | "cmake"
                | "meson"
                | "ninja"
                | "bazel"
                | "gradle"
                | "mvn"
                | "ant"
                | "stdbuf"
                | "setsid"
                | "script"
                | "strace"
                | "ltrace"
                | "gdb"
                | "lldb"
                | "watch"
                | "chroot"
                | "unshare"
                | "nsenter"
                | "bwrap"
                | "sqlite3"
                | "vim"
                | "nvim"
                | "vi"
                | "nano"
                | "emacs"
                | "ed"
                | "invoke-item"
                | "ii"
                | "new-object"
                | "add-type"
                | "forfiles"
                | "pcalua"
                | "explorer"
                | "xdg-open"
                | "open"
                | "reg"
                | "schtasks"
                | "at"
                | "crontab"
                | "systemctl"
                | "service"
                | "sc"
                | "icacls"
                | "takeown"
                | "unzip"
                | "7z"
                | "7za"
                | "7zz"
                | "cpio"
                | "patch"
                | "gcc"
                | "g++"
                | "clang"
                | "clang++"
                | "cc"
                | "rustc"
                | "wmic"
                | "net"
                | "netsh"
                | "cat"
                | "head"
                | "tail"
                | "base64"
                | "xxd"
                | "get-content"
                | "gc"
                | "type"
        )
        || (matches!(key.as_ref(), "fd" | "fdfind")
            && argv[1..].iter().any(|arg| {
                matches!(arg.as_str(), "-x" | "-X" | "--exec" | "--exec-batch")
                    || arg.starts_with("--exec=")
                    || arg.starts_with("--exec-batch=")
            }))
    {
        return true;
    }
    if key.as_ref() == "git" {
        let second = argv[1].to_ascii_lowercase();
        if second.starts_with('-')
            || matches!(
                second.as_str(),
                "config"
                    | "clone"
                    | "push"
                    | "pull"
                    | "fetch"
                    | "checkout"
                    | "switch"
                    | "reset"
                    | "clean"
                    | "rebase"
                    | "merge"
                    | "apply"
                    | "am"
                    | "bisect"
                    | "submodule"
                    | "worktree"
                    | "archive"
                    | "filter-branch"
                    | "filter-repo"
                    | "gc"
                    | "hook"
                    | "remote"
                    | "diff"
                    | "log"
                    | "show"
            )
        {
            return true;
        }
    }
    argv[1..].iter().any(|arg| {
        ["-c", "/c", "/k", "-ec", "-e", "-f", "--exec", "run", "-en"]
            .iter()
            .any(|flag| arg.eq_ignore_ascii_case(flag))
            || arg
                .get(..2)
                .is_some_and(|p| p.eq_ignore_ascii_case("-c"))
            || [
                "--exec",
                "--output",
                "--ext-diff",
                "--config",
                "--upload-pack",
                "--receive-pack",
            ]
            .iter()
            .any(|pfx| {
                arg.get(..pfx.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(pfx))
            })
            || arg
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("-enc"))
            || arg
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("-encoded"))
    })
}

/// Prefixes that must never be suggested for auto-allow: a shell or
/// interpreter prefix can run arbitrary code, and a bare executable leaves
/// every flag unconstrained.
pub fn is_dangerous_prefix(prefix: &str) -> bool {
    is_dangerous_prefix_with_dialect(prefix, ShellDialect::host_default())
}

/// Dialect-aware variant of [`is_dangerous_prefix`].
pub(crate) fn is_dangerous_prefix_with_dialect(prefix: &str, dialect: ShellDialect) -> bool {
    let commands = match split_commands_for_dialect(prefix, dialect) {
        Some(c) => c,
        None => return true,
    };
    if commands.len() != 1 {
        return true;
    }
    is_dangerous_argv(&commands[0])
}

/// Build a safe rule prefix from an approved command, or `None` when the
/// command is compound, unparseable, or too broad to persist.
pub fn safe_rule_prefix(command: &str) -> Option<String> {
    safe_rule_prefix_with_dialect(command, ShellDialect::host_default())
}

/// Dialect-aware variant of [`safe_rule_prefix`].
pub fn safe_rule_prefix_with_dialect(command: &str, dialect: ShellDialect) -> Option<String> {
    let commands = split_commands_for_dialect(command, dialect)?;
    if commands.len() != 1 {
        return None;
    }
    let argv = &commands[0];
    if argv.len() < 2 || is_dangerous_argv(argv) {
        return None;
    }
    // Auto-generated rules are allowlist-only: `git` may persist just its
    // read-only status/rev-parse scope, and `ls` the two-token prefix that
    // passed the full dangerous-argv check above. Everything else (fd/rg
    // search-and-exec tools, broadening git subcommands, ...) is refused
    // rather than narrowed to a two-token prefix. Saved/manual rules are
    // unaffected — this gates generation only.
    let key = executable_key_cow(&argv[0]);
    let allowed = match key.as_ref() {
        "git" => {
            token_eq_for_dialect(&argv[1], "status", dialect)
                || token_eq_for_dialect(&argv[1], "rev-parse", dialect)
        }
        "ls" => true,
        _ => return None,
    };
    if !allowed {
        return None;
    }
    let kept = &argv[..argv.len().min(2)];
    if kept
        .iter()
        .any(|t| t.is_empty() || t.chars().any(char::is_whitespace))
    {
        return None;
    }
    if is_dangerous_argv(kept) {
        return None;
    }
    let prefix = kept.join(" ");
    let reparsed = split_commands_for_dialect(&prefix, dialect)?;
    if reparsed.len() != 1 || reparsed[0] != kept || is_dangerous_argv(&reparsed[0]) {
        return None;
    }
    Some(prefix)
}

pub fn is_shell_tool(name: &str) -> bool {
    let key = executable_key_cow(name);
    is_versioned_key(&key, "pwsh")
        || matches!(
            key.as_ref(),
            "bash"
                | "sh"
                | "zsh"
                | "dash"
                | "fish"
                | "ksh"
                | "ash"
                | "csh"
                | "tcsh"
                | "cmd"
                | "powershell"
        )
}

#[cfg(test)]
mod tests;
