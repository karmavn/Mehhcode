use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use clap::Parser;
use mehh_ai::{
    catalog, Model, ThinkingLevel,
};
use mehh_coding_agent::models_config::ModelRegistry;
use mehh_coding_agent::{
    expand_parsed_prompt_template_with_files, expand_skill_command_with_files, list_sessions,
    parse_prompt_template_invocation, parse_skill_command, process_file_arguments_with_policy,
    run_print_mode_content, run_print_mode_content_pre_expanded, AgentSession, OutputMode,
    ProcessedPromptArgs, SessionManager, SessionSummary, Settings,
};
use mehh_interactive::{
    perform_login_with_prompt, perform_logout, run_interactive_mode_with_registry,
};
#[cfg(test)]
use mehh_coding_agent::process_file_arguments;
pub use mehh_cli::{parse_cli_mode, should_run_interactive, suggest_closest, CliArgs, CliMode};

mod bench_summary;
mod bootstrap;

/// Meta-tools added after built-in tool selection; they must never reach
/// `select_coding_tools_with_options` (which only knows built-in tools).
/// Keep in sync with the meta pushes in `bootstrap::configure_cli_tools_and_flags`.
pub(crate) const META_TOOL_NAMES: &[&str] = &[
    "todo",
    "context_prune",
    "session_search",
    "memory_skill",
    "load_skill",
    "subagent",
];

/// True when the CLI args explicitly select the faux test provider/model.
pub(crate) fn args_is_faux(args: &CliArgs) -> bool {
    args.provider
        .as_deref()
        .is_some_and(|p| p.eq_ignore_ascii_case("faux"))
        || args
            .model
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("faux") || m.eq_ignore_ascii_case("faux-1"))
}

/// Splits a comma-separated CLI tool list into trimmed, non-empty entries.
pub(crate) fn parse_raw_tool_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn parse_tool_list(value: &str) -> Vec<String> {
    parse_raw_tool_list(value)
        .into_iter()
        .filter(|t| {
            !META_TOOL_NAMES.contains(&t.as_str())
                && !mehh_coding_agent::is_mcp_tool_name(t)
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn resolve_cli_tools(
    args: &CliArgs,
    cwd: PathBuf,
) -> anyhow::Result<Vec<Arc<dyn mehh_agent::AgentTool>>> {
    resolve_cli_tools_with_web(args, cwd, mehh_tools::WebConfig::default())
}

#[cfg(test)]
pub(crate) fn resolve_cli_tools_with_web(
    args: &CliArgs,
    cwd: PathBuf,
    web: mehh_tools::WebConfig,
) -> anyhow::Result<Vec<Arc<dyn mehh_agent::AgentTool>>> {
    resolve_cli_tools_with_web_and_undo(
        args,
        cwd,
        web,
        Arc::new(mehh_tools::EditUndoStore::new()),
    )
}

/// Variant of [`resolve_cli_tools_with_web`] sharing an externally managed [`EditUndoStore`].
#[cfg(test)]
pub(crate) fn resolve_cli_tools_with_web_and_undo(
    args: &CliArgs,
    cwd: PathBuf,
    web: mehh_tools::WebConfig,
    undo_store: Arc<mehh_tools::EditUndoStore>,
) -> anyhow::Result<Vec<Arc<dyn mehh_agent::AgentTool>>> {
    resolve_cli_tools_with_options(
        args,
        cwd,
        mehh_tools::ToolRuntimeOptions {
            web,
            undo_store,
            ..Default::default()
        },
    )
}

/// Resolves built-in CLI tools using explicit sandbox, path-policy, web, and undo runtime options.
pub(crate) fn resolve_cli_tools_with_options(
    args: &CliArgs,
    cwd: PathBuf,
    options: mehh_tools::ToolRuntimeOptions,
) -> anyhow::Result<Vec<Arc<dyn mehh_agent::AgentTool>>> {
    if args.no_tools || args.no_builtin_tools {
        return Ok(Vec::new());
    }
    let include = args.tools.as_deref().map(parse_tool_list);
    let exclude = args
        .exclude_tools
        .as_deref()
        .map(parse_tool_list)
        .unwrap_or_default();
    mehh_tools::select_coding_tools_with_options(cwd, include.as_deref(), &exclude, options)
}

/// Attaches `subagent` without widening the parent session's `--tools` or `--exclude-tools` filter.
pub(crate) fn configure_cli_subagent(
    args: &CliArgs,
    cwd: &Path,
    agent_session: &mut AgentSession,
) -> anyhow::Result<()> {
    let exclude = args
        .exclude_tools
        .as_deref()
        .map(parse_tool_list)
        .unwrap_or_default();
    let raw_include = args.tools.as_deref().map(parse_raw_tool_list);
    // Only bare `--tools subagent` falls back to non-excluded built-in tools
    // for child subagents while keeping parent empty. Other lists whose
    // built-in subset is empty (e.g. `subagent,todo` or `subagent,mcp__srv__tool`)
    // stay explicitly scoped to those entries.
    let subagent_only_fallback = raw_include
        .as_deref()
        .is_some_and(|list| list.len() == 1 && list[0] == "subagent");

    let mut child_tools: Vec<Arc<dyn mehh_agent::AgentTool>> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for tool in agent_session.allowed_tools_for_subagent() {
        if seen.insert(tool.name().to_string()) {
            child_tools.push(tool);
        }
    }
    if !args.no_tools && !args.no_builtin_tools && subagent_only_fallback {
        let mut child_opts = agent_session.tool_runtime_options();
        child_opts.shell_jobs = None;
        child_opts.spill_registry = None;
        child_opts.spill_hint = mehh_tools::SpillAccessHint::Disabled;
        for tool in mehh_tools::select_coding_tools_with_options(
            cwd.to_path_buf(),
            None,
            &exclude,
            child_opts,
        )? {
            if seen.insert(tool.name().to_string()) {
                child_tools.push(tool);
            }
        }
    }
    let subagent_filter = mehh_coding_agent::CliToolFilter {
        no_builtin: args.no_tools || args.no_builtin_tools,
        include: if subagent_only_fallback {
            None
        } else {
            raw_include.map(|list| list.into_iter().collect())
        },
        exclude: exclude.into_iter().collect(),
    };
    agent_session.set_subagent_with_child_tools_and_filter(child_tools, subagent_filter);
    Ok(())
}


pub(crate) fn handle_export(
    input_file: &Path,
    output_file: Option<&Path>,
    cwd: &Path,
) -> anyhow::Result<()> {
    if let Some(resolved_out) =
        mehh_coding_agent::session::export_session_to_target(input_file, output_file, cwd)?
    {
        eprintln!("Exported session to {}", resolved_out.display());
    }
    Ok(())
}

pub(crate) fn parse_thinking_level(s: &str) -> anyhow::Result<ThinkingLevel> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(ThinkingLevel::Off),
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" | "x-high" => Ok(ThinkingLevel::Xhigh),
        "max" => Ok(ThinkingLevel::Max),
        other => {
            if let Some(best) = suggest_closest(
                other,
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            ) {
                anyhow::bail!(
                    "Invalid thinking level '{}'. Allowed: off, minimal, low, medium, high, xhigh, max. Did you mean '{}'?",
                    other,
                    best
                );
            }
            anyhow::bail!(
                "Invalid thinking level '{}'. Allowed: off, minimal, low, medium, high, xhigh, max",
                other
            );
        }
    }
}

/// Returns the default base URL for a provider.
/// `catalog::default_base_url` already covers the OpenAI aliases
/// (`openai`, `openai-responses`, `openai-chatgpt`, `openai-codex`).
pub(crate) fn base_url_for_provider(provider: &str) -> String {
    let provider = provider.to_ascii_lowercase();
    catalog::default_base_url(&provider)
        .map(str::to_string)
        .unwrap_or_default()
}

/// Selects effective `(model_arg, provider_arg)` so an explicit `--model` is never overridden by `settings.default_provider`.
pub(crate) fn select_cli_model_and_provider<'a>(
    args_model: Option<&'a str>,
    args_provider: Option<&'a str>,
    settings: &'a Settings,
) -> (Option<&'a str>, Option<&'a str>) {
    if let Some(m) = args_model {
        (Some(m), args_provider)
    } else if let Some(p) = args_provider {
        let model = if settings
            .default_provider
            .as_deref()
            .is_some_and(|dp| dp.eq_ignore_ascii_case(p))
        {
            settings.default_model.as_deref()
        } else {
            None
        };
        (model, Some(p))
    } else {
        (
            settings.default_model.as_deref(),
            settings.default_provider.as_deref(),
        )
    }
}

/// Applies `--thinking` only when explicitly provided so `settings.default_thinking_level` is preserved otherwise.
pub(crate) fn apply_cli_thinking_override(
    session: &mut AgentSession,
    cli_thinking: Option<ThinkingLevel>,
) {
    if let Some(level) = cli_thinking {
        session.set_thinking_level_explicit(level);
    }
}

/// Resolves the initial startup model cleanly, preferring connected providers on zero-config launch.
pub(crate) fn select_startup_model(
    registry: &ModelRegistry,
    args: &CliArgs,
    settings: &Settings,
    connected: &[mehh_coding_agent::ConnectedProvider],
) -> Option<Model> {
    if args.model.is_some()
        || args.provider.is_some()
        || settings.default_model.is_some()
        || settings.default_provider.is_some()
    {
        let (model_arg, provider_arg) = select_cli_model_and_provider(
            args.model.as_deref(),
            args.provider.as_deref(),
            settings,
        );
        return resolve_or_custom_model_with_registry(
            registry,
            model_arg,
            provider_arg,
            settings.default_provider.as_deref(),
        );
    }

    if let Some(first_connected) = registry
        .models_for_connected_providers(connected)
        .into_iter()
        .next()
    {
        return Some(first_connected);
    }

    registry
        .resolve("claude-sonnet-5-5", None)
        .or_else(|| registry.models().first().cloned())
}

/// Resolves a model from the built-in catalog or constructs a fallback custom `Model`.
#[cfg(test)]
pub(crate) fn resolve_or_custom_model(
    model_arg: Option<&str>,
    provider_arg: Option<&str>,
    default_provider: Option<&str>,
) -> Option<Model> {
    resolve_or_custom_model_with_registry(
        &ModelRegistry::builtin_only(),
        model_arg,
        provider_arg,
        default_provider,
    )
}

/// Resolves a model from `registry` (built-in catalog + `models.json`) or constructs a fallback custom `Model`.
pub(crate) fn resolve_or_custom_model_with_registry(
    registry: &ModelRegistry,
    model_arg: Option<&str>,
    provider_arg: Option<&str>,
    default_provider: Option<&str>,
) -> Option<Model> {
    let model_arg = model_arg.map(str::trim);
    let provider_arg = provider_arg.map(str::trim).filter(|s| !s.is_empty());
    let default_provider = default_provider.map(str::trim).filter(|s| !s.is_empty());

    if let Some(m) = model_arg {
        if m.is_empty() {
            return None;
        }
        if let Some((p, rest)) = m.split_once('/') {
            if p.trim().is_empty() || rest.trim().is_empty() {
                return None;
            }
        }
        let resolved = if let Some(p) = provider_arg {
            registry.resolve(p, Some(m))
        } else {
            registry.resolve(m, None)
        };

        if let Some(model) = resolved {
            return Some(model);
        }

        // Custom / unlisted fallback model: infer provider from explicit flag, slash prefix, or model prefix
        // before falling back to `default_provider`.
        let (provider, id) = if let Some(p) = provider_arg {
            (p.to_ascii_lowercase(), m.to_string())
        } else if let Some((p, rest)) = m.split_once('/') {
            (p.trim().to_ascii_lowercase(), rest.trim().to_string())
        } else if let Some(inferred) = mehh_ai::infer_provider_from_model_id(m) {
            (inferred.to_string(), m.to_string())
        } else if let Some(dp) = default_provider {
            (dp.to_ascii_lowercase(), m.to_string())
        } else {
            ("openai".to_string(), m.to_string())
        };

        let custom_cfg = registry.provider_config(&provider);
        let api = custom_cfg
            .and_then(|c| c.api.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                mehh_coding_agent::models_config::default_api_for_provider(&provider).to_string()
            });
        let base_url = custom_cfg
            .and_then(|c| c.base_url.clone())
            .unwrap_or_else(|| base_url_for_provider(&provider));
        let headers = custom_cfg.and_then(|c| c.headers.clone());
        if base_url.trim().is_empty() {
            return None;
        }

        Some(mehh_ai::enrich_discovered_model(
            &provider,
            Model {
                id: id.clone(),
                name: id,
                api,
                provider: provider.clone(),
                base_url,
                input: Vec::new(),
                headers,
                ..Default::default()
            },
            mehh_ai::builtin_models_slice(),
        ))
    } else if let Some(p) = provider_arg {
        registry.resolve(p, None)
    } else if let Some(dp) = default_provider {
        registry.resolve(dp, None)
    } else {
        registry.resolve("claude-sonnet-5-5", None)
    }
}

