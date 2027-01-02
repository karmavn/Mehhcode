use super::*;
use super::settings_ui::{
    SettingId, SETTING_SPECS, canonical_setting_key, find_setting_spec, theme_description,
    thinking_levels_for_current, thinking_levels_for_model,
};

pub(super) fn mode_autocomplete_items(session: Option<&AgentSession>) -> Vec<SelectItem> {
    let current = session.map(effective_permission_mode);
    let allow_auto = session.is_none_or(|s| s.trusted && !s.no_approve());
    PERMISSION_MODES
        .iter()
        .copied()
        .filter(|&mode| allow_auto || mode != mehh_coding_agent::tool_inspection::PermissionMode::Auto)
        .map(|mode| {
            let key = permission_mode_label(mode);
            let desc = if current == Some(mode) {
                format!("{} (current)", permission_mode_description(mode))
            } else {
                permission_mode_description(mode).to_string()
            };
            SelectItem::new(key, key).with_description(desc)
        })
        .collect()
}

pub(super) fn default_thinking_level_autocomplete_items(
    session: Option<&AgentSession>,
) -> Vec<SelectItem> {
    let current = session.and_then(|s| s.settings.default_thinking_level);
    thinking_levels_for_current()
        .into_iter()
        .map(|lvl| {
            let key = thinking_level_label(lvl);
            let desc = if current == Some(lvl) {
                format!("{} (current)", thinking_level_description(lvl))
            } else {
                thinking_level_description(lvl).to_string()
            };
            SelectItem::new(key, key).with_description(desc)
        })
        .collect()
}

pub(super) fn thinking_autocomplete_items(session: Option<&AgentSession>) -> Vec<SelectItem> {
    let current = session.map(|s| {
        s.effective_thinking_level()
            .unwrap_or(ThinkingLevel::Off)
    });
    let levels = match (session, current) {
        (Some(s), Some(cur)) => thinking_levels_for_model(&s.model, cur),
        _ => thinking_levels_for_current(),
    };
    levels
        .iter()
        .map(|&lvl| {
            let key = thinking_level_label(lvl);
            let desc = if current == Some(lvl) {
                format!("{} (current)", thinking_level_description(lvl))
            } else {
                thinking_level_description(lvl).to_string()
            };
            SelectItem::new(key, key).with_description(desc)
        })
        .collect()
}

fn theme_autocomplete_items_from_list(
    cached_base_themes: Option<&[String]>,
    current_theme: Option<&str>,
) -> Vec<SelectItem> {
    let themes = match cached_base_themes {
        Some(base) => {
            let mut list = base.to_vec();
            if let Some(ct) = current_theme {
                if !ct.trim().is_empty() && !list.iter().any(|t| t.eq_ignore_ascii_case(ct)) {
                    list.push(ct.to_string());
                }
            }
            list
        }
        None => match current_theme {
            Some(ct) => available_themes_with_current(ct),
            None => discover_available_themes(),
        },
    };
    themes
        .into_iter()
        .map(|name| {
            let is_current = current_theme.is_some_and(|ct| ct.eq_ignore_ascii_case(&name));
            let desc = if is_current {
                format!("{} (current)", theme_description(&name))
            } else {
                theme_description(&name).to_string()
            };
            SelectItem::new(name.clone(), name).with_description(desc)
        })
        .collect()
}

fn theme_autocomplete_items_cached(
    cached_themes: Option<&mut Option<Vec<String>>>,
    current_theme: Option<&str>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
    warming: Option<&mut super::state::AutocompleteWarmState>,
    cache_epoch: u64,
) -> Vec<SelectItem> {
    if let Some(slot) = cached_themes {
        if let Some(ref existing) = *slot {
            return theme_autocomplete_items_from_list(Some(existing.as_slice()), current_theme);
        }
        if let Some(tx) = agent_tx {
            if let Some(w) = warming {
                if !w.themes {
                    w.themes = true;
                    spawn_themes_refresh(tx, cache_epoch);
                }
            }
            let builtins: Vec<String> = Theme::PRESETS.iter().map(|s| s.to_string()).collect();
            return theme_autocomplete_items_from_list(Some(&builtins), current_theme);
        }
        let discovered = slot.get_or_insert_with(discover_available_themes);
        return theme_autocomplete_items_from_list(Some(discovered.as_slice()), current_theme);
    }
    if let Some(tx) = agent_tx {
        if let Some(w) = warming {
            if !w.themes {
                w.themes = true;
                spawn_themes_refresh(tx, cache_epoch);
            }
        }
        let builtins: Vec<String> = Theme::PRESETS.iter().map(|s| s.to_string()).collect();
        return theme_autocomplete_items_from_list(Some(&builtins), current_theme);
    }
    theme_autocomplete_items_from_list(None, current_theme)
}

fn provider_autocomplete_items_from_custom(
    cached_custom_ids: Option<&[String]>,
    models_file: Option<&Path>,
    desc_override: Option<&str>,
) -> Vec<SelectItem> {
    let mut items: Vec<SelectItem> = mehh_ai::KNOWN_PROVIDERS
        .iter()
        .map(|spec| {
            SelectItem::new(spec.id, spec.id)
                .with_description(desc_override.unwrap_or(spec.display_name))
        })
        .collect();
    if let Some(custom_ids) = cached_custom_ids {
        for id in custom_ids {
            items.push(
                SelectItem::new(id.clone(), id.clone())
                    .with_description(desc_override.unwrap_or("Custom provider")),
            );
        }
    } else if let Ok(reg) = mehh_coding_agent::models_config::ModelRegistry::load_or_default(models_file) {
        let mut custom_ids: Vec<String> = reg
            .provider_configs()
            .keys()
            .filter(|id| {
                !items
                    .iter()
                    .any(|existing| existing.id.eq_ignore_ascii_case(id))
            })
            .cloned()
            .collect();
        custom_ids.sort();
        for id in custom_ids {
            items.push(
                SelectItem::new(id.clone(), id)
                    .with_description(desc_override.unwrap_or("Custom provider")),
            );
        }
    }
    items
}

