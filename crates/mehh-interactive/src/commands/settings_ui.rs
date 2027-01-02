use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SettingId {
    PermissionMode,
    DefaultThinkingLevel,
    AutoCompact,
    Theme,
    HideThinkingBlock,
    SteeringMode,
    FollowUpMode,
    CacheRetention,
    SandboxPolicy,
    SandboxNetwork,
    SandboxStrict,
    HarnessProfile,
    StickyLeadWorker,
    AuxiliaryModel,
    AutoVerify,
}

pub(super) struct SettingSpec {
    pub(super) id: SettingId,
    pub(super) key: &'static str,
    pub(super) aliases: &'static [&'static str],
    pub(super) label: &'static str,
    pub(super) category: &'static str,
    pub(super) description: &'static str,
    pub(super) autocomplete_description: &'static str,
}

pub(super) const SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        id: SettingId::PermissionMode,
        key: "permission_mode",
        aliases: &["permission", "mode"],
        label: "Permission mode",
        category: "SAFETY & AGENT",
        description: "Controls when the agent asks before running tools or shell commands",
        autocomplete_description: "Approval policy (chat / approve / smart_approve / auto)",
    },
    SettingSpec {
        id: SettingId::DefaultThinkingLevel,
        key: "default_thinking_level",
        aliases: &["thinking", "thinking_level", "thinking_effort"],
        label: "Thinking effort",
        category: "SAFETY & AGENT",
        description: "Default reasoning depth for supported models",
        autocomplete_description: "Thinking effort (off / minimal / low / medium / high / xhigh / max)",
    },
    SettingSpec {
        id: SettingId::AutoCompact,
        key: "auto_compact",
        aliases: &["compact"],
        label: "Auto-compact",
        category: "SAFETY & AGENT",
        description: "Automatically summarize older history before hitting the context limit",
        autocomplete_description: "Auto-compact context (on / off)",
    },
    SettingSpec {
        id: SettingId::Theme,
        key: "theme",
        aliases: &["color_theme"],
        label: "Color theme",
        category: "APPEARANCE",
        description: "Terminal color palette (built-in or ~/.mehh/agent/themes)",
        autocomplete_description: "Color theme (built-in / custom)",
    },
    SettingSpec {
        id: SettingId::HideThinkingBlock,
        key: "hide_thinking_block",
        aliases: &["hide_thinking", "thinking_blocks"],
        label: "Thinking blocks",
        category: "APPEARANCE",
        description: "Show or hide model reasoning blocks in transcript (Ctrl+T toggles expand)",
        autocomplete_description: "Thinking blocks (show / hide)",
    },
    SettingSpec {
        id: SettingId::SteeringMode,
        key: "steering_mode",
        aliases: &["steering", "mid_turn"],
        label: "Mid-turn messages",
        category: "MESSAGE QUEUES",
        description: "How messages sent while the agent is busy are delivered (steering)",
        autocomplete_description: "Mid-turn messages (one-at-a-time / all)",
    },
    SettingSpec {
        id: SettingId::FollowUpMode,
        key: "follow_up_mode",
        aliases: &["follow_up", "followup"],
        label: "Follow-up queue",
        category: "MESSAGE QUEUES",
        description: "How follow-ups queued with Alt+Enter or /follow-up run after a turn",
        autocomplete_description: "Follow-up queue (one-at-a-time / all)",
    },
    SettingSpec {
        id: SettingId::CacheRetention,
        key: "cache_retention",
        aliases: &["cache", "prompt_cache"],
        label: "Prompt cache",
        category: "PERFORMANCE",
        description: "Prompt cache retention tier for supported models",
        autocomplete_description: "Prompt cache retention (short / long / none)",
    },
    SettingSpec {
        id: SettingId::SandboxPolicy,
        key: "sandbox_policy",
        aliases: &["sandbox"],
        label: "Sandbox policy",
        category: "SANDBOX",
        description: "OS sandbox filesystem confinement for shell tools and MCP servers",
        autocomplete_description: "Sandbox filesystem policy (read-only / workspace-write / full-access)",
    },
    SettingSpec {
        id: SettingId::SandboxNetwork,
        key: "sandbox_network",
        aliases: &["sandbox_net"],
        label: "Sandbox network",
        category: "SANDBOX",
        description: "Outbound network containment mode inside sandboxed commands",
        autocomplete_description: "Sandbox network mode (off / allowlist / full)",
    },
    SettingSpec {
        id: SettingId::SandboxStrict,
        key: "sandbox_strict",
        aliases: &["strict"],
        label: "Sandbox strict",
        category: "SANDBOX",
        description: "Fail closed instead of degrading when native OS sandbox is partial",
        autocomplete_description: "Fail closed when native sandbox is degraded (on / off)",
    },
    SettingSpec {
        id: SettingId::HarnessProfile,
        key: "harness_profile",
        aliases: &["profile"],
        label: "Harness profile",
        category: "PERFORMANCE",
        description: "Prompt verbosity and harness discipline profile",
        autocomplete_description: "Harness discipline profile (auto / minimal / guided)",
    },
    SettingSpec {
        id: SettingId::StickyLeadWorker,
        key: "sticky_lead_worker",
        aliases: &["sticky_worker"],
        label: "Sticky lead/worker",
        category: "PERFORMANCE",
        description: "Lock routing to Lead after a Worker escalation",
        autocomplete_description: "Lock Lead after Worker escalation (on / off)",
    },
    SettingSpec {
        id: SettingId::AuxiliaryModel,
        key: "auxiliary_model",
        aliases: &["aux_model"],
        label: "Auxiliary model",
        category: "PERFORMANCE",
        description: "Dedicated cheap model for compaction summaries (/settings auxiliary_model <id>)",
        autocomplete_description: "Model ID for compaction summaries (or none)",
    },
    SettingSpec {
        id: SettingId::AutoVerify,
        key: "auto_verify",
        aliases: &["autoverify"],
        label: "Post-edit auto-verify",
        category: "PERFORMANCE",
        description: "Run fast syntax + sandboxed toolchain checks after file mutations (auto = guided only)",
        autocomplete_description: "Post-edit syntax & toolchain verification (auto / on / off)",
    },
];

pub(super) fn find_setting_spec(raw: &str) -> Option<&'static SettingSpec> {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    SETTING_SPECS
        .iter()
        .find(|spec| spec.key == normalized || spec.aliases.contains(&normalized.as_str()))
}

/// Copies a single interactive toggle from one settings set into another.
///
/// The remaining keys (model, provider, limits) belong to the user's machine or
/// project and are never overwritten by an interactive toggle.
pub fn copy_toggle(target: &mut Settings, source: &Settings, key: &str) {
    if key == "default_provider" {
        target.default_provider = source.default_provider.clone();
        return;
    }
    if key == "default_model" {
        target.default_model = source.default_model.clone();
        return;
    }
    let Some(spec) = SETTING_SPECS.iter().find(|s| s.key == key) else {
        debug_assert!(false, "unhandled copy_toggle key: {key}");
        return;
    };
    match spec.id {
        SettingId::PermissionMode => target.permission_mode = source.permission_mode,
        SettingId::Theme => target.theme = source.theme.clone(),
        SettingId::SteeringMode => target.steering_mode = source.steering_mode,
        SettingId::FollowUpMode => target.follow_up_mode = source.follow_up_mode,
        SettingId::DefaultThinkingLevel => {
            target.default_thinking_level = source.default_thinking_level;
        }
        SettingId::HideThinkingBlock => target.hide_thinking_block = source.hide_thinking_block,
        SettingId::AutoCompact => target.auto_compact = source.auto_compact,
        SettingId::CacheRetention => target.cache_retention = source.cache_retention,
        SettingId::HarnessProfile => target.harness_profile = source.harness_profile,
        SettingId::StickyLeadWorker => target.sticky_lead_worker = source.sticky_lead_worker,
        SettingId::AuxiliaryModel => target.auxiliary_model = source.auxiliary_model.clone(),
        SettingId::AutoVerify => target.auto_verify = source.auto_verify,
        SettingId::SandboxPolicy => {
            if let Some(p) = source.sandbox.as_ref().and_then(|s| s.policy) {
                target.sandbox.get_or_insert_with(Default::default).policy = Some(p);
            }
        }
        SettingId::SandboxNetwork => {
            if let Some(n) = source.sandbox.as_ref().and_then(|s| s.network) {
                target.sandbox.get_or_insert_with(Default::default).network = Some(n);
            }
        }
        SettingId::SandboxStrict => {
            if let Some(st) = source.sandbox.as_ref().and_then(|s| s.strict) {
                target.sandbox.get_or_insert_with(Default::default).strict = Some(st);
            }
        }
    }
}