/// Selects and creates a SessionManager based on CLI flags and default persistence.
pub(crate) fn create_session_manager(
    no_session: bool,
    session_path: Option<&Path>,
    cwd: &Path,
) -> anyhow::Result<SessionManager> {
    if no_session {
        Ok(SessionManager::in_memory(cwd))
    } else if let Some(path) = session_path {
        SessionManager::open_file(path, cwd)
    } else {
        SessionManager::create_default_file(cwd)
    }
}

/// Returns the display label of a stored session.
pub(crate) fn session_label(summary: &SessionSummary) -> String {
    summary
        .name
        .clone()
        .or_else(|| summary.first_prompt.clone())
        .unwrap_or_else(|| summary.id.clone())
}

/// Renders a numbered list of stored sessions.
pub(crate) fn format_session_list(sessions: &[SessionSummary]) -> String {
    sessions
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            format!(
                "  {}) {} — {} ({})",
                idx + 1,
                s.timestamp,
                session_label(s),
                s.id
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Resolves a session file from a path or a session id (exact or prefix).
pub(crate) fn resolve_resume_path(
    sessions: &[SessionSummary],
    spec: &str,
) -> anyhow::Result<PathBuf> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Session identifier cannot be empty");
    }

    let candidate = PathBuf::from(trimmed);
    if candidate.is_file() {
        return Ok(candidate);
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(path) = mehh_coding_agent::exact_session_path(sessions, trimmed)? {
        return Ok(path);
    }

    let prefixed: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.id.to_ascii_lowercase().starts_with(&lower))
        .collect();

    match prefixed.len() {
        1 => Ok(prefixed[0].path.clone()),
        0 => {
            let mut candidates: Vec<&str> = Vec::with_capacity(sessions.len() * 2);
            for s in sessions {
                candidates.push(s.id.as_str());
                if let Some(name) = s.name.as_deref() {
                    candidates.push(name);
                }
            }
            if let Some(best) = suggest_closest(trimmed, &candidates) {
                anyhow::bail!("No session found matching '{trimmed}'. Did you mean '{best}'?");
            }
            anyhow::bail!("No session found matching '{trimmed}'");
        }
        _ => anyhow::bail!(
            "Session id '{trimmed}' is ambiguous ({} sessions match)",
            prefixed.len()
        ),
    }
}

/// Parses a 1-based session selection typed by the user.
pub(crate) fn parse_session_choice(input: &str, count: usize) -> anyhow::Result<usize> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("No session selected (input closed)");
    }
    let idx: usize = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid session selection: '{trimmed}'"))?;
    if idx == 0 || idx > count {
        anyhow::bail!("Session selection out of range: {idx} (expected 1-{count})");
    }
    Ok(idx)
}

/// Prints the stored sessions and reads a 1-based selection from stdin.
pub(crate) fn prompt_session_selection(sessions: &[SessionSummary]) -> anyhow::Result<PathBuf> {
    if sessions.is_empty() {
        anyhow::bail!("No saved sessions found for this directory.");
    }

    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "--resume needs a session id when stdin is not a terminal.\nAvailable sessions:\n{}",
            format_session_list(sessions)
        );
    }

    eprintln!("Available sessions:");
    for (idx, s) in sessions.iter().enumerate() {
        eprintln!("  {}) {} — {}", idx + 1, s.timestamp, session_label(s));
    }
    eprint!("Select session [1-{}]: ", sessions.len());
    io::stderr().flush()?;

    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let choice = parse_session_choice(&line, sessions.len())?;
    Ok(sessions[choice - 1].path.clone())
}

