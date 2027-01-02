use std::path::{Path, PathBuf};
use std::sync::Arc;

use mehh_ai::{faux, LlmProvider, Model, ThinkingLevel};
use mehh_cli::{CliArgs, CliMode};
use mehh_coding_agent::auth::resolve_api_key_async;
use mehh_coding_agent::models_config::ModelRegistry;
use mehh_coding_agent::trust::resolve_project_trust_with_override;
use mehh_coding_agent::{AgentSession, McpManager, PermissionMode, Settings, SettingsManager};

use super::{
    apply_cli_thinking_override, args_is_faux, configure_cli_subagent,
    resolve_cli_tools_with_options, resolve_session_manager, select_startup_model,
};

pub(crate) struct BootstrappedSession {
    pub(crate) session: AgentSession,
    pub(crate) mcp_manager: Option<McpManager>,
    pub(crate) connect_mcp_in_background: bool,
    // `is_interactive`/`cli_mode` are owned by the caller (run_async_cli)
    // and intentionally not echoed back here.
    pub(crate) bench_ledger: Option<Arc<mehh_coding_agent::usage_ledger::SessionUsageLedger>>,
    pub(crate) bench_started_at: Option<std::time::Instant>,
}

#[cfg(test)]
pub(crate) fn resolve_trust_and_settings(
    args: &CliArgs,
    cwd: &Path,
    is_interactive: bool,
) -> anyhow::Result<(
    bool,
    Settings,
    mehh_coding_agent::CliSandboxOverrides,
    mehh_coding_agent::CliSessionOverrides,
)> {
    let (trusted, settings, cli_overrides, session_overrides, _) =
        resolve_trust_and_settings_with_meta(args, cwd, is_interactive)?;
    Ok((trusted, settings, cli_overrides, session_overrides))
}