/// Persists one or more interactive settings asynchronously via `spawn_blocking`
/// so OS file locking never stalls the UI event loop.
pub(crate) async fn persist_settings_keys_async(
    settings: Settings,
    keys: Vec<String>,
    path: Option<PathBuf>,
) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || {
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        persist_settings_keys(&settings, &key_refs, path.as_deref())
    })
    .await
    .map_err(|e| anyhow::anyhow!("Settings persistence task failed: {e}"))?
}

/// Persists one or more interactive settings in a single read-modify-write cycle.
///
/// The target file is loaded first, so a malformed file is reported instead of
/// overwritten, and only the changed keys are written, so project-local values of
/// the other keys are not promoted into the global configuration.
pub(crate) fn persist_settings_keys(
    settings: &Settings,
    keys: &[&str],
    path: Option<&Path>,
) -> anyhow::Result<()> {
    let file_path = match path {
        Some(p) => p.to_path_buf(),
        None => SettingsManager::global_path()?,
    };
    mehh_coding_agent::file_lock::with_file_lock(&file_path, || {
        let mut target = SettingsManager::load_file(&file_path)?;
        for &key in keys {
            copy_toggle(&mut target, settings, key);
        }
        SettingsManager::save_file_unlocked(&file_path, &target)
    })
}

/// Persists a single interactive setting.
pub fn persist_settings(settings: &Settings, key: &str, path: Option<&Path>) -> anyhow::Result<()> {
    persist_settings_keys(settings, &[key], path)
}

pub(super) fn mehh_themes_dir() -> Option<PathBuf> {
    mehh_ai::user_home_dir().map(|home| home.join(".mehh").join("agent").join("themes"))
}

pub(super) fn queue_mode_label(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::OneAtATime => "one-at-a-time",
        QueueMode::All => "all",
    }
}

/// Status line shown after an approval decision saved a permission rule.
/// `save_result` is `None` for a session-only rule, which is never persisted.
pub(crate) fn permission_rule_status_message(
    persist_rule: bool,
    tool_name: &str,
    save_result: Option<&anyhow::Result<()>>,
    rule: Option<&mehh_coding_agent::permissions::PermissionRule>,
) -> String {
    let scope = if persist_rule { "Rule" } else { "Session rule" };
    match save_result {
        Some(Err(e)) => format!("Could not save rule: {e}"),
        Some(Ok(())) | None => {
            let detail = rule.and_then(|r| {
                r.arg_prefix
                    .as_deref()
                    .map(|p| format!(" (arg_prefix: '{p}')"))
                    .or_else(|| r.path_glob.as_deref().map(|g| format!(" (path: '{g}')")))
            });
            format!(
                "{scope} added: allow '{tool_name}'{}",
                detail.unwrap_or_default()
            )
        }
    }
}

/// Human readable label for a thinking level.
pub fn thinking_level_label(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// Discovers built-in themes plus any `.json` files in `~/.mehh/agent/themes/`.
pub(crate) fn discover_available_themes() -> Vec<String> {
    let mut themes: Vec<String> = Theme::PRESETS.iter().map(|s| s.to_string()).collect();
    if let Some(dir) = mehh_themes_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut custom: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|entry| {
                    let path = entry.path();
                    if !path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                    {
                        return None;
                    }
                    let is_file = entry
                        .file_type()
                        .map(|ft| ft.is_file() || (ft.is_symlink() && path.is_file()))
                        .unwrap_or_else(|_| path.is_file());
                    if !is_file {
                        return None;
                    }
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                })
                .collect();
            custom.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then(a.cmp(b)));
            for name in custom {
                if !themes.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
                    themes.push(name);
                }
            }
        }
    }
    themes
}

/// Monotonic permission-mode order from safest/read-only to full autonomy.
pub(crate) const PERMISSION_MODES: [mehh_coding_agent::tool_inspection::PermissionMode; 4] = [
    mehh_coding_agent::tool_inspection::PermissionMode::Chat,
    mehh_coding_agent::tool_inspection::PermissionMode::Approve,
    mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove,
    mehh_coding_agent::tool_inspection::PermissionMode::Auto,
];

/// Returns the live runtime permission mode when unlocked, falling back to saved settings.
pub(crate) fn effective_permission_mode(
    session: &AgentSession,
) -> mehh_coding_agent::tool_inspection::PermissionMode {
    session
        .inspection_manager
        .try_mode()
        .or(session.settings.permission_mode)
        .unwrap_or_default()
}

/// Builds a settings snapshot reflecting active runtime mode and thinking level without mutating `session.settings`.
pub(crate) async fn effective_settings_snapshot(session: &AgentSession) -> Settings {
    let mut snapshot = session.settings.clone();
    snapshot.permission_mode = Some(session.inspection_manager.mode().await);
    snapshot.cache_retention = Some(mehh_ai::resolve_cache_retention(
        session.settings.cache_retention,
    ));
    snapshot.default_thinking_level = Some(
        session
            .settings
            .default_thinking_level
            .or_else(|| session.effective_thinking_level())
            .unwrap_or(ThinkingLevel::Off),
    );
    let live_sb = session.sandbox_config_snapshot();
    let sb = snapshot.sandbox.get_or_insert_with(Default::default);
    sb.policy = Some(live_sb.policy);
    sb.network = Some(live_sb.network);
    sb.strict = Some(live_sb.strict);
    snapshot
}

pub(super) fn format_thinking_setting_summary(saved: ThinkingLevel, session: &AgentSession) -> String {
    let saved_label = thinking_level_label(saved);
    let profile = mehh_ai::model_thinking_profile(&session.model);
    if !profile.supported {
        if saved != ThinkingLevel::Off {
            return format!(
                "Thinking effort → {saved_label} (active model '{}' uses n/a)",
                session.model.id
            );
        }
        return format!("Thinking effort → {saved_label}");
    }
    let effective = session
        .effective_thinking_level()
        .unwrap_or(ThinkingLevel::Off);
    if effective != saved {
        format!(
            "Thinking effort → {saved_label} (active model '{}' uses {})",
            session.model.id,
            thinking_level_label(effective)
        )
    } else {
        format!("Thinking effort → {saved_label}")
    }
}

fn available_themes_from_base(mut themes: Vec<String>, current: &str) -> Vec<String> {
    if !current.trim().is_empty() && !themes.iter().any(|t| t.eq_ignore_ascii_case(current)) {
        themes.push(current.to_string());
    }
    themes
}

pub(super) fn available_themes_with_current(current: &str) -> Vec<String> {
    available_themes_from_base(discover_available_themes(), current)
}

pub(super) fn available_themes_cached(state: &mut InteractiveState, current: &str) -> Vec<String> {
    let base = state
        .cached_available_themes
        .get_or_insert_with(discover_available_themes)
        .clone();
    available_themes_from_base(base, current)
}