pub(super) fn settings_key_autocomplete_items() -> Vec<SelectItem> {
    SETTING_SPECS
        .iter()
        .map(|spec| {
            SelectItem::new(format!("{} ", spec.key), spec.key)
                .with_description(spec.autocomplete_description)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn settings_value_autocomplete_items_cached(
    key: &str,
    session: Option<&AgentSession>,
    current_theme: Option<&str>,
    cached_themes: Option<&mut Option<Vec<String>>>,
    effective_models_file: Option<&Path>,
    discovered_models_file: Option<&Path>,
    cached_models: Option<&mut Option<(std::time::Instant, Vec<SelectItem>)>>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
    warming: Option<&mut super::state::AutocompleteWarmState>,
    cache_epoch: u64,
) -> Vec<SelectItem> {
    let Some(spec) = find_setting_spec(key) else {
        return Vec::new();
    };
    match spec.id {
        SettingId::PermissionMode => mode_autocomplete_items(session),
        SettingId::DefaultThinkingLevel => default_thinking_level_autocomplete_items(session),
        SettingId::Theme => {
            theme_autocomplete_items_cached(
                cached_themes,
                current_theme,
                agent_tx,
                warming,
                cache_epoch,
            )
        }
        SettingId::AutoCompact => {
            let cur = session.map(|s| s.settings.auto_compact.unwrap_or(true));
            [
                ("on", true, "Automatically summarize older history"),
                ("off", false, "Manual compaction only via /compact"),
            ]
            .iter()
            .map(|&(val, b, desc)| {
                let d = if cur == Some(b) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::HideThinkingBlock => {
            let cur = session.map(|s| s.settings.hide_thinking_block.unwrap_or(false));
            [
                ("show", false, "Render reasoning blocks in transcript"),
                ("hide", true, "Hide reasoning blocks from transcript"),
            ]
            .iter()
            .map(|&(val, b, desc)| {
                let d = if cur == Some(b) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::SteeringMode => {
            let cur = session.map(|s| s.settings.steering_mode.unwrap_or_default());
            [
                ("one-at-a-time", QueueMode::OneAtATime, "Deliver one steering message per step"),
                ("all", QueueMode::All, "Deliver all steering messages together"),
            ]
            .iter()
            .map(|&(val, m, desc)| {
                let d = if cur == Some(m) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::FollowUpMode => {
            let cur = session.map(|s| s.settings.follow_up_mode.unwrap_or_default());
            [
                ("one-at-a-time", QueueMode::OneAtATime, "Run one follow-up per turn in order"),
                ("all", QueueMode::All, "Combine all follow-ups into next turn"),
            ]
            .iter()
            .map(|&(val, m, desc)| {
                let d = if cur == Some(m) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::CacheRetention => {
            let cur = session.map(|s| mehh_ai::resolve_cache_retention(s.settings.cache_retention));
            [
                (
                    "short",
                    mehh_ai::CacheRetention::Short,
                    "Standard ephemeral prompt cache (~5m)",
                ),
                (
                    "long",
                    mehh_ai::CacheRetention::Long,
                    "Extended prompt cache retention (~1h / 24h on supported models)",
                ),
                (
                    "none",
                    mehh_ai::CacheRetention::None,
                    "Disable explicit prompt cache retention hints",
                ),
            ]
            .iter()
            .map(|&(val, r, desc)| {
                let d = if cur == Some(r) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::HarnessProfile => {
            let cur = session.map(|s| s.settings.harness_profile.unwrap_or_default());
            [
                (
                    "auto",
                    mehh_coding_agent::settings::HarnessProfile::Auto,
                    "Balanced default rules and standard context budget",
                ),
                (
                    "minimal",
                    mehh_coding_agent::settings::HarnessProfile::Minimal,
                    "Compact system rules",
                ),
                (
                    "guided",
                    mehh_coding_agent::settings::HarnessProfile::Guided,
                    "Explicit edit/verification rules and earlier pruning",
                ),
            ]
            .iter()
            .map(|&(val, p, desc)| {
                let d = if cur == Some(p) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::StickyLeadWorker => {
            let cur = session.map(|s| s.settings.sticky_lead_worker.unwrap_or(true));
            [
                ("on", true, "Lock Lead after Worker escalation"),
                ("off", false, "Return to Worker after rescue window"),
            ]
            .iter()
            .map(|&(val, b, desc)| {
                let d = if cur == Some(b) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::AuxiliaryModel => {
            let cur_is_none = session.is_some_and(|s| s.settings.auxiliary_model.is_none());
            let mut items = vec![SelectItem::new("none", "none").with_description(
                if cur_is_none {
                    "Use Worker or Lead model for summarization (current)"
                } else {
                    "Clear auxiliary summarization model override"
                },
            )];
            items.extend(model_autocomplete_items_cached(
                effective_models_file,
                discovered_models_file,
                cached_models,
                agent_tx,
                warming,
                cache_epoch,
            ));
            items
        }
        SettingId::AutoVerify => {
            let cur = session.and_then(|s| s.settings.auto_verify);
            [
                ("auto", None, "Enabled only under guided profile"),
                ("on", Some(true), "Always run syntax + sandboxed toolchain verification"),
                ("off", Some(false), "Run fast Level 0 syntax checks only"),
            ]
            .iter()
            .map(|&(val, expected, desc)| {
                let d = if cur == expected {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::SandboxPolicy => {
            let cur = session.map(|s| s.sandbox_config_snapshot().policy);
            [
                (
                    "read-only",
                    mehh_sandbox::SandboxPolicy::ReadOnly,
                    "Allow reads inside workspace; deny writes",
                ),
                (
                    "workspace-write",
                    mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                    "Allow writes inside workspace only",
                ),
                (
                    "full-access",
                    mehh_sandbox::SandboxPolicy::DangerFullAccess,
                    "Disable OS sandbox containment (degraded)",
                ),
            ]
            .iter()
            .map(|&(val, p, desc)| {
                let d = if cur == Some(p) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::SandboxNetwork => {
            let cur = session.map(|s| s.sandbox_config_snapshot().network);
            [
                (
                    "off",
                    mehh_sandbox::NetworkMode::Off,
                    "Block all outbound network connections",
                ),
                (
                    "allowlist",
                    mehh_sandbox::NetworkMode::Allowlist,
                    "Allow outbound traffic only to allowedDomains",
                ),
                (
                    "full",
                    mehh_sandbox::NetworkMode::Full,
                    "Allow outbound network access without domain allowlist",
                ),
            ]
            .iter()
            .map(|&(val, n, desc)| {
                let d = if cur == Some(n) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
        SettingId::SandboxStrict => {
            let cur = session.map(|s| s.sandbox_config_snapshot().strict);
            [
                (
                    "on",
                    true,
                    "Fail closed if OS sandbox isolation is degraded",
                ),
                (
                    "off",
                    false,
                    "Warn cleanly when OS sandbox falls back to partial containment",
                ),
            ]
            .iter()
            .map(|&(val, b, desc)| {
                let d = if cur == Some(b) {
                    format!("{desc} (current)")
                } else {
                    desc.to_string()
                };
                SelectItem::new(val, val).with_description(d)
            })
            .collect()
        }
    }
}

pub(crate) struct ArgAutocompletePlan {
    pub(crate) candidates: Vec<SelectItem>,
    prefix: String,
    replace_start: usize,
    is_settings_key: bool,
}

const AUTOCOMPLETE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
struct AutocompleteCaches<'a> {
    available_themes: Option<&'a mut Option<Vec<String>>>,
    custom_provider_ids: Option<&'a mut Option<Vec<String>>>,
    models: Option<&'a mut Option<(std::time::Instant, Vec<SelectItem>)>>,
    resume: Option<&'a mut super::state::CachedResumeItems>,
    warming: Option<&'a mut super::state::AutocompleteWarmState>,
    cache_epoch: u64,
    models_file: Option<&'a Path>,
    discovered_models_file: Option<&'a Path>,
}

fn load_model_autocomplete_items(
    effective_models_file: Option<&Path>,
    discovered_models_file: Option<&Path>,
) -> Vec<SelectItem> {
    let reg = mehh_coding_agent::models_config::ModelRegistry::load_with_discovered_or_default(
        effective_models_file,
        discovered_models_file,
    )
    .map(|(r, _)| r)
    .unwrap_or_else(|_| mehh_coding_agent::models_config::ModelRegistry::builtin_only());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in reg.models() {
        if seen.insert(m.id.to_ascii_lowercase()) {
            out.push(
                SelectItem::new(&m.id, &m.id)
                    .with_description(format!("{} · {}", m.provider, m.name)),
            );
        }
    }
    out
}

fn load_custom_provider_ids(effective_models_file: Option<&Path>) -> Vec<String> {
    match mehh_coding_agent::models_config::ModelRegistry::load_or_default(effective_models_file) {
        Ok(reg) => {
            let mut custom_ids: Vec<String> = reg
                .provider_configs()
                .keys()
                .filter(|id| {
                    !mehh_ai::KNOWN_PROVIDERS
                        .iter()
                        .any(|spec| spec.id.eq_ignore_ascii_case(id))
                })
                .cloned()
                .collect();
            custom_ids.sort();
            custom_ids
        }
        Err(_) => Vec::new(),
    }
}

fn format_resume_autocomplete_items(
    candidates: Vec<mehh_coding_agent::session::SessionSummary>,
) -> Vec<SelectItem> {
    candidates
        .into_iter()
        .take(30)
        .map(|sum| {
            let summary_label = sum
                .name
                .as_deref()
                .or(sum.first_prompt.as_deref())
                .unwrap_or(&sum.timestamp);
            let clean = mehh_tui::sanitize_terminal_text(summary_label, false);
            SelectItem::new(&sum.id, &sum.id).with_description(clean)
        })
        .collect()
}

fn spawn_model_autocomplete_refresh(
    tx: &tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>,
    epoch: u64,
    models_file: Option<PathBuf>,
    discovered_models_file: Option<PathBuf>,
) {
    let tx_done = tx.clone();
    tokio::spawn(async move {
        let mf = models_file.clone();
        let df = discovered_models_file.clone();
        let items = tokio::task::spawn_blocking(move || {
            load_model_autocomplete_items(mf.as_deref(), df.as_deref())
        })
        .await
        .ok();
        let _ = tx_done.send(super::super::AgentSignal::AutocompleteCacheWarmed(
            Box::new(super::super::events::AutocompleteWarmResult::Models {
                epoch,
                models_file,
                discovered_models_file,
                items,
            }),
        ));
    });
}

fn spawn_resume_autocomplete_refresh(
    tx: &tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>,
    epoch: u64,
    key: (PathBuf, Option<PathBuf>),
) {
    let tx_done = tx.clone();
    tokio::spawn(async move {
        let key_bg = key.clone();
        let items = tokio::task::spawn_blocking(move || {
            let candidates =
                super::collect_session_candidates(&key_bg.0, key_bg.1.as_deref());
            format_resume_autocomplete_items(candidates)
        })
        .await
        .ok();
        let _ = tx_done.send(super::super::AgentSignal::AutocompleteCacheWarmed(
            Box::new(super::super::events::AutocompleteWarmResult::Resume {
                epoch,
                key,
                items,
            }),
        ));
    });
}

fn spawn_custom_provider_refresh(
    tx: &tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>,
    epoch: u64,
    models_file: Option<PathBuf>,
) {
    let tx_done = tx.clone();
    tokio::spawn(async move {
        let mf = models_file.clone();
        let ids = tokio::task::spawn_blocking(move || load_custom_provider_ids(mf.as_deref()))
            .await
            .ok();
        let _ = tx_done.send(super::super::AgentSignal::AutocompleteCacheWarmed(
            Box::new(super::super::events::AutocompleteWarmResult::CustomProviders {
                epoch,
                models_file,
                ids,
            }),
        ));
    });
}

fn spawn_themes_refresh(
    tx: &tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>,
    epoch: u64,
) {
    let tx_done = tx.clone();
    tokio::spawn(async move {
        let themes = tokio::task::spawn_blocking(discover_available_themes)
            .await
            .ok();
        let _ = tx_done.send(super::super::AgentSignal::AutocompleteCacheWarmed(
            Box::new(super::super::events::AutocompleteWarmResult::Themes { epoch, themes }),
        ));
    });
}

fn model_autocomplete_items_cached(
    effective_models_file: Option<&Path>,
    discovered_models_file: Option<&Path>,
    cache: Option<&mut Option<(std::time::Instant, Vec<SelectItem>)>>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
    warming: Option<&mut super::state::AutocompleteWarmState>,
    cache_epoch: u64,
) -> Vec<SelectItem> {
    if let Some(slot) = cache.as_ref() {
        if let Some((ts, cached)) = slot.as_ref() {
            if ts.elapsed() < AUTOCOMPLETE_CACHE_TTL {
                return cached.clone();
            }
            if let Some(tx) = agent_tx {
                if let Some(w) = warming {
                    if !w.models {
                        w.models = true;
                        spawn_model_autocomplete_refresh(
                            tx,
                            cache_epoch,
                            effective_models_file.map(Path::to_path_buf),
                            discovered_models_file.map(Path::to_path_buf),
                        );
                    }
                }
                return cached.clone();
            }
        }
    }
    if let Some(tx) = agent_tx {
        if let Some(w) = warming {
            if !w.models {
                w.models = true;
                spawn_model_autocomplete_refresh(
                    tx,
                    cache_epoch,
                    effective_models_file.map(Path::to_path_buf),
                    discovered_models_file.map(Path::to_path_buf),
                );
            }
        }
        return Vec::new();
    }
    let out = load_model_autocomplete_items(effective_models_file, discovered_models_file);
    if let Some(slot) = cache {
        *slot = Some((std::time::Instant::now(), out.clone()));
    }
    out
}

fn resume_autocomplete_items_cached(
    session: Option<&AgentSession>,
    cache: Option<&mut super::state::CachedResumeItems>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
    warming: Option<&mut super::state::AutocompleteWarmState>,
    cache_epoch: u64,
) -> Vec<SelectItem> {
    let key = session
        .map(|s| {
            let active_dir = s
                .session()
                .file_path()
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            (s.cwd.clone(), active_dir)
        })
        .unwrap_or_default();
    if let Some(slot) = cache.as_ref() {
        if let Some((ts, cached_key, cached)) = slot.as_ref() {
            if *cached_key == key {
                if ts.elapsed() < AUTOCOMPLETE_CACHE_TTL {
                    return cached.clone();
                }
                if let Some(tx) = agent_tx {
                    if !session.is_some_and(AgentSession::no_session) {
                        if let Some(w) = warming {
                            if !w.resume {
                                w.resume = true;
                                spawn_resume_autocomplete_refresh(tx, cache_epoch, key);
                            }
                        }
                    }
                    return cached.clone();
                }
            }
        }
    }
    if let Some(tx) = agent_tx {
        if session.is_some_and(|s| !s.no_session()) {
            if let Some(w) = warming {
                if !w.resume {
                    w.resume = true;
                    spawn_resume_autocomplete_refresh(tx, cache_epoch, key);
                }
            }
        }
        return Vec::new();
    }
    let out = format_resume_autocomplete_items(
        session
            .map(|s| super::list_session_candidates(s).1)
            .unwrap_or_default(),
    );
    if let Some(slot) = cache {
        *slot = Some((std::time::Instant::now(), key, out.clone()));
    }
    out
}

/// Resolves argument suggestions for slash commands whose options are known statically.
/// Returns `None` when the command should fall through to `@file` completion.
#[cfg(test)]
pub(crate) fn slash_argument_candidates(
    cmd: &str,
    after_cmd: &str,
    total_chars: usize,
    session: Option<&AgentSession>,
    current_theme: Option<&str>,
) -> Option<ArgAutocompletePlan> {
    slash_argument_candidates_cached(
        cmd,
        after_cmd,
        total_chars,
        session,
        current_theme,
        AutocompleteCaches::default(),
        None,
    )
}

fn slash_argument_candidates_cached(
    cmd: &str,
    after_cmd: &str,
    total_chars: usize,
    session: Option<&AgentSession>,
    current_theme: Option<&str>,
    mut caches: AutocompleteCaches<'_>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
) -> Option<ArgAutocompletePlan> {
    let trimmed_after = after_cmd.trim_start();
    let lower_cmd = cmd.to_ascii_lowercase();
    match lower_cmd.as_str() {
        "/settings" => {
            if let Some(split_idx) = trimmed_after.find(char::is_whitespace) {
                let key_tok = &trimmed_after[..split_idx];
                let after_key = &trimmed_after[split_idx..];
                let val_trimmed = after_key.trim_start();
                if val_trimmed.chars().any(char::is_whitespace) {
                    return Some(ArgAutocompletePlan {
                        candidates: Vec::new(),
                        prefix: String::new(),
                        replace_start: 0,
                        is_settings_key: false,
                    });
                }
                let replace_start = total_chars.saturating_sub(val_trimmed.chars().count());
                let effective_models_file = caches
                    .models_file
                    .or_else(|| session.and_then(|s| s.models_file()));
                let items = settings_value_autocomplete_items_cached(
                    key_tok,
                    session,
                    current_theme,
                    caches.available_themes.take(),
                    effective_models_file,
                    caches.discovered_models_file,
                    caches.models.take(),
                    agent_tx,
                    caches.warming.take(),
                    caches.cache_epoch,
                );
                Some(ArgAutocompletePlan {
                    candidates: items,
                    prefix: val_trimmed.to_string(),
                    replace_start,
                    is_settings_key: false,
                })
            } else {
                let replace_start = total_chars.saturating_sub(trimmed_after.chars().count());
                Some(ArgAutocompletePlan {
                    candidates: settings_key_autocomplete_items(),
                    prefix: trimmed_after.to_string(),
                    replace_start,
                    is_settings_key: true,
                })
            }
        }
        "/sandbox" => {
            if let Some(split_idx) = trimmed_after.find(char::is_whitespace) {
                let sub = trimmed_after[..split_idx].to_ascii_lowercase();
                let val_trimmed = trimmed_after[split_idx..].trim_start();
                if val_trimmed.chars().any(char::is_whitespace) {
                    return Some(ArgAutocompletePlan {
                        candidates: Vec::new(),
                        prefix: String::new(),
                        replace_start: 0,
                        is_settings_key: false,
                    });
                }
                let items = match sub.as_str() {
                    "policy" => vec![
                        SelectItem::new("read-only", "read-only")
                            .with_description("Allow workspace reads; deny writes"),
                        SelectItem::new("workspace-write", "workspace-write")
                            .with_description("Allow writes inside workspace"),
                        SelectItem::new("full-access", "full-access")
                            .with_description("Disable OS sandbox containment"),
                    ],
                    "net" | "network" => vec![
                        SelectItem::new("off", "off")
                            .with_description("Block all outbound network connections"),
                        SelectItem::new("allowlist", "allowlist")
                            .with_description("Allow only allowlisted domains"),
                        SelectItem::new("full", "full")
                            .with_description("Allow unrestricted outbound network"),
                    ],
                    "strict" => vec![
                        SelectItem::new("on", "on")
                            .with_description("Fail closed if OS sandbox degrades"),
                        SelectItem::new("off", "off")
                            .with_description("Allow partial OS fallback"),
                    ],
                    "backend" => vec![
                        SelectItem::new("auto", "auto")
                            .with_description("Use best native OS sandbox available"),
                        SelectItem::new("native", "native")
                            .with_description("Require native OS sandbox enforcement"),
                        SelectItem::new("none", "none")
                            .with_description("Disable OS sandbox backend"),
                    ],
                    "deny" => session
                        .map(|s| s.sandbox_config_snapshot().allowed_domains)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|dom| {
                            SelectItem::new(&dom, &dom)
                                .with_description("Remove domain from active allowlist")
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                let replace_start = total_chars.saturating_sub(val_trimmed.chars().count());
                return Some(ArgAutocompletePlan {
                    candidates: items,
                    prefix: val_trimmed.to_string(),
                    replace_start,
                    is_settings_key: false,
                });
            }
            let replace_start = total_chars.saturating_sub(trimmed_after.chars().count());
            let items = vec![
                SelectItem::new("status", "status")
                    .with_description("Show active sandbox policy, backend, and domains"),
                SelectItem::new("policy ", "policy")
                    .with_description("Set filesystem policy (read-only / workspace-write / full-access)"),
                SelectItem::new("net ", "net")
                    .with_description("Set network mode (off / allowlist / full)"),
                SelectItem::new("allow ", "allow")
                    .with_description("Allow an egress domain for this session"),
                SelectItem::new("deny ", "deny")
                    .with_description("Remove a domain from the egress allowlist"),
                SelectItem::new("strict ", "strict")
                    .with_description("Toggle strict fail-closed sandbox mode (on / off)"),
                SelectItem::new("backend ", "backend")
                    .with_description("Select OS sandbox backend (auto / native / none)"),
                SelectItem::new("audit", "audit")
                    .with_description("Show recent security audit events"),
            ];
            Some(ArgAutocompletePlan {
                candidates: items,
                prefix: trimmed_after.to_string(),
                replace_start,
                is_settings_key: false,
            })
        }
        "/model" | "/resume" | "/tree" => {
            if trimmed_after.chars().any(char::is_whitespace) {
                return Some(ArgAutocompletePlan {
                    candidates: Vec::new(),
                    prefix: String::new(),
                    replace_start: 0,
                    is_settings_key: false,
                });
            }
            let replace_start = total_chars.saturating_sub(trimmed_after.chars().count());
            let items = match lower_cmd.as_str() {
                "/model" => {
                    let effective_models_file = caches
                        .models_file
                        .or_else(|| session.and_then(|s| s.models_file()));
                    model_autocomplete_items_cached(
                        effective_models_file,
                        caches.discovered_models_file,
                        caches.models.take(),
                        agent_tx,
                        caches.warming.take(),
                        caches.cache_epoch,
                    )
                }
                "/resume" => resume_autocomplete_items_cached(
                    session,
                    caches.resume.take(),
                    agent_tx,
                    caches.warming.take(),
                    caches.cache_epoch,
                ),
                "/tree" => session
                    .map(|s| {
                        s.session()
                            .active_path_entries()
                            .into_iter()
                            .rev()
                            .take(30)
                            .map(|entry| {
                                let kind_desc = match &entry.kind {
                                    mehh_coding_agent::session::SessionEntryKind::Message { message } => {
                                        match message {
                                            mehh_ai::Message::User(_) => "user message".to_string(),
                                            mehh_ai::Message::Assistant(_) => {
                                                "assistant message".to_string()
                                            }
                                            mehh_ai::Message::ToolResult(_) => {
                                                "tool result".to_string()
                                            }
                                            mehh_ai::Message::System(_) => {
                                                "system message".to_string()
                                            }
                                        }
                                    }
                                    mehh_coding_agent::session::SessionEntryKind::ModelChange {
                                        model_id,
                                        ..
                                    } => format!("model: {model_id}"),
                                    _ => "session entry".to_string(),
                                };
                                SelectItem::new(&entry.id, &entry.id).with_description(kind_desc)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            Some(ArgAutocompletePlan {
                candidates: items,
                prefix: trimmed_after.to_string(),
                replace_start,
                is_settings_key: false,
            })
        }
        "/mode" | "/thinking" | "/theme" | "/mcp" | "/connect" | "/login" | "/logout" | "/undo" => {
            if trimmed_after.chars().any(char::is_whitespace) {
                return Some(ArgAutocompletePlan {
                    candidates: Vec::new(),
                    prefix: String::new(),
                    replace_start: 0,
                    is_settings_key: false,
                });
            }
            let replace_start = total_chars.saturating_sub(trimmed_after.chars().count());
            let items = match lower_cmd.as_str() {
                "/mode" => mode_autocomplete_items(session),
                "/thinking" => thinking_autocomplete_items(session),
                "/theme" => theme_autocomplete_items_cached(
                    caches.available_themes.take(),
                    current_theme,
                    agent_tx,
                    caches.warming.take(),
                    caches.cache_epoch,
                ),
                "/undo" => vec![
                    SelectItem::new("--force", "--force")
                        .with_description("Revert even if files were modified externally"),
                ],
                "/mcp" => vec![
                    SelectItem::new("status", "status")
                        .with_description("Show MCP connection and tool counts"),
                    SelectItem::new("reconnect", "reconnect")
                        .with_description("Reconnect all or one MCP server"),
                    SelectItem::new("resources", "resources")
                        .with_description("List resources exposed by MCP servers"),
                ],
                "/connect" | "/login" | "/logout" => {
                    let desc_override = if lower_cmd == "/logout" {
                        Some("Remove stored credential")
                    } else {
                        None
                    };
                    let effective_models_file = caches
                        .models_file
                        .or_else(|| session.and_then(|s| s.models_file()));
                    let cached = caches.custom_provider_ids.take().map(|slot| {
                        if let Some(ref existing) = *slot {
                            return existing.as_slice();
                        }
                        if let Some(tx) = agent_tx {
                            if let Some(w) = caches.warming.take() {
                                if !w.custom_providers {
                                    w.custom_providers = true;
                                    spawn_custom_provider_refresh(
                                        tx,
                                        caches.cache_epoch,
                                        effective_models_file.map(Path::to_path_buf),
                                    );
                                }
                            }
                            return &[][..];
                        }
                        slot.insert(load_custom_provider_ids(effective_models_file))
                            .as_slice()
                    });
                    let fallback_empty = cached.or_else(|| agent_tx.map(|_| &[][..]));
                    provider_autocomplete_items_from_custom(
                        fallback_empty,
                        effective_models_file,
                        desc_override,
                    )
                }
                _ => Vec::new(),
            };
            Some(ArgAutocompletePlan {
                candidates: items,
                prefix: trimmed_after.to_string(),
                replace_start,
                is_settings_key: false,
            })
        }
        _ => None,
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

pub(super) fn filter_command_or_arg_candidates(
    candidates: Vec<SelectItem>,
    prefix: &str,
    match_description: bool,
) -> Vec<SelectItem> {
    if prefix.is_empty() {
        return candidates;
    }
    let mut slots: Vec<Option<SelectItem>> = candidates.into_iter().map(Some).collect();
    let mut seen = vec![false; slots.len()];
    let mut matched = Vec::new();
    for (idx, slot) in slots.iter_mut().enumerate() {
        let hit = slot.as_ref().is_some_and(|it| {
            starts_with_ignore_ascii_case(it.id.trim(), prefix)
                || starts_with_ignore_ascii_case(&it.label, prefix)
        });
        if hit {
            seen[idx] = true;
            if let Some(item) = slot.take() {
                matched.push(item);
            }
        }
    }
    let fuzzy_indices: Vec<usize> = mehh_tui::fuzzy_filter_indexed(&slots, prefix, |slot| {
        let Some(it) = slot.as_ref() else {
            return String::new();
        };
        if match_description {
            format!(
                "{} {} {}",
                it.id,
                it.label,
                it.description.as_deref().unwrap_or("")
            )
        } else {
            it.label.clone()
        }
    })
    .into_iter()
    .map(|(idx, _)| idx)
    .collect();
    for idx in fuzzy_indices {
        if !seen[idx] {
            seen[idx] = true;
            if let Some(item) = slots[idx].take() {
                matched.push(item);
            }
        }
    }
    matched
}

pub(crate) fn update_autocomplete_for_state(
    editor: &mut Editor,
    session: &AgentSession,
    state: &mut InteractiveState,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
) {
    let current_theme = session
        .settings
        .theme
        .as_deref()
        .or(Some(state.theme.name.as_str()));
    update_autocomplete_core(
        editor,
        &session.cwd,
        Some(session),
        current_theme,
        agent_tx,
        AutocompleteCaches {
            available_themes: Some(&mut state.cached_available_themes),
            custom_provider_ids: Some(&mut state.cached_custom_provider_ids),
            models: Some(&mut state.cached_model_items),
            resume: Some(&mut state.cached_resume_items),
            warming: Some(&mut state.autocomplete_warming),
            cache_epoch: state.autocomplete_cache_epoch,
            models_file: state.models_file.as_deref().or_else(|| session.models_file()),
            discovered_models_file: state.discovered_models_file.as_deref(),
        },
    );
    state.bump_autocomplete_generation();
}

/// Collect built-in slash commands plus loaded `/skill:<name>` entries and prompt templates.
pub(crate) fn slash_command_candidates_with_session(
    session: Option<&AgentSession>,
) -> Vec<SelectItem> {
    let mut items = builtin_slash_commands();
    let Some(s) = session else {
        return items;
    };
    let mut seen: std::collections::HashSet<String> =
        items.iter().map(|i| i.id.to_ascii_lowercase()).collect();
    for skill in &s.skills {
        if skill.disable_model_invocation {
            continue;
        }
        let id = format!("/skill:{}", skill.name);
        if seen.insert(id.to_ascii_lowercase()) {
            let desc = mehh_tui::sanitize_terminal_text(&skill.description, false);
            items.push(SelectItem::new(&id, &id).with_description(desc));
        }
    }
    for tpl in &s.prompt_templates {
        let id = format!("/{}", tpl.name);
        if seen.insert(id.to_ascii_lowercase()) {
            let desc = mehh_tui::sanitize_terminal_text(&tpl.description, false);
            items.push(SelectItem::new(&id, &id).with_description(desc));
        }
    }
    items
}

#[cfg(test)]
pub(crate) fn update_autocomplete_with_context(
    editor: &mut Editor,
    _current_text: &str,
    cwd: &Path,
    session: Option<&AgentSession>,
    current_theme: Option<&str>,
) {
    update_autocomplete_core(
        editor,
        cwd,
        session,
        current_theme,
        None,
        AutocompleteCaches::default(),
    );
}

fn update_autocomplete_core(
    editor: &mut Editor,
    cwd: &Path,
    session: Option<&AgentSession>,
    current_theme: Option<&str>,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<super::super::AgentSignal>>,
    caches: AutocompleteCaches<'_>,
) {
    let active_line = editor
        .lines
        .get(editor.cursor_row)
        .map(String::as_str)
        .unwrap_or("");
    let single_line_slash = editor.lines.len() == 1
        && editor.cursor_row == 0
        && active_line.starts_with('/');
    // Prose typing without leading `/` or `@` on the cursor line never opens
    // autocomplete; exit before scanning the full line.
    if !single_line_slash && !active_line.contains('@') {
        editor.clear_autocomplete();
        return;
    }
    let line0_chars = if single_line_slash {
        active_line.chars().count()
    } else {
        0
    };
    if single_line_slash
        && !active_line.chars().any(char::is_whitespace)
        && editor.cursor_col == line0_chars
    {
        let all_cmds = slash_command_candidates_with_session(session);
        if all_cmds
            .iter()
            .any(|item| item.id.eq_ignore_ascii_case(active_line))
        {
            editor.clear_autocomplete();
            return;
        }

        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut matches: Vec<SelectItem> = Vec::new();
        for item in &all_cmds {
            if starts_with_ignore_ascii_case(&item.id, active_line)
                && seen_ids.insert(item.id.to_ascii_lowercase())
            {
                matches.push(item.clone());
            }
        }

        if line0_chars >= 2 {
            let query = active_line.trim_start_matches('/');
            for (_, item) in mehh_tui::fuzzy_filter_indexed(&all_cmds, query, |item| {
                format!("{} {}", item.id, item.description.as_deref().unwrap_or(""))
            }) {
                if seen_ids.insert(item.id.to_ascii_lowercase()) {
                    matches.push(item.clone());
                }
            }
        }

        if matches.is_empty() {
            let is_path_slash = active_line[1..].contains('/');
            editor.clear_autocomplete();
            if !is_path_slash {
                editor.autocomplete_status = Some("No matching commands".to_string());
            }
        } else {
            // Reuse only command IDs from history, never their arguments.
            let recent: Vec<_> = editor.history.iter().rev().take(100)
                .filter_map(|s| s.split_whitespace().next().filter(|s| s.starts_with('/')))
                .take(12).collect();
            if active_line == "/" {
                matches.sort_by_key(|item| recent.iter().position(|cmd| *cmd == item.id).unwrap_or(usize::MAX));
            }
            for item in &mut matches {
                let group = if recent.contains(&item.id.as_str()) { "Recent" } else {
                    match item.id.as_str() {
                        "/model" | "/thinking" | "/workflow" | "/connect" => "Model",
                        "/settings" | "/theme" | "/mode" => "Setup",
                        "/jobs" | "/queue" | "/undo" | "/diff" | "/inspect" => "Work",
                        _ => "Session",
                    }
                };
                item.description = Some(format!("{group} · {}", item.description.as_deref().unwrap_or("")));
            }
            editor.set_autocomplete_replacing(matches, 0);
            if let Some(ref mut ac) = editor.autocomplete {
                ac.max_visible = 7;
            }
        }
        return;
    }

    if single_line_slash
        && active_line.chars().any(char::is_whitespace)
        && editor.cursor_col == line0_chars
    {
        if let Some(ws_pos) = active_line.find(char::is_whitespace) {
            let cmd = &active_line[..ws_pos];
            let after_cmd = &active_line[ws_pos..];
            if let Some(plan) = slash_argument_candidates_cached(
                cmd,
                after_cmd,
                line0_chars,
                session,
                current_theme,
                caches,
                agent_tx,
            ) {
                let settings_alias_match =
                    plan.is_settings_key && canonical_setting_key(&plan.prefix).is_some();
                let prefix_match_count = if plan.prefix.is_empty() {
                    0
                } else {
                    plan.candidates
                        .iter()
                        .filter(|c| {
                            starts_with_ignore_ascii_case(c.id.trim(), &plan.prefix)
                                || starts_with_ignore_ascii_case(&c.label, &plan.prefix)
                        })
                        .count()
                };
                let exact_match = !plan.prefix.is_empty()
                    && plan
                        .candidates
                        .iter()
                        .any(|c| c.id.trim().eq_ignore_ascii_case(&plan.prefix));
                let matches = filter_command_or_arg_candidates(
                    plan.candidates,
                    &plan.prefix,
                    !plan.is_settings_key,
                );
                if exact_match && prefix_match_count <= 1
                    || (settings_alias_match && prefix_match_count <= 1)
                {
                    editor.clear_autocomplete();
                } else if matches.is_empty() {
                    editor.clear_autocomplete();
                    if !plan.prefix.is_empty() {
                        editor.autocomplete_status = Some("No matches".to_string());
                    }
                } else {
                    editor.set_autocomplete_replacing(matches, plan.replace_start);
                    if let Some(ref mut ac) = editor.autocomplete {
                        ac.max_visible = 7;
                    }
                }
                return;
            }
        }
    }

    let active_line = editor
        .lines
        .get(editor.cursor_row)
        .map(String::as_str)
        .unwrap_or("");
    if let Some(at_q) = mehh_coding_agent::file_complete::extract_at_query(active_line, editor.cursor_col) {
        let normalized_query = at_q
            .query
            .trim_matches(|c| c == '"' || c == '\'')
            .replace('\\', "/");
        let matches = match agent_tx {
            Some(tx) => {
                let (cached_opt, needs_refresh) =
                    mehh_coding_agent::file_complete::complete_file_paths_cached_only(
                        cwd,
                        &normalized_query,
                        15,
                    );
                if needs_refresh {
                    let tx_done = tx.clone();
                    mehh_coding_agent::file_complete::spawn_warm_file_paths_cache(
                        cwd.to_path_buf(),
                        move || {
                            let _ = tx_done.send(super::super::AgentSignal::FileCompletionWarmed);
                        },
                    );
                }
                match cached_opt {
                    Some(m) => m,
                    None => {
                        editor.clear_autocomplete();
                        editor.autocomplete_status = Some("Indexing files...".to_string());
                        return;
                    }
                }
            }
            None => mehh_coding_agent::file_complete::complete_file_paths(cwd, &normalized_query, 15),
        };
        let exact_at_match = matches.iter().any(|rel| {
            #[cfg(any(windows, target_os = "macos"))]
            {
                rel.eq_ignore_ascii_case(&normalized_query)
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                rel == &normalized_query
            }
        });
        if exact_at_match && matches.len() <= 1 {
            editor.clear_autocomplete();
        } else {
            let items: Vec<SelectItem> = matches
                .into_iter()
                .map(|rel| {
                    let value = if rel.chars().any(char::is_whitespace) {
                        format!("@\"{rel}\"")
                    } else {
                        format!("@{rel}")
                    };
                    SelectItem::new(value, rel)
                })
                .collect();
            if items.is_empty() {
                editor.clear_autocomplete();
                if !normalized_query.is_empty() {
                    editor.autocomplete_status = Some("No matching files".to_string());
                }
            } else {
                editor.set_autocomplete_replacing(items, at_q.replace_start);
            }
        }
    } else {
        editor.clear_autocomplete();
    }
}

/// Refreshes the slash command autocomplete popup for the current editor text.
///
/// The popup displays the full command in the label while the id carries the text
/// inserted at the cursor, matching the file-completion path. A prefix that already
/// spells a command exactly leaves the popup closed, so `Enter` submits the command
/// instead of completing it a second time.
#[cfg(test)]
pub(crate) fn update_autocomplete_with_cwd(editor: &mut Editor, current_text: &str, cwd: &Path) {
    update_autocomplete_with_context(editor, current_text, cwd, None, None);
}