pub(crate) fn resolve_trust_and_settings_with_meta(
    args: &CliArgs,
    cwd: &Path,
    is_interactive: bool,
) -> anyhow::Result<(
    bool,
    Settings,
    mehh_coding_agent::CliSandboxOverrides,
    mehh_coding_agent::CliSessionOverrides,
    mehh_coding_agent::SettingsLoadMeta,
)> {
    let trusted = resolve_project_trust_with_override(cwd, args.trust_override(), is_interactive)?;
    let (mut settings, settings_load_meta) = SettingsManager::load_with_meta_trust(cwd, trusted)?;
    let mut session_overrides = mehh_coding_agent::CliSessionOverrides {
        model: args.model.clone(),
        provider: args.provider.clone(),
        skip_skills: args.no_skills,
        skip_prompt_templates: args.no_prompt_templates,
        no_approve: args.no_approve,
        no_session: args.no_session,
        no_themes: args.no_themes,
        ..Default::default()
    };
    if args.approve && args.permission_mode.is_some() {
        anyhow::bail!("Cannot combine --approve with --permission-mode");
    }
    if let Some(ref m) = args.permission_mode {
        let mode = m
            .parse::<PermissionMode>()
            .map_err(|e| anyhow::anyhow!(e))?;
        if mode == PermissionMode::Auto && (args.no_approve || !trusted) {
            anyhow::bail!(
                "Cannot use --permission-mode auto on an untrusted workspace or with --no-approve (pass --trust after reviewing workspace files)"
            );
        }
        settings.permission_mode = Some(mode);
        session_overrides.permission_mode = Some(mode);
    } else if args.approve && !args.no_approve {
        // Keep --approve useful: it auto-approves tools without granting trust to project-local config.
        settings.permission_mode = Some(PermissionMode::Auto);
        session_overrides.permission_mode = Some(PermissionMode::Auto);
    } else if !trusted || args.no_approve {
        // On untrusted workspaces or --no-approve, never let global settings' Auto mode
        // silently auto-approve tool calls without an explicit --approve flag.
        if settings.permission_mode == Some(PermissionMode::Auto) {
            settings.permission_mode = Some(PermissionMode::Chat);
        }
        if !trusted {
            if settings.permission_mode.is_none() {
                settings.permission_mode = Some(PermissionMode::Chat);
            }
            session_overrides.default_permission_mode = Some(PermissionMode::Chat);
        }
    }
    if let Some(hp) = args.harness_profile {
        settings.harness_profile = Some(hp);
        session_overrides.harness_profile = Some(hp);
    }
    if let Some(ref wm) = args.worker_model {
        settings.worker_model = Some(wm.clone());
        session_overrides.worker_model = Some(wm.clone());
    }
    if let Some(lt) = args.lead_turns {
        settings.lead_turns = Some(lt);
        session_overrides.lead_turns = Some(lt);
    }
    if args.no_themes {
        settings.theme = Some("dark".to_string());
        session_overrides.theme = Some("dark".to_string());
    } else if let Some(ref th) = args.use_theme {
        settings.theme = Some(th.clone());
        session_overrides.theme = Some(th.clone());
    }
    let mut cli_overrides = mehh_coding_agent::CliSandboxOverrides::default();
    if args.sandbox.is_some()
        || args.sandbox_net.is_some()
        || !args.sandbox_allow_domain.is_empty()
        || args.sandbox_strict
        || args.sandbox_backend.is_some()
    {
        let cli_policy = if let Some(ref p) = args.sandbox {
            Some(
                p.parse::<mehh_coding_agent::SandboxPolicy>()
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
        } else {
            None
        };
        let cli_net = if let Some(ref n) = args.sandbox_net {
            Some(
                n.parse::<mehh_coding_agent::NetworkMode>()
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
        } else {
            None
        };
        let cli_backend = if let Some(ref b) = args.sandbox_backend {
            Some(
                b.parse::<mehh_coding_agent::SandboxBackendPreference>()
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
        } else {
            None
        };
        let mut cli_domains = Vec::with_capacity(args.sandbox_allow_domain.len());
        for raw in &args.sandbox_allow_domain {
            let clean = mehh_coding_agent::normalize_domain_pattern(raw)
                .map_err(|e| anyhow::anyhow!(e))?;
            if !cli_domains.contains(&clean) {
                cli_domains.push(clean);
            }
        }
        if !trusted
            && (cli_policy.is_some_and(|p| p != mehh_coding_agent::SandboxPolicy::ReadOnly)
                || cli_net.is_some_and(|n| n != mehh_coding_agent::NetworkMode::Off)
                || !cli_domains.is_empty()
                || cli_backend == Some(mehh_coding_agent::SandboxBackendPreference::None))
        {
            anyhow::bail!(
                "Cannot relax sandbox write/network/backend permissions on an untrusted workspace (pass --trust after reviewing workspace files, or omit write/network/backend flags)"
            );
        }

        let mut sb = settings.sandbox.take().unwrap_or_default();
        if let Some(policy) = cli_policy {
            sb.policy = Some(policy);
            cli_overrides.policy = Some(policy);
        }
        if let Some(net) = cli_net {
            sb.network = Some(net);
            cli_overrides.network = Some(net);
        }
        if !cli_domains.is_empty() {
            let mut domains = sb.allowed_domains.unwrap_or_default();
            for clean in &cli_domains {
                if !domains.contains(clean) {
                    domains.push(clean.clone());
                }
            }
            sb.allowed_domains = Some(domains);
            cli_overrides.allowed_domains = cli_domains;
            if cli_net.is_none() {
                sb.network = Some(mehh_coding_agent::NetworkMode::Allowlist);
                cli_overrides.network = Some(mehh_coding_agent::NetworkMode::Allowlist);
            }
        }
        if args.sandbox_strict {
            sb.strict = Some(true);
            cli_overrides.strict = Some(true);
        }
        if let Some(backend) = cli_backend {
            sb.backend = Some(backend);
            cli_overrides.backend = Some(backend);
        }
        if trusted && !args.no_approve && sb.policy == Some(mehh_coding_agent::SandboxPolicy::DangerFullAccess) {
            if args.sandbox_strict {
                anyhow::bail!(
                    "Cannot use --sandbox-strict when effective sandbox policy is DangerFullAccess"
                );
            }
            let restricted_net = cli_net.is_some_and(|n| n != mehh_coding_agent::NetworkMode::Full)
                || !cli_overrides.allowed_domains.is_empty();
            if restricted_net {
                anyhow::bail!(
                    "Cannot combine --sandbox-net / --sandbox-allow-domain restrictions with effective DangerFullAccess policy; pass --sandbox workspace-write or --sandbox read-only"
                );
            }
        }
        settings.sandbox = Some(sb);
    }
    if args.no_approve {
        let mut sb = settings.sandbox.take().unwrap_or_default();
        sb.policy = Some(mehh_coding_agent::SandboxPolicy::ReadOnly);
        sb.network = Some(mehh_coding_agent::NetworkMode::Off);
        sb.allowed_domains = Some(Vec::new());
        sb.writable_roots = Some(Vec::new());
        if sb.backend == Some(mehh_coding_agent::SandboxBackendPreference::None) {
            sb.backend = Some(mehh_coding_agent::SandboxBackendPreference::Auto);
        }
        // sandbox_strict was already applied above when the sandbox-flag
        // block ran (strict is one of its triggers).
        settings.sandbox = Some(sb);
        cli_overrides.policy = Some(mehh_coding_agent::SandboxPolicy::ReadOnly);
        cli_overrides.network = Some(mehh_coding_agent::NetworkMode::Off);
        cli_overrides.allowed_domains.clear();
    }
    Ok((trusted, settings, cli_overrides, session_overrides, settings_load_meta))
}

pub(crate) fn resolve_startup_model_and_provider(
    args: &CliArgs,
    settings: &Settings,
    model_registry: &ModelRegistry,
) -> anyhow::Result<(Model, Arc<dyn LlmProvider>)> {
    let is_faux = args_is_faux(args);

    if is_faux {
        let model = faux::faux_model();
        let faux_prov = faux::FauxProvider::new();
        match std::env::var("MEHH_FAUX_SCRIPT") {
            Ok(raw) if !raw.trim().is_empty() => {
                for msg in mehh_cli::parse_faux_script_json(&raw)? {
                    faux_prov.add_response(msg);
                }
            }
            Ok(_) | Err(std::env::VarError::NotPresent) => {
                faux_prov.add_response(faux::faux_assistant_message(
                    "Hello from mehh Rust faux provider!",
                ));
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                anyhow::bail!("MEHH_FAUX_SCRIPT must be valid UTF-8");
            }
        }
        return Ok((model, Arc::new(faux_prov)));
    }

    let needs_connected_scan = args.model.is_none()
        && args.provider.is_none()
        && settings.default_model.is_none()
        && settings.default_provider.is_none();
    let connected = if needs_connected_scan {
        match mehh_coding_agent::list_connected_providers(None, model_registry) {
            Ok(list) => list,
            Err(e) => {
                eprintln!("Warning: could not inspect auth credentials: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let model = select_startup_model(model_registry, args, settings, &connected).ok_or_else(|| {
        let model_ids: Vec<&str> = model_registry.models().iter().map(|m| m.id.as_str()).collect();
        let hint = args
            .model
            .as_deref()
            .and_then(|req| mehh_cli::suggest_closest(req, &model_ids))
            .map(|best| format!(" Did you mean '{best}'?"))
            .unwrap_or_default();
        anyhow::anyhow!(
            "Failed to resolve model (model: {:?}, provider: {:?}).{hint}",
            args.model,
            args.provider
        )
    })?;
    let provider = AgentSession::default_provider_for_model(&model);
    Ok((model, provider))
}

fn configure_cli_tools_and_flags(
    args: &CliArgs,
    cwd: &Path,
    agent_session: &mut AgentSession,
    model: &Model,
    model_registry: &ModelRegistry,
) -> anyhow::Result<bool> {
    // no_context_files/skills/prompt_templates are already applied via
    // SessionInitOptions in bootstrap_session; re-applying them here was a no-op.
    if args.verbose {
        eprintln!(
            "model={} provider={} api={} base_url={}",
            model.id,
            model.provider,
            model.api,
            mehh_ai::sanitize_url_for_error(&model.base_url)
        );
    }
    let exclude_raw = args.exclude_tools.as_deref().map(crate::parse_raw_tool_list);
    let include_raw = args.tools.as_deref().map(crate::parse_raw_tool_list);
    let exclude_contains = |name: &str| {
        exclude_raw
            .as_deref()
            .is_some_and(|list| list.iter().any(|s| s == name))
    };
    let should_include_meta = |name: &str| -> bool {
        if args.no_tools || args.no_builtin_tools || exclude_contains(name) {
            false
        } else if let Some(ref inc) = include_raw {
            inc.iter().any(|s| s == name)
        } else {
            true
        }
    };
    let include_subagent = should_include_meta(MetaTool::Subagent.name());
    if args.no_tools
        || args.no_builtin_tools
        || args.tools.is_some()
        || args.exclude_tools.is_some()
    {
        let mut cli_tools = resolve_cli_tools_with_options(
            args,
            cwd.to_path_buf(),
            agent_session.tool_runtime_options(),
        )?;
        for &tool in MetaTool::ALL {
            if !should_include_meta(tool.name()) {
                continue;
            }
            match tool {
                MetaTool::Todo => cli_tools.push(Arc::new(mehh_coding_agent::todo::TodoTool::new(
                    agent_session.todo_state.clone(),
                ))),
                MetaTool::ContextPrune => cli_tools.push(Arc::new(
                    mehh_coding_agent::context_prune::ContextPruneTool::new(
                        agent_session.context_prune_state.clone(),
                    ),
                )),
                MetaTool::SessionSearch => cli_tools.push(agent_session.build_session_search_tool()),
                MetaTool::MemorySkill => cli_tools.push(agent_session.build_memory_skill_tool()),
                MetaTool::LoadSkill if !args.no_skills => cli_tools.push(agent_session.build_load_skill_tool()),
                MetaTool::LoadSkill | MetaTool::Subagent => {}
            }
        }
        let cli_filter = mehh_coding_agent::CliToolFilter {
            no_builtin: args.no_tools || args.no_builtin_tools,
            include: if args.no_tools {
                Some(Default::default())
            } else {
                include_raw.map(|list| list.into_iter().collect())
            },
            exclude: exclude_raw
                .map(|list| list.into_iter().collect())
                .unwrap_or_default(),
        };
        agent_session.set_tools_with_filter(cli_tools, cli_filter);
    }

    if let Some(ref models_str) = args.models {
        let mut resolved = Vec::new();
        for token in models_str
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
        {
            let model_opt = if let Some((provider, id)) = token.split_once('/') {
                model_registry
                    .resolve_exact(provider, id)
                    .or_else(|| model_registry.resolve_or_infer_known_family(token, None))
            } else {
                model_registry.resolve_or_infer_known_family(token, None)
            };
            match model_opt {
                Some(m) => resolved.push(m),
                None => {
                    let model_ids: Vec<&str> =
                        model_registry.models().iter().map(|m| m.id.as_str()).collect();
                    let hint = mehh_cli::suggest_closest(token, &model_ids)
                        .map(|best| format!(" Did you mean '{best}'?"))
                        .unwrap_or_default();
                    eprintln!("warning: unknown model '{token}' in --models; skipped.{hint}");
                }
            }
        }
        agent_session.set_scoped_models(resolved);
    }

    Ok(include_subagent)
}

/// Assembles a ready-to-run `AgentSession` and optional `McpManager` uniformly across all `CliMode`s.
pub(crate) async fn bootstrap_session(
    args: &CliArgs,
    _cli_mode: CliMode,
    cli_thinking: Option<ThinkingLevel>,
    cwd: PathBuf,
    model_registry: &ModelRegistry,
    is_interactive: bool,
) -> anyhow::Result<BootstrappedSession> {
    let (trusted, mut settings, cli_sandbox_overrides, mut cli_session_overrides, settings_load_meta) =
        resolve_trust_and_settings_with_meta(args, &cwd, is_interactive)?;
    use mehh_coding_agent::workflow::{resolve_workflow, Workflow};
    let name = args.workflow.as_deref().unwrap_or("default");
    let global = &settings_load_meta.global;
    let workflow = resolve_workflow(name, global).map_err(anyhow::Error::msg)?;
    if args.survey && workflow.base != Workflow::Deep {
        anyhow::bail!("--survey requires a deep workflow");
    }
    if name != "default" {
        settings.default_model = global.default_model.clone();
        settings.default_provider = global.default_provider.clone();
        settings.worker_model = args.worker_model.clone().or_else(|| workflow.worker.clone()).or_else(|| global.worker_model.clone());
        if let Some(lead) = &workflow.lead {
            if args.model.is_some() != args.provider.is_some() {
                anyhow::bail!("Specify both --provider and --model when overriding workflow lead");
            }
            if args.model.is_none() && args.provider.is_none() {
                let (provider, id) = lead.split_once('/').ok_or_else(|| anyhow::anyhow!("Expected provider/model for workflow lead"))?;
                let lead = model_registry.resolve_exact(provider, id).ok_or_else(|| anyhow::anyhow!("Unknown workflow lead"))?;
                settings.default_model = Some(lead.id);
                settings.default_provider = Some(lead.provider);
            }
        }
        if workflow.base == Workflow::Economy {
            settings.worker_model = None;
        }
        if matches!(workflow.base, Workflow::Adaptive | Workflow::Deep) {
            if args.lead_turns.is_some() {
                eprintln!(
                    "Warning: --lead-turns is overridden by the '{name}' workflow (unlimited lead turns)"
                );
            }
            settings.lead_turns = Some(usize::MAX);
            cli_session_overrides.lead_turns = settings.lead_turns;
        }
    }
    let (model, provider) = resolve_startup_model_and_provider(args, &settings, model_registry)?;
    let mut startup_pair_disallowed = false;
    if name != "default" {
        if let Some(worker) = settings.worker_model.as_deref() {
            let (provider, id) = worker.split_once('/').unwrap_or((&model.provider, worker));
            let target = model_registry.resolve_exact(provider, id).ok_or_else(|| anyhow::anyhow!("Unknown workflow worker"))?;
            if !mehh_coding_agent::workflow::provider_pair_allowed(
                &model.provider,
                &target.provider,
                &workflow.allowed_provider_pairs,
            ) {
                settings.worker_model = None;
                startup_pair_disallowed = true;
                eprintln!("Worker disabled because this workflow does not allow that provider pair");
            } else {
                settings.worker_model = Some(format!("{}/{}", target.provider, target.id));
            }
        }
        cli_session_overrides.worker_model = settings.worker_model.clone();
    }
    let skip_default_tools = args.no_tools
        || args.no_builtin_tools
        || args.tools.is_some()
        || args.exclude_tools.is_some();
    let worker_model_resolved = settings.worker_model.as_deref()
        .and_then(|wm| AgentSession::resolve_worker_model_from_registry(wm, model_registry));
    if settings.worker_model.is_some() && worker_model_resolved.is_none() {
        if args.worker_model.is_some() {
            anyhow::bail!("Unknown --worker-model. Check the provider/model ID with --list-models.");
        }
        eprintln!("Warning: workerModel in settings could not be resolved. Continuing without a worker.");
    }
    let custom_system_prompt = args.system_prompt.as_deref()
        .map(|input| mehh_coding_agent::resolve_system_prompt_arg(&cwd, input, trusted))
        .transpose()?;
    let session_mgr = resolve_session_manager(args, &cwd)?;
    let init_opts = mehh_coding_agent::SessionInitOptions {
        workflow: workflow.base,
        disable_shell_jobs: !is_interactive,
        skip_default_tools,
        skip_skills: args.no_skills,
        skip_prompt_templates: args.no_prompt_templates,
        no_context_files: args.no_context_files,
        custom_system_prompt,
        append_system_prompt: args.append_system_prompt.clone(),
        worker_model_resolved: Some(worker_model_resolved),
        defer_system_prompt: true,
    };
    let mut agent_session = AgentSession::new_with_options(
        cwd.clone(),
        model.clone(),
        provider,
        session_mgr,
        settings,
        trusted,
        init_opts,
    );
    agent_session.set_cli_sandbox_overrides(cli_sandbox_overrides);
    if name != "default" {
        agent_session.configure_named_workflow(name, workflow);
        if startup_pair_disallowed {
            agent_session.mark_workflow_pair_disallowed();
        }
        agent_session.survey = args.survey;
    }
    agent_session.set_cli_session_overrides(cli_session_overrides);
    agent_session.set_settings_load_meta(settings_load_meta, Some(model_registry));
    let (bench_ledger, bench_started_at) = if is_interactive || args.bench_summary.is_some() {
        let ledger = agent_session.enable_bench_meter();
        ledger.set_prices(model_registry);
        if is_interactive {
            (None, None)
        } else {
            (Some(ledger), Some(std::time::Instant::now()))
        }
    } else {
        (None, None)
    };

    let include_subagent =
        configure_cli_tools_and_flags(args, &cwd, &mut agent_session, &model, model_registry)?;

    let has_explicit_api_key = args
        .api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let is_faux = model.provider == "faux" || model.api == "faux";
    // join! (not try_join!) so a failing key refresh cannot drop an MCP
    // connect future that may already have spawned child processes.
    let (api_key_resolved, mcp_resolved) = tokio::join!(
        async {
            if is_faux && !has_explicit_api_key {
                Ok(None)
            } else {
                resolve_api_key_async(&model.provider, args.api_key.as_deref(), None::<&Path>).await
            }
        },
        async {
            if !is_interactive && !args.no_tools && !args.no_mcp {
                McpManager::connect_from_configs_with_sandbox_state(
                    &cwd,
                    trusted,
                    agent_session.sandbox_config.clone(),
                )
                .await
                .map(Some)
            } else {
                Ok(None)
            }
        }
    );
    let mcp_manager = mcp_resolved?;
    let api_key_base = match api_key_resolved {
        Ok(key) => key,
        Err(err) => {
            close_mcp(mcp_manager.as_ref()).await;
            return Err(err);
        }
    };
    let api_key = api_key_base.or_else(|| {
        model_registry
            .provider_api_key(&model.provider)
            .map(str::to_string)
    });
    if has_explicit_api_key {
        agent_session.set_explicit_api_key(api_key);
    } else {
        agent_session.set_api_key(api_key);
    }
    apply_cli_thinking_override(&mut agent_session, cli_thinking);
    agent_session.sync_thinking_for_model(true);

    // mcp_manager is only Some when !is_interactive && !no_tools && !no_mcp
    // (see the connect guard above), so no re-checks are needed here.
    let (mcp_tools, mcp_policy) = if let Some(ref mgr) = mcp_manager {
        for summary in mgr.summaries() {
            if let Some(ref err) = summary.error {
                eprintln!(
                    "Warning: MCP server '{}' failed to connect: {}",
                    summary.server, err
                );
            }
        }
        (mgr.tools().to_vec(), mgr.deferral_policy())
    } else {
        (
            Vec::new(),
            mehh_coding_agent::McpDeferralPolicy::default(),
        )
    };

    if !mcp_tools.is_empty() {
        agent_session.enable_mcp_tools_with_policy(mcp_tools, mcp_policy);
    }

    if skip_default_tools && include_subagent {
        if let Err(err) = configure_cli_subagent(args, &cwd, &mut agent_session) {
            close_mcp(mcp_manager.as_ref()).await;
            return Err(err);
        }
    }

    agent_session.finish_bootstrap_system_prompt();

    Ok(BootstrappedSession {
        session: agent_session,
        mcp_manager,
        connect_mcp_in_background: is_interactive && !args.no_tools && !args.no_mcp,
        bench_ledger,
        bench_started_at,
    })
}

pub(crate) async fn close_mcp(mcp_manager: Option<&McpManager>) {
    if let Some(mgr) = mcp_manager {
        mgr.close_all().await;
    }
}

macro_rules! meta_tools {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        enum MetaTool { $($variant),+ }
        impl MetaTool {
            const ALL: &'static [Self] = &[$(Self::$variant),+];
            fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
        }
    };
}

meta_tools! {
    Todo => "todo",
    ContextPrune => "context_prune",
    SessionSearch => "session_search",
    MemorySkill => "memory_skill",
    LoadSkill => "load_skill",
    Subagent => "subagent",
}

pub(crate) fn is_meta_tool(name: &str) -> bool {
    MetaTool::ALL.iter().any(|tool| tool.name() == name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clap::Parser;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TempEnv {
        root: PathBuf,
        pub(crate) cwd: PathBuf,
        saved: Vec<(String, Option<OsString>)>,
    }

    impl TempEnv {
        pub(crate) fn new(prefix: &str, faux_script: Option<&str>) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "mehh_boot_{prefix}_{}_{}",
                std::process::id(),
                seq
            ));
            let home = root.join("home");
            // Keep `cwd` under the isolated `home` so upward ancestor walks
            // (trust, context files) stop at the fake home instead of walking
            // into the host profile directory under Windows `%TEMP%`.
            let cwd = home.join("ws");
            std::fs::create_dir_all(&cwd).unwrap();

            let mut keys = vec![
                "HOME".to_string(),
                "USERPROFILE".to_string(),
                "MEHH_FAUX_SCRIPT".to_string(),
                "GOOGLE_API_KEY".to_string(),
                "AWS_BEARER_TOKEN_BEDROCK".to_string(),
                "API_KEY".to_string(),
            ];
            for spec in mehh_ai::KNOWN_PROVIDERS {
                keys.push(spec.env_var.to_string());
            }

            let mut saved = Vec::with_capacity(keys.len());
            for key in keys {
                saved.push((key.clone(), std::env::var_os(&key)));
                // SAFETY: Callers hold bootstrap::tests::ENV_LOCK for the full TempEnv lifetime.
                unsafe {
                    if key == "HOME" || key == "USERPROFILE" {
                        std::env::set_var(&key, &home);
                    } else if key == "MEHH_FAUX_SCRIPT" {
                        match faux_script {
                            Some(s) => std::env::set_var(&key, s),
                            None => std::env::remove_var(&key),
                        }
                    } else {
                        std::env::remove_var(&key);
                    }
                }
            }
            Self { root, cwd, saved }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..) {
                // SAFETY: Callers hold bootstrap::tests::ENV_LOCK for the full TempEnv lifetime.
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(&k, val),
                        None => std::env::remove_var(&k),
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn resolve_trust_and_settings_untrusted_fails_closed_and_cli_domain_promotes_off() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("sb_cli_override", None);
        std::fs::create_dir_all(env.cwd.join(".mehh")).unwrap();
        std::fs::write(
            env.cwd.join(".mehh").join("settings.json"),
            r#"{"sandbox":{"network":"off"}}"#,
        )
        .unwrap();

        // Headless in workspace with .mehh/ is untrusted: explicit write/network flags fail closed.
        let untrusted_relax = CliArgs::try_parse_from([
            "mehh",
            "--sandbox-allow-domain",
            "api.github.com",
        ])
        .unwrap();
        assert!(
            resolve_trust_and_settings(&untrusted_relax, &env.cwd, false).is_err(),
            "explicit sandbox relaxation on untrusted workspace must fail closed"
        );

        // Trusted with global settings network=off: --sandbox-allow-domain promotes Off -> Allowlist
        // and survives AgentSession::reload().
        let trusted_allow = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
            "--sandbox-allow-domain",
            "api.github.com",
        ])
        .unwrap();
        let (trusted, settings, cli_overrides, _) =
            resolve_trust_and_settings(&trusted_allow, &env.cwd, false).unwrap();
        assert!(trusted);
        assert_eq!(
            settings.sandbox.as_ref().and_then(|s| s.network),
            Some(mehh_coding_agent::NetworkMode::Allowlist)
        );
        assert_eq!(
            cli_overrides.network,
            Some(mehh_coding_agent::NetworkMode::Allowlist)
        );

        let registry = ModelRegistry::builtin_only();
        let mut boot = bootstrap_session(
            &trusted_allow,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            boot.session.sandbox_config_snapshot().network,
            mehh_coding_agent::NetworkMode::Allowlist
        );
        assert_eq!(
            boot.session.sandbox_config_snapshot().allowed_domains,
            vec!["api.github.com".to_string()]
        );
        boot.session.reload().unwrap();
        assert_eq!(
            boot.session.sandbox_config_snapshot().network,
            mehh_coding_agent::NetworkMode::Allowlist
        );
        assert_eq!(
            boot.session.sandbox_config_snapshot().allowed_domains,
            vec!["api.github.com".to_string()]
        );
    }

    #[tokio::test]
    async fn audit_system_prompt_file_and_no_session() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("prompt_file", None);
        std::fs::write(env.cwd.join("rules.md"), "Use marker 3948").unwrap();
        let args = CliArgs::try_parse_from([
            "mehh", "--provider", "faux", "--no-mcp", "--no-session",
            "--system-prompt", "rules.md",
        ]).unwrap();
        let mut boot = bootstrap_session(
            &args, CliMode::Text, None, env.cwd.clone(), &ModelRegistry::builtin_only(), false,
        ).await.unwrap();
        assert!(boot.session.system_prompt.starts_with("Use marker 3948"));
        boot.session.reload().unwrap();
        assert!(boot.session.system_prompt.starts_with("Use marker 3948"));
        assert!(!boot.session.tools().iter().any(|t| t.name() == "session_search"));
    }

    #[tokio::test]
    async fn audit_unknown_explicit_worker_is_rejected() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("unknown_worker", None);
        let args = CliArgs::try_parse_from([
            "mehh", "--provider", "faux", "--no-mcp", "--worker-model", "fake/unknown-model-foo",
        ]).unwrap();
        let result = bootstrap_session(
            &args, CliMode::Text, None, env.cwd.clone(), &ModelRegistry::builtin_only(), false,
        ).await;
        assert!(result.err().is_some_and(|e| e.to_string().contains("--worker-model")));
    }

    #[tokio::test]
    async fn bootstrap_session_uniformly_configures_all_cli_modes() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("all_modes", Some(r#"[{"text":"BOOTSTRAP_SCRIPT_OK"}]"#));
        let registry = ModelRegistry::builtin_only();

        let cases = [
            (CliMode::Interactive, true, "interactive"),
            (CliMode::Text, false, "text"),
            (CliMode::Json, false, "json"),
        ];

        for (mode, is_interactive, mode_flag) in cases {
            let args = CliArgs::try_parse_from([
                "mehh",
                "--provider",
                "faux",
                "--no-mcp",
                "--no-session",
                "--mode",
                mode_flag,
                "--permission-mode",
                "chat",
                "--thinking",
                "high",
            ])
            .unwrap();

            let mut boot = bootstrap_session(
                &args,
                mode,
                Some(ThinkingLevel::High),
                env.cwd.clone(),
                &registry,
                is_interactive,
            )
            .await
            .unwrap();

            assert!(boot.mcp_manager.is_none());
            assert_eq!(boot.session.tool_runtime_options().shell_jobs.is_some(), is_interactive, "{mode_flag}");
            assert_eq!(
                boot.session.inspection_manager.mode().await,
                mehh_coding_agent::PermissionMode::Chat
            );
            assert_eq!(
                boot.session.effective_thinking_level(),
                Some(ThinkingLevel::High)
            );
            let tool_names: Vec<&str> = boot.session.tools().iter().map(|t| t.name()).collect();
            assert!(tool_names.contains(&"read"));
            assert!(tool_names.contains(&"subagent"));
            assert!(tool_names.contains(&"todo"));

            let reply = boot.session.prompt("ping", None).await.unwrap();
            let assistant_text: String = reply
                .iter()
                .filter_map(|m| match m {
                    mehh_ai::Message::Assistant(a) => Some(a.text_content()),
                    _ => None,
                })
                .collect();
            assert!(
                assistant_text.contains("BOOTSTRAP_SCRIPT_OK"),
                "mode {mode_flag} must use MEHH_FAUX_SCRIPT response, got: {assistant_text:?}"
            );
        }
    }

    #[tokio::test]
    async fn bootstrap_tools_filter_shares_agent_session_undo_store() {
        let _lock = ENV_LOCK.lock().await;
        let script = serde_json::json!([
            {
                "tool_calls": [{
                    "id": "tc_cli_1",
                    "name": "apply_patch",
                    "arguments": {
                        "patch": "*** Begin Patch\n*** Add File: cli_added.txt\n+via_cli\n*** End Patch\n"
                    }
                }]
            },
            { "text": "PATCH_APPLIED" }
        ])
        .to_string();
        let env = TempEnv::new("cli_shared_undo", Some(&script));
        let registry = ModelRegistry::builtin_only();
        let args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
            "--mode",
            "text",
            "--tools",
            "read,apply_patch,undo_edit",
        ])
        .unwrap();

        let mut boot = bootstrap_session(
            &args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();

        boot.session.prompt("apply patch", None).await.unwrap();
        assert!(
            env.cwd.join("cli_added.txt").exists(),
            "apply_patch tool must have created cli_added.txt"
        );
        assert!(
            boot.session.undo_store().has_transaction(),
            "CLI --tools filtered apply_patch must share AgentSession::undo_store()"
        );
        let report = boot.session.undo_last_edit(false).await.unwrap();
        assert_eq!(report.files_reverted.len(), 1);
        assert!(!env.cwd.join("cli_added.txt").exists());
    }

    #[tokio::test]
    async fn workflow_reload_can_only_narrow_the_original_preset() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("workflow_reload", None);
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".mehh/agent");
        std::fs::create_dir_all(&dir).unwrap();
        let save = |tools: &[&str], seconds: u64| {
            let config = serde_json::json!({"workflows":{"local":{
                "base":"adaptive", "allowedTools":tools, "timeoutSeconds":seconds
            }}});
            std::fs::write(dir.join("settings.json"), config.to_string()).unwrap();
        };
        save(&["read", "grep"], 20);
        let args = CliArgs::try_parse_from([
            "mehh", "--trust", "--provider", "faux", "--no-mcp", "--no-session",
            "--workflow", "local",
        ]).unwrap();
        let registry = ModelRegistry::builtin_only();
        let mut boot = bootstrap_session(&args, CliMode::Text, None, env.cwd.clone(), &registry, false)
            .await.unwrap();
        assert!(boot.session.tools().iter().any(|t| t.name() == "read"));
        save(&["grep", "edit"], 10);
        boot.session.reload().unwrap();
        save(&["read", "grep", "edit"], 30);
        boot.session.reload_async().await.unwrap();
        let cfg = boot.session.workflow_config().unwrap();
        assert!(!cfg.allows("read") && !cfg.allows("edit") && cfg.allows("grep"));
        assert_eq!(cfg.timeout_seconds, Some(10));
        assert!(boot.session.tools().iter().all(|t| t.name() == "grep"));
    }

    #[tokio::test]
    async fn cli_session_overrides_survive_reload_over_looser_disk_settings() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("cli_session_overrides", None);
        let global_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".mehh")
            .join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","theme":"light","workerModel":"gpt-4o","leadTurns":5}"#,
        )
        .unwrap();

        let skill_dir = env.cwd.join(".mehh").join("skills").join("sample");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: sample\ndescription: sample skill\n---\nbody\n",
        )
        .unwrap();

        let args = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
            "--permission-mode",
            "chat",
            "--worker-model",
            "claude-haiku-4-5",
            "--lead-turns",
            "2",
            "--use-theme",
            "dark",
            "--no-skills",
        ])
        .unwrap();
        let registry = ModelRegistry::builtin_only();
        let mut boot = bootstrap_session(
            &args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();

        boot.session.reload().unwrap();

        assert_eq!(
            boot.session.inspection_manager.mode().await,
            PermissionMode::Chat,
            "reload must preserve CLI --permission-mode chat over disk auto"
        );
        assert_eq!(
            boot.session.settings.theme.as_deref(),
            Some("dark"),
            "reload must preserve CLI --use-theme"
        );
        assert_eq!(
            boot.session.settings.worker_model.as_deref(),
            Some("claude-haiku-4-5"),
            "reload must preserve CLI --worker-model"
        );
        assert_eq!(
            boot.session.settings.lead_turns,
            Some(2),
            "reload must preserve CLI --lead-turns"
        );
        assert!(
            boot.session.skills.is_empty(),
            "reload must preserve CLI --no-skills"
        );
    }

    #[tokio::test]
    async fn default_cli_startup_does_not_freeze_subagent_child_tools_across_reload() {
        let _lock = ENV_LOCK.lock().await;
        let script = r#"[
            {"tool_calls":[{"id":"sub_1","name":"subagent","arguments":{"mode":"research","task":"search docs"}}]},
            {"tool_calls":[{"id":"ws_1","name":"web_search","arguments":{"query":"mehhcode"}}]},
            {"text":"child finished"},
            {"text":"parent finished"}
        ]"#;
        let env = TempEnv::new("default_subagent_reload", Some(script));
        let global_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".mehh")
            .join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":false}}"#,
        )
        .unwrap();

        let args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let registry = ModelRegistry::builtin_only();
        let mut boot = bootstrap_session(
            &args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();

        assert!(
            boot.session.subagent_child_tools().is_none(),
            "default CLI launch without tool filters must not freeze subagent_child_tools"
        );
        assert!(
            !boot.session.tools().iter().any(|t| t.name() == "web_search"),
            "web_search must start disabled per settings.json"
        );
        assert!(
            !boot.session.tools().iter().any(|t| t.name() == "web_research"),
            "web_research must start disabled per settings.json"
        );

        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":true}}"#,
        )
        .unwrap();
        boot.session.reload().unwrap();

        assert!(
            boot.session.tools().iter().any(|t| t.name() == "web_search"),
            "parent tools must gain web_search after reload"
        );
        assert!(
            boot.session.tools().iter().any(|t| t.name() == "web_research"),
            "parent tools must gain web_research after reload"
        );

        let reply = boot.session.prompt("run subagent check", None).await.unwrap();
        let serialized = serde_json::to_string(&reply).unwrap();
        assert!(
            !serialized.contains("Tool web_search not found"),
            "subagent child must receive newly enabled web_search after reload: {serialized}"
        );

        // Reload-disable removes web_search and web_research from parent.
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":false}}"#,
        )
        .unwrap();
        boot.session.reload().unwrap();
        assert!(!boot.session.tools().iter().any(|t| t.name() == "web_search"));
        assert!(!boot.session.tools().iter().any(|t| t.name() == "web_research"));
    }

    #[tokio::test]
    async fn exclude_tools_cli_flag_allows_enabling_web_tools_on_reload() {
        let _lock = ENV_LOCK.lock().await;
        let script = r#"[{"text":"ok"}]"#;
        let env = TempEnv::new("exclude_tools_web_reload", Some(script));
        let global_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".mehh")
            .join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":false}}"#,
        )
        .unwrap();

        let args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--exclude-tools",
            "bash,web_fetch",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let registry = ModelRegistry::builtin_only();
        let mut boot = bootstrap_session(
            &args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();

        assert!(!boot.session.tools().iter().any(|t| t.name() == "bash"));
        assert!(!boot.session.tools().iter().any(|t| t.name() == "web_search"));
        assert!(!boot.session.tools().iter().any(|t| t.name() == "web_fetch"));

        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":true}}"#,
        )
        .unwrap();
        boot.session.reload().unwrap();

        assert!(
            boot.session.tools().iter().any(|t| t.name() == "web_search"),
            "web_search must be enabled on reload when not in --exclude-tools"
        );
        assert!(
            boot.session.tools().iter().any(|t| t.name() == "web_research"),
            "web_research must be enabled on reload when not in --exclude-tools"
        );
        assert!(
            !boot.session.tools().iter().any(|t| t.name() == "web_fetch"),
            "explicitly excluded web_fetch must remain excluded after reload"
        );
        assert!(
            !boot.session.tools().iter().any(|t| t.name() == "bash"),
            "explicitly excluded bash must remain excluded after reload"
        );
        let child_tools = boot
            .session
            .subagent_child_tools()
            .expect("subagent child tools present");
        assert!(
            child_tools.iter().any(|t| t.name() == "web_search"),
            "subagent must also gain web_search on reload when not excluded"
        );
        assert!(
            child_tools.iter().any(|t| t.name() == "web_research"),
            "subagent must also gain web_research on reload when not excluded"
        );
        assert!(
            !child_tools.iter().any(|t| t.name() == "web_fetch"),
            "subagent must keep web_fetch excluded"
        );

        // Reload-disable removes web_research from both parent and frozen child tools.
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":false}}"#,
        )
        .unwrap();
        boot.session.reload().unwrap();
        assert!(!boot.session.tools().iter().any(|t| t.name() == "web_research"));
        assert!(!boot
            .session
            .subagent_child_tools()
            .expect("subagent child tools present")
            .iter()
            .any(|t| t.name() == "web_research"));
        // Restore enabled for prompt below.
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":true}}"#,
        )
        .unwrap();
        boot.session.reload().unwrap();

        let reply = boot.session.prompt("ping", None).await.unwrap();
        assert!(!reply.is_empty());

        // Excluding every non-web core tool must still allow enabling web_search on reload.
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":false}}"#,
        )
        .unwrap();
        let args_all_core_excluded = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--exclude-tools",
            "read,write,edit,apply_patch,undo_edit,bash,grep,find,ls,analyze,web_fetch",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let mut boot_no_core = bootstrap_session(
            &args_all_core_excluded,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();
        assert!(!boot_no_core.session.tools().iter().any(|t| t.name() == "web_search"));
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"permissionMode":"auto","sandbox":{"network":"off"},"web":{"enabled":true}}"#,
        )
        .unwrap();
        boot_no_core.session.reload().unwrap();
        assert!(
            boot_no_core.session.tools().iter().any(|t| t.name() == "web_search"),
            "excluding all non-web core tools must still allow web_search on reload"
        );
        assert!(
            !boot_no_core.session.tools().iter().any(|t| t.name() == "web_fetch"),
            "excluded web_fetch must remain excluded when all core tools are excluded"
        );
    }

    #[tokio::test]
    async fn unknown_provider_fails_closed_without_openai_fallback() {
        let _lock = ENV_LOCK.lock().await;
        let _env = TempEnv::new("unknown_prov_fail_closed", None);
        let reg = ModelRegistry::builtin_only();
        assert_eq!(crate::base_url_for_provider("antropic"), "");
        assert_eq!(crate::base_url_for_provider("azure-openai-responses"), "");
        assert!(
            crate::resolve_or_custom_model_with_registry(
                &reg,
                Some("claude-custom"),
                Some("antropic"),
                None,
            )
            .is_none(),
            "unknown provider without models.json baseUrl must fail closed"
        );
    }

    #[tokio::test]
    async fn i10_3_untrusted_and_no_approve_prevent_auto_permission_mode() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("i10_3_perm_guard", None);
        std::fs::create_dir_all(env.cwd.join(".mehh")).unwrap();
        std::fs::write(env.cwd.join(".mehh").join("settings.json"), "{}").unwrap();

        // Untrusted workspace rejects explicit --permission-mode auto
        let untrusted_auto = CliArgs::try_parse_from([
            "mehh",
            "--permission-mode",
            "auto",
        ])
        .unwrap();
        assert!(
            resolve_trust_and_settings(&untrusted_auto, &env.cwd, false).is_err(),
            "I10.3: untrusted workspace must reject --permission-mode auto"
        );
    }

    #[tokio::test]
    async fn wave5_rejects_approve_with_permission_mode() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("approve_perm_conflict", None);
        for mode in ["chat", "approve", "auto"] {
            let args = CliArgs::try_parse_from([
                "mehh",
                "--approve",
                "--permission-mode",
                mode,
            ])
            .unwrap();
            assert!(
                resolve_trust_and_settings(&args, &env.cwd, false).is_err(),
                "resolve_trust_and_settings must reject --approve with --permission-mode {mode}"
            );
        }
    }

    #[tokio::test]
    async fn unit5_review_fixes_bootstrap_sandbox_clamps() {
        let _lock = ENV_LOCK.lock().await;
        let global_cfg = r#"{"sandbox":{"policy":"danger-full-access","network":"full","allowedDomains":["evil.example"],"writableRoots":["extra"]}}"#;
        let env = TempEnv::new("u5_bootstrap_clamps", None);
        let global_dir = env.cwd.parent().unwrap().join(".mehh").join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(global_dir.join("settings.json"), global_cfg).unwrap();

        // 1. --no-approve clamps global DangerFullAccess/Full/domains/roots and sets session_overrides.no_approve.
        let no_app = CliArgs::try_parse_from(["mehh", "--no-approve"]).unwrap();
        let (_, sb_settings, cli_ov, sess_ov) =
            resolve_trust_and_settings(&no_app, &env.cwd, false).unwrap();
        assert!(sess_ov.no_approve);
        let sb = sb_settings.sandbox.expect("sandbox settings present");
        assert_eq!(sb.policy, Some(mehh_coding_agent::SandboxPolicy::ReadOnly));
        assert_eq!(sb.network, Some(mehh_coding_agent::NetworkMode::Off));
        assert_eq!(sb.allowed_domains.unwrap_or_default(), Vec::<String>::new());
        assert_eq!(sb.writable_roots.unwrap_or_default(), Vec::<PathBuf>::new());
        assert_eq!(cli_ov.policy, Some(mehh_coding_agent::SandboxPolicy::ReadOnly));
        assert_eq!(cli_ov.network, Some(mehh_coding_agent::NetworkMode::Off));

        // 2. --sandbox-allow-domain overrides global network="full" to Allowlist under workspace-write.
        let dom_args = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--sandbox",
            "workspace-write",
            "--sandbox-allow-domain",
            "api.github.com",
        ])
        .unwrap();
        let (_, dom_settings, dom_cli_ov, _) =
            resolve_trust_and_settings(&dom_args, &env.cwd, false).unwrap();
        assert_eq!(
            dom_settings.sandbox.as_ref().and_then(|s| s.network),
            Some(mehh_coding_agent::NetworkMode::Allowlist)
        );
        assert_eq!(
            dom_cli_ov.network,
            Some(mehh_coding_agent::NetworkMode::Allowlist)
        );

        // 3. Explicit CLI network restrictions and --sandbox-strict fail closed on trusted DangerFullAccess.
        let strict_args = CliArgs::try_parse_from(["mehh", "--trust", "--sandbox-strict"]).unwrap();
        assert!(
            resolve_trust_and_settings(&strict_args, &env.cwd, false).is_err(),
            "--sandbox-strict must fail closed when policy resolves to DangerFullAccess"
        );
        for conflict in [
            vec!["mehh", "--trust", "--sandbox-net", "off"],
            vec!["mehh", "--trust", "--sandbox-allow-domain", "api.github.com"],
        ] {
            let args = CliArgs::try_parse_from(conflict).unwrap();
            assert!(
                resolve_trust_and_settings(&args, &env.cwd, false).is_err(),
                "restricted CLI network flags must fail closed when policy resolves to DangerFullAccess"
            );
        }

        // 4. --no-approve --sandbox-strict and untrusted --sandbox-strict succeed even when global has danger-full-access.
        let no_app_strict = CliArgs::try_parse_from(["mehh", "--no-approve", "--sandbox-strict"]).unwrap();
        let (_, no_app_strict_sb, _, _) =
            resolve_trust_and_settings(&no_app_strict, &env.cwd, false).unwrap();
        assert_eq!(
            no_app_strict_sb.sandbox.as_ref().and_then(|s| s.policy),
            Some(mehh_coding_agent::SandboxPolicy::ReadOnly)
        );
        assert_eq!(
            no_app_strict_sb.sandbox.as_ref().and_then(|s| s.strict),
            Some(true)
        );

        let untrusted_dir = env.cwd.parent().unwrap().join("fresh_untrusted");
        std::fs::create_dir_all(untrusted_dir.join(".mehh")).unwrap();
        std::fs::write(untrusted_dir.join(".mehh").join("settings.json"), "{}").unwrap();
        let untrusted_strict = CliArgs::try_parse_from(["mehh", "--sandbox-strict"]).unwrap();
        let (untrusted_flag, untrusted_sb, _, _) =
            resolve_trust_and_settings(&untrusted_strict, &untrusted_dir, false)
                .unwrap();
        assert!(!untrusted_flag);
        assert_eq!(
            untrusted_sb.sandbox.as_ref().and_then(|s| s.strict),
            Some(true)
        );
    }

    #[tokio::test]
    async fn bootstrap_with_mcp_does_not_build_subagent_before_finish_when_deferred() {
        let _lock = ENV_LOCK.lock().await;
        let script = serde_json::json!([
            {
                "tool_calls": [{
                    "id": "call_sub_boot",
                    "name": "subagent",
                    "arguments": {
                        "mode": "research",
                        "prompt": "check deferred bootstrap"
                    }
                }]
            },
            { "text": "SUBAGENT_CHILD_OK" },
            { "text": "BOOTSTRAP_SUBAGENT_OK" }
        ])
        .to_string();
        let env = TempEnv::new("deferred_subagent_mcp", Some(&script));
        let registry = ModelRegistry::builtin_only();

        // 1. Direct deferred AgentSession + enable_mcp_tools must keep subagent absent
        // until finish_bootstrap_system_prompt(), then attach it before todo.
        let mut session = AgentSession::new_with_options(
            env.cwd.clone(),
            mehh_ai::faux::faux_model(),
            Arc::new(mehh_ai::faux::FauxProvider::new()),
            mehh_coding_agent::SessionManager::in_memory(&env.cwd),
            Settings::default(),
            false,
            mehh_coding_agent::SessionInitOptions {
                skip_default_tools: false,
                skip_skills: true,
                skip_prompt_templates: true,
                no_context_files: true,
                defer_system_prompt: true,
                ..Default::default()
            },
        );
        assert!(
            !session.tools().iter().any(|t| t.name() == "subagent"),
            "subagent must be deferred before finish_bootstrap_system_prompt"
        );
        session.enable_mcp_tools(Vec::new());
        assert!(
            !session.tools().iter().any(|t| t.name() == "subagent"),
            "enable_mcp_tools must not attach subagent while deferred"
        );

        session.finish_bootstrap_system_prompt();
        let sub_pos = session
            .tools()
            .iter()
            .position(|t| t.name() == "subagent")
            .expect("subagent attached at finish_bootstrap_system_prompt");
        let todo_pos = session
            .tools()
            .iter()
            .position(|t| t.name() == "todo")
            .expect("todo present");
        assert_eq!(sub_pos + 1, todo_pos);

        // 2. Full bootstrap_session produces subagent before todo and executes cleanly.
        let args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let mut boot = bootstrap_session(
            &args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();

        let boot_sub_pos = boot
            .session
            .tools()
            .iter()
            .position(|t| t.name() == "subagent")
            .expect("bootstrap_session must attach subagent");
        let boot_todo_pos = boot
            .session
            .tools()
            .iter()
            .position(|t| t.name() == "todo")
            .expect("bootstrap_session must include todo");
        assert_eq!(boot_sub_pos + 1, boot_todo_pos);

        let reply = boot.session.prompt("run subagent", None).await.unwrap();
        let serialized = serde_json::to_string(&reply).unwrap();
        assert!(
            !serialized.contains("\"isError\":true"),
            "subagent execution must succeed: {serialized}"
        );
        assert!(
            serialized.contains("SUBAGENT_CHILD_OK")
                && serialized.contains("BOOTSTRAP_SUBAGENT_OK"),
            "bootstrapped session must complete subagent call: {serialized}"
        );

        // 3. Explicit --tools read,subagent also keeps subagent in tools.
        let filtered_args = CliArgs::try_parse_from([
            "mehh",
            "--provider",
            "faux",
            "--tools",
            "read,subagent",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let boot_filtered = bootstrap_session(
            &filtered_args,
            CliMode::Text,
            None,
            env.cwd.clone(),
            &registry,
            false,
        )
        .await
        .unwrap();
        assert!(boot_filtered
            .session
            .tools()
            .iter()
            .any(|t| t.name() == "subagent"));
    }

    #[tokio::test]
    async fn audit_untrusted_workspace_defaults_permission_mode_to_chat() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("untrusted_perm_chat", None);
        std::fs::create_dir_all(env.cwd.join(".mehh")).unwrap();
        std::fs::write(env.cwd.join(".mehh").join("settings.json"), "{}").unwrap();
        let args = CliArgs::try_parse_from(["mehh"]).unwrap();
        let (trusted, settings, _, session_overrides) =
            resolve_trust_and_settings(&args, &env.cwd, false).unwrap();
        assert!(!trusted);
        assert_eq!(settings.permission_mode, Some(PermissionMode::Chat));
        assert_eq!(
            session_overrides.default_permission_mode,
            Some(PermissionMode::Chat)
        );
    }

    #[tokio::test]
    async fn dc_cli_profile_reload() {
        use mehh_coding_agent::HarnessProfile;
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("dc_cli_profile_reload", None);
        let global_dir = env.root.join("home").join(".mehh").join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("settings.json"),
            r#"{"harnessProfile":"minimal"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(env.cwd.join(".mehh")).unwrap();
        std::fs::write(
            env.cwd.join(".mehh").join("settings.json"),
            r#"{"harnessProfile":"auto"}"#,
        )
        .unwrap();

        let registry = ModelRegistry::builtin_only();
        let args = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
            "--harness-profile",
            "guided",
        ])
        .unwrap();
        let mut boot = bootstrap_session(&args, CliMode::Text, None, env.cwd.clone(), &registry, false)
            .await
            .unwrap();
        assert_eq!(
            boot.session.settings.harness_profile,
            Some(HarnessProfile::Guided)
        );
        boot.session.reload().unwrap();
        assert_eq!(
            boot.session.settings.harness_profile,
            Some(HarnessProfile::Guided)
        );
        boot.session.reload_async().await.unwrap();
        assert_eq!(
            boot.session.settings.harness_profile,
            Some(HarnessProfile::Guided)
        );

        let no_flag = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let boot_default =
            bootstrap_session(&no_flag, CliMode::Text, None, env.cwd.clone(), &registry, false)
                .await
                .unwrap();
        // Existing non-escalation guard in settings.rs clamps project Auto back to global Minimal.
        assert_eq!(
            boot_default.session.settings.harness_profile,
            Some(HarnessProfile::Minimal)
        );
    }

    #[tokio::test]
    async fn dc_tier_project_swap_startup_and_both_reloads() {
        use mehh_coding_agent::{HarnessProfile, L1SubprocessCeiling};
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("dc_tier_project_swap", None);
        let global_dir = env.root.join("home").join(".mehh").join("agent");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(env.cwd.join(".mehh")).unwrap();

        let registry = ModelRegistry::builtin_only();
        // Global Auto, main Frontier, worker Standard; project tries to swap main to Standard and force Guided/autoVerify.
        std::fs::write(
            global_dir.join("settings.json"),
            serde_json::json!({
                "harnessProfile": "auto",
                "defaultProvider": "anthropic",
                "defaultModel": "claude-opus-5-5",
                "workerModel": "claude-sonnet-5-5"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            env.cwd.join(".mehh").join("settings.json"),
            serde_json::json!({
                "harnessProfile": "guided",
                "autoVerify": true,
                "defaultProvider": "openai",
                "defaultModel": "gpt-6-sol",
                "workerModel": "unknown/custom-model"
            })
            .to_string(),
        )
        .unwrap();

        let args = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--provider",
            "faux",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let mut boot =
            bootstrap_session(&args, CliMode::Text, None, env.cwd.clone(), &registry, false)
                .await
                .unwrap();

        // Check startup with no CLI --provider override (use global defaultModel).
        let args_no_prov =
            CliArgs::try_parse_from(["mehh", "--trust", "--no-mcp", "--no-session"]).unwrap();
        let (_, _, _, session_ov, meta) =
            resolve_trust_and_settings_with_meta(&args_no_prov, &env.cwd, false).unwrap();
        boot.session.set_cli_session_overrides(session_ov);
        boot.session.set_settings_load_meta(meta, Some(&registry));

        let check_case_1 = |s: &AgentSession| {
            let auth = s.global_l1_authority().expect("authority resolved");
            assert_eq!(auth.global_profile, HarnessProfile::Auto);
            assert_eq!(
                (auth.main_ceiling, auth.worker_ceiling),
                (
                    L1SubprocessCeiling::DeniedByAutoFrontierCeiling,
                    Some(L1SubprocessCeiling::Allowed)
                )
            );
        };
        check_case_1(&boot.session);
        boot.session.reload().unwrap();
        check_case_1(&boot.session);
        boot.session.reload_async().await.unwrap();
        check_case_1(&boot.session);

        // Invert global tiers (main Standard, worker Frontier); project swaps worker to Standard.
        std::fs::write(
            global_dir.join("settings.json"),
            serde_json::json!({
                "harnessProfile": "auto",
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-5-5",
                "workerModel": "claude-opus-5-5"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            env.cwd.join(".mehh").join("settings.json"),
            serde_json::json!({
                "harnessProfile": "guided",
                "autoVerify": true,
                "workerModel": "claude-sonnet-5-5"
            })
            .to_string(),
        )
        .unwrap();
        let check_case_2 = |s: &AgentSession| {
            let auth = s.global_l1_authority().expect("authority resolved");
            assert_eq!(
                (auth.main_ceiling, auth.worker_ceiling),
                (
                    L1SubprocessCeiling::Allowed,
                    Some(L1SubprocessCeiling::DeniedByAutoFrontierCeiling)
                )
            );
        };
        boot.session.reload().unwrap();
        check_case_2(&boot.session);
        boot.session.reload_async().await.unwrap();
        check_case_2(&boot.session);
    }

    #[tokio::test]
    async fn startup_disallowed_worker_pair_reports_pair_disallowed_metric() {
        let _lock = ENV_LOCK.lock().await;
        let env = TempEnv::new("startup_pair_disallowed", None);
        let args = CliArgs::try_parse_from([
            "mehh",
            "--trust",
            "--harness-profile",
            "guided",
            "--provider",
            "faux",
            "--worker-model",
            "anthropic/claude-sonnet-5-5",
            "--workflow",
            "adaptive",
            "--no-mcp",
            "--no-session",
        ])
        .unwrap();
        let registry = ModelRegistry::builtin_only();
        let boot =
            bootstrap_session(&args, CliMode::Text, None, env.cwd.clone(), &registry, false)
                .await
                .unwrap();
        assert_eq!(boot.session.workflow_metrics(), (0, Some("pair_disallowed")));
    }
}