pub(crate) async fn available_themes_cached_async(
    state: &mut InteractiveState,
    current: &str,
) -> Vec<String> {
    let base = match state.cached_available_themes.clone() {
        Some(cached) => cached,
        None => {
            let discovered = tokio::task::spawn_blocking(discover_available_themes)
                .await
                .unwrap_or_else(|_| Theme::PRESETS.iter().map(|s| s.to_string()).collect());
            state.cached_available_themes = Some(discovered.clone());
            discovered
        }
    };
    available_themes_from_base(base, current)
}

pub(crate) fn set_session_thinking_level(session: &mut AgentSession, level: ThinkingLevel) {
    let prev = session.effective_thinking_level();
    session.set_thinking_level_explicit(level);
    session.record_thinking_level_change(prev);
}

pub(super) fn thinking_levels_for_model(model: &mehh_ai::Model, current: ThinkingLevel) -> Vec<ThinkingLevel> {
    let profile = mehh_ai::model_thinking_profile(model);
    let mut levels = profile.levels;
    if profile.supported
        && !levels.contains(&current)
        && (model.provider.eq_ignore_ascii_case("faux") || current != ThinkingLevel::Off)
    {
        levels.push(current);
    }
    levels
}

pub(crate) fn parse_thinking_level_str(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" | "med" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

pub(super) fn thinking_levels_for_current() -> Vec<ThinkingLevel> {
    vec![
        ThinkingLevel::Off,
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ]
}

/// Canonical lowercase label for a permission mode.
pub(crate) fn permission_mode_label(mode: mehh_coding_agent::tool_inspection::PermissionMode) -> &'static str {
    use mehh_coding_agent::tool_inspection::PermissionMode;
    match mode {
        PermissionMode::Auto => "auto",
        PermissionMode::SmartApprove => "smart_approve",
        PermissionMode::Approve => "approve",
        PermissionMode::Chat => "chat",
    }
}

/// Concise explanation of what each permission mode permits.
pub(crate) fn permission_mode_description(
    mode: mehh_coding_agent::tool_inspection::PermissionMode,
) -> &'static str {
    use mehh_coding_agent::tool_inspection::PermissionMode;
    match mode {
        PermissionMode::SmartApprove => {
            "Auto-allows reads & safe cmds; asks before edits or risky shell"
        }
        PermissionMode::Approve => "Asks confirmation before every tool call",
        PermissionMode::Auto => {
            "Runs tools automatically without asking (security blocks still active)"
        }
        PermissionMode::Chat => {
            "Read-only exploration; blocks all file edits and shell commands"
        }
    }
}

/// Concise explanation of each thinking effort level.
pub(crate) fn thinking_level_description(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "Disabled — fastest responses, no extended reasoning",
        ThinkingLevel::Minimal => "Minimal reasoning for very light tasks",
        ThinkingLevel::Low => "Light reasoning for straightforward tasks",
        ThinkingLevel::Medium => "Balanced reasoning depth and speed",
        ThinkingLevel::High => "Deep reasoning for complex debugging and design",
        ThinkingLevel::Xhigh => "Extended deep reasoning for hard problems",
        ThinkingLevel::Max => "Maximum reasoning budget",
    }
}

pub(super) fn theme_description(name: &str) -> &'static str {
    if name.eq_ignore_ascii_case("dark") {
        "Low-glare dark terminal palette"
    } else if name.eq_ignore_ascii_case("light") {
        "High-contrast palette for bright terminals"
    } else if Theme::PRESETS.contains(&name) {
        "Built-in palette · dark terminal"
    } else {
        "Custom theme from ~/.mehh/agent/themes"
    }
}

fn theme_file_exists_on_disk(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let explicit = trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.starts_with('.')
        || trimmed.to_ascii_lowercase().ends_with(".json")
        || Path::new(trimmed).is_absolute();
    if explicit {
        return Path::new(trimmed).is_file();
    }
    mehh_themes_dir().is_some_and(|dir| dir.join(format!("{trimmed}.json")).is_file())
}