/// Selects the session manager for this run, honouring the session related flags.
pub(crate) fn resolve_session_manager(args: &CliArgs, cwd: &Path) -> anyhow::Result<SessionManager> {
    let mut sm = if args.no_session {
        create_session_manager(true, None, cwd)?
    } else if let Some(path) = args.session.as_deref() {
        create_session_manager(false, Some(path), cwd)?
    } else if args.continue_session {
        let latest = match args.session_dir.as_deref() {
            Some(dir) => mehh_coding_agent::latest_session_path_in_dir(dir)?.ok_or_else(|| {
                anyhow::anyhow!("No previous session found in {}", dir.display())
            })?,
            None => mehh_coding_agent::latest_session_path(cwd)?.ok_or_else(|| {
                anyhow::anyhow!("No previous session found for {}", cwd.display())
            })?,
        };
        create_session_manager(false, Some(&latest), cwd)?
    } else if let Some(spec) = args.resume.as_ref() {
        let sessions = match args.session_dir.as_deref() {
            Some(dir) => mehh_coding_agent::list_sessions_in_dir(dir)?,
            None => list_sessions(cwd)?,
        };
        let path = match spec {
            Some(target) => resolve_resume_path(&sessions, target)?,
            None => prompt_session_selection(&sessions)?,
        };
        create_session_manager(false, Some(&path), cwd)?
    } else if let Some(id) = args.session_id.as_deref() {
        let trimmed_id = id.trim();
        if trimmed_id.is_empty() {
            anyhow::bail!("--session-id cannot be empty");
        }
        let dir = match args.session_dir.as_deref() {
            Some(d) => d.to_path_buf(),
            None => mehh_coding_agent::session_dir_for_cwd(cwd)?,
        };
        SessionManager::open_or_create_by_id(&dir, cwd, trimmed_id)?
    } else if let Some(dir) = args.session_dir.as_deref() {
        SessionManager::create_file_in_dir(dir, cwd)?
    } else {
        create_session_manager(false, None, cwd)?
    };

    if sm.skipped_entries() > 0 {
        eprintln!(
            "Warning: skipped {} malformed line(s) in session file",
            sm.skipped_entries()
        );
    }

    if let Some(ref fork_entry_id) = args.fork {
        sm = sm.fork_at(Some(fork_entry_id.as_str()))?;
    }
    if let Some(ref name) = args.name {
        sm.set_session_name(Some(name.as_str()))?;
    }
    Ok(sm)
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut raw_args = std::env::args_os();
        let _exe = raw_args.next();
        if raw_args
            .next()
            .is_some_and(|flag| flag == std::ffi::OsStr::new(mehh_coding_agent::SANDBOX_BRIDGE_FLAG))
        {
            let Some(uds_arg) = raw_args.next() else {
                eprintln!("sandbox bridge: missing socket path argument");
                std::process::exit(2);
            };
            let rest: Vec<std::ffi::OsString> = raw_args.collect();
            let code = mehh_coding_agent::run_linux_uds_bridge(std::path::Path::new(&uds_arg), &rest);
            std::process::exit(code);
        }
        if let Ok(exe) = std::env::current_exe() {
            mehh_coding_agent::register_sandbox_bridge_exe(exe);
        }
    }

    let args = CliArgs::parse();
    args.validate()?;

    // Validate CLI mode and thinking level early before loading sessions, credentials, or MCP.
    let cli_mode = parse_cli_mode(&args.mode)?;
    let cli_thinking = args
        .thinking
        .as_deref()
        .map(parse_thinking_level)
        .transpose()?;

    // Credential management short-circuits before a session or trust check is created.
    if let Some(provider) = args.login.as_deref() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let message = rt.block_on(perform_login_with_prompt(
            provider,
            args.api_key.as_deref(),
            None,
            |msg| eprintln!("{msg}"),
        ))?;
        println!("{message}");
        return Ok(());
    }
    if let Some(provider) = args.logout.as_deref() {
        let removed = perform_logout(provider, None)?;
        if removed {
            println!("Removed stored credential for {provider}");
        } else {
            println!("No stored credential for {provider}");
        }
        return Ok(());
    }

    let cwd = std::env::current_dir()?;

    if let Some(ref export_input) = args.export {
        let export_output = args.prompt.first().map(Path::new);
        return handle_export(export_input, export_output, &cwd);
    }

    let is_faux_fast = !args.list_models && args.models.is_none()
        && args.worker_model.is_none() && args.workflow.is_none() && args_is_faux(&args);
    let model_registry = if is_faux_fast {
        ModelRegistry::builtin_only()
    } else {
        let (reg, disc_warn) = ModelRegistry::load_with_discovered_or_default(None, None)?;
        if let Some(disc_err) = disc_warn {
            eprintln!("Warning: could not load discovered models cache: {disc_err}");
        }
        reg
    };
    if args.list_models {
        let stdout = io::stdout();
        let mut out = io::BufWriter::new(stdout.lock());
        for m in model_registry.models() {
            writeln!(
                out,
                "{}/{} - {} ({} tokens)",
                m.provider, m.id, m.name, m.context_window
            )?;
        }
        out.flush()?;
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let exit_code = rt.block_on(run_async_cli(
        args,
        cli_mode,
        cli_thinking,
        cwd,
        model_registry,
        is_faux_fast,
    ))?;
    drop(rt);
    if let Some(code) = exit_code {
        std::process::exit(code);
    }
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn validate_bench_summary_mode(
    is_interactive: bool,
    has_bench_summary: bool,
) -> anyhow::Result<()> {
    if is_interactive && has_bench_summary {
        anyhow::bail!("--bench-summary is only supported in headless text/json modes");
    }
    Ok(())
}

async fn run_async_cli(
    args: CliArgs,
    cli_mode: CliMode,
    cli_thinking: Option<ThinkingLevel>,
    cwd: PathBuf,
    model_registry: ModelRegistry,
    is_faux_fast: bool,
) -> anyhow::Result<Option<i32>> {
    let stdin_is_terminal = io::stdin().is_terminal();
    let stdout_is_terminal = io::stdout().is_terminal();
    mehh_cli::validate_interactive_tty(cli_mode, stdin_is_terminal, stdout_is_terminal)?;
    let is_interactive = should_run_interactive(
        &args,
        cli_mode,
        stdin_is_terminal,
        stdout_is_terminal,
    );
    validate_bench_summary_mode(is_interactive, args.bench_summary.is_some())?;
    let mut boot = bootstrap::bootstrap_session(
        &args,
        cli_mode,
        cli_thinking,
        cwd,
        &model_registry,
        is_interactive,
    )
    .await?;

    let (run_res, interrupted) = if is_interactive {
        let summaries = boot
            .mcp_manager
            .as_ref()
            .map(|mgr| mgr.summaries().to_vec())
            .unwrap_or_default();
        let res = Box::pin(run_interactive_mode_with_registry(
            &mut boot.session,
            &summaries,
            &mut boot.mcp_manager,
            boot.connect_mcp_in_background,
            (!is_faux_fast).then_some(model_registry),
        ))
        .await;
        (res, false)
    } else {
        let headless_fut = async {
            match cli_mode {
                CliMode::Text => {
                    run_print_flow(&mut boot.session, &args, OutputMode::Text).await
                }
                CliMode::Json => {
                    run_print_flow(&mut boot.session, &args, OutputMode::Json).await
                }
                // Unreachable: validate_interactive_tty bails without a TTY,
                // and with a TTY should_run_interactive selects the
                // interactive branch above.
                CliMode::Interactive => unreachable!(
                    "interactive mode with a TTY must take the interactive branch"
                ),
            }
        };
        tokio::select! {
            res = headless_fut => (res, false),
            _ = wait_for_shutdown_signal() => {
                boot.session.abort();
                (Ok(()), true)
            }
        }
    };

    bootstrap::close_mcp(boot.mcp_manager.as_ref()).await;
    let mut summary_write_err: Option<std::io::Error> = None;
    if let (Some(ref path), Some(ref ledger), Some(started_at)) = (
        &args.bench_summary,
        &boot.bench_ledger,
        boot.bench_started_at,
    ) {
        let exit_status = if interrupted {
            130
        } else if run_res.is_ok() {
            0
        } else {
            1
        };
        let value = bench_summary::build_summary(
            &args,
            &boot.session,
            ledger,
            exit_status,
            started_at,
        );
        if let Err(err) = bench_summary::write_summary(path, &value) {
            eprintln!(
                "Warning: failed to write benchmark summary to {}: {err}",
                path.display()
            );
            summary_write_err = Some(err);
        }
    }
    drop(boot);
    run_res?;
    // Surface a bench-summary write failure even on the interrupt path;
    // previously the 130 return hid it behind a warning.
    if let Some(err) = summary_write_err {
        anyhow::bail!("Failed to write benchmark summary: {err}");
    }
    if interrupted {
        return Ok(Some(130));
    }
    Ok(None)
}

fn prepare_print_prompt_args(
    agent_session: &AgentSession,
    prompt: &[String],
) -> anyhow::Result<(ProcessedPromptArgs, bool)> {
    let policy = agent_session.path_policy();
    let mut total_bytes = 0u64;
    if let Some(first) = prompt.first() {
        if let Some((template, mut parsed_args)) =
            parse_prompt_template_invocation(first, &agent_session.prompt_templates)
        {
            parsed_args.extend(prompt[1..].iter().cloned());
            let processed = expand_parsed_prompt_template_with_files(
                &agent_session.cwd,
                template,
                &parsed_args,
                &mut total_bytes,
                Some(&policy),
            )?;
            return Ok((processed, true));
        }
        if let Some((skill, raw_args_in_first)) = parse_skill_command(first, &agent_session.skills)
        {
            if let Some(processed) = expand_skill_command_with_files(
                &agent_session.cwd,
                skill,
                raw_args_in_first,
                &prompt[1..],
                &mut total_bytes,
                Some(&policy),
            )? {
                return Ok((processed, true));
            }
        }
    }
    let processed = process_file_arguments_with_policy(
        &agent_session.cwd,
        prompt,
        &mut total_bytes,
        Some(&policy),
    )?;
    Ok((processed, false))
}

async fn run_print_flow(
    agent_session: &mut AgentSession,
    args: &CliArgs,
    output_mode: OutputMode,
) -> anyhow::Result<()> {
    let (processed, pre_expanded) = prepare_print_prompt_args(agent_session, &args.prompt)?;
    // Piped stdin is added to the prompt argument, never discarded. For
    // example `git diff | mehh -p "review"` must include both pieces.
    let mut piped = String::new();
    if !io::stdin().is_terminal() {
        piped = mehh_cli::read_piped_stdin_for_prompt(io::stdin(), &args.prompt).await?;
    }
    let user_content = mehh_cli::build_print_user_content(processed, &piped)?;

    if pre_expanded {
        run_print_mode_content_pre_expanded(agent_session, user_content, output_mode).await?;
    } else {
        run_print_mode_content(agent_session, user_content, output_mode).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::faux;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn make_session_summary(id: &str, path: &str) -> SessionSummary {
        SessionSummary {
            assistant_cost_micros: None,
            path: PathBuf::from(path),
            id: id.to_string(),
            timestamp: "2026-01-01T00:00:00.000Z".to_string(),
            cwd: "/tmp".to_string(),
            entry_count: 3,
            name: None,
            first_prompt: Some("first prompt".to_string()),
        }
    }

    #[test]
    fn test_cli_args_print_and_prompt() {
        let args = CliArgs::try_parse_from(["mehh", "-p", "write a function"]).unwrap();
        assert!(args.print);
        assert_eq!(args.prompt, vec!["write a function"]);
        assert_eq!(args.mode, "text");
        assert!(!args.list_models);
        assert!(!args.no_mcp);
    }

    #[test]
    fn test_cli_args_no_mcp_flag() {
        let args_default = CliArgs::try_parse_from(["mehh", "test query"]).unwrap();
        assert!(!args_default.no_mcp);

        let args_no_mcp = CliArgs::try_parse_from(["mehh", "--no-mcp", "test query"]).unwrap();
        assert!(args_no_mcp.no_mcp);
    }

    #[test]
    fn test_cli_args_mode_interactive_and_tui() {
        let args_inter = CliArgs::try_parse_from(["mehh", "--mode", "interactive"]).unwrap();
        assert_eq!(args_inter.mode, "interactive");
        assert_eq!(parse_cli_mode(&args_inter.mode).unwrap(), CliMode::Interactive);

        let args_tui = CliArgs::try_parse_from(["mehh", "--mode", "tui"]).unwrap();
        assert_eq!(args_tui.mode, "tui");
        assert_eq!(parse_cli_mode(&args_tui.mode).unwrap(), CliMode::Interactive);
    }

    #[test]
    fn test_cli_args_mode_json() {
        let args = CliArgs::try_parse_from(["mehh", "--mode", "json", "-p", "explain code"]).unwrap();
        assert_eq!(args.mode, "json");
        assert!(args.print);
        assert_eq!(args.prompt, vec!["explain code"]);
    }

    #[test]
    fn test_cli_args_model_and_provider() {
        let args = CliArgs::try_parse_from(["mehh", "-m", "gpt-4o", "--provider", "openai", "hello"]).unwrap();
        assert_eq!(args.model.as_deref(), Some("gpt-4o"));
        assert_eq!(args.provider.as_deref(), Some("openai"));
        assert_eq!(args.prompt, vec!["hello"]);
    }

    #[test]
    fn test_cli_args_list_models() {
        let args = CliArgs::try_parse_from(["mehh", "--list-models"]).unwrap();
        assert!(args.list_models);
        assert!(args.prompt.is_empty());
    }

    #[test]
    fn test_cli_args_session_and_tools() {
        let args = CliArgs::try_parse_from([
            "mehh",
            "--session",
            "session.json",
            "--no-tools",
            "test query",
        ])
        .unwrap();
        assert_eq!(args.session, Some(PathBuf::from("session.json")));
        assert!(args.no_tools);
        assert!(!args.no_session);
        assert_eq!(args.prompt, vec!["test query"]);
    }

    #[test]
    fn test_cli_args_no_session() {
        let args = CliArgs::try_parse_from(["mehh", "--no-session", "test query"]).unwrap();
        assert!(args.no_session);
        assert!(args.session.is_none());
    }

    #[test]
    fn test_cli_args_no_session_vs_default() {
        let args_default = CliArgs::try_parse_from(["mehh", "test query"]).unwrap();
        assert!(!args_default.no_session);
        assert!(args_default.session.is_none());

        let args_no_session = CliArgs::try_parse_from(["mehh", "--no-session", "test query"]).unwrap();
        assert!(args_no_session.no_session);
        assert!(args_no_session.session.is_none());

        let args_session = CliArgs::try_parse_from(["mehh", "--session", "my_session.jsonl", "test query"]).unwrap();
        assert!(!args_session.no_session);
        assert_eq!(args_session.session, Some(PathBuf::from("my_session.jsonl")));
    }

    #[test]
    fn test_cli_args_extended_options() {
        let args = CliArgs::try_parse_from([
            "mehh",
            "--thinking",
            "high",
            "--system-prompt",
            "custom prompt",
            "--append-system-prompt",
            "extra rules",
            "--api-key",
            "test-key",
        ])
        .unwrap();
        assert_eq!(args.thinking.as_deref(), Some("high"));
        assert_eq!(args.system_prompt.as_deref(), Some("custom prompt"));
        assert_eq!(args.append_system_prompt.as_deref(), Some("extra rules"));
        assert_eq!(args.api_key.as_deref(), Some("test-key"));
    }

    #[test]
    fn test_cli_args_continue_flag() {
        let args = CliArgs::try_parse_from(["mehh", "-c"]).unwrap();
        assert!(args.continue_session);
        assert!(args.resume.is_none());
        assert!(args.login.is_none());
        assert!(args.logout.is_none());

        let args_long = CliArgs::try_parse_from(["mehh", "--continue"]).unwrap();
        assert!(args_long.continue_session);
    }

    #[test]
    fn test_cli_args_resume_flag() {
        let without_value = CliArgs::try_parse_from(["mehh", "--resume"]).unwrap();
        assert_eq!(without_value.resume, Some(None));

        let short_without_value = CliArgs::try_parse_from(["mehh", "-r"]).unwrap();
        assert_eq!(short_without_value.resume, Some(None));

        let with_value = CliArgs::try_parse_from(["mehh", "--resume=abc123"]).unwrap();
        assert_eq!(with_value.resume, Some(Some("abc123".to_string())));

        let short_with_value = CliArgs::try_parse_from(["mehh", "-r=abc123"]).unwrap();
        assert_eq!(short_with_value.resume, Some(Some("abc123".to_string())));

        // The session id needs `=`, so a following word stays a prompt.
        let spaced = CliArgs::try_parse_from(["mehh", "--resume", "abc123"]).unwrap();
        assert_eq!(spaced.resume, Some(None));
        assert_eq!(spaced.prompt, vec!["abc123"]);
    }

    #[test]
    fn test_cli_args_login_and_logout_flags() {
        let login = CliArgs::try_parse_from(["mehh", "--login", "anthropic"]).unwrap();
        assert_eq!(login.login.as_deref(), Some("anthropic"));
        assert!(login.logout.is_none());

        let login_with_key = CliArgs::try_parse_from([
            "mehh",
            "--login",
            "anthropic",
            "--api-key",
            "sk-test",
        ])
        .unwrap();
        assert_eq!(login_with_key.login.as_deref(), Some("anthropic"));
        assert_eq!(login_with_key.api_key.as_deref(), Some("sk-test"));

        let logout = CliArgs::try_parse_from(["mehh", "--logout", "openai"]).unwrap();
        assert_eq!(logout.logout.as_deref(), Some("openai"));
        assert!(logout.login.is_none());
    }

    #[test]
    fn test_parse_cli_mode() {
        assert_eq!(parse_cli_mode("text").unwrap(), CliMode::Text);
        assert_eq!(parse_cli_mode("TEXT").unwrap(), CliMode::Text);
        assert_eq!(parse_cli_mode("json").unwrap(), CliMode::Json);
        assert_eq!(parse_cli_mode("JSON").unwrap(), CliMode::Json);
        assert!(parse_cli_mode("rpc").is_err());
        assert_eq!(parse_cli_mode("interactive").unwrap(), CliMode::Interactive);
        assert_eq!(parse_cli_mode("INTERACTIVE").unwrap(), CliMode::Interactive);
        assert_eq!(parse_cli_mode("tui").unwrap(), CliMode::Interactive);
        assert_eq!(parse_cli_mode("TUI").unwrap(), CliMode::Interactive);
        assert!(parse_cli_mode("yaml").is_err());
    }

    #[test]
    fn test_should_run_interactive_default_text_mode_with_tty() {
        // When mode is text, no prompt, print is false, and stdin+stdout are terminals -> true
        let args = CliArgs::try_parse_from(["mehh"]).unwrap();
        assert_eq!(args.mode, "text");
        assert!(args.prompt.is_empty());
        assert!(!args.print);

        let cli_mode = parse_cli_mode(&args.mode).unwrap();
        assert!(should_run_interactive(&args, cli_mode, true, true));
        assert!(!should_run_interactive(&args, cli_mode, true, false));
    }

    #[test]
    fn test_should_run_interactive_piped_stdin() {
        // When mode is text and no prompt, but stdin is NOT a terminal (piped) -> false
        let args = CliArgs::try_parse_from(["mehh"]).unwrap();
        let cli_mode = parse_cli_mode(&args.mode).unwrap();
        assert!(!should_run_interactive(&args, cli_mode, false, true));
        assert!(!should_run_interactive(&args, cli_mode, false, false));
    }

    #[test]
    fn test_should_run_interactive_with_prompt_arg() {
        // When prompt is supplied in text mode, even on TTY -> false
        let args = CliArgs::try_parse_from(["mehh", "do something"]).unwrap();
        let cli_mode = parse_cli_mode(&args.mode).unwrap();
        assert!(!should_run_interactive(&args, cli_mode, true, true));
        assert!(!should_run_interactive(&args, cli_mode, false, true));
        assert!(!should_run_interactive(&args, cli_mode, true, false));
    }

    #[test]
    fn test_should_run_interactive_print_flag() {
        // When print flag -p is set in text mode, even on TTY with no prompt -> false
        let args = CliArgs::try_parse_from(["mehh", "-p"]).unwrap();
        let cli_mode = parse_cli_mode(&args.mode).unwrap();
        assert!(!should_run_interactive(&args, cli_mode, true, true));
        assert!(!should_run_interactive(&args, cli_mode, false, true));
        assert!(!should_run_interactive(&args, cli_mode, true, false));
    }

    #[test]
    fn test_should_run_interactive_explicit_interactive_mode() {
        // Explicit interactive mode requires both stdin and stdout to be terminals so redirected
        // input or output does not enter TUI raw mode.
        let args1 = CliArgs::try_parse_from(["mehh", "--mode", "interactive"]).unwrap();
        assert!(should_run_interactive(&args1, CliMode::Interactive, true, true));
        assert!(!should_run_interactive(&args1, CliMode::Interactive, false, true));
        assert!(!should_run_interactive(&args1, CliMode::Interactive, true, false));
        assert!(!should_run_interactive(&args1, CliMode::Interactive, false, false));

        let args2 = CliArgs::try_parse_from(["mehh", "--mode", "interactive", "-p", "some prompt"]).unwrap();
        assert!(should_run_interactive(&args2, CliMode::Interactive, true, true));
        assert!(!should_run_interactive(&args2, CliMode::Interactive, false, true));
        assert!(!should_run_interactive(&args2, CliMode::Interactive, true, false));

        let args3 = CliArgs::try_parse_from(["mehh", "--mode", "tui"]).unwrap();
        let mode3 = parse_cli_mode(&args3.mode).unwrap();
        assert_eq!(mode3, CliMode::Interactive);
        assert!(should_run_interactive(&args3, mode3, true, true));
        assert!(!should_run_interactive(&args3, mode3, false, true));
        assert!(!should_run_interactive(&args3, mode3, true, false));
    }

    #[test]
    fn test_should_run_interactive_json_mode() {
        // Json mode never runs interactive mode
        let args_json = CliArgs::try_parse_from(["mehh", "--mode", "json"]).unwrap();
        let mode_json = parse_cli_mode(&args_json.mode).unwrap();
        assert_eq!(mode_json, CliMode::Json);
        assert!(!should_run_interactive(&args_json, mode_json, true, true));
        assert!(!should_run_interactive(&args_json, mode_json, false, true));
        assert!(!should_run_interactive(&args_json, mode_json, true, false));
    }

    #[test]
    fn test_parse_thinking_level() {
        assert_eq!(parse_thinking_level("off").unwrap(), ThinkingLevel::Off);
        assert_eq!(parse_thinking_level("minimal").unwrap(), ThinkingLevel::Minimal);
        assert_eq!(parse_thinking_level("low").unwrap(), ThinkingLevel::Low);
        assert_eq!(parse_thinking_level("medium").unwrap(), ThinkingLevel::Medium);
        assert_eq!(parse_thinking_level("high").unwrap(), ThinkingLevel::High);
        assert_eq!(parse_thinking_level("xhigh").unwrap(), ThinkingLevel::Xhigh);
        assert_eq!(parse_thinking_level("x-high").unwrap(), ThinkingLevel::Xhigh);
        assert_eq!(parse_thinking_level("max").unwrap(), ThinkingLevel::Max);
        assert!(parse_thinking_level("unknown").is_err());
    }

    #[test]
    fn test_resolve_or_custom_model_builtin() {
        let m = resolve_or_custom_model(Some("claude-sonnet-5-5"), None, None).unwrap();
        assert_eq!(m.id, "claude-sonnet-5-5");
        assert_eq!(m.provider, "anthropic");

        let m_openai = resolve_or_custom_model(Some("gpt-6.2-sol"), Some("openai"), None).unwrap();
        assert_eq!(m_openai.id, "gpt-6.2-sol");
        assert_eq!(m_openai.provider, "openai");
    }

    #[test]
    fn test_resolve_or_custom_model_fallback_with_explicit_provider() {
        let m = resolve_or_custom_model(Some("my-custom-model"), Some("anthropic"), None).unwrap();
        assert_eq!(m.id, "my-custom-model");
        assert_eq!(m.name, "my-custom-model");
        assert_eq!(m.provider, "anthropic");
        assert_eq!(m.api, "anthropic-messages");
        assert_eq!(m.base_url, "https://api.anthropic.com/v1");
        assert_eq!(m.context_window, 128_000);
        assert_eq!(m.max_tokens, 16_384);
        assert!(!m.reasoning);

        let m_resp = resolve_or_custom_model(Some("my-model"), Some("openai-responses"), None).unwrap();
        assert_eq!(m_resp.provider, "openai-responses");
        assert_eq!(m_resp.api, "openai-responses");
    }

    #[test]
    fn test_resolve_or_custom_model_fallback_inferred_provider_and_reasoning() {
        // Claude prefix
        let m_claude = resolve_or_custom_model(Some("claude-future-v1"), None, None).unwrap();
        assert_eq!(m_claude.provider, "anthropic");
        assert_eq!(m_claude.api, "anthropic-messages");
        assert_eq!(m_claude.base_url, "https://api.anthropic.com/v1");
        assert!(m_claude.reasoning);

        // Reasoning prefixes: o1, o3, o4
        let m_o1 = resolve_or_custom_model(Some("o1-custom"), None, None).unwrap();
        assert_eq!(m_o1.provider, "openai");
        assert_eq!(m_o1.api, "openai-responses");
        assert_eq!(m_o1.base_url, "https://api.openai.com/v1");
        assert!(m_o1.reasoning);

        let m_o3 = resolve_or_custom_model(Some("o3-custom"), None, None).unwrap();
        assert!(m_o3.reasoning);

        let m_o4 = resolve_or_custom_model(Some("o4-custom"), None, None).unwrap();
        assert!(m_o4.reasoning);

        // Inferred from settings default_provider (known provider)
        let m_default_prov = resolve_or_custom_model(Some("custom-llm"), None, Some("openai")).unwrap();
        assert_eq!(m_default_prov.provider, "openai");
        assert_eq!(m_default_prov.api, "openai-responses");

        // Fallback to openai when no inference applies
        let m_openai_default = resolve_or_custom_model(Some("unlisted-model"), None, None).unwrap();
        assert_eq!(m_openai_default.provider, "openai");
        assert_eq!(m_openai_default.api, "openai-responses");
        assert_eq!(m_openai_default.base_url, "https://api.openai.com/v1");
        assert!(!m_openai_default.reasoning);

        // Slash notation with unknown provider fails closed without models.json baseUrl
        assert!(resolve_or_custom_model(Some("custom-org/llama-70b"), None, None).is_none());

        // Slash notation resolves when configured with explicit baseUrl in models.json
        let dir = std::env::temp_dir().join(format!(
            "mehh_custom_org_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let models_file = dir.join("models.json");
        std::fs::write(
            &models_file,
            r#"{"providers":{"custom-org":{"baseUrl":"https://custom.example/v1","api":"openai-completions"}}}"#,
        )
        .unwrap();
        let reg = ModelRegistry::load_or_default(Some(&models_file)).unwrap();
        let m_slash =
            resolve_or_custom_model_with_registry(&reg, Some("custom-org/llama-70b"), None, None)
                .unwrap();
        assert_eq!(m_slash.provider, "custom-org");
        assert_eq!(m_slash.id, "llama-70b");
        assert_eq!(m_slash.api, "openai-completions");
        assert_eq!(m_slash.base_url, "https://custom.example/v1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_or_custom_model_none_model() {
        let m_default = resolve_or_custom_model(None, None, None).unwrap();
        assert_eq!(m_default.id, "claude-sonnet-5-5");

        let m_prov = resolve_or_custom_model(None, Some("openai"), None).unwrap();
        assert_eq!(m_prov.id, "gpt-6.2-sol");

        let m_dp = resolve_or_custom_model(None, None, Some("openrouter")).unwrap();
        assert_eq!(m_dp.provider, "openrouter");
    }

    #[test]
    fn test_api_for_provider_covers_every_request_format() {
        use mehh_coding_agent::models_config::default_api_for_provider as api_for_provider;
        assert_eq!(api_for_provider("anthropic"), "anthropic-messages");
        assert_eq!(api_for_provider("openai"), "openai-responses");
        assert_eq!(api_for_provider("openai-responses"), "openai-responses");
        assert_eq!(api_for_provider("openai-codex"), "openai-responses");
        assert_eq!(api_for_provider("openai-chatgpt"), "openai-responses");
        assert_eq!(api_for_provider("openrouter"), "openai-completions");
    }

    #[test]
    fn test_resolve_or_custom_model_maps_every_provider_to_its_api_and_base_url() {
        // (provider, expected api, expected base url)
        let expectations: &[(&str, &str, &str)] = &[
            (
                "anthropic",
                "anthropic-messages",
                "https://api.anthropic.com/v1",
            ),
            ("openai", "openai-responses", "https://api.openai.com/v1"),
            (
                "openai-responses",
                "openai-responses",
                "https://api.openai.com/v1",
            ),
            ("openrouter", "openai-completions", "https://openrouter.ai/api/v1"),
            ("groq", "openai-completions", "https://api.groq.com/openai/v1"),
            (
                "deepseek",
                "openai-completions",
                "https://api.deepseek.com/v1",
            ),
            ("xai", "openai-completions", "https://api.x.ai/v1"),
            (
                "cerebras",
                "openai-completions",
                "https://api.cerebras.ai/v1",
            ),
            (
                "together",
                "openai-completions",
                "https://api.together.xyz/v1",
            ),
            (
                "fireworks",
                "openai-completions",
                "https://api.fireworks.ai/inference/v1",
            ),
        ];

        for (provider, api, base_url) in expectations {
            let m = resolve_or_custom_model(Some("some-custom-model"), Some(provider), None).unwrap();
            assert_eq!(m.provider, *provider);
            assert_eq!(m.api, *api, "wrong api for {provider}");
            assert_eq!(m.base_url, *base_url, "wrong base url for {provider}");
            if let Some(catalog_url) = catalog::default_base_url(provider) {
                assert_eq!(m.base_url, catalog_url);
            }
        }
    }

    #[test]
    fn test_resolve_or_custom_model_normalizes_provider_case() {
        let m = resolve_or_custom_model(Some("my-model"), Some("Anthropic"), None).unwrap();
        assert_eq!(m.provider, "anthropic");
        assert_eq!(m.api, "anthropic-messages");
        assert_eq!(m.base_url, "https://api.anthropic.com/v1");
    }

    #[test]
    fn test_base_url_for_provider_aliases() {
        assert_eq!(
            base_url_for_provider("openai-chatgpt"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            base_url_for_provider("openai-codex"),
            "https://api.openai.com/v1"
        );
        assert_eq!(base_url_for_provider("anthropic"), "https://api.anthropic.com/v1");
        assert_eq!(base_url_for_provider("unknown-provider"), "");
        assert_eq!(base_url_for_provider("antropic"), "");
    }

    #[test]
    fn test_resolve_resume_path_by_id_and_prefix() {
        let sessions = vec![
            make_session_summary("abcdef-1234", "session-alpha.jsonl"),
            make_session_summary("zzzz-9999", "session-beta.jsonl"),
        ];

        assert_eq!(
            resolve_resume_path(&sessions, "abcdef-1234").unwrap(),
            PathBuf::from("session-alpha.jsonl")
        );
        assert_eq!(
            resolve_resume_path(&sessions, "ABCD").unwrap(),
            PathBuf::from("session-alpha.jsonl")
        );
        assert_eq!(
            resolve_resume_path(&sessions, "zzzz").unwrap(),
            PathBuf::from("session-beta.jsonl")
        );

        assert!(resolve_resume_path(&sessions, "qqqq").is_err());
        assert!(resolve_resume_path(&sessions, "   ").is_err());
    }

    #[test]
    fn test_parse_session_choice() {
        assert_eq!(parse_session_choice("1", 3).unwrap(), 1);
        assert_eq!(parse_session_choice(" 3 ", 3).unwrap(), 3);
        assert!(parse_session_choice("0", 3).is_err());
        assert!(parse_session_choice("4", 3).is_err());
        assert!(parse_session_choice("not-a-number", 3).is_err());
        assert!(parse_session_choice("", 3).is_err());
    }

    #[test]
    fn test_build_system_prompt_keeps_custom_prompt_and_addendum() {
        let dir = make_temp_dir("mehh_cli_prompt");
        let session_mgr = SessionManager::in_memory(&dir);
        let mut session = AgentSession::new(
            dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            session_mgr,
            mehh_coding_agent::Settings::default(),
        );
        session.set_tools(Vec::new());

        let tool_names: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
        let prompt = mehh_coding_agent::build_system_prompt_with_skills(
            &dir,
            Some("ALWAYS ANSWER IN FRENCH"),
            Some("EXTRA RULES"),
            &tool_names,
            session.skills(),
        );

        assert!(
            prompt.starts_with("ALWAYS ANSWER IN FRENCH"),
            "the custom prompt must lead the system prompt: {prompt}"
        );
        assert!(prompt.contains("<addendum>\nEXTRA RULES\n</addendum>"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_format_session_list_uses_labels() {
        let sessions = vec![make_session_summary("abc-1", "session-alpha.jsonl")];
        let rendered = format_session_list(&sessions);
        assert!(rendered.contains("1)"));
        assert!(rendered.contains("first prompt"));
        assert!(rendered.contains("abc-1"));
    }

    #[test]
    fn test_resolve_session_manager_no_session_is_in_memory() {
        let dir = make_temp_dir("mehh_cli_resolve");
        let args = CliArgs::try_parse_from(["mehh", "--no-session"]).unwrap();
        let sm = resolve_session_manager(&args, &dir).unwrap();
        assert!(sm.file_path().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_resolve_session_manager_continue_without_sessions_fails() {
        let _lock = crate::bootstrap::tests::ENV_LOCK.blocking_lock();
        let env = crate::bootstrap::tests::TempEnv::new("cli_continue", None);
        let args = CliArgs::try_parse_from(["mehh", "-c"]).unwrap();
        let err = match resolve_session_manager(&args, &env.cwd) {
            Ok(_) => panic!("expected --continue to fail without a previous session"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("No previous session"));
    }

    #[test]
    fn test_resolve_session_manager_uses_explicit_session_path() {
        let dir = make_temp_dir("mehh_cli_explicit");
        let session_file = dir.join("explicit.jsonl");
        let args = CliArgs::try_parse_from(["mehh", "--session", "placeholder.jsonl"]).unwrap();
        let args = CliArgs {
            session: Some(session_file.clone()),
            ..args
        };
        let sm = resolve_session_manager(&args, &dir).unwrap();
        assert_eq!(sm.file_path(), Some(session_file.as_path()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_create_session_manager_no_session() {
        let temp_dir = std::env::temp_dir().join(format!(
            "mehh_cli_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);

        let sm = create_session_manager(true, None, &temp_dir).unwrap();
        assert!(sm.file_path().is_none());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_create_session_manager_explicit_file() {
        let temp_dir = std::env::temp_dir().join(format!(
            "mehh_cli_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let explicit_file = temp_dir.join("test_session.jsonl");

        let sm = create_session_manager(false, Some(&explicit_file), &temp_dir).unwrap();
        assert_eq!(sm.file_path(), Some(explicit_file.as_path()));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_cli_model_precedence_and_thinking_preservation() {
        let dir = make_temp_dir("mehh_cli_prec");
        let settings = Settings {
            default_provider: Some("anthropic".to_string()),
            default_model: Some("claude-sonnet-4-5".to_string()),
            default_thinking_level: Some(ThinkingLevel::High),
            ..Settings::default()
        };

        // Explicit --model gpt-6.2-sol without --provider ignores settings.default_provider ("anthropic")
        let (model_arg, prov_arg) =
            select_cli_model_and_provider(Some("gpt-6.2-sol"), None, &settings);
        assert_eq!(model_arg, Some("gpt-6.2-sol"));
        assert_eq!(prov_arg, None);
        let resolved = resolve_or_custom_model(
            model_arg,
            prov_arg,
            settings.default_provider.as_deref(),
        )
        .unwrap();
        assert_eq!(resolved.provider, "openai");
        assert_eq!(resolved.id, "gpt-6.2-sol");

        // Unlisted gpt model also infers openai before falling back to settings.default_provider
        let unlisted_gpt = resolve_or_custom_model(
            Some("gpt-5-future"),
            None,
            settings.default_provider.as_deref(),
        )
        .unwrap();
        assert_eq!(unlisted_gpt.provider, "openai");

        // Omitting --thinking preserves settings.default_thinking_level
        let mut session = AgentSession::new_with_trust(
            dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&dir),
            settings,
            false,
        );
        apply_cli_thinking_override(&mut session, None);
        assert_eq!(session.thinking_level(), Some(ThinkingLevel::High));

        apply_cli_thinking_override(&mut session, Some(ThinkingLevel::Low));
        assert_eq!(session.thinking_level(), Some(ThinkingLevel::Low));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_select_startup_model_prefers_connected_provider_over_hardcoded_default() {
        let dir = std::env::temp_dir().join(format!(
            "mehh_cli_startup_model_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let disc_path = dir.join("discovered-models.json");
        let models_path = dir.join("models.json");
        mehh_coding_agent::models_config::save_discovered_provider_models(
            "openai",
            &[Model {
                id: "gpt-6.2-custom".to_string(),
                name: "GPT-6.2 Custom".to_string(),
                api: "openai-responses".to_string(),
                provider: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                reasoning: true,
                ..Default::default()
            }],
            Some(&disc_path),
        )
        .unwrap();
        let registry =
            ModelRegistry::load_with_discovered(Some(&models_path), Some(&disc_path)).unwrap();
        let args = CliArgs::parse_from(["mehh"]);
        let settings = Settings::default();
        let connected = vec![mehh_coding_agent::ConnectedProvider {
            provider_id: "openai".to_string(),
            source: mehh_coding_agent::CredentialSource::AuthFile,
            has_oauth: false,
        }];

        let chosen = select_startup_model(&registry, &args, &settings, &connected).unwrap();
        assert_eq!(chosen.provider, "openai");
        assert_eq!(chosen.id, "gpt-6.2-custom");

        let explicit_args = CliArgs::parse_from(["mehh", "--model", "claude-sonnet-5-5"]);
        let explicit =
            select_startup_model(&registry, &explicit_args, &settings, &connected).unwrap();
        assert_eq!(explicit.provider, "anthropic");
        assert_eq!(explicit.id, "claude-sonnet-5-5");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cli_rejects_conflicting_approve_and_no_approve() {
        let args1 = CliArgs::try_parse_from(["mehh", "--approve", "--no-approve"]).unwrap();
        assert!(args1.validate().is_err());

        let args2 = CliArgs::try_parse_from(["mehh", "--trust", "--no-approve"]).unwrap();
        assert!(args2.validate().is_err());

        let args3 = CliArgs::try_parse_from(["mehh", "--approve"]).unwrap();
        assert!(args3.validate().is_ok());
        // --approve only changes tool approvals, never project trust.
        assert_eq!(args3.trust_override(), mehh_coding_agent::TrustOverride::None);

        let args4 = CliArgs::try_parse_from(["mehh", "--no-approve"]).unwrap();
        assert!(args4.validate().is_ok());
        assert_eq!(args4.trust_override(), mehh_coding_agent::TrustOverride::NoApprove);
    }

    #[test]
    fn cli_parses_export_input_and_optional_output() {
        let args = CliArgs::try_parse_from(["mehh", "--export", "in_session.jsonl", "out.jsonl"]).unwrap();
        assert_eq!(args.export, Some(PathBuf::from("in_session.jsonl")));
        assert_eq!(args.prompt, vec!["out.jsonl"]);

        let args_no_out = CliArgs::try_parse_from(["mehh", "--export", "in_session.jsonl"]).unwrap();
        assert_eq!(args_no_out.export, Some(PathBuf::from("in_session.jsonl")));
        assert!(args_no_out.prompt.is_empty());
    }

    #[test]
    fn tool_selection_flags_respect_tools_exclude_tools_and_no_builtin_tools() {
        let temp_dir = make_temp_dir("mehh_tools_test");

        // 1. Default tools (13 tools including apply_patch, web_search, web_fetch, web_research; powershell is opt-in)
        let args_def = CliArgs::try_parse_from(["mehh"]).unwrap();
        let tools_def = resolve_cli_tools(&args_def, temp_dir.clone()).unwrap();
        assert_eq!(tools_def.len(), 13);
        assert!(!tools_def.iter().any(|t| t.name() == "powershell"));

        // 2. Opt-in powershell via --tools
        let args_ps = CliArgs::try_parse_from(["mehh", "--tools", "powershell"]).unwrap();
        let tools_ps = resolve_cli_tools(&args_ps, temp_dir.clone()).unwrap();
        assert_eq!(tools_ps.len(), 1);
        assert_eq!(tools_ps[0].name(), "powershell");

        // 3. Exclude tools
        let args_ex = CliArgs::try_parse_from(["mehh", "--exclude-tools", "bash,edit"]).unwrap();
        let tools_ex = resolve_cli_tools(&args_ex, temp_dir.clone()).unwrap();
        assert_eq!(tools_ex.len(), 11);
        assert!(!tools_ex.iter().any(|t| t.name() == "bash" || t.name() == "edit"));

        // 4. --no-builtin-tools
        let args_nobuiltin = CliArgs::try_parse_from(["mehh", "--no-builtin-tools"]).unwrap();
        let tools_nobuiltin = resolve_cli_tools(&args_nobuiltin, temp_dir.clone()).unwrap();
        assert!(tools_nobuiltin.is_empty());

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn cli_tools_flag_accepts_todo_and_subagent_in_include_and_exclude() {
        let temp_dir = make_temp_dir("mehh_tools_todo");

        // todo/subagent are toggled by main.rs itself, not by select_coding_tools.
        // They must be accepted and filtered before that call.
        let inc = CliArgs::try_parse_from(["mehh", "--tools", "read,todo,subagent"]).unwrap();
        let tools = resolve_cli_tools(&inc, temp_dir.clone()).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "read");

        let exc = CliArgs::try_parse_from(["mehh", "--exclude-tools", "subagent,todo"]).unwrap();
        let tools = resolve_cli_tools(&exc, temp_dir.clone()).unwrap();
        assert!(!tools
            .iter()
            .any(|t| t.name() == "subagent" || t.name() == "todo"));
        assert_eq!(tools.len(), 13);

        // Unknown names must still be rejected.
        let bogus = CliArgs::try_parse_from(["mehh", "--tools", "bogus"]).unwrap();
        assert!(resolve_cli_tools(&bogus, temp_dir.clone()).is_err());

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_resolve_cli_tools_with_web_respects_disabled_settings() {
        let temp_dir = make_temp_dir("mehh_web_cli_cfg");
        let args = CliArgs::try_parse_from(["mehh"]).unwrap();

        let web_disabled = mehh_tools::WebConfig {
            enabled: false,
            ..Default::default()
        };
        let tools = resolve_cli_tools_with_web(&args, temp_dir.clone(), web_disabled).unwrap();
        assert_eq!(tools.len(), 10);
        assert!(!tools.iter().any(|t| matches!(
            t.name(),
            "web_search" | "web_fetch" | "web_research"
        )));

        let args_ex = CliArgs::try_parse_from([
            "mehh",
            "--exclude-tools",
            "web_search,web_fetch,web_research",
        ])
        .unwrap();
        let tools_ex =
            resolve_cli_tools_with_web(&args_ex, temp_dir.clone(), mehh_tools::WebConfig::default())
                .unwrap();
        assert_eq!(tools_ex.len(), 10);
        assert!(!tools_ex.iter().any(|t| matches!(
            t.name(),
            "web_search" | "web_fetch" | "web_research"
        )));

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn process_file_arguments_expands_at_text_with_bom_strip_and_at_images() {
        let temp_dir = make_temp_dir("mehh_file_args");

        let notes_path = temp_dir.join("notes.txt");
        let bom_notes = "\u{feff}notes content".to_string();
        std::fs::write(&notes_path, bom_notes.as_bytes()).unwrap();

        let img_path = temp_dir.join("sample.png");
        let fake_png_bytes = b"\x89PNG\r\n\x1a\nfakeimagebytes";
        std::fs::write(&img_path, fake_png_bytes).unwrap();

        let args = vec![
            "summarize".to_string(),
            "@notes.txt".to_string(),
            "with".to_string(),
            "@sample.png".to_string(),
        ];

        let processed = process_file_arguments(&temp_dir, &args).unwrap();
        assert!(processed.text.contains("summarize"));
        assert!(processed.text.contains("<file name=\"notes.txt\">"));
        assert!(processed.text.contains("notes content"));
        assert!(processed.text.contains("</file>"));
        assert!(processed.text.contains("with"));
        assert!(!processed.text.contains('\u{feff}'));

        let img_block = processed.blocks.iter().find(|b| matches!(b, mehh_ai::UserContentBlock::Image(_)));
        assert!(img_block.is_some());
        if let Some(mehh_ai::UserContentBlock::Image(img)) = img_block {
            assert_eq!(img.mime_type, "image/png");
            assert_eq!(img.data, mehh_coding_agent::base64_encode(fake_png_bytes));
        }

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn cli_rejects_conflicting_session_and_feature_flags() {
        let args_no_sess_cont = CliArgs::try_parse_from(["mehh", "--no-session", "-c"]).unwrap();
        assert!(args_no_sess_cont.validate().is_err());

        let args_no_sess_resume = CliArgs::try_parse_from(["mehh", "--no-session", "-r"]).unwrap();
        assert!(args_no_sess_resume.validate().is_err());

        let args_no_sess_sess = CliArgs::try_parse_from(["mehh", "--no-session", "--session", "foo.jsonl"]).unwrap();
        assert!(args_no_sess_sess.validate().is_err());

        let args_cont_sess = CliArgs::try_parse_from(["mehh", "-c", "--session", "foo.jsonl"]).unwrap();
        assert!(args_cont_sess.validate().is_err());

        let args_theme = CliArgs::try_parse_from(["mehh", "--use-theme", "dark", "--no-themes"]).unwrap();
        assert!(args_theme.validate().is_err());
    }

    #[test]
    fn resolve_resume_path_rejects_directories() {
        let temp_dir = make_temp_dir("mehh_resume_dir");
        let sub_dir = temp_dir.join("not_a_session_dir");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let sessions = vec![];
        let res = resolve_resume_path(&sessions, sub_dir.to_str().unwrap());
        assert!(res.is_err(), "resolve_resume_path must not return a directory: {:?}", res);

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn resolve_or_custom_model_reasoning_case_insensitive() {
        let m = resolve_or_custom_model(Some("O1-preview"), Some("openai"), None).unwrap();
        assert!(m.reasoning, "O1-preview must have reasoning: true regardless of casing");

        let m_claude = resolve_or_custom_model(Some("Claude-3-7-sonnet"), Some("anthropic"), None).unwrap();
        assert!(m_claude.reasoning, "Claude-3-7-sonnet must have reasoning: true regardless of casing");
    }

    #[test]
    fn configure_cli_subagent_preserves_parent_exclude_tools() {
        let temp_dir = make_temp_dir("mehh_subagent_exclude");
        let args = CliArgs::try_parse_from(["mehh", "--exclude-tools", "bash,write"]).unwrap();
        let cli_tools = resolve_cli_tools(&args, temp_dir.clone()).unwrap();
        let model = faux::faux_model();
        let provider = Arc::new(faux::FauxProvider::new());
        let session_mgr = SessionManager::in_memory(&temp_dir);
        let mut session = AgentSession::new(
            temp_dir.clone(),
            model,
            provider,
            session_mgr,
            Settings::default(),
        );
        session.set_tools(cli_tools);

        configure_cli_subagent(&args, &temp_dir, &mut session).unwrap();

        assert!(
            !session.tools().iter().any(|t| t.name() == "bash" || t.name() == "write"),
            "parent tools must not regain excluded tools when subagent is configured"
        );
        assert!(
            session.tools().iter().any(|t| t.name() == "subagent"),
            "subagent tool must be attached"
        );
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn configure_cli_subagent_shares_parent_tool_instances_and_supports_subagent_only() {
        let temp_dir = make_temp_dir("mehh_subagent_share");
        let args = CliArgs::try_parse_from(["mehh"]).unwrap();
        let cli_tools = resolve_cli_tools(&args, temp_dir.clone()).unwrap();
        let mut session = AgentSession::new(
            temp_dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&temp_dir),
            Settings::default(),
        );
        session.set_tools(cli_tools);

        configure_cli_subagent(&args, &temp_dir, &mut session).unwrap();
        let child_tools = session.subagent_child_tools().unwrap();
        for tool_name in ["web_search", "web_fetch", "web_research", "apply_patch", "undo_edit"] {
            let parent_tool = session.tools().iter().find(|t| t.name() == tool_name).unwrap();
            let child_tool = child_tools.iter().find(|t| t.name() == tool_name).unwrap();
            assert!(
                Arc::ptr_eq(parent_tool, child_tool),
                "subagent must reuse parent's Arc<{tool_name}> (shared WebRuntime/EditUndoStore)"
            );
        }

        // `--tools subagent` still populates built-in tools for child subagents
        let sub_only_args = CliArgs::try_parse_from(["mehh", "--tools", "subagent"]).unwrap();
        let sub_only_parent_tools = resolve_cli_tools(&sub_only_args, temp_dir.clone()).unwrap();
        assert!(sub_only_parent_tools.is_empty());
        let mut sub_only_session = AgentSession::new(
            temp_dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&temp_dir),
            Settings::default(),
        );
        sub_only_session.set_tools(sub_only_parent_tools);
        configure_cli_subagent(&sub_only_args, &temp_dir, &mut sub_only_session).unwrap();
        let sub_only_children = sub_only_session.subagent_child_tools().unwrap();
        assert!(sub_only_children.iter().any(|t| t.name() == "read"));
        assert!(sub_only_children.iter().any(|t| t.name() == "apply_patch"));
        assert!(sub_only_children.iter().any(|t| t.name() == "web_search"));
        assert!(sub_only_children.iter().any(|t| t.name() == "web_research"));

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn dc_child_subagent_only_respects_exclude_tools() {
        let temp_dir = make_temp_dir("dc_child_subagent_only");
        let args = CliArgs::try_parse_from([
            "mehh",
            "--tools",
            "subagent",
            "--exclude-tools",
            "write",
        ])
        .unwrap();
        let parent_builtins = resolve_cli_tools(&args, temp_dir.clone()).unwrap();
        assert!(parent_builtins.is_empty());

        let mut session = AgentSession::new(
            temp_dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&temp_dir),
            Settings::default(),
        );
        session.set_tools(parent_builtins);
        configure_cli_subagent(&args, &temp_dir, &mut session).unwrap();
        let child: Vec<&str> = session
            .subagent_child_tools()
            .unwrap()
            .iter()
            .map(|t| t.name())
            .collect();
        assert!(child.contains(&"read"));
        assert!(!child.contains(&"write"));
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn configure_cli_subagent_meta_and_mcp_lists_do_not_fall_back_to_builtins() {
        let temp_dir = make_temp_dir("subagent_no_builtin_fallback");
        // 1. `--tools subagent,todo` keeps only `todo` (no built-in fallback).
        let todo_args = CliArgs::try_parse_from(["mehh", "--tools", "subagent,todo"]).unwrap();
        assert!(resolve_cli_tools(&todo_args, temp_dir.clone()).unwrap().is_empty());
        let mut todo_session = AgentSession::new(
            temp_dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&temp_dir),
            Settings::default(),
        );
        let todo_tool: Arc<dyn mehh_agent::AgentTool> = Arc::new(
            mehh_coding_agent::todo::TodoTool::new(todo_session.todo_state.clone()),
        );
        todo_session.set_tools(vec![todo_tool]);
        configure_cli_subagent(&todo_args, &temp_dir, &mut todo_session).unwrap();
        let todo_children: Vec<&str> = todo_session
            .subagent_child_tools()
            .unwrap()
            .iter()
            .map(|t| t.name())
            .collect();
        assert_eq!(todo_children, vec!["todo"]);

        // 2. `--tools subagent,mcp__srv__tool` does not widen child pool with built-ins.
        let mcp_args =
            CliArgs::try_parse_from(["mehh", "--tools", "subagent,mcp__srv__tool"]).unwrap();
        assert!(resolve_cli_tools(&mcp_args, temp_dir.clone()).unwrap().is_empty());
        let mut mcp_session = AgentSession::new(
            temp_dir.clone(),
            faux::faux_model(),
            Arc::new(faux::FauxProvider::new()),
            SessionManager::in_memory(&temp_dir),
            Settings::default(),
        );
        mcp_session.set_tools(Vec::new());
        configure_cli_subagent(&mcp_args, &temp_dir, &mut mcp_session).unwrap();
        let mcp_children: Vec<&str> = mcp_session
            .subagent_child_tools()
            .unwrap()
            .iter()
            .map(|t| t.name())
            .collect();
        assert!(
            mcp_children.is_empty(),
            "--tools subagent,mcp__srv__tool must not fall back to built-ins: {mcp_children:?}"
        );

        assert_eq!(
            parse_raw_tool_list(" subagent, , mcp__srv__tool , "),
            vec!["subagent".to_string(), "mcp__srv__tool".to_string()]
        );

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn i24_provider_without_model_does_not_inherit_mismatched_default_model() {
        let settings = Settings {
            default_provider: Some("anthropic".to_string()),
            default_model: Some("claude-sonnet-4-5".to_string()),
            ..Settings::default()
        };

        // Explicit --provider openai without --model must NOT inherit anthropic's default_model
        let (model_arg, prov_arg) =
            select_cli_model_and_provider(None, Some("openai"), &settings);
        assert_eq!(model_arg, None);
        assert_eq!(prov_arg, Some("openai"));

        // Matching --provider (case-insensitive) preserves settings.default_model
        let (model_same, prov_same) =
            select_cli_model_and_provider(None, Some("Anthropic"), &settings);
        assert_eq!(model_same, Some("claude-sonnet-4-5"));
        assert_eq!(prov_same, Some("Anthropic"));

        // Neither flag specified uses both defaults
        let (model_def, prov_def) = select_cli_model_and_provider(None, None, &settings);
        assert_eq!(model_def, Some("claude-sonnet-4-5"));
        assert_eq!(prov_def, Some("anthropic"));
    }

    #[test]
    fn audit_session_id_reuses_exact_match_and_rejects_duplicates() {
        let _lock = crate::bootstrap::tests::ENV_LOCK.blocking_lock();
        let env = crate::bootstrap::tests::TempEnv::new("reuse_id", None);
        let args = CliArgs::try_parse_from(["mehh", "--session-id", "custom"]).unwrap();
        let mut first = resolve_session_manager(&args, &env.cwd).unwrap();
        first.set_session_name(Some("original")).unwrap();
        let second = resolve_session_manager(&args, &env.cwd).unwrap();
        assert_eq!(second.file_path(), first.file_path());
        assert_eq!(second.session_name().as_deref(), Some("original"));
        let src = first.file_path().unwrap();
        std::fs::copy(src, src.with_file_name("duplicate.jsonl")).unwrap();
        assert!(resolve_session_manager(&args, &env.cwd).is_err());
        let sessions = list_sessions(&env.cwd).unwrap();
        assert!(resolve_resume_path(&sessions, "CUSTOM").is_err());
    }

    #[test]
    fn i25_session_id_creates_session_with_exact_header_id_and_preserves_name() {
        let _lock = crate::bootstrap::tests::ENV_LOCK.blocking_lock();
        let env = crate::bootstrap::tests::TempEnv::new("cli_session_id", None);
        let dir = &env.cwd;
        let sess_dir = dir.join("sessions");
        std::fs::create_dir_all(&sess_dir).unwrap();

        let args = CliArgs::try_parse_from([
            "mehh",
            "--session-id",
            "custom-run-42",
            "--name",
            "Human Label",
            "--session-dir",
            sess_dir.to_str().unwrap(),
        ])
        .unwrap();
        let sm = resolve_session_manager(&args, dir).unwrap();
        assert_eq!(sm.session_id(), "custom-run-42");
        assert_eq!(sm.session_name().as_deref(), Some("Human Label"));

        // Without --session-dir, --session-id still creates a file in session_dir_for_cwd(cwd)
        // with header.id == "custom-run-standalone" so list_sessions / -r resolves it.
        let cwd_dir = dir.join("project_cwd");
        std::fs::create_dir_all(&cwd_dir).unwrap();
        let args_standalone = CliArgs::try_parse_from([
            "mehh",
            "--session-id",
            "custom-run-standalone",
            "--name",
            "Standalone Name",
        ])
        .unwrap();
        let sm_standalone = resolve_session_manager(&args_standalone, &cwd_dir).unwrap();
        let created_path = sm_standalone
            .file_path()
            .expect("standalone --session-id must be file-backed")
            .to_path_buf();
        assert_eq!(sm_standalone.session_id(), "custom-run-standalone");
        assert_eq!(sm_standalone.session_name().as_deref(), Some("Standalone Name"));
        let found = list_sessions(&cwd_dir).unwrap();
        assert!(
            found.iter().any(|s| s.id == "custom-run-standalone"),
            "list_sessions(cwd) must find standalone --session-id session: {found:?}"
        );
        let _ = std::fs::remove_file(created_path);
    }

    #[test]
    fn test_resolve_or_custom_model_enriches_future_gpt6_gpt7_o5_claude6() {
        let gpt7 = resolve_or_custom_model(Some("gpt-7-sol"), None, Some("anthropic")).unwrap();
        assert_eq!(gpt7.provider, "openai");
        assert!(gpt7.reasoning);
        assert_eq!(gpt7.context_window, 1_050_000);
        assert_eq!(gpt7.max_tokens, 128_000);

        let o5 = resolve_or_custom_model(Some("o5-pro"), None, Some("anthropic")).unwrap();
        assert_eq!(o5.provider, "openai");
        assert!(o5.reasoning);
        assert_eq!(o5.context_window, 200_000);
        assert_eq!(o5.max_tokens, 100_000);

        let claude6 = resolve_or_custom_model(Some("claude-mythos-6-0"), None, None).unwrap();
        assert_eq!(claude6.provider, "anthropic");
        assert!(claude6.reasoning);
        assert_eq!(claude6.context_window, 1_000_000);
        assert_eq!(claude6.max_tokens, 128_000);
    }

    #[test]
    fn i2_6_and_m10_3_custom_model_input_caps_and_unique_session_dir_files() {
        let _lock = crate::bootstrap::tests::ENV_LOCK.blocking_lock();
        let env = crate::bootstrap::tests::TempEnv::new("cli_i26_m103", None);

        // [I2.6] Unlisted/dated text-only model must not receive fake "image" input capability.
        let ds = resolve_or_custom_model(Some("deepseek-chat-2025-01-31"), None, None).unwrap();
        assert_eq!(ds.provider, "deepseek");
        assert!(
            !ds.input.iter().any(|c| c == "image"),
            "I2.6: text-only model deepseek-chat must not get synthetic image capability: {:?}",
            ds.input
        );

        // [M10.3] Consecutive --session-dir runs create distinct session files instead of colliding on *_default.jsonl.
        let sess_dir = env.cwd.join("custom_sessions");
        std::fs::create_dir_all(&sess_dir).unwrap();
        let args1 = CliArgs::try_parse_from([
            "mehh",
            "--session-dir",
            sess_dir.to_str().unwrap(),
        ])
        .unwrap();
        let sm1 = resolve_session_manager(&args1, &env.cwd).unwrap();
        let sm2 = resolve_session_manager(&args1, &env.cwd).unwrap();
        assert_ne!(
            sm1.file_path(),
            sm2.file_path(),
            "M10.3: --session-dir invocations must create distinct session files"
        );

        // --session-dir works with -c/--continue and -r/--resume.
        let seeded = SessionManager::create_file_with_id(
            sess_dir.join("9999999999999_target.jsonl"),
            &env.cwd,
            "custom-resume-id",
        )
        .unwrap();
        let seeded_path = seeded.file_path().unwrap().to_path_buf();
        let cont_args = CliArgs::try_parse_from([
            "mehh",
            "-c",
            "--session-dir",
            sess_dir.to_str().unwrap(),
        ])
        .unwrap();
        cont_args.validate().unwrap();
        let cont_sm = resolve_session_manager(&cont_args, &env.cwd).unwrap();
        assert_eq!(cont_sm.file_path(), Some(seeded_path.as_path()));

        let res_args = CliArgs::try_parse_from([
            "mehh",
            "-r=custom-resume-id",
            "--session-dir",
            sess_dir.to_str().unwrap(),
        ])
        .unwrap();
        res_args.validate().unwrap();
        let res_sm = resolve_session_manager(&res_args, &env.cwd).unwrap();
        assert_eq!(res_sm.session_id(), "custom-resume-id");
    }

    #[test]
    fn wave5_resolve_or_custom_model_rejects_empty_and_trims_whitespace() {
        let reg = ModelRegistry::builtin_only();
        assert!(resolve_or_custom_model_with_registry(&reg, Some("   "), None, None).is_none());
        assert!(resolve_or_custom_model_with_registry(&reg, Some(" /gpt-4o"), None, None).is_none());
        assert!(resolve_or_custom_model_with_registry(&reg, Some("openai/   "), None, None).is_none());

        let m = resolve_or_custom_model_with_registry(
            &reg,
            Some("  my-custom-m  "),
            Some("  openai  "),
            None,
        )
        .expect("trimmed provider/id must resolve cleanly");
        assert_eq!(m.provider, "openai");
        assert_eq!(m.id, "my-custom-m");
    }

    #[test]
    fn parse_thinking_level_and_resolve_resume_path_suggest_closest_match() {
        let thinking_err = parse_thinking_level("meduim").unwrap_err().to_string();
        assert!(
            thinking_err.contains("Did you mean 'medium'?"),
            "expected 'Did you mean' for 'meduim', got: {thinking_err}"
        );
        let unrelated_err = parse_thinking_level("zzzzzz").unwrap_err().to_string();
        assert!(
            !unrelated_err.contains("Did you mean"),
            "unrelated thinking level should not suggest match: {unrelated_err}"
        );

        let sessions = vec![
            SessionSummary {
                assistant_cost_micros: None,
                id: "alpha-1234".to_string(),
                path: PathBuf::from("alpha-1234.jsonl"),
                timestamp: "2026-12-12T00:00:00Z".to_string(),
                name: Some("fix-auth-bug".to_string()),
                cwd: String::new(),
                entry_count: 2,
                first_prompt: None,
            },
            SessionSummary {
                assistant_cost_micros: None,
                id: "beta-9999".to_string(),
                path: PathBuf::from("beta-9999.jsonl"),
                timestamp: "2026-12-12T01:00:00Z".to_string(),
                name: None,
                cwd: String::new(),
                entry_count: 1,
                first_prompt: None,
            },
        ];
        let res_err = resolve_resume_path(&sessions, "alpa-1234")
            .unwrap_err()
            .to_string();
        assert!(
            res_err.contains("Did you mean 'alpha-1234'?"),
            "expected 'Did you mean' for near-match session id, got: {res_err}"
        );
    }

    #[test]
    fn audit_no_context_files_still_expands_at_file_arguments() {
        let dir = make_temp_dir("mehh_no_ctx_at_file");
        std::fs::write(dir.join("note.txt"), "at-file-body\n").unwrap();
        let prompt = vec!["check".to_string(), "@note.txt".to_string()];
        let processed = process_file_arguments(&dir, &prompt).unwrap();
        assert!(processed.text.contains("at-file-body"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_print_prompt_args_handles_template_without_re_splitting_files() {
        let dir = make_temp_dir("mehh_print_tpl_args");
        std::fs::write(dir.join(".env"), "SECRET=bad").unwrap();
        std::fs::write(dir.join("sample.txt"), "let s = \"hello world\";\n").unwrap();
        let mut session = AgentSession::new_with_trust(
            dir.clone(),
            mehh_ai::faux_model(),
            Arc::new(mehh_ai::FauxProvider::new()),
            SessionManager::in_memory(&dir),
            Settings::default(),
            false,
        );
        session.prompt_templates.push(mehh_coding_agent::PromptTemplate {
            name: "review".to_string(),
            description: "Review".to_string(),
            argument_hint: None,
            content: "Keep @.env literal. File: $1".to_string(),
            file_path: dir.join("review.md"),
        });

        let prompt = vec!["/review".to_string(), "@sample.txt".to_string()];
        let (processed, pre_expanded) = prepare_print_prompt_args(&session, &prompt).unwrap();
        assert!(pre_expanded);
        assert!(processed.text.contains("Keep @.env literal."));
        assert!(!processed.text.contains("SECRET=bad"));
        assert!(processed
            .text
            .contains("<file name=\"sample.txt\">\nlet s = \"hello world\";\n\n</file>"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dc_cli_profile_parse() {
        use mehh_coding_agent::HarnessProfile;
        assert!(CliArgs::try_parse_from(["mehh", "--harness-profile", "bad"]).is_err());
        assert_eq!(
            CliArgs::try_parse_from(["mehh", "--harness-profile", "auto"])
                .unwrap()
                .harness_profile,
            Some(HarnessProfile::Auto)
        );
        assert_eq!(
            CliArgs::try_parse_from(["mehh", "--harness-profile", "minimal"])
                .unwrap()
                .harness_profile,
            Some(HarnessProfile::Minimal)
        );
        assert_eq!(
            CliArgs::try_parse_from(["mehh", "--harness-profile", "guided"])
                .unwrap()
                .harness_profile,
            Some(HarnessProfile::Guided)
        );
        assert_eq!(CliArgs::try_parse_from(["mehh"]).unwrap().harness_profile, None);
    }

    #[tokio::test]
    async fn dc_summary_json_is_separate() {
        let dir = make_temp_dir("dc_summary_sep");
        let summary_path = dir.join("summary.json");
        let args = CliArgs::try_parse_from([
            "mehh",
            "-p",
            "--mode",
            "json",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
            "--bench-summary",
            summary_path.to_str().unwrap(),
            "hi",
        ])
        .unwrap();
        args.validate().unwrap();
        assert_eq!(args.bench_summary.as_deref(), Some(summary_path.as_path()));

        let mut model = mehh_ai::faux_model();
        model.context_window = 128_000;
        let faux = Arc::new(mehh_ai::FauxProvider::new());
        let mut msg1 = mehh_ai::faux_assistant_message("");
        msg1.api = model.api.clone();
        msg1.provider = model.provider.clone();
        msg1.model = model.id.clone();
        msg1.stop_reason = mehh_ai::StopReason::ToolUse;
        msg1.usage.cache_read = 5;
        msg1.usage.input = 10;
        msg1.usage.output = 3;
        msg1.usage.cost.total = 0.25;
        msg1.content = vec![mehh_ai::AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "tc1".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({ "path": "missing.txt" })
                .as_object()
                .unwrap()
                .clone(),
            arguments_error: None,
            thought_signature: None,
        })];
        let mut msg2 = mehh_ai::faux_assistant_message("done");
        msg2.api = model.api.clone();
        msg2.provider = model.provider.clone();
        msg2.model = model.id.clone();
        msg2.usage.input = 8;
        msg2.usage.output = 4;
        msg2.usage.cost.total = 0.17;
        faux.add_response(msg1);
        faux.add_response(msg2);

        let mut session = AgentSession::new_with_trust(
            dir.clone(),
            model.clone(),
            faux,
            SessionManager::in_memory(&dir),
            Settings::default(),
            true,
        );
        let ledger = session.enable_bench_meter();
        let json_lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let lines_cb = Arc::clone(&json_lines);
        let on_ev: Arc<dyn Fn(mehh_agent::AgentEvent) + Send + Sync> =
            Arc::new(move |ev: mehh_agent::AgentEvent| {
                let line = serde_json::to_string(&ev).unwrap();
                mehh_ai::lock_recover(&lines_cb).push(line);
            });
        let _ = session
            .prompt_content_with_expand(mehh_ai::UserContent::Text("hi".into()), Some(on_ev), true)
            .await
            .unwrap();
        for line in mehh_ai::lock_recover(&json_lines).iter() {
            let _: mehh_agent::AgentEvent = serde_json::from_str(line).unwrap();
        }

        let row = bench_summary::build_summary(
            &args,
            &session,
            &ledger,
            0,
            std::time::Instant::now(),
        );
        bench_summary::write_summary(&summary_path, &row).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["turns"], 2);
        assert_eq!(parsed["usage"]["main"]["cached"], 5);
        assert_eq!(parsed["effective_harness_profile"], "guided");
        assert_eq!(parsed["semantic_loop_events"], 0);
        assert!(parsed["solved"].is_null());
        assert!(parsed.get("workflow").is_none());
        let mut args = args;
        args.workflow = Some("default".into());
        let marked = bench_summary::build_summary(
            &args,
            &session,
            &ledger,
            0,
            std::time::Instant::now(),
        );
        assert_eq!(marked["workflow"]["name"], "default");
        assert!(marked["workflow"]["config_digest"].is_string());
        assert_eq!(marked["workflow"]["extra_calls"], 0);
        assert_eq!(
            marked["workflow"]["unpriced_calls"],
            ledger.cost_snapshot().unpriced_calls
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dc_summary_failure_paths() {
        let dir = make_temp_dir("dc_summary_fail");
        let existing = dir.join("existing.json");
        std::fs::write(&existing, b"keep").unwrap();
        let args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--bench-summary",
            existing.to_str().unwrap(),
        ])
        .unwrap();
        let ledger = Arc::new(mehh_coding_agent::usage_ledger::SessionUsageLedger::new());
        let model = mehh_ai::faux_model();
        let settings = Settings::default();
        let cancelled = bench_summary::base_summary(
            &args,
            &model,
            &settings,
            mehh_coding_agent::HarnessProfile::Guided,
            &ledger,
            130,
            std::time::Instant::now(),
        );
        assert_eq!(cancelled["exit_status"], 130);
        assert!(bench_summary::write_summary(&existing, &cancelled).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");

        let missing_dir_path = dir.join("no_such_dir").join("summary.json");
        assert!(bench_summary::write_summary(&missing_dir_path, &cancelled).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dc_summary_incomplete_retry() {
        use mehh_ai::LlmProvider;
        use mehh_coding_agent::usage_ledger::{CallKind, UsageMeterProvider};
        let args = CliArgs::try_parse_from(["mehh", "--provider", "faux"]).unwrap();
        let ledger = Arc::new(mehh_coding_agent::usage_ledger::SessionUsageLedger::new());
        // The first attempt has no usage. The retry has a known input rate.
        ledger.begin_call();
        ledger.record_terminal(CallKind::Main, &mehh_ai::Usage::default(), false);
        let mut model = mehh_ai::faux_model();
        model.cost.input = 25_000.0;
        let mut reply = mehh_ai::faux_assistant_message("ok");
        reply.usage.input = 10;
        reply.usage.total_tokens = 10;
        let provider = UsageMeterProvider::new(
            Arc::new(mehh_ai::FauxProvider::with_responses(vec![reply])),
            Arc::clone(&ledger),
            CallKind::Main,
        );
        let context = mehh_ai::Context { system_prompt: None, messages: vec![], tools: None };
        provider.stream(&model, &context, &Default::default(), Default::default())
            .collect_final_message().await.unwrap();
        let settings = Settings::default();
        let row = bench_summary::base_summary(
            &args,
            &model,
            &settings,
            mehh_coding_agent::HarnessProfile::Guided,
            &ledger,
            0,
            std::time::Instant::now(),
        );
        assert_eq!(row["incomplete_calls"], 1);
        assert_eq!(row["usage"]["main"]["cost_usd"], 0.25);
        assert_eq!(ledger.cost_snapshot().unpriced_calls, 1);
    }

    #[test]
    fn dc_summary_rejects_implicit_interactive() {
        assert!(validate_bench_summary_mode(true, true).is_err());
        assert!(validate_bench_summary_mode(true, false).is_ok());
        assert!(validate_bench_summary_mode(false, true).is_ok());
        assert!(validate_bench_summary_mode(false, false).is_ok());
    }

    #[test]
    fn dc_summary_invalid_bench_trial_env_returns_zero() {
        struct RestoreVar {
            key: &'static str,
            prev: Option<String>,
        }
        impl Drop for RestoreVar {
            fn drop(&mut self) {
                if let Some(ref v) = self.prev {
                    std::env::set_var(self.key, v);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
        let _guard = crate::bootstrap::tests::ENV_LOCK.blocking_lock();
        let _restore = RestoreVar {
            key: "MEHH_BENCH_TRIAL",
            prev: std::env::var("MEHH_BENCH_TRIAL").ok(),
        };
        let args = CliArgs::try_parse_from(["mehh", "--provider", "faux"]).unwrap();
        let ledger = Arc::new(mehh_coding_agent::usage_ledger::SessionUsageLedger::new());
        let model = mehh_ai::faux_model();
        let settings = Settings::default();
        for (raw, expected) in [("abc", 0), ("0", 0), ("-1", 0), ("3", 3), ("", 1)] {
            std::env::set_var("MEHH_BENCH_TRIAL", raw);
            let row = bench_summary::base_summary(
                &args,
                &model,
                &settings,
                mehh_coding_agent::HarnessProfile::Guided,
                &ledger,
                0,
                std::time::Instant::now(),
            );
            assert_eq!(row["trial"], expected, "MEHH_BENCH_TRIAL={raw:?}");
        }
    }

    #[test]
    fn dc_child_cli_filter_matrix_five_modes_two_profiles() {
        use std::collections::BTreeSet;
        use mehh_coding_agent::{
            HarnessProfile, PromptStyle, SessionHarnessPolicy, SubagentTool, ToolExposure,
        };

        let temp_dir = make_temp_dir("dc_cli_filter_matrix");
        let modes = ["research", "coding", "review", "planner", "evaluator"];
        let profiles = [HarnessProfile::Minimal, HarnessProfile::Guided];
        let policy_for = |profile: HarnessProfile| SessionHarnessPolicy {
            profile,
            tool_exposure: if profile == HarnessProfile::Minimal {
                ToolExposure::Core4WithDeferred
            } else {
                ToolExposure::Full
            },
            prompt_style: if profile == HarnessProfile::Minimal {
                PromptStyle::DescriptiveMinimal
            } else {
                PromptStyle::GuidedRules
            },
        };
        let tool_names = |tools: &[Arc<dyn mehh_agent::AgentTool>]| -> BTreeSet<String> {
            tools.iter().map(|t| t.name().to_string()).collect()
        };

        let resolve_case = |argv: &[&str]| -> (BTreeSet<String>, Option<SubagentTool>, Vec<Arc<dyn mehh_agent::AgentTool>>) {
            let args = CliArgs::try_parse_from(argv).unwrap();
            let parent = resolve_cli_tools(&args, temp_dir.clone()).unwrap();
            let parent_names = tool_names(&parent);
            let mut session = AgentSession::new(
                temp_dir.clone(),
                faux::faux_model(),
                Arc::new(faux::FauxProvider::new()),
                SessionManager::in_memory(&temp_dir),
                Settings::default(),
            );
            session.set_tools(parent);
            configure_cli_subagent(&args, &temp_dir, &mut session).unwrap();
            let child_pool = session
                .subagent_child_tools()
                .map(|s| s.to_vec())
                .unwrap_or_default();
            let sub = SubagentTool::new(
                temp_dir.clone(),
                faux::faux_model(),
                Arc::new(faux::FauxProvider::new()),
                None,
                child_pool.clone(),
                0,
            );
            let attached_child = session.subagent_child_tools().map(|_| sub);
            (parent_names, attached_child, child_pool)
        };

        // 1. `--tools` include filter across 5 modes x 2 profiles
        let (inc_parent, inc_sub_opt, _) =
            resolve_case(&["mehh", "--tools", "read,edit,grep"]);
        assert_eq!(
            inc_parent,
            BTreeSet::from(["edit".to_string(), "grep".to_string(), "read".to_string()])
        );
        let inc_sub = inc_sub_opt.expect("include filter configures child pool");
        for mode in modes {
            for profile in profiles {
                let names = tool_names(&inc_sub.tools_for_policy(mode, &policy_for(profile)));
                let expected: BTreeSet<&str> = match (mode, profile) {
                    ("coding", HarnessProfile::Minimal) => ["edit", "read"].into_iter().collect(),
                    ("coding", HarnessProfile::Guided) => ["edit", "grep", "read"].into_iter().collect(),
                    ("evaluator", HarnessProfile::Minimal) => ["read"].into_iter().collect(),
                    ("evaluator", HarnessProfile::Guided) => ["grep", "read"].into_iter().collect(),
                    ("research" | "review" | "planner", _) => ["grep", "read"].into_iter().collect(),
                    _ => unreachable!(),
                };
                let actual_refs: BTreeSet<&str> = names.iter().map(String::as_str).collect();
                assert_eq!(actual_refs, expected, "include filter mode={mode} profile={profile:?}");
            }
        }

        // 2. `--exclude-tools` filter across 5 modes x 2 profiles
        let excluded = ["write", "bash", "powershell", "undo_edit"];
        let (exc_parent, exc_sub_opt, _) =
            resolve_case(&["mehh", "--exclude-tools", "write,bash,powershell"]);
        for name in ["write", "bash", "powershell"] {
            assert!(!exc_parent.contains(name), "parent must exclude {name}");
        }
        let exc_sub = exc_sub_opt.expect("exclude filter configures child pool");
        for mode in modes {
            for profile in profiles {
                let names = tool_names(&exc_sub.tools_for_policy(mode, &policy_for(profile)));
                for name in excluded {
                    assert!(
                        !names.contains(name),
                        "exclude filter mode={mode} profile={profile:?} leaked {name}: {names:?}"
                    );
                }
                assert!(names.contains("read"), "mode={mode} profile={profile:?} keeps read");
                match (mode, profile) {
                    ("coding", HarnessProfile::Minimal) => {
                        let actual: BTreeSet<&str> = names.iter().map(String::as_str).collect();
                        assert_eq!(actual, BTreeSet::from(["edit", "read"]));
                    }
                    ("coding", HarnessProfile::Guided) => {
                        assert!(names.contains("edit"));
                        assert!(names.contains("apply_patch"));
                        assert!(names.contains("grep"));
                    }
                    ("evaluator", HarnessProfile::Minimal) => {
                        let actual: BTreeSet<&str> = names.iter().map(String::as_str).collect();
                        assert_eq!(actual, BTreeSet::from(["read"]));
                    }
                    ("evaluator", HarnessProfile::Guided) => {
                        assert!(names.contains("grep") && names.contains("find") && names.contains("ls"));
                        assert!(!names.contains("edit") && !names.contains("apply_patch"));
                    }
                    ("research" | "review" | "planner", HarnessProfile::Minimal) => {
                        let actual: BTreeSet<&str> = names.iter().map(String::as_str).collect();
                        assert_eq!(actual, BTreeSet::from(["find", "grep", "ls", "read"]));
                    }
                    ("research" | "review" | "planner", HarnessProfile::Guided) => {
                        assert!(names.contains("grep") && names.contains("web_search"));
                        assert!(!names.contains("edit") && !names.contains("apply_patch"));
                    }
                    _ => unreachable!(),
                }
            }
        }

        // 3 & 4. `--no-builtin-tools` and `--no-tools` yield zero tools across 5 modes x 2 profiles
        for flag in ["--no-builtin-tools", "--no-tools"] {
            let (parent, _sub_opt, pool) = resolve_case(&["mehh", flag]);
            assert!(parent.is_empty(), "{flag} must leave parent builtins empty: {parent:?}");
            assert!(pool.is_empty(), "{flag} must leave child pool empty");
            let empty_sub = SubagentTool::new(
                temp_dir.clone(),
                faux::faux_model(),
                Arc::new(faux::FauxProvider::new()),
                None,
                pool,
                0,
            );
            for mode in modes {
                for profile in profiles {
                    let resolved = empty_sub.tools_for_policy(mode, &policy_for(profile));
                    assert!(
                        resolved.is_empty(),
                        "{flag} mode={mode} profile={profile:?} must stay empty: {:?}",
                        tool_names(&resolved)
                    );
                }
            }
        }

        let _ = std::fs::remove_dir_all(temp_dir);
    }
}