/// Applies and persists a validated theme selection, returning a status message.
pub(crate) async fn apply_theme_choice(
    name: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> String {
    let theme = match state.try_load_theme(name) {
        Ok(t) => t,
        Err(_) if !state.builtin_themes_only && !theme_file_exists_on_disk(name) => {
            return format!(
                "Unknown theme: '{name}'. Use /theme to see presets or choose a theme file."
            );
        }
        Err(e) => return format!("Failed to load theme '{name}': {e}"),
    };
    state.set_theme(theme.clone());
    session.set_theme_setting(name.to_string());
    match persist_settings_keys_async(
        session.settings.clone(),
        vec!["theme".to_string()],
        state.settings_file.clone(),
    )
    .await
    {
        Ok(()) => format!("Theme set to '{name}' (active: {})", theme.name),
        Err(e) => format!("Theme set to '{name}' but saving settings failed: {e}"),
    }
}

/// Applies a live theme preview while the `/theme` picker is open.
pub(crate) fn sync_theme_preview(state: &mut InteractiveState) {
    let selected_id = state
        .selector
        .as_ref()
        .filter(|sel| sel.kind == SelectorKind::Theme)
        .and_then(|sel| sel.list.selected_item())
        .map(|item| item.id.clone());
    let Some(id) = selected_id else {
        return;
    };
    if let Some(cached) = state.theme_preview_cache.get(&id).cloned() {
        state.set_theme(cached);
        return;
    }
    if let Ok(t) = state.try_load_theme(&id) {
        state.theme_preview_cache.insert(id, t.clone());
        state.set_theme(t);
    }
}

pub(super) fn select_list_preselected(
    items: Vec<SelectItem>,
    max_visible: usize,
    selected_idx: usize,
) -> SelectList {
    let mut list = SelectList::new(items, max_visible);
    if !list.items.is_empty() {
        list.selected = selected_idx.min(list.items.len() - 1);
    }
    list
}

pub(super) fn cycle_index(len: usize, current: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if forward {
        (current + 1) % len
    } else if current == 0 {
        len - 1
    } else {
        current - 1
    }
}

/// Converts a built `SettingsList` into `SelectItem` entries without re-scanning disk themes.
pub(crate) fn settings_selector_items_from_list(sl: &SettingsList) -> Vec<SelectItem> {
    sl.items
        .iter()
        .map(|it| {
            let mut item =
                SelectItem::new(it.id.clone(), format!("{}: {}", it.label, it.current_value));
            if let Some(ref desc) = it.description {
                item = item.with_description(desc.clone());
            }
            item
        })
        .collect()
}

/// Builds the picker entries for the settings screen from `build_settings_list`.
#[cfg(test)]
pub(crate) fn settings_selector_items(settings: &Settings) -> Vec<SelectItem> {
    settings_selector_items_from_list(&build_settings_list(settings))
}

/// Builds the two-column settings list component for the settings screen.
pub(crate) fn build_settings_list_with_themes(
    settings: &Settings,
    cached_themes: Option<&[String]>,
    allow_auto_mode: bool,
) -> SettingsList {
    let current_mode = settings.permission_mode.unwrap_or_default();
    let visible_modes: Vec<mehh_coding_agent::tool_inspection::PermissionMode> = PERMISSION_MODES
        .iter()
        .copied()
        .filter(|&m| allow_auto_mode || m != mehh_coding_agent::tool_inspection::PermissionMode::Auto)
        .collect();
    let mode_values: Vec<String> = visible_modes
        .iter()
        .map(|&m| permission_mode_label(m).to_string())
        .collect();
    let mode_descs: Vec<(String, String)> = visible_modes
        .iter()
        .map(|&m| {
            (
                permission_mode_label(m).to_string(),
                permission_mode_description(m).to_string(),
            )
        })
        .collect();

    let current_thinking_enum = settings.default_thinking_level.unwrap_or(ThinkingLevel::Off);
    let current_thinking = thinking_level_label(current_thinking_enum);
    let thinking_levels = thinking_levels_for_current();
    let thinking_values: Vec<String> = thinking_levels
        .iter()
        .map(|&l| thinking_level_label(l).to_string())
        .collect();
    let thinking_descs: Vec<(String, String)> = thinking_levels
        .iter()
        .map(|&l| {
            (
                thinking_level_label(l).to_string(),
                thinking_level_description(l).to_string(),
            )
        })
        .collect();

    let current_auto_compact = if settings.auto_compact.unwrap_or(true) {
        "on"
    } else {
        "off"
    };
    let current_theme = settings.theme.clone().unwrap_or_else(|| "dark".to_string());
    let themes = match cached_themes {
        Some(cached) => available_themes_from_base(cached.to_vec(), &current_theme),
        None => available_themes_with_current(&current_theme),
    };
    let theme_descs: Vec<(String, String)> = themes
        .iter()
        .map(|t| (t.clone(), theme_description(t).to_string()))
        .collect();
    let current_thinking_blocks = if settings.hide_thinking_block.unwrap_or(false) {
        "hide"
    } else {
        "show"
    };

    let items: Vec<SettingItem> = SETTING_SPECS
        .iter()
        .map(|spec| {
            let item = match spec.id {
                SettingId::PermissionMode => SettingItem::new(
                    spec.key,
                    spec.label,
                    permission_mode_label(current_mode),
                )
                .with_values(mode_values.clone())
                .with_value_descriptions(mode_descs.clone()),
                SettingId::DefaultThinkingLevel => {
                    SettingItem::new(spec.key, spec.label, current_thinking)
                        .with_values(thinking_values.clone())
                        .with_value_descriptions(thinking_descs.clone())
                }
                SettingId::AutoCompact => {
                    SettingItem::new(spec.key, spec.label, current_auto_compact)
                        .with_values(vec!["on".to_string(), "off".to_string()])
                        .with_value_descriptions(vec![
                            (
                                "on".to_string(),
                                "Compacts older turns automatically before context overflows"
                                    .to_string(),
                            ),
                            (
                                "off".to_string(),
                                "Manual compaction only via /compact".to_string(),
                            ),
                        ])
                }
                SettingId::Theme => SettingItem::new(spec.key, spec.label, current_theme.clone())
                    .with_values(themes.clone())
                    .with_value_descriptions(theme_descs.clone()),
                SettingId::HideThinkingBlock => {
                    SettingItem::new(spec.key, spec.label, current_thinking_blocks)
                        .with_values(vec!["show".to_string(), "hide".to_string()])
                        .with_value_descriptions(vec![
                            (
                                "show".to_string(),
                                "Render reasoning preview blocks above assistant replies"
                                    .to_string(),
                            ),
                            (
                                "hide".to_string(),
                                "Hide reasoning blocks completely from the transcript".to_string(),
                            ),
                        ])
                }
                SettingId::SteeringMode => SettingItem::new(
                    spec.key,
                    spec.label,
                    queue_mode_label(settings.steering_mode.unwrap_or_default()),
                )
                .with_values(vec!["one-at-a-time".to_string(), "all".to_string()])
                .with_value_descriptions(vec![
                    (
                        "one-at-a-time".to_string(),
                        "Deliver one queued message per step so the agent adjusts incrementally"
                            .to_string(),
                    ),
                    (
                        "all".to_string(),
                        "Deliver all queued messages together in one batch".to_string(),
                    ),
                ]),
                SettingId::FollowUpMode => SettingItem::new(
                    spec.key,
                    spec.label,
                    queue_mode_label(settings.follow_up_mode.unwrap_or_default()),
                )
                .with_values(vec!["one-at-a-time".to_string(), "all".to_string()])
                .with_value_descriptions(vec![
                    (
                        "one-at-a-time".to_string(),
                        "Run one queued follow-up per turn in order".to_string(),
                    ),
                    (
                        "all".to_string(),
                        "Combine all queued follow-ups into the next turn".to_string(),
                    ),
                ]),
                SettingId::CacheRetention => SettingItem::new(
                    spec.key,
                    spec.label,
                    cache_retention_label(mehh_ai::resolve_cache_retention(
                        settings.cache_retention,
                    )),
                )
                .with_values(vec![
                    "short".to_string(),
                    "long".to_string(),
                    "none".to_string(),
                ])
                .with_value_descriptions(vec![
                    (
                        "short".to_string(),
                        "Standard ephemeral prompt cache (~5m)".to_string(),
                    ),
                    (
                        "long".to_string(),
                        "Extended prompt cache retention (~1h / 24h on supported models)"
                            .to_string(),
                    ),
                    (
                        "none".to_string(),
                        "Disable explicit prompt cache retention hints".to_string(),
                    ),
                ]),
                SettingId::SandboxPolicy => SettingItem::new(
                    spec.key,
                    spec.label,
                    sandbox_policy_label(
                        settings
                            .sandbox
                            .as_ref()
                            .and_then(|s| s.policy)
                            .unwrap_or(mehh_sandbox::SandboxPolicy::WorkspaceWrite),
                    ),
                )
                .with_values(vec![
                    "read-only".to_string(),
                    "workspace-write".to_string(),
                    "full-access".to_string(),
                ])
                .with_value_descriptions(vec![
                    (
                        "read-only".to_string(),
                        "Allow workspace reads; block filesystem writes".to_string(),
                    ),
                    (
                        "workspace-write".to_string(),
                        "Allow writes inside workspace while protecting git/secrets".to_string(),
                    ),
                    (
                        "full-access".to_string(),
                        "Disable OS sandbox containment (degraded)".to_string(),
                    ),
                ]),
                SettingId::SandboxNetwork => SettingItem::new(
                    spec.key,
                    spec.label,
                    sandbox_network_label(
                        settings
                            .sandbox
                            .as_ref()
                            .and_then(|s| s.network)
                            .unwrap_or_default(),
                    ),
                )
                .with_values(vec![
                    "off".to_string(),
                    "allowlist".to_string(),
                    "full".to_string(),
                ])
                .with_value_descriptions(vec![
                    (
                        "off".to_string(),
                        "Block all outbound network traffic".to_string(),
                    ),
                    (
                        "allowlist".to_string(),
                        "Allow outbound traffic only to sandbox.allowedDomains".to_string(),
                    ),
                    (
                        "full".to_string(),
                        "Allow unrestricted outbound network access".to_string(),
                    ),
                ]),
                SettingId::SandboxStrict => SettingItem::new(
                    spec.key,
                    spec.label,
                    if settings
                        .sandbox
                        .as_ref()
                        .and_then(|s| s.strict)
                        .unwrap_or(false)
                    {
                        "on"
                    } else {
                        "off"
                    },
                )
                .with_values(vec!["off".to_string(), "on".to_string()])
                .with_value_descriptions(vec![
                    (
                        "off".to_string(),
                        "Permit partial OS sandbox containment with structured warning".to_string(),
                    ),
                    (
                        "on".to_string(),
                        "Block execution if full native isolation is unavailable".to_string(),
                    ),
                ]),
                SettingId::HarnessProfile => SettingItem::new(
                    spec.key,
                    spec.label,
                    settings.harness_profile.unwrap_or_default().as_str(),
                )
                .with_values(vec![
                    "auto".to_string(),
                    "minimal".to_string(),
                    "guided".to_string(),
                ])
                .with_value_descriptions(vec![
                    (
                        "auto".to_string(),
                        "Balanced default rules and standard context budget".to_string(),
                    ),
                    (
                        "minimal".to_string(),
                        "Compact system rules for experienced workflows".to_string(),
                    ),
                    (
                        "guided".to_string(),
                        "Explicit edit planning, verification, and earlier pruning guardrails"
                            .to_string(),
                    ),
                ]),
                SettingId::StickyLeadWorker => SettingItem::new(
                    spec.key,
                    spec.label,
                    if settings.sticky_lead_worker.unwrap_or(true) {
                        "on"
                    } else {
                        "off"
                    },
                )
                .with_values(vec!["on".to_string(), "off".to_string()])
                .with_value_descriptions(vec![
                    (
                        "on".to_string(),
                        "Keep Lead active once Worker escalates (prevents oscillation)"
                            .to_string(),
                    ),
                    (
                        "off".to_string(),
                        "Return to Worker after a bounded Lead rescue window".to_string(),
                    ),
                ]),
                SettingId::AuxiliaryModel => {
                    let current_aux = settings.auxiliary_model.as_deref().unwrap_or("none");
                    let mut aux_values = vec!["none".to_string()];
                    for candidate in [
                        settings.auxiliary_model.as_deref(),
                        settings.worker_model.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        let trimmed = candidate.trim();
                        if !trimmed.is_empty() && !aux_values.iter().any(|v| v == trimmed) {
                            aux_values.push(trimmed.to_string());
                        }
                    }
                    SettingItem::new(spec.key, spec.label, current_aux).with_values(aux_values)
                }
                SettingId::AutoVerify => SettingItem::new(
                    spec.key,
                    spec.label,
                    match settings.auto_verify {
                        None => "auto",
                        Some(true) => "on",
                        Some(false) => "off",
                    },
                )
                .with_values(vec!["auto".into(), "on".into(), "off".into()]),
            };
            item.with_category(spec.category)
                .with_description(spec.description)
        })
        .collect();
    SettingsList::new(items, 7)
}

/// Builds the two-column settings list component for the settings screen.
#[cfg(test)]
#[cfg(test)]
pub(crate) fn build_settings_list(settings: &Settings) -> SettingsList {
    build_settings_list_with_themes(settings, None, true)
}

/// Returns the setting ID currently focused in `SelectorKind::Settings`.
/// Reads `settings_list` first so searches matching value/category descriptions stay in sync.
pub(crate) fn settings_selected_id(selector: &Selector) -> Option<String> {
    selector
        .settings_list
        .as_ref()
        .and_then(|sl| sl.selected_item().map(|i| i.id.clone()))
        .or_else(|| selector.list.selected_item().map(|i| i.id.clone()))
}

/// Keeps `sel.list.selected` pointing at the same `setting_id` as `sel.settings_list`.
pub(crate) fn sync_settings_list_selection(sel: &mut Selector) {
    let Some(ref sl) = sel.settings_list else {
        return;
    };
    let Some(id) = sl.selected_item().map(|i| i.id.as_str()) else {
        sel.list.selected = 0;
        return;
    };
    if let Some(pos) = sel
        .list
        .filtered_indices()
        .iter()
        .position(|&i| sel.list.items.get(i).is_some_and(|it| it.id == id))
    {
        sel.list.selected = pos;
    }
}

/// Rebuilds the settings overlay after a toggle while preserving focused row, filter, and optional status banner.
pub(crate) fn refresh_settings_selector_with_status(
    state: &mut InteractiveState,
    settings: &Settings,
    focus_id: Option<&str>,
    status: Option<(String, bool)>,
    allow_auto_mode: bool,
) {
    let prev = state
        .selector
        .as_ref()
        .map(|sel| {
            sel.settings_list
                .as_ref()
                .filter(|sl| {
                    sl.filter == sel.list.filter && !(sel.list.selected != 0 && sl.selected == 0)
                })
                .map(|sl| sl.selected)
                .unwrap_or(sel.list.selected)
        })
        .unwrap_or(0);
    let current_theme = settings
        .theme
        .as_deref()
        .unwrap_or("dark")
        .to_string();
    let themes = available_themes_cached(state, &current_theme);
    if let Some(sel) = state.selector.as_mut() {
        let filter = sel.list.filter.clone();
        let mut detail = build_settings_list_with_themes(settings, Some(&themes), allow_auto_mode);
        sel.list.set_items(settings_selector_items_from_list(&detail));
        sel.list.set_filter(&filter);
        detail.set_filter(&filter);
        let filtered = detail.filtered_indices();
        let resolved_idx = focus_id
            .and_then(|target_id| {
                filtered
                    .iter()
                    .position(|&idx| detail.items[idx].id == target_id)
            })
            .unwrap_or_else(|| {
                let count = filtered.len();
                prev.min(count.saturating_sub(1))
            });
        detail.selected = resolved_idx;
        detail.status_message = status;
        sel.settings_list = Some(detail);
        sync_settings_list_selection(sel);
    }
}

/// Rebuild the settings overlay after a toggle without moving the cursor.
/// `SelectList::set_items` resets selection to zero, so restore it explicitly.
#[cfg(test)]
pub(crate) fn refresh_settings_selector(state: &mut InteractiveState, settings: &Settings) {
    refresh_settings_selector_with_status(state, settings, None, None, true);
}

/// Feed a typed character or Backspace into a picker's fuzzy filter.
/// Returns false for navigation/action keys so the caller keeps handling them.
pub(crate) fn update_selector_filter(selector: &mut Selector, key: &str) -> bool {
    let next = if key == "backspace" {
        let mut filter = selector.list.filter.clone();
        if filter.pop().is_none() {
            return false;
        }
        filter
    } else if key == " "
        && !(selector.kind == SelectorKind::Settings && selector.list.filter.is_empty())
    {
        format!("{}{}", selector.list.filter, " ")
    } else if key.chars().count() == 1
        && key.chars().all(|c| !c.is_control() && !c.is_whitespace())
    {
        format!("{}{}", selector.list.filter, key)
    } else {
        return false;
    };
    selector.list.set_filter(&next);
    if let Some(ref mut detail) = selector.settings_list {
        detail.set_filter(&next);
        detail.clear_status();
    }
    true
}

/// Cycles a single setting value forward (`forward = true`) or backward (`forward = false`).
pub(crate) fn apply_setting_cycle_dir(
    key: &str,
    forward: bool,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> anyhow::Result<String> {
    let Some(spec) = SETTING_SPECS.iter().find(|s| s.key == key) else {
        anyhow::bail!("Unknown setting: '{key}'");
    };
    match spec.id {
        SettingId::PermissionMode => {
            use mehh_coding_agent::tool_inspection::PermissionMode;
            let current = session.inspection_manager.mode_sync();
            let allowed_modes: &[PermissionMode] =
                if !session.trusted || session.no_approve() {
                    &[
                        PermissionMode::Chat,
                        PermissionMode::Approve,
                        PermissionMode::SmartApprove,
                    ]
                } else {
                    &PERMISSION_MODES
                };
            let curr_idx = allowed_modes
                .iter()
                .position(|&m| m == current)
                .unwrap_or(0);
            let next = allowed_modes[cycle_index(allowed_modes.len(), curr_idx, forward)];
            session.settings.permission_mode = Some(next);
            session.inspection_manager.set_mode_sync(next);
            session.clear_permission_mode_override();
            let label = permission_mode_label(next);
            if next == PermissionMode::Auto {
                Ok(format!(
                    "Permission mode → {label} (no approval prompts; default for all sessions)"
                ))
            } else {
                Ok(format!("Permission mode → {label}"))
            }
        }
        SettingId::Theme => {
            let current = session
                .settings
                .theme
                .clone()
                .unwrap_or_else(|| "dark".to_string());
            let themes = available_themes_cached(state, &current);
            let curr_idx = themes
                .iter()
                .position(|t| t.eq_ignore_ascii_case(&current))
                .unwrap_or(0);
            let mut skipped: Vec<String> = Vec::new();
            let mut last_err: Option<String> = None;
            let mut scan_idx = curr_idx;
            for _ in 0..themes.len() {
                scan_idx = cycle_index(themes.len(), scan_idx, forward);
                let candidate = &themes[scan_idx];
                match state.try_load_theme(candidate) {
                    Ok(theme) => {
                        state.set_theme(theme);
                        session.set_theme_setting(candidate.clone());
                        if skipped.is_empty() {
                            return Ok(format!("Color theme → {candidate}"));
                        }
                        return Ok(format!(
                            "Color theme → {candidate} (skipped broken: {})",
                            skipped.join(", ")
                        ));
                    }
                    Err(e) => {
                        skipped.push(candidate.clone());
                        last_err = Some(format!("Failed to load theme '{candidate}': {e}"));
                    }
                }
            }
            Err(anyhow::anyhow!(
                "{}",
                last_err.unwrap_or_else(|| "No valid themes available".to_string())
            ))
        }
        SettingId::SteeringMode => {
            let current = session.settings.steering_mode.unwrap_or_default();
            let next = match current {
                QueueMode::OneAtATime => QueueMode::All,
                QueueMode::All => QueueMode::OneAtATime,
            };
            session.settings.steering_mode = Some(next);
            Ok(format!("Mid-turn messages → {}", queue_mode_label(next)))
        }
        SettingId::FollowUpMode => {
            let current = session.settings.follow_up_mode.unwrap_or_default();
            let next = match current {
                QueueMode::OneAtATime => QueueMode::All,
                QueueMode::All => QueueMode::OneAtATime,
            };
            session.settings.follow_up_mode = Some(next);
            Ok(format!("Follow-up queue → {}", queue_mode_label(next)))
        }
        SettingId::DefaultThinkingLevel => {
            let current = session.settings.default_thinking_level.unwrap_or(ThinkingLevel::Off);
            let levels = thinking_levels_for_current();
            let curr_idx = levels.iter().position(|&l| l == current).unwrap_or(0);
            let next = levels[cycle_index(levels.len(), curr_idx, forward)];
            session.settings.default_thinking_level = Some(next);
            set_session_thinking_level(session, next);
            Ok(format_thinking_setting_summary(next, session))
        }
        SettingId::HideThinkingBlock => {
            let next = !session.settings.hide_thinking_block.unwrap_or(false);
            session.settings.hide_thinking_block = Some(next);
            Ok(if next {
                "Thinking blocks → hide".to_string()
            } else {
                "Thinking blocks → show".to_string()
            })
        }
        SettingId::AutoCompact => {
            let next = !session.settings.auto_compact.unwrap_or(true);
            session.settings.auto_compact = Some(next);
            Ok(if next {
                "Auto-compact → on".to_string()
            } else {
                "Auto-compact → off".to_string()
            })
        }
        SettingId::CacheRetention => {
            let order = [
                mehh_ai::CacheRetention::Short,
                mehh_ai::CacheRetention::Long,
                mehh_ai::CacheRetention::None,
            ];
            let current = mehh_ai::resolve_cache_retention(session.settings.cache_retention);
            let curr_idx = order.iter().position(|&r| r == current).unwrap_or(0);
            let next = order[cycle_index(order.len(), curr_idx, forward)];
            session.set_cache_retention(Some(next));
            Ok(format!("Prompt cache → {}", cache_retention_label(next)))
        }
        SettingId::HarnessProfile => {
            let order = [
                mehh_coding_agent::settings::HarnessProfile::Auto,
                mehh_coding_agent::settings::HarnessProfile::Minimal,
                mehh_coding_agent::settings::HarnessProfile::Guided,
            ];
            let current = session.settings.harness_profile.unwrap_or_default();
            let curr_idx = order.iter().position(|&p| p == current).unwrap_or(0);
            let next = order[cycle_index(order.len(), curr_idx, forward)];
            session.set_harness_profile_explicit(next);
            Ok(format!("Harness profile → {}", next.as_str()))
        }
        SettingId::StickyLeadWorker => {
            let next = !session.settings.sticky_lead_worker.unwrap_or(true);
            session.settings.sticky_lead_worker = Some(next);
            mehh_ai::lock_recover(&session.lead_worker).sticky = next;
            Ok(if next {
                "Sticky lead/worker → on".to_string()
            } else {
                "Sticky lead/worker → off".to_string()
            })
        }
        SettingId::AuxiliaryModel => {
            if session.settings.auxiliary_model.is_some() {
                session.set_auxiliary_model_setting(None);
                Ok("Auxiliary model → none".to_string())
            } else if let Some(wm) = session.settings.worker_model.clone() {
                session.set_auxiliary_model_setting(Some(wm.clone()));
                Ok(format!("Auxiliary model → {wm}"))
            } else {
                Ok("Auxiliary model → none (use /settings auxiliary_model <model> to set)".to_string())
            }
        }
        SettingId::AutoVerify => {
            let order = [None, Some(true), Some(false)];
            let curr_idx = order
                .iter()
                .position(|&v| v == session.settings.auto_verify)
                .unwrap_or(0);
            let next = order[cycle_index(order.len(), curr_idx, forward)];
            session.set_auto_verify_explicit(next);
            let label = match next {
                None => "auto",
                Some(true) => "on",
                Some(false) => "off",
            };
            Ok(format!("Post-edit auto-verify → {label}"))
        }
        SettingId::SandboxPolicy => {
            if !session.trusted || session.no_approve() {
                anyhow::bail!(
                    "Sandbox policy is locked to read-only in untrusted / --no-approve sessions"
                );
            }
            let order = [
                mehh_sandbox::SandboxPolicy::ReadOnly,
                mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                mehh_sandbox::SandboxPolicy::DangerFullAccess,
            ];
            let current = session.sandbox_config_snapshot().policy;
            let curr_idx = order.iter().position(|&p| p == current).unwrap_or(0);
            let next = order[cycle_index(order.len(), curr_idx, forward)];
            session.set_sandbox_policy_setting(next)?;
            Ok(format!("Sandbox policy → {}", sandbox_policy_label(next)))
        }
        SettingId::SandboxNetwork => {
            if !session.trusted || session.no_approve() {
                anyhow::bail!(
                    "Sandbox network is locked to off in untrusted / --no-approve sessions"
                );
            }
            let order = [
                mehh_sandbox::NetworkMode::Off,
                mehh_sandbox::NetworkMode::Allowlist,
                mehh_sandbox::NetworkMode::Full,
            ];
            let current = session.sandbox_config_snapshot().network;
            let curr_idx = order.iter().position(|&n| n == current).unwrap_or(0);
            let next = order[cycle_index(order.len(), curr_idx, forward)];
            session.set_sandbox_network_setting(next)?;
            Ok(format!("Sandbox network → {}", sandbox_network_label(next)))
        }
        SettingId::SandboxStrict => {
            let next = !session.sandbox_config_snapshot().strict;
            session.set_sandbox_strict_setting(next)?;
            Ok(if next {
                "Sandbox strict → on".to_string()
            } else {
                "Sandbox strict → off".to_string()
            })
        }
    }
}

/// Cycles a single setting value and applies it to the running session.
#[cfg(test)]
pub(crate) fn apply_setting_cycle(
    key: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> anyhow::Result<String> {
    apply_setting_cycle_dir(key, true, session, state)
}

pub(crate) async fn apply_theme_cycle_async(
    forward: bool,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> anyhow::Result<String> {
    let current = session
        .settings
        .theme
        .clone()
        .unwrap_or_else(|| "dark".to_string());
    let themes = available_themes_cached_async(state, &current).await;
    let curr_idx = themes
        .iter()
        .position(|t| t.eq_ignore_ascii_case(&current))
        .unwrap_or(0);
    let builtin_only = state.builtin_themes_only;
    let mut skipped: Vec<String> = Vec::new();
    let mut last_err: Option<String> = None;
    let mut scan_idx = curr_idx;
    for _ in 0..themes.len() {
        scan_idx = cycle_index(themes.len(), scan_idx, forward);
        let candidate = themes[scan_idx].clone();
        let candidate_bg = candidate.clone();
        let loaded = if builtin_only {
            if !Theme::PRESETS.contains(&candidate.to_ascii_lowercase().as_str()) {
                Err("Custom themes are disabled by --no-themes".to_string())
            } else {
                Ok(InteractiveState::load_theme(Some(&candidate), true))
            }
        } else {
            tokio::task::spawn_blocking(move || Theme::try_load_for_terminal(&candidate_bg))
                .await
                .unwrap_or_else(|e| Err(format!("Theme loader failed: {e}")))
        };
        match loaded {
            Ok(theme) => {
                state.set_theme(theme);
                session.set_theme_setting(candidate.clone());
                if skipped.is_empty() {
                    return Ok(format!("Color theme → {candidate}"));
                }
                return Ok(format!(
                    "Color theme → {candidate} (skipped broken: {})",
                    skipped.join(", ")
                ));
            }
            Err(e) => {
                skipped.push(candidate.clone());
                last_err = Some(format!("Failed to load theme '{candidate}': {e}"));
            }
        }
    }
    Err(anyhow::anyhow!(
        "{}",
        last_err.unwrap_or_else(|| "No valid themes available".to_string())
    ))
}

pub(super) fn canonical_setting_key(raw: &str) -> Option<&'static str> {
    find_setting_spec(raw).map(|spec| spec.key)
}

pub(super) fn sandbox_policy_label(policy: mehh_sandbox::SandboxPolicy) -> &'static str {
    match policy {
        mehh_sandbox::SandboxPolicy::ReadOnly => "read-only",
        mehh_sandbox::SandboxPolicy::WorkspaceWrite => "workspace-write",
        mehh_sandbox::SandboxPolicy::DangerFullAccess => "full-access",
    }
}

pub(super) fn sandbox_network_label(net: mehh_sandbox::NetworkMode) -> &'static str {
    match net {
        mehh_sandbox::NetworkMode::Off => "off",
        mehh_sandbox::NetworkMode::Allowlist => "allowlist",
        mehh_sandbox::NetworkMode::Full => "full",
    }
}

pub(super) fn cache_retention_label(retention: mehh_ai::CacheRetention) -> &'static str {
    match retention {
        mehh_ai::CacheRetention::Short => "short",
        mehh_ai::CacheRetention::Long => "long",
        mehh_ai::CacheRetention::None => "none",
    }
}

pub(super) fn parse_cache_retention(raw: &str) -> anyhow::Result<mehh_ai::CacheRetention> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "short" | "5m" | "default" => Ok(mehh_ai::CacheRetention::Short),
        "long" | "1h" | "24h" | "extended" => Ok(mehh_ai::CacheRetention::Long),
        "none" | "off" | "disabled" => Ok(mehh_ai::CacheRetention::None),
        other => anyhow::bail!("Invalid cache retention '{other}'. Choose: short, long, none"),
    }
}

pub(super) fn parse_queue_mode(raw: &str) -> anyhow::Result<QueueMode> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "one-at-a-time" | "one" | "single" => Ok(QueueMode::OneAtATime),
        "all" | "batch" => Ok(QueueMode::All),
        other => anyhow::bail!("Invalid queue mode '{other}'. Choose: one-at-a-time, all"),
    }
}

pub(super) fn parse_bool_toggle(raw: &str, truthy: &[&str], falsy: &[&str], valid_hint: &str) -> anyhow::Result<bool> {
    let lower = raw.trim().to_ascii_lowercase();
    if truthy.contains(&lower.as_str()) {
        Ok(true)
    } else if falsy.contains(&lower.as_str()) {
        Ok(false)
    } else {
        anyhow::bail!("Invalid value '{raw}'. Choose: {valid_hint}")
    }
}

/// Applies an explicit `/settings <key> <value>` update and syncs runtime state.
pub(crate) async fn apply_setting_value(
    raw_key: &str,
    raw_value: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> anyhow::Result<(String, String)> {
    let Some(spec) = find_setting_spec(raw_key) else {
        let avail: Vec<&str> = SETTING_SPECS.iter().map(|s| s.key).collect();
        anyhow::bail!("Unknown setting '{raw_key}'. Available: {}", avail.join(", "));
    };
    let val = raw_value.trim();
    let summary = match spec.id {
        SettingId::PermissionMode => {
            let mode = val
                .parse::<mehh_coding_agent::tool_inspection::PermissionMode>()
                .map_err(|e| anyhow::anyhow!(e))?;
            if (!session.trusted || session.no_approve())
                && mode == mehh_coding_agent::tool_inspection::PermissionMode::Auto
            {
                anyhow::bail!(
                    "Cannot enable 'auto' permission mode in an untrusted or --no-approve session."
                );
            }
            session.set_permission_mode(mode).await;
            format!("Permission mode → {}", permission_mode_label(mode))
        }
        SettingId::DefaultThinkingLevel => {
            let Some(lvl) = parse_thinking_level_str(val) else {
                anyhow::bail!(
                    "Invalid thinking effort '{val}'. Choose: off, minimal, low, medium, high, xhigh, max"
                );
            };
            session.settings.default_thinking_level = Some(lvl);
            set_session_thinking_level(session, lvl);
            format_thinking_setting_summary(lvl, session)
        }
        SettingId::AutoCompact => {
            let enabled = parse_bool_toggle(val, &["on", "true", "yes", "1"], &["off", "false", "no", "0"], "on, off")?;
            session.settings.auto_compact = Some(enabled);
            if enabled {
                "Auto-compact → on".to_string()
            } else {
                "Auto-compact → off".to_string()
            }
        }
        SettingId::Theme => {
            let builtin_only = state.builtin_themes_only;
            let loaded = if builtin_only {
                state.try_load_theme(val)
            } else {
                let candidate = val.to_string();
                tokio::task::spawn_blocking(move || Theme::try_load_for_terminal(&candidate))
                    .await
                    .unwrap_or_else(|e| Err(format!("Theme loader failed: {e}")))
            };
            let theme = loaded.map_err(|e| anyhow::anyhow!("{e}"))?;
            state.set_theme(theme);
            session.set_theme_setting(val.to_string());
            format!("Color theme → {val}")
        }
        SettingId::HideThinkingBlock => {
            let normalized_raw = raw_key.trim().to_ascii_lowercase().replace('-', "_");
            let hidden = if normalized_raw == "thinking_blocks" {
                let show = parse_bool_toggle(
                    val,
                    &["show", "on", "true", "yes", "1"],
                    &["hide", "off", "false", "no", "0"],
                    "show, hide",
                )?;
                !show
            } else {
                parse_bool_toggle(
                    val,
                    &["hide", "true", "on", "yes", "1"],
                    &["show", "false", "off", "no", "0"],
                    "show, hide",
                )?
            };
            session.settings.hide_thinking_block = Some(hidden);
            if hidden {
                "Thinking blocks → hide".to_string()
            } else {
                "Thinking blocks → show".to_string()
            }
        }
        SettingId::SteeringMode => {
            let mode = parse_queue_mode(val)?;
            session.settings.steering_mode = Some(mode);
            format!("Mid-turn messages → {}", queue_mode_label(mode))
        }
        SettingId::FollowUpMode => {
            let mode = parse_queue_mode(val)?;
            session.settings.follow_up_mode = Some(mode);
            format!("Follow-up queue → {}", queue_mode_label(mode))
        }
        SettingId::CacheRetention => {
            let retention = parse_cache_retention(val)?;
            session.set_cache_retention(Some(retention));
            format!("Prompt cache → {}", cache_retention_label(retention))
        }
        SettingId::HarnessProfile => {
            let profile = val
                .parse::<mehh_coding_agent::settings::HarnessProfile>()
                .map_err(|e| anyhow::anyhow!(e))?;
            session.set_harness_profile_explicit(profile);
            format!("Harness profile → {}", profile.as_str())
        }
        SettingId::StickyLeadWorker => {
            let enabled = parse_bool_toggle(
                val,
                &["on", "true", "yes", "1"],
                &["off", "false", "no", "0"],
                "on, off",
            )?;
            session.settings.sticky_lead_worker = Some(enabled);
            mehh_ai::lock_recover(&session.lead_worker).sticky = enabled;
            if enabled {
                "Sticky lead/worker → on".to_string()
            } else {
                "Sticky lead/worker → off".to_string()
            }
        }
        SettingId::AuxiliaryModel => {
            let lower = val.to_ascii_lowercase();
            if matches!(lower.as_str(), "none" | "off" | "clear" | "default" | "") {
                session.set_auxiliary_model_setting(None);
                "Auxiliary model → none".to_string()
            } else {
                let models_file = state.models_file.clone();
                let discovered_models_file = state.discovered_models_file.clone();
                let (reg, _warn) = tokio::task::spawn_blocking(move || {
                    super::load_interactive_registry_from_paths(
                        models_file.as_deref(),
                        discovered_models_file.as_deref(),
                    )
                })
                .await
                .unwrap_or_else(|_| {
                    (
                        mehh_coding_agent::models_config::ModelRegistry::builtin_only(),
                        None,
                    )
                });
                if reg.resolve_or_infer_known_family(val, None).is_none() {
                    anyhow::bail!(
                        "Unknown auxiliary model '{val}'. Use /model to list available models or 'none' to clear."
                    );
                }
                session.set_auxiliary_model_setting(Some(val.to_string()));
                format!("Auxiliary model → {val}")
            }
        }
        SettingId::AutoVerify => {
            let lower = val.to_ascii_lowercase();
            let parsed = match lower.as_str() {
                "auto" | "default" => None,
                "on" | "true" | "yes" | "1" => Some(true),
                "off" | "false" | "no" | "0" => Some(false),
                _ => anyhow::bail!("Invalid auto_verify '{val}'. Choose: auto, on, off"),
            };
            session.set_auto_verify_explicit(parsed);
            let label = match parsed {
                None => "auto",
                Some(true) => "on",
                Some(false) => "off",
            };
            format!("Post-edit auto-verify → {label}")
        }
        SettingId::SandboxPolicy => {
            if !session.trusted || session.no_approve() {
                anyhow::bail!(
                    "Sandbox policy is locked to read-only in untrusted or --no-approve sessions."
                );
            }
            let policy = val
                .parse::<mehh_sandbox::SandboxPolicy>()
                .map_err(|e| anyhow::anyhow!(e))?;
            session.set_sandbox_policy_setting(policy)?;
            format!("Sandbox policy → {}", sandbox_policy_label(policy))
        }
        SettingId::SandboxNetwork => {
            if !session.trusted || session.no_approve() {
                anyhow::bail!(
                    "Sandbox network is locked to off in untrusted or --no-approve sessions."
                );
            }
            let net = val
                .parse::<mehh_sandbox::NetworkMode>()
                .map_err(|e| anyhow::anyhow!(e))?;
            session.set_sandbox_network_setting(net)?;
            format!("Sandbox network → {}", sandbox_network_label(net))
        }
        SettingId::SandboxStrict => {
            let strict = parse_bool_toggle(
                val,
                &["on", "true", "yes", "1"],
                &["off", "false", "no", "0"],
                "on, off",
            )?;
            session.set_sandbox_strict_setting(strict)?;
            if strict {
                "Sandbox strict → on".to_string()
            } else {
                "Sandbox strict → off".to_string()
            }
        }
    };
    Ok((spec.key.to_string(), summary))
}

/// Cycles the active model's supported thinking levels directly (e.g., clicking `thinking:` pill).
pub(crate) fn cycle_session_thinking(session: &mut AgentSession, state: &mut InteractiveState) {
    let profile = mehh_ai::model_thinking_profile(&session.model);
    if !profile.supported || profile.levels.is_empty() {
        let msg = format!(
            "Model '{}' does not support extended thinking.",
            session.model.id
        );
        if state.is_busy {
            state.push_item(TranscriptItem::System(msg));
        } else {
            state.status = Some(msg);
        }
        return;
    }
    let current = session
        .effective_thinking_level()
        .unwrap_or(ThinkingLevel::Off);
    let idx = profile
        .levels
        .iter()
        .position(|&lvl| lvl == current)
        .unwrap_or(0);
    let prev = session.effective_thinking_level();
    let next = profile.levels[(idx + 1) % profile.levels.len()];
    session.set_thinking_level_explicit(next);
    session.record_thinking_level_change(prev);
    let label = thinking_level_label(next);
    let msg = if next == ThinkingLevel::Off {
        "Thinking disabled for this session.".to_string()
    } else {
        format!("Thinking level set to: {label}")
    };
    if !state.is_busy {
        state.status = Some(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_typo_cannot_be_erased_by_tui_save() {
        let dir = crate::TempTestDir::new("settings_typo");
        let path = dir.path().join("settings.json");
        let raw = r#"{"sandbox":{"strcit":true}}"#;
        std::fs::write(&path, raw).unwrap();
        let err = persist_settings_keys(&Settings::default(), &["auto_verify"], Some(&path)).unwrap_err();
        assert!(format!("{err:#}").contains("strcit"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
    }

    #[test]
    fn setting_spec_table_covers_all_15_keys_aliases_and_7_thinking_levels() {
        assert_eq!(SETTING_SPECS.len(), 15);
        assert_eq!(canonical_setting_key("auto-verify"), Some("auto_verify"));
        assert_eq!(canonical_setting_key("AUTO_VERIFY"), Some("auto_verify"));
        assert_eq!(
            find_setting_spec("auto-verify").map(|s| s.id),
            Some(SettingId::AutoVerify)
        );

        let source = Settings {
            default_provider: Some("anthropic".to_string()),
            default_model: Some("claude-sonnet".to_string()),
            auto_verify: Some(true),
            ..Default::default()
        };
        let mut target = Settings::default();
        copy_toggle(&mut target, &source, "default_provider");
        copy_toggle(&mut target, &source, "default_model");
        copy_toggle(&mut target, &source, "auto_verify");
        assert_eq!(target.default_provider.as_deref(), Some("anthropic"));
        assert_eq!(target.default_model.as_deref(), Some("claude-sonnet"));
        assert_eq!(target.auto_verify, Some(true));

        let ac_keys = super::autocomplete::settings_key_autocomplete_items();
        let thinking_ac = ac_keys
            .iter()
            .find(|i| i.label == "default_thinking_level")
            .and_then(|i| i.description.as_deref())
            .expect("default_thinking_level description");
        let slash_thinking = BUILTIN_SLASH_COMMANDS
            .iter()
            .find(|(cmd, _)| *cmd == "/thinking")
            .map(|(_, desc)| *desc)
            .expect("/thinking command description");
        for lvl in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
            assert!(
                thinking_ac.contains(lvl),
                "settings_key_autocomplete missing thinking level {lvl}: {thinking_ac}"
            );
            assert!(
                slash_thinking.contains(lvl),
                "/thinking description missing level {lvl}: {slash_thinking}"
            );
        }

        let fallback_items = super::autocomplete::thinking_autocomplete_items(None);
        let fallback_labels: Vec<&str> = fallback_items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            fallback_labels,
            vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
    }
}
